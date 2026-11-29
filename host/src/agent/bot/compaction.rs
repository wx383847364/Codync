//! The bot's conversations as they fill up ([design](../../../../docs/design/bot-memory.md#compaction)): what the
//! agent reports about its context and its own compactions, and the compactions and rollovers the host starts. The
//! rules are `codync_mem::compaction`; this records what it needs and acts on what it decides.

use super::{Actor, Adapter, Done, Instructions, Queued};
use crate::chat::{context, handoff, memory};
use crate::store::{EntryKind, Lane, now_ms};
use codync_mem::compaction::{self as rules, CacheLife, Conversation, Decision};
use serde_json::{Value, json};

/// Context use below which a fall isn't read as a compaction: a short session has little to summarize.
const COMPACTED_FROM: u64 = 20_000;

impl Actor {
    fn conversation_key(&self, session: &str) -> String {
        format!("compaction.{}.{session}", self.cfg.id)
    }

    pub(super) fn conversation(&self, session: &str) -> Conversation {
        self.hub
            .store
            .kv_get(&self.conversation_key(session))
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    }

    fn save_conversation(&self, session: &str, c: &Conversation) {
        let saved = serde_json::to_string(c)
            .map_err(anyhow::Error::from)
            .and_then(|v| self.hub.store.kv_set(&self.conversation_key(session), &v));
        if let Err(error) = saved {
            tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't record the conversation");
        }
    }

    fn cache_life_key(&self) -> String {
        format!("cache.life.{}", self.cfg.id)
    }

    /// 优先使用回合记录的缓存时长。Claude 使用 API Key 时按五分钟估算，订阅按一小时估算。
    fn cache_life(&self) -> CacheLife {
        if let Some(life) = self.hub.store.kv_get(&self.cache_life_key()).and_then(|v| serde_json::from_str(&v).ok()) {
            return life;
        }
        // 登录 Shell 补充的密钥也会交给 Agent，估算时要和真实启动环境一致。
        let api_key = crate::agent::auth::launch_env(&self.hub.store, &self.cfg.backend)
            .unwrap_or_default()
            .iter()
            .any(|(k, _)| k == "ANTHROPIC_API_KEY")
            || std::env::var_os("ANTHROPIC_API_KEY").is_some();
        let claude = self.conn.as_ref().is_some_and(|c| c.adapter == Adapter::Claude) || self.cfg.backend == "claude";
        if claude && !api_key { CacheLife::OneHour } else { CacheLife::FiveMinutes }
    }

    /// The bot's own chat, not a room, a routine or another bot's request: the conversation the user comes
    /// back to, and the only one compacted ahead of time.
    /// 仅用户主会话允许压缩策略，群投递保持完整来源。
    fn in_main_chat(&self) -> bool {
        self.lane.chat == self.cfg.id
            && self.active_delivery.is_none()
            && self.active_routine.is_none()
            && self.active_request.is_none()
            && self.turn_session.is_some()
            && self.turn_session == self.session_id
    }

    /// The command that makes the agent compact, with the keep-list where it takes one. Before the agent runs, its
    /// harness stands in for the adapter.
    pub(super) fn compact_command(&self) -> Option<String> {
        let adapter = self.conn.as_ref().map_or(
            match self.cfg.backend.as_str() {
                "claude" => Adapter::Claude,
                "codex" => Adapter::Codex,
                _ => Adapter::Other,
            },
            |c| c.adapter,
        );
        match adapter {
            Adapter::Claude => Some(format!("/compact {}", rules::KEEP)),
            Adapter::Codex => Some("/compact".into()),
            Adapter::Other => None,
        }
    }

