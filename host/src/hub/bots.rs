//! Creating, changing and deleting bots.

use super::{Hub, patch, sections, validate};
use crate::LockExt;
use crate::agent::bot::Cmd;
use crate::store::BotConfig;
use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;

impl Hub {
    /// 新建普通机器人或普通群；阶段身份由单独的创建入口分配。
    pub fn create_bot(self: &Arc<Self>, cfg: BotConfig) -> Result<Value> {
        self.create_bot_with_copy_name(cfg, None)
    }

    /// 普通新建和复制共用身份、工作区、持久化和同步流程。
    fn create_bot_with_copy_name(self: &Arc<Self>, mut cfg: BotConfig, copy_of: Option<&str>) -> Result<Value> {
        cfg.group_session_base = None;
        cfg.group_session_owned_members.clear();
        cfg.stage = None;
        cfg.id = uuid::Uuid::new_v4().to_string();
        cfg.created_at = crate::store::now_ms();
        cfg.position = self.new_bot_position()?;
        // No name yet (Grok Bot's flow): it gets one after its first few conversations.
        cfg.auto_name = copy_of.is_none() && !cfg.is_group() && cfg.name.trim().is_empty();
        if cfg.auto_name {
            crate::chat::naming::PLACEHOLDER.clone_into(&mut cfg.name);
        }
        if !cfg.is_group() {
            cfg.group_leader_id = None;
        }
        crate::agent::fallback::tidy(&mut cfg);
        cfg.section = sections::normalize_section(cfg.section.as_deref())?;
        validate(&cfg)?;
        crate::agent::workspace::prepare(&mut cfg)?;
        {
            let _g = self.emit_lock.locked();
            // 选名和保存共用发布锁，两个客户端同时复制时也会得到不同的名称。
            if let Some(source_name) = copy_of {
                cfg.name = self.available_copy_name(source_name)?;
            }
            if cfg.is_group() {
                cfg.members = crate::chat::group::valid_members(&self.store, &cfg.id, &cfg.members)?;
                ensure!(
                    cfg.group_leader_id.as_ref().is_none_or(|id| cfg.members.contains(id)),
                    "Choose a lead from the selected members."
                );
                // 名单与负责人一致时打开既有群，避免改变已有会话的默认接收人。
                if let Some(existing) =
                    crate::chat::group::with_members(&self.store, &cfg.members, cfg.group_leader_id.as_deref())?
                {
                    return Ok(self.bot_value(&existing).unwrap_or(Value::Null));
                }
            }
            self.store.save_bot(&cfg)?;
        }
        crate::network::publish(self);
        if !cfg.is_group() {
            self.spawn_bot(cfg.clone());
            crate::market::agent_sign_in::ask_before_first_message(self, &cfg);
        }
        self.emit_bot(&cfg.id);
        crate::usage::bots_changed(self);
        Ok(self.bot_value(&cfg.id).unwrap_or(Value::Null))
    }

    /// 复制机器人配置，由正常创建流程分配新身份及其独立会话资源。
    pub(crate) fn duplicate_bot(self: &Arc<Self>, id: &str) -> Result<Value> {
        let mut cfg = self.store.bot(id)?.filter(|row| !row.deleted).context("unknown bot")?.config;
        ensure!(!cfg.is_group(), "Only individual bots can be duplicated");
        // 托管目录按原 ID 判定，副本重新分配目录。用户选择的项目目录仍作为工作目录。
        if crate::agent::workspace::is_managed(&cfg) {
            cfg.cwd.clear();
        }
        let source_name = cfg.name.clone();
        cfg.lead = false;
        cfg.hidden = false;
        cfg.created_by = None;
        cfg.members.clear();
        // 共享记忆和执行器记忆可能带入已有上下文，副本默认关闭可控制的入口。
        cfg.shared_memory = Some(false);
        cfg.harness_memory = false;
        let skills = crate::market::skills(&self.store);
        // 机器人自己写的私有技能可能来自旧会话，只保留用户级技能配置。
        cfg.skills.retain(|id| !skills.iter().any(|skill| skill.id == *id && skill.written_by.is_some()));
        self.create_bot_with_copy_name(cfg, Some(&source_name))
    }

