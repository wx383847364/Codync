//! The agent process: which commands start it, the ACP handshake, the bot's model, and how its instructions are
//! attached to a session request.

use super::{Adapter, Conn, SessionCaps};
use crate::agent::acp::{self, Acp};
use crate::agent::registry::{Candidate, Cmd};
use crate::store::BotConfig;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

/// ACP's `systemPrompt`: the bot's instructions added to the agent's own.
pub(crate) fn system_prompt(system: &str) -> Value {
    json!({"mode": "append", "content": [{"type": "text", "text": system}]})
}

/// Claude's `_meta`: the bot's instructions appended to Claude Code's own system prompt, and its options. The
/// per-session parts of Claude Code's prompt (working directory, git status) move to the first message, so a
/// bot's chat, groups and routines share one cached system prompt.
pub(super) fn claude_meta(cfg: &BotConfig, system: &str) -> Value {
    json!({"systemPrompt": {"append": system, "excludeDynamicSections": true}, "claudeCode": claude_options(cfg)})
}

/// Claude Code's own memory and its auto-dream stay off, so Codync's is the bot's one memory, unless the user kept
/// them on; then Claude Code sets both itself ([design](../../../../docs/design/bot-memory.md#claude-codes-own-memory)).
/// Claude's thinking shows as summaries, which the working steps a chat unfolds show: an SDK session otherwise
/// leaves its text out. Whether Claude thinks stays the user's Claude Code setting.
fn claude_options(cfg: &BotConfig) -> Value {
    // The bot's replies, memory and team management are Codync's own tools, which follow the bot's permission inside
    // Codync: the user's Claude Code auto-mode classifier mustn't refuse them (it blocked a reply naming the user's
    // daughter), and a team change asks on Codync's own card.
    let mut settings = json!({"permissions": {"allow": ["mcp__chat", "mcp__memory", "mcp__manage"]}});
    if !crate::agent::own_memory::kept(cfg) {
        settings["autoMemoryEnabled"] = false.into();
        settings["autoDreamEnabled"] = false.into();
    }
    json!({"options": {"settings": settings, "extraArgs": {"thinking-display": "summarized"}}})
}

/// Ways to start the bot's agent over ACP, best first: its own command, else its backend's.
pub(crate) fn launch_commands(cfg: &BotConfig) -> Result<Vec<Candidate>> {
    Ok(match cfg.command.as_deref().map(str::trim) {
        Some(c) if !c.is_empty() => vec![Candidate::Ready(Cmd { program: c.to_owned(), args: String::new() })],
        _ => crate::agent::backends::launch_candidates(&cfg.backend)?,
    })
}

