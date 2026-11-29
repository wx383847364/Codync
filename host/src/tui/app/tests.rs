use super::*;

/// 任务选择可在输入模式打开，关闭后保留原草稿和输入焦点。
#[tokio::test]
async fn the_group_task_shortcut_keeps_the_draft() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = test_app();
    let group = json!({"id":"group", "name":"Crew", "kind":"group", "deliveryControls":[
        {"deliveryId":"d", "targetBotId":"a", "status":"started", "startedAt":7, "preview":"Original task"}
    ]});
    app.bots.insert("group".into(), Bot::parse(&group).unwrap());
    app.selected = Some("group".into());
    app.drafts.insert("group".into(), Editor::with("A distinct draft"));
    app.online = true;
    app.chat_page = true;
    app.typing = true;

    app.on_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(
        matches!(app.overlays.last(), Some(Overlay::DeliveryControls { tasks, .. }) if tasks[0].delivery_id == "d")
    );
    app.on_key(KeyEvent::from(KeyCode::Esc));
    assert!(app.overlays.is_empty() && app.typing);
    assert_eq!(app.drafts["group"].text, "A distinct draft");
}

/// 删除确认层位于历史上方，取消后回到同一条会话。
#[tokio::test]
async fn old_session_delete_confirmation_returns_to_history_on_cancel() {
    use crossterm::event::{KeyCode, KeyEvent};

    let mut app = test_app();
    app.overlays.push(Overlay::SessionHistory {
        bot: "bot".into(),
        room: None,
        snapshot: json!({"sessions":[{"id":"old","canDelete":true}]}),
        messages: None,
        cursor: 0,
    });
    app.on_key(KeyEvent::from(KeyCode::Char('D')));
    assert!(matches!(app.overlays.last(), Some(Overlay::Confirm(_))));
    app.on_key(KeyEvent::from(KeyCode::Esc));
    assert!(matches!(app.overlays.as_slice(), [Overlay::SessionHistory { cursor: 0, .. }]));
}

#[tokio::test]
async fn routines_keep_the_chat_draft_until_the_user_returns_to_chat() {
    use crate::tui::manage::RoutineList;
    use crossterm::event::{KeyCode, KeyEvent};

    let mut app = test_app();
    app.selected = Some("b".into());
    app.drafts.insert("b".into(), Editor::with("My unfinished message"));
    app.overlays.push(Overlay::Routines(RoutineList {
        bot: "b".into(),
        session_usage: Value::Null,
        workspace_usage: Value::Null,
        items: Some(Vec::new()),
        runs: Vec::new(),
        cursor: 0,
    }));

    app.on_key(KeyEvent::from(KeyCode::Char('c')));
    assert!(matches!(app.overlays.last(), Some(Overlay::Routines(_))));
    assert_eq!(app.drafts["b"].text, "My unfinished message");

    app.on_key(KeyEvent::from(KeyCode::Char('n')));
    assert!(matches!(app.overlays.last(), Some(Overlay::Routine(_))));
    assert_eq!(app.drafts["b"].text, "My unfinished message");
}

