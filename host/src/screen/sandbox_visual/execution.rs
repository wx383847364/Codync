//! 选择受宿主授权的执行目标并持有它的生命周期。
use super::{Begin, Session};
#[cfg(target_os = "macos")]
use super::{driver::Driver, native, target};
use crate::hub::Hub;
use crate::screen::browser_preview::BrowserLease;
use anyhow::{Result, bail};
use serde_json::{Value, json};

pub(super) enum Target {
    #[cfg(target_os = "macos")]
    Worktree {
        id: String,
        root: String,
    },
    #[cfg(target_os = "macos")]
    Native(super::NativeWindow),
    Browser {
        server: String,
    },
}

impl Target {
    /// 只接受一个目标，并在当前宿主登记里解析。
    pub(super) fn resolve(hub: &Hub, test: &Begin) -> Result<Self> {
        match (&test.worktree_id, &test.dev_server_id, test.native_window) {
            (Some(id), None, None) => {
                #[cfg(target_os = "macos")]
                return Ok(Self::Worktree { id: id.clone(), root: target::registered(&hub.store, id)? });
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = id;
                    bail!("Source worktree testing currently needs macOS.");
                }
            }
            (None, Some(server), None) => Ok(Self::Browser { server: server.clone() }),
            (None, None, Some(window)) if window.pid > 0 && window.window_id > 0 => {
                #[cfg(target_os = "macos")]
                return Ok(Self::Native(window));
                #[cfg(not(target_os = "macos"))]
                bail!("Native background window testing requires macOS.");
            }
            _ => bail!("Specify exactly one worktreeId, devServerId, or nativeWindow."),
        }
    }

    /// 只有原生模式强制每步先取证再继续。
    pub(super) fn is_native(&self) -> bool {
        match self {
            #[cfg(target_os = "macos")]
            Self::Native(_) => true,
            _ => false,
        }
    }

    /// 使用固定工作树启动入口或已认证的同机 Electron 执行器。
    pub(super) async fn open(&self, hub: &Hub, run: &Session) -> Result<Executor> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Worktree { id, root } => Ok(Executor::Sandbox(Driver::spawn(std::path::Path::new(root), id)?)),
            #[cfg(target_os = "macos")]
            Self::Native(window) => Ok(Executor::Native(native::Window::new(*window, run))),
            Self::Browser { server } => {
                let chat = run.scope.room.as_deref().unwrap_or(&run.bot);
                let lease = hub.browser_previews.open(hub, chat, &run.bot, server, Some(run.id)).await?;
                Ok(Executor::Browser(lease))
            }
        }
    }

    /// 同一目标名称用于工作中断、终态和附件名。
    pub(super) fn title(&self) -> &'static str {
        if self.is_native() {
            "Native window test"
        } else if matches!(self, Self::Browser { .. }) {
            "Browser preview"
        } else {
            "Codync Dev"
        }
    }

    /// 两种测试各自记录使用和失败口径。
    pub(super) fn event(&self) -> crate::analytics::Event {
        match self {
            #[cfg(target_os = "macos")]
            Self::Worktree { .. } => crate::analytics::Event::SandboxVisualTest,
            Self::Browser { .. } => crate::analytics::Event::BrowserVisualTest,
            #[cfg(target_os = "macos")]
            Self::Native(_) => crate::analytics::Event::NativeVisualTest,
        }
    }
}

pub(super) enum Executor {
    #[cfg(target_os = "macos")]
    Sandbox(Driver),
    Browser(BrowserLease),
    #[cfg(target_os = "macos")]
    Native(native::Window),
}

impl Executor {
    /// 只允许当前租约的页面接收已校验命令。
    pub(super) async fn request(&mut self, hub: &Hub, run: &Session, command: Option<&Value>) -> Result<Value> {
        #[cfg(not(target_os = "macos"))]
        let _ = run;
        match self {
            #[cfg(target_os = "macos")]
            Self::Sandbox(driver) => {
                if let Some(command) = command {
                    driver.send(command).await
                } else {
                    driver.receive().await
                }
            }
            #[cfg(target_os = "macos")]
            Self::Native(window) => window.request(hub, run, command).await,
            Self::Browser(lease) => {
                lease.check(hub)?;
                if let Some(command) = command { lease.request(command).await } else { Ok(json!({"ready":true})) }
            }
        }
    }

    /// 工作树由宿主回收进程树，浏览器由桌面按有效租约销毁。
    pub(super) async fn stop(self) {
        match self {
            #[cfg(target_os = "macos")]
            Self::Sandbox(driver) => driver.stop().await,
            Self::Browser(lease) => drop(lease),
            // 仅放弃测试租约，已打开的原生窗口归操作者所有。
            #[cfg(target_os = "macos")]
            Self::Native(_) => {}
        }
    }

    /// 对已经断开的执行器取消余下步骤。
    pub(super) fn exited(&mut self, hub: &Hub) -> bool {
        match self {
            #[cfg(target_os = "macos")]
            Self::Sandbox(driver) => driver.exited(),
            Self::Browser(lease) => lease.check(hub).is_err(),
            #[cfg(target_os = "macos")]
            Self::Native(_) => !hub.screen.computer_use(),
        }
    }
}
