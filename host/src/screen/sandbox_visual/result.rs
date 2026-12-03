//! 计算结论、保留步骤证据，并向发起验收的聊天交付。
use super::{Evidence, Outcome, Session, Step, StepResult, content};
use crate::LockExt;
use crate::chat::outbox::publish_visual;
use crate::hub::Hub;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::sync::atomic::Ordering;

/// 对照预先声明的要求计算终态，不能把遗漏、未知图像能力或失败升格为通过。
fn verdict(steps: &[Step], evidence: &Evidence, results: &[StepResult]) -> Outcome {
    for outcome in [Outcome::Failed, Outcome::Cancelled, Outcome::Blocked] {
        if results.iter().any(|result| result.status == outcome) {
            return outcome;
        }
    }
    if results.len() != steps.len() || evidence.observed_steps.len() != steps.len() {
        return Outcome::Blocked;
    }
    if steps.iter().enumerate().any(|(n, step)| step.image_required && !evidence.images.contains_key(&(n + 1))) {
        return Outcome::Blocked;
    }
    if steps.iter().enumerate().any(|(n, step)| step.image_required && !evidence.delivered_steps.contains(&(n + 1)))
        || results.iter().any(|result| result.status == Outcome::NeedsConfirmation)
    {
        return Outcome::NeedsConfirmation;
    }
    Outcome::Passed
}

/// 先使会话失效，再关闭测试进程并向发起它的回合发布现有附件和消息。
pub(super) async fn finish(hub: &Hub, run: &Session, mut results: Vec<StepResult>) -> Result<Value> {
    ensure!(results.len() <= run.test.steps.len(), "Too many check results.");
    results.sort_by_key(|result| result.step);
    ensure!(
        results.windows(2).all(|items| items[0].step != items[1].step)
            && results.iter().all(|result| (1..=run.test.steps.len()).contains(&result.step)
                && !result.observation.trim().is_empty()
                && result.observation.len() <= 800),
        "Provide unique check numbers and descriptive observations of at most 800 bytes."
    );
    ensure!(hub.sandbox_visual.stop(&run.bot, Some(run.id)).is_some(), "This visual test has ended.");
    run.cleanup().await;
    let evidence = std::mem::take(&mut *run.evidence.locked());
    let mut outcome = verdict(&run.test.steps, &evidence, &results);
    let pending = evidence.native_progress.as_ref().filter(|p| p.step <= run.test.steps.len());
    if pending.is_some() && matches!(outcome, Outcome::Passed | Outcome::NeedsConfirmation) {
        outcome = Outcome::Blocked;
    }
    let status = outcome.label();
    let title = run.target.title();
    let mut message = format!("{title} · {status}\n\n{}", run.test.goal);
    for result in &results {
        if let Some(pending) = pending
            && result.step >= pending.step
            && result.status == Outcome::Passed
        {
            continue;
        }
        let _ = write!(
            message,
            "\n\n{}. {} — {}. {}",
            result.step,
            run.test.steps[result.step - 1].label,
            result.status.label(),
            result.observation
        );
    }
    if let Some(pending) = pending
        && outcome == Outcome::Blocked
    {
        let _ = write!(
            message,
            "\n\n{}. {} — Required effect not confirmed.",
            pending.step,
            run.test.steps[pending.step - 1].label
        );
    }
    let screenshots = snapshots(hub, run, &evidence, title)?;
    let delivery = publish_visual(hub, &run.bot, run.group.as_deref(), &run.scope, message, screenshots).await;
    record(
        hub,
        run.target.event(),
        outcome.label(),
        if delivery.is_ok() { "none" } else { "delivery" },
        evidence.frames_to_model,
    );
    Ok(content(
        &json!({"status":status,"posted":delivery.is_ok(),"deliveryError":delivery.err().map(|error| format!("{error:#}")),
        "framesToModel":evidence.frames_to_model,"tokenUsage":null}),
        None,
    ))
}

/// 用既有附件存储保存关键帧，收回模型输入时仍能由原聊天的用户查看。
fn snapshots(hub: &Hub, run: &Session, evidence: &Evidence, title: &str) -> Result<Vec<crate::chat::files::Snapshot>> {
    let room = run.scope.room.as_deref().unwrap_or(&run.bot);
    let names = evidence.images.len();
    hub.with_live_bot(room, |_| {
        let file_dir = crate::chat::files::root(room);
        evidence
            .images
            .iter()
            .map(|(step, image)| {
                let name = if names == 1 {
                    format!("{title} visual evidence.png")
                } else if *step == 0 {
                    format!("{title} visual evidence - overview.png")
                } else {
                    format!("{title} visual evidence - step {step}.png")
                };
                crate::chat::files::snapshot_bytes(&file_dir, &name, image)
            })
            .collect::<Result<Vec<_>>>()
    })
}

