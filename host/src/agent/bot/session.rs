//! The bot's ACP sessions: starting its agent, new/reopen, routine runs' sessions.

use super::fast_mode::Listing;
use super::launch::{claude_meta, launch_commands, select_model, start_agent, system_prompt};
use super::{Actor, Adapter, Conn, Instructions, codex_names, pi_tools};
use crate::agent::acp::{self, Incoming};
use crate::agent::own_memory;
use crate::agent::registry::Candidate;
use crate::chat::{context, memory};
use crate::store::{group_session_slot, run_session_key};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

impl Actor {
    /// 群投递在选定后端后解析会话槽，回退重试只能访问该后端的会话。
    pub(super) fn slot(&self) -> Option<String> {
        self.active_routine
            .as_deref()
            .map(crate::routines::session_slot)
            .or_else(|| self.isolated_group_room().map(|room| group_session_slot(room, &self.cfg.backend)))
    }

    /// 返回当前执行所属的独立群。整理和业务回合共享这一归属。
    pub(super) fn isolated_group_room(&self) -> Option<&str> {
        self.active_delivery
            .as_ref()
            .filter(|active| active.isolated)
            .map(|active| active.delivery.room_id.as_str())
            .or_else(|| {
                self.group_compaction.as_ref().filter(|group| group.slot.is_some()).map(|group| group.room.as_str())
            })
    }

    /// 读取群的持久设置，读不到时暂停领取，避免误用主会话。
    pub(super) fn has_group_session(&self, room: &str) -> Result<bool> {
        let row = self
            .hub
            .store
            .bot(room)?
            .filter(|row| !row.deleted && row.config.is_group())
            .ok_or_else(|| anyhow!("group not found"))?;
        // 阶段实例也能在私聊使用，群会话不能被后来发生的私聊或普通群工作污染。
        Ok(row.config.group_session_base.is_some() || row.config.stage.is_some())
    }

    /// 读取会话槽及连接中的所有者，避免复用另一群在新进程中占用的 ACP ID。
    pub(super) fn session_for(&mut self, slot: Option<&str>) -> Option<String> {
        let sid = if let Some(slot) = slot {
            if let Some(sid) = self.run_sessions.get(slot) {
                sid.clone()
            } else {
                let sid = self.hub.store.kv_get(&run_session_key(&self.cfg.id, slot)).filter(|s| !s.is_empty())?;
                self.run_sessions.insert(slot.to_owned(), sid.clone());
                sid
            }
        } else {
            self.session_id.clone()?
        };
        self.conn
            .as_ref()
            .is_none_or(|conn| conn.session_slots.get(&sid).is_none_or(|owner| owner.as_deref() == slot))
            .then_some(sid)
    }

    /// 按当前会话槽保存 ACP 身份，主会话与独立会话各写自己的位置。
    pub(super) fn set_session(&mut self, slot: Option<&str>, sid: Option<&str>) {
        let Some(slot) = slot else {
            let changed = self.session_id.as_deref() != sid;
            self.session_id = sid.map(str::to_owned);
            match self.hub.store.set_session(&self.cfg.id, sid) {
                Ok(()) if changed => self.main_session_changed(),
                Ok(()) => {}
                Err(error) => tracing::warn!(bot = %self.cfg.id, %error, "couldn't store the session"),
            }
            return;
        };
        let key = run_session_key(&self.cfg.id, slot);
        let stored = if let Some(s) = sid {
            self.run_sessions.insert(slot.to_owned(), s.to_owned());
            self.hub.store.save_slotted_session(&self.cfg.id, slot, s)
        } else {
            self.run_sessions.remove(slot);
            self.hub.store.kv_delete(&key)
        };
        if let Err(error) = stored {
            tracing::warn!(bot = %self.cfg.id, error = format!("{error:#}"), "couldn't store the separate session");
        } else if crate::store::slotted_group(slot).is_some() {
            self.hub.emit_bot(&self.cfg.id);
        }
    }

    /// 变更成功落库后通知详情刷新，不向客户端公开 ACP 会话 ID。
    pub(super) fn main_session_changed(&self) {
        self.hub.set_runtime(&self.cfg.id, |runtime| runtime.main_session_revision += 1);
    }

    /// 列出已保存或加载的独立会话槽，用于配置更改或切换 agent。
    pub(super) fn run_slots(&self) -> Vec<String> {
        let prefix = run_session_key(&self.cfg.id, "");
        let mut slots: Vec<String> = self.run_sessions.keys().cloned().collect();
        slots.extend(
            self.hub.store.kv_prefix(&prefix).into_iter().filter_map(|k| k.strip_prefix(&prefix).map(str::to_owned)),
        );
        slots.sort();
        slots.dedup();
        slots
    }

