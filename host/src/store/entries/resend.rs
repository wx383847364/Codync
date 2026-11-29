//! 记录停止来源并原子接受修改后的消息，旧聊天记录继续可查。

use super::{ENTRY_COLS, row_entry, user_by_nonce, write_entry};
use crate::LockExt;
use crate::store::{Entry, EntryKind, Lane, Store};
use anyhow::{Result, ensure};
use rusqlite::OptionalExtension;
use serde_json::Value;

/// 来源已重发、在其他聊天，或并非 Host 确认停止的消息。
#[derive(Debug)]
pub(crate) struct StoppedMessageUnavailable;

impl std::fmt::Display for StoppedMessageUnavailable {
    /// 将不可重发的条件映射为同一个用户可理解的错误。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This stopped message is no longer available to resend.")
    }
}

impl std::error::Error for StoppedMessageUnavailable {}

/// 同一事务读取消息；调用者无需另取数据库锁。
fn get(c: &rusqlite::Connection, id: &str) -> Result<Option<Entry>> {
    Ok(c.query_row(&format!("SELECT {ENTRY_COLS} FROM entries WHERE id=?"), [id], row_entry).optional()?)
}

/// 只允许修改同一聊天中由用户发出的消息，语音通话和登记程序有自己的执行入口。
fn resumable(entry: &Entry, chat: &str) -> bool {
    entry.bot_id == chat
        && entry.kind == EntryKind::User.as_str()
        && entry.data["removed"] != true
        && entry.data["call"].is_null()
        && entry.data["directTask"].is_null()
}

/// 记录用户主动停止的原消息；重复通知保留原有重发关联。
pub(in crate::store) fn mark_stopped(c: &rusqlite::Connection, chat: &str, id: &str) -> Result<Option<Entry>> {
    let Some(mut entry) = get(c, id)?.filter(|entry| resumable(entry, chat)) else { return Ok(None) };
    if entry.data["stoppedForResend"] == true {
        return Ok(None);
    }
    entry.data["stoppedForResend"] = true.into();
    write_entry(c, id, &Lane::main(chat), EntryKind::User, entry.turn, &entry.data).map(Some)
}

/// 重发来源的预校验与事务复核共用同一规则。
fn stopped_source(c: &rusqlite::Connection, chat: &str, id: &str) -> Result<Entry> {
    Ok(get(c, id)?
        .filter(|entry| {
            resumable(entry, chat) && entry.data["stoppedForResend"] == true && entry.data["resentAs"].is_null()
        })
        .ok_or(StoppedMessageUnavailable)?)
}

/// 消费来源和写入新消息处于同一个事务，失败后旧消息仍可重发。
pub(in crate::store) fn accept_resend(c: &rusqlite::Connection, new: &Entry) -> Result<Option<Entry>> {
    let Some(id) = new.data["resendsEntryId"].as_str() else { return Ok(None) };
    let mut original = stopped_source(c, &new.bot_id, id)?;
    original.data["resentAs"] = new.id.clone().into();
    write_entry(c, id, &Lane::main(&new.bot_id), EntryKind::User, original.turn, &original.data).map(Some)
}

/// 使用同一提交 ID 重试时返回已入库消息，不能拿其他请求的 ID 充当本次成功。
pub(in crate::store) fn repeated_user_send(
    c: &rusqlite::Connection,
    chat: &str,
    data: &Value,
) -> Result<Option<Entry>> {
    let Some(nonce) = data["clientNonce"].as_str().filter(|nonce| !nonce.is_empty()) else { return Ok(None) };
    let old = user_by_nonce(c, chat, nonce)?;
    if let Some(entry) = &old {
        ensure!(
            data["resendsEntryId"].is_null() || entry.data["resendsEntryId"] == data["resendsEntryId"],
            "This submission belongs to another message."
        );
    }
    Ok(old)
}

impl Store {
    /// 将私聊消息和原停止消息的关联一起提交，发布顺序由 Hub 维护。
    pub(crate) fn post_private_user(
        &self,
        lane: &Lane,
        turn: i64,
        data: &Value,
    ) -> Result<(Entry, bool, Option<Entry>)> {
        let mut c = self.db.locked();
        let tx = c.transaction()?;
        if let Some(entry) = repeated_user_send(&tx, &lane.chat, data)? {
            return Ok((entry, false, None));
        }
        let entry = write_entry(&tx, &uuid::Uuid::new_v4().to_string(), lane, EntryKind::User, turn, data)?;
        let original = accept_resend(&tx, &entry)?;
        tx.commit()?;
        Ok((entry, true, original))
    }

    /// 在一个读锁内找到已接受的重发，或返回可编辑的来源快照以供参数校验。
    pub(crate) fn stopped_message_for_resend(&self, chat: &str, id: &str, nonce: &str) -> Result<(Entry, bool)> {
        let c = self.db.locked();
        let request = serde_json::json!({"clientNonce": nonce, "resendsEntryId": id});
        if let Some(entry) = repeated_user_send(&c, chat, &request)? {
            return Ok((entry, true));
        }
        Ok((stopped_source(&c, chat, id)?, false))
    }

    /// 私聊 actor 确认停止后原子更新标记，保留该消息当前的其他数据。
    pub(crate) fn mark_stopped_message(&self, chat: &str, id: &str) -> Result<Option<Entry>> {
        mark_stopped(&self.db.locked(), chat, id)
    }
}
