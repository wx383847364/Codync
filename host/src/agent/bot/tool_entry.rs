//! Tool-call entries: ACP content folded into output and diffs, the working line a call shows,
//! and which calls are the bot's own bookkeeping.

use super::codex_names::{Renamed, name_of};
use crate::agent::acp;
use crate::chat::{files as shared, memory::files};
use crate::store::BotConfig;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const TOOL_PREVIEW_BYTES: usize = 6_000;
// 手机可一次接收最多 500 行聊天历史，按编码大小留出条目和响应开销。
const DEEPSEEK_INLINE_BYTES: usize = 24 * 1024;

/// 把 ACP 工具文本和补丁映射到现有预览字段。
pub(super) fn merge_tool_content(data: &mut Value, content: &Value) {
    let Some(items) = content.as_array() else { return };
    let mut out = String::new();
    let mut diffs = vec![];
    for item in items {
        match item["type"].as_str() {
            Some("diff") => {
                let path = item["path"].as_str().unwrap_or_default();
                let old = item["oldText"].as_str().unwrap_or_default();
                let new = item["newText"].as_str().unwrap_or_default();
                diffs.push(diff_summary(path, old, new));
            }
            Some("terminal") => {}
            _ => {
                let t = acp::content_text(item);
                if !t.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&t);
                }
            }
        }
    }
    if !out.is_empty() {
        data["output"] =
            if out.len() <= TOOL_PREVIEW_BYTES { out } else { acp::truncate(&out, TOOL_PREVIEW_BYTES) }.into();
    }
    if !diffs.is_empty() {
        data["diffs"] = diffs.into();
    }
}

/// 记录 ACP 工具预览；`DeepSeek` 的复杂结果另存聊天文件，避免改写原始内容。
pub(super) async fn record_tool_content(
    backend: &str,
    chat: &str,
    data: &mut Value,
    update: &Value,
) -> Option<shared::Snapshot> {
    let content = &update["content"];
    let raw = &update["rawOutput"];
    if backend != "dsh" {
        merge_tool_content(data, content);
        // 两种 Buddy CLI 的命令结果可能只有纯文本 rawOutput；已有标准内容时优先保留。
        if matches!(backend, "codebuddy" | "workbuddy")
            && data["toolKind"] == "execute"
            && matches!(update["status"].as_str(), Some("completed" | "failed"))
            && content.as_array().is_none_or(Vec::is_empty)
            && raw["type"] == "text"
            && let Some(text) = raw["text"].as_str().filter(|text| !text.is_empty())
        {
            data["output"] = acp::truncate(text, TOOL_PREVIEW_BYTES).into();
        }
        return None;
    }
    let items = content.as_array().map_or(&[][..], Vec::as_slice);
    // 官方 ACP 的普通工具结果只有一个包装后的 text；保留原换行与尾部空格。
    if let [item] = items
        && raw.is_null()
        && item["type"] == "content"
        && item["content"]["type"] == "text"
        && let Some(text) = item["content"]["text"].as_str()
        && text.len() <= DEEPSEEK_INLINE_BYTES
        && serde_json::to_vec(text).is_ok_and(|encoded| encoded.len() <= DEEPSEEK_INLINE_BYTES)
    {
        data["output"] = text.into();
        return None;
    }
    if items.is_empty() && raw.is_null() {
        return None;
    }
    merge_tool_content(data, content);
    if let Some(text) = data["output"].as_str()
        && serde_json::to_vec(text).is_ok_and(|encoded| encoded.len() > DEEPSEEK_INLINE_BYTES)
    {
        // 控制字符转义最多占 6 字节，原始返回已经进入下方的完整快照。
        data["output"] = acp::truncate(text, (DEEPSEEK_INLINE_BYTES - 8) / 6).into();
    }
    let mut original = json!({"content":content});
    if !raw.is_null() {
        original["rawOutput"] = raw.clone();
    }
    save_deepseek_output(chat, "DeepSeek tool result.json", original, data).await
}

