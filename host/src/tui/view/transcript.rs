//! A chat's lines: messages, the messages replies quote, turns and reactions.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::super::app::{App, Bot, Click, Entry, Exchange, Item, Kind, Outcome, Status, group};
use super::super::l10n::tr;
use super::super::md::{self, truncate, width as w};
use super::buffer::u;
use super::chat::with_bg;
use super::permission::{decided_line, permission_card};
use super::roster::plain;
use super::style::{FACE, bot_color, face_style, person, spin, theme};
use super::time::clock;

pub(super) struct Built {
    pub(super) lines: Vec<Line<'static>>,
    /// (line index, x offset, width, click)
    pub(super) buttons: Vec<(usize, u16, u16, Click)>,
    /// Each message's (entry id, first line, end line), for picking one to reply to.
    pub(super) messages: Vec<(String, usize, usize)>,
}

struct TurnInfo {
    steps: usize,
    files: BTreeSet<String>,
    /// The turn's last message to the user: the steps line goes under it.
    last_message: Option<String>,
}

fn turn_info(entries: &[&Entry]) -> HashMap<i64, TurnInfo> {
    let mut m: HashMap<i64, TurnInfo> = HashMap::new();
    for e in entries {
        let ti = m.entry(e.turn).or_insert_with(|| TurnInfo { steps: 0, files: BTreeSet::new(), last_message: None });
        // Counted as the working line counts them while the turn runs.
        ti.steps += usize::from(e.is_working_step());
        match e.kind {
            Kind::Tool => {
                for d in e.data["diffs"].as_array().into_iter().flatten() {
                    if let Some(p) = d["path"].as_str() {
                        ti.files.insert(p.to_owned());
                    }
                }
            }
            Kind::Agent if e.is_final() => ti.last_message = Some(e.id.clone()),
            _ => {}
        }
    }
    m
}

pub(super) fn gap(out: &mut Built) {
    if !out.lines.is_empty() {
        out.lines.push(Line::default());
    }
}

pub(super) fn name_style(color: &str) -> Style {
    let t = theme();
    if t.color { Style::default().fg(bot_color(color)).add_modifier(Modifier::BOLD) } else { t.bold }
}

pub(super) fn build_chat(app: &App, b: &Bot, width: usize) -> Built {
    let t = theme();
    let mut out = Built { lines: vec![], buttons: vec![], messages: vec![] };
    let entries = app.chat(&b.id);
    let info = turn_info(&entries);
    if entries.is_empty() {
        intro(&mut out, app, b, width);
        super::activity::held_deliveries(&mut out, app, b, width);
        return out;
    }
    if !app.history_complete(&b.id) {
        out.lines.push(Line::from(Span::styled(" ↑ older messages load when you scroll up", t.dim)));
    }
    // 为每个等确认的成员找到最近一条可见的最终回复。
    let mut pending = BTreeSet::new();
    if app.group_session_contexts
        && let Some((room, snapshot)) = &app.group_contexts
        && room == &b.id
    {
        pending.extend(snapshot["members"].as_array().into_iter().flatten().filter_map(|m| m["botId"].as_str()));
    }
    for entry in &entries {
        for row in entry.data["deliveryRows"].as_array().into_iter().flatten() {
            if row["groupHandoff"]["phase"] == "draft"
                && let Some(author) = row["targetBotId"].as_str()
            {
                pending.insert(author);
            }
        }
    }
    let pending_headers: BTreeSet<&str> = entries
        .iter()
        .rev()
        .filter_map(|entry| {
            (entry.kind == Kind::Agent
                && entry.is_final()
                && entry.data["author"].as_str().is_some_and(|author| pending.remove(author)))
            .then_some(entry.id.as_str())
        })
        .collect();
    // A bot's messages arrive whole (Grok Bot's `send_message`); what it writes along the way is trace.
    for item in group(&b.id, &entries) {
        match item {
            Item::Entry(e) => entry_lines(&mut out, app, b, e, &info, width, pending_headers.contains(e.id.as_str())),
            Item::Group(g) => {
                let from = out.lines.len();
                let lead = format!("{} messages with ", g.count);
                bot_message_line(&mut out, app, g.first, (&g.peer, g.peer_name.as_deref()), &lead, g.failed, from);
            }
        }
    }
    // A turn in flight: who's on it and what they're doing.
    // A message doesn't end the turn: the bot may send several.
    if app.shows_activity(b) {
        super::activity::activity(&mut out, app, b, &entries, width, super::super::details::enabled());
    } else if let Some(group) = b.away().filter(|_| b.busy()) {
        // Busy in a group it's in.
        let place = app.author_name(Some(group));
        gap(&mut out);
        let line = if b.status == Status::NeedsInput {
            Span::styled(format!(" ◆ Needs you in {place} · ! opens it"), t.amber)
        } else {
            Span::styled(format!(" {} Working in {place}", spin(app)), t.secondary)
        };
        out.lines.push(Line::from(line));
    }
    super::activity::held_deliveries(&mut out, app, b, width);
    out
}

