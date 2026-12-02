//! Starting a turn and wrapping it up: final reply, notices, the reply to a requesting bot or room, alerts and memory.

use super::{Actor, Conn, Done, Instructions, NoticeStyle, Queued, Reacted, Seg, inflight_key};
use crate::agent::acp::{self, Incoming};
use crate::analytics::{self, TurnOutcome, TurnSource};
use crate::chat::context::{self, Snapshot};
use crate::chat::memory;
use crate::hub::BotStatus;
use crate::remote::push::{self, AlertKind};
use crate::store::{Lane, now_ms};
use anyhow::{Result, anyhow};
use serde_json::json;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Leads a `<bot-profile>` sent again after a compaction, so the agent drops an older copy it may still hold.
const PROFILE_AGAIN: &str = "Your context was summarized. This is your full, current profile and memory; it replaces any earlier bot profile in this conversation.";

impl Actor {
    /// This session's frozen instructions (reads memory files when re-rendering).
    pub(super) async fn snapshot(&self, session: &str) -> Result<Snapshot> {
        let (hub, cfg, session) = (self.hub.clone(), self.cfg.clone(), session.to_owned());
        tokio::task::spawn_blocking(move || context::resolve(&hub.store, &cfg, &session)).await?
    }

    /// The prompt for `text` in session `sid`: what the agent should hear first (its profile, a handoff, a memory
    /// change) and after (a profile update, how to share files).
    /// 按执行来源组合提示词，派工不追加私聊用户专用提醒。
    async fn compose(&mut self, sid: &str, text: &str) -> Result<String> {
        let instructions = self.conn.as_ref().map_or(Instructions::FirstMessage, Conn::instructions);
        let mut snapshot = self.snapshot(sid).await?;
        // Sessions whose frozen instructions predate send_file or artifacts hear about them each turn.
        let remind_files = !snapshot.system.contains("send_file");
        let remind_artifacts = !snapshot.system.contains("publish_artifact");
        let mut prompt = context::turn_prompt(&self.cfg.backend, self.cfg.computer, text);
        // The user's handoff first, then what the fallback chain carries in.
        for first in self.take_prompt_carry().into_iter().flatten() {
            prompt = format!("{first}\n\n{prompt}");
        }
        // A compaction may have dropped the profile the session's first message carried.
        let resend = instructions == Instructions::FirstMessage && self.profile_resend.remove(sid);
        if snapshot.unprompted || resend {
            // The instructions reaching the agent now hold memory as it was when they were rendered.
            memory::opened(&self.hub.store, &self.cfg.id, sid, &snapshot.memory)?;
        }
        if let Some((notice, revision)) = memory::change_notice(&self.hub.store, &self.cfg, sid) {
            prompt = format!("{notice}\n\n{prompt}");
            self.turn_memory_revision = revision;
        }
        // A prompt that failed may never have reached the agent: the instructions stay owed until one succeeds.
        self.session_fresh = false;
        if snapshot.unprompted {
            self.first_prompt = Some(snapshot.clone());
        }
        if snapshot.unprompted && instructions == Instructions::FirstMessage {
            prompt = format!("<bot-profile>\n{}\n</bot-profile>\n\n{prompt}", snapshot.system);
        } else if resend {
            context::mark_announced(&self.hub.store, &self.cfg.id, &snapshot, snapshot.system_identity.clone())?;
            snapshot.announced = snapshot.system_identity.clone();
            prompt = format!("<bot-profile>\n{PROFILE_AGAIN}\n\n{}\n</bot-profile>\n\n{prompt}", snapshot.system);
        }
        if let Some((update, identity)) = context::profile_update(&self.hub.store, &snapshot, &self.cfg) {
            prompt = format!("{prompt}\n\n{update}");
            self.announce = Some((snapshot, identity));
        }
        let own_chat = self.active_delivery.is_none() && self.active_request.is_none() && self.active_routine.is_none();
        if remind_files && own_chat {
            prompt.push_str("\n\n[Codync: send_file(path, name?) shares any regular file up to 100 MiB as a downloadable card. Use it instead of sending a local path.]");
        }
        if remind_artifacts && own_chat {
            prompt.push_str("\n\n[Codync: for a report, plan, tracker or dashboard the user will come back to, write one self-contained HTML file and publish_artifact(path, title) instead of a long message. To change it, edit a copy of its HTML (list_artifacts) and publish_artifact(path, artifact: its id).]");
        }
        Ok(prompt)
    }