/// 原始结构写在现有的分片下载文件中，避免把图片 Base64 放进聊天同步帧。
pub(super) async fn save_deepseek_output(
    chat: &str,
    name: &'static str,
    original: Value,
    data: &mut Value,
) -> Option<shared::Snapshot> {
    let root = shared::root(chat);
    // 序列化、写入和校验离开异步执行线程，记录事务成功后才提交快照。
    let saved =
        tokio::task::spawn_blocking(move || shared::snapshot_bytes(&root, name, &serde_json::to_vec(&original)?)).await;
    match saved {
        Ok(Ok(saved)) => {
            if !data["files"].is_array() {
                data["files"] = json!([]);
            }
            data["files"].as_array_mut()?.push(json!(saved.meta));
            Some(saved)
        }
        Ok(Err(error)) => {
            tracing::error!(%error, chat, "couldn't save the original DeepSeek output");
            None
        }
        Err(error) => {
            tracing::error!(%error, chat, "DeepSeek output save did not complete");
            None
        }
    }
}

/// Changed-region summary: trims the common prefix/suffix and reports the middle.
fn diff_summary(path: &str, old: &str, new: &str) -> Value {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..].iter().rev().zip(b[prefix..].iter().rev()).take_while(|(x, y)| x == y).count();
    let removed = &a[prefix..a.len() - suffix];
    let added = &b[prefix..b.len() - suffix];
    let mut unified = String::new();
    for (sign, lines) in [('-', removed), ('+', added)] {
        for l in lines {
            unified.push(sign);
            unified.push_str(l);
            unified.push('\n');
        }
    }
    json!({
        "path": path,
        "added": added.len(),
        "removed": removed.len(),
        "isNew": old.is_empty(),
        "startLine": prefix + 1,
        "patch": acp::truncate(&unified, TOOL_PREVIEW_BYTES),
    })
}

/// A call of Codync's MCP server `server` (a tool starting with `tool`), by the name the agent titles it with:
/// Claude's and pi's `mcp__chat__send_message`, codex-acp's `mcp.chat.send_message` (older ones
/// `chat.send_message`), the server under the name Codex or pi knows it by (`codync-chat` when the user's config
/// has its own `chat`, which pi titles `mcp__codync_chat__…`).
fn calls(title: &str, renamed: &Renamed, server: &str, tool: &str) -> bool {
    let name = name_of(renamed, server);
    let codex = title.strip_prefix("mcp.").unwrap_or(title);
    title.starts_with(&format!("mcp__{}__{tool}", name.replace('-', "_")))
        || codex.starts_with(&format!("{name}.{tool}"))
}

/// Composing the bot's message: the `chat` MCP server's `send_message`.
fn sends_message(title: &str, renamed: &Renamed) -> bool {
    calls(title, renamed, "chat", "send_message")
}

/// Keeping the bot's memory: a call of the `memory` MCP server, or one that names a file in a memory folder the
/// bot sees (in its `locations` or diffs, as `chat::memory::turns::touched` reads them).
fn keeps_memory(cfg: &BotConfig, renamed: &Renamed, data: &Value) -> bool {
    if calls(data["title"].as_str().unwrap_or_default(), renamed, "memory", "") {
        return true;
    }
    let folders: Vec<PathBuf> = files::layers(cfg).iter().map(|layer| files::folder(layer.as_deref())).collect();
    data["locations"]
        .as_array()
        .into_iter()
        .chain(data["diffs"].as_array())
        .flatten()
        .filter_map(|item| item["path"].as_str())
        .any(|path| folders.iter().any(|dir| Path::new(path).starts_with(dir)))
}

/// Flags whether a call is the bot's own bookkeeping (composing its message, keeping its memory), which the
/// working steps a chat unfolds leave out. An update can change the title or paths, so the flag follows them.
/// Always written, so clients tell an older host's unflagged call from one that isn't bookkeeping.
pub(super) fn mark_bookkeeping(cfg: &BotConfig, renamed: &Renamed, data: &mut Value) {
    let flag = sends_message(data["title"].as_str().unwrap_or_default(), renamed) || keeps_memory(cfg, renamed, data);
    data["bookkeeping"] = flag.into();
}

