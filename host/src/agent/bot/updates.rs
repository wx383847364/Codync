//! Agent → client: `session/update`s, permission requests and streamed text mapped onto entries.

use super::fast_mode::Listing;
use super::tool_entry::{activity, mark_bookkeeping, merge_tool_content, record_tool_content};
use super::{Actor, Reacted, Seg, SegKind};
use crate::agent::acp::{self, Incoming};
use crate::hub::BotStatus;
use crate::remote::push::{self, AlertKind};
use crate::store::{EntryKind, Permission};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Who waits for an approval card's answer.
pub(super) enum Answer {
    /// The agent's `session/request_permission`, by its JSON-RPC id.
    Agent(Value),
    /// A Codync tool (`Cmd::Approve`): true when the user allowed it.
    Codync(oneshot::Sender<bool>),
}

impl Actor {
    /// 只处理当前会话的更新，断连时停止提供引导入口。
    pub(super) async fn on_incoming(&mut self, inc: Option<Incoming>) {
        match inc {
            None | Some(Incoming::Closed { .. }) => {
                let tail = match inc {
                    Some(Incoming::Closed { stderr_tail }) => stderr_tail,
                    _ => String::new(),
                };
                self.conn = None;
                self.hub.set_runtime(&self.cfg.id, |state| state.guiding_delivery_id = None);
                // The in-flight prompt request resolves with an error; finish_turn reports it with this output.
                self.exit_tail = Some(tail);
            }
            Some(Incoming::Notification { method, params }) => {
                // Any session's, turn or not: the agent changed an option itself.
                if method == "session/update"
                    && params["update"]["sessionUpdate"] == "config_option_update"
                    && let Some(sid) = params["sessionId"].as_str()
                {
                    self.note_options(sid, &params["update"], Listing::Update);
                } else if method == "session/update"
                    && params["update"]["sessionUpdate"] == "current_mode_update"
                    && let Some(sid) = params["sessionId"].as_str()
                {
                    self.note_current_mode(sid, params["update"]["currentModeId"].as_str());
                } else if method == "session/update"
                    && params["sessionId"].as_str() == self.turn_session.as_deref()
                    && self.turn.is_some()
                {
                    self.on_update(&params["update"]).await;
                }
            }
            Some(Incoming::Request { id, method, params }) => {
                if method == "session/request_permission"
                    && self.turn.is_some()
                    && self.turn_session.as_deref().is_some_and(|sid| params["sessionId"] == sid)
                {
                    self.on_permission(id, params).await;
                } else {
                    self.answer_outside_turn(id, &method, &params).await;
                }
            }
        }
    }

    /// A request no turn handles: a permission gets `answer_background`, anything else isn't supported.
    pub(super) async fn answer_outside_turn(&self, rpc_id: Value, method: &str, params: &Value) {
        if method == "session/request_permission" {
            self.answer_background(rpc_id, params).await;
        } else if let Some(conn) = &self.conn {
            let _ = conn.acp.respond_error(rpc_id, -32601, &format!("{method} is not supported by Codync")).await;
        }
    }

