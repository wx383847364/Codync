//! What the host sends: transcript entries and the messages that carry them, and the states a bot shows (the bot
//! itself is in `bot`).

use serde_json::Value;

use super::super::manage::Reply;

pub enum Msg {
    Online(bool),
    /// A new events connection asked for everything after `since`; its `hello` starts the catch-up.
    Connected {
        since: i64,
    },
    FileDownload {
        id: String,
        status: Result<String, String>,
        done: bool,
    },
    Event(Value),
    Reply(After, Result<Value, String>),
    /// The stream is starting over from rev 0: drop what we have.
    Rewind,
    /// A setup terminal's output or exit.
    Term(String, Value),
}

/// What to do with a command's reply.
#[derive(Clone)]
pub enum After {
    Nothing,
    /// A permission card's answer arrived (or couldn't).
    Answered(String),
    Sent(String),
    Connection(String, super::super::connections::Step),
    Hello,
    /// `track`: fire and forget; analytics never surfaces an error.
    Tracked,
    Analytics,
    History(String),
    Dirs(String),
    WorkspaceSelected(String),
    Pairing,
    /// The pair sheet's `cloudStatus` and `pairingRequests`.
    Cloud,
    PairingRequests,
    /// The pair sheet's answer to a waiting phone.
    PairingDecided,
    Backends,
    Update,
    Saved,
    BotCreated,
    StageGroupCreated,
    StageDetails {
        room: String,
        saved: bool,
    },
    StageUsage(String),
    GroupContexts(String),
    GroupResourceUsage(String),
    GroupWorkspaceUsage(String),
    PrivateGroupHandoff(String),
    Connectors,
    Skills,
    HostTaskCatalog(uuid::Uuid),
    HostTaskRun(uuid::Uuid),
    WorkspaceFiles(uuid::Uuid),
    Installed,
    /// Memory, routines, marketplace, sign-in (`manage`).
    Sheet(Reply),
    /// The network sheet's calls.
    Network(super::super::manage::NetReply),
    /// A move in the Usage chooser, to this row.
    UsageOrder(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Idle,
    Working,
    NeedsInput,
    Error,
}

/// What a bot's row shows, highest priority first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    Need,
    Error,
    Unread,
    Work,
    Idle,
}