    /// The agent reported its context use.
    /// 记录真实使用量与新鲜度，群执行也参与同一会话资源维护。
    pub(super) fn track_usage(&mut self, used: u64, size: u64) {
        let Some(sid) = self.turn_session.clone() else { return };
        self.context_usage_at.insert(sid.clone(), now_ms());
        let Some(conn) = self.conn.as_mut() else { return };
        let reported = conn.usage.insert(sid.clone(), (used, size));
        let before = reported.map(|(used, _)| used);
        if !conn.reports_compaction && compacted_by_usage(before, used) {
            self.compacted(&format!("usage-{}", now_ms()), None);
        }
        // 若此报告本身确认了压缩，它也是整理后的新占用。
        self.save_session_usage(&sid, Some(used), (size > 0).then_some(size));
        if reported != Some((used, size)) {
            self.hub.emit_bot(&self.cfg.id);
        }
    }

    /// 记录上报或压缩导致的失效，写入失败不会中断业务执行。
    fn save_session_usage(&self, sid: &str, used: Option<u64>, size: Option<u64>) {
        let result = (|| {
            // 执行器省略容量时继续使用该会话最近一次明确的容量。
            let Some(conn) = &self.conn else { return Ok(()) };
            let Some(slot) = conn.session_slots.get(sid) else { return Ok(()) };
            let size = match size {
                Some(size) => Some(size),
                None => self.hub.store.scoped_context(&self.cfg.id, &conn.backend, slot.as_deref(), sid)?.1,
            };
            self.hub.store.save_scoped_context(&self.cfg.id, &conn.backend, slot.as_deref(), sid, used, size)
        })();
        if let Err(error) = result {
            tracing::warn!(bot = %self.cfg.id, %error, "couldn't record session usage");
        }
    }

    /// The agent summarized its context: the next turn gets freshly rendered instructions and memory (see
    /// `context`), a harness that got them in its first message gets them again, and the chat shows the summary.
    pub(super) fn compacted(&mut self, id: &str, summary: Option<String>) {
        let Some(sid) = self.turn_session.clone() else { return };
        // 整理可能改写此前的会话内容，旧提示和本轮待确认记录均须重新建立。
        if let Some(conn) = self.conn.as_mut() {
            conn.group_material.remove(&sid);
        }
        if let Some(packet) = self.active_delivery.as_mut().and_then(|active| active.prompt_context.as_mut()) {
            packet.sent_open = None;
        }
        match context::bump_epoch(&self.hub.store, &self.cfg.id, &sid, id) {
            Ok(true) => {}
            // The same compaction reported again; Claude's adapter carries the summary on one of its reports.
            Ok(false) => {
                if let Some(summary) = summary {
                    self.keep_summary(&sid, &summary);
                }
                return;
            }
            Err(error) => {
                tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't record the compaction");
                return;
            }
        }
        let size =
            self.conn.as_ref().and_then(|conn| conn.usage.get(&sid)).map(|(_, size)| *size).filter(|size| *size > 0);
        self.save_session_usage(&sid, None, size);
        self.hub.emit_bot(&self.cfg.id);
        if let Err(error) = memory::compacted(&self.hub.store, &self.cfg.id, &sid) {
            tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't record the compaction");
        }
        if self.conn.as_ref().is_some_and(|c| c.instructions() == Instructions::FirstMessage) {
            self.profile_resend.insert(sid.clone());
        }
        let mut c = self.conversation(&sid);
        c.compacted(self.compacting.is_some(), self.compacting == Some(true), now_ms());
        self.save_conversation(&sid, &c);
        let _ = self.dreamer.send(memory::DreamEvent::Flush);
        let grouped = self.active_delivery.is_some() || self.group_compaction.is_some();
        if let Some(group) = self.group_compaction.as_mut() {
            group.confirmed = true;
        }
        // 共享会话的完整摘要可能含私聊，群里只发布不含正文的整理状态。
        self.compaction_notice = None;
        let data = json!({
            "text": if grouped {"已整理上下文，原始任务与待办仍保留。"} else {"Earlier context was summarized to make room."},
            "style": "info",
            "compaction": {"summary": Value::Null, "byHost": self.compacting.is_some()},
        });
        let notice = self.add(EntryKind::Notice, self.turn.unwrap_or(0), data).map(|e| e.id);
        if !grouped {
            self.compaction_notice = notice;
        }
        if let Some(summary) = summary {
            self.keep_summary(&sid, &summary);
        }
    }

