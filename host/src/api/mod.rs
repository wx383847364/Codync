//! HTTP API: `POST /api/<method>` commands + `GET /events` SSE for this computer's own
//! apps and helpers (loopback + `Authorization: Bearer <token>`), and `GET /channel`, the
//! direct end-to-end encrypted channel phones use (see `channel`).

mod bots;
pub mod devices;
mod events;
mod files;
mod folders;
mod host;
mod http;
mod marketplace;
mod network;
mod remote;

pub use events::{events_stream, term_events};
pub use http::router;

use crate::api::devices::{Caller, Forbidden};
use crate::hub::Hub;
use crate::market;
use anyhow::{Result, anyhow};
use axum::http::StatusCode;
use serde_json::Value;
use std::ops::ControlFlow;
use std::sync::Arc;

/// `POST /api/<method>` with a method this host doesn't know (404, not 400).
#[derive(Debug)]
struct UnknownMethod;

impl std::fmt::Display for UnknownMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unknown method")
    }
}

impl std::error::Error for UnknownMethod {}

/// HTTP status and message for a failed call; channels send the same pair in `err`.
pub fn error_status(e: &anyhow::Error) -> (StatusCode, String) {
    if e.is::<UnknownMethod>() {
        (StatusCode::NOT_FOUND, e.to_string())
    } else if e.is::<Forbidden>() {
        (StatusCode::FORBIDDEN, e.to_string())
    } else if e.is::<crate::remote::cloud::Conflict>() {
        (StatusCode::CONFLICT, e.to_string())
    } else {
        // `{:#}` keeps the context chain ("starting `npx …`: No such file or directory").
        (StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

pub(crate) fn str_arg<'a>(b: &'a Value, k: &str) -> Result<&'a str> {
    b[k].as_str().ok_or_else(|| anyhow!("`{k}` is required"))
}

/// 校验调用者权限与活跃工具来源后路由 API。
pub async fn dispatch(hub: &Arc<Hub>, caller: &Caller, method: &str, b: Value) -> Result<Value> {
    devices::permit(caller, method)?;
    // MCP 桥的 botId 由宿主绑定；整理期间拒绝工作工具。
    let connector_call = matches!(method, "connectorRuntime" | "connectorTarget") && b["method"] == "tools/call";
    if (method.ends_with("Call") || connector_call) && b["botId"].as_str().is_some_and(|id| hub.team.maintaining(id)) {
        anyhow::bail!("tools are unavailable during context maintenance");
    }
    // 只有代理的内置工具桥携带会话归属。移动端通话等 API 仍按自己的目标鉴权。
    let scoped_tool = matches!(
        method,
        "chatCall"
            | "teamCall"
            | "memoryCall"
            | "manageCall"
            | "connectorCall"
            | "computerCall"
            | "routineCall"
            | "composioCall"
    );
    // 验收工具自己在事务内校验真实回合，并支持已提交的只读幂等回执。
    let review_tool =
        method == "chatCall" && b["name"].as_str().is_some_and(|name| crate::group_review::TOOLS.contains(&name));
    if let Some(bot) = b["botId"].as_str().filter(|_| (scoped_tool && !review_tool) || connector_call) {
        let active = if scoped_tool {
            hub.team.scoped_delivery(bot, b["groupSession"].as_str())?
        } else {
            hub.team.delivery(bot)
        };
        // 工具调用可在 ACP 处理取消期间到达，持久状态先于内存回合失效。
        if let Some((_, id)) = active
            && hub.store.delivery(&id)?.is_some_and(|delivery| delivery.held_after_pause())
        {
            anyhow::bail!("tools are unavailable while this group delivery is paused");
        }
    }
    if method == "connectorRuntime" && b["checkOnly"] == true {
        // 本地代理逐次检查执行窗口，可同时取得回执归属，不读取凭据或解锁保险库。
        return Ok(if b["receiptScope"] == true {
            serde_json::json!({"receiptScope":crate::mcp::receipts::connector_scope(hub, &b)})
        } else {
            serde_json::json!({})
        });
    }

    let observed = crate::analytics::observe_call(hub, caller, method, &b);
    let result = route(hub, caller, method, b).await;
    let report = observed.and_then(|(event, properties)| match &result {
        Ok(answer) => crate::analytics::answered(event, properties, answer).map(|p| (event, p)),
        Err(error) => crate::analytics::failed(event, properties, error),
    });
    if let Some((event, properties)) = report {
        crate::analytics::capture(hub, event, properties);
    }
    result
}

/// 路由已授权请求，图片头部检查沿用 Control 权限和现有文件身份。
async fn route(hub: &Arc<Hub>, caller: &Caller, method: &str, b: Value) -> Result<Value> {
    if method == "toolReceipt" {
        return crate::mcp::receipts::dispatch(hub, b).await;
    }
    if method == "setIcon" {
        return crate::icons::set(hub, &b).await;
    }
    if method == "icons" {
        return Ok(serde_json::to_value(crate::icons::snapshot(&hub.store)?)?);
    }
    if method.contains("onnector")
        || method.starts_with("composio")
        || method == "setComposioKey"
        || method.starts_with("credential")
        // Only signing in reads the vault; other computer tools work without a keyring.
        || (method == "computerCall" && b["name"] == "type_login")
        || method.starts_with("voice")
        || method == "setVoiceKey"
        || matches!(method, "agentAuth" | "agentAuthenticate" | "setAgentEnv")
    {
        market::vault::unlock(hub.clone()).await?;
    }
    if method == "imageInfo" {
        return files::info(hub, &b).await;
    }
    if method == "readFile" {
        return files::read(hub, &b).await;
    }
    // Each method group answers its own methods and hands the body back otherwise.
    let b = match host::call(hub, caller, method, b).await? {
        ControlFlow::Break(v) => return Ok(v),
        ControlFlow::Continue(b) => b,
    };
    let b = match marketplace::call(hub, caller, method, b).await? {
        ControlFlow::Break(v) => return Ok(v),
        ControlFlow::Continue(b) => b,
    };
    let b = match network::call(hub, method, b).await? {
        ControlFlow::Break(v) => return Ok(v),
        ControlFlow::Continue(b) => b,
    };
    let b = match bots::call(hub, caller, method, b).await? {
        ControlFlow::Break(v) => return Ok(v),
        ControlFlow::Continue(b) => b,
    };
    match remote::call(hub, caller, method, b).await? {
        ControlFlow::Break(v) => Ok(v),
        ControlFlow::Continue(_) => Err(UnknownMethod.into()),
    }
}