/// The working line for a flagged tool call: composing a message reads as typing, and memory stays out of the
/// chat, its working line included (the memory settings show it).
pub(super) fn activity<'a>(data: &'a Value, renamed: &Renamed) -> &'a str {
    let title = data["title"].as_str().unwrap_or("Tool");
    if sends_message(title, renamed) {
        "Typing…"
    } else if data["bookkeeping"] == true {
        "Thinking…"
    } else {
        title
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked(mut data: Value) -> Value {
        let cfg = serde_json::from_value(json!({"id": "b", "name": "Bot", "backend": "claude", "cwd": "/tmp"}))
            .expect("a bot config");
        mark_bookkeeping(&cfg, &Renamed::new(), &mut data);
        data
    }

    /// Marked for a bot whose agent's own config (Codex's, pi's) has its own `memory` server.
    fn marked_renamed(mut data: Value) -> Value {
        let cfg = serde_json::from_value(json!({"id": "b", "name": "Bot", "backend": "codex", "cwd": "/tmp"}))
            .expect("a bot config");
        let renamed = Renamed::from([("memory".to_owned(), "codync-memory".to_owned())]);
        mark_bookkeeping(&cfg, &renamed, &mut data);
        data
    }

    #[test]
    fn the_bots_own_calls_are_bookkeeping() {
        let note = files::folder(Some("b")).join("trip.md").display().to_string();
        for data in [
            json!({"title": "mcp__chat__send_message"}),
            json!({"title": "chat.send_message"}),
            json!({"title": "mcp__memory__edit_memory"}),
            json!({"title": "memory.search_memory"}),
            json!({"title": "mcp.chat.send_message"}),
            json!({"title": "mcp.memory.edit_memory"}),
            json!({"title": "Write", "locations": [{"path": note}]}),
            json!({"title": "Edit", "diffs": [{"path": note}]}),
        ] {
            assert_eq!(marked(data.clone())["bookkeeping"], true, "{data}");
        }
    }

    #[test]
    fn work_that_only_names_memory_or_messages_is_not_bookkeeping() {
        for data in [
            json!({"title": "Read /Users/me/app/src/memory.rs", "locations": [{"path": "/Users/me/app/src/memory.rs"}]}),
            json!({"title": "rg -n send_message src/"}),
            json!({"title": "Edit docs/design/bot-memory.md", "diffs": [{"path": "/repo/docs/design/bot-memory.md"}]}),
            json!({"title": "Terminal"}),
        ] {
            assert_eq!(marked(data.clone())["bookkeeping"], false, "{data}");
        }
    }

    #[test]
    fn a_renamed_server_is_ours_and_the_users_own_is_not() {
        assert_eq!(marked_renamed(json!({"title": "mcp.codync-memory.edit_memory"}))["bookkeeping"], true);
        assert_eq!(marked_renamed(json!({"title": "mcp.memory.create_entities"}))["bookkeeping"], false);
        assert_eq!(marked_renamed(json!({"title": "mcp.chat.send_message"}))["bookkeeping"], true);
        assert_eq!(marked_renamed(json!({"title": "mcp__codync_memory__edit_memory"}))["bookkeeping"], true);
        assert_eq!(marked_renamed(json!({"title": "mcp__memory__create_entities"}))["bookkeeping"], false);
    }

    #[test]
    fn bookkeeping_follows_the_title() {
        let mut data = marked(json!({"title": "Tool"}));
        assert_eq!(data["bookkeeping"], false);
        data["title"] = "mcp__memory__edit_memory".into();
        assert_eq!(marked(data)["bookkeeping"], true);
    }

    #[test]
    fn memory_work_reads_as_thinking() {
        assert_eq!(activity(&marked(json!({"title": "mcp__chat__send_message"})), &Renamed::new()), "Typing…");
        assert_eq!(activity(&marked(json!({"title": "mcp__memory__edit_memory"})), &Renamed::new()), "Thinking…");
        assert_eq!(activity(&marked(json!({"title": "Read src/memory.rs"})), &Renamed::new()), "Read src/memory.rs");
        assert_eq!(activity(&marked(json!({"title": "Terminal"})), &Renamed::new()), "Terminal");
    }

    #[test]
    fn diff_counts_changed_middle() {
        let d = diff_summary("f", "a\nb\nc\n", "a\nB\nB2\nc\n");
        assert_eq!(d["added"], 2);
        assert_eq!(d["removed"], 1);
        assert_eq!(d["startLine"], 2);
        assert_eq!(d["patch"], "-b\n+B\n+B2\n");
    }

    /// `DeepSeek` 长文本按原值内联，含图片的工具返回能从文件完整读回。
    #[tokio::test]
    async fn deepseek_tool_output_preserves_text_and_original_blocks() {
        let chat = uuid::Uuid::new_v4().to_string();
        let text = format!("{}\n完整尾部  ", "测试工具日志".repeat(1_200));
        let update = json!({"content":[{"type":"content","content":{"type":"text","text":text}}]});
        let mut data = json!({});
        assert!(record_tool_content("dsh", &chat, &mut data, &update).await.is_none());
        assert_eq!(data["output"], text);

        let oversized = format!("{}TAIL", "x".repeat(DEEPSEEK_INLINE_BYTES));
        let mixed = json!({"content":[
            {"type":"content","content":{"type":"text","text":oversized}},
            {"type":"content","content":{"type":"image","mimeType":"image/png","data":"aW1hZ2U="}}
        ]});
        let saved = record_tool_content("dsh", &chat, &mut data, &mixed).await.unwrap();
        let original = shared::read(&shared::root(&chat), &saved.meta, 0).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&original).unwrap(), mixed);
        assert_eq!(data["files"][0]["sha256"], saved.meta.sha256);
    }

    /// 验证 Buddy 命令的原始文本回执优先于旧命令说明，但不能覆盖标准内容或显示其他工具的原始字段。
    #[tokio::test]
    async fn buddy_command_previews_show_raw_text_if_standard_output_is_missing() {
        let text = "结果".repeat(TOOL_PREVIEW_BYTES);
        let raw = json!({"status":"completed","rawOutput":{"type":"text","text":text}});
        let standard = json!({
            "status":"failed", "rawOutput":raw["rawOutput"],
            "content":[{"type":"content","content":{"type":"text","text":"standard output"}}]
        });
        for backend in ["codebuddy", "workbuddy"] {
            let mut data = json!({"toolKind":"execute","output":"working directory"});
            assert!(record_tool_content(backend, "test", &mut data, &raw).await.is_none());
            assert_eq!(data["output"], acp::truncate(&text, TOOL_PREVIEW_BYTES));
            let mut failed = json!({"status":"in_progress","rawOutput":{"type":"text","text":"Stderr: failed"}});
            assert!(record_tool_content(backend, "test", &mut data, &failed).await.is_none());
            assert_eq!(data["output"], acp::truncate(&text, TOOL_PREVIEW_BYTES));
            failed["status"] = "failed".into();
            assert!(record_tool_content(backend, "test", &mut data, &failed).await.is_none());
            assert_eq!(data["output"], "Stderr: failed");
            assert!(record_tool_content(backend, "test", &mut data, &standard).await.is_none());
            assert_eq!(data["output"], "standard output");
            data["toolKind"] = "other".into();
            assert!(record_tool_content(backend, "test", &mut data, &raw).await.is_none());
            assert_eq!(data["output"], "standard output");
        }
    }

    /// 普通适配器继续通过现有工具输出和补丁预览展示结果。
    #[test]
    fn tool_content_merges_text_and_diffs() {
        let mut data = json!({"output": "", "diffs": []});
        merge_tool_content(
            &mut data,
            &json!([
                {"type": "content", "content": {"type": "text", "text": "ok"}},
                {"type": "diff", "path": "/a.rs", "oldText": "", "newText": "x\n"}
            ]),
        );
        assert_eq!(data["output"], "ok");
        assert_eq!(data["diffs"][0]["isNew"], true);
    }
}