    /// What every session request carries: the folder and MCP servers, and the memory folders for an agent that
    /// takes folders besides its own.
    fn session_params(&self, servers: &Value, session: Option<&str>) -> Value {
        let mut params = json!({"cwd": self.cfg.cwd, "mcpServers": servers});
        if let Some(sid) = session {
            params["sessionId"] = sid.into();
        }
        if self.conn.as_ref().is_some_and(|c| c.sessions.additional_directories) {
            params["additionalDirectories"] = json!(memory::files::folders(&self.cfg));
        }
        params
    }

    /// What the turn's session calls Codync's MCP servers that it knows by another name.
    pub(super) fn renamed(&self) -> &codex_names::Renamed {
        static NONE: codex_names::Renamed = codex_names::Renamed::new();
        let sid = self.turn_session.as_ref();
        self.conn.as_ref().zip(sid).and_then(|(c, sid)| c.renamed.get(sid)).unwrap_or(&NONE)
    }

    /// 读取 Agent 启动配置目录，检查 MCP 重名时也识别登录 Shell 导出的目录。
    fn agent_config_path(&self, key: &str) -> Option<std::path::PathBuf> {
        // 读取失败时由各适配器继续查 Host 自己的环境和默认目录。
        let env = crate::agent::auth::launch_env(&self.hub.store, &self.cfg.backend).unwrap_or_else(|e| {
            tracing::warn!(error = format!("{e:#}"), "couldn't read the agent's launch environment");
            Vec::new()
        });
        env.into_iter().find(|(k, _)| k == key).map(|(_, v)| v.into())
    }

    /// 组装当前成员的 MCP 定义，所有 connector 绑定成员身份，便于整理期间阻止新的工作工具。
    pub(super) fn mcp_servers(&self) -> Result<Value> {
        let Ok(exe) = std::env::current_exe() else {
            tracing::warn!("can't locate codync-host for MCP servers");
            return Ok(json!([]));
        };
        let port = self.hub.port;
        let mut servers: Vec<Value> =
            (if self.cfg.connectors.is_empty() { Vec::new() } else { crate::market::connectors(&self.hub.store)? })
                .iter()
                .filter(|c| self.cfg.connectors.contains(&c.id))
                .filter_map(|c| c.acp(&exe, port, &self.cfg.id))
                .collect();
        let composio = crate::market::composio::enabled_for(&self.hub.store, &self.cfg.connectors)?;
        let builtin = [
            ("connectors", true),
            ("chat", true),
            ("team", true),
            ("manage", self.cfg.manage_team),
            ("memory", true),
            ("routines", true),
            ("computer", self.cfg.computer),
            ("composio", composio),
        ];
        // 禁用的内置名称也保留，避免切换能力后同一个连接器失去旧名称。
        let reserved = builtin.map(|(name, _)| name.to_owned()).into();
        // 只改连接器的 ACP 名称，保留路由参数里的安装 ID。映射不能用于识别内置工具。
        codex_names::rename(&mut servers, &reserved);
        for (name, enabled) in builtin {
            if !enabled {
                continue;
            }
            servers.push(crate::mcp::acp_server(name, &exe, &[name, "--bot", &self.cfg.id], port));
        }
        let group = self.isolated_group_room();
        for server in &mut servers {
            if self.cfg.backend == "codebuddy" {
                // 延迟包装器和实际工具可能复用审批 ID。在服务器级关闭延迟加载，保留 CLI 的默认工具。
                server["_meta"]["defer_loading"] = false.into();
            }
            if let Some(group) = group
                && let Some(env) = server["env"].as_array_mut()
            {
                // 内置工具和连接器都绑定同一独立群，迟到结果不可被其它群读取。
                env.push(json!({"name":crate::mcp::GROUP_SESSION_ENV,"value":group}));
            }
        }
        Ok(Value::Array(servers))
    }