#[tokio::test]
async fn the_dev_servers_sheet_offers_what_each_server_allows() {
    use crate::tui::manage::DevServersSheet;
    use crossterm::event::{KeyCode, KeyEvent};

    fn sheet(app: &App) -> &DevServersSheet {
        let Some(Overlay::DevServers(sheet)) = app.overlays.last() else { panic!("the sheet is open") };
        sheet
    }

    let failed = json!({"id": "a", "name": "web", "command": "npm run dev", "folder": "/site", "status": "failed",
        "ports": [], "startedAt": null, "exitCode": 3, "managed": true});
    let shell = json!({"id": "detected:9", "name": "node", "command": "node", "folder": null, "status": "running",
        "ports": [{"port": 5173, "local": "http://localhost:5173", "remote": []}], "startedAt": null, "exitCode": null,
        "managed": false});
    let mut app = test_app();
    let bot = json!({"id": "b", "name": "Bot", "devServers": [failed, shell]});
    app.bots.insert("b".into(), Bot::parse(&bot).expect("a bot with servers parses"));
    app.selected = Some("b".into());
    assert_eq!(app.bots["b"].dev_servers.len(), 2, "what the host sends decodes");

    app.open_dev_servers();
    assert_eq!(sheet(&app).selected, 0);

    // Enter on one that failed reads why, and its log says how it ended.
    app.on_key(KeyEvent::from(KeyCode::Enter));
    let logs = sheet(&app).logs.as_ref().expect("the log opened");
    assert_eq!(logs.detail, "npm run dev · Exit code 3");
    app.on_key(KeyEvent::from(KeyCode::Char('r')));
    assert!(sheet(&app).logs.is_some(), "a refresh stays in the log");
    app.on_key(KeyEvent::from(KeyCode::Esc));
    assert!(sheet(&app).logs.is_none(), "esc goes back to the list");

    // One started through the shell has no log to read.
    app.on_key(KeyEvent::from(KeyCode::Down));
    assert_eq!(sheet(&app).selected, 1);
    app.on_key(KeyEvent::from(KeyCode::Char('l')));
    assert!(sheet(&app).logs.is_none());

    // Attached from elsewhere, its address shows instead of a browser opening here.
    app.on_this_computer = false;
    app.on_key(KeyEvent::from(KeyCode::Enter));
    let (hint, _) = app.hint.as_ref().expect("a hint shows");
    assert!(hint.starts_with("http://localhost:5173 · "), "{hint}");

    app.on_key(KeyEvent::from(KeyCode::Esc));
    assert!(app.overlays.is_empty());
}

#[test]
fn fuzzy_is_a_subsequence_match() {
    assert!(fuzzy("rx", &["Rex"]));
    assert!(fuzzy("", &["anything"]));
    assert!(!fuzzy("xr", &["Rex"]));
    assert!(fuzzy("web", &["Rex", "~/mycode/web"]));
}

#[tokio::test]
async fn the_chat_on_screen_is_marked_read() {
    let mut app = test_app();
    let bot = Bot::parse(&json!({"id": "b", "name": "Bot", "unread": 2})).expect("a bot with an id parses");
    app.bots.insert("b".into(), bot);
    app.selected = Some("b".into());
    (app.width, app.term_focused) = (Width::Wide, true);
    app.tick();
    assert!(app.reading.contains("b"));
}

#[tokio::test]
async fn r_on_a_picked_message_replies_to_it() {
    let mut app = test_app();
    app.bots.insert("b".into(), Bot::parse(&json!({"id": "b", "name": "Bot"})).expect("a bot with an id parses"));
    app.selected = Some("b".into());
    for (seq, kind) in [(1, "user"), (2, "agent")] {
        let v = json!({"botId": "b", "id": format!("e{seq}"), "seq": seq, "turn": 1, "kind": kind,
            "data": {"text": "hi", "final": true}});
        let (bot, e) = Entry::parse(&v).expect("a full entry parses");
        app.entries.entry(bot).or_default().insert(e.seq, e);
    }
    app.step_pick(0);
    assert_eq!(app.pick.as_deref(), Some("e2"), "a fresh pick is the newest message");
    app.step_pick(-1);
    let r = crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('r'));
    assert!(app.pick_key(r));
    assert_eq!(app.reply.as_deref(), Some("e1"));
    assert_eq!(app.replying_to().map(Entry::quoted).as_deref(), Some("hi"));
    assert!(app.typing && app.pick.is_none());
}

