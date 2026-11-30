//! Bot snapshots shared by full, incremental and live synchronization.

use super::Hub;
use crate::LockExt;
use crate::agent::config::FastModeSupport;
use crate::store::BotRow;
use anyhow::Result;
use serde_json::{Value, json};

impl Hub {
    /// 输出持久配置和当前运行态，保存故障及待切换状态也纳入快照。
    pub fn bot_json(&self, row: &BotRow) -> Value {
        let cfg = &row.config;
        let mut v = serde_json::to_value(cfg).expect("BotConfig is plain data and always serializes");
        v["managedWorkspace"] = crate::agent::workspace::is_managed(cfg).into();
        // Null where there is no switch to show.
        v["harnessMemory"] =
            (!cfg.is_group() && crate::agent::own_memory::switchable(cfg)).then_some(cfg.harness_memory).into();
        if !cfg.is_group() {
            v["taskRoleCopyable"] = cfg.task_role_copyable().into();
            v["harnessMemoryShared"] = crate::agent::own_memory::shared(cfg).into();
            // 预览继承整条回退链，任一后端存在全局记忆都应提示。
            v["stageMemoryShared"] = (0..crate::agent::fallback::steps(cfg))
                .any(|step| crate::agent::own_memory::shared(&crate::agent::fallback::effective(cfg, step)))
                .into();
            v["sharedMemory"] = crate::chat::memory::shared(cfg).into();
            v["memoryRev"] = self.store.memory_rev().into();
            v["devServers"] = self.dev_servers.wire(&cfg.id);
        }
        let rt = if cfg.is_group() {
            if !row.deleted {
                match self.store.group_delivery_controls(&cfg.id) {
                    Ok(controls) => v["deliveryControls"] = json!(controls),
                    Err(error) => tracing::warn!(%error, "could not read group delivery controls"),
                }
            }
            // A group has no agent: Fast mode belongs to its members.
            crate::hub::Runtime { fast_mode: FastModeSupport::default(), ..self.group_runtime(cfg) }
        } else {
            self.runtime.locked().get(&cfg.id).cloned().unwrap_or_default()
        };
        let last = self.store.last_message(&cfg.id);
        v["rev"] = row.rev.into();
        v["deleted"] = row.deleted.into();
        v["status"] = json!(rt.status);
        v["activity"] = rt.activity.into();
        v["startedAt"] = rt.started_at.into();
        v["storageError"] = rt.storage_error.into();
        v["pendingNewSession"] = rt.pending_new_session.into();
        v["workingChat"] = rt.lane.as_ref().map(|l| l.chat.clone()).into();
        // 聊天使用当前步骤的能力，模型和启动命令应取自同一步骤。
        let (agent, model, command) = rt.agent_step.as_ref().map_or(
            (cfg.backend.as_str(), cfg.model.as_deref(), cfg.command.as_deref()),
            |step| {
                let command = cfg
                    .fallbacks
                    .iter()
                    .find(|fallback| fallback.backend == step.agent)
                    .and_then(|fallback| fallback.command.as_deref());
                (step.agent.as_str(), step.model.as_deref(), command)
            },
        );
        let fast = if agent == "codebuddy" {
            let confirmed = rt.codebuddy_fast_scope.as_ref().is_some_and(|(cwd, selected, launch)| {
                cwd == &cfg.cwd && selected.as_deref() == model && launch.as_deref() == command
            });
            if confirmed {
                v["fastModeAvailable"] =
                    matches!(rt.fast_mode, FastModeSupport::Offered | FastModeSupport::Refused(_)).into();
                &rt.fast_mode
            } else {
                &FastModeSupport::Unknown
            }
        } else {
            &rt.fast_mode
        };
        v["fastModeSupport"] = fast.as_str().into();
        if !cfg.is_group() {
            v["mainSessionRevision"] = rt.main_session_revision.into();
            v["guidingDeliveryId"] = rt.guiding_delivery_id.into();
            v["agentStep"] = json!(rt.agent_step);
            v["resting"] = json!(crate::agent::fallback::resting(&self.store, cfg, crate::store::now_ms()));
        }
        v["fastModeIssue"] = fast.issue().into();
        v["unread"] = self.store.unread(&cfg.id, row.read_rev).into();
        let preview = last.as_ref().map(|l| match &l.author {
            // A group names who spoke.
            Some(author) if cfg.is_group() => format!("{}: {}", self.bot_name(author), l.text),
            Some(_) => l.text.clone(),
            None => format!("You: {}", l.text),
        });
        v["lastMessage"] = preview.map(|p| crate::agent::acp::truncate(&p, 280)).into();
        v["lastAt"] = last.map_or(cfg.created_at, |l| l.at).into();
        v
    }

    /// Full refreshes retain cached client state, so they need deletion records too.
    pub fn bots_json(&self, since: i64) -> Result<Vec<Value>> {
        Ok(self.store.bots()?.iter().filter(|b| b.rev > since).map(|b| self.bot_json(b)).collect())
    }
}
