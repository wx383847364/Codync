//! 选择受宿主授权的执行目标并持有它的生命周期。
use super::{Begin, Session};
#[cfg(target_os = "macos")]
use super::{driver::Driver, target};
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
    Browser {
        server: String,
    },
}

impl Target {
    /// 只接受一个目标，并在当前宿主登记里解析。
    pub(super) fn resolve(hub: &Hub, test: &Begin) -> Result<Self> {
        match (&test.worktree_id, &test.dev_server_id) {
            (Some(id), None) => {
                #[cfg(target_os = "macos")]
                return Ok(Self::Worktree { id: id.clone(), root: target::registered(&hub.store, id)? });
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = id;
                    bail!("Source worktree testing currently needs macOS.");
                }
            }
            (None, Some(server)) => Ok(Self::Browser { server: server.clone() }),
            _ => bail!("Specify exactly one worktreeId or devServerId."),
        }
    }

    /// 使用固定工作树启动入口或已认证的同机 Electron 执行器。
    pub(super) async fn open(&self, hub: &Hub, run: &Session) -> Result<Executor> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Worktree { id, root } => Ok(Executor::Sandbox(Driver::spawn(std::path::Path::new(root), id)?)),
            Self::Browser { server } => {
                let chat = run.scope.room.as_deref().unwrap_or(&run.bot);
                let lease = hub.browser_previews.open(hub, chat, &run.bot, server, Some(run.id)).await?;
                Ok(Executor::Browser(lease))
            }
        }
    }

    /// 两种测试各自记录使用和失败口径。
    pub(super) fn event(&self) -> crate::analytics::Event {
        match self {
            #[cfg(target_os = "macos")]
            Self::Worktree { .. } => crate::analytics::Event::SandboxVisualTest,
            Self::Browser { .. } => crate::analytics::Event::BrowserVisualTest,
        }
    }
}

pub(super) enum Executor {
    #[cfg(target_os = "macos")]
    Sandbox(Driver),
    Browser(BrowserLease),
}

impl Executor {
    /// 只允许当前租约的页面接收已校验命令。
    pub(super) async fn request(&mut self, hub: &Hub, command: Option<&Value>) -> Result<Value> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Sandbox(driver) => {
                if let Some(command) = command {
                    driver.send(command).await
                } else {
                    driver.receive().await
                }
            }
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
        }
    }

    /// 对已经断开的执行器取消余下步骤。
    pub(super) fn exited(&mut self, hub: &Hub) -> bool {
        match self {
            #[cfg(target_os = "macos")]
            Self::Sandbox(driver) => driver.exited(),
            Self::Browser(lease) => lease.check(hub).is_err(),
        }
    }
}