    /// 为副本分配可辨识的名称，并保留后缀以区分重复复制。
    fn available_copy_name(&self, source_name: &str) -> Result<String> {
        let rows = self.store.bots()?;
        // CLI 按名称查找时忽略大小写，副本命名沿用同一匹配方式。
        let names: HashSet<_> =
            rows.iter().filter(|row| !row.deleted).map(|row| row.config.name.to_lowercase()).collect();
        (1..=names.len() + 1)
            // 末尾留出后缀长度，长名称也能在编辑界面保持完整的副本编号。
            .map(|number| {
                let suffix = if number == 1 { " (copy)".to_owned() } else { format!(" (copy {number})") };
                let base: String =
                    source_name.chars().take(crate::chat::naming::MAX_NAME_CHARS - suffix.len()).collect();
                format!("{base}{suffix}")
            })
            .find(|name| !names.contains(&name.to_lowercase()))
            .context("could not name the bot copy")
    }

    /// 更新配置与取消被移除成员投递原子提交，再发布卡片和定向停止通知。
    pub fn update_bot(&self, patch: &Value) -> Result<Value> {
        let id = patch["id"].as_str().ok_or_else(|| anyhow!("id required"))?.to_owned();
        // Read, merge and save under one lock: a section rename in between would otherwise be written back.
        let (before, cfg) = {
            let _g = self.emit_lock.locked();
            let row = self.store.bot(&id)?.filter(|b| !b.deleted).ok_or_else(|| anyhow!("unknown bot"))?;
            let mut cfg = patch::patched(&row.config, patch)?;
            if cfg.is_group() {
                cfg.members = crate::chat::group::valid_members(&self.store, &cfg.id, &cfg.members)?;
                cfg.clear_departed_group_leader();
            }
            crate::agent::fallback::tidy(&mut cfg);
            cfg.section = sections::normalize_section(cfg.section.as_deref())?;
            // ponytail: validated under the lock, so a workspace folder on a hung network share (its
            // `is_dir`) stalls every bot's events until it answers. Upgrade: build and validate outside the
            // lock from a snapshot, then save under it only if the stored config is unchanged (compare the
            // serialized configs, not rev), else retry.
            validate(&cfg)?;
            crate::agent::workspace::prepare(&mut cfg)?;
            crate::agent::own_memory::settle(&mut cfg, &row.config, patch);
            let (cancelled, cards) = self.store.update_bot(&cfg)?;
            // 配置 rev 早于取消卡片；先发布它，断线游标不能越过尚未发送的成员变更。
            if let Some(bot) = self.bot_value(&id) {
                let _ = self.events.send(json!({"type":"bot","rev":bot["rev"],"bot":bot}));
            }
            self.delivery_entries(&cards);
            self.stop_delivery_turns(&cancelled);
            (row.config, cfg)
        };
        crate::network::publish(self);
        if !cfg.is_group() {
            if crate::chat::memory::shared(&cfg) != crate::chat::memory::shared(&before) {
                crate::chat::memory::changed(self, Some(&id));
            }
            self.send_cmd(&id, Cmd::Reconfigure(Box::new(cfg)))?;
        }
        self.emit_bot(&id);
        crate::usage::bots_changed(self);
        Ok(self.bot_value(&id).unwrap_or(Value::Null))
    }

    /// 小文件落盘与删除共用发布锁，防止已删除的对话重新创建资源目录。
    pub(crate) fn with_live_bot<T>(&self, id: &str, operation: impl FnOnce(&BotConfig) -> Result<T>) -> Result<T> {
        let _emit = self.emit_lock.locked();
        let row = self.store.bot(id)?.filter(|row| !row.deleted).context("unknown bot")?;
        operation(&row.config)
    }

