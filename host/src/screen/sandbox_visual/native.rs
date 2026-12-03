//! 已打开的专用 macOS 测试窗口，固定进程、窗口和后台投递方式。
use super::{NativeWindow, Session};
use crate::hub::Hub;
use crate::screen::cua;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

pub(super) struct Window {
    pub(super) target: NativeWindow,
    pub(super) namespace: String,
    capture: Option<String>,
}

impl Window {
    /// 每次验收使用独立驱动会话，后台动作只使用本次窗口的快照。
    pub(super) fn new(target: NativeWindow, run: &Session) -> Self {
        Self { target, namespace: format!("native-test-{}", run.id), capture: None }
    }

    /// 在同一个连接命名空间只发固定的窗口读取或白名单输入。
    pub(super) async fn request(&mut self, hub: &Hub, run: &Session, command: Option<&Value>) -> Result<Value> {
        let screen = &hub.screen;
        ensure!(screen.computer_use(), "Codync Screen is unavailable.");
        let check = command.is_some_and(|c| c["op"] == "check");
        let look = command.is_none_or(|c| c["op"] == "look");
        screen.claim_for_bot(&run.bot, look || check)?;
        if check {
            self.verify_owner(hub).await?;
            return Ok(json!({"status":"live"}));
        }
        let mut args = json!({"pid":self.target.pid,"window_id":self.target.window_id});
        let tool = if look {
            let screenshot = command.is_some_and(|c| c["screenshot"] == true);
            args["include_screenshot"] = screenshot.into();
            args["include_accessibility_tree"] = true.into();
            args["timeout_ms"] = 3_000.into();
            args["max_image_dimension"] = 1600.into();
            "get_window_state"
        } else {
            let command = command.context("Native input is missing.")?;
            args["delivery_mode"] = "background".into();
            match command["action"].as_str() {
                Some("press_key") => {
                    args["key"] = command["key"]
                        .as_str()
                        .filter(|k| !k.is_empty() && k.len() <= 16)
                        .context("Provide a single native key.")?
                        .into();
                    "press_key"
                }
                Some("click") => {
                    if let Some(token) = command["elementToken"].as_str() {
                        args["element_token"] = token.into();
                    } else {
                        let capture = self.capture.take().context("This native window has no fresh pixel capture.")?;
                        ensure!(
                            command["x"].as_f64().is_some() && command["y"].as_f64().is_some(),
                            "Provide both native screenshot coordinates."
                        );
                        args["x"] = command["x"].clone();
                        args["y"] = command["y"].clone();
                        args["capture_id"] = capture.into();
                        if let Some(button) = command["button"].as_str() {
                            ensure!(matches!(button, "left" | "right"), "Unsupported native mouse button.");
                            args["button"] = button.into();
                        }
                    }
                    "click"
                }
                _ => bail!("Unsupported native test action."),
            }
        };
        if !look {
            self.verify_owner(hub).await?;
            // 枚举期间可能发生授权撤回、过期或手机接管，实际派发前再次复核。
            run.check(hub)?;
            run.check_native_deadline()?;
            ensure!(screen.computer_use(), "Codync Screen is unavailable.");
            screen.claim_for_bot(&run.bot, false)?;
        }
        let response = self.read(hub, &self.namespace, tool, args).await?;
        if !look {
            self.capture = None;
            return Ok(json!({"status":"awaiting_confirmation"}));
        }
        let state = &response["structuredContent"];
        ensure!(
            state["pid"] == self.target.pid && state["window_id"] == self.target.window_id,
            "The driver did not provide the selected native window."
        );
        if command.is_none() {
            return Ok(json!({"ready":true}));
        }
        self.capture = state["capture_id"].as_str().map(str::to_owned);
        let snapshot = self.capture.clone().or_else(|| state["snapshot_id"].as_str().map(str::to_owned));
        let png = response["content"]
            .as_array()
            .into_iter()
            .flatten()
            // 只保留 PNG，和现有验收附件存储使用同一格式。
            .find(|item| item["type"] == "image" && item["mimeType"] == "image/png")
            .and_then(|item| item["data"].as_str());
        ensure!(
            snapshot.is_some()
                && (png.is_some() || state["elements"].as_array().is_some_and(|items| !items.is_empty())),
            "The requested native observation was unavailable."
        );
        ensure!(
            !command.is_some_and(|c| c["screenshot"] == true) || png.is_some(),
            "The requested native screenshot was unavailable."
        );
        Ok(json!({"snapshotId":snapshot,"elements":state["elements"],"windowTitle":state["window_title"],
            "width":state["screenshot_width"],"height":state["screenshot_height"],"image":png}))
    }

    /// 在独立会话中检查窗口归属，避免枚举影响输入绑定的状态或截图。
    async fn verify_owner(&self, hub: &Hub) -> Result<()> {
        let windows = self.read(hub, &format!("{}-owner", self.namespace), "list_windows", json!({})).await?;
        ensure!(
            windows["structuredContent"]["windows"].as_array().is_some_and(|items| items
                .iter()
                .any(|w| w["pid"] == self.target.pid && w["window_id"] == self.target.window_id)),
            "The selected native window closed or changed owner."
        );
        Ok(())
    }

    /// 驱动报告窗口失效、失去窗口归属或拒绝后台派发时，立即让整场验收阻塞。
    async fn read(&self, hub: &Hub, namespace: &str, tool: &str, args: Value) -> Result<Value> {
        let response = cua::scoped_call(&hub.screen, namespace, tool, args).await?;
        let state = &response["structuredContent"];
        if response["isError"] == true || state["ok"] == false || state["status"] == "error" {
            let detail = state["code"]
                .as_str()
                .or_else(|| state["error"].as_str())
                .or_else(|| response["content"][0]["text"].as_str())
                .unwrap_or("Native window operation was refused.");
            bail!("{}", detail.chars().take(220).collect::<String>());
        }
        Ok(response)
    }
}