/// An empty chat: who this is and how it works.
fn intro(out: &mut Built, app: &App, b: &Bot, width: usize) {
    let t = theme();
    out.lines.push(Line::default());
    if !b.group {
        for row in FACE {
            out.lines.push(Line::from(vec![Span::raw("  "), Span::styled(row, face_style(&b.color))]));
        }
        out.lines.push(Line::default());
    }
    out.lines.push(Line::from(vec![Span::raw("  "), Span::styled(b.name.clone(), t.bold)]));
    let (meta, hello) = if b.group {
        let names: Vec<String> = b.members.iter().map(|m| app.author_name(Some(m))).collect();
        (
            format!("group · {}", names.join(", ")),
            b.group_leader().and_then(|id| app.bots.get(id)).map_or_else(
                || {
                    tr(if b.stage.as_ref().is_some_and(|stage| !stage.leader_id.is_empty()) {
                        "Choose a recipient with @"
                    } else {
                        "Ask everyone · @ to ask one bot"
                    })
                    .into_owned()
                },
                |bot| tr("Ask {name} · @ to choose another recipient").replace("{name}", &bot.name),
            ),
        )
    } else {
        (
            format!("{} · {}", b.backend, b.folder(&app.home)),
            format!("Say what you need. {} works in the background and pings you when it's done or needs you.", b.name),
        )
    };
    out.lines.push(Line::from(vec![Span::raw("  "), Span::styled(meta, t.secondary)]));
    if b.group && !b.description.is_empty() {
        out.lines.extend(md::wrap(
            &[Span::styled(b.description.clone(), t.text)],
            width,
            &[Span::raw("  ")],
            &[Span::raw("  ")],
        ));
    }
    out.lines.push(Line::default());
    out.lines.extend(md::wrap(&[Span::styled(hello, t.secondary)], width, &[Span::raw("  ")], &[Span::raw("  ")]));
}

