//! 同机 Electron 从已认证的 Host 取命令，页面和实时帧只留在桌面进程。
use crate::LockExt;
use crate::hub::Hub;
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use uuid::Uuid;

const HEARTBEAT: Duration = Duration::from_secs(7);
const PAGE_LIFETIME: Duration = Duration::from_mins(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PAGES: usize = 6;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preview {
    pub(crate) id: String,
    chat_id: String,
    bot_id: String,
    server_id: String,
    pub(crate) label: String,
    ready: bool,
    #[serde(skip)]
    address: String,
    #[serde(skip)]
    deadline: Option<Instant>,
    #[serde(skip)]
    session_id: Option<Uuid>,
}

struct Pending {
    preview: String,
    request: Option<Value>,
    claimed: bool,
    response: oneshot::Sender<Value>,
}

#[derive(Default)]
struct State {
    executor: Option<(String, Instant)>,
    pages: HashMap<String, Preview>,
    pending: HashMap<String, Pending>,
}

impl State {
    /// 执行器身份、心跳或页面期限失效后，先撤掉全部相关命令。
    fn expire(&mut self) {
        if !self.connected() {
            self.pages.clear();
        }
        self.pages.retain(|_, page| page.deadline.is_none_or(|deadline| deadline > Instant::now()));
        self.pending.retain(|_, pending| self.pages.contains_key(&pending.preview));
    }

    /// 只有最近有应答的本机桌面可接新测试。
    fn connected(&self) -> bool {
        self.executor.as_ref().is_some_and(|(_, seen)| seen.elapsed() < HEARTBEAT)
    }

    /// 从 Host 撤回页面和输入授权，桌面下次取命令时销毁孤立页面。
    fn close(&mut self, id: &str) {
        self.pages.remove(id);
        self.pending.retain(|_, pending| pending.preview != id);
    }
}

#[derive(Clone, Default)]
pub(crate) struct BrowserPreviews(Arc<Mutex<State>>);

pub(crate) struct BrowserLease {
    browser: BrowserPreviews,
    pub(crate) preview: Preview,
    owns_page: bool,
    session_id: Option<Uuid>,
}

impl BrowserLease {
    /// 检查执行器、页面和原开发服是否仍匹配，停止程序或换端口都会撤回输入。
    pub(crate) fn check(&self, hub: &Hub) -> Result<()> {
        let mut state = self.browser.0.locked();
        state.expire();
        ensure!(state.pages.contains_key(&self.preview.id), "The desktop browser preview stopped or disconnected.");
        drop(state);
        let (_, address) = hub.dev_servers.preview_target(&self.preview.bot_id, &self.preview.server_id)?;
        ensure!(address == self.preview.address, "The development server address changed.");
        Ok(())
    }

    /// 在既有页面里执行白名单命令，通过独立桌面执行器等待结果。
    pub(crate) async fn request(&self, args: &Value) -> Result<Value> {
        self.browser.request(&self.preview.id, args.clone()).await
    }

    /// 手工预览由用户关闭，寿命仍有上限。
    fn into_manual(mut self) -> Preview {
        self.owns_page = false;
        self.preview.clone()
    }
}

impl Drop for BrowserLease {
    /// 释放由本次模型回合创建的页面，手工打开的其它预览继续运行。
    fn drop(&mut self) {
        let mut state = self.browser.0.locked();
        if self.owns_page {
            state.close(&self.preview.id);
        } else if let Some(session_id) = self.session_id
            && let Some(page) = state.pages.get_mut(&self.preview.id)
            && page.session_id == Some(session_id)
        {
            page.session_id = None;
            state.pending.retain(|_, pending| pending.preview != self.preview.id);
        }
    }
}

struct Waiting {
    browser: BrowserPreviews,
    request: String,
}

impl Drop for Waiting {
    /// 超时或调用取消后不再接受迟到的执行器回复。
    fn drop(&mut self) {
        self.browser.0.locked().pending.remove(&self.request);
    }
}

impl BrowserPreviews {
    /// 新页面绑定发起聊天与当前开发服。用户入口复用该聊天中正在测试的同一页面。
    pub(crate) async fn open(
        &self,
        hub: &Hub,
        chat: &str,
        bot: &str,
        server: &str,
        session_id: Option<Uuid>,
    ) -> Result<BrowserLease> {
        let (label, address) = hub.dev_servers.preview_target(bot, server)?;
        let preview = {
            let mut state = self.0.locked();
            state.expire();
            ensure!(state.connected(), "Open the Codync desktop app on this computer to start the browser preview.");
            if let Some(page) = state.pages.values_mut().find(|page| {
                page.chat_id == chat && page.bot_id == bot && page.server_id == server && page.address == address
            }) {
                if session_id.is_some() {
                    ensure!(page.ready && page.session_id.is_none(), "The browser preview is busy.");
                    page.session_id = session_id;
                }
                return Ok(BrowserLease { browser: self.clone(), preview: page.clone(), owns_page: false, session_id });
            }
            ensure!(state.pages.len() < MAX_PAGES, "Too many browser previews are open.");
            let page = Preview {
                id: Uuid::new_v4().to_string(),
                chat_id: chat.into(),
                bot_id: bot.into(),
                server_id: server.into(),
                label,
                ready: false,
                address,
                deadline: Some(Instant::now() + PAGE_LIFETIME),
                session_id,
            };
            state.pages.insert(page.id.clone(), page.clone());
            page
        };
        // 先登记并保留释放权，加载中被取消也会撤掉该页面。
        let mut lease = BrowserLease { browser: self.clone(), preview, owns_page: true, session_id };
        let response = lease.request(&json!({"op":"open","address":lease.preview.address,"chatId":chat})).await?;
        ensure!(response["ready"] == true, "{}", response["error"].as_str().unwrap_or("The preview failed to load."));
        lease.check(hub)?;
        let mut state = self.0.locked();
        let page = state.pages.get_mut(&lease.preview.id).context("The browser preview stopped.")?;
        page.ready = true;
        lease.preview.ready = true;
        Ok(lease)
    }

    /// 只提交有限操作；先检查租约，结果既不会进入另一聊天也不会重复执行。
    async fn request(&self, preview: &str, command: Value) -> Result<Value> {
        let id = Uuid::new_v4().to_string();
        let (response, received) = oneshot::channel();
        {
            let mut state = self.0.locked();
            state.expire();
            ensure!(state.pages.contains_key(preview), "The desktop browser preview disconnected.");
            ensure!(state.pending.len() < MAX_PAGES * 2, "The browser preview executor is busy.");
            state.pending.insert(
                id.clone(),
                Pending { preview: preview.into(), request: Some(command), claimed: false, response },
            );
        }
        let _waiting = Waiting { browser: self.clone(), request: id };
        let result = tokio::time::timeout(COMMAND_TIMEOUT, received)
            .await
            .context("The desktop browser executor timed out.")?
            .context("The browser preview stopped.")?;
        Ok(result)
    }

    /// 地址变动或开发服停止时撤回页面。避免同时持有开发服和预览的锁。
    fn validate_registered_pages(&self, hub: &Hub) {
        let pages = self.0.locked().pages.values().cloned().collect::<Vec<_>>();
        for page in pages {
            if !hub
                .dev_servers
                .preview_target(&page.bot_id, &page.server_id)
                .is_ok_and(|(_, address)| address == page.address)
            {
                self.0.locked().close(&page.id);
            }
        }
    }

    /// 同机执行器拉取命令。先取得仍活跃的页面列表，再接收每条仅交付一次的命令。
    fn poll(&self, instance: &str) -> Value {
        let mut state = self.0.locked();
        state.expire();
        if let Some((current, _)) = &state.executor
            && state.connected()
            && current != instance
        {
            return json!({"connected":false,"active":[],"commands":[]});
        }
        state.executor = Some((instance.into(), Instant::now()));
        let active: Vec<_> = state.pages.keys().cloned().collect();
        let commands: Vec<_> = state
            .pending
            .iter_mut()
            .filter_map(|(id, pending)| {
                pending.request.take().map(|command| json!({"id":id,"previewId":pending.preview,"command":command}))
            })
            .collect();
        json!({"connected":true,"active":active,"commands":commands})
    }

    /// 实际执行前验证页面仍然活跃，已撤回的命令永远不能再次进入浏览器。
    fn claim(&self, instance: &str, id: &str) -> Result<()> {
        let mut state = self.0.locked();
        state.expire();
        ensure!(state.executor.as_ref().is_some_and(|(current, _)| current == instance), "Unknown browser executor.");
        let request = state
            .pending
            .get_mut(id)
            .filter(|pending| pending.request.is_none() && !pending.claimed)
            .context("Expired browser command.")?;
        request.claimed = true;
        Ok(())
    }

    /// 只有仍持有心跳且确已领取该命令的执行器可以返回结果。
    fn reply(&self, instance: &str, id: &str, value: Value) -> Result<()> {
        let mut state = self.0.locked();
        state.expire();
        ensure!(state.executor.as_ref().is_some_and(|(current, _)| current == instance), "Unknown browser executor.");
        ensure!(state.pending.get(id).is_some_and(|request| request.claimed), "Expired browser command.");
        if let Some(pending) = state.pending.remove(id) {
            let _ = pending.response.send(value);
        }
        Ok(())
    }

    /// 返回当前聊天的元数据。跨聊天调用不能查看或停止不属于它的预览。
    fn list(&self, chat: &str) -> Vec<Preview> {
        let mut state = self.0.locked();
        state.expire();
        state.pages.values().filter(|page| page.chat_id == chat).cloned().collect()
    }
}

/// 桌面 Host API。所有入口沿用既有环回认证和 `LOCAL_ONLY` 门禁。
pub(crate) async fn call(hub: &Hub, method: &str, body: &Value) -> Result<Value> {
    use crate::api::str_arg;
    let browser = &hub.browser_previews;
    match method {
        "browserExecutorPoll" => {
            let instance = str_arg(body, "instance")?;
            ensure!(Uuid::parse_str(instance).is_ok(), "Invalid browser executor.");
            browser.validate_registered_pages(hub);
            Ok(browser.poll(instance))
        }
        "browserExecutorClaim" => {
            browser.validate_registered_pages(hub);
            browser.claim(str_arg(body, "instance")?, str_arg(body, "id")?)?;
            Ok(json!({}))
        }
        "browserExecutorReply" => {
            browser.reply(str_arg(body, "instance")?, str_arg(body, "id")?, body["result"].clone())?;
            Ok(json!({}))
        }
        "browserPreviewList" => Ok(json!({"previews":browser.list(str_arg(body,"chatId")?)})),
        "browserPreviewOpen" => {
            let bot = str_arg(body, "botId")?;
            let lease = browser.open(hub, bot, bot, str_arg(body, "serverId")?, None).await?;
            Ok(json!({"preview":lease.into_manual()}))
        }
        "browserPreviewStop" => {
            let chat = str_arg(body, "chatId")?;
            let id = str_arg(body, "previewId")?;
            let stopped = {
                let mut state = browser.0.locked();
                state.expire();
                let page = state
                    .pages
                    .get(id)
                    .filter(|page| page.chat_id == chat)
                    .context("Unknown browser preview in this chat.")?;
                // 先取得「用户停止」终态，唤醒挂起请求时不能抢先标为断开。
                let stop =
                    page.session_id.map(|session_id| hub.sandbox_visual.stop_browser(hub, &page.bot_id, session_id));
                state.close(id);
                stop
            };
            if let Some(stopped) = stopped {
                stopped.await;
            }
            Ok(json!({}))
        }
        _ => bail!("Unknown browser preview method."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 请求已被取走也必须再验证。撤回租约和执行器换代会丢弃迟到的输入与回复。
    #[test]
    fn revoking_a_page_invalidates_a_taken_command() {
        let browser = BrowserPreviews::default();
        browser.poll("desktop");
        let (response, mut received) = oneshot::channel();
        {
            let mut state = browser.0.locked();
            state.pages.insert(
                "page".into(),
                Preview {
                    id: "page".into(),
                    chat_id: "chat".into(),
                    bot_id: "bot".into(),
                    server_id: "server".into(),
                    label: "preview".into(),
                    ready: true,
                    address: "http://127.0.0.1:8000".into(),
                    deadline: None,
                    session_id: None,
                },
            );
            state.pending.insert(
                "command".into(),
                Pending { preview: "page".into(), request: Some(json!({"op":"act"})), claimed: false, response },
            );
        }
        assert_eq!(browser.poll("desktop")["commands"][0]["id"], "command");
        assert!(browser.claim("other desktop", "command").is_err());
        browser.0.locked().close("page");
        assert!(browser.claim("desktop", "command").is_err());
        assert!(browser.reply("desktop", "command", json!({"acted":true})).is_err());
        assert!(received.try_recv().is_err());
    }

    /// 失联后旧页面从下一次握手消失，重连的执行器不能继承旧测试。
    #[test]
    fn a_reconnected_executor_cannot_inherit_previews() {
        let browser = BrowserPreviews::default();
        browser.0.locked().executor = Some(("old desktop".into(), Instant::now().checked_sub(HEARTBEAT).unwrap()));
        let poll = browser.poll("new desktop");
        assert_eq!(poll["connected"], true);
        assert_eq!(poll["active"], json!([]));
        assert_eq!(browser.poll("old desktop")["connected"], false);
    }
}
