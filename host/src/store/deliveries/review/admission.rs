//! 本机群配置与用户授权，与工作树扫描及结果提交分开。

use super::{ESCALATE, PRODUCE, REVIEW, ReviewTask, child, live};
use crate::{
    LockExt,
    group_review::{AUTHORIZATION, Config, Snapshot, Task},
    store::{Entry, EntryKind, Store, bots, entries, now_ms},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use super::super::{COLS, Delivery, Kind, completion, eligible, handoff, insert, row, task_capacity};

/// 读取当前版本的本机配置，群资料修改不具有更改验收角色或监控范围的权限。
pub(super) fn config(db: &Connection, room: &str) -> Result<(String, Config)> {
    let (version, raw): (String, String) = db
        .query_row("SELECT version,config FROM group_review_config WHERE room=?1", [room], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?
        .context("Group review is disabled")?;
    Ok((version, serde_json::from_str(&raw)?))
}

/// 所有参与者必须仍在群内，且制作人与验收人必须是不同的真实成员。
fn roles(db: &Connection, room: &str, config: &Config, producer: Option<&str>) -> Result<()> {
    ensure!(!bots::stage_closed(db, room)?, "The stage is closed");
    for member in [&config.leader, &config.reviewer].into_iter().chain(config.producers.iter()) {
        ensure!(eligible(db, room, member, None)?, "A configured review role is no longer a group member");
    }
    ensure!(
        config.producers.iter().any(|id| id != &config.reviewer),
        "Configure at least one producer distinct from the reviewer"
    );
    if let Some(producer) = producer {
        ensure!(
            config.producers.contains(producer) && producer != config.reviewer,
            "Producer is not eligible for independent review"
        );
    }
    Ok(())
}

/// 只允许由显式用户入口生成的负责人本轮消息登记工作。
pub(super) fn registration(
    db: &Connection,
    source: &Delivery,
    producer: &str,
) -> Result<(String, Config, String, String, bool)> {
    live(db, source)?;
    let (version, cfg) = config(db, &source.room_id)?;
    ensure!(
        source.kind == Kind::Speak && source.source_kind == "user" && source.target_bot_id == cfg.leader,
        "Only the room's configured lead may register user-authorized work"
    );
    roles(db, &source.room_id, &cfg, Some(producer))?;
    let auth = source.source_entry_id.clone().context("Missing review authorization")?;
    let (authorized, text, strict_files): (Option<String>, String, bool) = db
        .query_row(
            "SELECT json_extract(data,'$.groupReviewAuthorization'),json_extract(data,'$.text'),
                    COALESCE(json_extract(data,'$.groupReviewStrictFiles'),0)
         FROM entries WHERE id=?1 AND bot_id=?2 AND kind='user' AND COALESCE(json_extract(data,'$.removed'),0)=0",
            params![auth, source.room_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .context("Missing review authorization")?;
    ensure!(authorized.as_deref() == Some(version.as_str()), "This message has no current user review authorization");
    Ok((version, cfg, auth, text, strict_files))
}

impl Store {
    /// 本机设置变动时事务内取消本群的结构化派工，发布后停止对应模型回合。
    pub(crate) fn set_review_config(&self, room: &str, new: Option<&Config>) -> Result<(Vec<Delivery>, Vec<Entry>)> {
        let mut db = self.db.locked();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let room_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM bots WHERE id=?1 AND deleted=0 AND json_extract(config,'$.kind')='group')",
            [room],
            |row| row.get(0),
        )?;
        ensure!(room_exists, "Unknown group");
        if let Some(new) = new {
            roles(&tx, room, new, None)?;
        }
        let previous: Option<String> = tx
            .query_row("SELECT config FROM group_review_config WHERE room=?1", [room], |row| row.get(0))
            .optional()?;
        let previous = previous.map(|raw| serde_json::from_str::<Config>(&raw)).transpose()?;
        if previous.as_ref() == new {
            return Ok((vec![], vec![]));
        }
        if let Some(new) = new {
            tx.execute(
                "INSERT INTO group_review_config VALUES (?1,?2,?3)
                ON CONFLICT(room) DO UPDATE SET version=excluded.version,config=excluded.config",
                params![room, uuid::Uuid::new_v4().to_string(), serde_json::to_string(new)?],
            )?;
        } else {
            tx.execute("DELETE FROM group_review_config WHERE room=?1", [room])?;
        }
        let affected = tx
            .prepare(&format!(
                "SELECT {COLS} FROM deliveries WHERE room_id=?1
            AND source_kind IN (?2,?3,?4) AND status IN ('queued','claimed','started','paused')"
            ))?
            .query_map(params![room, PRODUCE, REVIEW, ESCALATE], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for delivery in &affected {
            tx.execute(
                "UPDATE deliveries SET status='cancelled',finished_at=?2,last_error='群验收配置已变更' WHERE id=?1",
                params![delivery.id, now_ms()],
            )?;
        }
        let mut cards = completion::cards(&tx, affected.clone())?;
        for delivery in &affected {
            cards.extend(handoff::discard(&tx, delivery)?);
        }
        tx.commit()?;
        Ok((affected, cards))
    }

    /// 用户通过现有消息和卡片入口留下独立授权。相同 nonce 重传不会新建任务。
    pub(crate) fn authorize_review(
        &self,
        room: &str,
        nonce: &str,
        text: &str,
        strict_files: bool,
    ) -> Result<(Entry, Entry, bool)> {
        let mut db = self.db.locked();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(entry) = tx
            .query_row(
                &format!(
                    "SELECT {} FROM entries WHERE bot_id=?1 AND kind='user' AND json_extract(data,'$.clientNonce')=?2",
                    entries::ENTRY_COLS
                ),
                params![room, nonce],
                entries::row_entry,
            )
            .optional()?
        {
            ensure!(
                entry.data[AUTHORIZATION].is_string()
                    && entry.data["text"] == text
                    && (entry.data["groupReviewStrictFiles"] == true) == strict_files,
                "This clientNonce already belongs to another request"
            );
            let card = tx.query_row(
                &format!("SELECT {} FROM entries WHERE id=?1", entries::ENTRY_COLS),
                [format!("delivery-card-{}-1", entry.id)],
                entries::row_entry,
            )?;
            return Ok((entry, card, false));
        }
        let (version, cfg) = config(&tx, room)?;
        roles(&tx, room, &cfg, None)?;
        ensure!(!strict_files || cfg.worktree.is_some(), "Strict file review requires a configured worktree");
        let turn =
            tx.query_row("SELECT COALESCE(MAX(turn),0)+1 FROM entries WHERE bot_id=?1", [room], |row| row.get(0))?;
        let id = uuid::Uuid::new_v4().to_string();
        let message = completion::entry(
            &tx,
            &id,
            room,
            EntryKind::User,
            turn,
            &json!({"text":text,"clientNonce":nonce,"status":"sent","resolvedMentions":[cfg.leader],(AUTHORIZATION):version,"groupReviewStrictFiles":strict_files}),
        )?;
        let delivery = insert(&tx, &Delivery::speak(room, &message.id, &cfg.leader))?;
        let card = completion::card(&tx, &delivery)?;
        tx.commit()?;
        Ok((message, card, true))
    }
}

impl Store {
    /// 扫描前先检查授权和角色，扫描后写事务再次核对。
    pub(crate) fn review_registration(&self, execution: &Delivery, producer: &str) -> Result<(String, Config, i64)> {
        let db = self.db.locked();
        let (version, config, _, _, _) = registration(&db, execution, producer)?;
        let epoch = worktree_available(&db, config.worktree.as_deref())?;
        Ok((version, config, epoch))
    }

    /// 登记重传返回首次生成的制作派工。
    pub(crate) fn review_registration_retry(&self, execution: &Delivery, task: &Task) -> Result<Option<Value>> {
        let db = self.db.locked();
        let (_, _, auth, _, _) = registration(&db, execution, &task.producer)?;
        registered(&db, &auth, task)
    }

    /// 基线与制作投递同事务落盘；同一工作树不并发接纳两份工作的基线。
    pub(crate) fn register_review(
        &self,
        source: &Delivery,
        version: &str,
        cfg: &Config,
        task: &Task,
        planned: i64,
        baseline: Snapshot,
    ) -> Result<(Value, Vec<Entry>)> {
        let mut db = self.db.locked();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (current, _, auth, text, strict_files) = registration(&tx, source, &task.producer)?;
        ensure!(version == current, "Review configuration changed while reading the baseline");
        if let Some(reply) = registered(&tx, &auth, task)? {
            return Ok((reply, vec![]));
        }
        let root = cfg.worktree.as_ref().and_then(|path| path.to_str());
        let current_epoch = worktree_available(&tx, cfg.worktree.as_deref())?;
        ensure!(current_epoch == planned, "Another review used the worktree while the baseline was read");
        let policy =
            if strict_files { "严格文件白名单" } else { "预计修改文件（额外改动请说明原因）" };
        let body = format!(
            "{}\n\n验收项 {}\n{policy} {}\n完成后用 submit_review_delivery 提交摘要和本群证据 ID，再以 (pass) 结束。",
            text,
            serde_json::to_string(&task.checks)?,
            serde_json::to_string(&task.files)?
        );
        ensure!(task_capacity(&tx, Some(&source.target_bot_id))?, "群派工容量已满，制作任务尚未登记");
        let next = insert(&tx, &child(source, PRODUCE, &task.producer, None, Some(body)))?;
        let record = ReviewTask {
            config: cfg.clone(),
            version: version.into(),
            task: task.clone(),
            baseline,
            strict_files,
            submitted: None,
            verdict: None,
        };
        tx.execute(
            "INSERT INTO group_review_tasks(authorization,room,worktree,producer,record) VALUES (?1,?2,?3,?4,?5)",
            params![auth, source.room_id, root, next.id, serde_json::to_string(&record)?],
        )?;
        bump_worktree_epoch(&tx, cfg.worktree.as_deref())?;
        let card = completion::card(&tx, &next)?;
        tx.commit()?;
        Ok((json!({"deliveryId":next.id,"status":"queued"}), vec![card]))
    }
}

/// 同一源用户授权只登记一次；改动验收项或制作人需要用户重新授权。
fn registered(db: &Connection, auth: &str, task: &Task) -> Result<Option<Value>> {
    let previous: Option<(String, String)> = db
        .query_row("SELECT producer,record FROM group_review_tasks WHERE authorization=?1", [auth], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    if let Some((id, raw)) = previous {
        let record: ReviewTask = serde_json::from_str(&raw)?;
        ensure!(&record.task == task, "This user authorization already has a different review task");
        return Ok(Some(json!({"deliveryId":id,"status":"queued"})));
    }
    Ok(None)
}

/// 只在事务内核对同工作树是否有制作或待验收任务。
pub(super) fn worktree_available(db: &Connection, root: Option<&std::path::Path>) -> Result<i64> {
    let Some(root) = root.and_then(std::path::Path::to_str) else { return Ok(0) };
    let busy: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM group_review_tasks r JOIN deliveries d ON d.id=r.producer OR d.id=r.reviewer
         WHERE r.worktree=?1 AND d.status IN ('queued','claimed','started','paused'))",
        [root],
        |row| row.get(0),
    )?;
    ensure!(!busy, "Another review task is active in this worktree");
    Ok(db
        .query_row("SELECT CAST(v AS INTEGER) FROM kv WHERE k=?1", [worktree_epoch_key(root)], |row| row.get(0))
        .optional()?
        .unwrap_or(0))
}

/// 记录工作树接纳次数，历史群删除也不能让扫描时持有的代次回退。
pub(super) fn bump_worktree_epoch(db: &Connection, root: Option<&std::path::Path>) -> Result<()> {
    if let Some(root) = root.and_then(std::path::Path::to_str) {
        db.execute(
            "INSERT INTO kv(k,v) VALUES(?1,'1') ON CONFLICT(k) DO UPDATE SET v=CAST(v AS INTEGER)+1",
            [worktree_epoch_key(root)],
        )?;
    }
    Ok(())
}

/// 本地代次不额外保存项目路径明文。
fn worktree_epoch_key(root: &str) -> String {
    format!("review.epoch.{}", crate::agent::registry::sha256_hex(root.as_bytes()))
}