    /// 将当前回合的 ACP 更新记入聊天，工具开始时划清进度与结果的边界。
    async fn on_update(&mut self, u: &Value) {
        // 原生整理的文本可能含其他聊天，只处理使用量和压缩完成事件。
        if self.group_compaction.is_some()
            && !matches!(u["sessionUpdate"].as_str(), Some("usage_update" | "compaction_update"))
        {
            return;
        }

        let turn = self.turn.unwrap_or(0);
        match u["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => {
                let content = &u["content"];
                let t = acp::content_text(content);
                self.append(SegKind::Text, &t);
                // 官方 ACP 也可返回图片，完整块作为聊天文件保留。
                if self.cfg.backend == "dsh" && content["type"] == "image" {
                    self.record_deepseek_reply(turn, content.clone()).await;
                }
                self.set_activity("Writing a reply…");
            }
            "agent_thought_chunk" => {
                let t = acp::content_text(&u["content"]);
                self.append(SegKind::Thought, &t);
                self.set_activity("Thinking…");
            }
            "tool_call" => {
                self.close_seg_for_work();
                let tool_id = u["toolCallId"].as_str().unwrap_or_default().to_owned();
                let status = u["status"].as_str().unwrap_or("pending");
                if let Some(active) = self.active_delivery.as_mut() {
                    active.note_tool(&tool_id, status);
                }
                let mut data = json!({
                    "toolCallId": tool_id,
                    "title": u["title"].as_str().unwrap_or("Tool"),
                    "toolKind": u["kind"].as_str().unwrap_or("other"),
                    "status": status,
                    "output": "",
                    "diffs": [],
                    "locations": u["locations"].clone(),
                });
                let saved = record_tool_content(&self.cfg.backend, &self.lane.chat, &mut data, u).await;
                mark_bookkeeping(&self.cfg, self.renamed(), &mut data);
                crate::chat::memory::turns::touched(&self.hub, &self.cfg, &data);
                let working = activity(&data, self.renamed()).to_owned();
                if let Some(e) = self.add(EntryKind::Tool, turn, data) {
                    if let Some(mut saved) = saved {
                        saved.commit();
                    }
                    self.publish_delivery_activity(&e);
                    self.tools.insert(tool_id, e.id);
                }
                self.set_activity(&working);
            }
            "tool_call_update" => {
                let tool_id = u["toolCallId"].as_str().unwrap_or_default();
                // 在读取工具记录前识别真实状态变化，即使记录写入失败也能划清进度边界。
                if let Some(status) = u["status"].as_str()
                    && let Some(active) = self.active_delivery.as_mut()
                    && active.tool_advanced(tool_id, status)
                {
                    active.invalidate_reply_before_pass();
                }
                let Some(mut e) = self.tools.get(tool_id).and_then(|id| self.hub.store.entry(id)) else { return };
                for (k, key) in [("title", "title"), ("kind", "toolKind"), ("status", "status")] {
                    if let Some(v) = u[k].as_str() {
                        e.data[key] = v.into();
                    }
                }
                if !u["locations"].is_null() {
                    e.data["locations"] = u["locations"].clone();
                }
                let saved = record_tool_content(&self.cfg.backend, &self.lane.chat, &mut e.data, u).await;
                mark_bookkeeping(&self.cfg, self.renamed(), &mut e.data);
                crate::chat::memory::turns::touched(&self.hub, &self.cfg, &e.data);
                let working = (e.data["status"] == "in_progress").then(|| activity(&e.data, self.renamed()).to_owned());
                if let Some(updated) = self.hub.set_entry(&e.id, &e.data) {
                    if let Some(mut saved) = saved {
                        saved.commit();
                    }
                    self.publish_delivery_activity(&updated);
                }
                if let Some(working) = working {
                    self.set_activity(&working);
                }
            }
            "compaction_update" => {
                if let Some(conn) = self.conn.as_mut() {
                    conn.reports_compaction = true;
                }
                // Claude's adapter carries the summary on one of its completed updates.
                if u["status"] == "completed" {
                    let summary = acp::content_text(&u["summary"]);
                    self.compacted(
                        u["compactionId"].as_str().unwrap_or_default(),
                        (!summary.trim().is_empty()).then_some(summary),
                    );
                }
            }
            "usage_update" => {
                let info = &u["_meta"]["_claude/rateLimit"];
                if info.is_object() {
                    crate::usage::ingest_claude_rate_limit(&self.hub, info);
                }
                if let Some(used) = u["used"].as_u64() {
                    self.track_usage(used, u["size"].as_u64().unwrap_or(0));
                }
            }
            "plan" => {
                // 保存计划的来源投递，供整理后恢复未完成步骤。
                let mut data = json!({"entries": u["entries"].clone(), "author": self.cfg.id});
                if let Some(active) = &self.active_delivery {
                    data["deliveryId"] = active.delivery.id.clone().into();
                }
                match &self.plan_entry {
                    Some(id) => {
                        self.hub.set_entry(id, &data);
                    }
                    None => {
                        if let Some(e) = self.add(EntryKind::Plan, turn, data) {
                            self.plan_entry = Some(e.id);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// 仅公开本次群执行的工具类别，命令、路径、输出和推理内容留在原有可见性边界。
    fn publish_delivery_activity(&self, entry: &crate::store::Entry) {
        let Some(active) = self.active_delivery.as_ref().filter(|active| active.delivery.room_id == entry.bot_id)
        else {
            return;
        };
        let Some(status @ ("in_progress" | "completed" | "failed")) = entry.data["status"].as_str() else { return };
        let label = match entry.data["toolKind"].as_str() {
            Some("read") => "Reading files",
            Some("edit" | "delete" | "move") => "Updating files",
            Some("search") => "Searching",
            Some("execute") => "Running a command",
            Some("test") => "Running tests",
            Some("fetch") => "Fetching information",
            Some("think") => return,
            _ => "Using a tool",
        };
        let delivery = &active.delivery;
        if let Err(error) = self.hub.group_handoff_update(|| {
            let cards = self.hub.store.record_delivery_activity(
                &delivery.id,
                &self.cfg.id,
                delivery.started_at,
                &entry.id,
                label,
                status,
            )?;
            Ok(((), cards))
        }) {
            tracing::warn!(%error, "couldn't publish delivery activity");
        }
    }

    /// 处理当前回合的权限请求，继续工具工作时清除尾部 pass 的回退正文。
    pub(super) async fn on_permission(&mut self, rpc_id: Value, params: Value) {
        // 取消宽限期仍可能收到新请求。整理、暂停和已发出取消的回合都不能再获得权限。
        if self.group_compaction.is_some() || self.stop_requested || self.delivery_held_after_pause() {
            if let Some(conn) = &self.conn {
                let _ = conn.acp.respond(rpc_id, acp::permission_answer(None)).await;
            }
            return;
        }

        let options = params["options"].as_array().cloned().unwrap_or_default();
        let tool = &params["toolCall"];
        if self.cfg.permission == Permission::Auto
            && let (Some(option), Some(conn)) = (auto_pick(&options), &self.conn)
        {
            let acp = conn.acp.clone();
            // 自动审批使旧进度失效，但不切断正在到达的正文。
            if let Some(active) = self.active_delivery.as_mut() {
                active.invalidate_reply_before_pass();
            }
            let _ = acp.respond(rpc_id, acp::permission_answer(Some(option))).await;
            return;
        }
        let title = tool["title"]
            .as_str()
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let eid = self.tools.get(tool["toolCallId"].as_str()?)?;
                self.hub.store.entry(eid)?.data["title"].as_str().map(str::to_owned)
            })
            .unwrap_or_else(|| "Use a tool".into());
        let mut detail = json!({"output": "", "diffs": []});
        merge_tool_content(&mut detail, &tool["content"]);
        let raw = &tool["rawInput"];
        let command = raw["command"].as_str().map(str::to_owned).or_else(|| {
            raw["command"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
        });
        let data = json!({
            "title": title,
            "toolKind": tool["kind"].as_str().unwrap_or("other"),
            "command": command,
            "detail": detail["output"],
            "diffs": detail["diffs"],
            "cwd": self.cfg.cwd,
            "options": options.iter().map(|o| json!({"optionId": o["optionId"], "name": o["name"], "kind": o["kind"]})).collect::<Vec<_>>(),
            "status": "pending",
            "selected": Value::Null,
        });
        self.show_card(&title, data, Answer::Agent(rpc_id));
    }

    /// 维护期间包括发送前和结束后的缓冲权限都拒绝；其他后台请求仍沿用原审批策略。
    /// A permission request from work the agent goes on with after its turn ended (a background subagent): no turn
    /// shows a card for it, so it gets what a turn would answer without asking, under the bot's Approve automatically,
    /// for one of this bot's own sessions, unless the user stopped its last turn. Anything else is declined.
    pub(super) async fn answer_background(&self, rpc_id: Value, params: &Value) {
        let Some(conn) = &self.conn else { return };
        let own = params["sessionId"].as_str().is_some_and(|sid| conn.loaded.contains_key(sid));
        let options = params["options"].as_array().cloned().unwrap_or_default();
        let pick = (self.group_compaction.is_none()
            && self.cfg.permission == Permission::Auto
            && own
            && !self.stop_requested
            && !self.delivery_held_after_pause())
        .then(|| auto_pick(&options))
        .flatten();
        tracing::info!(bot = %self.id(), approved = pick.is_some(), title = params["toolCall"]["title"].as_str(), "permission asked outside a turn");
        let _ = conn.acp.respond(rpc_id, acp::permission_answer(pick)).await;
    }

    /// 给仍在运行的回合创建宿主工具审批，暂停或停止后的迟到请求直接拒绝。
    pub(super) fn ask_approval(&mut self, title: &str, detail: &str, reply: oneshot::Sender<bool>) {
        if self.turn.is_none() || self.stop_requested || self.delivery_held_after_pause() {
            let _ = reply.send(false);
            return;
        }
        let data = json!({
            "title": title, "toolKind": "other", "command": Value::Null, "detail": detail, "diffs": [],
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "deny", "name": "Deny", "kind": "reject_once"}],
            "status": "pending", "selected": Value::Null,
        });
        self.show_card(title, data, Answer::Codync(reply));
    }

    /// 在当前聊天发布审批卡并通知用户，审批前的进度留在记录里。
    fn show_card(&mut self, title: &str, data: Value, answer: Answer) {
        let turn = self.turn.unwrap_or(0);
        self.close_seg_for_work();
        if let Some(e) = self.add(EntryKind::Permission, turn, data) {
            self.perms.insert(e.id, answer);
        }
        self.hub.set_runtime(&self.cfg.id, |r| {
            r.status = BotStatus::NeedsInput;
            r.activity = format!("Needs approval: {title}");
        });
        // Tapping it opens where the card is: the group, for a room turn.
        let target = self.hub.store.bot(&self.lane.chat).ok().flatten().map_or_else(|| self.cfg.clone(), |r| r.config);
        push::notify(
            &self.hub,
            &target,
            Some(&self.cfg.id),
            &format!("{} needs you", self.cfg.name),
            title,
            AlertKind::NeedsInput,
        );
    }

    /// A Codync card whose tool stopped waiting (it timed out, or its call was dropped) expires, buttons and all.
    pub(super) async fn expire_abandoned(&mut self) {
        let gone: Vec<String> = self
            .perms
            .iter()
            .filter(|(_, answer)| matches!(answer, Answer::Codync(reply) if reply.is_closed()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            self.answer_permission(&id, None).await;
        }
    }

    /// 已暂停或停止的回合只接受取消，避免客户端迟到的批准复活工具。
    pub(super) async fn answer_permission(&mut self, entry_id: &str, option_id: Option<String>) {
        let Some(answer) = self.perms.remove(entry_id) else { return };
        let option_id = option_id.filter(|_| !self.stop_requested && !self.delivery_held_after_pause());
        let mut status = if option_id.is_some() { "answered" } else { "cancelled" };
        match answer {
            Answer::Agent(rpc_id) => {
                if let Some(conn) = &self.conn {
                    let _ = conn.acp.respond(rpc_id, acp::permission_answer(option_id.as_deref())).await;
                }
            }
            Answer::Codync(reply) => {
                // The tool stopped waiting (see `expire_abandoned`): nothing acts on the answer.
                if reply.send(option_id.as_deref() == Some("allow")).is_err() {
                    status = "expired";
                }
            }
        }
        if let Some(mut e) = self.hub.store.entry(entry_id) {
            e.data["status"] = status.into();
            e.data["selected"] = option_id.into();
            self.hub.set_entry(entry_id, &e.data);
        }
        if self.perms.is_empty() && self.turn.is_some() {
            self.hub.set_runtime(&self.cfg.id, |r| {
                r.status = BotStatus::Working;
                r.activity = "Continuing…".into();
            });
        }
    }

    /// A `send_message`: the user's next bubble, in the turn's lane, right away. Only in the
    /// bot's own chat; a room, a bot request or a routine reads the turn's reply.
    /// 检查发送工具的来源约束，群派工结果不得落入发送者私聊。
    pub(super) fn send_to_user(&mut self, text: String) -> anyhow::Result<()> {
        let Some(turn) = self.turn else { return self.send_between_turns(&text) };
        // A background result can't be told from this turn's own send (no session in the call): it may try again later.
        if self.active_request.is_some() {
            anyhow::bail!(
                "send_message isn't available in a bot request: your final reply goes to the requesting bot, so put your answer there {LATER}"
            );
        }
        if self.active_delivery.is_some() || self.active_routine.is_some() {
            anyhow::bail!("send_message isn't available in this turn: write your answer as your reply {LATER}");
        }
        self.close_seg();
        self.add(EntryKind::Agent, turn, json!({"text": text, "final": true}))
            .ok_or_else(|| anyhow::anyhow!("couldn't save the message"))?;
        self.sent.push(text);
        self.last_text = None;
        self.set_activity("Working…");
        Ok(())
    }

    /// A `send_message` from work the agent goes on with after its turn ended (a background subagent's result): a
    /// message in the bot's own chat, with the alert a finished turn sends, unless the user stopped its last turn.
    /// 空闲时仅按允许的来源发送，不能绕过群投递完成事务。
    fn send_between_turns(&self, text: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.lane.chat == self.cfg.id && self.pending_completion.is_none(),
            "group results belong in the source group"
        );
        anyhow::ensure!(self.conn.is_some(), "no turn is running");
        anyhow::ensure!(!self.stop_requested, "the user stopped you: send nothing until they write again");
        self.add_between_turns(EntryKind::Agent, &json!({"text": text, "final": true, "author": self.cfg.id}))
            .ok_or_else(|| anyhow::anyhow!("couldn't save the message"))?;
        push::notify(&self.hub, &self.cfg, None, &self.cfg.name, text, AlertKind::Done);
        Ok(())
    }

    /// `react`: the emoji goes on the user's message this turn answers, or in a room on a message the bot was shown.
    /// 把表情挂到当前来源聊天的目标消息，避免跨聊天操作。
    pub(super) fn react(&mut self, emoji: &str, to: Option<&str>) -> anyhow::Result<()> {
        if self.turn.is_none() {
            anyhow::bail!("no turn is running");
        }
        anyhow::ensure!(
            !self.stop_requested && !self.delivery_held_after_pause(),
            "the user paused or stopped this task"
        );
        let target = if let Some(active) = &self.active_delivery {
            // 完整原始用户消息即使不在24条窗口内，仍是本次回答和默认回应的来源。
            let source =
                active.delivery.source_entry_id.as_deref().and_then(|id| self.hub.store.entry(id)).filter(|entry| {
                    entry.kind == EntryKind::User.as_str()
                        && to.is_none_or(|who| who.trim().eq_ignore_ascii_case("user"))
                });
            if let Some(source) = source {
                source.id
            } else {
                crate::chat::reactions::in_room(&self.hub, &self.lane, &self.cfg.id, to, &active.shown_entries)?
            }
        } else if let Some(id) = self.turn_entries.last() {
            id.clone()
        } else {
            anyhow::bail!("react works only on a message you're answering")
        };
        let in_chat = self.active_delivery.is_none();
        if crate::chat::reactions::reacted_lately(&self.hub, &self.lane, &self.cfg.id, &target)? {
            if in_chat {
                self.reacted = Reacted::Refused;
                self.last_text = None;
            }
            anyhow::bail!(
                "you reacted in this chat a moment ago and reactions stay rare: no reaction this time. If the message \
                 needs no words, end your turn by replying exactly \"(pass)\"; don't tell the user about this."
            );
        }
        self.hub.bot_react(&target, &self.cfg.id, emoji)?;
        if in_chat {
            self.reacted = Reacted::With(emoji.trim().to_owned());
            self.last_text = None;
        }
        Ok(())
    }

    // MARK: streaming text segments

    /// 累积本次输出并更新流消息，保存失败仍保留独立内存结果。
    pub(super) fn append(&mut self, kind: SegKind, text: &str) {
        if text.is_empty() {
            return;
        }
        let same = matches!(&self.seg, Seg::Open { kind: k, .. } if *k == kind);
        // 结果缓冲独立于 entry 是否写入成功，首个 chunk 遇到数据库故障也不能丢失。
        if let Some(active) = self.active_delivery.as_mut() {
            active.buffer_output(kind, text);
        }
        if !same {
            let output_open = self.active_delivery.as_ref().is_some_and(|a| a.output_open);
            self.close_seg();
            if kind == SegKind::Text
                && let Some(active) = self.active_delivery.as_mut()
            {
                active.output_open = output_open;
            }
            let (k, data) = match kind {
                SegKind::Text => (EntryKind::Agent, json!({"text": text, "final": false})),
                SegKind::Thought => (EntryKind::Thought, json!({"text": text})),
            };
            if let Some(e) = self.add(k, self.turn.unwrap_or(0), data) {
                if kind == SegKind::Text {
                    self.last_text = Some(e.id.clone());
                }
                self.seg =
                    Seg::Open { kind, entry_id: e.id, buf: text.to_owned(), flushed: Instant::now(), dirty: false };
            }
            return;
        }
        if let Seg::Open { buf, dirty, .. } = &mut self.seg {
            buf.push_str(text);
            *dirty = true;
        }
    }

    /// 最多每300毫秒保存流文本；重写 entry 时保留当前语音归属，强制关闭时同样适用。
    pub(super) fn flush(&mut self, force: bool) {
        if let Seg::Open { kind, entry_id, buf, flushed, dirty } = &mut self.seg
            && *dirty
            && (force || flushed.elapsed() >= Duration::from_millis(300))
        {
            let mut data = match kind {
                SegKind::Text => json!({"text": buf, "final": false, "author": self.cfg.id}),
                SegKind::Thought => json!({"text": buf, "author": self.cfg.id}),
            };
            if *kind == SegKind::Text
                && let Some(call) = &self.turn_call
            {
                data["call"] = call.clone().into();
            }
            self.hub.set_entry(entry_id, &data);
            *flushed = Instant::now();
            *dirty = false;
        }
    }

    /// 关闭流片段并强制刷新，分离后续输出与当前段落。
    pub(super) fn close_seg(&mut self) {
        if let Some(active) = self.active_delivery.as_mut() {
            active.output_open = false;
        }
        self.flush(true);
        self.seg = Seg::None;
    }
}

/// The option Approve automatically picks for a permission request: allow once, else allow always, else its first.
fn auto_pick(options: &[Value]) -> Option<&str> {
    ["allow_once", "allow_always"]
        .iter()
        .find_map(|k| options.iter().find(|o| o["kind"] == *k))
        .or_else(|| options.first())?["optionId"]
        .as_str()
}

/// Told with a `send_message` refused in a room, request or routine turn, in case it came from earlier work.
const LATER: &str = "(a result of earlier background work: send it again once this turn ends)";
