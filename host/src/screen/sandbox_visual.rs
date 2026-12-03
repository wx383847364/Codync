//! 由用户登记目标，由正在运行的 Computer MCP 回合控制隔离的桌面沙箱。
#[cfg(target_os = "macos")]
mod driver;
mod execution;
#[cfg(target_os = "macos")]
mod native;
mod protocol;
mod result;
#[cfg(target_os = "macos")]
pub(crate) mod target;

use execution::{Executor, Target};
pub(super) use protocol::tools;
use protocol::{ACT, END, LOOK, NativeProgress, START, content, prepare_look};

use crate::LockExt;
use crate::hub::Hub;
use crate::mcp::receipts::{Scope, current_scope};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use result::{finish, interrupted, record};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, watch};
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// 现有电脑操作以独立分支分发。
pub(super) fn handles(name: &str) -> bool {
    matches!(name, START | LOOK | ACT | END)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Begin {
    worktree_id: Option<String>,
    dev_server_id: Option<String>,
    native_window: Option<NativeWindow>,
    goal: String,
    steps: Vec<Step>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeWindow {
    pid: u32,
    window_id: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Step {
    label: String,
    #[serde(default)]
    image_required: bool,
    #[serde(default)]
    input_required: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Passed,
    Failed,
    Blocked,
    NeedsConfirmation,
    Cancelled,
}

impl Outcome {
    /// 用稳定的结果值跨越适配器和日志边界。
    fn label(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::NeedsConfirmation => "needs_confirmation",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StepResult {
    step: usize,
    status: Outcome,
    observation: String,
}

#[derive(Default)]
struct Evidence {
    // 每项最多一张关键帧，同一项重拍只替换本项。步骤 0 表示未指定步骤的补充证据。
    images: std::collections::BTreeMap<usize, Vec<u8>>,
    observed_steps: Vec<usize>,
    delivered_steps: Vec<usize>,
    frames_to_model: usize,
    snapshot_id: Option<String>,
    native_progress: Option<NativeProgress>,
}

struct Session {
    id: Uuid,
    bot: String,
    group: Option<String>,
    scope: Scope,
    target: Target,
    test: Begin,
    deadline: Instant,
    turn: i64,
    announced: AtomicBool,
    driver: AsyncMutex<Option<Executor>>,
    native_operation: AsyncMutex<()>,
    stop: watch::Sender<bool>,
    evidence: Mutex<Evidence>,
}

impl Session {
    /// 校验当前回合、授权及目标注册；移除注册或取消后都不能发送新输入。
    fn check(&self, hub: &Hub) -> Result<()> {
        ensure!(!*self.stop.borrow(), "This visual test has ended.");
        ensure!(Instant::now() < self.deadline, "This visual test expired.");
        ensure!(current_scope(hub, &self.bot, self.group.as_deref())? == self.scope, "The visual test turn ended.");
        ensure!(
            hub.store.bot(&self.bot)?.is_some_and(|bot| !bot.deleted && bot.config.computer),
            "Computer use is off."
        );
        #[cfg(target_os = "macos")]
        if let Target::Worktree { id, root } = &self.target {
            ensure!(target::registered(&hub.store, id)? == *root, "The worktree registration changed.");
        }
        Ok(())
    }

    /// 步骤超时和会话撤销分别校验，避免证据锁内再次加锁。
    fn check_native_deadline(&self) -> Result<()> {
        ensure!(
            !self.evidence.locked().native_progress.as_ref().is_some_and(NativeProgress::expired),
            "The native step timed out."
        );
        Ok(())
    }

    /// 串行操作隔离执行器，等待回复期间也响应取消。
    async fn request(&self, hub: &Hub, command: Option<&Value>) -> Result<Value> {
        let mut stopped = self.stop.subscribe();
        let mut lock = self.driver.lock().await;
        self.check(hub)?;
        // 持有执行器而不是借用。调用中断时自动关闭 stdin，半条响应不能串到下一个操作。
        let mut driver = lock.take().context("The sandbox executor is not running.")?;
        self.check_native_deadline()?;
        let time = if command.is_some() || self.target.is_native() { REQUEST_TIMEOUT } else { Duration::from_secs(50) };
        let exchange = driver.request(hub, self, command);
        let result = tokio::select! {
            biased;
            _ = stopped.changed() => bail!("This visual test has ended."),
            result = tokio::time::timeout(time, exchange) => result.context("The sandbox executor timed out.")??,
        };
        self.check(hub)?;
        *lock = Some(driver);
        Ok(result)
    }

    /// 失效在关闭管道之前，已排队的操作不能进入下一次沙箱运行。
    async fn cleanup(&self) {
        if let Some(driver) = self.driver.lock().await.take() {
            driver.stop().await;
        }
    }
}

#[derive(Default)]
pub(crate) struct Sessions {
    active: Mutex<HashMap<String, Arc<Session>>>,
    stopping: AtomicBool,
}

impl Sessions {
    /// 原子预留当前 Bot，启动未完成时也不接受另一个会话。
    fn reserve(&self, session: &Arc<Session>) -> Result<()> {
        let mut sessions = self.active.locked();
        ensure!(!self.stopping.load(Ordering::Relaxed), "The host is stopping.");
        ensure!(!sessions.contains_key(&session.bot), "This bot already has an active visual test.");
        sessions.insert(session.bot.clone(), session.clone());
        Ok(())
    }

    /// ID 和 Bot 同时匹配后再进回合和目标校验。
    fn find(&self, bot: &str, args: &Value) -> Result<Arc<Session>> {
        let id: Uuid = args["sessionId"].as_str().context("A sessionId is required.")?.parse()?;
        self.active.locked().get(bot).filter(|run| run.id == id).cloned().context("Unknown or ended visual test.")
    }

    /// 拒绝迟到的旧清理覆盖另一个会话，并返回本次终态的唯一发布权。
    fn stop(&self, bot: &str, id: Option<Uuid>) -> Option<Arc<Session>> {
        let mut sessions = self.active.locked();
        let current = sessions.get(bot)?;
        if id.is_some_and(|id| id != current.id) {
            return None;
        }
        let session = sessions.remove(bot)?;
        session.stop.send_replace(true);
        Some(session)
    }

    /// 用户停止、任务切换或权限撤回立即使会话失效。
    pub(crate) fn cancel(&self, hub: &Arc<Hub>, bot: &str) {
        if let Some(run) = self.stop(bot, None) {
            let hub = hub.clone();
            // actor 不等待自己的消息队列。终态只使用启动时固定的聊天与回合。
            tokio::spawn(async move { interrupted(&hub, &run, Outcome::Cancelled, "turn_ended").await });
        }
    }

    /// 宿主正常退出时同时撤回全部输入，再回收页面和发布已捕捉的证据。
    pub(crate) async fn shutdown(&self, hub: &Hub) {
        let sessions = {
            let mut active = self.active.locked();
            self.stopping.store(true, Ordering::Relaxed);
            let ending = std::mem::take(&mut *active);
            for run in ending.values() {
                run.stop.send_replace(true);
            }
            ending
        };
        let ending = sessions.values().map(
            // 每个工作树有独立清理期限，各自按原聊天收尾。
            |run| interrupted(hub, run, Outcome::Cancelled, "host_stopped"),
        );
        futures::future::join_all(ending).await;
    }

    /// 只取消本卡片关联的验收。手工页面也能单独关闭。
    pub(crate) fn stop_browser<'a>(&self, hub: &'a Hub, bot: &str, id: Uuid) -> impl Future<Output = ()> + use<'a> {
        let run = self.stop(bot, Some(id));
        async move {
            if let Some(run) = run {
                interrupted(hub, &run, Outcome::Cancelled, "user_stopped").await;
            }
        }
    }
}

/// 在当前回合里处理白名单请求，保留已有 Computer MCP 权限门禁。
pub(super) async fn call(hub: &Arc<Hub>, bot: &str, group: Option<&str>, name: &str, mut args: Value) -> Result<Value> {
    let scope = current_scope(hub, bot, group)?;
    if name == START {
        ensure!(
            scope.room.is_some() || hub.runtime(bot).message.is_some(),
            "Start visual testing from a user chat or group delivery."
        );
        return start(hub, bot, group, scope, serde_json::from_value(args)?).await;
    }
    let run = hub.sandbox_visual.find(bot, &args)?;
    ensure!(run.scope == scope && run.group.as_deref() == group, "This visual test belongs to another turn.");
    run.check(hub)?;
    // 原生动作、前后快照和确认必须按同一顺序完成；驱动锁只覆盖一次往返。
    let _serial = if run.target.is_native() { Some(run.native_operation.lock().await) } else { None };
    run.check(hub)?;
    if name == END {
        let results = serde_json::from_value(args["results"].take())?;
        return finish(hub, &run, results).await;
    }
    let native_step = run.target.is_native();
    let confirming = native_step && name == ACT && args["action"] == "confirm";
    let step = if confirming {
        args["op"] = "check".into();
        None
    } else if name == LOOK {
        prepare_look(&mut args, run.test.steps.len())?
    } else {
        // 即使新回合借用同一手工页面，也必须先取得属于当前验收的快照。
        let evidence = run.evidence.locked();
        let snapshot = evidence.snapshot_id.as_deref().context("Look in this visual test before acting.")?;
        if args.get("x").is_some() || args.get("y").is_some() {
            ensure!(args["snapshotId"].as_str() == Some(snapshot), "The visual test snapshot is stale.");
        }
        args["op"] = "act".into();
        None
    };
    if native_step && !confirming {
        protocol::begin_native_command(&run, name, step, &args)?;
    }
    let mut result = match run.request(hub, Some(&args)).await {
        Ok(result) => result,
        Err(error) => {
            if hub.sandbox_visual.stop(bot, Some(run.id)).is_some() {
                if native_step {
                    result::native_blocked(hub, &run, "window_or_input", &format!("{error:#}")).await;
                } else {
                    interrupted(hub, &run, Outcome::Blocked, "executor").await;
                }
            }
            return Ok(content(&json!({"status":"blocked","detail":format!("{error:#}")}), None));
        }
    };
    if let Some(error) = result["error"].as_str() {
        bail!("{error}");
    }
    if confirming {
        return protocol::confirm_native(&run, &args);
    }
    if name != LOOK {
        return Ok(content(&result, None));
    }
    let image = result.as_object_mut().and_then(|object| object.remove("image"));
    let image = image.as_ref().and_then(Value::as_str);
    let mut evidence = run.evidence.locked();
    run.check(hub)?;
    if let Some(image) = image {
        let bytes = STANDARD.decode(image)?;
        ensure!(bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() <= 4 * 1024 * 1024, "Invalid visual evidence.");
        let key = step.unwrap_or_default();
        let saved =
            evidence.images.iter().filter(|&(number, _)| *number != key).map(|(_, image)| image.len()).sum::<usize>();
        ensure!(saved + bytes.len() <= 16 * 1024 * 1024, "The visual test evidence exceeds its 16 MiB total limit.");
        evidence.images.insert(key, bytes);
    }
    // 只有完整有效的状态或图片可以让原生验收推进。
    evidence.snapshot_id = result["snapshotId"].as_str().map(str::to_owned);
    if let Some(progress) = &mut evidence.native_progress {
        progress.observed = true;
    }
    if let Some(step) = step
        && !evidence.observed_steps.contains(&step)
    {
        evidence.observed_steps.push(step);
    }
    let Some(image) = image else { return Ok(content(&result, None)) };
    let can_deliver = hub.runtime(bot).visual_model_images;
    if can_deliver {
        evidence.frames_to_model += 1;
        if let Some(step) = step
            && !evidence.delivered_steps.contains(&step)
        {
            evidence.delivered_steps.push(step);
        }
    }
    result["screenshot"] = json!({"captured":true,"deliveredToModel":can_deliver,
        "review": if can_deliver { "model" } else { "needs_confirmation" }});
    Ok(content(&result, can_deliver.then_some(image)))
}

/// 启动预检查与执行器握手失败都按阻塞返回，并回收本次专用沙箱。
async fn start(hub: &Arc<Hub>, bot: &str, group: Option<&str>, scope: Scope, test: Begin) -> Result<Value> {
    ensure!(!test.goal.trim().is_empty() && test.goal.len() <= 2000, "Provide a test goal of 1–2000 bytes.");
    ensure!(
        (1..=12).contains(&test.steps.len())
            && test.steps.iter().all(|step| !step.label.trim().is_empty() && step.label.len() <= 240),
        "Provide 1–12 required steps with nonempty labels of at most 240 bytes."
    );
    let target = match Target::resolve(hub, &test) {
        Ok(target) => target,
        Err(error) => return Ok(content(&json!({"status":"blocked","detail":format!("{error:#}")}), None)),
    };
    let turn = hub.store.max_turn(scope.room.as_deref().unwrap_or(bot));
    let native = target.is_native();
    let run = Arc::new(Session {
        id: Uuid::new_v4(),
        bot: bot.to_owned(),
        group: group.map(str::to_owned),
        scope,
        target,
        test,
        deadline: Instant::now() + TTL,
        turn,
        announced: AtomicBool::new(false),
        driver: AsyncMutex::new(None),
        native_operation: AsyncMutex::new(()),
        stop: watch::channel(false).0,
        evidence: Mutex::new(Evidence {
            native_progress: native.then(|| NativeProgress::new(1)),
            ..Evidence::default()
        }),
    });
    // 先占有会话再启动进程；并发请求无法触发额外的应用实例。
    let mut driver = run.driver.lock().await;
    hub.sandbox_visual.reserve(&run)?;
    // 如果 MCP 在异步开页前后取消，watch 会回收已预留但没有执行器的记录。
    watch_session(hub, &run);
    let mut stopped = run.stop.subscribe();
    let launch = tokio::select! {
        biased;
        _ = stopped.changed() => Err(anyhow::anyhow!("The visual test was cancelled.")),
        process = async { run.check(hub)?; run.target.open(hub, &run).await } => process,
    };
    match launch {
        Ok(process) => *driver = Some(process),
        Err(error) => {
            hub.sandbox_visual.stop(bot, Some(run.id));
            record(hub, run.target.event(), "blocked", "launch", 0);
            return Ok(content(&json!({"status":"blocked","detail":format!("{error:#}")}), None));
        }
    }
    drop(driver);
    let ready = run.request(hub, None).await;
    if ready.as_ref().is_ok_and(|response| response["ready"] == true) {
        if matches!(run.target, Target::Browser { .. }) {
            // 与终态发送串行，避免短回合把「已开始」写在取消之后。
            let _evidence = run.evidence.locked();
            run.check(hub)?;
            let note = "The browser test is open on the host desktop. The live preview is available there while the test runs.";
            crate::chat::outbox::publish_visual_status(hub, &run.bot, &run.scope, run.turn, note, &mut [])?;
            run.announced.store(true, Ordering::Release);
        }
        record(hub, run.target.event(), "started", "none", 0);
        return Ok(content(
            &json!({"status":"active","sessionId":run.id.to_string(),"modelImages":hub.runtime(bot).visual_model_images}),
            None,
        ));
    }
    if hub.sandbox_visual.stop(bot, Some(run.id)).is_some() {
        if native {
            let detail = ready
                .as_ref()
                .err()
                .map_or_else(|| "The native window was unavailable.".into(), |error| format!("{error:#}"));
            result::native_blocked(hub, &run, "window_unavailable", &detail).await;
        } else {
            run.cleanup().await;
        }
    }
    if !native {
        record(hub, run.target.event(), "blocked", "executor", 0);
    }
    Ok(content(
        &json!({"status":"blocked","detail": match ready {
            Ok(response) => response["error"].as_str().unwrap_or("The sandbox executor did not acknowledge startup.").to_owned(),
            Err(error) => format!("{error:#}"),
        }
        }),
        None,
    ))
}

/// 监听授权、回合和子进程。Host 即使崩溃，执行器仍因命令管道 EOF 回收自己的子进程。
fn watch_session(hub: &Arc<Hub>, run: &Arc<Session>) {
    let owner = Arc::downgrade(hub);
    let run = run.clone();
    let mut stop = run.stop.subscribe();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                () = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
            let Some(hub) = owner.upgrade() else {
                run.cleanup().await;
                return;
            };
            let live = run.check(&hub).is_ok();
            let native_timeout = run.evidence.locked().native_progress.as_ref().is_some_and(NativeProgress::expired);
            if native_timeout || (run.target.is_native() && Instant::now() >= run.deadline) {
                if hub.sandbox_visual.stop(&run.bot, Some(run.id)).is_some() {
                    result::native_blocked(
                        &hub,
                        &run,
                        "step_timeout",
                        "No verified result before the native step deadline.",
                    )
                    .await;
                    // actor 再校验发起代次，迟到的超时不能取消之后的群派工。
                    if let Err(error) = hub.send_cmd(
                        &run.bot,
                        crate::agent::bot::Cmd::NativeVisualTimeout {
                            group: run.group.clone(),
                            scope: run.scope.clone(),
                        },
                    ) {
                        tracing::debug!(%error, "native test turn already ended");
                    }
                }
                return;
            }
            let exited = run.driver.try_lock().is_ok_and(|mut driver| {
                // 握手或命令正在读取时由请求超时负责撤销。
                driver.as_mut().is_none_or(|driver| driver.exited(&hub))
            });
            if !live || exited {
                if hub.sandbox_visual.stop(&run.bot, Some(run.id)).is_some() {
                    let (outcome, category) = if run.deadline <= Instant::now() {
                        (Outcome::Cancelled, "timeout")
                    } else if !live {
                        (Outcome::Cancelled, "expired_or_revoked")
                    } else {
                        (Outcome::Blocked, "executor")
                    };
                    interrupted(&hub, &run, outcome, category).await;
                }
                return;
            }
        }
    });
}