    /// 为消息或委派启动一次执行尝试，重置来源输出并观测启动失败与回退。
    pub(super) async fn start_turn(
        &mut self,
        lane: Lane,
        entry_ids: &[String],
        text: &str,
        hidden: bool,
        done_tx: &mpsc::UnboundedSender<Done>,
    ) -> Result<()> {
        // A routine run keeps the turn its notice took when it began (`Routines::begin`).
        let run_turn = self
            .active_routine
            .as_ref()
            .and_then(|id| self.hub.store.entry(&crate::routines::notice_id(id)))
            .map(|e| e.turn)
            .filter(|t| *t > 0);
        let turn = entry_ids.last().and_then(|id| self.hub.store.entry(id)).map_or_else(
            || {
                run_turn.unwrap_or_else(|| {
                    self.hub.store.max_turn(&lane.chat) + i64::from(self.source() != TurnSource::User)
                })
            },
            |e| e.turn,
        );
        // 等会话准备完成再标记交接任务已派发，Host 重启仍可恢复待发送内容。
        let carries_handoff = !hidden && self.handoff.is_some();
        if !carries_handoff {
            self.mark_user_messages(entry_ids);
        }
        self.lane = lane.clone();
        self.turn = Some(turn);
        // Only the user's own words feed memory: not another bot's, a room's or a routine's.
        let from_user = !hidden && self.source() == TurnSource::User;
        self.turn_text = from_user.then(|| text.to_owned());
        self.turn_entries = if from_user { entry_ids.to_vec() } else { Vec::new() };
        // A room turn answers the user's message in the room; another turn, the messages it was given.
        // 群投递沿用来源事件的语音归属，但不把派工 prompt 当作用户原话喂给记忆。
        let delivery_source = self.active_delivery.as_ref().and_then(|active| {
            active.delivery.batch_root_id.clone().or_else(|| active.delivery.source_entry_id.clone())
        });
        let answered = if let Some(source) = delivery_source.as_ref() {
            std::slice::from_ref(source)
        } else {
            self.turn_entries.as_slice()
        };
        let opens = self.prompt_call.take().filter(|call| crate::chat::calls::is_live(&self.hub.store, call));
        self.turn_call = crate::chat::calls::of_turn(&self.hub.store, answered).or(opens);
        self.turn_memory_revision.clear();
        self.announce = None;
        self.first_prompt = None;
        self.stop_requested = false;
        self.stopped_user_entry = None;
        self.cancel_deadline = None;
        let team_turn = if self.group_compaction.is_some() {
            crate::chat::team::Turn::Maintenance
        } else if let Some(active) = &self.active_delivery {
            crate::chat::team::Turn::Delivery {
                room: active.delivery.room_id.clone(),
                id: active.delivery.id.clone(),
                isolated: active.isolated,
            }
        } else if self.active_request.is_some() {
            crate::chat::team::Turn::Request
        } else {
            crate::chat::team::Turn::Chat(self.reply_hops.unwrap_or(0))
        };
        self.hub.team.start_turn(&self.cfg.id, team_turn);
        self.exit_tail = None;
        self.seg = Seg::None;
        self.tools.clear();
        self.plan_entry = None;
        self.last_text = None;
        // fallback 的失败片段只留 trace，不能成为下一模型 attempt 的最终回复或派生派工。
        if let Some(active) = self.active_delivery.as_mut() {
            active.reset_output();
        }
        self.sent.clear();
        self.reacted = Reacted::No;
        self.joined = false;
        self.files.summary = None;
        self.files.cancel();
        if hidden {
            self.hidden_turn();
        } else {
            self.relay_turn(&lane, entry_ids, text).await;
        }
        // relay_turn 已选定执行器，先固定尝试身份，再进入可能失败的会话初始化。
        self.begin_usage();
        // 群投递由持久投递表恢复，started 不重放；私聊 inflight 不承载群执行。
        // 私聊回信的恢复点由队列和消费操作一起提交，尚未送出时只恢复待送回复。
        self.set_inflight(
            !carries_handoff
                && self.group_compaction.is_none()
                && self.active_request.is_none()
                && self.active_delivery.is_none()
                && self.active_routine.is_none()
                && !self.active_prompt
                && self.starting_replies.is_none(),
        );
        // A message the host wrote in the user's place (`from: host`) isn't the user asking.
        let typed = |id: &&String| self.hub.store.entry(id).is_some_and(|e| e.data["from"] != "host");
        let message = if from_user { entry_ids.iter().rev().find(typed).cloned() } else { None };
        self.hub.set_runtime(&self.id(), |r| {
            r.status = BotStatus::Working;
            r.activity = match (self.compacting.is_some(), hidden) {
                (true, _) => "Summarizing the earlier conversation…",
                (false, true) => "Picking up where it left off…",
                (false, false) => "Starting…",
            }
            .into();
            r.started_at = Some(now_ms());
            r.lane = Some(lane.clone());
            r.message = message;
            r.guiding_delivery_id = None;
        });

        // Memory files changed since (in an editor, say) reach the opening or the next notice.
        let (hub, cfg) = (self.hub.clone(), self.cfg.clone());
        let _ = tokio::task::spawn_blocking(move || memory::files::scan(&hub, &cfg)).await;
        let slot = self.slot();
        self.ensure_turn_session(slot.as_deref()).await?;
        if !hidden {
            self.carry_in();
        }
        let session = self.turn_session.clone();
        self.hub.set_runtime(&self.id(), |r| r.session.clone_from(&session));
        if let Some(sid) = session {
            self.sync_mode(&sid).await?;
            self.sync_fast_mode(&sid).await;
        }
        if hidden && self.session_fresh && self.group_compaction.is_some() {
            // 无法重载旧 sid 时新会话无须整理；必须结束维护标记，原投递仍 queued。
            self.finish_group_compaction(&Err(anyhow!("context maintenance skipped after session reload failed")));
            return Ok(());
        }
        if hidden && self.session_fresh {
            // A new session must never silently repeat an interrupted routine, and has nothing to compact.
            self.compacting = None;
            self.raw_prompt = false;
            // 没有真正恢复会话的尝试也须记录未知消费，不能被下一回合覆盖。
            self.record_usage(&Ok(json!({"stopReason": "session_unavailable"})));
            self.finish_routine(
                crate::routines::Status::Interrupted,
                Some("The agent could not reload this run's saved session".into()),
                None,
            );
            self.turn = None;
            if self.routine_completion.is_none() {
                self.set_inflight(false);
            }
            self.hub.team.end_turn(&self.cfg.id);
            self.hub.set_runtime(&self.id(), |r| {
                r.status = BotStatus::Idle;
                r.activity = String::new();
                r.started_at = None;
                r.lane = None;
                r.message = None;
                r.session = None;
            });
            return Ok(());
        }
        // Session-start chatter (banners, command lists) isn't part of the reply.
        // Some adapters (pi-acp) send it on a timer right after session/new.
        if self.session_fresh {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        // Requests that came in before this turn: a permission gets the answer it would have had a moment ago.
        while let Some(inc) = self.conn.as_mut().and_then(|c| c.rx.try_recv().ok()) {
            if let Incoming::Request { id, method, params } = inc {
                self.answer_outside_turn(id, &method, &params).await;
            }
        }
        let sid = self.turn_session.clone().ok_or_else(|| anyhow!("no session"))?;
        // 普通群共用会话，但群派工不会收到用户刚刚编辑的私聊摘要。
        let private_handoff_key = (from_user && lane == Lane::main(&self.cfg.id))
            .then(|| crate::store::deliveries::handoff::private_key(&self.cfg.id));
        let private_handoff = private_handoff_key
            .as_deref()
            .and_then(|key| self.hub.store.kv_get(key))
            .map(crate::store::deliveries::handoff::private_text);
        let private_prompt = private_handoff.as_ref().map(|summary| format!(
            "<session-handoff>\nThe user's private handoff from the previous session.\n{summary}\n</session-handoff>\n\n{text}"
        ));
        self.private_group_summary_key = private_handoff.as_ref().and(private_handoff_key);
        let text = self.group_prompt(&sid, private_prompt.as_deref().unwrap_or(text));
        let prompt =
            if std::mem::take(&mut self.raw_prompt) { text.into_owned() } else { self.compose(&sid, &text).await? };
        self.hub.set_runtime(&self.id(), |r| r.activity = "Thinking…".into());
        self.retire_delivery_session(&sid).await;
        // 归档可能等待执行器。发送原任务前再检查是否被用户停止或撤销。
        self.commit_delivery_start()?;
        let acp = self.conn.as_ref().ok_or_else(|| anyhow!("agent not running"))?.acp.clone();
        let params = json!({
            "sessionId": sid,
            "prompt": [{"type": "text", "text": prompt}],
        });
        if let Some(id) = &self.active_routine {
            self.hub.routines.mark_started(&self.hub.store, id)?;
            self.set_inflight(true);
        }
        // From here what changes in its memory folders is the bot's, however it changed them.
        if self.group_compaction.is_none() {
            // 维护没有用户或业务来源，也不能成为文件记忆变更的归属回合。
            memory::turns::begin_turn(&self.cfg.id, &sid, self.hub.runtime(&self.cfg.id).message);
        }
        if carries_handoff && self.starting_replies.is_none() {
            // 写入 ACP 前为防止未知执行被自动重放，按普通 in-flight 回合处理。
            self.mark_user_messages(entry_ids);
            self.set_inflight(true);
        }
        if let Some(request) = self.active_request.as_mut() {
            request.mark_started()?;
        }
        if let Some(entries) = &self.starting_replies {
            // 本机事务与 ACP 写入无法原子化。发送前先确认恢复边界，写入结果不明时只恢复会话，
            // 不重送整份回复；事务失败则不向代理发送。
            self.hub.store.consume_local_replies(
                entries,
                Some((&self.cfg.id, &inflight_key(&self.cfg.id), &now_ms().to_string())),
            )?;
            self.starting_replies = None;
        }
        #[cfg(target_os = "macos")]
        self.prepare_visual_image_delivery(&sid);
        // Written before this returns, so a Stop right after is sent after the prompt.
        let answer = acp.send("session/prompt", params).await?;
        self.usage_event(crate::store::turn_usage::UsageEvent::Prompt);
        if let Some(active) = &self.active_delivery {
            if let Some(revision) = &active.member_summary_revision
                && let Err(error) =
                    self.hub.store.consume_member_group_summary(&self.cfg.id, &active.delivery.room_id, revision)
            {
                tracing::warn!(%error, "couldn't acknowledge the member handoff summary");
            }
            self.delivery_handoff_sent(&active.delivery.id);
        }
        // 只有 prompt 已送达且适配器支持回合内注入，客户端才提供引导按钮。
        if let Some(active) = self.active_delivery.as_ref()
            && self.conn.as_ref().is_some_and(|conn| conn.sessions.steering)
        {
            self.hub.set_runtime(&self.cfg.id, |r| r.guiding_delivery_id = Some(active.delivery.id.clone()));
        }
        if !self.turn_memory_revision.is_empty()
            && let Err(error) = memory::mark_announced(&self.hub.store, &self.cfg.id, &sid, &self.turn_memory_revision)
        {
            tracing::warn!(%error, "could not acknowledge memory update notice");
        }
        let done_tx = done_tx.clone();
        tokio::spawn(async move {
            let _ = done_tx.send(answer.response().await.and_then(acp::codebuddy::prompt_result));
        });
        Ok(())
    }

    /// 收尾时撤回视觉会话，保留私聊回复精确来源和群投递结果。
    pub(super) fn finish_turn(&mut self, done: &Done) {
        if self.turn.is_none() {
            return;
        }
        if self.group_compaction.is_some() {
            self.finish_group_compaction(done);
            return;
        }
        // 先撤回会话，下一回合不能接续上一次验收。
        self.hub.sandbox_visual.cancel(&self.hub, &self.cfg.id);
        // 写库失败时从仍在内存的流缓冲保留完整结果，不从可能滞后的 entry 重建。
        let delivery_text = self.active_delivery.as_ref().and_then(super::delivery::ActiveDelivery::reply_text);
        self.after_turn(done);
        // The bot's own edits to its memory files, checked and shown in the chat it made them from.
        memory::turns::scan_after_turn(self.hub.clone(), self.cfg.clone());
        if let (Some(conn), Some(sid)) = (self.conn.as_mut(), &self.turn_session)
            && let Some(used) = conn.loaded.get_mut(sid)
        {
            *used = Instant::now();
        }
        let paused_delivery = self.delivery_held_after_pause();
        // 持久暂停可能先于 actor 收到取消命令，旧回合仍应按中断清理。
        self.stop_requested |= paused_delivery;
        let stopped = self.stop_requested || matches!(&done, Ok(v) if v["stopReason"] == "cancelled");
        if !stopped && matches!(&done, Ok(v) if v["stopReason"] == "end_turn") {
            self.confirm_group_material();
        }
        self.close_attempt(stopped || done.is_err());
        let mut final_text = None;
        let mut reply_entry = None;
        let routine = self.active_routine.is_some();
        let grouped = self.active_delivery.is_some() || routine;
        let delegated = self.active_request.is_some();
        let sent = std::mem::take(&mut self.sent);
        let reacted = std::mem::take(&mut self.reacted);
        if !sent.is_empty() {
            final_text = Some(sent.join("\n\n"));
        }
        // The bot talked through send_message, or a reaction (or one it held back) was its whole reply: what it wrote
        // stays in the trace. With a message that joined the turn, either may have answered only what came before it.
        if !self.joined && (!sent.is_empty() || !matches!(reacted, Reacted::No)) {
            self.last_text = None;
        }
        if let Some(id) = self.last_text.take().filter(|_| !stopped)
            && let Some(mut e) = self.hub.store.entry(&id)
        {
            let text = e.data["text"].as_str().map(str::to_owned);
            // A pass stays in the trace: neither a room nor the user sees it (a bot request's reply goes back as it is).
            if delegated || !text.as_deref().is_none_or(crate::chat::group::is_pass) {
                // A bot request's answer belongs to the bot that sent it and the exchange notice.
                if !delegated && self.active_delivery.is_none() {
                    e.data["final"] = true.into();
                    self.hub.set_entry(&id, &e.data);
                }
                if delegated {
                    reply_entry = Some(e);
                }
                final_text = text;
            }
        }
        if let Some(text) = delivery_text.clone().filter(|_| !stopped) {
            final_text = Some(text);
        }
        let file_summary = self.files.summary.take();
        let published_file = file_summary.is_some();
        // 文件元数据只能用于表示交付成功；群聊文件名不能冒充正文参与 @ 路由。
        if final_text.is_none() && self.active_delivery.is_none() {
            final_text = file_summary;
        }
        let stop_reason = match &done {
            Ok(v) => v["stopReason"].as_str().unwrap_or("end_turn").to_owned(),
            Err(_) => "error".into(),
        };
        match (&done, stop_reason.as_str()) {
            (Err(e), _) if !self.stop_requested => {
                let tail = self.exit_tail.take().filter(|t| !t.is_empty());
                if !self.invite_sign_in(e) {
                    let detail = tail.map(|t| format!("\n\n{}", acp::truncate(&t, 1200))).unwrap_or_default();
                    self.failure_notice(e, &format!("The agent failed: {e}{detail}"), "error");
                }
            }
            // A stopped turn says so even when its agent still ended it normally: its reply is withheld above.
            _ if paused_delivery => {} // 群内已有单任务暂停状态，无需插入通用停止提示。
            (_, "cancelled") | (Err(_), _) => self.stop_notice("Stopped.", "cancelled"),
            (Ok(_), _) if self.stop_requested => self.stop_notice("Stopped.", "cancelled"),
            (_, "max_tokens") => self.stop_notice("The agent hit its output limit.", "max_tokens"),
            (_, "max_turn_requests") => {
                self.stop_notice("The agent hit its step limit for this turn.", "max_turn_requests");
            }
            (_, "refusal") => self.stop_notice("The agent declined to continue.", "refusal"),
            (Ok(_), "end_turn") if !stopped => crate::market::agent_sign_in::answered(&self.hub, &self.cfg.backend),
            _ => {}
        }
        if let Some(id) = self.stopped_user_entry.take() {
            // 停止确认后才发布来源，即使用户的点击领先于客户端收到停止提示。
            let result = self.hub.transcript_update(|| {
                let entry = self.hub.store.mark_stopped_message(&self.cfg.id, &id)?;
                Ok(((), entry.into_iter().collect()))
            });
            if let Err(error) = result {
                tracing::warn!(%error, "couldn't record stopped message");
            }
        }
        let failure = done.as_ref().err().filter(|_| !self.stop_requested);
        let failed = failure.is_some();
        self.report_turn(stopped, failure, &stop_reason);
        if done.is_ok() && stop_reason == "end_turn" {
            self.agent_answered();
        }
        let reply = if stopped {
            Err(anyhow!("recipient was stopped; partial work may have happened"))
        } else if stop_reason != "end_turn" {
            Err(anyhow!("recipient did not finish ({stop_reason}); partial work may have happened"))
        } else {
            final_text
                .clone()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| anyhow!("recipient finished without a text reply"))
        };
        if routine {
            let (status, detail) = if self.routine_timed_out {
                (
                    crate::routines::Status::Failed,
                    Some("Routine exceeded its execution time limit; its agent process was stopped".into()),
                )
            } else if stopped {
                (crate::routines::Status::Cancelled, Some("Stopped by user".into()))
            } else if failed || stop_reason != "end_turn" {
                (
                    crate::routines::Status::Failed,
                    Some(format!("Routine did not finish ({stop_reason}); inspect the run conversation")),
                )
            } else {
                (crate::routines::Status::Succeeded, None)
            };
            let text = (status == crate::routines::Status::Succeeded).then(|| final_text.clone()).flatten();
            self.finish_routine(status, detail, text);
        }
        // 完成事务同时保存最终回复、终态和派生投递；取消后的迟到结果不派生任务。
        let delivery_status = if stopped {
            crate::store::deliveries::Status::Cancelled
        } else if failed || stop_reason != "end_turn" {
            crate::store::deliveries::Status::Failed
        } else if !published_file && final_text.as_deref().is_none_or(crate::chat::group::is_pass) {
            crate::store::deliveries::Status::NoReply
        } else {
            crate::store::deliveries::Status::Completed
        };
        self.record_usage_outcome(
            done,
            self.active_delivery.is_some() && delivery_status == crate::store::deliveries::Status::NoReply,
        );
        // 文件成功不把隐藏的 pass 提示提升为可见群正文；普通无文件回合保留原有 trace 语义。
        let delivery_reply = final_text.clone().or(delivery_text);
        let delivery_reply = if published_file {
            delivery_reply.filter(|text| !crate::chat::group::is_pass(text))
        } else {
            delivery_reply
        };
        self.finish_delivery(
            delivery_status,
            delivery_reply,
            (stopped || failed).then(|| format!("turn ended: {stop_reason}")),
        );
        self.complete_request(reply, stopped, reply_entry.as_ref());
        self.turn = None;
        self.reply_hops = None;
        self.reply_requests.clear();
        // A call's opening is heard on the call: no alert.
        let opening = std::mem::take(&mut self.active_prompt);
        if self.routine_completion.is_none() {
            self.set_inflight(false);
        }
        // The message reached the agent: the profile update it carried is now known to it.
        if let (Ok(_), Some((snapshot, identity))) = (&done, self.announce.take())
            && let Err(error) = context::mark_announced(&self.hub.store, &self.cfg.id, &snapshot, identity)
        {
            tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't record the profile update");
        }
        if let (Ok(_), Some(sent)) = (&done, self.first_prompt.take())
            && let Err(error) = context::mark_prompted(&self.hub.store, &self.cfg.id, &sent)
        {
            tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't record the delivered instructions");
        }
        if let (Some(user), Some(agent), "end_turn") = (self.turn_text.take(), &final_text, stop_reason.as_str()) {
            let turn = crate::chat::naming::Turn { user, agent: agent.clone() };
            let _ = self.dreamer.send(memory::DreamEvent::Turn(turn));
        }
        self.hub.set_runtime(&self.id(), |r| {
            r.status = if failed || r.storage_error.is_some() { BotStatus::Error } else { BotStatus::Idle };
            r.activity = r.storage_error.clone().unwrap_or_default();
            r.started_at = None;
            if r.storage_error.is_none() {
                r.lane = None;
            }
            r.message = None;
            r.session = None;
        });
        self.hub.team.end_turn(&self.cfg.id);
        // A room turn's news comes from the group once the room is done (see `group`).
        let more = self.queue.iter().any(|q| matches!(q, Queued::User { .. }));
        // It held back its only answer, a reaction: it said nothing, so there is nothing to tell either.
        let held_back = final_text.is_none() && matches!(reacted, Reacted::Refused);
        if !self.stop_requested
            && !delegated
            && !grouped
            && !opening
            && let Some(kind) = turn_alert(failed, &stop_reason, more || held_back)
        {
            let body = final_text.unwrap_or_else(|| match (kind, reacted) {
                (AlertKind::Done, Reacted::With(emoji)) => format!("Reacted {emoji} to your message"),
                (AlertKind::Done, _) => "Finished.".into(),
                _ => "The agent didn't finish.".into(),
            });
            push::notify(&self.hub, &self.cfg, None, &self.cfg.name, &body, kind);
        }
    }
}

