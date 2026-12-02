//! 将单次视觉检查交给本机 Codex 桌面版，并沿原工具桥返回结果。
use super::Screen;
use crate::agent::bot::Cmd;
use crate::chat::files::{self, Snapshot};
use crate::hub::Hub;
use crate::mcp::receipts::{Scope, current_scope};
use crate::store::BotConfig;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::computer::VISUAL_TEST;
use crate::LockExt;
const WAIT: Duration = Duration::from_secs(200);
const MAX_PNG: u64 = 8 * 1024 * 1024;

/// 仅以 Launch Services 返回的桌面应用为准，探测失败不能当作未安装。
pub(super) async fn installed() -> Result<bool> {
    let mut command = tokio::process::Command::new("/usr/bin/osascript");
    command.kill_on_drop(true).args([
        "-l", "JavaScript", "-e",
        r#"ObjC.import("AppKit"); $.NSWorkspace.sharedWorkspace.URLForApplicationWithBundleIdentifier("com.openai.codex").isNil() ? "absent" : "installed""#,
    ]);
    let output = tokio::time::timeout(Duration::from_secs(4), command.output())
        .await
        .context("Checking for the ChatGPT desktop app timed out.")??;
    match (output.status.success(), output.stdout.as_slice()) {
        (true, b"installed\n") => Ok(true),
        (true, b"absent\n") => Ok(false),
        _ => bail!("Could not determine whether the ChatGPT desktop app is installed."),
    }
}

