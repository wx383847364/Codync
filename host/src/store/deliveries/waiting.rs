//! 为排队卡片生成可公开的占用回合，当前来源群之外的任务只提示忙碌。
use super::{
    COLS, Delivery, Status,
    completion::{card_key, card_with_waits},
    row,
};
use crate::{
    LockExt,
    store::{Entry, Store},
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use std::collections::HashMap;

/// 按持久队列查找实际占用此成员的投递，调度器补充同批等待；不推测排队中的任务会先运行。
pub(super) fn queue_wait(c: &Connection, d: &Delivery, scheduler: Option<&str>) -> Result<Option<String>> {
    if d.status != Status::Queued || d.is_host_task() {
        return Ok(None);
    }
    if matches!(d.source_kind.as_str(), "review_produce" | "review_verify" | "review_escalate") {
        let source = c.query_row(
            "SELECT room_seq FROM deliveries WHERE id=? AND room_id=? AND status IN ('queued','claimed','started','paused')",
            params![d.source_execution_id, d.room_id],
            // 审核派工必须等来源落下终态，和普通同成员排队不同。
            |row| row.get::<_, i64>(0),
        ).optional()?;
        if let Some(seq) = source {
            return Ok(Some(format!("等待来源派工 #{seq} 结束")));
        }
    }
    let ahead = c
        .query_row(
            "SELECT d.room_id,d.room_seq,COALESCE(json_extract(b.config,'$.name'),'成员')
         FROM deliveries d LEFT JOIN bots b ON b.id=d.target_bot_id
         WHERE d.target_bot_id=?1 AND d.id!=?2 AND d.status IN ('claimed','started')
         ORDER BY CASE d.status WHEN 'started' THEN 0 ELSE 1 END, d.room_seq LIMIT 1",
            params![d.target_bot_id, d.id],
            // 仅正在执行或已领取的持久任务证明成员确实被占用。
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)),
        )
        .optional()?;
    match ahead {
        Some((room, _, _)) if room != d.room_id => Ok(Some("等待该成员结束另一群的回合".to_owned())),
        Some((_, seq, name)) => Ok(Some(format!("等待 {name} 的派工 #{seq} 结束"))),
        None => Ok(scheduler.map(str::to_owned)),
    }
}

impl Store {
    /// 只更新等待对象发生变化的卡片，避免调度器补查反复产生事件。
    pub(crate) fn refresh_delivery_waits(&self, room: &str, reasons: &HashMap<String, String>) -> Result<Vec<Entry>> {
        let mut db = self.db.locked();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let queued = tx
            .prepare(&format!("SELECT {COLS} FROM deliveries WHERE room_id=? AND status='queued'"))?
            .query_map([room], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut previous = HashMap::<String, Value>::new();
        let mut changed = HashMap::new();
        for d in queued {
            let key = card_key(&d);
            if !previous.contains_key(&key) {
                let raw = tx
                    .query_row("SELECT data FROM entries WHERE id=?", [&key], |r| r.get::<_, String>(0))
                    .optional()?;
                let Some(raw) = raw else { continue };
                previous.insert(key.clone(), serde_json::from_str(&raw)?);
            }
            let row = previous
                .get(&key)
                .and_then(|data| data["deliveryRows"].as_array())
                .and_then(|items| items.iter().find(|item| item["deliveryId"] == d.id));
            let waiting = queue_wait(&tx, &d, reasons.get(&d.id).map(String::as_str))?;
            if row.and_then(|item| item["queueWait"].as_str()) != waiting.as_deref() {
                changed.insert(key, d);
            }
        }
        let entries = changed.into_values().map(|d| card_with_waits(&tx, &d, reasons)).collect::<Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(entries)
    }
}
