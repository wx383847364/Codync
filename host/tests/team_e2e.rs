//! A real host and built-in MCP process, with deterministic ACP agents instead
//! of paid providers. Exercises discovery, messages, approval and the reply's way back.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Child;
use std::time::Duration;

struct Host {
    child: Child,
    home: PathBuf,
    base: String,
    token: String,
}

impl Drop for Host {
    fn drop(&mut self) {
        common::stop(&mut self.child);
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

impl Host {
    /// 启动独立 Host 并显式开启信息日志，避免继承外部 warn 过滤而漏验用量。
    async fn start() -> Self {
        let home = std::env::temp_dir().join(format!("codync-team-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let (child, base) = common::serve_with(&home, &[("RUST_LOG", std::ffi::OsStr::new("codync_host=info"))]).await;
        let mut host = Self { child, home, base, token: String::new() };
        std::fs::read_to_string(host.home.join("token")).unwrap().trim().clone_into(&mut host.token);
        host
    }

    async fn call(&self, method: &str, body: Value) -> Value {
        let response = reqwest::Client::new()
            .post(format!("{}/api/{method}", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            // As long as `common::host`'s: on a busy machine (parallel tests) `createBot` alone can take over 10 s.
            .timeout(Duration::from_mins(2))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let value: Value = response.json().await.unwrap();
        assert!(status.is_success(), "{method}: {value}");
        value
    }

    /// 创建测试 bot 并核对真正持久化的 description，避免混用 MCP 的 instructions 参数。
    async fn bot(&self, name: &str) -> String {
        let cwd = self.home.join(name);
        std::fs::create_dir_all(&cwd).unwrap();
        let agent = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/team_agent.py");
        let result = self
            .call(
                "createBot",
                json!({
                    "name": name, "description": format!("Test bot {name}"),
                    "backend": "custom", "cwd": cwd, "permission": "ask", "notify": false,
                    "command": common::python_agent(&agent),
                }),
            )
            .await;
        assert_eq!(result["bot"]["description"], format!("Test bot {name}"));
        result["bot"]["id"].as_str().unwrap().to_owned()
    }

    async fn wait_for(&self, bot: &str, predicate: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let history = self.call("history", json!({"botId": bot})).await;
                if let Some(entry) = history["entries"].as_array().unwrap().iter().find(|e| predicate(e)) {
                    return entry.clone();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("team flow did not finish")
    }

    async fn wait_finished(&self) -> Value {
        let completed = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let sync = common::snapshot(&self.base, &self.token).await;
                let mut notices =
                    sync["entries"].as_array().unwrap().iter().filter(|e| e["data"]["delegationId"].is_string());
                if sync["bots"].as_array().unwrap().iter().all(|b| b["status"] == "idle")
                    && notices.all(|e| e["data"]["status"] == "completed")
                {
                    return sync;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        completed.expect("team flow did not release its turns and notices")
    }

    fn fixture_log(&self, bot: &str, file: &str) -> Vec<Value> {
        std::fs::read_to_string(self.home.join(bot).join(file))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn finals(history: &Value) -> Vec<&str> {
    history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "agent" && e["data"]["final"] == true)
        .map(|e| e["data"]["text"].as_str().unwrap())
        .collect()
}

/// 将无模型验收回归接入现有 Cargo 入口，历史类型错误与漏词不能靠改评分器变成通过。
#[test]
fn offline_delivery_checks_reject_type_and_fidelity_errors() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tools/team-reply-eval.py");
    let result = std::process::Command::new(common::python())
        .args(["-X", "utf8"])
        .arg(script)
        .arg("--self-test")
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
}

#[tokio::test]
async fn a_bot_messages_another_and_relays_its_reply_to_the_user() {
    let host = Host::start().await;
    let lead = host.bot("lead").await;
    let reviewer = host.bot("reviewer").await;
    host.call("send", json!({"botId": lead, "text": format!("DELEGATE {reviewer}")})).await;
    let permission = host.wait_for(&reviewer, |e| e["kind"] == "permission" && e["data"]["status"] == "pending").await;
    // The lead didn't wait: its turn ended as soon as the request was queued.
    let queued = host.wait_for(&lead, |e| e["kind"] == "agent" && e["data"]["final"] == true).await;
    assert_eq!(queued["data"]["text"], "Message queued");
    // Stopping the sender leaves the recipient's approval and the accepted request alone.
    host.call("stop", json!({"botId": lead})).await;
    host.call("respondPermission", json!({"entryId": permission["id"], "optionId": "allow"})).await;
    let relayed = host
        .wait_for(&lead, |e| {
            e["kind"] == "agent" && e["data"]["final"] == true && e["data"]["text"] != "Message queued"
        })
        .await;
    assert_eq!(relayed["data"]["text"], "Relayed: reply: PERMISSION review the changes");
    let sync = host.wait_finished().await;
    let requests: Vec<_> =
        sync["entries"].as_array().unwrap().iter().filter(|e| e["data"]["delegationId"].is_string()).collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["data"]["delegationId"], requests[1]["data"]["delegationId"]);
    for entry in &requests {
        assert_eq!(entry["kind"], "notice");
        assert_eq!(entry["data"]["sourceBotId"], lead);
        assert_eq!(entry["data"]["targetBotId"], reviewer);
        assert_eq!(entry["data"]["status"], "completed");
        assert_eq!(entry["data"]["botMessage"]["reply"], "reply: PERMISSION review the changes");
    }
    let conversation = host.call("botConversation", json!({"botId": lead, "peerId": reviewer})).await;
    assert_eq!(conversation["entries"].as_array().unwrap().len(), 1);
    let recipient_history = host.call("history", json!({"botId": reviewer})).await;
    assert_eq!(finals(&recipient_history), Vec::<&str>::new(), "the answer is the lead's, not the reviewer's chat's");
    assert!(recipient_history["entries"].as_array().unwrap().iter().all(|e| e["kind"] != "user"));
    assert!(
        recipient_history["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "agent" && e["data"]["text"] == "reply: PERMISSION review the changes"),
        "the reply remains available in the trace"
    );
    let lead_history = host.call("history", json!({"botId": lead})).await;
    assert_eq!(finals(&lead_history), ["Message queued", "Relayed: reply: PERMISSION review the changes"]);
    let prompts = host.fixture_log("lead", "prompts.jsonl");
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].as_str().unwrap().contains("[Codync: reviewer replied to your message_bot request"));
}

#[tokio::test]
async fn a_bot_request_answers_the_sender_and_never_the_user() {
    let host = Host::start().await;
    let lead = host.bot("lead").await;
    let reviewer = host.bot("reviewer").await;
    host.call("send", json!({"botId": lead, "text": format!("DELEGATE_REPORT {reviewer}")})).await;
    host.wait_for(&lead, |e| e["kind"] == "agent" && e["data"]["text"] == "Relayed: Answer for the requesting bot")
        .await;
    host.wait_finished().await;
    for bot in [&lead, &reviewer] {
        let history = host.call("history", json!({"botId": bot})).await;
        let notices: Vec<_> = history["entries"].as_array().unwrap().iter().filter(|e| e["kind"] == "notice").collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["data"]["status"], "completed");
        assert!(notices[0]["data"]["text"].as_str().unwrap().contains("Answer for the requesting bot"));
        assert!(!history["entries"].as_array().unwrap().iter().any(|e| e["data"]["text"] == "Report for the user"));
        if bot == &reviewer {
            assert_eq!(finals(&history), Vec::<&str>::new());
        }
    }
}

#[tokio::test]
async fn user_report_queued_behind_a_request_is_delivered_in_the_recipient_chat() {
    let host = Host::start().await;
    let lead = host.bot("lead").await;
    let reviewer = host.bot("reviewer").await;
    host.call("send", json!({"botId": lead, "text": format!("DELEGATE {reviewer}")})).await;
    let permission = host.wait_for(&reviewer, |e| e["kind"] == "permission" && e["data"]["status"] == "pending").await;
    host.call("send", json!({"botId": reviewer, "text": "REPORT"})).await;
    host.call("respondPermission", json!({"entryId": permission["id"], "optionId": "allow"})).await;
    host.wait_for(&reviewer, |e| {
        e["kind"] == "agent" && e["data"]["final"] == true && e["data"]["text"] == "Second report for the user"
    })
    .await;
    host.wait_for(&lead, |e| e["data"]["text"] == "Relayed: reply: PERMISSION review the changes").await;
    let sync = host.wait_finished().await;
    // The request's limits were its turn's: the user's own turn after it reports as usual.
    let entries: Vec<_> = sync["entries"].as_array().unwrap().iter().filter(|e| e["botId"] == reviewer).collect();
    let reports: Vec<_> = entries
        .iter()
        .filter(|e| e["kind"] == "agent" && e["data"]["final"] == true)
        .map(|e| e["data"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(reports, ["Report for the user", "Second report for the user"]);
    assert!(entries.iter().any(|e| {
        e["kind"] == "agent" && e["data"]["final"] != true && e["data"]["text"] == "Private completion trace"
    }));
    let prompts = host.fixture_log("reviewer", "prompts.jsonl");
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].as_str().unwrap().contains("Your final reply goes back to lead"));
    assert_eq!(prompts[1], "REPORT");
    assert_eq!(host.fixture_log("reviewer", "sessions.jsonl").len(), 1, "the existing session must be reused");
}

#[tokio::test]
async fn message_ping_pong_stops_at_the_hop_limit_and_a_new_user_turn_can_delegate() {
    let host = Host::start().await;
    let first = host.bot("first").await;
    let second = host.bot("second").await;
    for (name, target) in [("first", &second), ("second", &first)] {
        std::fs::write(host.home.join(name).join("handoff.json"), json!({"target": target}).to_string()).unwrap();
    }
    let mut previous_rev = 0;
    // `first` passes the chain on from each reply turn and `second` hands it back, so only the hops each reply
    // carries stop it. The second user turn must start a fresh budget after the first chain ends.
    for chain in 1..=2 {
        host.call("send", json!({"botId": first, "text": "CHAIN"})).await;
        let stopped = host
            .wait_for(&first, |e| {
                e["rev"].as_i64().unwrap_or(0) > previous_rev
                    && e["kind"] == "agent"
                    && e["data"]["text"].as_str().is_some_and(|s| s.contains("hop limit (8)"))
            })
            .await;
        assert!(stopped["data"]["text"].as_str().unwrap().contains("Chain stopped"));
        let sync = host.wait_finished().await;
        // The streamed text can precede finish_turn. Read its final state only
        // after both bots and all request notices have completed.
        let entries = sync["entries"].as_array().unwrap();
        let completed = entries.iter().find(|e| e["id"] == stopped["id"]).expect("completed stop entry");
        assert_eq!(completed["data"]["final"], true, "a reply turn answers the user");
        let notices = entries.iter().filter(|e| e["data"]["delegationId"].is_string()).count();
        assert_eq!(notices, chain * 8 * 2, "the ninth handoff must never be queued");
        previous_rev = sync["rev"].as_i64().unwrap();
    }
}

#[path = "team_e2e/replies.rs"]
mod replies;

/// 真正杀掉 host 子进程并用原数据目录重启，不能用丢弃 Hub 模拟崩溃。
async fn restart_group_host(host: &mut Host) {
    host.child.kill().unwrap();
    host.child.wait().unwrap();
    let (child, base) = common::serve(&host.home).await;
    host.child = child;
    host.base = base;
}

/// 查询来源事件的聚合卡，避免按 UUID 或当前显示名猜测投递身份。
async fn group_card(host: &Host, room: &str, source: &str, status: &str) -> Value {
    host.wait_for(room, |e| {
        e["id"] == format!("delivery-card-{source}-1")
            && e["data"]["deliveryRows"].as_array().is_some_and(|rows| rows.iter().all(|row| row["status"] == status))
    })
    .await
}

/// 同名成员选人、UTF-16裁剪、后续改名与两个忙碌请求共用真实agent流程。
#[tokio::test]
async fn selected_group_identity_and_two_busy_requests_survive_rename() {
    let host = Host::start().await;
    let a = host.bot("A").await;
    let b = host.bot("B").await;
    for id in [&a, &b] {
        host.call("updateBot", json!({"id":id,"name":"Twin"})).await;
    }
    let room = host.call("createBot", json!({"kind":"group","name":"Room","members":[a,b]})).await["bot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    host.call("send", json!({"botId":a,"text":"BLOCK private"})).await;
    host.wait_for(&a, |e| e["kind"] == "user" && e["data"]["status"] == "sent").await;
    let mut sources = Vec::new();
    for text in ["  😀 @Twin first original  ", "  😀 @Twin second original  "] {
        let sent =
            host.call("send", json!({"botId":room,"text":text,"mentions":[{"botId":a,"start":5,"end":10}]})).await;
        assert_eq!(sent["entry"]["data"]["mentions"], json!([{"botId":a,"start":3,"end":8}]));
        let source = sent["entry"]["id"].as_str().unwrap().to_owned();
        let card = group_card(&host, &room, &source, "queued").await;
        assert_eq!(card["data"]["deliveryRows"][0]["targetBotId"], a);
        sources.push(source);
    }
    host.call("updateBot", json!({"id":a,"name":"Renamed"})).await;
    std::fs::write(host.home.join("A/release"), "").unwrap();
    for source in &sources {
        group_card(&host, &room, source, "completed").await;
    }
    let prompts = host.fixture_log("A", "prompts.jsonl");
    assert!(prompts.iter().any(|p| p.as_str().unwrap_or_default().contains("first original")));
    assert!(prompts.iter().any(|p| p.as_str().unwrap_or_default().contains("second original")));
    let private = host.call("history", json!({"botId":a})).await;
    assert!(finals(&private).iter().all(|t| !t.contains("original")), "group results never enter private chat");
}

/// queued和claimed在子进程重启后恢复，started/prompt之后只标中断，不自动重放。
#[tokio::test]
async fn group_crash_requeues_claimed_and_never_replays_started() {
    let mut host = Host::start().await;
    let a = host.bot("Held").await;
    std::fs::write(host.home.join("Held/hold-session"), "").unwrap();
    let room = host.call("createBot", json!({"kind":"group","name":"Crash room","members":[a]})).await["bot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sent = host.call("send", json!({"botId":room,"text":"first after claim"})).await;
    let source = sent["entry"]["id"].as_str().unwrap().to_owned();
    group_card(&host, &room, &source, "claimed").await;
    // 会话尚在准备，投递已claimed但prompt绝未发送。
    assert!(!host.home.join("Held/prompts.jsonl").exists());
    host.child.kill().unwrap();
    host.child.wait().unwrap();
    std::fs::remove_file(host.home.join("Held/hold-session")).unwrap();
    let (child, base) = common::serve(&host.home).await;
    host.child = child;
    host.base = base;
    group_card(&host, &room, &source, "completed").await;
    let sent = host.call("send", json!({"botId":room,"text":"BLOCK uncertain"})).await;
    let source = sent["entry"]["id"].as_str().unwrap().to_owned();
    group_card(&host, &room, &source, "started").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while host.fixture_log("Held", "prompts.jsonl").len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    restart_group_host(&mut host).await;
    let interrupted = group_card(&host, &room, &source, "interrupted").await;
    assert!(interrupted["data"]["deliveryRows"][0]["detail"].as_str().unwrap().contains("不确定"));
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(host.fixture_log("Held", "prompts.jsonl").len(), 2, "started is never automatically replayed");
    let id = interrupted["data"]["deliveryRows"][0]["deliveryId"].as_str().unwrap();
    let retry = host.call("retryDelivery", json!({"deliveryId":id})).await;
    assert_eq!(retry["delivery"]["attempt"], 2);
    assert_ne!(retry["delivery"]["id"], id);
    host.call("stop", json!({"botId":room})).await;
}

/// 三个真实ACP子进程经MCP在同群接力，工具正文不进入任何发送者私聊。
#[tokio::test]
async fn group_tools_relay_through_three_members_without_display_mentions_duplicating_work() {
    let host = Host::start().await;
    let a = host.bot("Lead").await;
    let b = host.bot("Reviewer").await;
    let c = host.bot("Verifier").await;
    std::fs::write(host.home.join("Lead/group-script.json"),json!({"tasks":[{"botId":b,"message":"review exact task body","idempotencyKey":"review-1"},{"botId":b,"message":"review exact task body","idempotencyKey":"review-1"}],"reply":"@Reviewer please review"}).to_string()).unwrap();
    std::fs::write(
        host.home.join("Reviewer/group-script.json"),
        json!({"tasks":[{"botId":c,"message":"verify the result"}],"reply":"@Verifier please verify"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        host.home.join("Verifier/group-script.json"),
        json!({"tasks":[],"reply":"Verified in the source group"}).to_string(),
    )
    .unwrap();
    host.call("updateBot", json!({"id":b,"hidden":true})).await;
    let room = host.call("createBot", json!({"kind":"group","name":"Relay","members":[a,b,c]})).await["bot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    host.call("send", json!({"botId":room,"text":"@Lead begin relay"})).await;
    host.wait_for(&room, |e| e["kind"] == "agent" && e["data"]["author"] == c && e["data"]["final"] == true).await;
    assert_eq!(
        host.fixture_log("Reviewer", "prompts.jsonl").len(),
        1,
        "key retransmit and display @ do not duplicate work"
    );
    assert_eq!(host.fixture_log("Verifier", "prompts.jsonl").len(), 1);
    let reviewer = host.fixture_log("Reviewer", "prompts.jsonl");
    assert!(reviewer[0].as_str().unwrap().contains("review exact task body"));
    for id in [&a, &b, &c] {
        assert!(finals(&host.call("history", json!({"botId":id})).await).is_empty(), "all results stay in group");
    }
}

/// 两种创建入口均复制角色，并按请求重放同一个新群；只有阶段入口保存参考关联。
#[tokio::test]
async fn task_group_creation_copies_configuration_and_only_stages_link_back() {
    let host = Host::start().await;
    let bot = host.call("createBot", json!({"name":"Reviewer","description":"Stable instructions","backend":"opencode","connectors":[],"skills":[]})).await["bot"].clone();
    let source = host
        .call(
            "createBot",
            json!({"name":"Plan group","description":"OLD_TASK_ONLY","kind":"group","members":[bot["id"]]}),
        )
        .await["bot"]
        .clone();
    let legacy = host.call("createGroupSession", json!({"botId":source["id"]})).await;
    assert_eq!(legacy["bot"]["members"][0], bot["id"]);
    let inspection = |name, request_id| {
        // 每个入口携带自己的请求 ID 与已预览的源配置。
        json!({"botId":source["id"],"requestId":request_id,"name":name,"leaderId":bot["id"],
            "roles":[{"botId":bot["id"],"sourceRev":bot["rev"],"description":"Stable instructions"}]})
    };
    let draft = inspection("Different task", uuid::Uuid::new_v4().to_string());
    let (left, right) =
        tokio::join!(host.call("createGroupSession", draft.clone()), host.call("createGroupSession", draft));
    assert_eq!(left["bot"]["id"], right["bot"]["id"]);
    assert_eq!(left["createdMembers"], right["createdMembers"]);
    assert_ne!(left["replayed"], right["replayed"]);
    let independent = &left["bot"];
    let member = &independent["members"][0];
    assert_ne!(member, &bot["id"]);
    assert_eq!(independent["groupLeaderId"], *member);
    assert_eq!(independent["groupSessionOwnedMembers"][0], *member);
    assert_eq!(independent["name"], "Different task");
    assert_eq!(independent["description"], "");
    assert!(independent["stage"].is_null());
    assert_eq!(host.call("history", json!({"botId":independent["id"]})).await["entries"], json!([]));
    let db = rusqlite::Connection::open(host.home.join("codync.db")).unwrap();
    let raw: String =
        db.query_row("SELECT config FROM bots WHERE id=?1", [member.as_str().unwrap()], |row| row.get(0)).unwrap();
    let cloned: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(cloned["description"], "Stable instructions");
    assert_eq!(cloned["sharedMemory"], false);
    assert_ne!(cloned["cwd"], bot["cwd"]);
    let mut stage = inspection("Next stage", uuid::Uuid::new_v4().to_string());
    stage["referencePrevious"] = json!(true);
    let saved = host.call("createStageGroup", stage).await;
    assert_eq!(saved["bot"]["stage"]["previous"]["roomId"], source["id"]);
    assert_ne!(saved["createdMembers"][0], *member);
}

/// 完整删除移除源群及专属成员资源，保留旧式共享成员和真正复制出来的群及 Bot。
#[tokio::test]
async fn group_purge_removes_owned_data_and_keeps_both_forms_of_copy() {
    let host = Host::start().await;
    let exclusive = host
        .call(
            "createBot",
            json!({
                "name":"Exclusive","backend":"opencode","connectors":[],"skills":[]
            }),
        )
        .await["bot"]
        .clone();
    let shared = host.bot("Shared").await;
    let source = host
        .call(
            "createBot",
            json!({
                "name":"Purge source","kind":"group","members":[exclusive["id"],shared],"groupLeaderId":shared
            }),
        )
        .await["bot"]
        .clone();
    let legacy = host
        .call(
            "createGroupSession",
            json!({
                "botId":source["id"],"selection":{"members":[shared]}
            }),
        )
        .await["bot"]
        .clone();
    let copied = host
        .call(
            "createGroupSession",
            json!({
                "botId":source["id"],"requestId":uuid::Uuid::new_v4().to_string(),"name":"Copied task",
                "roles":[{"botId":exclusive["id"],"sourceRev":exclusive["rev"],"description":"Copied instructions"}]
            }),
        )
        .await["bot"]
        .clone();
    let copied_bot = &copied["members"][0];
    assert_ne!(copied_bot, &exclusive["id"]);

    let upload = uuid::Uuid::new_v4().to_string();
    for id in [&source["id"], &exclusive["id"], &legacy["id"], &copied["id"], copied_bot] {
        // 同一个附件 ID 在不同会话下独立保存，删除源群不应按文件名或 ID 扩散。
        host.call(
            "upload",
            json!({
                "botId":id,"uploadId":upload,"name":"notes.txt","offset":0,"data":"dGVzdA==","done":true
            }),
        )
        .await;
    }
    let source_id = source["id"].as_str().unwrap();
    let exclusive_id = exclusive["id"].as_str().unwrap();
    let root = host.home.join("bots");
    let exclusive_workspace = root.join(exclusive_id).join("workspace");
    std::fs::write(exclusive_workspace.join("work.txt"), "managed work").unwrap();
    let generated = root.join(source_id).join("files");
    std::fs::create_dir_all(&generated).unwrap();
    std::fs::write(generated.join("report.txt"), "group report").unwrap();
    let external = host.home.join("project");
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(external.join("source.txt"), "keep external project").unwrap();
    host.call("updateBot", json!({"id":exclusive["id"],"cwd":external})).await;
    host.call("send", json!({"botId":source["id"],"text":"BLOCK source history", "attachments":[upload]})).await;

    let prompts = host.home.join("Shared").join("prompts.jsonl");
    common::eventually("the shared fake agent is working in the source group", Duration::from_secs(10), async || {
        std::fs::read_to_string(&prompts).is_ok_and(|text| text.contains("BLOCK source history"))
    })
    .await;
    host.call("purgeGroup", json!({"botId":source["id"]})).await;
    host.call("purgeGroup", json!({"botId":source["id"]})).await;
    // 完成已删群的迟到取消回执后，共享成员仍应能在其复制会话回复。
    let legacy_id = legacy["id"].as_str().unwrap();
    host.call("send", json!({"botId":legacy_id,"text":"kept chat question"})).await;
    host.wait_for(legacy_id, |e| e["kind"] == "agent" && e["data"]["final"] == true).await;
    let db = rusqlite::Connection::open(host.home.join("codync.db")).unwrap();
    for id in [source_id, exclusive_id] {
        let deleted: bool = db.query_row("SELECT deleted FROM bots WHERE id=?", [id], |row| row.get(0)).unwrap();
        let entries: i64 = db.query_row("SELECT count(*) FROM entries WHERE bot_id=?", [id], |row| row.get(0)).unwrap();
        assert!(deleted, "{id} must be deleted");
        assert_eq!(entries, 0);
        assert!(!root.join(id).exists());
    }
    assert!(external.join("source.txt").exists());
    for id in [&legacy["id"], &copied["id"], copied_bot] {
        let file = host.call("readUpload", json!({"botId":id,"uploadId":upload,"offset":0})).await;
        assert_eq!(file["data"], "dGVzdA==");
    }
    let legacy_config: String =
        db.query_row("SELECT config FROM bots WHERE id=?", [legacy["id"].as_str().unwrap()], |row| row.get(0)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&legacy_config).unwrap()["members"], json!([shared]));
}

/// 在普通群和阶段群经 HTTP、ACP 和 stdio MCP 完成交付，旧客户端可从相同卡片打开结论。
#[tokio::test]
async fn group_review_runs_in_both_room_types_without_a_producer_callback() {
    let mut host = Host::start().await;
    let mut ids = Vec::new();
    for name in ["ReviewLead", "Producer", "Independent"] {
        let bot = host
            .call("createBot", json!({"name":name,"backend":"opencode","connectors":[],"skills":[],"notify":false}))
            .await;
        ids.push(bot["bot"]["id"].as_str().unwrap().to_owned());
    }
    let [leader, producer, reviewer]: [String; 3] = ids.try_into().unwrap();
    let source = host
        .call("createBot", json!({"kind":"group","name":"Formal review","members":[leader,producer,reviewer]}))
        .await["bot"]
        .clone();
    let db = rusqlite::Connection::open(host.home.join("codync.db")).unwrap();
    let roles = [leader.clone(), producer.clone(), reviewer.clone()]
        .iter()
        .map(|id| {
            let rev: i64 = db.query_row("SELECT config_rev FROM bots WHERE id=?1", [id], |row| row.get(0)).unwrap();
            json!({"botId":id,"sourceRev":rev,"description":"Verify the requested change"})
        })
        .collect::<Vec<_>>();
    let stage = host
        .call(
            "createStageGroup",
            json!({"botId":source["id"],"requestId":uuid::Uuid::new_v4().to_string(),"leaderId":leader,
        "name":"Formal review stage","referencePrevious":true,"goal":"Review a change","acceptance":"Verify the output","roles":roles}),
        )
        .await["bot"]
        .clone();

    let project = host.home.canonicalize().unwrap().join("fixture-git");
    std::fs::create_dir(&project).unwrap();
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git").current_dir(&project).args(args).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    };
    let file = project.join("content.txt");
    std::fs::write(&file, "original\n").unwrap();
    git(&["init", "-q"]);
    git(&["add", "content.txt"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=review@example.test",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "initial",
    ]);
    for (index, group) in [source, stage].into_iter().enumerate() {
        let room = group["id"].as_str().unwrap();
        let members = group["members"].as_array().unwrap();
        let agent = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/team_agent.py");
        let mut paths = Vec::new();
        for (role, id) in members.iter().enumerate() {
            let path = host.home.join(format!("formal-agent-{index}-{role}"));
            std::fs::create_dir(&path).unwrap();
            host.call(
                "updateBot",
                json!({"id":id,"backend":"custom","cwd":path,"command":common::python_agent(&agent)}),
            )
            .await;
            paths.push(path);
        }
        let write = |path: &std::path::Path, script: Value| {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("review-script.json"), script.to_string()).unwrap();
        };
        write(
            &paths[0],
            json!({"tool":"start_review_task","payload":{"producer":members[1],"checks":["Check content"],"files":[file]}}),
        );
        write(
            &paths[1],
            json!({"tool":"submit_review_delivery","payload":{"summary":"@Independent review","evidence":[]},
            "write":{"path":file,"text":format!("delivery {index}\n")},"share":paths[1].join("proof.txt"),"retransmit":true,"after":"hold","reply":"@ReviewLead duplicate raw reply"}),
        );
        write(
            &paths[2],
            json!({"tool":"submit_review_verdict","payload":{"outcome":"passed","summary":"@Producer verified","evidence":[],"unverified":[]},
            "retransmit":true,"useAuthorization":true,"reply":"@Producer duplicate raw reply"}),
        );
        host.call(
            "setGroupReview",
            json!({"roomId":room,"config":{"leader":members[0],"producers":[members[1]],
            "reviewer":members[2],"worktree":project}}),
        )
        .await;
        let (left, right) = tokio::join!(
            host.call(
                "postGroupReviewTask",
                json!({"roomId":room,"clientNonce":"review-1","text":"Prepare accepted change"})
            ),
            host.call(
                "postGroupReviewTask",
                json!({"roomId":room,"clientNonce":"review-1","text":"Prepare accepted change"})
            )
        );
        assert_eq!(left["entry"]["id"], right["entry"]["id"]);
        let delivery = host.wait_for(room, |e| e["data"]["review"]["state"] == "awaitingReview").await;
        assert!(!paths[2].join("review-response.json").exists(), "验收必须等待制作回合退出");
        if index == 1 {
            // Host 崩溃时验收已提交 SQLite，但制作回合仍未退出。
            restart_group_host(&mut host).await;
        }
        std::fs::write(paths[1].join("review-release"), "").unwrap();
        let verdict = host.wait_for(room, |e| e["data"]["review"]["outcome"] == "passed").await;
        let history = host.call("history", json!({"botId":room})).await;
        let accepted = history["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| {
                entry["data"]["deliveryRows"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["targetBotId"] == members[2]))
            })
            .count();
        assert_eq!(accepted, 1, "并发重传只产生一张验收卡");
        assert_eq!(finals(&history).len(), 3, "只发布共享证据、正式交付和正式验收");
        assert_eq!(delivery["data"]["files"][0]["name"], "proof.txt");
        // 已加载和冷历史从同一结果读取可下载文件。
        let preview = host.call("groupDeliveryResult", json!({"roomId":room,"resultId":delivery["id"]})).await;
        assert_eq!(preview["evidence"]["data"]["files"], delivery["data"]["files"]);
        let downloaded = host
            .call("readFile", json!({"entryId":delivery["id"],"fileId":delivery["data"]["files"][0]["id"],"offset":0}))
            .await;
        assert!(downloaded["data"].is_string());
        assert!(verdict["data"]["text"].as_str().unwrap().contains("Prepare accepted change"));
        assert_eq!(verdict["data"]["author"], members[2]);
        let count = |index: usize| std::fs::read_to_string(paths[index].join("prompts.jsonl")).unwrap().lines().count();
        assert_eq!(count(1), 1, "通过后不新增制作人回合");
        let prompt = std::fs::read_to_string(paths[2].join("prompts.jsonl")).unwrap();
        assert!(
            prompt.contains("Check content")
                && prompt.contains("removed")
                && !prompt.contains("Authoritative delivery ledger")
        );
        assert_eq!(delivery["data"]["review"]["changedFiles"].as_array().unwrap().len(), 1);
        host.wait_for(room, |e| {
            e["data"]["deliveryRows"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| row["resultId"] == verdict["id"] && row["status"] == "completed")
            })
        })
        .await;
        if index == 0 {
            // 普通群中的越界文件由实际制作回合创建，验收人始终不启动。
            let outside = project.join("not-on-the-list.txt");
            write(
                &paths[1],
                json!({"tool":"submit_review_delivery","payload":{"summary":"Unexpected file","evidence":[]},
                "write":{"path":outside,"text":"outside"}}),
            );
            host.call(
                "postGroupReviewTask",
                json!({"roomId":room,"clientNonce":"review-2","text":"Detect unauthorized file","strictFiles":true}),
            )
            .await;
            let blocked = host.wait_for(room, |e| e["data"]["review"]["category"] == "out_of_scope").await;
            assert!(blocked["data"]["text"].as_str().unwrap().contains("not-on-the-list.txt"));
            assert_eq!(count(2), 1);
            std::fs::remove_file(&outside).unwrap();
            // 同样的额外文件在默认策略下会展示给独立验收人，且可以接受。
            host.call(
                "postGroupReviewTask",
                json!({"roomId":room,"clientNonce":"review-3","text":"Assess another required file"}),
            )
            .await;
            let warning = host.wait_for(room, |e| e["data"]["review"]["fileWarning"].is_string()).await;
            assert!(warning["data"]["text"].as_str().unwrap().contains("not-on-the-list.txt"));
            host.wait_for(room, |e| {
                e["data"]["review"]["outcome"] == "passed"
                    && e["data"]["text"].as_str().is_some_and(|text| text.contains("Assess another required file"))
            })
            .await;
            let prompt = std::fs::read_to_string(paths[2].join("prompts.jsonl")).unwrap();
            assert!(
                prompt.contains("whether those extra changes were necessary")
                    && prompt.contains("fileWarning")
                    && prompt.contains("not-on-the-list.txt")
            );
            std::fs::remove_file(outside).unwrap();
        } else {
            // 独立验收使用交付时的固定状态，验收期间的后续工作使“通过”转为阻塞。
            std::fs::remove_file(paths[1].join("review-release")).unwrap();
            write(
                &paths[1],
                json!({"tool":"submit_review_delivery","payload":{"summary":"Before drift","evidence":[]},
                "write":{"path":file,"text":"before drift"},"after":"hold"}),
            );
            host.call(
                "postGroupReviewTask",
                json!({"roomId":room,"clientNonce":"review-2","text":"Detect snapshot drift"}),
            )
            .await;
            host.wait_for(room, |e| {
                e["data"]["review"]["state"] == "awaitingReview"
                    && e["data"]["text"].as_str().is_some_and(|text| text.contains("Before drift"))
            })
            .await;
            std::fs::write(&file, "after drift").unwrap();
            std::fs::write(paths[1].join("review-release"), "").unwrap();
            let blocked = host.wait_for(room, |e| e["data"]["review"]["outcome"] == "blocked").await;
            assert!(blocked["data"]["text"].as_str().unwrap().contains("请重新交付"));
        }
    }
}