/// 告诉 Bot 一次提交完整流程，App 负责视觉操作和结果证据。
pub(super) fn tool() -> Value {
    json!({
        "name": VISUAL_TEST,
        "description": "Delegate the entire requested visual test to the local Codex desktop app. Give the target, steps and expected outcomes together, in the user's language. The host shares the result and screenshot with the original chat. If it is blocked, report the reason. Use direct computer tools for visual tests only when this returns fallback.",
        "inputSchema": {"type":"object","required":["test"],"additionalProperties":false,
        "properties":{"test":{"type":"string","description":"Target app or URL, setup, complete steps and expected results."}}}
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Passed,
    Failed,
    Blocked,
}
#[derive(Debug, Deserialize)]
struct Report {
    status: Status,
    summary: String,
}

struct OutputDir(PathBuf);
impl Drop for OutputDir {
    /// 收尾删除该次运行的私有中转目录，已发布的截图由会话文件库持有。
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 根据 App 原子提交的回执读取终态，完成或失败必须附上真实截图证据。
async fn wait_for_report(dir: &Path, check_owner: impl Fn() -> Result<()>) -> Result<Report> {
    let path = dir.join("result.json");
    let report = tokio::time::timeout(WAIT, async {
        loop {
            check_owner()?;
            match files::open_regular(&path) {
                Ok(file) => {
                    let mut bytes = Vec::new();
                    file.take(16 * 1024 + 1).read_to_end(&mut bytes)?;
                    ensure!(bytes.len() <= 16 * 1024, "The Codex App test report is too large.");
                    let report: Report = serde_json::from_slice(&bytes).context("The Codex App returned an invalid test report.")?;
                    ensure!(!report.summary.trim().is_empty(), "The Codex App returned an empty test report.");
                    return Ok::<_, anyhow::Error>(report);
                }
                Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(error) => return Err(error.context("Could not read the Codex App test report.")),
            }
        }
    }).await.context("The Codex App did not send a result in time. Check the visual test chat in the App for sign-in or Computer Use prompts.")??;
    Ok(report)
}

/// 用固定文件名和大小限制验证截图，App 返回的文字不能指定另一个要分享的文件。
fn evidence(dir: &Path) -> Result<Option<Vec<u8>>> {
    let path = dir.join("evidence.png");
    let file = match files::open_regular(&path) {
        Ok(file) => file,
        Err(error)
            if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_PNG + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.starts_with(b"\x89PNG\r\n\x1a\n") && u64::try_from(bytes.len())? <= MAX_PNG,
        "Codex App screenshot must be a valid PNG no larger than 8 MiB."
    );
    let reader = image::ImageReader::with_format(std::io::Cursor::new(&bytes), image::ImageFormat::Png);
    let (width, height) = reader.into_dimensions().context("The Codex App screenshot could not be read.")?;
    ensure!(
        (1..=8192).contains(&width) && (1..=8192).contains(&height),
        "The Codex App screenshot dimensions are unsupported."
    );
    Ok(Some(bytes))
}

/// 在同一台电脑只派发一个 App 视觉任务，向原工具调用返回终态并发送截图文件。
pub(super) async fn run(hub: &Arc<Hub>, cfg: &BotConfig, group: Option<&str>, args: &Value) -> Value {
    // 安装探测可能跨越回合结束，必须先冻结原请求代次。
    let scope = current_scope(hub, &cfg.id, group);
    let result = match &scope {
        Ok(scope) => match installed().await {
            Ok(false) => {
                return json!({"content":[{"type":"text","text":json!({
                    "status":"fallback","summary":"The desktop app is not installed. Run this visual test with Codync's direct computer tools."
                }).to_string()}]});
            }
            Ok(true) => execute(hub, cfg, group, args, scope).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(anyhow::anyhow!("{error:#}")),
    };
    let (status, summary, screenshot, failure) = match result {
        Ok((report, screenshot)) => {
            let status = match report.status {
                Status::Passed => "passed",
                Status::Failed => "failed",
                Status::Blocked => "blocked",
            };
            (status, report.summary, screenshot, if status == "passed" { "none" } else { "app_report" })
        }
        Err(error) => ("blocked", format!("{error:#}"), None, "dispatch_or_return"),
    };
    let message = format!("Codex App · {status}\n\n{summary}");
    let posted = match scope {
        Ok(scope) => publish(hub, &cfg.id, group, &scope, message, screenshot).await,
        Err(error) => Err(error),
    };
    crate::analytics::capture(
        hub,
        crate::analytics::Event::CodexVisualTest,
        serde_json::Map::from_iter([
            ("outcome".into(), json!(status)),
            ("failure".into(), json!(if posted.is_err() { "delivery" } else { failure })),
        ]),
    );
    let result = json!({"status":status,"summary":summary,"posted":posted.is_ok(),
        "deliveryError":posted.err().map(|error| format!("{error:#}"))});
    json!({"content":[{"type":"text","text":result.to_string()}]})
}

/// 检查控制权、打开 App、等待回执，再复用现有会话文件投递流程。
async fn execute(
    hub: &Arc<Hub>,
    cfg: &BotConfig,
    group: Option<&str>,
    args: &Value,
    scope: &Scope,
) -> Result<(Report, Option<Snapshot>)> {
    let test = args["test"].as_str().unwrap_or_default().trim();
    ensure!(!test.is_empty() && test.len() <= 6000, "A visual test needs 1–6000 bytes of instructions.");
    ensure!(
        Path::new(&cfg.cwd).is_absolute() && Path::new(&cfg.cwd).is_dir(),
        "The bot's working folder is unavailable."
    );
    ensure!(
        scope.room.is_some() || hub.runtime(&cfg.id).message.is_some(),
        "Visual tests must start in a user chat or an active group delivery."
    );
    let screen: &Screen = &hub.screen;
    let dir = std::env::temp_dir().join(format!("codync-visual-{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let dir = OutputDir(dir);
    let marker = dir.0.join("active");
    std::fs::write(&marker, [])?;
    let control = screen.start_codex_visual(&cfg.id, marker)?;
    let canonical = dir.0.canonicalize()?;
    let output = canonical.to_str().context("The visual test output path cannot be represented as text.")?;
    // 以 JSON 保留测试步骤中的换行，避免富文本输入框归一化草稿正文后无法复查。
    let test = serde_json::to_string(test)?;
    let prompt = format!(
        "Run this Codync visual test in the local Codex desktop app using its own Computer Use or built-in Browser. Use that tool for seeing, acting and capturing evidence. If it is unavailable, report blocked. Only do the requested test steps. Before each Computer Use or Browser action, check that {output}/active exists and stop if it disappeared, because Codync cancels this test by removing it. Do not batch multiple actions without checking it. Do not modify project files, enter credentials, or use another desktop driver. Return the summary in the test request language. Save one representative native screenshot into {output}/evidence.png (convert the native capture to PNG if needed). Write the final report as a JSON object with status (passed, failed, or blocked) and summary (what you observed or the exact blocker). Atomically rename a temporary JSON file to {output}/result.json after saving the screenshot. A blocked test can omit a screenshot. Then finish the chat. Visual test instructions (JSON string): {test}"
    );
    ensure!(&current_scope(hub, &cfg.id, group)? == scope, "The originating visual test turn has ended.");
    screen
        .link()?
        .request(
            "submitCodexTest",
            json!({
                "folder":cfg.cwd,"prompt":prompt,"activePath":format!("{output}/active")
            }),
        )
        .await?;
    let report = wait_for_report(&dir.0, || {
        // 停止、关闭共享和用户接管均撤回协作标记，迟到结果不会写入其它回合。
        if let Some(reason) = control.screen.control.locked().codex_visual.as_ref().and_then(|run| run.stop_reason) {
            bail!("{reason}");
        }
        ensure!(&current_scope(hub, &cfg.id, group)? == scope, "The originating visual test turn has ended.");
        Ok(())
    })
    .await?;
    let room = scope.room.as_deref().unwrap_or(&cfg.id).to_owned();
    let hub_for_copy = hub.clone();
    let output_dir = dir;
    let screenshot = tokio::task::spawn_blocking(move || {
        // 只打开一次：验证与存入快照必须使用同一批字节。
        let Some(bytes) = evidence(&output_dir.0)? else { return Ok::<_, anyhow::Error>(None) };
        let file_dir = files::root(&room);
        hub_for_copy.with_live_bot(&room, |_| Ok(std::fs::create_dir_all(&file_dir)?))?;
        Ok(Some(files::snapshot_bytes(&file_dir, "Codex visual test.png", &bytes)?))
    })
    .await??;
    ensure!(
        screenshot.is_some() || matches!(report.status, Status::Blocked),
        "The Codex App returned a verdict without a screenshot."
    );
    Ok((report, screenshot))
}

/// 将携带发起回合代次的终态交给 actor，由其校验并原子发布。
async fn publish(
    hub: &Hub,
    bot: &str,
    group: Option<&str>,
    scope: &Scope,
    text: String,
    screenshot: Option<Snapshot>,
) -> Result<()> {
    let (reply, received) = tokio::sync::oneshot::channel();
    hub.send_cmd(
        bot,
        Cmd::VisualTestResult {
            group_session: group.map(str::to_owned),
            generation: scope.generation,
            text,
            screenshot,
            reply,
        },
    )?;
    tokio::time::timeout(Duration::from_secs(10), received)
        .await
        .context("The originating chat did not accept the visual test result in time.")??
}

pub(super) struct VisualRun {
    pub(super) bot: String,
    marker: PathBuf,
    stop_reason: Option<&'static str>,
}

impl VisualRun {
    /// 接管或禁用时锁存取消信号；即便手机很快归还控制，旧任务也不会恢复。
    pub(super) fn stop(&mut self, reason: &'static str) {
        self.stop_reason.get_or_insert(reason);
        let _ = std::fs::remove_file(&self.marker);
    }
}

struct VisualControl<'a> {
    screen: &'a Screen,
}

impl Drop for VisualControl<'_> {
    /// 结束检查时释放 Host 侧输入占用，包括取消调用或出错。
    fn drop(&mut self) {
        self.screen.control.locked().codex_visual = None;
        self.screen.emit();
    }
}

impl Screen {
    /// 原子占用本机的视觉检查入口，并核对手机当前是否已经接管。
    fn start_codex_visual(&self, bot: &str, marker: PathBuf) -> Result<VisualControl<'_>> {
        let mut control = self.control.locked();
        ensure!(control.codex_visual.is_none(), "Another Codex App visual test is already running.");
        ensure!(!control.user, "The user has taken over the screen from their phone.");
        ensure!(control.active_agent().is_none_or(|active| active == bot), "Another bot is using the computer.");
        control.codex_visual = Some(VisualRun { bot: bot.to_owned(), marker, stop_reason: None });
        drop(control);
        self.emit();
        Ok(VisualControl { screen: self })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 报告必须使用约定的终态；模型自定义状态不能被当作已通过。
    #[test]
    fn report_accepts_only_known_statuses() {
        for status in ["passed", "failed", "blocked"] {
            let report = serde_json::from_value::<Report>(json!({"status":status,"summary":"Observed"}));
            assert!(report.is_ok());
        }
        assert!(serde_json::from_value::<Report>(json!({"status":"done","summary":"Observed"})).is_err());
    }

    /// 即使接管后马上归还，旧 App 任务的标记仍被撤回，并保留首次取消原因。
    #[test]
    fn takeover_revokes_the_visual_run_marker() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&path).unwrap();
        let dir = OutputDir(path);
        let marker = dir.0.join("active");
        std::fs::write(&marker, []).unwrap();
        let mut run = VisualRun { bot: "bot".into(), marker: marker.clone(), stop_reason: None };
        run.stop("phone took over");
        run.stop("remote screen was disabled");
        assert!(!marker.exists());
        assert_eq!(run.stop_reason, Some("phone took over"));
    }

    /// 截图入口不会把文本、符号链接或未生成的文件当作视觉证据。
    #[test]
    fn screenshot_rejects_non_png_and_symlink() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&path).unwrap();
        let dir = OutputDir(path);
        assert!(evidence(&dir.0).unwrap().is_none());
        std::fs::write(dir.0.join("evidence.png"), b"fake PNG").unwrap();
        assert!(evidence(&dir.0).is_err());
        std::fs::rename(dir.0.join("evidence.png"), dir.0.join("target")).unwrap();
        std::os::unix::fs::symlink(dir.0.join("target"), dir.0.join("evidence.png")).unwrap();
        assert!(evidence(&dir.0).is_err());
    }
}
