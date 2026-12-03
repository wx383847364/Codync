//! 结果、终态、派生投递与聚合卡片的同事务保存。

use super::{
    COLS, Delivery, REPLY_MENTION, REPLY_NOTICE, Status, TOOL_RETURN, delivery_eligible, get, insert, row, wire,
};
use crate::{
    LockExt,
    store::{BotConfig, Entry, EntryKind, Store, now_ms},
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

/// 后台任务的终态和证据由 Host 提供；开始时间限制发布只能命中原执行。
pub(crate) struct LocalTaskResult<'a> {
    pub started_at: Option<i64>,
    pub status: Status,
    pub detail: &'a str,
    pub text: &'a str,
    pub files: &'a [crate::chat::files::SharedFile],
    pub follow_up: bool,
    pub turn: i64,
    pub guidance: &'a [(String, Guidance)],
}

/// 同一执行接收引导后的结果，随原执行一起落库。
#[derive(Clone, Copy)]
pub enum Guidance {
    Joined,
    Deferred,
    Uncertain,
}

/// 在调用方事务内保存 entry；确定 ID 允许完成保存重试而不重复结果。
pub(super) fn entry(c: &Connection, id: &str, room: &str, kind: EntryKind, turn: i64, data: &Value) -> Result<Entry> {
    super::super::entries::write_entry(c, id, &crate::store::Lane::main(room), kind, turn, data)
}

/// 同一来源事件和 attempt 使用稳定 ID，刷新时只写一次。
pub(super) fn card_key(d: &Delivery) -> String {
    let source = d.source_entry_id.as_deref().or(d.source_execution_id.as_deref()).unwrap_or(&d.id);
    format!("delivery-card-{source}-{}", d.attempt)
}

/// 一次事务只刷新实际变更来源事件，避免对历史卡片重复增 rev。
pub(super) fn cards(c: &Connection, rows: Vec<Delivery>) -> Result<Vec<Entry>> {
    let mut seen = std::collections::HashSet::new();
    rows.into_iter().filter(|d| seen.insert(card_key(d))).map(|d| card(c, &d)).collect()
}

/// 来源事件和 attempt 共享一张卡；工具来源按执行聚合，重试保留新旧卡片。
pub(super) fn card(c: &Connection, d: &Delivery) -> Result<Entry> {
    card_with_waits(c, d, &std::collections::HashMap::new())
}