    /// The harness's summary: shown on the compaction's line in the chat, and kept for a later handoff.
    fn keep_summary(&mut self, session: &str, summary: &str) {
        if let Err(error) = self.hub.store.kv_set(&handoff::summary_key(&self.cfg.id, session), summary) {
            tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't keep the summary");
        }
        // 群压缩摘要只保存在私有检查点，不能通过群卡片发布。
        if self.active_delivery.is_some() || self.group_compaction.is_some() {
            return;
        }
        if let Some(id) = &self.compaction_notice
            && let Some(mut entry) = self.hub.store.entry(id)
        {
            entry.data["compaction"]["summary"] = summary.into();
            self.hub.set_entry(id, &entry.data);
        }
    }

    /// 回合结束后更新主聊天或群会话的压缩状态与缓存寿命；尝试消费由 usage 模块统一记录。
    pub(super) fn after_turn(&mut self, done: &Done) {
        let compacting = self.compacting.take();
        let grouped = self.active_delivery.is_some() || self.group_compaction.is_some();
        if !self.in_main_chat() && !grouped {
            return;
        }
        let Some(sid) = self.turn_session.clone() else { return };
        let now = now_ms();
        let mut c = self.conversation(&sid);
        if let Some(&(used, size)) = self.conn.as_ref().and_then(|conn| conn.usage.get(&sid)) {
            c.usage(used, size);
        }
        // The compaction turn itself is no turn of the conversation: it neither counts nor resets the idle clock.
        if compacting.is_some() {
            self.save_conversation(&sid, &c);
            return;
        }
        if let Ok(answer) = done
            && let Some(life) = learned_life(answer, now - c.last_turn)
            && let Err(error) = self.hub.store.kv_set(&self.cache_life_key(), &json!(life).to_string())
        {
            tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't record the cache's life");
        }
        c.turn_ended(now);
        self.save_conversation(&sid, &c);
        // 群只记录使用量，整理在持久保存结果后的下一次领取前安排。
        if grouped {
            return;
        }
        match rules::at_turn_end(&c, now) {
            Decision::Compact if self.compact_command().is_some() => {
                self.queue.push_back(Queued::Compact { idle: false, group: None });
            }
            Decision::Rollover => self.draft_handoff(&sid, handoff::Reason::Full),
            _ => {}
        }
    }

    /// While the bot is at rest: compact before an hour-long cache expires, and once the next message should start
    /// a new conversation, put the handoff in the chat for the user to review.
    pub(super) fn tend_idle(&mut self) {
        let Some(sid) = self.session_id.clone() else { return };
        let c = self.settle_kept(&sid);
        if c.last_turn == 0 {
            return;
        }
        let now = now_ms();
        let life = self.cache_life();
        if rules::while_idle(&c, life, now) == Decision::Compact && self.compact_command().is_some() {
            self.queue.push_back(Queued::Compact { idle: true, group: None });
        } else if rules::rollover_due(&c, life, now) && handoff::pending(&self.hub.store, &self.cfg.id).is_none() {
            let reason = if now - c.last_turn >= life.ms() { handoff::Reason::Cold } else { handoff::Reason::Away };
            self.draft_handoff(&sid, reason);
        }
    }

    /// The conversation, with the user's choice to carry on over its last handoff card recorded.
    fn settle_kept(&self, session: &str) -> Conversation {
        let mut c = self.conversation(session);
        if handoff::kept(&self.hub.store, &self.cfg.id) {
            c.rollover_declined = true;
            self.save_conversation(session, &c);
        }
        c
    }