/// 会话已失效后直接向原聊天发布当前步骤及证据，模型无需再调用结束工具。
pub(super) async fn native_blocked(hub: &Hub, run: &Session, category: &str, detail: &str) {
    run.cleanup().await;
    let evidence = std::mem::take(&mut *run.evidence.locked());
    let title = run.target.title();
    let step = evidence.native_progress.as_ref().map_or(1, |p| p.step);
    let location = run.test.steps.get(step - 1).map_or_else(
        || "Publishing the final result".to_owned(),
        // 正在确认的检查编号与原始清单保持一致。
        |check| format!("{step}. {}", check.label),
    );
    let message = format!("{title} · blocked\n\n{}\n\n{location} — {detail}", run.test.goal);
    let mut files = snapshots(hub, run, &evidence, title).unwrap_or_else(|error| {
        tracing::warn!(%error, "could not save native test evidence");
        Vec::new()
    });
    if let Err(error) =
        crate::chat::outbox::publish_visual_status(hub, &run.bot, &run.scope, run.turn, &message, &mut files)
    {
        tracing::debug!(%error, "could not post the native test blocker");
    }
    record(hub, run.target.event(), "blocked", category, evidence.frames_to_model);
}

/// 宿主终止验收时，向已通知的原聊天发布结果及已留存的关键帧。
pub(super) async fn interrupted(hub: &Hub, run: &Session, outcome: Outcome, category: &str) {
    if run.target.is_native() && outcome == Outcome::Blocked {
        native_blocked(hub, run, category, "The native window executor disconnected.").await;
        return;
    }
    run.cleanup().await;
    let evidence = std::mem::take(&mut *run.evidence.locked());
    if run.announced.load(Ordering::Acquire) {
        let reason = match category {
            "executor" => "The desktop browser executor disconnected or the server stopped.",
            "timeout" => "The browser test timed out.",
            "user_stopped" => "The user stopped the browser preview.",
            "host_stopped" => "The host stopped the browser test.",
            _ => "The originating turn or its Computer permission ended.",
        };
        let title = run.target.title();
        let message = format!("{title} · {}\n\n{}\n\n{reason}", outcome.label(), run.test.goal);
        let mut files = snapshots(hub, run, &evidence, title).unwrap_or_else(|error| {
            tracing::warn!(%error, "could not save interrupted browser evidence");
            Vec::new()
        });
        if let Err(error) =
            crate::chat::outbox::publish_visual_status(hub, &run.bot, &run.scope, run.turn, &message, &mut files)
        {
            tracing::debug!(%error, "could not post interrupted browser test");
        }
    }
    record(hub, run.target.event(), outcome.label(), category, evidence.frames_to_model);
}

/// 只向产品统计发送阶段、固定结果和帧数。
pub(super) fn record(hub: &Hub, event: crate::analytics::Event, outcome: &str, category: &str, frames: usize) {
    crate::analytics::capture(
        hub,
        event,
        serde_json::Map::from_iter([
            ("outcome".into(), outcome.into()),
            ("category".into(), category.into()),
            ("frames_to_model".into(), frames.into()),
        ]),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 纯断言可通过，要求看图的检查须保留证据并等待用户确认。
    #[test]
    fn verdict_requires_every_check_and_a_visual_review() {
        let step = |image_required| Step { label: "control".into(), image_required, input_required: false };
        let result = StepResult { step: 1, status: Outcome::Passed, observation: "seen".into() };
        let mut evidence = Evidence::default();
        assert!(verdict(&[step(false)], &evidence, &[]) == Outcome::Blocked);
        assert!(verdict(&[step(false)], &evidence, std::slice::from_ref(&result)) == Outcome::Blocked);
        evidence.observed_steps.push(1);
        assert!(verdict(&[step(false)], &evidence, std::slice::from_ref(&result)) == Outcome::Passed);
        assert!(verdict(&[step(true)], &evidence, std::slice::from_ref(&result)) == Outcome::Blocked);
        evidence.images.insert(1, vec![1]);
        assert!(verdict(&[step(true)], &evidence, std::slice::from_ref(&result)) == Outcome::NeedsConfirmation);
        evidence.delivered_steps.push(1);
        assert!(verdict(&[step(true)], &evidence, &[result]) == Outcome::Passed);
    }
}