/// 选中原消息后 e 打开独立编辑器，取消保留草稿，回车发送同一来源。
#[tokio::test]
async fn stopped_message_key_edits_and_resends_without_touching_the_draft() {
    use axum::{Json, Router, routing::post};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (seen, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().route(
        "/api/resendStoppedMessage",
        post(move |Json(data): Json<Value>| {
            // 只接住终端发出的重发请求，由正常回包路径关闭对应窗口。
            let _ = seen.send(data);
            async { Json(json!({})) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (tx, mut replies) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(Client::new(&url, Some("token")), tx, url);
    app.bots.insert("b".into(), Bot::parse(&json!({"id":"b","name":"Bot"})).unwrap());
    app.selected = Some("b".into());
    app.width = Width::Wide;
    app.drafts.insert("b".into(), Editor::with("separate draft"));
    let (bot, entry) = Entry::parse(&json!({
        "id":"old", "botId":"b", "seq":1, "kind":"user",
        "data":{"text":"original request", "stoppedForResend":true}
    }))
    .unwrap();
    app.entries.entry(bot).or_default().insert(entry.seq, entry);
    app.on_key(KeyEvent::from(KeyCode::Char('r')));
    app.on_key(KeyEvent::from(KeyCode::Char('e')));
    assert!(matches!(app.overlays.last(), Some(Overlay::Fields(f)) if f.inputs[0].ed.text == "original request"));
    app.on_paste(" will be discarded");
    app.on_key(KeyEvent::from(KeyCode::Esc));
    assert!(app.overlays.is_empty());
    app.on_key(KeyEvent::from(KeyCode::Char('e')));
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.on_paste("revised request");
    app.on_key(KeyEvent::from(KeyCode::Enter));
    app.on_paste(" must not alter the submission");
    let request = tokio::time::timeout(Duration::from_secs(5), requests.recv()).await.unwrap().unwrap();
    assert_eq!(request["botId"], "b");
    assert_eq!(request["entryId"], "old");
    assert_eq!(request["text"], "revised request");
    assert!(request["clientNonce"].is_string());
    assert!(matches!(app.overlays.last(), Some(Overlay::Fields(f)) if f.inputs[0].ed.text == "revised request"));
    let answer = tokio::time::timeout(Duration::from_secs(5), replies.recv()).await.unwrap().unwrap();
    app.on_msg(answer);
    assert!(app.overlays.is_empty());
    assert_eq!(app.drafts["b"].text, "separate draft");
}

#[tokio::test]
async fn a_calls_messages_hide_behind_its_line() {
    let mut app = test_app();
    let messages = [
        (1, "user", json!({"text": "spoken", "call": "c"})),
        (2, "agent", json!({"text": "reply", "final": true, "call": "c"})),
        (3, "user", json!({"text": "on a live call", "call": "live"})),
        (4, "agent", json!({"text": "log.txt (3 bytes)", "final": true, "files": [{"name": "log.txt"}], "call": "c"})),
        (5, "notice", json!({"text": "Release plan", "callSeconds": 26, "call": "c"})),
    ];
    for (seq, kind, data) in messages {
        let v = json!({"botId": "b", "id": format!("e{seq}"), "seq": seq, "turn": 1, "kind": kind, "data": data});
        let (bot, e) = Entry::parse(&v).expect("a full entry parses");
        app.entries.entry(bot).or_default().insert(e.seq, e);
    }
    let shown: Vec<&str> = app.lane("b").iter().map(|e| e.id.as_str()).collect();
    assert_eq!(shown, ["e4", "e5"], "a call's messages hide, also while it lasts (on another device); a file stays");
    assert!(app.lane("b").last().is_some_and(|e| e.unfolds()), "the call's line opens its conversation");
}

#[tokio::test]
async fn lead_role_opens_from_the_keyboard_and_badge_without_changing_selection() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend};
    let mut app = test_app();
    for (id, lead) in [("lead", true), ("other", false)] {
        app.bots.insert(id.into(), Bot::parse(&json!({"id": id, "name": id, "lead": lead})).expect("valid bot"));
    }
    app.selected = Some("other".into());
    app.on_key(KeyEvent::from(KeyCode::Char('I')));
    assert!(app.overlays.is_empty(), "ordinary bots have no lead explanation");
    app.selected = Some("lead".into());
    app.on_key(KeyEvent::from(KeyCode::Char('I')));
    assert!(matches!(app.overlays.last(), Some(Overlay::LeadAgent(0))));
    app.on_key(KeyEvent::from(KeyCode::Esc));
    assert!(app.overlays.is_empty());
    app.selected = Some("other".into());
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("terminal");
    terminal.draw(|frame| crate::tui::view::draw(frame, &mut app)).expect("draw roster");
    let badge = app.hits.clicks.iter().find(|(_, hit)| matches!(hit, Click::LeadAgent)).expect("lead badge").0;
    app.on_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: badge.x,
        row: badge.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(app.overlays.last(), Some(Overlay::LeadAgent(0))));
    assert_eq!(app.selected.as_deref(), Some("other"));
    app.on_key(KeyEvent::from(KeyCode::Enter));
    assert!(app.overlays.is_empty());
}
