//! 处理正常发送与停止后重发的请求，聊天入库和执行仍由统一消息入口负责。

use super::{Caller, str_arg};
use crate::chat::{mentions, messages, uploads, workspace_files};
use crate::hub::Hub;
use crate::store::BotConfig;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::sync::Arc;

/// 接受日常消息，先校验引用和提及，最后提交到常规聊天队列。
pub(super) async fn send(hub: &Arc<Hub>, caller: &Caller, b: &Value) -> Result<Value> {
    let bot = str_arg(b, "botId")?;
    let raw_text = b["text"].as_str().unwrap_or_default();
    let text = raw_text.trim();
    let uploads: Vec<&str> = b["attachments"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if text.is_empty() && uploads.is_empty() {
        bail!("empty message");
    }
    let nonce = b["clientNonce"].as_str().unwrap_or_default();
    if !nonce.is_empty()
        && let Some(e) = hub.store.find_by_nonce(bot, nonce)
    {
        return Ok(json!({"entry": e}));
    }
    let row = hub.store.bot(bot)?.filter(|r| !r.deleted).context("unknown bot")?;
    // 在原始请求上校验 UTF-16 范围，host 裁剪正文时同步移动绑定。
    let supplied: Vec<mentions::Mention> =
        b.get("mentions").cloned().map(serde_json::from_value).transpose()?.unwrap_or_default();
    let mentions = mentions::checked(raw_text, &supplied, &row.config.members).inspect_err(|_| {
        // 只上报失败分类，不记录正文、成员ID或名称。
        crate::analytics::capture(
            hub,
            crate::analytics::Event::GroupMentionRejected,
            json!({"category":"invalid_binding"}).as_object().cloned().unwrap_or_default(),
        );
    })?;
    // `replyTo`: the message of this chat it answers (`chat::replies`).
    let reply = match b["replyTo"].as_str().filter(|id| !id.is_empty()) {
        Some(id) => Some(crate::chat::replies::quote(&hub.store, bot, id)?),
        None => None,
    };
    let attachments = attachments(&row.config, uploads)?;
    let mut data = json!({"text":text,"clientNonce":nonce,"attachments":attachments,"mentions":mentions});
    if let Some(paths) = workspace_paths(hub, &row.config, text, mentions).await? {
        // 磁盘核验会让出线程；同 nonce 的并发重试可能已完成入库。
        if !nonce.is_empty()
            && let Some(entry) = hub.store.find_by_nonce(bot, nonce)
        {
            return Ok(json!({"entry": entry}));
        }
        data["workspaceFilePaths"] = paths;
    }
    // What the user pasted rather than typed: memory never takes it as the user's own words.
    let pasted: Vec<&str> = b["pasted"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty() && text.contains(p))
        .collect();
    if !pasted.is_empty() {
        data["pasted"] = json!(pasted);
    }
    if let Some(reply) = reply {
        data["replyTo"] = reply;
    }
    // Said on a voice call (on-device or speech to text): the apps show it in the call's conversation.
    if let Some(call) = b["call"].as_str() {
        data["call"] = crate::chat::calls::checked(call)?.into();
        crate::chat::calls::heard(hub, bot, call, caller.device_key())?;
    }
    // 仅当前本机用户提交的独立文字可以命中登记别名；回复、语音、粘贴和引用沿用普通聊天。
    if matches!(caller, Caller::Local)
        && row.config.is_group()
        && data["attachments"].as_array().is_some_and(Vec::is_empty)
        && b["mentions"].as_array().is_none_or(Vec::is_empty)
        && b["replyTo"].is_null()
        && b["call"].is_null()
        && pasted.is_empty()
        && let Some(entry) = crate::local_tasks::try_alias(hub, &row.config, text, nonce).await?
    {
        return Ok(json!({"entry":entry}));
    }
    Ok(json!({"entry": messages::post(hub, &row.config, data)?}))
}

/// 停止后重发只接收编辑后的文本；附件和引用始终从同一条原消息读取。
pub(super) async fn resend(hub: &Arc<Hub>, b: &Value) -> Result<Value> {
    let result = resend_request(hub, b).await;
    let (outcome, category) = match &result {
        Ok(_) => ("sent", "accepted"),
        Err(error) if error.downcast_ref::<crate::store::StoppedMessageUnavailable>().is_some() => {
            ("failed", "source_unavailable")
        }
        Err(_) => ("failed", "submission_failed"),
    };
    // 只记录功能使用和结果，不记录聊天、消息、接收人或正文。
    crate::analytics::capture(
        hub,
        crate::analytics::Event::StoppedMessageResent,
        serde_json::Map::from_iter([("outcome".into(), json!(outcome)), ("category".into(), json!(category))]),
    );
    result
}

/// 同一提交重试时返回已入库的新消息；新提交必须仍有可重发的来源。
async fn resend_request(hub: &Arc<Hub>, b: &Value) -> Result<Value> {
    let chat = str_arg(b, "botId")?;
    let source_id = str_arg(b, "entryId")?;
    let nonce = str_arg(b, "clientNonce")?;
    ensure!(!nonce.is_empty() && nonce.len() <= 128, "Invalid submission ID.");
    let text = b["text"].as_str().context("Message text is required.")?.trim();
    let (original, replay) = hub.store.stopped_message_for_resend(chat, source_id, nonce)?;
    if replay {
        return Ok(json!({"entry": original}));
    }
    let cfg = hub.store.bot(chat)?.filter(|row| !row.deleted).context("unknown bot")?.config;
    let attachments = attachments(
        &cfg,
        original.data["attachments"].as_array().into_iter().flatten().filter_map(|file| file["id"].as_str()),
    )?;
    ensure!(!text.is_empty() || !attachments.is_empty(), "empty message");

    let old_text = original.data["text"].as_str().unwrap_or_default();
    let supplied = ["mentions", "workspaceFileReferences"]
        .iter()
        .filter_map(|key| original.data.get(key).filter(|value| !value.is_null()))
        // 合并旧消息上按客户端兼容性拆开的两类绑定。
        .map(|value| serde_json::from_value::<Vec<mentions::Mention>>(value.clone()))
        .collect::<Result<Vec<_>, _>>()?;
    let bindings = supplied.into_iter().flatten().collect::<Vec<_>>();
    let members = if cfg.is_group() && bindings.iter().any(|binding| binding.bot_id.is_some()) {
        crate::chat::group::member_configs(&hub.store, &cfg)?
    } else {
        Vec::new()
    };
    let mentions = mentions::checked(text, &mentions::after_edit(old_text, text, bindings, &members), &cfg.members)?;
    let mut data = json!({
        "text":text, "clientNonce":nonce, "attachments":attachments, "mentions":mentions, "resendsEntryId":source_id
    });
    for key in ["replyTo", "pasted"] {
        if let Some(value) = original.data.get(key) {
            data[key] = value.clone();
        }
    }
    if let Some(paths) = workspace_paths(hub, &cfg, text, mentions).await? {
        data["workspaceFilePaths"] = paths;
    }
    // 直接进入普通消息路由；编辑文本不会隐式启动同名的本机登记程序。
    Ok(json!({"entry":messages::post(hub, &cfg, data)?}))
}

/// 按 Host 上传记录重新校验同一聊天的附件，无须客户端重新上传。
fn attachments<'a>(cfg: &BotConfig, ids: impl IntoIterator<Item = &'a str>) -> Result<Vec<Value>> {
    let root = uploads::root(cfg);
    ids.into_iter()
        // 附件文件已失效时整条请求失败，保留用户的编辑内容。
        .map(|id| uploads::resolve(&root, id).map(|(_, metadata)| metadata))
        .collect()
}

/// 仅存在文件提及时访问磁盘，并在线程池内核验文本和引用。
async fn workspace_paths(
    hub: &Hub,
    cfg: &BotConfig,
    text: &str,
    mentions: Vec<mentions::Mention>,
) -> Result<Option<Value>> {
    if !mentions.iter().any(|mention| mention.workspace_file.is_some()) {
        return Ok(None);
    }
    let sources = workspace_files::sources(&hub.store, cfg)?;
    let text = text.to_owned();
    // 核验通过前不提交消息，客户端提供的路径不会直接进入提示。
    let paths = tokio::task::spawn_blocking(move || workspace_files::resolve(&sources, &text, &mentions)).await??;
    Ok(Some(json!(paths)))
}
