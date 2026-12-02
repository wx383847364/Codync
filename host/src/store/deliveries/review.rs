//! 登记、结构化交付和验收结论与既有群派工共用 SQLite 事务。

use super::{Delivery, Kind, Status, completion, eligible, get, insert, task_capacity};
use crate::{
    LockExt,
    group_review::{Config, Outcome, Snapshot, Submission, Task, Verdict},
    store::{Entry, EntryKind, Store},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fmt::Write as _, path::PathBuf};

mod admission;
use admission::{bump_worktree_epoch, worktree_available};

pub(crate) const PRODUCE: &str = "review_produce";
pub(crate) const REVIEW: &str = "review_verify";
const ESCALATE: &str = "review_escalate";
const VISIBLE_CHANGES: usize = 32;

#[derive(Deserialize, Serialize)]
pub(crate) struct ReviewTask {
    pub config: Config,
    version: String,
    task: Task,
    baseline: Snapshot,
    #[serde(default)]
    strict_files: bool,
    submitted: Option<Submitted>,
    verdict: Option<RecordedVerdict>,
}

#[derive(Deserialize, Serialize)]
struct Submitted {
    input: Submission,
    reply: Value,
    snapshot: Option<Snapshot>,
}

#[derive(Deserialize, Serialize)]
struct RecordedVerdict {
    input: Verdict,
    reply: Value,
}