    fn draft_handoff(&mut self, session: &str, reason: handoff::Reason) {
        if handoff::pending(&self.hub.store, &self.cfg.id).is_some() {
            return;
        }
        if let Err(error) = handoff::draft(&self.hub, &self.cfg, session, reason, None) {
            tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't prepare the handoff");
        }
    }

    /// 用户主动准备交接时复用正在等待的卡，只在私聊主会话空闲时生成新卡。
    pub(super) fn prepare_handoff(&mut self) -> anyhow::Result<crate::store::Entry> {
        let sid = self.session_id.as_deref().ok_or_else(|| anyhow::anyhow!("No active main session."))?;
        if handoff::pending(&self.hub.store, &self.cfg.id).is_some()
            && let Some(entry) = handoff::current(&self.hub.store, &self.cfg.id)
        {
            return Ok(entry);
        }
        anyhow::ensure!(
            self.turn.is_none() && self.pending_completion.is_none() && self.pending_new_session.is_none(),
            "Wait for the current task to finish before preparing a new session."
        );
        handoff::draft(&self.hub, &self.cfg, sid, handoff::Reason::Requested, None)
    }

    /// 等待容量决策时不拼接队列正文；已通过的批次才会被消费。
    pub(super) fn awaits_capacity_handoff(&self) -> bool {
        handoff::current(&self.hub.store, &self.cfg.id).as_ref().is_some_and(handoff::awaits_confirmation)
    }

    /// 用实际会执行的同一批次检查空间，并在切换成功前保留原消息。
    pub(super) async fn prepare_private_turn(&mut self, text: &str) -> Result<Option<String>, ()> {
        match self.wait_for_private_handoff(text).await {
            Ok(true) => return Err(()),
            Ok(false) => {}
            Err(error) => tracing::warn!(bot = %self.cfg.id, %error, "couldn't check private session capacity"),
        }
        match self.take_handoff().await {
            Ok(Some((id, text))) => {
                self.handoff = Some(text);
                Ok(Some(id))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                tracing::error!(bot = %self.cfg.id, %error, "couldn't start a new session");
                Err(())
            }
        }
    }

    /// 停止或移除最后一条私聊消息时，撤下只针对它们的容量提醒。
    pub(super) fn clear_empty_capacity_handoff(&self) {
        if self
            .queue
            .iter()
            .any(|queued| matches!(queued, Queued::User { lane, .. } if *lane == Lane::main(&self.cfg.id)))
        {
            return;
        }
        if let Some(entry) = handoff::current(&self.hub.store, &self.cfg.id)
            && entry.data["handoff"]["reason"] == json!(handoff::Reason::Capacity)
        {
            handoff::clear(&self.hub, &self.cfg.id);
        }
    }

    /// Host 重启后接回仍待确认或未开始的私聊，复用正常 prompt 装配和队列。
    pub(super) fn restore_handoff_queue(&mut self) {
        let Some(card) = handoff::current(&self.hub.store, &self.cfg.id) else { return };
        let Some(first) = card.data["handoff"]["firstQueuedSeq"].as_i64() else { return };
        match self.hub.store.queued_private_from(&self.cfg.id, first) {
            Ok(entries) => {
                for entry in entries {
                    let text = crate::chat::prompt::of_entry(&self.hub, &self.cfg, &entry.data);
                    let lane = Lane::main(&self.cfg.id);
                    if !self.consume_handoff_command(&lane, &text, &entry.id) {
                        self.queue.push_back(Queued::User { lane, entry_id: entry.id, text });
                    }
                }
                self.clear_empty_capacity_handoff();
            }
            Err(error) => tracing::warn!(bot = %self.cfg.id, %error, "couldn't restore the handoff queue"),
        }
    }