impl Mark {
    pub fn priority(self) -> u8 {
        match self {
            Self::Need => 4,
            Self::Error => 3,
            Self::Unread => 2,
            Self::Work => 1,
            Self::Idle => 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    User,
    Agent,
    Thought,
    Tool,
    Plan,
    Permission,
    Notice,
    Other,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub seq: i64,
    pub turn: i64,
    pub kind: Kind,
    pub data: Value,
    pub created_at: i64,
}

impl Entry {
    pub(in crate::tui) fn parse(v: &Value) -> Option<(String, Self)> {
        let kind = match v["kind"].as_str()? {
            "user" => Kind::User,
            "agent" => Kind::Agent,
            "thought" => Kind::Thought,
            "tool" => Kind::Tool,
            "plan" => Kind::Plan,
            "permission" => Kind::Permission,
            "notice" => Kind::Notice,
            _ => Kind::Other,
        };
        Some((
            v["botId"].as_str()?.to_owned(),
            Self {
                id: v["id"].as_str()?.to_owned(),
                seq: v["seq"].as_i64()?,
                turn: v["turn"].as_i64().unwrap_or(0),
                kind,
                data: v["data"].clone(),
                created_at: v["createdAt"].as_i64().unwrap_or(0),
            },
        ))
    }

    pub fn text(&self) -> &str {
        self.data["text"].as_str().unwrap_or_default()
    }

    /// Files sent with a user message: `(name, size)`.
    pub fn attachments(&self) -> Vec<(&str, u64)> {
        self.data["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| Some((a["name"].as_str()?, a["size"].as_u64().unwrap_or(0))))
            .collect()
    }

    /// 派工卡默认仅显示聚合中文状态；其他通知沿用原文案和通话时长。
    pub fn notice_text(&self) -> String {
        if let Some(summary) = self.delivery_summary() {
            return summary;
        }
        let text = super::super::l10n::tr(self.text());
        match self.data["callSeconds"].as_u64() {
            Some(s) => format!("{text} · {:02}:{:02}", s / 60, s % 60),
            None => text.into_owned(),
        }
    }

    /// 原始协议状态转为中文，未知值不直接进入用户界面。
    pub fn delivery_status(status: &str) -> &'static str {
        match status {
            "queued" => "等待执行",
            "claimed" => "准备执行",
            "started" => "执行中",
            "paused" => "已暂停",
            "completed" => "已完成",
            "failed" => "失败",
            "interrupted" => "已中断",
            "noReply" => "未回复",
            "cancelled" => "已停止",
            _ => "状态待更新",
        }
    }

    /// 原派工下仍需确认的成员，顺序与终端显示相同。
    pub(super) fn pending_group_handoff(&self, index: usize) -> Option<&Value> {
        self.data["deliveryRows"].as_array()?.iter().filter(|row| row["groupHandoff"]["phase"] == "draft").nth(index)
    }

    /// 只聚合结构化目标行；全部因同一保护规则停止时才显示对应停止原因。
    fn delivery_summary(&self) -> Option<String> {
        let rows = self.data["deliveryRows"].as_array()?;
        let Some(first) = rows.first() else { return Some("群内派工状态待更新".into()) };
        // 单目标折叠卡使用 Host 计算的等待对象。
        if rows.len() == 1
            && first["status"] == "queued"
            && let Some(wait) = first["queueWait"].as_str()
        {
            return Some(wait.to_owned());
        }
        if rows.iter().all(|row| row["status"] == "cancelled" && row["detail"] == first["detail"]) {
            let reason = match first["detail"].as_str() {
                Some("对话轮次上限") => Some("自动接力已达 3 轮，已停止继续派工"),
                Some("群派工链深上限") => Some("自动接力已达链深上限，已停止继续派工"),
                Some("房间发言上限") => Some("本轮发言已达上限，已停止继续派工"),
                _ => None,
            };
            if let Some(reason) = reason {
                return Some(reason.into());
            }
        }
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for row in rows {
            let label = Self::delivery_status(row["status"].as_str().unwrap_or_default());
            if let Some((_, count)) = counts.iter_mut().find(|(text, _)| *text == label) {
                *count += 1;
            } else {
                counts.push((label, 1));
            }
        }
        if counts.len() == 1 {
            return Some(format!("群内派工{}", counts[0].0));
        }
        Some(format!(
            "群内派工：{}",
            counts.iter().map(|(label, count)| format!("{count} 项{label}")).collect::<Vec<_>>().join("，")
        ))
    }

    pub fn is_final(&self) -> bool {
        self.kind == Kind::Agent && self.data["final"].as_bool().unwrap_or(false)
    }

    /// A step the working line unfolds: thinking, narration, a tool call or a plan, never the bot's bookkeeping
    /// (nor a call an older host didn't flag either way).
    pub fn is_working_step(&self) -> bool {
        match self.kind {
            Kind::Thought => !self.text().trim().is_empty(),
            Kind::Agent => !self.is_final() && !crate::chat::group::is_pass(self.text()),
            Kind::Tool => self.data["bookkeeping"] == false,
            Kind::Plan => true,
            _ => false,
        }
    }

    /// A message the user can answer with a reply: theirs, or a final reply (the host checks too).
    pub fn takes_reply(&self) -> bool {
        self.kind == Kind::User || self.is_final()
    }

    /// The text a reply quotes: the message's, or its files' names.
    pub fn quoted(&self) -> String {
        crate::store::message_text(&self.data)
    }

    /// 只有 Host 确认停止且尚未重发的用户消息可选用重发操作。
    pub fn can_resend(&self) -> bool {
        self.kind == Kind::User && self.data["stoppedForResend"] == true && self.data["resentAs"].is_null()
    }

    /// What the chat shows as a message: the user's, and each turn's final reply.
    pub fn is_message(&self) -> bool {
        self.kind == Kind::User || self.is_final() || self.data["connectionRequest"].is_object()
    }

    /// An artifact card's artifact id (`docs/features/artifacts.md`): `o` opens it, `f` saves it.
    pub fn artifact(&self) -> Option<&str> {
        if self.is_final() { self.data["artifact"]["id"].as_str() } else { None }
    }

    /// 派工详情、交接正文与通话记录均通过既有 o 键展开，默认保持折叠。
    pub fn unfolds(&self) -> bool {
        crate::tui::view::unfoldable(self).is_some()
            || (self.kind == Kind::Notice && (self.call().is_some() || self.data["deliveryRows"].is_array()))
    }

    /// The voice call this was said in, or that this line ends (`chat::calls`).
    pub fn call(&self) -> Option<&str> {
        self.data["call"].as_str()
    }

    /// A failure notice that offers adding a fallback agent (`A`).
    pub fn adds_fallback(&self) -> bool {
        self.kind == Kind::Notice && self.data["addFallback"] == true
    }

    /// A failed routine run's notice that offers running it again (`F`).
    pub fn retries(&self) -> bool {
        self.kind == Kind::Notice && self.data["retry"] == true && self.data["runId"].is_string()
    }

    /// A notice for a bot-to-bot message or request (`chat::team`).
    pub fn is_bot_message(&self) -> bool {
        self.kind == Kind::Notice
            && self.data["botMessage"].is_object()
            && ["sourceBotId", "targetBotId", "text"].iter().all(|k| self.data["botMessage"][k].is_string())
    }

    pub fn pending(&self) -> bool {
        self.kind == Kind::Permission && self.data["status"] == "pending"
    }

    /// A message of the user's waiting for its turn: it shows above the composer, not in the chat.
    pub fn queued(&self) -> bool {
        self.kind == Kind::User && self.data["status"] == "queued"
    }

    /// Approval options in the apps' order: allow once, allow always, reject once, reject always.
    pub fn options(&self) -> Vec<(String, String, String)> {
        let rank = |k: &str| match k {
            "allow_once" => 0,
            "allow_always" => 1,
            "reject_once" => 2,
            "reject_always" => 3,
            _ => 9,
        };
        let mut o: Vec<(String, String, String)> = self.data["options"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| {
                let s = |k: &str| o[k].as_str().unwrap_or_default().to_owned();
                (s("optionId"), s("name"), s("kind"))
            })
            .collect();
        o.sort_by_key(|(_, _, k)| rank(k));
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 混合状态不能误报全体停止，未知状态及空卡片保留中文兜底。
    #[test]
    fn delivery_summaries_preserve_mixed_target_states() {
        let mut e = Entry {
            id: "d".into(),
            seq: 1,
            turn: 1,
            kind: Kind::Notice,
            created_at: 0,
            data: json!({"deliveryRows":[
                {"status":"cancelled","detail":"对话轮次上限"},{"status":"started"}
            ]}),
        };
        assert_eq!(e.notice_text(), "群内派工：1 项已停止，1 项执行中");
        e.data = json!({"deliveryRows":[]});
        assert_eq!(e.notice_text(), "群内派工状态待更新");
        assert_eq!(Entry::delivery_status("future"), "状态待更新");
    }

    #[test]
    fn permission_options_follow_app_order() {
        let e = Entry {
            id: "p".into(),
            seq: 1,
            turn: 1,
            kind: Kind::Permission,
            data: json!({"status": "pending", "options": [
                {"optionId": "r", "name": "Reject", "kind": "reject_once"},
                {"optionId": "a", "name": "Allow", "kind": "allow_once"},
            ]}),
            created_at: 0,
        };
        assert!(e.pending());
        let kinds: Vec<String> = e.options().into_iter().map(|o| o.2).collect();
        assert_eq!(kinds, ["allow_once", "reject_once"]);
    }
}