    /// 删除标记与取消投递先提交，再关闭 actor 和清理成员资源。
    pub fn delete_bot(&self, id: &str) -> Result<()> {
        self.routines.disable_bot(&self.store, id)?;
        // 标记删除和取消先提交，再停止执行，不能让旧actor在删除窗口接受新工作。
        {
            let _g = self.emit_lock.locked();
            let (rev, cancelled, cards) = self.store.delete_bot(id)?;
            let _ = self.events.send(json!({"type":"bot","rev":rev,"bot":{"id":id,"deleted":true,"rev":rev}}));
            self.delivery_entries(&cards);
            self.stop_delivery_turns(&cancelled);
        }
        self.team.end_turn(id);
        let _ = self.send_cmd(id, Cmd::Shutdown);
        self.bots.locked().remove(id);
        self.runtime.locked().remove(id);
        self.dev_servers.forget_bot(&self.store, id);
        crate::network::publish(self);
        // Its shared files and artifacts are unreachable once the bot is deleted.
        let folders = [crate::chat::files::root(id), crate::chat::artifacts::root(id)];
        let bot = id.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::chat::memory::files::remove_bot(&bot);
            for folder in folders {
                if let Err(error) = std::fs::remove_dir_all(&folder)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(error = %error, "couldn't remove a deleted bot's shared files or artifacts");
                }
            }
        });
        crate::usage::bots_changed(self);
        self.leave_groups(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::identity::Identity;
    use crate::store::{EntryKind, Lane, Store};

    /// `CodeBuddy` 的快速模式需要匹配当前模型和工作区的会话确认，原偏好仍随配置保留。
    #[tokio::test]
    async fn codebuddy_fast_mode_support_tracks_the_current_session_configuration() {
        use crate::agent::config::FastModeSupport;
        use crate::hub::AgentStep;

        let dir = std::env::temp_dir().join(format!("codync-codebuddy-fast-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let hub = Hub::new(store, "fast-mode-test".into(), Identity::load_or_create(&dir).unwrap(), "test".into(), 0);
        let mut cfg: BotConfig = serde_json::from_value(json!({
            "id":"source", "name":"Reviewer", "backend":"codebuddy", "cwd":dir,
            "model":"supported", "fastMode":true
        }))
        .unwrap();
        hub.store.save_bot(&cfg).unwrap();
        // 即使旧记录标记为提供快速模式，仍需要当前会话确认。
        hub.store.kv_set("fast-mode.source", "offered").unwrap();
        hub.spawn_bot(cfg.clone());
        let pending = hub.bot_value_for_test(&cfg.id);
        assert_eq!(pending["fastModeSupport"], "unknown");
        assert!(pending.get("fastModeAvailable").is_none());

        // 模拟实际会话确认支持，并确保切换模型后该确认失效。
        hub.set_runtime(&cfg.id, |rt| {
            rt.fast_mode = FastModeSupport::Offered;
            rt.codebuddy_fast_scope = Some((cfg.cwd.clone(), cfg.model.clone(), None));
        });
        assert_eq!(hub.bot_value_for_test(&cfg.id)["fastModeAvailable"], true);
        cfg.model = Some("unsupported".into());
        hub.store.save_bot(&cfg).unwrap();
        let changed = hub.bot_value_for_test(&cfg.id);
        assert!(changed.get("fastModeAvailable").is_none());
        assert_eq!(changed["fastMode"], true);

        // 主 Agent 是 CodeBuddy 时，聊天仍可使用实际运行的 Codex 所提供的快速模式。
        let codex = BotConfig { backend: "codex".into(), ..cfg.clone() };
        hub.set_runtime(&cfg.id, |rt| {
            rt.agent_step = Some(AgentStep::new(&codex, 1, None));
            rt.fast_mode = FastModeSupport::Offered;
        });
        let fallback = hub.bot_value_for_test(&cfg.id);
        assert_eq!(fallback["fastModeSupport"], "offered");
        assert!(fallback.get("fastModeAvailable").is_none());

        // 反向回退时，应公开 CodeBuddy 实际会话确认的不支持结果。
        hub.store.save_bot(&codex).unwrap();
        hub.set_runtime(&cfg.id, |rt| {
            rt.agent_step = Some(AgentStep::new(&cfg, 1, None));
            rt.fast_mode = FastModeSupport::Unsupported;
            rt.codebuddy_fast_scope = Some((cfg.cwd.clone(), cfg.model.clone(), None));
        });
        let fallback = hub.bot_value_for_test(&cfg.id);
        assert_eq!(fallback["fastModeSupport"], "unsupported");
        assert_eq!(fallback["fastModeAvailable"], false);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 副本沿用显式项目和 Agent 配置，源会话、历史和隐藏身份都不随之转移。
    #[tokio::test]
    async fn duplication_copies_project_config_but_leaves_the_original_session_and_history() {
        let dir = std::env::temp_dir().join(format!("codync-bot-copy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let hub = Hub::new(store, "duplicate-test".into(), Identity::load_or_create(&dir).unwrap(), "test".into(), 0);
        let cfg: BotConfig = serde_json::from_value(json!({
            "id":"source", "name":"Reviewer", "description":"Review diffs",
            "backend":"custom", "command":"test-acp", "cwd":dir,
            "model":"new", "modelOptions":{"effort":"high"}, "fastMode":true,
            "permission":"auto", "section":"Project", "createdBy":"creator", "hidden":true,
            "sharedMemory":true, "harnessMemory":true
        }))
        .unwrap();
        hub.store.save_bot(&cfg).unwrap();
        hub.store.set_session(&cfg.id, Some("source-session")).unwrap();
        hub.store.insert_entry(&Lane::main(&cfg.id), EntryKind::User, 1, &json!({"text":"source message"})).unwrap();

        let copy = hub.duplicate_bot(&cfg.id).unwrap();
        let id = copy["id"].as_str().unwrap();
        assert_ne!(id, cfg.id);
        let row = hub.store.bot(id).unwrap().unwrap();
        assert_eq!(row.config.cwd, cfg.cwd);
        assert_eq!(row.config.name, "Reviewer (copy)");
        let second = hub.duplicate_bot(&cfg.id).unwrap();
        assert_ne!(second["id"], copy["id"]);
        assert_eq!(second["name"], "Reviewer (copy 2)");
        hub.update_bot(&json!({"id":second["id"],"name":"reviewer (copy 2)"})).unwrap();
        let third = hub.duplicate_bot(&cfg.id).unwrap();
        assert_eq!(third["name"], "Reviewer (copy 3)");
        assert_eq!(row.config.description, cfg.description);
        assert_eq!(row.config.model, cfg.model);
        assert_eq!(row.config.model_options, cfg.model_options);
        assert_eq!(row.config.command, cfg.command);
        assert_eq!(row.config.section, cfg.section);
        assert!(!row.config.hidden && !row.config.lead && row.config.created_by.is_none());
        assert_eq!(row.config.shared_memory, Some(false));
        assert!(!row.config.harness_memory);
        assert!(row.session_id.is_none());
        assert!(hub.store.history(id, i64::MAX, 10).unwrap().is_empty());
        assert_eq!(hub.store.bot(&cfg.id).unwrap().unwrap().session_id.as_deref(), Some("source-session"));
        assert_eq!(hub.store.history(&cfg.id, i64::MAX, 10).unwrap().len(), 1);

        let group: BotConfig = serde_json::from_value(json!({"id":"group","name":"Group","kind":"group"})).unwrap();
        hub.store.save_bot(&group).unwrap();
        assert!(hub.duplicate_bot(&group.id).is_err());
        hub.delete_bot(&cfg.id).unwrap();
        assert!(hub.duplicate_bot(&cfg.id).is_err());
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