/// 切换模型并应用配置，只有会话报告或成功确认的选择用于本地用量归属。
pub(crate) async fn select_model(acp: &Acp, res: &Value, sid: &str, cfg: &BotConfig) -> Result<Value> {
    let selected = cfg.model.as_deref().filter(|m| !m.is_empty());
    let (model, options) = model_choice(res, selected.unwrap_or("Default"), &cfg.model_options);
    let set = |id: &str, value: &str| {
        acp.request("session/set_config_option", json!({"sessionId": sid, "configId": id, "value": value}))
    };
    let mut current = res.clone();
    let mut confirmed = reported_model(res).map(str::to_owned);
    let mut reasoning = reported_reasoning(res).map(str::to_owned);
    if selected.is_some() {
        if let Some(config_id) = crate::agent::auth::model_config(res).and_then(|c| c["id"].as_str()) {
            let answer = set(config_id, model).await.map_err(|e| model_error(model, &e))?;
            let resolved = reported_model(&answer).unwrap_or(model);
            if confirmed.as_deref() != Some(resolved) || answer["configOptions"].is_array() {
                reasoning = reported_reasoning(&answer).map(str::to_owned);
            }
            confirmed = Some(resolved.to_owned());
            if answer["configOptions"].is_array() {
                current = answer;
            }
        } else {
            let answer = acp
                .request("session/set_model", json!({"sessionId": sid, "modelId": model}))
                .await
                .map_err(|e| model_error(model, &e))?;
            let resolved = reported_model(&answer).unwrap_or(model);
            if confirmed.as_deref() != Some(resolved) || answer["configOptions"].is_array() {
                reasoning = reported_reasoning(&answer).map(str::to_owned);
            }
            confirmed = Some(resolved.to_owned());
        }
    }
    for (id, value) in options {
        let answer = set(id, value).await.map_err(|e| model_error(&format!("{model} with {id}={value}"), &e))?;
        // 优先采纳执行器返回的有效值；空响应只确认本次成功设置的推理选项。
        let effort_option = [&current, res]
            .into_iter()
            .any(|listing| crate::agent::auth::reasoning_config(listing).is_some_and(|option| option["id"] == id))
            || crate::agent::auth::reasoning_id(id);
        let from_answer = reported_reasoning(&answer);
        if let Some(model) = reported_model(&answer) {
            if confirmed.as_deref() != Some(model) {
                reasoning = None;
            }
            confirmed = Some(model.to_owned());
        }
        if from_answer.is_some() || answer["configOptions"].is_array() {
            reasoning = from_answer.map(str::to_owned);
        } else if effort_option {
            reasoning = Some(value.to_owned());
        }
        if answer["configOptions"].is_array() {
            current = answer;
        }
    }
    // The older `modes` field comes only with the session (`agent::modes`).
    if current.get("modes").is_none()
        && let Some(modes) = res.get("modes")
    {
        current["modes"] = modes.clone();
    }
    if let Some(model) = confirmed {
        let name =
            crate::agent::auth::model_name(&current, &model).or_else(|| crate::agent::auth::model_name(res, &model));
        current["_codyncSelectedModel"] = model.into();
        current["_codyncSelectedModelName"] = json!(name);
    }
    current["_codyncSelectedReasoning"] = json!(reasoning);
    Ok(current)
}

/// 使用会话返回的当前模型字段，缺省时不拿配置列表或显示名代替。
pub(super) fn reported_model(options: &Value) -> Option<&str> {
    crate::agent::auth::model_config(options)
        .and_then(|item| item["currentValue"].as_str())
        .or_else(|| options["models"]["currentModelId"].as_str())
        .filter(|model| !model.is_empty())
}

/// 读取实际推理档位，空值和默认占位由调用处保持未知。
pub(super) fn reported_reasoning(options: &Value) -> Option<&str> {
    crate::agent::auth::reasoning_config(options)?["currentValue"].as_str()
}

/// The model to select and the options to set on it: the model id's variant, then the bot's own. How the agent
/// approves tools is the bot's Approvals, never a model option (`opus[mode=acceptEdits]`).
fn model_choice<'a>(
    res: &Value,
    model: &'a str,
    own: &'a BTreeMap<String, String>,
) -> (&'a str, Vec<(&'a str, &'a str)>) {
    let (model, mut options) = split_variant(res, model);
    options.extend(own.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let mode = res["configOptions"].as_array().into_iter().flatten().find(|o| o["category"] == "mode");
    options.retain(|(id, _)| mode.is_none_or(|m| m["id"] != *id));
    (model, options)
}

fn model_error(model: &str, e: &anyhow::Error) -> anyhow::Error {
    tracing::warn!(model, error = format!("{e:#}"), "couldn't set model");
    acp::Failure::error(acp::FailureKind::NoModel, format!("Couldn't select model {model}: {e:#}"))
}

/// Cursor names a model variant `grok-4.7[reasoning_effort=high,fast=true]`. When the agent
/// lists plain models instead, the bracket becomes options of the plain model.
fn split_variant<'a>(res: &Value, model: &'a str) -> (&'a str, Vec<(&'a str, &'a str)>) {
    let listed = |id: &str| crate::agent::auth::model_ids(res).iter().any(|m| m == id);
    if let Some((name, params)) = variant_options(model)
        && !listed(model)
        && listed(name)
    {
        return (name, params);
    }
    (model, Vec::new())
}