    /// 按已选方式启动代理；新阶段的托管目录在实际运行前按已提交的身份建立。
    /// 启动选定的 ACP 执行器，并为验收保存经过确认的图片投递能力。
    async fn start_candidate(
        &self,
        candidate: Candidate,
        env: &[(String, String)],
        budget: Duration,
        progress: impl Fn(&str),
    ) -> Result<Conn> {
        if crate::agent::workspace::is_managed(&self.cfg) {
            tokio::fs::create_dir_all(&self.cfg.cwd).await.context("creating bot workspace")?;
        }
        let candidate = candidate.resolve(progress).await?;
        #[cfg(target_os = "macos")]
        let verified_images = self.cfg.computer
            && acp::codebuddy::verified_visual_adapter(
                &self.cfg.backend,
                self.cfg.command.as_ref().is_some_and(|command| !command.trim().is_empty()),
                &candidate,
                &self.cfg.cwd,
                env,
            )
            .await;
        let mut command = [candidate.acp()];
        self.hub.set_runtime(&self.id(), |r| r.activity = "Starting agent…".into());
        let mut env = env.to_vec();
        own_memory::apply(&self.cfg, &mut env, &mut command).await;
        let mut conn = start_agent(&command[0], &self.cfg.cwd, &env, budget, || {
            // 已启动的进程即使随后握手失败也属于这次尝试。
            self.usage_event(crate::store::turn_usage::UsageEvent::Process);
        })
        .await
        .inspect_err(|e| {
            tracing::info!(command = command[0].as_str(), error = format!("{e:#}"), "agent failed to start");
        })?;
        conn.backend.clone_from(&self.cfg.backend);
        #[cfg(target_os = "macos")]
        {
            conn.verified_mcp_images = verified_images;
        }
        self.hub.dev_servers.agent_started(&self.cfg.id, &conn.acp, &self.cfg.backend, &command[0]);
        Ok(conn)
    }

    /// `ensure_session` for the turn: a routine run's setup must end by its time limit, and setup cut short
    /// mustn't leave the agent opening a session the host never learns of.
    pub(super) async fn ensure_turn_session(&mut self, slot: Option<&str>) -> Result<()> {
        let Some(deadline) = self.routine_deadline else { return self.ensure_session(slot).await };
        let setup = tokio::time::timeout_at(deadline.into(), self.ensure_session(slot)).await;
        if setup.is_err() {
            self.drop_unanswered().await;
        }
        setup.context("routine session setup timed out")?
    }