/// One chat entry.
/// 按消息类型生成终端内容，投递卡按来源事件和 attempt 显示。
/// 按消息类型渲染聊天内容；派工卡只在显式展开后显示投递详情，原文只出现在来源消息。
fn entry_lines(
    out: &mut Built,
    app: &App,
    b: &Bot,
    e: &Entry,
    info: &HashMap<i64, TurnInfo>,
    width: usize,
    handoff_pending: bool,
) {
    let t = theme();
    // In a group each reply is its author's; elsewhere the bot's own.
    let author = if b.group { app.bots.get(e.data["author"].as_str().unwrap_or_default()) } else { Some(b) };
    match e.kind {
        Kind::User => {
            gap(out);
            let from = out.lines.len();
            let mut head = vec![
                Span::styled(" you", t.secondary.add_modifier(Modifier::BOLD)),
                Span::styled(format!(" {}", clock(e.created_at)), t.dim),
            ];
            if e.data["status"] == "cancelled" {
                head.push(Span::styled(" · not sent", t.red));
            } else if e.data["stoppedForResend"] == true {
                head.push(Span::styled(format!(" · {}", tr("Stopped.")), t.dim));
                if e.can_resend()
                    && b.stage.as_ref().is_none_or(|stage| !stage.read_only())
                    && app.pick.as_deref() == Some(e.id.as_str())
                {
                    head.push(Span::styled(format!(" · e {}", tr("Edit and resend")), t.secondary));
                }
            }
            out.lines.push(Line::from(head));
            out.lines.extend(quote_line(e, width));
            let mut body = if e.text().is_empty() {
                vec![]
            } else {
                md::wrap(
                    &[Span::styled(e.text().to_owned(), t.text)],
                    width.saturating_sub(1),
                    &[Span::raw(" › ")],
                    &[Span::raw("   ")],
                )
            };
            for (name, size) in e.attachments() {
                body.push(Line::from(vec![
                    Span::styled(" ▤ ", t.dim),
                    Span::styled(truncate(name, width.saturating_sub(14)), t.text),
                    Span::styled(format!("  {}", file_size(size)), t.dim),
                ]));
            }
            out.lines.extend(with_bg(body, width, t.band));
            reactions(out, app, e);
            out.messages.push((e.id.clone(), from, out.lines.len()));
        }
        Kind::Agent if e.is_final() => {
            gap(out);
            let from = out.lines.len();
            let (name, color) = match author {
                Some(a) => (a.name.clone(), a.color.as_str()),
                None => ("A deleted bot".to_owned(), "gray"),
            };
            let mut head = vec![Span::styled(format!(" {name}"), name_style(color))];
            if handoff_pending {
                if app.group_session_contexts {
                    if let Some((room, snapshot)) = &app.group_contexts
                        && room == &b.id
                        && let Some(member) = snapshot["members"]
                            .as_array()
                            .and_then(|rows| rows.iter().find(|m| m["botId"] == e.data["author"]))
                    {
                        if member["used"].is_u64() {
                            let reading = super::super::manage::context_reading(
                                member,
                                snapshot["basis"].as_u64().unwrap_or(512_000),
                            );
                            head.push(Span::styled(format!(" · {reading}"), t.secondary));
                            // 和用量共用原有显示条件，未知档位保持空白。
                            if let Some(model) = member["actualModelName"].as_str() {
                                let effort = member["reasoning"]
                                    .as_str()
                                    .map_or_else(String::new, |level| format!(" {}", tr(level)));
                                head.push(Span::styled(format!(" · {model}{effort}"), t.secondary));
                            }
                        }
                        // 未上报读数也保留待确认派工的入口；键盘和鼠标均进入同一摘要。

                        if super::super::manage::context_action(member) {
                            let label = format!(" · [{}]", tr("Open new session"));
                            // 窄终端为按钮和时间另起一行，避免显示被截掉而点击区域仍留在屏外。
                            if head.iter().map(Span::width).sum::<usize>() + w(&label) + 8 > width {
                                out.lines.push(Line::from(std::mem::take(&mut head)));
                            }
                            let x = u(head.iter().map(Span::width).sum::<usize>());
                            let width = u(w(&label));
                            out.buttons.push((
                                out.lines.len(),
                                x,
                                width,
                                Click::MemberSession(
                                    b.id.clone(),
                                    e.data["author"].as_str().unwrap_or_default().to_owned(),
                                ),
                            ));
                            head.push(Span::styled(label, t.amber));
                        }
                    }
                } else {
                    head.push(Span::styled(" · 待确认新开会话", t.amber));
                }
            }
            head.push(Span::styled(format!(" {}", clock(e.created_at)), t.dim));
            out.lines.push(Line::from(head));
            if let Some(title) = app.artifact_title(e) {
                out.lines.push(Line::from(Span::styled(
                    format!(" ▤ Artifact: {}", truncate(&title, width.saturating_sub(10))),
                    t.text,
                )));
                out.lines.push(Line::from(Span::styled(
                    "   Select this message, then o opens it in the browser · f saves it",
                    t.dim,
                )));
            } else if let Some(files) = e.data["files"].as_array().filter(|files| !files.is_empty()) {
                for file in files {
                    let name = file["name"].as_str().unwrap_or("file");
                    let size = file["size"].as_u64().unwrap_or(0);
                    out.lines.push(Line::from(Span::styled(
                        format!(" ▤ {} · {}", truncate(name, width.saturating_sub(18)), file_size(size)),
                        t.text,
                    )));
                    out.lines.push(Line::from(Span::styled(
                        "   Select this message, then f to download · f again cancels",
                        t.dim,
                    )));
                }
            } else {
                out.lines.extend(md::render(e.text(), width, 1));
            }
            reactions(out, app, e);
            out.messages.push((e.id.clone(), from, out.lines.len()));
            if let Some(ti) = info.get(&e.turn).filter(|ti| ti.steps > 0 && ti.last_message.as_ref() == Some(&e.id)) {
                let files = if ti.files.is_empty() {
                    String::new()
                } else {
                    format!(" · {} file{} changed", ti.files.len(), if ti.files.len() == 1 { "" } else { "s" })
                };
                out.lines.push(Line::from(Span::styled(
                    format!("   ↳ {} step{}{files} · o opens them", ti.steps, if ti.steps == 1 { "" } else { "s" }),
                    t.dim,
                )));
            }
        }
        Kind::Permission => {
            gap(out);
            if e.pending() {
                // A card in a group is its asking bot's.
                permission_card(out, app, e, author.unwrap_or(b), width);
            } else {
                decided_line(out, e);
            }
        }
        // Of memory and context, only a fresh conversation gets a line: memory lives in the bot's memory settings, a
        // summary keeps the same conversation going, and a kept handoff changed nothing.
        Kind::Notice
            if e.data["memory"].is_object()
                || e.data["memoryFile"].is_object()
                || e.data["compaction"].is_object()
                || e.data["handoff"]["status"] == "kept" => {}
        Kind::Notice => {
            let from = out.lines.len();
            if let Some(x) = Exchange::of(&b.id, e) {
                let lead = format!("{} ", x.verb());
                let failed = matches!(x.outcome, Outcome::Failed(_));
                bot_message_line(out, app, e, (x.peer(), x.peer_name.as_deref()), &lead, failed, from);
                return;
            }
            // 派工卡只显示一行摘要；正文属于原消息，不进入折叠详情。
            let text = if e.data["deliveryRows"].is_array() {
                let mut targets = app.group_guidance(&b.id, e);
                let guide = match (targets.next(), targets.next()) {
                    (Some(_), Some(_)) => " · S 选择引导成员".to_owned(),
                    (Some((_, _, name)), None) => format!(" · S 引导 {name}"),
                    _ => String::new(),
                };
                format!(
                    "{}{guide} · o {}详情",
                    e.notice_text(),
                    if app.unfolded.contains(&e.id) { "收起" } else { "展开" }
                )
            } else if let Some(status) = e.data["connectionRequest"]["status"].as_str() {
                let hint = if e.data["connectionRequest"]["kind"] == "agent" { "C signs in" } else { "C connects" };
                format!(
                    "{} · {} · {}",
                    e.data["connectionRequest"]["title"].as_str().unwrap_or("Connect service"),
                    e.notice_text(),
                    if status == "pending" { hint } else { status }
                )
            } else if let Some(status) = e.data["handoff"]["status"].as_str() {
                // The chat starts over with a handoff: read it, edit it or keep the conversation while it's a draft.
                // 容量提醒需要确认后才放行已排队的消息。
                let hint = match (status, e.data["handoff"]["reason"].as_str()) {
                    ("draft", Some("groupCapacity")) => " · o 查看摘要 · e 编辑 · ↵ 确认",
                    ("draft", Some("capacity")) => " · o shows it · e edits · ↵ starts new · K tries current",
                    ("draft", _) => " · o shows it · e edits · K keeps this chat",
                    _ => " · o shows it",
                };
                format!("{}{hint}", e.notice_text())
            } else if e.data["agentSwitch"].is_object() {
                // Another agent took over (or the bot's own came back): `o` shows what it was told.
                let hint = if unfoldable(e).is_some() { " · o shows what it carried" } else { "" };
                format!("↪ {}{hint}", e.notice_text())
            } else if e.call().is_some() {
                // A voice call's line: its title and length; `o` shows the conversation.
                format!("{} · o shows the call", e.notice_text())
            } else if app.fallback_owner(&b.id, e).is_some() {
                format!("{} · A adds a fallback", e.notice_text())
            } else if e.retries() {
                format!("{} · F tries again", e.notice_text())
            } else {
                e.notice_text()
            };
            gap(out);
            // 窄终端也只占一行，完整成员状态仍可用 o 展开查看。
            if e.data["deliveryRows"].is_array() {
                let text = if app.group_session_contexts
                    && let Some(rows) = e.data["deliveryRows"].as_array()
                {
                    ["draft", "approved", "switched", "sent"]
                        .into_iter()
                        .find(|phase| rows.iter().any(|row| row["groupHandoff"]["phase"] == *phase))
                        .map_or(text, |phase| {
                            tr(match phase {
                                "draft" => "Waiting for a new session",
                                "sent" => "New session started. Original dispatch resumed.",
                                _ => "Preparing a new session",
                            })
                            .into_owned()
                        })
                } else {
                    text
                };
                let (prefix, style) = if e.data["style"] == "error" { (" × ", t.red) } else { (" · ", t.dim) };
                out.lines.push(Line::from(Span::styled(truncate(&format!("{prefix}{text}"), width), style)));
            } else {
                match e.data["style"].as_str() {
                    Some("error") => out.lines.extend(md::wrap(
                        &[Span::styled(text, t.red)],
                        width,
                        &[Span::styled(" × ", t.red)],
                        &[Span::raw("   ")],
                    )),
                    _ => out.lines.extend(md::wrap(
                        &[Span::styled(text, t.dim)],
                        width,
                        &[Span::styled(" · ", t.dim)],
                        &[Span::raw("   ")],
                    )),
                }
            }
            if !app.group_session_contexts
                && let Some(rows) = e.data["deliveryRows"].as_array()
            {
                let mut draft_index = 0;
                for row in rows {
                    let name = app.author_name(row["targetBotId"].as_str());
                    let hint = match row["groupHandoff"]["phase"].as_str() {
                        Some("draft") if row["groupHandoff"]["shared"] == true => {
                            "待确认新开会话 · 也会切换私聊会话 · ↵ 去私聊查看交接"
                        }
                        Some("draft") => "待确认新开会话 · ↵ 新开会话",
                        Some("approved" | "switched") => "正在准备新会话",
                        Some("sent") => "已新开会话，原派工已接续",
                        _ => continue,
                    };
                    if row["groupHandoff"]["phase"] == "draft" {
                        draft_index += 1;
                    }
                    let choice = if row["groupHandoff"]["phase"] == "draft" && (1..=9).contains(&draft_index) {
                        format!("{draft_index} · ")
                    } else {
                        String::new()
                    };
                    out.lines.push(Line::from(Span::styled(
                        truncate(&format!("   {choice}{name} · {hint}"), width),
                        t.amber,
                    )));
                }
            }
            let folded = unfoldable(e);
            if app.unfolded.contains(&e.id) {
                let full = if let Some(rows) = e.data["deliveryRows"].as_array() {
                    let mut details = vec![format!(
                        "第 {} 次投递{}",
                        e.data["deliveryAttempt"].as_i64().unwrap_or(1),
                        if e.data["parentDeliveryId"].is_string() { " · 重试投递" } else { "" }
                    )];
                    for row in rows {
                        let reason = row["detail"]
                            .as_str()
                            .filter(|text| !text.is_empty())
                            .map(|text| format!(" · {text}"))
                            .unwrap_or_default();
                        details.push(format!(
                            "{}：{}{reason}",
                            if row["executor"] == "host" {
                                "Host".into()
                            } else {
                                app.author_name(row["targetBotId"].as_str())
                            },
                            Entry::delivery_status(row["status"].as_str().unwrap_or_default())
                        ));
                        details.extend(activity_lines(row));
                    }
                    if rows.iter().any(|row| {
                        (row["executor"] != "host" || app.group_local_tasks)
                            && matches!(row["status"].as_str(), Some("failed" | "interrupted" | "noReply"))
                    }) {
                        details.push("F 重试失败的派工".into());
                    }
                    details
                } else {
                    folded.map_or_else(|| call_lines(app, b, e), |f| vec![f.to_owned()])
                };
                for text in full {
                    out.lines.extend(md::wrap(
                        &[Span::styled(text, t.dim)],
                        width,
                        &[Span::raw("   │ ")],
                        &[Span::raw("   │ ")],
                    ));
                }
            }
            if e.data["connectionRequest"].is_object() || e.unfolds() || e.retries() || e.adds_fallback() {
                out.messages.push((e.id.clone(), from, out.lines.len()));
            }
        }
        _ => {}
    }
}