/// 调度器重建卡片时同时提交实时等待原因与现有活动，不产生额外行。
pub(super) fn card_with_waits(
    c: &Connection,
    d: &Delivery,
    reasons: &std::collections::HashMap<String, String>,
) -> Result<Entry> {
    let source = d.source_entry_id.as_deref().or(d.source_execution_id.as_deref()).unwrap_or(&d.id);
    let id = card_key(d);
    // 卡片重建保留每条投递自己的步骤，重试生成的新卡片没有旧步骤。
    let previous = c
        .query_row("SELECT data FROM entries WHERE id=?1", [&id], |r| r.get::<_, String>(0))
        .optional()?
        .map(|data| serde_json::from_str::<Value>(&data))
        .transpose()?
        .unwrap_or_default();
    let mut st = c.prepare(&format!("SELECT {COLS} FROM deliveries WHERE room_id=?1 AND attempt=?2 AND (source_entry_id=?3 OR (source_entry_id IS NULL AND source_execution_id=?3) OR id=?3) ORDER BY room_seq"))?;
    let deliveries = st.query_map(params![d.room_id, d.attempt, source], row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    let source_data = d
        .source_entry_id
        .as_deref()
        .map(|id| c.query_row("SELECT data FROM entries WHERE id=?", [id], |r| r.get::<_, String>(0)).optional())
        .transpose()?
        .flatten()
        .map(|data| serde_json::from_str::<Value>(&data))
        .transpose()?
        .unwrap_or_default();
    let mut lines = Vec::new();
    let mut items = Vec::new();
    for delivery in &deliveries {
        let name: Option<String> = c
            .query_row("SELECT json_extract(config,'$.name') FROM bots WHERE id=?", [&delivery.target_bot_id], |r| {
                r.get(0)
            })
            .optional()?;
        // 保留原报错，独立的等待原因只在排队时展示。
        let waiting = super::waiting::queue_wait(c, delivery, reasons.get(&delivery.id).map(String::as_str))?;
        let sequence = (matches!(delivery.status, Status::Queued | Status::Claimed | Status::Started))
            .then(|| format!("派工 #{}", delivery.room_seq));
        let detail = [delivery.last_error.as_deref(), waiting.as_deref(), sequence.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        lines.push(format!(
            "{}: {} {}",
            if delivery.is_host_task() { "Host" } else { name.as_deref().unwrap_or(&delivery.target_bot_id) },
            wire(&delivery.status),
            detail
        ));
        let old = previous["deliveryRows"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["deliveryId"] == delivery.id));
        let result_delivery = old.and_then(|row| row["resultDeliveryId"].as_str()).unwrap_or(&delivery.id);
        let structured = super::review::structured(c, delivery)?;
        let result = if structured || matches!(delivery.status, Status::Completed | Status::Failed) {
            visible_result(c, &delivery.room_id, result_delivery, !structured && delivery.status == Status::Failed)?
        } else {
            None
        };
        let mut item = json!({"startedAt":delivery.started_at,"resultId":result,"deliveryId":delivery.id,"targetBotId":delivery.target_bot_id,"status":delivery.status,"detail":detail,"queueWait":waiting,"canGuide": delivery.status == Status::Queued && direct_user_mention(delivery, &source_data),"groupHandoff":super::handoff::projection(c,delivery)?});
        if delivery.is_host_task() {
            item["executor"] = json!("host");
            item["groupHandoff"] = Value::Null;
        }
        if let Some(old) = old {
            item["resultDeliveryId"] = old["resultDeliveryId"].clone();
            item["activity"] = old["activity"].clone();
            if old["startedAt"] != item["startedAt"]
                && let Some(steps) = item["activity"].as_array_mut()
            {
                // 续跑保留旧步骤，但之前未结束的工具不能再次显示为当前动作。
                for step in steps.iter_mut().filter(|step| step["status"] == "in_progress") {
                    step["status"] = "interrupted".into();
                }
            }
        }
        items.push(item);
    }
    let body = source_data["text"].as_str().or(d.body.as_deref()).unwrap_or_default();
    let turn = c.query_row("SELECT COALESCE(MAX(turn),0) FROM entries WHERE bot_id=?", [&d.room_id], |r| r.get(0))?;
    entry(
        c,
        &id,
        &d.room_id,
        EntryKind::Notice,
        turn,
        &json!({"deliveryId":d.id,"deliveryAttempt":d.attempt,
        "deliveryBody":body,"deliveryRows":items,"parentDeliveryId":d.parent_id,"text":format!("{body}\n{}",lines.join("\n")),"style":"info"}),
    )
}

/// 查找显示在来源群的最终结果，正文优先于仅含文件的回复。
fn visible_result(c: &Connection, room: &str, delivery: &str, failed: bool) -> Result<Option<String>> {
    let text = format!("delivery-result-{delivery}");
    Ok(c.query_row(
        "SELECT id FROM entries WHERE bot_id=?1 AND kind='agent' AND json_extract(data,'$.deliveryId')=?2
         AND json_extract(data,'$.final') IS 1 AND json_extract(data,'$.removed') IS NOT 1
         AND (NOT ?4 OR json_extract(data,'$.localTask') IS 1)
         ORDER BY (id=?3) DESC,seq DESC LIMIT 1",
        params![room, delivery, text, failed],
        |r| r.get(0),
    )
    .optional()?)
}

/// 仅允许原始用户消息中明确 @ 的投递加入当前执行。
pub(super) fn direct_user_mention(delivery: &Delivery, source: &Value) -> bool {
    delivery.source_kind == "user"
        && delivery.attempt == 1
        && source["directMentions"].as_array().is_some_and(|ids| ids.iter().any(|id| *id == delivery.target_bot_id))
}

impl Store {
    /// 仅在原投递仍执行时保存可公开的工具类别与状态，步骤上限避免长回合撑大事件。
    pub(crate) fn record_delivery_activity(
        &self,
        id: &str,
        bot: &str,
        started_at: Option<i64>,
        step: &str,
        label: &str,
        status: &str,
    ) -> Result<Vec<Entry>> {
        let mut c = self.db.locked();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(delivery) = get(&tx, id)?.filter(|d| {
            d.target_bot_id == bot && d.status == Status::Started && d.started_at == started_at && !d.held_after_pause()
        }) else {
            return Ok(vec![]);
        };
        let key = card_key(&delivery);
        let Some((turn, raw)) = tx
            .query_row("SELECT turn,data FROM entries WHERE id=? AND bot_id=?", params![key, delivery.room_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        else {
            return Ok(vec![]);
        };
        let mut data: Value = serde_json::from_str(&raw)?;
        let Some(row) =
            data["deliveryRows"].as_array_mut().and_then(|rows| rows.iter_mut().find(|row| row["deliveryId"] == id))
        else {
            return Ok(vec![]);
        };
        if !row["activity"].is_array() {
            row["activity"] = json!([]);
        }
        let Some(steps) = row["activity"].as_array_mut() else { return Ok(vec![]) };
        let update = json!({"id":step,"label":label,"status":status,"at":now_ms()});
        if let Some(index) = steps.iter().position(|event| event["id"] == step) {
            if steps[index]["status"] == status && steps[index]["label"] == label {
                return Ok(vec![]);
            }
            steps.remove(index);
        }
        if steps.len() >= 12 {
            steps.remove(0);
        }
        steps.push(update);
        let updated = entry(&tx, &key, &delivery.room_id, EntryKind::Notice, turn, &data)?;
        tx.commit()?;
        Ok(vec![updated])
    }

    /// 从成员状态定位本群最近的原派工；历史卡片无需先加载到客户端。
    pub(crate) fn latest_member_delivery(&self, room: &str, bot: &str) -> Result<Option<(String, String)>> {
        let c = self.db.locked();
        super::member_session::member(&c, room, bot)?;
        let delivery = c
            .query_row(
                &format!(
                    "SELECT {COLS} FROM deliveries WHERE room_id=?1 AND target_bot_id=?2 ORDER BY (status='started') DESC,room_seq DESC LIMIT 1"
                ),
                params![room, bot],
                row,
            )
            .optional()?;
        Ok(delivery.map(|delivery| (card_key(&delivery), delivery.id)))
    }

    /// 结果、带条件终态和后续 @ 同事务保存；迟到结果只留记录，不复活已取消执行。
    pub fn complete_delivery(
        &self,
        id: &str,
        status: Status,
        text: Option<&str>,
        detail: Option<&str>,
        turn: i64,
        guidance: &[(String, Guidance)],
    ) -> Result<Vec<Entry>> {
        self.finish_delivery(id, status, text, detail, turn, guidance, None)
    }

    /// 任务排队和执行状态通过现有派工卡同步给所有客户端。
    pub(crate) fn local_task_activity(&self, id: &str, started_at: Option<i64>, detail: &str) -> Result<Vec<Entry>> {
        let mut c = self.db.locked();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(d) = get(&tx, id)?.filter(|d| d.status == Status::Started && d.started_at == started_at) else {
            return Ok(vec![]);
        };
        if !delivery_eligible(&tx, &d)? {
            return Ok(vec![]);
        }
        tx.execute("UPDATE deliveries SET last_error=?2 WHERE id=?1", params![id, detail])?;
        let entries = vec![card(&tx, &d)?];
        tx.commit()?;
        Ok(entries)
    }

    /// 复用群回复、证据快照和阶段回传事务，失败也有可查结果。
    pub(crate) fn complete_local_task(&self, id: &str, local: &LocalTaskResult<'_>) -> Result<Vec<Entry>> {
        self.finish_delivery(
            id,
            local.status,
            Some(local.text),
            Some(local.detail),
            local.turn,
            local.guidance,
            Some(local),
        )
    }

    /// 终态及来源群材料一起写入；普通模型和本地任务共用相同投递生命周期。
    #[allow(clippy::too_many_arguments)]
    fn finish_delivery(
        &self,
        id: &str,
        status: Status,
        text: Option<&str>,
        detail: Option<&str>,
        turn: i64,
        guidance: &[(String, Guidance)],
        local: Option<&LocalTaskResult<'_>>,
    ) -> Result<Vec<Entry>> {
        let mut c = self.db.locked();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(d) = get(&tx, id)? else {
            if local.is_some() {
                return Ok(vec![]);
            }
            anyhow::bail!("unknown delivery");
        };
        if let Some(local) = local
            && (d.started_at != local.started_at
                || (!d.held_after_pause() && d.status != Status::Started)
                || !delivery_eligible(&tx, &d)?)
        {
            return Ok(vec![]);
        }
        // 暂停后的旧回合可能在继续请求之后才退出。它的片段已保存在执行记录中，
        // 不能写入共享的最终结果 ID，也不能触发派工；同一成员会等它退出才重新领取。
        if d.held_after_pause() {
            let entries = super::pause::interrupt_guidance(&tx, guidance)?;
            tx.commit()?;
            return Ok(entries);
        }
        // 正式交付和验收由工具发布。模型回合只结算执行，避免重复发布或把正文当成 @ 派工。
        let (status, text, detail) = if matches!(d.source_kind.as_str(), super::PRODUCE | super::REVIEW) {
            if super::review::structured(&tx, &d)? {
                (
                    if status == Status::NoReply { Status::Completed } else { status },
                    None,
                    if status == Status::NoReply { None } else { detail },
                )
            } else {
                (
                    if status == Status::Completed { Status::NoReply } else { status },
                    None,
                    detail.or(Some("需要结构化提交才能交付或验收")),
                )
            }
        } else {
            (status, text, detail)
        };
        let changed = tx.execute("UPDATE deliveries SET status=?2,finished_at=?3,last_error=?4 WHERE id=?1 AND status IN ('claimed','started')",
            params![id,wire(&status),now_ms(),detail])?;
        let deleted: bool =
            tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM bots WHERE id=? AND deleted=0)", [&d.room_id], |r| r.get(0))?;
        if deleted {
            tx.commit()?;
            return Ok(vec![]);
        }
        if changed == 0
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM entries WHERE id=?)",
                [format!("delivery-result-{id}")],
                |r| r.get::<_, bool>(0),
            )?
        {
            tx.commit()?;
            return Ok(vec![]);
        }
        let result_id = format!("delivery-result-{id}");
        let mut entries = Vec::new();
        if changed == 1 {
            entries.extend(super::handoff::discard(&tx, &d)?);
        }
        if let Some(text) = text {
            let mut data = json!({"text":text,"author":d.target_bot_id,
                "deliveryId":id,"final":changed==1 && status==Status::Completed,"late":changed==0});
            // 最终回复在完成事务内重新检查通话是否已结束，迟到结果不会重入已关闭通话。
            let source = d.batch_root_id.as_deref().or(d.source_entry_id.as_deref());
            let call: Option<String> = tx.query_row(
                "SELECT json_extract(data,'$.call') FROM entries WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM kv WHERE k='call.ended.' || json_extract(data,'$.call'))",
                [source], |r| r.get(0)).optional()?.flatten();
            if let Some(call) = call {
                data["call"] = call.into();
            }
            if let Some(local) = local {
                // 机器摘要可查且可定位，附件沿用现有群文件消息及下载鉴权。
                data["final"] = true.into();
                data["localTask"] = true.into();
                if d.is_host_task() {
                    data["executor"] = json!("host");
                }
                let evidence_id = format!("delivery-evidence-{id}");
                if !local.files.is_empty() {
                    data["localTaskEvidenceId"] = json!(evidence_id);
                }
                entries.push(entry(&tx, &result_id, &d.room_id, EntryKind::Agent, turn, &data)?);
                if !local.files.is_empty() {
                    entries.push(entry(
                        &tx,
                        &evidence_id,
                        &d.room_id,
                        EntryKind::Agent,
                        turn,
                        &json!({"text":"Local task evidence","author":d.target_bot_id,"deliveryId":id,
                            "final":true,"files":local.files,"executor":data["executor"]}),
                    )?);
                }
            } else {
                entries.push(entry(&tx, &result_id, &d.room_id, EntryKind::Agent, turn, &data)?);
            }
        }
        if changed == 1 && status == Status::Completed && !d.is_host_task() && local.is_none_or(|local| local.follow_up)
        {
            // 只从本次投递实际发布的文件回传，文件名中的 @ 不是成员提及。
            let source = match text {
                Some(_) => Some(result_id),
                None if d.source_kind == TOOL_RETURN => tx.query_row(
                    "SELECT id FROM entries WHERE bot_id=?1 AND kind='agent' AND json_extract(data,'$.deliveryId')=?2 AND json_array_length(data,'$.files')>0 ORDER BY seq DESC LIMIT 1",
                    params![d.room_id, d.id], |r| r.get(0),
                ).optional()?,
                None => None,
            };
            if let Some(source) = source {
                // 任务输出是证据数据，文字中的 @ 不具备派工授权。
                entries.extend(route_result(&tx, &d, &source, if local.is_some() { None } else { text }, turn)?);
            }
        }
        // 引导与原执行共用结果，但每条来源消息保留自己的投递记录。
        let joined_result = if changed == 1 && status == Status::Completed {
            visible_result(&tx, &d.room_id, &d.id, false)?
        } else {
            None
        };
        let original = d.id.clone();
        let mut joined = Vec::new();
        let mut changed_rows = vec![d];
        for (id, outcome) in guidance {
            let (next, detail) = match outcome {
                Guidance::Joined => (status, "已引导当前对话"),
                Guidance::Deferred => (Status::Queued, "等待下一回合"),
                Guidance::Uncertain => (Status::Interrupted, "引导结果不确定，请检查后重试"),
            };
            let queued = next == Status::Queued;
            let count = tx.execute(
                "UPDATE deliveries SET status=?2,finished_at=?3,started_at=CASE WHEN ?4 THEN NULL ELSE started_at END,last_error=?5 WHERE id=?1 AND status='started'",
                params![id, wire(&next), (!queued).then(now_ms), queued, detail],
            )?;
            if count == 1
                && let Some(delivery) = get(&tx, id)?
            {
                if matches!(outcome, Guidance::Joined) && joined_result.is_some() {
                    joined.push(id.clone());
                }
                changed_rows.push(delivery);
            }
        }
        for mut card in cards(&tx, changed_rows)? {
            let mut edited = false;
            for row in card.data["deliveryRows"].as_array_mut().into_iter().flatten() {
                if row["deliveryId"].as_str().is_some_and(|id| joined.iter().any(|joined| joined == id)) {
                    row["resultId"] = json!(joined_result);
                    row["resultDeliveryId"] = json!(original);
                    edited = true;
                }
            }
            if edited {
                card = entry(&tx, &card.id, &card.bot_id, EntryKind::Notice, card.turn, &card.data)?;
            }
            entries.push(card);
        }
        tx.commit()?;
        Ok(entries)
    }
}