pub(crate) type ScanDecision = std::result::Result<(Snapshot, Vec<PathBuf>), (&'static str, String)>;

impl ReviewTask {
    /// 传输重试返回同一回执，内容变化通过新一轮授权登记。
    pub(crate) fn submission_retry(&self, input: &Submission) -> Result<Option<Value>> {
        if let Some(submitted) = &self.submitted {
            ensure!(&submitted.input == input, "A changed delivery requires a newly authorized review round");
            return Ok(Some(submitted.reply.clone()));
        }
        Ok(None)
    }

    /// 重传固定原结论，即使第一次提交时 Host 已将通过转为阻塞。
    pub(crate) fn verdict_retry(&self, input: &Verdict) -> Result<Option<Value>> {
        if let Some(verdict) = &self.verdict {
            ensure!(&verdict.input == input, "This review already has a formal verdict");
            return Ok(Some(verdict.reply.clone()));
        }
        Ok(None)
    }

    /// 只比较登记后的变化。默认报告额外文件，只有发起人明确启用严格模式才阻塞。
    pub(crate) fn check_delivery(&self, snapshot: Snapshot) -> ScanDecision {
        let changes = self.baseline.changed(&snapshot).map_err(|error| ("invalid_baseline", format!("{error:#}")))?;
        if self.strict_files
            && let Some(warning) = self.file_warning(&changes)
        {
            return Err(("out_of_scope", warning));
        }
        Ok((snapshot, changes))
    }

    /// 仅收集少量示例，提示仍显示实际越界总数和省略范围。
    fn file_warning(&self, changes: &[PathBuf]) -> Option<String> {
        let mut examples = Vec::new();
        let mut total = 0;
        for path in changes.iter().filter(|path| !self.task.files.contains(*path)) {
            total += 1;
            if examples.len() < 12 {
                examples.push(self.config.file_label(path));
            }
        }
        (total != 0).then(|| {
            let omitted = total - examples.len();
            let names = examples.join("、");
            if omitted == 0 {
                format!("检测到 {total} 个清单外变化：{names}")
            } else {
                format!("检测到 {total} 个清单外变化：{names}（另有 {omitted} 个）")
            }
        })
    }

    /// 仅登记文件允许附带短文本预览。
    pub(crate) fn files(&self) -> &BTreeSet<PathBuf> {
        &self.task.files
    }

    /// 通过验收之前复核相同的完整交付指纹。
    pub(crate) fn delivered_snapshot(&self) -> Option<&Snapshot> {
        self.submitted.as_ref()?.snapshot.as_ref()
    }
}

/// 原用户授权、制作及验收投递使用稳定行身份，避免重复提交生成另一张卡。
pub(super) fn schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS group_review_config (
            room TEXT PRIMARY KEY, version TEXT NOT NULL, config TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS group_review_tasks (
            authorization TEXT PRIMARY KEY, room TEXT NOT NULL, worktree TEXT, producer TEXT NOT NULL UNIQUE,
            reviewer TEXT UNIQUE, record TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS group_review_worktree ON group_review_tasks(worktree);
        CREATE INDEX IF NOT EXISTS group_review_room ON group_review_tasks(room);",
    )?;
    // 早期本地试用的私有正文可从原快照恢复，通用历史只保留公开交付。
    db.execute("UPDATE deliveries SET body=NULL WHERE source_kind=?1 AND body IS NOT NULL", [REVIEW])?;
    Ok(())
}

/// 重读真实投递，扫描期间发生的暂停、恢复或取消均使旧回合失效。
fn live(db: &Connection, execution: &Delivery) -> Result<()> {
    let current = get(db, &execution.id)?.context("Group assignment ended")?;
    ensure!(
        current.status == Status::Started
            && current.started_at == execution.started_at
            && current.target_bot_id == execution.target_bot_id
            && current.room_id == execution.room_id,
        "Group assignment ended"
    );
    ensure!(
        eligible(db, &current.room_id, &current.target_bot_id, current.source_bot_id.as_deref())?,
        "Review participant left the group"
    );
    Ok(())
}

/// 读取需要的阶段记录，并检查配置版本与持久执行资格。
fn by_delivery(db: &Connection, execution: &Delivery, reviewer: bool) -> Result<ReviewTask> {
    live(db, execution)?;
    ensure!(
        execution.source_kind == if reviewer { REVIEW } else { PRODUCE },
        "This execution has no matching review role"
    );
    task_for(db, execution)
}

/// 提交才加载完整指纹，领取和启动只查询配置版本与参与者。
fn task_for(db: &Connection, execution: &Delivery) -> Result<ReviewTask> {
    ensure!(eligible_review(db, execution)?, "Review configuration or participants changed");
    let raw: String = db
        .query_row("SELECT record FROM group_review_tasks WHERE producer=?1 OR reviewer=?1", [&execution.id], |row| {
            row.get(0)
        })
        .optional()?
        .context("This review assignment is no longer registered")?;
    Ok(serde_json::from_str(&raw)?)
}

/// 仅在指定验收人的回合中从固定快照加载材料，通用群历史只读取公开结果。
pub(in crate::store) fn private_material(db: &Connection, delivery: &Delivery) -> Result<String> {
    ensure!(delivery.source_kind == REVIEW, "This execution is not a review assignment");
    let record = task_for(db, delivery)?;
    let submitted = record.submitted.as_ref().context("Review delivery is missing")?;
    let snapshot = submitted.snapshot.as_ref().context("Review snapshot is missing")?;
    let changes = record.baseline.changed(snapshot)?;
    Ok(serde_json::to_string(&json!({
        "checks":record.task.checks,
        "changes":record.baseline.changes_for_review(snapshot, &changes[..changes.len().min(VISIBLE_CHANGES)], |path| record.config.file_label(path)),
        "changedFileCount":changes.len(),
        "summary":submitted.input.summary,"evidence":submitted.input.evidence,
        "fileWarning":record.file_warning(&changes),"sourceDeliveryId":delivery.source_execution_id,
        "authorizationId":delivery.batch_root_id
    }))?)
}

/// 群删除与验收快照清理共用同一事务。
pub(in crate::store) fn purge_room(db: &Connection, room: &str) -> Result<()> {
    db.execute("DELETE FROM group_review_tasks WHERE room=?1", [room])?;
    db.execute("DELETE FROM group_review_config WHERE room=?1", [room])?;
    db.execute(
        "UPDATE deliveries SET body=NULL WHERE room_id=?1 AND source_kind IN (?2,?3,?4)",
        params![room, PRODUCE, REVIEW, ESCALATE],
    )?;
    Ok(())
}

/// 读取本群可见证据的消息引用和原共享文件，复用已有结果卡附件展示。
fn evidence(db: &Connection, room: &str, ids: &[String]) -> Result<(String, Vec<crate::chat::files::SharedFile>)> {
    let mut query = db.prepare_cached(
        "SELECT data FROM entries WHERE id=?1 AND bot_id=?2 AND COALESCE(json_extract(data,'$.removed'),0)=0
            AND (kind='user' OR (kind='agent' AND json_extract(data,'$.final')=1))",
    )?;
    let mut text = String::new();
    let mut files = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        let raw: String = query
            .query_row(params![id, room], |row| row.get(0))
            .optional()?
            .with_context(|| format!("Evidence {id:?} is not a visible group message"))?;
        let data: Value = serde_json::from_str(&raw)?;
        let snippet = data["text"]
            .as_str()
            .unwrap_or_default()
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .chars()
            .take(120)
            .collect::<String>();
        let _ = write!(text, "\n- {snippet}（消息 {id}）");
        if let Some(shared) = data["files"].as_array() {
            for item in shared {
                let file: crate::chat::files::SharedFile = serde_json::from_value(item.clone())?;
                if seen.insert(file.id.clone()) {
                    files.push(file);
                }
            }
        }
    }
    Ok((text, files))
}