/// A voice call's conversation, oldest first: what was said (the voice's transcript) and the messages the call
/// carried, which the chat shows only here.
fn call_lines(app: &App, b: &Bot, line: &Entry) -> Vec<String> {
    let Some(call) = line.call() else { return Vec::new() };
    let mut said: Vec<(i64, String)> = line.data["transcript"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|l| {
            let who = if l["from"] == "user" { "you" } else { "voice" };
            (l["at"].as_i64().unwrap_or(line.created_at), format!("{who}: {}", l["text"].as_str().unwrap_or_default()))
        })
        .collect();
    let fetched = app.call_entries.get(call);
    if fetched.is_none() {
        said.push((i64::MAX, "loading the call…".to_owned()));
    }
    // What the host sent of the call (`callEntries`) and the chat loaded here, each entry once (the chat's copy).
    let held = app.entries.get(&b.id).into_iter().flat_map(|m| m.values());
    let carried: BTreeMap<i64, &Entry> =
        fetched.into_iter().flatten().chain(held).filter(|e| e.call() == Some(call)).map(|e| (e.seq, e)).collect();
    for e in carried.into_values().filter(|e| e.kind == Kind::User || e.is_final()) {
        let who = match (e.kind, e.data["from"].as_str()) {
            (Kind::User, Some("voice")) => "voice → bot",
            (Kind::User, _) => "you",
            _ => b.name.as_str(),
        };
        said.push((e.created_at, format!("{who}: {}", e.text())));
    }
    said.sort_by_key(|(at, _)| *at);
    said.into_iter().map(|(_, text)| text).collect()
}