/// 只派发正文里的有效提及和明确要求的回传，目标、结果和终态共用事务。
fn route_result(c: &Connection, d: &Delivery, source: &str, text: Option<&str>, turn: i64) -> Result<Vec<Entry>> {
    let config: String = c.query_row("SELECT config FROM bots WHERE id=? AND deleted=0", [&d.room_id], |r| r.get(0))?;
    let group: BotConfig = serde_json::from_str(&config)?;
    // 已关闭时仍可保存迟到记录，但不能在同一事务派生新的工作。
    if group.stage.as_ref().is_some_and(crate::store::StageGroup::read_only) {
        return Ok(vec![]);
    }
    let mut members = Vec::new();
    for id in &group.members {
        let config: Option<String> =
            c.query_row("SELECT config FROM bots WHERE id=? AND deleted=0", [id], |r| r.get(0)).optional()?;
        if let Some(config) = config {
            members.push(serde_json::from_str::<BotConfig>(&config)?);
        }
    }
    let mut entries = Vec::new();
    // 同一执行已用工具派工的目标，最终展示性 @ 不再产生第二份投递。
    let tasked = c
        .prepare("SELECT target_bot_id FROM deliveries WHERE source_execution_id=? AND kind='task'")?
        .query_map([&d.id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (mut targets, direct) = match crate::chat::mentions::route(text.unwrap_or_default(), &[], &members, None) {
        Ok((mut targets, direct)) => {
            targets.retain(|target| target != &d.target_bot_id && !tasked.contains(target));
            (targets, direct)
        }
        Err(error) => {
            entries.push(entry(
                c,
                &format!("delivery-route-error-{}", d.id),
                &d.room_id,
                EntryKind::Notice,
                turn,
                &json!({"text":error.to_string(),"style":"error","deliveryId":d.id}),
            )?);
            (Vec::new(), Vec::new())
        }
    };
    // 明确请求的结果只回给原发起人一次，展示性的 @ 复用同一投递。
    if group.stage.is_some()
        && d.source_kind == TOOL_RETURN
        && let Some(sender) = d.source_bot_id.as_ref()
        && members.iter().any(|member| &member.id == sender)
        && !targets.contains(sender)
    {
        targets.push(sender.clone());
    }
    for target in targets {
        let mut next = Delivery::speak(&d.room_id, source, &target);
        // 自动结果回传和广播也创建回合，但没有直接点名的回应要求。
        next.source_kind = if direct.contains(&target) { REPLY_MENTION } else { REPLY_NOTICE }.into();
        next.source_bot_id = Some(d.target_bot_id.clone());
        next.source_execution_id = Some(d.id.clone());
        next.batch_root_id.clone_from(&d.batch_root_id);
        // 轮次和链深仅用于追踪，不能把仍需回复的任务截断。
        next.round = d.round.saturating_add(1);
        next.chain_depth = d.chain_depth.saturating_add(1);
        let next = insert(c, &next)?;
        entries.push(card(c, &next)?);
    }
    Ok(entries)
}