/// 解析模型 ID 明示的键值参数；无键值的标记保持原样。
fn variant_options(model: &str) -> Option<(&str, Vec<(&str, &str)>)> {
    let (name, params) = model.strip_suffix(']')?.split_once('[')?;
    let params = params.split(',').filter(|p| !p.is_empty()).map(|p| p.split_once('=')).collect::<Option<Vec<_>>>()?;
    Some((name, params))
}

/// 仅在没有独立推理选项时读取已确认变体 ID 的推理档。
pub(super) fn variant_reasoning(model: &str) -> Option<&str> {
    variant_options(model)?.1.into_iter().find(|(id, _)| crate::agent::auth::reasoning_id(id)).map(|(_, value)| value)
}

/// Spawns an ACP agent and completes the `initialize` handshake.
/// 子进程真正启动后通知调用方，再等待可能失败的 ACP 握手。
pub(crate) async fn start_agent(
    command: &str,
    cwd: &str,
    env: &[(String, String)],
    budget: Duration,
    spawned: impl FnOnce(),
) -> Result<Conn> {
    let (acp, rx) = Acp::spawn(command, cwd, env)?;
    spawned();
    let init = tokio::time::timeout(
        budget,
        acp.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                // `session.compaction`: tell us when the agent summarizes its context.
                // `parameterizedModelPicker`: Cursor lists plain models with their options
                // (effort, fast…) instead of one fixed variant each; model discovery asks the same.
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false,
                    "session": {"compaction": {}},
                    "_meta": {"parameterizedModelPicker": true,
                        "jetbrains":{"air":{"version":1,"capabilities":["sessionIndex"]}}},
                },
                "clientInfo": {"name": "codync", "title": "Codync", "version": env!("CARGO_PKG_VERSION")},
            }),
        ),
    )
    .await;
    let init = match init {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            acp.kill().await;
            return Err(e);
        }
        Err(_) => {
            acp.kill().await;
            let message = format!("the agent didn't answer the ACP handshake within {}s", budget.as_secs());
            return Err(acp::Failure::error(acp::FailureKind::Timeout, message));
        }
    };
    let reopen = if init["agentCapabilities"]["loadSession"].as_bool().unwrap_or(false) {
        Some("session/load")
    } else {
        init["agentCapabilities"]["sessionCapabilities"]["resume"].is_object().then_some("session/resume")
    };
    let session_index = init["_meta"]["jetbrains"]["air"]["capabilities"]
        .as_array()
        .is_some_and(|capabilities| capabilities.iter().any(|item| item == "sessionArchive"));
    let sessions = SessionCaps {
        reopen,
        close: init["agentCapabilities"]["sessionCapabilities"]["close"].is_object(),
        archive: if init["agentCapabilities"]["sessionCapabilities"]["archive"].is_object() {
            Some("session/archive")
        } else {
            session_index.then_some("_session/archive")
        },
        delete: init["agentCapabilities"]["sessionCapabilities"]["delete"].is_object()
            || (session_index && adapter(&init) == Adapter::Codex),
        system_prompt: init["agentCapabilities"]["sessionCapabilities"]["systemPrompt"].is_object(),
        additional_directories: init["agentCapabilities"]["sessionCapabilities"]["additionalDirectories"].is_object(),
        // Claude's, Codex's and omp's adapters say so in the top-level `_meta`.
        steering: init["_meta"]["steering"]["supported"] == true,
    };
    // 工具桥归属由发起会话的调用方设置；普通连接没有独立群身份。
    Ok(Conn {
        acp,
        rx,
        sessions,
        adapter: adapter(&init),
        backend: String::new(),
        tool_group: None,
        loaded: HashMap::new(),
        session_slots: HashMap::new(),
        confirmed_models: HashMap::new(),
        #[cfg(target_os = "macos")]
        verified_mcp_images: false,
        started: Instant::now(),
        opened_sessions: HashMap::new(),
        group_material: HashMap::new(),
        opening: false,
        fast_options: HashMap::new(),
        modes: HashMap::new(),
        mode_set: HashSet::new(),
        reports_compaction: false,
        usage: HashMap::new(),
        renamed: HashMap::new(),
    })
}