/// The full text a chat line folds away: what a handoff carries, or what an agent taking over was told.
pub(in crate::tui) fn unfoldable(e: &Entry) -> Option<&str> {
    e.data["handoff"]["text"].as_str().or_else(|| e.data["agentSwitch"]["carried"].as_str()).filter(|t| !t.is_empty())
}

/// A bot-to-bot exchange, or a run of them, as one compact line ("· Messaged ▌O▐ Owen",
/// "· 3 messages with ▌O▐ Owen"); click opens the conversation with `peer`.
/// Only a failure is marked: its text lives in the conversation sheet. A peer on another
/// computer goes by the name its exchanges carry.
fn bot_message_line(
    out: &mut Built,
    app: &App,
    e: &Entry,
    (peer, remote): (&str, Option<&str>),
    lead: &str,
    failed: bool,
    from: usize,
) {
    let t = theme();
    gap(out);
    let (name, color) =
        app.bots.get(peer).map_or((remote.unwrap_or("A deleted bot"), "gray"), |p| (p.name.as_str(), p.color.as_str()));
    let mark = if failed { Span::styled(" × ", t.red) } else { Span::styled(" · ", t.dim) };
    let mut line = vec![
        Span::styled(lead.to_owned(), t.secondary),
        person(app, peer),
        Span::raw(" "),
        Span::styled(name.to_owned(), name_style(color)),
    ];
    if failed {
        line.push(Span::styled(" · failed", t.red));
    }
    let width = u(line.iter().map(|s| w(&s.content)).sum());
    out.buttons.push((out.lines.len(), 3, width, Click::BotChat(e.id.clone())));
    line.insert(0, mark);
    out.lines.push(Line::from(line));
    out.messages.push((e.id.clone(), from, out.lines.len()));
}