impl Actor {
    /// Says why the running turn ended early; `stopReason` tells scripts (`codync-host send`) without the words.
    fn stop_notice(&self, text: &str, reason: &str) {
        self.notice_data(json!({"text": text, "style": NoticeStyle::Info, "stopReason": reason}));
    }

    /// Ends what an attempt left open: file shares, the last text, unanswered permission cards (they can't be
    /// answered after the turn) and tool calls the agent never closed out (they'd spin forever in the trace).
    pub(super) fn close_attempt(&mut self, failed: bool) {
        self.files.cancel();
        self.flush(true);
        self.seg = Seg::None;
        let client = self.conn.as_ref().map(|c| c.acp.clone());
        for (id, answer) in self.perms.drain() {
            if let Some(mut e) = self.hub.store.entry(&id) {
                e.data["status"] = "expired".into();
                self.hub.set_entry(&id, &e.data);
            }
            // The agent would wait on a card no one can answer any more.
            if let (super::updates::Answer::Agent(rpc_id), Some(client)) = (answer, client.clone()) {
                tokio::spawn(async move { client.respond(rpc_id, acp::permission_answer(None)).await });
            }
        }
        for entry_id in self.tools.values() {
            if let Some(mut e) = self.hub.store.entry(entry_id)
                && matches!(e.data["status"].as_str(), Some("pending" | "in_progress"))
            {
                e.data["status"] = if failed { "failed" } else { "completed" }.into();
                self.hub.set_entry(entry_id, &e.data);
            }
        }
    }

