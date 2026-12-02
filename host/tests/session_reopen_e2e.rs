//! An agent that can't load a session but can resume one, through a real host and a fixture agent: the conversation
//! carries on after the agent restarts, and the sessions it's done with go back like any other agent's.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::host::Host;
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn an_agent_that_only_resumes_keeps_its_conversation_and_gives_sessions_back() {
    if common::python_missing() {
        return;
    }
    let mut host = Host::start().await;
    let bot = host.fixture_bot("Resumes", "resume_agent.py", "").await;

    host.reply(&bot, "one").await;
    let opened = host.requests(&bot, "session/new");
    assert_eq!(opened.len(), 1);

    // The agent starts again with the host: the same session comes back, with its tools.
    host.restart(|_| {}).await;
    host.reply(&bot, "two").await;
    assert_eq!(host.requests(&bot, "session/new").len(), 1, "a new session would lose the conversation");
    assert!(host.requests(&bot, "session/load").is_empty(), "the agent didn't offer session/load");
    let resumed = host.requests(&bot, "session/resume");
    assert_eq!(resumed.len(), 1);
    let main = resumed[0]["params"]["sessionId"].as_str().unwrap();
    assert!(resumed[0]["params"]["mcpServers"].as_array().is_some_and(|s| !s.is_empty()), "{resumed:?}");

    // A routine run's session is spent when the run is; its MCP servers shouldn't stay until the agent stops.
    let routine = json!({"botId": bot, "name": "Check", "instruction": "Report", "triggers": [{"type": "webhook"}]});
    let id = host.call("saveRoutine", routine).await["routine"]["id"].as_str().unwrap().to_owned();
    host.call("runRoutine", json!({"botId": bot, "id": id})).await;
    common::eventually("the run's session is closed", Duration::from_secs(30), async || {
        !host.requests(&bot, "session/close").is_empty()
    })
    .await;
    let closed = host.requests(&bot, "session/close");
    assert_ne!(closed[0]["params"]["sessionId"], main, "the bot's own conversation stays open");
    assert_eq!(host.requests(&bot, "session/new").len(), 2);
}

#[tokio::test]
async fn a_model_refused_after_a_resume_leaves_the_session_to_resume_again() {
    if common::python_missing() {
        return;
    }
    let mut host = Host::start().await;
    let bot = host.fixture_bot("Resumes", "resume_agent.py", "").await;
    host.call("updateBot", json!({"id": bot, "model": "fixture"})).await;
    host.reply(&bot, "one").await;

    let refused = host.home.join("bots").join(&bot).join("workspace").join("model.refused");
    std::fs::write(&refused, "").unwrap();
    host.restart(|_| {}).await;
    host.call("send", json!({"botId": bot, "text": "two", "clientNonce": "n-two"})).await;
    common::eventually("the turn fails on its model", Duration::from_secs(30), async || {
        let history = host.call("history", json!({"botId": bot})).await;
        history["entries"].as_array().unwrap().iter().any(|e| e["data"]["style"] == "error")
    })
    .await;

    std::fs::remove_file(&refused).unwrap();
    host.reply(&bot, "three").await;
    assert_eq!(host.requests(&bot, "session/resume").len(), 2);
    assert_eq!(host.requests(&bot, "session/new").len(), 1, "the agent refused to resume a session it still held");
}

/// 验证会话创建和恢复时保留内置工具、冲突连接器及 `CodeBuddy` 的加载方式。
#[tokio::test]
async fn session_keeps_builtin_tools_and_same_named_connectors() {
    if common::python_missing() {
        return;
    }
    let mut host = Host::start().await;
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/resume_agent.py");
    let command = common::python_agent(&fixture);
    // 通过正常安装入口制造两个已保存的 ID，较短别名被占用时需要继续避让。
    for id in ["computer", "codync-computer"] {
        let added = host.call("installConnector", json!({"name": id, "command": "unused"})).await;
        assert_eq!(added["connector"]["id"], id);
    }
    let mut bots = Vec::new();
    for (name, backend, computer) in [
        ("CodeBuddy computer", "codebuddy", true),
        ("CodeBuddy shell", "codebuddy", false),
        ("Custom computer", "custom", true),
    ] {
        let result = host
            .call(
                "createBot",
                json!({"name": name, "backend": backend, "command": command, "computer": computer, "connectors": ["computer", "codync-computer"], "notify": false}),
            )
            .await;
        let bot = result["bot"]["id"].as_str().unwrap().to_owned();
        host.reply(&bot, "open").await;
        bots.push((bot, backend, computer));
    }
    host.restart(|_| {}).await;
    for (bot, backend, computer) in bots {
        host.reply(&bot, "reopen").await;
        for method in ["session/new", "session/resume"] {
            let requests = host.requests(&bot, method);
            assert_eq!(requests.len(), 1, "{backend} {method}");
            let servers = requests[0]["params"]["mcpServers"].as_array().unwrap();
            let server = servers.iter().find(|server| server["name"] == "computer");
            assert_eq!(server.is_some(), computer, "{backend} {method}");
            // 会话别名与是否启用桌面工具无关，执行桥仍用已保存的连接器 ID。
            for (name, id) in [("codync-computer-2", "computer"), ("codync-computer", "codync-computer")] {
                let alias = servers.iter().find(|server| server["name"] == name).unwrap();
                assert_eq!(alias["args"][2], "--connector");
                assert_eq!(alias["args"][3], id);
            }
            for server in servers {
                let direct = backend == "codebuddy";
                assert_eq!(server["_meta"]["defer_loading"].as_bool(), direct.then_some(false), "{backend} {method}");
            }
        }
    }
}