/// A message's reactions, under it: the user's, then the bots', each emoji with who chose it.
fn reactions(out: &mut Built, app: &App, e: &Entry) {
    let mut r: Vec<String> =
        e.data["reactions"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(str::to_owned)).collect();
    let mut bots: Vec<(&str, Vec<String>)> = vec![];
    for b in e.data["botReactions"].as_array().into_iter().flatten() {
        let (Some(emoji), Some(bot)) = (b["emoji"].as_str(), app.bots.get(b["bot"].as_str().unwrap_or_default()))
        else {
            continue;
        };
        match bots.iter_mut().find(|(e, _)| *e == emoji) {
            Some((_, names)) => names.push(bot.name.clone()),
            None => bots.push((emoji, vec![bot.name.clone()])),
        }
    }
    r.extend(bots.into_iter().map(|(emoji, names)| format!("{emoji} {}", names.join(", "))));
    if !r.is_empty() {
        out.lines.push(Line::from(Span::raw(format!("   {}", r.join("  ")))));
    }
}

/// A user message on one line: its text, then its files.
pub(super) fn user_line(e: &Entry) -> String {
    let files = e.attachments().iter().map(|(n, _)| format!("▤ {n}")).collect::<Vec<_>>().join("  ");
    [e.text(), files.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("  ")
}

/// 派工详情和成员弹层共用时间线文案。
pub(super) fn activity_lines(row: &serde_json::Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(at) = row["startedAt"].as_i64() {
        lines.push(format!("{} · {}", clock(at), tr("Started assignment")));
    }
    for step in row["activity"].as_array().into_iter().flatten() {
        let state = tr(match step["status"].as_str() {
            Some("completed") => "Step completed",
            Some("failed") => "Step failed",
            Some("interrupted") => "Step interrupted",
            _ if row["status"] == "started" => "In progress",
            _ => "Step started",
        });
        lines.push(format!(
            "{} · {} · {state}",
            clock(step["at"].as_i64().unwrap_or_default()),
            tr(step["label"].as_str().unwrap_or("Using a tool"))
        ));
    }
    lines
}

pub(in crate::tui) fn file_size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{} KB", bytes / 1024),
        _ => format!("{}.{} MB", bytes / 1_048_576, bytes % 1_048_576 * 10 / 1_048_576),
    }
}

/// The message a reply answers, on one line above its text.
fn quote_line(e: &Entry, width: usize) -> Option<Line<'static>> {
    let text = plain(e.data["replyTo"]["text"].as_str()?);
    Some(Line::from(Span::styled(format!(" ↳ “{}”", truncate(&text, width.saturating_sub(6))), theme().dim)))
}

#[cfg(test)]
mod tests;