    /// `turn_finished`, while the turn's start time is still in the runtime.
    pub(super) fn report_turn(&self, stopped: bool, failure: Option<&anyhow::Error>, stop_reason: &str) {
        let outcome = if stopped {
            TurnOutcome::Stopped
        } else if failure.is_some() {
            TurnOutcome::Failed
        } else if stop_reason == "end_turn" {
            TurnOutcome::Done
        } else {
            TurnOutcome::Incomplete
        };
        let started = self.hub.runtime(&self.id()).started_at.unwrap_or_else(now_ms);
        let ms = now_ms() - started;
        analytics::turn_finished(&self.hub, &self.cfg.backend, outcome, stop_reason, failure, self.source(), ms);
    }

    /// What started the turn that is starting or running.
    /// 标识真实执行来源，群派工不计作用户消息或用户记忆。
    pub(super) fn source(&self) -> TurnSource {
        if self.group_compaction.is_some() {
            TurnSource::Host
        } else if self.active_routine.is_some() {
            TurnSource::Routine
        } else if self.active_delivery.is_some() {
            TurnSource::Group
        } else if self.active_request.is_some() || self.reply_hops.is_some() {
            TurnSource::Bot
        } else if self.active_prompt {
            TurnSource::Host
        } else {
            TurnSource::User
        }
    }
}

/// A finished turn alerts once the user's work is done: not when it's `quiet` (their next message
/// is already queued, or it said nothing on purpose). A turn that ended short of `end_turn` always
/// reports the failure.
fn turn_alert(failed: bool, stop_reason: &str, quiet: bool) -> Option<AlertKind> {
    if failed || !matches!(stop_reason, "end_turn" | "cancelled") {
        return Some(AlertKind::Failed);
    }
    (stop_reason == "end_turn" && !quiet).then_some(AlertKind::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_finished_tasks_alert() {
        assert_eq!(turn_alert(false, "end_turn", false), Some(AlertKind::Done));
        assert_eq!(turn_alert(false, "end_turn", true), None, "next message queued, or a reaction held back");
        assert_eq!(turn_alert(false, "cancelled", false), None);
        assert_eq!(turn_alert(false, "max_turn_requests", false), Some(AlertKind::Failed));
        assert_eq!(turn_alert(true, "error", true), Some(AlertKind::Failed));
    }
}