/// 在原批次中创建有明确来源的一次执行，结构化文本不会驱动正文路由。
fn child(source: &Delivery, kind: &str, target: &str, event: Option<String>, body: Option<String>) -> Delivery {
    let mut next = Delivery::speak(&source.room_id, "", target);
    next.kind = Kind::Task;
    next.source_kind = kind.into();
    next.source_entry_id = event;
    next.source_execution_id = Some(source.id.clone());
    next.source_bot_id = Some(source.target_bot_id.clone());
    next.batch_root_id.clone_from(&source.batch_root_id);
    next.round = source.round.saturating_add(1);
    next.chain_depth = source.chain_depth.saturating_add(1);
    next.body = body;
    next
}

/// 结构化群结果使用现有消息入口与稳定 ID，避免完成时覆盖或二次发布。
fn result(db: &Connection, source: &Delivery, text: &str, detail: &Value, ids: &[String]) -> Result<Entry> {
    let (references, files) = evidence(db, &source.room_id, ids)?;
    let text = if references.is_empty() { text.to_owned() } else { format!("{text}\n\n证据{references}") };
    let turn =
        db.query_row("SELECT COALESCE(MAX(turn),0) FROM entries WHERE bot_id=?1", [&source.room_id], |row| row.get(0))?;
    completion::entry(
        db,
        &format!("delivery-result-{}", source.id),
        &source.room_id,
        EntryKind::Agent,
        turn,
        &json!({"text":text,"author":source.target_bot_id,"deliveryId":source.id,"final":true,"review":detail,"files":files}),
    )
}

/// 只在需要处理的状态下投递负责人，自己执行时工具回执已送达。
fn escalate(db: &Connection, source: &Delivery, leader: &str, report: &Entry) -> Result<Option<Entry>> {
    // 满额时仍保留正式结果，附加通知不得占用额外容量。
    if leader == source.target_bot_id || !task_capacity(db, Some(&source.target_bot_id))? {
        return Ok(None);
    }
    let next = child(
        source,
        ESCALATE,
        leader,
        Some(report.id.clone()),
        Some(format!("处理这条验收异常，需要时请用户裁决。结论原文在本群消息 {}。", report.id)),
    );
    Ok(Some(completion::card(db, &insert(db, &next)?)?))
}

/// 持久通知结果已经由工具发布，模型收尾不再以自由文本覆盖该结果。
pub(super) fn structured(db: &Connection, execution: &Delivery) -> Result<bool> {
    if !matches!(execution.source_kind.as_str(), PRODUCE | REVIEW) {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM entries WHERE id=?1 AND json_type(data,'$.review')='object')",
        [format!("delivery-result-{}", execution.id)],
        |row| row.get(0),
    )?)
}

