//! Bot and chat methods: roster, messages, uploads, memory, artifacts, routines and the bots' own MCP calls.

mod sending;

use super::devices::Caller;
use super::str_arg;
use crate::agent::bot::Cmd;
use crate::chat::workspace_files;
use crate::hub::Hub;
use crate::store::{EntryKind, Lane};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::ops::ControlFlow;
use std::sync::Arc;

/// 处理客户端意图，提及校验先于裁剪，投递生命周期由 host 统一执行。
pub(super) async fn call(hub: &Arc<Hub>, caller: &Caller, method: &str, b: Value) -> Result<ControlFlow<Value, Value>> {
    Ok(ControlFlow::Break(match method {
        "routineSchedule" => crate::routines::schedule_preview(&b, crate::store::now_ms())?,
        "routines" => hub.routines.list(str_arg(&b, "botId")?),
        "saveRoutine" => hub.routines.save(hub, str_arg(&b, "botId")?, &b)?,
        "setRoutineEnabled" => hub.routines.set_enabled(
            &hub.store,
            str_arg(&b, "botId")?,
            str_arg(&b, "id")?,
            b["enabled"].as_bool().context("enabled is required")?,
        )?,
        "deleteRoutine" => hub.routines.remove(hub, str_arg(&b, "botId")?, str_arg(&b, "id")?)?,
        "runRoutine" => hub.routines.enqueue(
            &hub.store,
            str_arg(&b, "botId")?,
            str_arg(&b, "id")?,
            json!({"source":"test"}),
            None,
            true,
        )?,
        "retryRoutineRun" => hub.routines.retry(hub, str_arg(&b, "botId")?, str_arg(&b, "runId")?)?,
        "routineWebhook" => hub.routines.credentials(
            hub,
            str_arg(&b, "botId")?,
            str_arg(&b, "id")?,
            b["rotate"].as_bool().unwrap_or(false),
        )?,
        "routineCall" => crate::routines::call(hub, str_arg(&b, "botId")?, str_arg(&b, "name")?, &b["arguments"])?,
        "memoryCall" => {
            crate::chat::memory::tool_call(
                hub,
                str_arg(&b, "botId")?,
                str_arg(&b, "name")?,
                b["groupSession"].as_str(),
                &b["arguments"],
            )
            .await?
        }
        "chatCall" => {
            let (bot, name) = (str_arg(&b, "botId")?, str_arg(&b, "name")?);
            if crate::chat::profile::TOOLS.contains(&name) {
                crate::chat::profile::call(hub, bot, name, &b["arguments"]).await?
            } else if name == crate::chat::skills::TOOL {
                crate::chat::skills::call(hub, bot, &b["arguments"]).await?
            } else if crate::chat::fallbacks::TOOLS.contains(&name) {
                crate::chat::fallbacks::call(hub, bot, name, &b["arguments"]).await?
            } else if crate::chat::artifacts::TOOLS.contains(&name) {
                crate::chat::artifacts::call(hub, bot, name, b["groupSession"].as_str(), &b["arguments"]).await?
            } else if crate::group_review::TOOLS.contains(&name) {
                crate::group_review::call(hub, bot, b["groupSession"].as_str(), name, &b["arguments"]).await?
            } else if matches!(name, crate::local_tasks::LIST | crate::local_tasks::START) {
                crate::local_tasks::call(hub, bot, b["groupSession"].as_str(), name, &b["arguments"]).await?
            } else if crate::dev_servers::TOOLS.contains(&name) {
                crate::dev_servers::call(hub, bot, name, b["groupSession"].as_str(), &b["arguments"]).await?
            } else {
                crate::chat::outbox::call(hub, bot, name, b["groupSession"].as_str(), &b["arguments"]).await?
            }
        }
        // An agent on this computer that isn't a bot (`codync-host mcp network`).
        "agentCall" => {
            crate::chat::team::assistant::local_call(hub, str_arg(&b, "botId")?, str_arg(&b, "name")?, &b["arguments"])
                .await?
        }
        "teamCall" => {
            crate::chat::team::call_async(
                hub,
                str_arg(&b, "botId")?,
                str_arg(&b, "name")?,
                b["groupSession"].as_str(),
                &b["arguments"],
            )
            .await?
        }
        "manageCall" => {
            crate::chat::manage::call(
                hub,
                str_arg(&b, "botId")?,
                str_arg(&b, "name")?,
                b["groupSession"].as_str(),
                &b["arguments"],
            )
            .await?
        }
        "history" => {
            let bot = str_arg(&b, "botId")?;
            let before = b["beforeSeq"].as_i64().unwrap_or(i64::MAX);
            let limit = b["limit"].as_i64().unwrap_or(100).clamp(1, 500);
            json!({"entries": hub.store.history(bot, before, limit)?})
        }
        // Notices between a bot and one peer (the newest 200), for the read-only bot conversation sheet.
        "botConversation" => {
            json!({"entries": hub.store.bot_conversation(str_arg(&b, "botId")?, str_arg(&b, "peerId")?, 200)?})
        }
        "createBot" => {
            let mut b = b;
            // Only a bot's `create_bot` records who made one.
            b["createdBy"] = Value::Null;
            let cfg = crate::agent::new_bot::with_defaults(hub, b).await?;
            let hub = hub.clone();
            json!({"bot": tokio::task::spawn_blocking(move || hub.create_bot(cfg)).await??})
        }
        "duplicateBot" => {
            let id = str_arg(&b, "botId")?.to_owned();
            let hub = hub.clone();
            // Host 从已保存的配置创建副本，客户端只提交来源 ID。
            json!({"bot": tokio::task::spawn_blocking(move || hub.duplicate_bot(&id)).await??})
        }
        "createGroupSession" if b.get("roles").is_some() => hub.create_task_group(b, true).await?,
        "createGroupSession" => {
            let id = str_arg(&b, "botId")?.to_owned();
            let selection: Option<crate::hub::GroupSessionSelection> =
                serde_json::from_value(b["selection"].clone()).context("invalid group session selection")?;
            let hub = hub.clone();
            // 旧请求省略 selection，由 Host 沿用来源群成员和普通群负责人。
            json!({"bot": tokio::task::spawn_blocking(move || hub.create_group_session(&id, selection)).await??})
        }
        "createStageGroup" => {
            // 用户发送前只返回草稿，连接器凭据由 Host 既有凭据库保管。
            hub.create_task_group(b, false).await?
        }
        "stageDetails" | "changeStage" => {
            let room = str_arg(&b, "botId")?.to_owned();
            let hub = hub.clone();
            let editing = method == "changeStage";
            // 交接快照读写在阻塞线程完成，关闭与调度的判断仍在同一数据库事务。
            tokio::task::spawn_blocking(
                move || {
                    if editing { hub.change_stage(&room, b) } else { hub.stage_details(&room) }
                },
            )
            .await??
        }
        "stageUsage" => {
            let id = str_arg(&b, "botId")?;
            let group = hub
                .store
                .bot(id)?
                .filter(|row| !row.deleted && row.config.stage.is_some())
                .ok_or_else(|| anyhow!("stage group not found"))?
                .config;
            let hub = hub.clone();
            // 查询本机尝试及覆盖缺口，保持账户窗口读数的原有口径。
            tokio::task::spawn_blocking(move || {
                let mut usage = hub.store.stage_usage(&group.id)?;
                usage["stageCreatedAt"] = group.created_at.into();
                Ok::<_, anyhow::Error>(usage)
            })
            .await??
        }
        // Bots from another app's export file on this computer (`import`).
        "previewImport" => crate::import::preview(&b).await?,
        "importBots" => crate::import::apply(hub, &b).await?,
        "importSkill" => json!({"name": "codync-export", "text": crate::import::EXPORT_SKILL}),
        "updateBot" => {
            let hub = hub.clone();
            json!({"bot": tokio::task::spawn_blocking(move || hub.update_bot(&b)).await??})
        }
        // The roster as the user dragged it, top first.
        "reorderBots" => {
            let ids: Vec<String> = serde_json::from_value(b["ids"].clone()).context("ids is required")?;
            let hub = hub.clone();
            tokio::task::spawn_blocking(move || hub.reorder_bots(&ids)).await??;
            json!({})
        }
        // Every bot in section `from` moves to `to`; `null` or an empty name removes the section.
        "renameSection" => {
            const TO: &str = "`to` must be a section name or null";
            let from = str_arg(&b, "from")?.to_owned();
            // A missing `to` is refused, not read as null: a client bug must not strip every section.
            let to: Option<String> = serde_json::from_value(b.get("to").cloned().context(TO)?).context(TO)?;
            let hub = hub.clone();
            tokio::task::spawn_blocking(move || hub.rename_section(&from, to.as_deref())).await??;
            json!({})
        }
        // The apps name a dev server, and never send a command.
        "devServerStop" => {
            crate::dev_servers::stop(hub, str_arg(&b, "botId")?, str_arg(&b, "id")?, "user").await?;
            json!({})
        }
        "devServerRestart" => {
            crate::dev_servers::restart(hub, str_arg(&b, "botId")?, str_arg(&b, "id")?).await?;
            json!({})
        }
        "devServerRemove" => {
            crate::dev_servers::remove(hub, str_arg(&b, "botId")?, str_arg(&b, "id")?)?;
            json!({})
        }
        "devServerLogs" => {
            json!({"text": crate::dev_servers::shown_logs(hub, str_arg(&b, "botId")?, str_arg(&b, "id")?).await?})
        }
        "deleteBot" => {
            hub.delete_bot(str_arg(&b, "botId")?)?;
            json!({})
        }
        "purgeGroup" => {
            let id = str_arg(&b, "botId")?.to_owned();
            let hub = hub.clone();
            // 客户端断开后仍完成已确认的删除和清盘。
            tokio::spawn(async move { hub.purge_group(&id).await }).await??;
            json!({})
        }
        // The user makes this bot the lead, in place of the one before.
        "setLead" => {
            crate::chat::lead::set(hub, str_arg(&b, "botId")?)?;
            json!({})
        }
        "markRead" => {
            hub.mark_read(str_arg(&b, "botId")?)?;
            json!({})
        }
        // One chunk of a file for a later `send` (`attachments`); base64 `data` at `offset`.
        "upload" => {
            use base64::Engine as _;
            let bot = str_arg(&b, "botId")?.to_owned();
            let hub = hub.clone();
            let (id, name) = (str_arg(&b, "uploadId")?.to_owned(), str_arg(&b, "name")?.to_owned());
            let data =
                base64::engine::general_purpose::STANDARD.decode(str_arg(&b, "data")?).context("invalid data")?;
            let (offset, done) = (b["offset"].as_u64().unwrap_or(0), b["done"] == true);
            let attachment = tokio::task::spawn_blocking(move || {
                hub.with_live_bot(&bot, |cfg| {
                    // 分片落盘前重新检查对话仍存在。
                    crate::chat::uploads::append(&crate::chat::uploads::root(cfg), &id, &name, offset, &data, done)
                })
            })
            .await??;
            json!({"attachment": attachment})
        }
        // A sent file, back in chunks (chat previews on other devices).
        "readUpload" => {
            use base64::Engine as _;
            let row = hub.store.bot(str_arg(&b, "botId")?)?.filter(|r| !r.deleted);
            let root = crate::chat::uploads::root(&row.ok_or_else(|| anyhow!("unknown bot"))?.config);
            let id = str_arg(&b, "uploadId")?.to_owned();
            let offset = b["offset"].as_u64().unwrap_or(0);
            let (data, size) =
                tokio::task::spawn_blocking(move || crate::chat::uploads::read(&root, &id, offset, 384 * 1024))
                    .await??;
            json!({"data": base64::engine::general_purpose::STANDARD.encode(data), "size": size})
        }
        "searchWorkspaceFiles" => {
            static SEARCHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
            let row = hub.store.bot(str_arg(&b, "botId")?)?.filter(|r| !r.deleted).context("unknown chat")?;
            let query = str_arg(&b, "query")?.to_owned();
            let sources = workspace_files::sources(&hub.store, &row.config)?;
            let permit = SEARCHES.acquire().await?;
            let items = tokio::task::spawn_blocking(move || {
                // 即使客户端取消请求，也让仍在扫描的任务占用并发槽位。
                let _permit = permit;
                workspace_files::search(&sources, &query)
            })
            .await??;
            json!({"items": items})
        }
        "setGroupReview" => {
            crate::group_review::configure(
                hub,
                str_arg(&b, "roomId")?,
                b.get("config").context("config is required")?.clone(),
            )
            .await?
        }
        "postGroupReviewTask" => crate::group_review::authorize(
            hub,
            str_arg(&b, "roomId")?,
            str_arg(&b, "clientNonce")?,
            str_arg(&b, "text")?,
            b.get("strictFiles").cloned().map(serde_json::from_value::<bool>).transpose()?.unwrap_or_default(),
        )?,
        "groupLocalTasks" => crate::local_tasks::catalog(hub, str_arg(&b, "roomId")?).await?,
        "runGroupLocalTask" => {
            crate::local_tasks::start_direct(
                hub,
                str_arg(&b, "roomId")?,
                str_arg(&b, "clientNonce")?,
                str_arg(&b, "taskId")?,
                str_arg(&b, "version")?,
            )
            .await?
        }
        "send" => sending::send(hub, caller, &b).await?,
        "resendStoppedMessage" => sending::resend(hub, &b).await?,
        // A voice call is on (its audio flows): the lead speaks first.
        "callStarted" => {
            let call = b["callId"].as_str().map(crate::chat::calls::checked).transpose()?;
            crate::chat::lead::call_started(hub, str_arg(&b, "botId")?, call)?;
            json!({})
        }
        // A finished voice call from an app older than `endCall`, as a line in the chat ("Voice chat · 0:16").
        "logCall" => {
            let bot = str_arg(&b, "botId")?;
            hub.store.bot(bot)?.filter(|r| !r.deleted).ok_or_else(|| anyhow!("unknown bot"))?;
            let seconds = b["seconds"].as_u64().unwrap_or(0);
            let data = json!({"text": crate::chat::calls::UNTITLED, "callSeconds": seconds});
            let e = hub.add_entry(&Lane::main(bot), EntryKind::Notice, hub.store.max_turn(bot), &data);
            json!({"entry": e})
        }
        // A voice call, owned by the host (`chat::calls`); only the device that starts it hears what its voice should
        // say.
        "startCall" => crate::chat::calls::start(hub, &b, caller.device_key()).await?,
        // `lines`: what was said on the call that the app hadn't sent yet, which the tool may hand on.
        "callTool" => {
            let call = crate::chat::calls::checked(str_arg(&b, "callId")?)?;
            let result = crate::chat::calls::tools::call(hub, call, str_arg(&b, "name")?, &b["arguments"], &b["lines"]);
            json!({"result": result.await})
        }
        "callLines" => {
            crate::chat::calls::add_lines(hub, crate::chat::calls::checked(str_arg(&b, "callId")?)?, &b["lines"])?;
            json!({})
        }
        // What a call carried, for its conversation: the chat an app holds may not reach back that far.
        "callEntries" => {
            let bot = str_arg(&b, "botId")?;
            let call = crate::chat::calls::checked(str_arg(&b, "callId")?)?;
            json!({"entries": hub.store.call_entries(bot, call, crate::chat::calls::CALL_ENTRIES)?})
        }
        "endCall" => {
            let call = crate::chat::calls::checked(str_arg(&b, "callId")?)?;
            let seconds = b["seconds"].as_u64().unwrap_or(0);
            json!({"entry": crate::chat::calls::end(hub, str_arg(&b, "botId")?, call, seconds, &b["lines"])?})
        }
        "stop" => {
            let bot = str_arg(&b, "botId")?;
            match hub.store.bot(bot)? {
                Some(row) if row.config.is_group() => {
                    crate::chat::group::stop(hub, bot, matches!(caller, Caller::Local))?;
                }
                _ => hub.send_cmd(bot, Cmd::Stop)?,
            }
            json!({})
        }
        // A message of the user's waiting for its turn: handled now (`steer`) or taken back (`unqueue`).
        "steer" | "unqueue" => {
            let (bot, entry_id) = (str_arg(&b, "botId")?, str_arg(&b, "entryId")?.to_owned());
            let queued = hub
                .store
                .entry(&entry_id)
                .filter(|e| e.bot_id == bot && e.kind == EntryKind::User.as_str() && e.data["status"] == "queued");
            if queued.is_none() {
                bail!("that message isn't waiting any more");
            }
            let cmd = if method == "steer" { Cmd::Steer { entry_id } } else { Cmd::Unqueue { entry_id } };
            hub.send_cmd(bot, cmd)?;
            json!({})
        }
        "switchBack" => {
            hub.send_cmd(str_arg(&b, "botId")?, Cmd::SwitchBack)?;
            json!({})
        }
        "retryDeliverySave" => {
            hub.send_cmd(str_arg(&b, "botId")?, Cmd::RetryDeliverySave)?;
            json!({})
        }
        "guideDelivery" => {
            crate::chat::group::guide(hub, str_arg(&b, "deliveryId")?, str_arg(&b, "activeDeliveryId")?).await?;
            json!({})
        }
        "groupMemberActivity" => {
            let result = hub.store.latest_member_delivery(str_arg(&b, "roomId")?, str_arg(&b, "botId")?)?;
            let entry = result.as_ref().and_then(|(card, _)| hub.store.entry(card));
            json!({"entry":entry,"deliveryId":result.map(|(_, id)| id)})
        }
        "groupDeliveryResult" => {
            let room = str_arg(&b, "roomId")?;
            let id = str_arg(&b, "resultId")?;
            let entry = hub
                .store
                .entry(id)
                .filter(|entry| {
                    entry.bot_id == room
                        && entry.kind == "agent"
                        && entry.data["final"] == true
                        && entry.data["removed"] != true
                        && entry.data["deliveryId"].as_str().is_some_and(|delivery| {
                            hub.store.delivery(delivery).is_ok_and(|delivery| {
                                delivery.is_some_and(|d| {
                                    d.room_id == room
                                        && (d.status == crate::store::deliveries::Status::Completed
                                            || (d.status == crate::store::deliveries::Status::Failed
                                                && entry.data["localTask"] == true)
                                            || (entry.data["review"].is_object()
                                                && matches!(
                                                    d.source_kind.as_str(),
                                                    crate::store::deliveries::PRODUCE
                                                        | crate::store::deliveries::REVIEW
                                                )))
                                })
                            })
                        })
                })
                .ok_or_else(|| anyhow!("Delivery result is no longer available"))?;
            // 摘要与快照均归属已鉴权的同一投递，允许冷历史详情直接下载。
            let evidence =
                entry.data["localTaskEvidenceId"].as_str().and_then(|id| hub.store.entry(id)).filter(|file| {
                    file.bot_id == room
                        && file.kind == "agent"
                        && file.data["final"] == true
                        && file.data["removed"] != true
                        && file.data["deliveryId"] == entry.data["deliveryId"]
                });
            // 验收证据附在已鉴权结果上，复用现有客户端的历史下载入口。
            let evidence = evidence.or_else(|| {
                (entry.data["review"].is_object()
                    && entry.data["files"].as_array().is_some_and(|files| !files.is_empty()))
                .then(|| entry.clone())
            });
            let mut result = json!({"entry":entry});
            if let Some(evidence) = evidence {
                result["evidence"] = json!(evidence);
            }
            result
        }
        "retryDelivery" => {
            let id = str_arg(&b, "deliveryId")?;
            check_host_task_control(hub, caller, id)?;
            let delivery = hub.retry_delivery(id)?;
            crate::chat::group::ensure_runner(hub, &delivery.room_id);
            json!({"delivery":delivery})
        }
        "privateGroupHandoff" => {
            let bot = str_arg(&b, "botId")?;
            let entry = hub
                .store
                .entry(str_arg(&b, "entryId")?)
                .filter(|e| e.bot_id == bot && e.data["handoff"]["reason"] == "groupCapacity")
                .ok_or_else(|| anyhow!("This private handoff is no longer available"))?;
            json!({"entry":entry})
        }
        "groupResourceUsage" => {
            super::files::group_usage(hub, str_arg(&b, "roomId")?, matches!(caller, Caller::Local)).await?
        }
        "botWorkspaceUsage" => {
            super::files::bot_workspace(hub, str_arg(&b, "botId")?, matches!(caller, Caller::Local)).await?
        }
        "groupWorkspaceUsage" => {
            super::files::group_workspaces(hub, str_arg(&b, "roomId")?, matches!(caller, Caller::Local)).await?
        }
        "groupSessionContexts" => hub.store.group_session_contexts(str_arg(&b, "roomId")?)?,
        "setGroupContextBasis" => {
            let room = str_arg(&b, "roomId")?;
            let basis = b["basis"].as_u64().context("basis is required")?;
            hub.store.set_group_context_basis(room, basis)?;
            hub.emit_bot(room);
            hub.store.group_session_contexts(room)?
        }
        "prepareGroupMemberSession" | "confirmGroupMemberSession" => {
            let room = str_arg(&b, "roomId")?.to_owned();
            let bot = str_arg(&b, "botId")?;
            let confirmed = method == "confirmGroupMemberSession";
            let revision = confirmed.then(|| str_arg(&b, "revision").map(str::to_owned)).transpose()?;
            let text = confirmed.then(|| str_arg(&b, "text").map(str::to_owned)).transpose()?;
            let (reply, recv) = tokio::sync::oneshot::channel();
            hub.send_cmd(bot, Cmd::MemberSession { room, revision, text, reply })?;
            recv.await??
        }
        "groupHandoff" | "confirmGroupHandoff" => {
            let id = str_arg(&b, "deliveryId")?;
            let d = hub.store.delivery(id)?.ok_or_else(|| anyhow!("unknown delivery"))?;
            let handoff = hub
                .store
                .group_handoff(id)?
                .filter(|handoff| handoff.slot.is_some())
                .ok_or_else(|| anyhow!("请到机器人私聊审阅共享会话的摘要"))?;
            if method == "confirmGroupHandoff" {
                let text = str_arg(&b, "text")?;
                let revision = str_arg(&b, "revision")?;
                hub.group_handoff_update(|| {
                    Ok(((), hub.store.decide_group_handoff(id, false, true, revision, Some(text))?))
                })?;
                hub.emit_bot(&d.target_bot_id);
                crate::chat::group::wake(hub, Some(&d.target_bot_id));
                json!({})
            } else {
                anyhow::ensure!(d.status == crate::store::deliveries::Status::Queued, "原派工已结束");
                json!({"text":handoff.text, "phase":handoff.phase, "revision":handoff.revision})
            }
        }
        "sessionHistory" | "deleteOldSession" => {
            let bot = str_arg(&b, "botId")?;
            let room = b["roomId"].as_str().map(str::to_owned);
            let delete =
                (method == "deleteOldSession").then(|| str_arg(&b, "historyId").map(str::to_owned)).transpose()?;
            let (reply, recv) = tokio::sync::oneshot::channel();
            hub.send_cmd(bot, Cmd::SessionHistory { room, delete, reply })?;
            recv.await??
        }
        "sessionHistoryMessages" => {
            hub.store.old_session_messages(str_arg(&b, "botId")?, b["roomId"].as_str(), str_arg(&b, "historyId")?)?
        }
        "botSessionUsage" => {
            let id = str_arg(&b, "botId")?;
            let row = hub
                .store
                .bot(id)?
                .filter(|row| !row.deleted && !row.config.is_group())
                .ok_or_else(|| anyhow!("unknown bot"))?;
            let usage =
                row.session_id.as_deref().map(|sid| hub.store.main_context_usage(&row.config, sid)).transpose()?;
            let (used, size) = usage.unwrap_or_default();
            json!({"hasSession": row.session_id.is_some(), "used": used, "size": size,
                "attempts": hub.store.recent_bot_usage(id)?})
        }
        "prepareHandoff" => {
            let (reply, receive) = tokio::sync::oneshot::channel();
            hub.send_cmd(str_arg(&b, "botId")?, Cmd::PrepareHandoff(reply))?;
            json!({"entry": receive.await??})
        }
        "setDeliveryPaused" => {
            // 群、投递和回合必须同时匹配，过期控件无法停掉后续工作。
            let started_at = b["startedAt"].as_i64().ok_or_else(|| anyhow!("missing delivery start time"))?;
            let paused = b["paused"].as_bool().ok_or_else(|| anyhow!("missing paused state"))?;
            let id = str_arg(&b, "deliveryId")?;
            check_host_task_control(hub, caller, id)?;
            hub.set_delivery_paused(str_arg(&b, "botId")?, id, started_at, paused)?;
            json!({})
        }
        "newSession" => {
            let mode = b["mode"].as_str().unwrap_or("after");
            anyhow::ensure!(["after", "immediate", "cancel"].contains(&mode), "invalid session switch mode");
            hub.send_cmd(str_arg(&b, "botId")?, Cmd::SessionSwitch { mode: mode.into() })?;
            json!({})
        }
        "memory" | "memoryFile" => crate::chat::memory::call(hub, method, &b).await?,
        "library" => crate::chat::library::list(hub, str_arg(&b, "botId")?)?,
        "readArtifact" | "renameArtifact" => crate::chat::artifacts::api(hub, method, &b).await?,
        "editHandoff" | "keepConversation" | "startHandoff" => {
            let id = str_arg(&b, "entryId")?;
            let entry = hub
                .store
                .entry(id)
                .filter(|entry| entry.data["handoff"].is_object())
                .ok_or_else(|| anyhow!("no such card"))?;
            let (reply, receive) = tokio::sync::oneshot::channel();
            hub.send_cmd(&entry.bot_id, Cmd::UpdateHandoff { method: method.into(), body: b, reply })?;
            let result = receive.await??;
            if method == "startHandoff" && entry.data["groupDeliveryId"].is_string() {
                hub.emit_bot(&entry.bot_id);
                crate::chat::group::wake(hub, Some(&entry.bot_id));
            }
            result
        }
        "react" => {
            let e = hub.react(str_arg(&b, "entryId")?, str_arg(&b, "emoji")?)?;
            json!({"entry": e})
        }
        "respondPermission" => {
            let entry_id = str_arg(&b, "entryId")?;
            let e = hub.store.entry(entry_id).ok_or_else(|| anyhow!("unknown card"))?;
            let option_id = b["optionId"].as_str().map(str::to_owned);
            // A card in a group belongs to the bot that asked.
            let bot = e.data["author"].as_str().unwrap_or(&e.bot_id);
            hub.send_cmd(bot, Cmd::Permission { entry_id: entry_id.to_owned(), option_id })?;
            json!({})
        }
        _ => return Ok(ControlFlow::Continue(b)),
    }))
}

/// 已配对设备可以看原卡，启动或继续 Host 程序仅允许本机。
fn check_host_task_control(hub: &Hub, caller: &Caller, id: &str) -> Result<()> {
    if !matches!(caller, Caller::Local) && hub.store.delivery(id)?.is_some_and(|d| d.is_host_task()) {
        return Err(super::devices::Forbidden.into());
    }
    Ok(())
}