fn adapter(init: &Value) -> Adapter {
    if init["agentCapabilities"]["_meta"]["claudeCode"].is_object() {
        Adapter::Claude
    } else if init["agentInfo"]["name"].as_str().is_some_and(|name| name.ends_with("codex-acp")) {
        Adapter::Codex
    } else {
        Adapter::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_ids_become_options_only_when_the_agent_lists_plain_models() {
        let plain = json!({"configOptions": [{"id": "model", "category": "model", "type": "select",
            "options": [{"value": "grok-4.7"}]}]});
        let variant = "grok-4.7[context=256k,reasoning_effort=medium,fast=false]";
        assert_eq!(
            split_variant(&plain, variant),
            ("grok-4.7", vec![("context", "256k"), ("reasoning_effort", "medium"), ("fast", "false")])
        );
        assert_eq!(split_variant(&plain, "grok-4.7"), ("grok-4.7", vec![]));
        let variants = json!({"configOptions": [{"id": "model", "category": "model", "type": "select",
            "options": [{"value": variant}]}]});
        assert_eq!(split_variant(&variants, variant), (variant, vec![]));
        assert_eq!(variant_reasoning(variant), Some("medium"));
        assert_eq!(variant_reasoning("opus[1m]"), None);
        assert_eq!(split_variant(&plain, "other[x=1]"), ("other[x=1]", vec![]));
        // Claude's `opus[1m]` is a model id of its own, not a variant.
        assert_eq!(split_variant(&json!({"models": {"availableModels": [{"modelId": "opus"}]}}), "opus[1m]").1, vec![]);
        // Cursor's Auto: `default[]` with variants, `default` without.
        let auto = json!({"models": {"availableModels": [{"modelId": "default"}]}});
        assert_eq!(split_variant(&auto, "default[]"), ("default", vec![]));
    }

    #[test]
    fn no_model_option_sets_how_the_agent_approves_tools() {
        let res = json!({"configOptions": [
            {"id": "model", "category": "model", "type": "select", "options": [{"value": "opus"}]},
            {"id": "mode", "category": "mode", "type": "select", "options": [{"value": "default"}, {"value": "auto"}]},
        ]});
        let own = [("mode", "auto"), ("effort", "high")].map(|(k, v)| (k.to_owned(), v.to_owned())).into();
        assert_eq!(model_choice(&res, "opus[mode=acceptEdits]", &own), ("opus", vec![("effort", "high")]));
    }

    #[test]
    fn claude_codes_memory_is_off_in_any_folder_unless_the_user_kept_it() {
        let bot = |kept: Value| -> BotConfig {
            serde_json::from_value(
                json!({"id": "a", "name": "B", "backend": "claude", "cwd": "/work/app", "harnessMemory": kept}),
            )
            .unwrap()
        };
        let settings = |cfg: &BotConfig| claude_options(cfg)["options"]["settings"].clone();
        // `null`: a client sending back a bot that had no switch.
        for off in [json!(false), Value::Null] {
            let off = settings(&bot(off));
            assert_eq!(off["autoMemoryEnabled"], false, "a project folder too");
            assert_eq!(off["autoDreamEnabled"], false);
        }
        let kept = settings(&bot(json!(true)));
        assert!(
            kept.get("autoMemoryEnabled").is_none() && kept.get("autoDreamEnabled").is_none(),
            "Claude Code decides"
        );
    }

    #[test]
    fn claude_streams_thinking_summaries() {
        let cfg: BotConfig =
            serde_json::from_value(json!({"id": "a", "name": "B", "backend": "claude", "cwd": "/work/app"})).unwrap();
        let options = &claude_options(&cfg)["options"];
        assert_eq!(options["extraArgs"]["thinking-display"], "summarized");
        assert!(options.get("thinking").is_none(), "whether Claude thinks stays Claude Code's");
    }
}