/// 验收/制作领取时重新核对活跃配置和人员；异常通知仍由普通队列取消逻辑约束。
pub(super) fn eligible_review(db: &Connection, delivery: &Delivery) -> Result<bool> {
    if !matches!(delivery.source_kind.as_str(), PRODUCE | REVIEW) {
        return Ok(true);
    }
    let roles: Option<(String, String, String)> = db
        .query_row(
            "SELECT json_extract(cfg.config,'$.leader'),json_extract(cfg.config,'$.reviewer'),maker.target_bot_id
         FROM group_review_tasks r JOIN group_review_config cfg ON cfg.room=r.room
         JOIN deliveries maker ON maker.id=r.producer
         WHERE (r.producer=?1 OR r.reviewer=?1) AND r.room=?2 AND cfg.version=json_extract(r.record,'$.version')",
            params![delivery.id, delivery.room_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((lead, reviewer, maker)) = roles else { return Ok(false) };
    for member in [&lead, &reviewer, &maker] {
        if !eligible(db, &delivery.room_id, member, None)? {
            return Ok(false);
        }
    }
    Ok(!super::super::bots::stage_closed(db, &delivery.room_id)?)
}

/// 即使批次等到运行超时，结构化后继也必须等来源执行完成。
pub(super) fn wait_for_source(db: &Connection, delivery: &Delivery) -> Result<bool> {
    if !matches!(delivery.source_kind.as_str(), PRODUCE | REVIEW | ESCALATE) {
        return Ok(false);
    }
    Ok(match delivery.source_execution_id.as_deref().map(|id| get(db, id)).transpose()?.flatten() {
        Some(source) => matches!(source.status, Status::Queued | Status::Claimed | Status::Started | Status::Paused),
        None => false,
    })
}

impl Store {
    /// 保存交付和验收卡，或发布阻塞与负责人通知。重复的结构化提交不产生任何写入。
    pub(crate) fn submit_review(
        &self,
        execution: &Delivery,
        input: Submission,
        decision: ScanDecision,
    ) -> Result<(Value, Vec<Entry>)> {
        let mut db = self.db.locked();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut record = by_delivery(&tx, execution, false)?;
        if let Some(reply) = record.submission_retry(&input)? {
            return Ok((reply, vec![]));
        }
        let (reply, entries, snapshot, reviewer) = match decision {
            Ok((snapshot, changes)) => {
                // 满额时不持久化无法继续的交付，原回合可重试。
                ensure!(task_capacity(&tx, Some(&execution.target_bot_id))?, "群派工容量已满，验收尚未入队");
                let warning = record.file_warning(&changes);
                let visible_files =
                    changes.iter().take(VISIBLE_CHANGES).map(|path| record.config.file_label(path)).collect::<Vec<_>>();
                let text = match &warning {
                    Some(warning) => {
                        format!("已交付，待独立验收\n{warning}。请确认额外改动是否必要。\n{}", input.summary)
                    }
                    None => format!("已交付，待独立验收\n{}", input.summary),
                };
                let report = result(
                    &tx,
                    execution,
                    &text,
                    &json!({"state":"awaitingReview","evidence":input.evidence,"changedFiles":visible_files,"changedFileCount":changes.len(),"fileWarning":warning}),
                    &input.evidence,
                )?;
                // 普通历史使用公开结果，详细快照单独交给指定验收人。
                let next =
                    insert(&tx, &child(execution, REVIEW, &record.config.reviewer, Some(report.id.clone()), None))?;
                let card = completion::card(&tx, &next)?;
                (
                    json!({"status":"queued","deliveryId":next.id,"resultId":report.id,"fileWarning":warning}),
                    vec![report, card],
                    Some(snapshot),
                    Some(next.id),
                )
            }
            Err((category, reason)) => {
                let report = result(
                    &tx,
                    execution,
                    &format!("交付检查已阻塞\n{reason}"),
                    &json!({"state":"blocked","category":category,"evidence":input.evidence}),
                    &input.evidence,
                )?;
                let mut entries = vec![report.clone()];
                entries.extend(escalate(&tx, execution, &record.config.leader, &report)?);
                (
                    json!({"status":"blocked","category":category,"reason":reason,"resultId":report.id}),
                    entries,
                    None,
                    None,
                )
            }
        };
        record.submitted = Some(Submitted { input, reply: reply.clone(), snapshot });
        tx.execute(
            "UPDATE group_review_tasks SET reviewer=?2,record=?3 WHERE producer=?1",
            params![execution.id, reviewer, serde_json::to_string(&record)?],
        )?;
        let mut entries = entries;
        entries.push(completion::card(&tx, execution)?);
        tx.commit()?;
        Ok((reply, entries))
    }

    /// 正式验收只发布一次，异常才生成负责人投递，绝不回派给制造者。
    pub(crate) fn review_verdict(
        &self,
        execution: &Delivery,
        input: Verdict,
        verdict: &Verdict,
    ) -> Result<(Value, Vec<Entry>)> {
        let mut db = self.db.locked();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut record = by_delivery(&tx, execution, true)?;
        if let Some(reply) = record.verdict_retry(&input)? {
            return Ok((reply, vec![]));
        }
        let status = match verdict.outcome {
            Outcome::Passed => "独立验收通过",
            Outcome::Failed => "独立验收未通过",
            Outcome::Blocked => "独立验收阻塞",
        };
        let mut text = format!("{status}\n{}", verdict.summary);
        if !verdict.unverified.is_empty() {
            let _ = write!(text, "\n未验证项 {}", verdict.unverified.join("、"));
        }
        let report = result(&tx, execution, &text, &serde_json::to_value(verdict)?, &verdict.evidence)?;
        let reply = json!({"status":verdict.outcome,"resultId":report.id});
        let mut entries = vec![report.clone()];
        if verdict.outcome != Outcome::Passed {
            entries.extend(escalate(&tx, execution, &record.config.leader, &report)?);
        }
        record.verdict = Some(RecordedVerdict { input, reply: reply.clone() });
        tx.execute(
            "UPDATE group_review_tasks SET record=?2 WHERE reviewer=?1",
            params![execution.id, serde_json::to_string(&record)?],
        )?;
        entries.push(completion::card(&tx, execution)?);
        tx.commit()?;
        Ok((reply, entries))
    }

    /// 已结束回合只允许原角色重放完全相同的已提交回执，不能执行扫描或入队。
    pub(crate) fn review_receipt(
        &self,
        id: &str,
        bot: &str,
        session: Option<&str>,
        tool: &str,
        payload: Value,
    ) -> Result<Option<Value>> {
        let db = self.db.locked();
        let Some(delivery) = get(&db, id)?.filter(|d| {
            d.target_bot_id == bot
                && matches!(
                    (tool, d.source_kind.as_str()),
                    (crate::group_review::SUBMIT, PRODUCE) | (crate::group_review::VERDICT, REVIEW)
                )
        }) else {
            return Ok(None);
        };
        let raw: String =
            db.query_row("SELECT config FROM bots WHERE id=?1 AND deleted=0", [&delivery.room_id], |row| row.get(0))?;
        let group: crate::store::BotConfig = serde_json::from_str(&raw)?;
        let isolated = group.group_session_base.is_some() || group.stage.is_some();
        ensure!(session == isolated.then_some(delivery.room_id.as_str()), "The tool is bound to another conversation");
        let record = task_for(&db, &delivery)?;
        if tool == crate::group_review::SUBMIT {
            record.submission_retry(&serde_json::from_value(payload)?)
        } else {
            record.verdict_retry(&serde_json::from_value(payload)?)
        }
    }

    /// 取回真实制作或验收执行绑定的登记材料。
    pub(crate) fn review_for_delivery(&self, execution: &Delivery, reviewer: bool) -> Result<ReviewTask> {
        by_delivery(&self.db.locked(), execution, reviewer)
    }
}

/// 重试沿用原任务和基线。已经正式提交的执行保留其回执，不能再做一次。
pub(super) fn bind_retry(db: &Connection, old: &Delivery, next: &Delivery) -> Result<()> {
    if !matches!(old.source_kind.as_str(), PRODUCE | REVIEW) {
        return Ok(());
    }
    let record = task_for(db, old)?;
    ensure!(
        if old.source_kind == PRODUCE { record.submitted.is_none() } else { record.verdict.is_none() },
        "This execution already recorded a formal result"
    );
    worktree_available(db, record.config.worktree.as_deref())?;
    if old.source_kind == PRODUCE {
        db.execute("UPDATE group_review_tasks SET producer=?2 WHERE producer=?1", params![old.id, next.id])?;
    } else {
        db.execute("UPDATE group_review_tasks SET reviewer=?2 WHERE reviewer=?1", params![old.id, next.id])?;
    }
    bump_worktree_epoch(db, record.config.worktree.as_deref())?;
    Ok(())
}

#[cfg(test)]
mod tests;