    /// 批次只拼接一次，容量检查通过后才出队并执行同一份正文。
    pub(super) async fn run_user_batch(
        &mut self,
        lane: Lane,
        main: &Lane,
        done_tx: &tokio::sync::mpsc::UnboundedSender<Done>,
    ) -> bool {
        let batch = self
            .queue
            .iter()
            .map_while(|item| match item {
                Queued::User { lane: source, entry_id, text } if source == &lane => {
                    Some((entry_id.clone(), text.as_str()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let text = batch.iter().map(|(_, text)| *text).collect::<Vec<_>>().join("\n\n");
        let ids = batch.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        let handoff = if &lane == main {
            let Ok(handoff) = self.prepare_private_turn(&text).await else { return false };
            handoff
        } else {
            None
        };
        self.queue.drain(..ids.len());
        if let Err(error) = self.start_turn(lane, &ids, &text, false, done_tx).await {
            self.start_error(error, done_tx).await;
        }
        if let Some(id) = handoff {
            let submitted = self.turn.is_some();
            if !submitted {
                self.mark_user_messages(&ids);
            }
            handoff::finish(&self.hub, &self.cfg.id, &id, submitted);
        }
        true
    }

    /// 已知下次任务文本时复用真实窗口和回复余量，只在现有会话挤占空间时提出交接。
    async fn wait_for_private_handoff(&self, text: &str) -> anyhow::Result<bool> {
        let Some(sid) = self.session_id.as_deref() else { return Ok(false) };
        if let Some(entry) = handoff::current(&self.hub.store, &self.cfg.id) {
            // 自动或手动的普通交接已经会在下一轮接续；保留旧会话的选择也应生效一次。
            if matches!(entry.data["handoff"]["status"].as_str(), Some("draft" | "approved" | "kept")) {
                return Ok(handoff::awaits_confirmation(&entry));
            }
        }
        if !self.next_turn_uses_current_backend() || self.handoff.is_some() {
            return Ok(false);
        }
        let (Some(used), Some(size)) = self.hub.store.scoped_context(&self.cfg.id, &self.cfg.backend, None, sid)?
        else {
            return Ok(false);
        };
        let incoming = self.prompt_estimate(text, Some(sid), true).await? as u64;
        if !super::group_context::fits_context(0, size, incoming)
            || super::group_context::fits_context(used, size, incoming)
        {
            return Ok(false);
        }
        // 插队会改变 turn 顺序。恢复锚点须涵盖所有已排队的私聊。
        let first_seq = self
            .queue
            .iter()
            .filter_map(|queued| match queued {
                Queued::User { lane, entry_id, .. } if *lane == Lane::main(&self.cfg.id) => {
                    self.hub.store.entry(entry_id).map(|entry| entry.seq)
                }
                _ => None,
            })
            .min()
            .ok_or_else(|| anyhow::anyhow!("Queued message unavailable."))?;
        handoff::draft(&self.hub, &self.cfg, sid, handoff::Reason::Capacity, Some(first_seq))?;
        crate::analytics::capture(
            &self.hub,
            crate::analytics::Event::BotSessionUsage,
            json!({"action": "capacity", "outcome": "review_required"}).as_object().cloned().unwrap_or_default(),
        );
        Ok(true)
    }

    /// Runs a compaction the host decided on, as a hidden turn in the main chat. Dreaming goes first, and Claude's
    /// opening is rendered again, so the compaction keeps current memory (render, load, compact).
    /// 群整理使用其已通过预检的会话；私聊整理沿用主会话。
    pub(super) async fn start_compaction(&mut self, idle: bool, done_tx: &tokio::sync::mpsc::UnboundedSender<Done>) {
        let session = self.group_compaction.as_ref().map_or(self.session_id.as_ref(), |group| Some(&group.session));
        let (Some(sid), Some(command)) = (session.cloned(), self.compact_command()) else { return };
        let _ = self.dreamer.send(memory::DreamEvent::Flush);
        if let Err(error) = context::refresh(&self.hub.store, &self.cfg.id, &sid) {
            tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't refresh the opening");
        }
        self.compacting = Some(idle);
        self.raw_prompt = true;
        // 群维护的运行状态留在来源群，完整摘要仍只存入私有 session 检查点。
        let lane = self.group_compaction.as_ref().map_or_else(|| Lane::main(&self.cfg.id), |g| Lane::main(&g.room));
        if let Err(e) = self.start_turn(lane, &[], &command, true, done_tx).await {
            self.compacting = None;
            if self.group_compaction.is_some() {
                self.finish_group_compaction(&Err(e));
            } else {
                self.start_failed(&e);
            }
        }
    }

    /// Before the user's message in the main chat: a handoff waiting for it starts a new conversation. Returns the
    /// handoff to put before the message.
    /// 手动确认的新会话同时清除回退执行器的旧主会话，失败时保持待执行消息。
    async fn take_handoff(&mut self) -> anyhow::Result<Option<(String, String)>> {
        // A rollover that came due since the last tick gets its card now, without the chance to edit it.
        if let Some(sid) = self.session_id.clone()
            && handoff::pending(&self.hub.store, &self.cfg.id).is_none()
        {
            let c = self.settle_kept(&sid);
            let life = self.cache_life();
            if rules::rollover_due(&c, life, now_ms()) {
                let reason =
                    if now_ms() - c.last_turn >= life.ms() { handoff::Reason::Cold } else { handoff::Reason::Away };
                self.draft_handoff(&sid, reason);
            }
        }
        if handoff::current(&self.hub.store, &self.cfg.id).as_ref().is_some_and(handoff::awaits_confirmation) {
            return Ok(None);
        }
        let Some((id, text)) = handoff::pending(&self.hub.store, &self.cfg.id) else { return Ok(None) };
        let user_started =
            self.hub.store.entry(&id).is_some_and(|entry| {
                matches!(entry.data["handoff"]["reason"].as_str(), Some("requested" | "capacity"))
            });
        self.switch_main_session(!user_started).await?;
        Ok(Some((id, text)))
    }
}

/// What a turn's prompt usage says about the cache's life, `gap_ms` after the previous turn.
fn learned_life(answer: &Value, gap_ms: i64) -> Option<CacheLife> {
    let usage = &answer["usage"];
    let read = usage["cachedReadTokens"].as_u64()?;
    let input = read + usage["cachedWriteTokens"].as_u64().unwrap_or(0) + usage["inputTokens"].as_u64().unwrap_or(0);
    CacheLife::observed(gap_ms, read, input)
}

/// Whether a session's context use fell the way it does when the agent summarizes it: by more than half.
fn compacted_by_usage(before: Option<u64>, used: u64) -> bool {
    before.is_some_and(|before| before >= COMPACTED_FROM && used < before / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_halved_context_reads_as_a_compaction() {
        assert!(compacted_by_usage(Some(90_000), 12_000));
        assert!(!compacted_by_usage(Some(90_000), 60_000), "ordinary churn");
        assert!(!compacted_by_usage(Some(8_000), 1_000), "too little to summarize");
        assert!(!compacted_by_usage(None, 1_000), "the session's first report");
    }

    #[test]
    fn a_turn_after_a_pause_tells_the_cache_life() {
        let warm = json!({"usage": {"inputTokens": 2, "cachedReadTokens": 40_000, "cachedWriteTokens": 300}});
        assert_eq!(learned_life(&warm, 20 * 60_000), Some(CacheLife::OneHour));
        let cold = json!({"usage": {"inputTokens": 2, "cachedReadTokens": 0, "cachedWriteTokens": 40_000}});
        assert_eq!(learned_life(&cold, 20 * 60_000), Some(CacheLife::FiveMinutes));
        assert_eq!(learned_life(&json!({"stopReason": "end_turn"}), 20 * 60_000), None, "no usage reported");
    }
}