    /// Makes sure the agent runs and `slot`'s session (main, or a routine run's) is live;
    /// sets `turn_session`.
    /// 保留会话身份，系统提示合同更新时通过重载原会话传递，不能继续使用旧工具限制。
    async fn ensure_session(&mut self, slot: Option<&str>) -> Result<()> {
        if !self.cfg.connectors.is_empty()
            || self.hub.store.kv_read(&format!("agent-env:{}", self.cfg.backend))?.is_some()
        {
            crate::market::vault::unlock(self.hub.clone()).await?;
        }
        // An agent that can't resume keeps its session; its next new session gets the new tools.
        if std::mem::take(&mut self.tools_changed)
            && self.conn.as_ref().is_some_and(|c| c.sessions.reopen.is_some())
            && let Some(c) = self.conn.take()
        {
            c.acp.kill().await;
        }
        // pi 在进程启动时绑定工具。换群时重开该群自己的会话和工具桥。
        let pi = self.cfg.backend == "pi";
        let group = self.isolated_group_room().map(str::to_owned);
        if pi
            && self.conn.as_ref().is_some_and(|conn| conn.tool_group != group)
            && let Some(conn) = self.conn.take()
        {
            conn.acp.kill().await;
        }
        let mut servers = self.mcp_servers()?;
        // pi gets its servers when it starts (`pi_tools`), so they take pi's names before that.
        let mut renamed = if pi {
            pi_tools::avoid_clashes(&mut servers, &self.cfg.cwd, self.agent_config_path("PI_CODING_AGENT_DIR")).await
        } else {
            codex_names::Renamed::new()
        };
        if self.conn.is_none() {
            let (hub, id) = (self.hub.clone(), self.cfg.id.clone());
            let progress = move |msg: &str| {
                let msg = msg.to_owned();
                hub.set_runtime(&id, |r| r.activity = msg);
            };
            let candidates = launch_commands(&self.cfg)?;
            // Keys saved from an "environment variable" sign-in, and what the harness needs to start.
            let mut env = crate::agent::auth::launch_env(&self.hub.store, &self.cfg.backend)?;
            if self.cfg.backend == "codex" && !env.iter().any(|(k, _)| k == "CODEX_CONFIG") {
                // Codex's `/compact` takes no instructions: the keep-list is its config's `compact_prompt`.
                let config = json!({"compact_prompt": codync_mem::compaction::KEEP});
                env.push(("CODEX_CONFIG".into(), config.to_string()));
            }
            if pi {
                env.extend(pi_tools::env(&servers).await?);
            }
            let mut last_err = None;
            let count = candidates.len();
            for (i, candidate) in candidates.into_iter().enumerate() {
                let fallback_left = i + 1 < count;
                // A local CLI too old for ACP just hangs; don't make the user wait long before the fallback.
                let budget = Duration::from_secs(if fallback_left { 20 } else { 180 });
                match self.start_candidate(candidate, &env, budget, &progress).await {
                    Ok(mut conn) => {
                        if pi {
                            conn.tool_group.clone_from(&group);
                        }
                        self.conn = Some(conn);
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            if self.conn.is_none() {
                return Err(last_err.unwrap_or_else(|| anyhow!("agent failed to start")));
            }
        }
        if self.conn.as_ref().is_some_and(|c| c.adapter == Adapter::Codex) {
            renamed =
                codex_names::avoid_clashes(&mut servers, &self.cfg.cwd, self.agent_config_path("CODEX_HOME")).await;
        }
        let instructions = self.conn.as_ref().map_or(Instructions::FirstMessage, Conn::instructions);
        // Claude gets the frozen instructions as its system prompt. When a compaction
        // re-rendered them, loading the session again swaps the prompt in (the adapter
        // rebuilds its query and resumes the same conversation).
        let current = self.session_for(slot);
        let snapshot = match (&current, instructions) {
            (Some(sid), Instructions::ClaudeMeta | Instructions::SystemPrompt) => Some(self.snapshot(sid).await?),
            _ => None,
        };
        let Some(conn) = self.conn.as_ref() else { bail!("agent not running") };
        if let Some(sid) = current {
            let prompt_current =
                snapshot.as_ref().is_none_or(|s| self.applied_system.get(&sid).is_some_and(|t| *t == s.system));
            if conn.loaded.contains_key(&sid) && prompt_current {
                self.turn_session = Some(sid);
                return Ok(());
            }
            let Some(reopen) = conn.sessions.reopen else {
                tracing::info!(bot = %self.cfg.id, "the agent can't resume sessions; starting a fresh one");
                self.set_session(slot, None);
                return Box::pin(self.ensure_session(slot)).await;
            };
            self.hub.set_runtime(&self.cfg.id, |r| r.activity = "Resuming session…".into());
            let mut params = self.session_params(&servers, Some(&sid));
            if let Some(s) = &snapshot
                && instructions == Instructions::ClaudeMeta
            {
                params["_meta"] = claude_meta(&self.cfg, &s.system);
            }
            if instructions == Instructions::SystemPrompt {
                params["systemPrompt"] = system_prompt(&self.snapshot(&sid).await?.system);
            }
            let res = self.session_request(reopen, params).await;
            let Some(conn) = self.conn.as_mut() else { return res.map(drop) };
            // The agent replays history as session/update before answering; drop it.
            while let Ok(inc) = conn.rx.try_recv() {
                if let Incoming::Request { id, .. } = inc {
                    let _ = conn.acp.respond_error(id, -32601, "not supported").await;
                }
            }
            match res {
                Ok(res) => {
                    // A resumed session can come back on the agent's last-used model (Cursor
                    // keeps one for all its sessions), so the bot's own is set again.
                    let res = if res.get("configOptions").is_some() || res.get("models").is_some() {
                        match select_model(&conn.acp, &res, &sid, &self.cfg).await {
                            Ok(selected) => selected,
                            Err(error) => {
                                // The agent now holds a session the host doesn't track, and `session/resume` refuses
                                // one it holds. Stopped, it takes the session again on the next message.
                                if reopen == "session/resume"
                                    && let Some(c) = self.conn.take()
                                {
                                    c.acp.kill().await;
                                }
                                return Err(error);
                            }
                        }
                    } else {
                        res
                    };
                    conn.loaded.insert(sid.clone(), Instant::now());
                    conn.session_slots.insert(sid.clone(), slot.map(str::to_owned));
                    // 重新加载后单独记录打开身份，历史条目不能借用新的打开记录。
                    conn.group_material.remove(&sid);
                    conn.opened_sessions.insert(sid.clone(), uuid::Uuid::new_v4().to_string());
                    conn.renamed.insert(sid.clone(), renamed);
                    self.note_options(&sid, &res, Listing::Session);
                    if let Some(s) = snapshot {
                        // Its system prompt now names the bot and holds memory as rendered.
                        context::mark_announced(&self.hub.store, &self.cfg.id, &s, s.system_identity.clone())?;
                        memory::opened(&self.hub.store, &self.cfg.id, &sid, &s.memory)?;
                        self.applied_system.insert(sid.clone(), s.system);
                    }
                    self.turn_session = Some(sid);
                    return Ok(());
                }
                Err(e) => {
                    tracing::warn!(bot = %self.cfg.id, method = reopen, error = format!("{e:#}"), "couldn't reopen the session; starting fresh");
                }
            }
        }
        let (revision, system) = {
            let (hub, cfg) = (self.hub.clone(), self.cfg.clone());
            tokio::task::spawn_blocking(move || {
                (memory::current_revision(&hub.store, &cfg.id), context::render(&hub.store, &cfg))
            })
            .await?
        };
        let mut params = self.session_params(&servers, None);
        match instructions {
            Instructions::ClaudeMeta => params["_meta"] = claude_meta(&self.cfg, &system),
            Instructions::SystemPrompt => params["systemPrompt"] = system_prompt(&system),
            Instructions::FirstMessage => {}
        }
        let res = self.session_request("session/new", params).await?;
        if res["sessionId"].is_string() {
            self.usage_event(crate::store::turn_usage::UsageEvent::Session);
        }
        let Some(conn) = self.conn.as_mut() else { bail!("agent not running") };
        let sid = res["sessionId"].as_str().ok_or_else(|| anyhow!("agent returned no sessionId"))?.to_owned();
        conn.loaded.insert(sid.clone(), Instant::now());
        conn.session_slots.insert(sid.clone(), slot.map(str::to_owned));
        conn.group_material.remove(&sid);
        conn.opened_sessions.insert(sid.clone(), uuid::Uuid::new_v4().to_string());
        conn.renamed.insert(sid.clone(), renamed);
        let options = select_model(&conn.acp, &res, &sid, &self.cfg).await?;
        // 先为新会话建立快照，再写入该会话确认的模型，防止复用 ID 时继承旧元数据。
        self.context_usage_at.remove(&sid);
        self.hub.store.reset_scoped_context(&self.cfg.id, &self.cfg.backend, slot, &sid)?;
        self.note_options(&sid, &options, Listing::Session);
        if let Some(active) = &self.active_delivery {
            self.hub.store.register_group_replacement(&active.delivery.id, &self.cfg.backend, slot, &sid)?;
        }
        self.set_session(slot, Some(&sid));
        self.session_fresh = true;
        self.turn_session = Some(sid.clone());
        context::adopt(&self.hub.store, &self.cfg, &sid, system.clone(), revision)?;
        if matches!(instructions, Instructions::ClaudeMeta | Instructions::SystemPrompt) {
            self.applied_system.insert(sid, system);
        }
        Ok(())
    }

    /// A session request the agent doesn't answer in time stops the agent: a hung one
    /// would otherwise hold the bot, and its Stop, forever.
    pub(super) async fn session_request(&mut self, method: &str, params: Value) -> Result<Value> {
        let conn = self.conn.as_mut().ok_or_else(|| anyhow!("agent not running"))?;
        conn.opening = matches!(method, "session/new" | "session/load" | "session/resume");
        let answered = tokio::time::timeout(SESSION_TIMEOUT, conn.acp.request(method, params)).await;
        conn.opening = false;
        if let Ok(result) = answered {
            return result;
        }
        if let Some(c) = self.conn.take() {
            c.acp.kill().await;
        }
        let message = format!("the agent didn't answer {method} within {}s", SESSION_TIMEOUT.as_secs());
        Err(acp::Failure::error(acp::FailureKind::Timeout, message))
    }

    /// A routine's time limit cut a session request short. An agent that can resume stops, so a session it might
    /// still open goes with its process; one that can't keeps running rather than lose the sessions it has.
    async fn drop_unanswered(&mut self) {
        let Some(conn) = self.conn.as_mut() else { return };
        if !std::mem::take(&mut conn.opening) {
            return;
        }
        if conn.sessions.reopen.is_none() {
            // ponytail: that session lasts until the agent next stops; keep the cut-short request's Answer past the
            // time limit and session/close the id it returns, if that ever matters.
            tracing::warn!(bot = %self.cfg.id, "a session request was cut short; the agent can't resume, so it keeps running");
            return;
        }
        if let Some(c) = self.conn.take() {
            c.acp.kill().await;
        }
    }

    /// Drops the main ACP session so the next turn starts a fresh one.
    pub(super) fn forget_session(&mut self) {
        self.set_session(None, None);
    }
}

/// How long opening a session (`session/new`, `session/load`, `session/resume`) may take.
const SESSION_TIMEOUT: Duration = Duration::from_mins(3);
