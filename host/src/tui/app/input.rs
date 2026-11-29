//! Keys, pastes and the mouse on the main screen and the composer.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;
use serde_json::json;

use crate::store::StageGroup;

use super::editor::move_line;
use super::{
    After, App, Click, Confirm, ConfirmAct, Editor, Field, Focus, Goto, GroupField, Kind, Mark, NewBotField, Overlay,
    PendingSend, Status, TraceMode, Width, mismatch_text, page, tilde,
};

impl App {
    /// 粘贴更新可编辑草稿，并刷新当前聊天的斜杠候选。
    pub fn on_paste(&mut self, s: &str) {
        if let Some(sh) = self.shell.as_ref().filter(|s| s.exited.is_none()) {
            let _ = sh.input.send(s.as_bytes().to_vec());
            return;
        }
        // 行内编辑提交后冻结文案，忽略等待回执时的粘贴。
        if matches!(self.overlays.last(), Some(Overlay::Fields(fields))
            if fields.saving && matches!(fields.submit, crate::tui::manage::Submit::ResendStopped { .. }))
        {
            return;
        }
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(ed) = self.top_editor() {
            ed.insert(&s);
        } else if !matches!(self.overlays.last(), Some(Overlay::StageGroup(_) | Overlay::StageDetails(_)))
            && let Some(key) = self.selected.clone()
            && self.bots.get(&key).is_none_or(|bot| bot.stage.as_ref().is_none_or(|stage| !stage.read_only()))
        {
            self.typing = true;
            self.focus = Focus::Chat;
            // A file dragged onto the terminal pastes its path: attach it.
            if let Some(paths) = dropped_files(&s) {
                self.files.entry(key).or_default().extend(paths);
            } else {
                self.drafts.entry(key.clone()).or_default().insert(&s);
                self.pasted.entry(key).or_default().push(s);
                self.slash_typed();
            }
        }
    }

    /// 仅返回当前可编辑的字段，阶段详情与聊天共用粘贴入口。
    fn top_editor(&mut self) -> Option<&mut Editor> {
        match self.overlays.last_mut()? {
            Overlay::Goto(g) => Some(&mut g.query),
            Overlay::Help(e) => Some(e),
            Overlay::NewBot(n) => (n.field == NewBotField::Name).then_some(&mut n.name),
            Overlay::Folder(p) => Some(&mut p.query),
            Overlay::Group(g) => match g.field {
                GroupField::Name if g.session_source.is_none() => Some(&mut g.name),
                GroupField::About => Some(&mut g.about),
                GroupField::Search => Some(&mut g.query),
                _ => None,
            },
            Overlay::StageGroup(g) => g.editor(),
            Overlay::StageDetails(g) if !g.closed() && g.page == super::StageDetailsPage::Handoff && !g.busy => {
                Some(g.editor())
            }
            Overlay::Form(f) => match f.current() {
                Field::Name => Some(&mut f.name),
                Field::Instructions => Some(&mut f.instructions),
                Field::Model => Some(&mut f.model),
                _ => None,
            },
            Overlay::Market(m) => Some(&mut m.query),
            Overlay::Fields(f) => f.current().map(|i| &mut i.ed),
            Overlay::Routine(f) => Some(match f.field {
                super::super::manage::RoutineField::Name => &mut f.name,
                super::super::manage::RoutineField::Instruction => &mut f.instruction,
                super::super::manage::RoutineField::When => &mut f.when,
            }),
            _ => None,
        }
    }

    /// 群任务快捷键在聊天浏览和输入时可用，打开任务列表时保留草稿。
    pub fn on_key(&mut self, k: KeyEvent) {
        if self.shell.is_some() {
            self.shell_key(k);
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('k') {
            if matches!(self.overlays.last(), Some(Overlay::Goto(_))) {
                self.overlays.pop();
            } else {
                self.overlays.push(Overlay::Goto(Goto { query: Editor::default(), filter: 0, cursor: 0 }));
            }
            return;
        }
        if !self.overlays.is_empty() {
            self.overlay_key(k);
            return;
        }
        if ctrl && k.code == KeyCode::Char('p') && self.chat_visible() && self.bot().is_some_and(|bot| bot.group) {
            self.open_delivery_controls();
            return;
        }
        if self.typing {
            self.composer_key(k);
            return;
        }
        self.nav_key(k);
    }

    /// 输入阶段优先处理成员候选，确认选择不触发发送。
    fn composer_key(&mut self, k: KeyEvent) {
        let Some(key) = self.selected.clone() else {
            self.typing = false;
            return;
        };
        if self.bots.get(&key).and_then(|bot| bot.stage.as_ref()).is_some_and(StageGroup::read_only) {
            self.typing = false;
            self.flash("Stage closed");
            return;
        }
        // Esc 只隐藏当前查询；光标或正文变化后清除旧标记，避免相同查询永远被屏蔽。
        if self.mention_dismissed.as_ref().is_some_and(|(text, cursor)| {
            let draft = self.draft();
            text != &draft.text || *cursor != draft.cursor
        }) {
            self.mention_dismissed = None;
        }
        if self.slash_key(k) {
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let newline = k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
        let reply = self.reply.clone();
        let draft = self.drafts.entry(key.clone()).or_default();
        match k.code {
            KeyCode::Esc => self.typing = false,
            KeyCode::Enter if newline => draft.insert("\n"),
            // 长按确认只选中一次，候选关闭后的重复事件不会发送消息。
            KeyCode::Enter if k.kind == crossterm::event::KeyEventKind::Repeat => {}
            KeyCode::Char('j') if ctrl => draft.insert("\n"),
            KeyCode::Enter => {
                let text = draft.text.clone();
                let mentions = draft.mentions.clone();
                let files = self.files.get(&key).cloned().unwrap_or_default();
                if text.trim().is_empty() && files.is_empty() {
                    return;
                }
                if files.is_empty() && self.built_in_command(&text) {
                    return;
                }
                if let Some(m) = &self.mismatch {
                    // The draft stays; it sends once the update is done.
                    let why = mismatch_text(m, &self.host);
                    self.flash(&why);
                    return;
                }
                if self.sends.get(&key).is_some_and(|s| s.busy) {
                    self.flash("Sending…");
                    return;
                }
                let nonce = self
                    .sends
                    .get(&key)
                    .filter(|s| s.text == text && s.files == files && s.mentions == mentions)
                    .map_or_else(|| uuid::Uuid::new_v4().to_string(), |s| s.nonce.clone());
                self.sends.insert(
                    key.clone(),
                    PendingSend {
                        text: text.clone(),
                        mentions: mentions.clone(),
                        files: files.clone(),
                        nonce: nonce.clone(),
                        busy: true,
                    },
                );
                self.chat_scroll = 0;
                let mut body = json!({"botId": key, "text": text, "clientNonce": nonce,"mentions":mentions});
                if let Some(reply) = reply {
                    body["replyTo"] = reply.into();
                }
                if let Some(pasted) = self.pasted.get(&key).filter(|p| !p.is_empty()) {
                    body["pasted"] = json!(pasted);
                }
                let after = After::Sent(key);
                if files.is_empty() {
                    self.call("send", body, after);
                } else {
                    self.client.spawn_send_files(body, files, after, self.tx.clone());
                }
                self.flash("Sending… Your draft stays here until delivered.");
            }
            KeyCode::Backspace if draft.text.is_empty() => {
                if let Some(files) = self.files.get_mut(&key) {
                    files.pop();
                }
            }
            KeyCode::Char('c') if ctrl => {
                if draft.text.is_empty() {
                    self.flash("esc then s stops the bot");
                } else {
                    draft.clear();
                }
            }
            KeyCode::Up if draft.text.is_empty() => self.scroll_chat(1),
            KeyCode::Down if draft.text.is_empty() => self.scroll_chat(-1),
            KeyCode::PageUp => self.scroll_chat(page(self.chat_height)),
            KeyCode::PageDown => self.scroll_chat(-page(self.chat_height)),
            KeyCode::Up => move_line(draft, -1),
            KeyCode::Down => move_line(draft, 1),
            _ => {
                draft.key(k);
            }
        }
        self.slash_typed();
    }

    pub(super) fn scroll_chat(&mut self, delta: isize) {
        self.chat_scroll = self.chat_scroll.saturating_add_signed(delta);
    }

    pub(super) fn scroll_trace(&mut self, delta: isize) {
        self.trace_scroll = self.trace_scroll.saturating_add_signed(delta);
    }

    /// 处理聊天导航与恢复操作，群内重试保存指向实际成员。
    fn nav_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let half = page(self.chat_height) / 2;
        let narrow = self.width == Width::Narrow;
        let roster_page = narrow && !self.chat_page;
        if self.pick.is_some() && self.pick_key(k) {
            return;
        }
        match k.code {
            KeyCode::Char('c') if ctrl => self.flash("q quits"),
            KeyCode::Char('d') if ctrl => self.scroll_focused(-half),
            KeyCode::Char('u') if ctrl => self.scroll_focused(half),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('C') => self.open_connection(),
            KeyCode::Char('W')
                if self.group_session_contexts && !roster_page && self.bot().is_some_and(|b| b.group) =>
            {
                self.open_group_contexts();
            }
            KeyCode::Char('V') => {
                // 来源群恢复持有内存结果的成员，私聊保留当前成员入口。
                if let Some(bot) = self.bot() {
                    let targets: Vec<String> = self
                        .bots
                        .values()
                        .filter(|member| {
                            member.storage_error.is_some()
                                && (member.id == bot.id
                                    || (bot.group && member.working_chat.as_deref() == Some(&bot.id)))
                        })
                        .map(|member| member.id.clone())
                        .collect();
                    for target in targets {
                        self.call("retryDeliverySave", json!({"botId":target}), After::Nothing);
                    }
                }
            }
            KeyCode::Char('F') => self.retry_failed_run(),
            KeyCode::Char('I') if self.error.is_some() && self.bots.is_empty() => self.install_host(),
            KeyCode::Char('I') if self.bot().is_some_and(|b| b.lead) => self.overlays.push(Overlay::LeadAgent(0)),
            KeyCode::Char('?') => self.overlays.push(Overlay::Help(Editor::default())),
            KeyCode::Char('!') => self.jump(Mark::Need),
            KeyCode::Char('u') => self.jump(Mark::Unread),
            KeyCode::Char('[') => self.move_bot(-1),
            KeyCode::Char(']') => self.move_bot(1),
            KeyCode::Up if k.modifiers.contains(KeyModifiers::ALT) => self.move_section(-1),
            KeyCode::Down if k.modifiers.contains(KeyModifiers::ALT) => self.move_section(1),
            KeyCode::Char('K') => self.reorder_bot(-1),
            KeyCode::Char('J') => self.reorder_bot(1),
            KeyCode::Char(c @ '1'..='9') => {
                let i = (c as usize) - ('1' as usize);
                let pending = if roster_page { None } else { self.pending().map(|e| (e.id.clone(), e.options())) };
                match pending {
                    Some((entry, opts)) if !opts.is_empty() => {
                        if let Some((option, _, _)) = opts.get(i) {
                            self.answer(&entry, option);
                        }
                    }
                    _ => {
                        if let Some(id) = self.stop_at(i) {
                            self.select(&id);
                        }
                    }
                }
            }
            KeyCode::Char(c @ ('y' | 'a' | 'n' | 'N')) if !roster_page && self.pending().is_some() => {
                self.answer_kind(c);
            }
            KeyCode::Char('n') => self.new_bot(),
            KeyCode::Char('m') => self.new_group(),
            KeyCode::Char('i') if !roster_page => self.start_typing(),
            KeyCode::Enter => {
                if roster_page || self.focus == Focus::Roster {
                    if self.selected.is_some() {
                        self.chat_page = true;
                        self.focus = Focus::Chat;
                        self.start_typing();
                    }
                } else {
                    self.start_typing();
                }
            }
            KeyCode::Esc | KeyCode::Backspace => {
                if self.trace == TraceMode::Full {
                    self.trace = TraceMode::Off;
                    self.focus = Focus::Chat;
                } else if self.reply.is_some() {
                    self.reply = None;
                } else if narrow && self.chat_page {
                    self.chat_page = false;
                    self.focus = Focus::Roster;
                } else if self.focus == Focus::Trace {
                    self.focus = Focus::Chat;
                }
            }
            KeyCode::Tab | KeyCode::BackTab => self.cycle_focus(k.code == KeyCode::BackTab),
            KeyCode::Char('h') | KeyCode::Left => self.focus_side(-1),
            KeyCode::Char('l') | KeyCode::Right => self.focus_side(1),
            KeyCode::Char('j') | KeyCode::Down => self.line(1),
            KeyCode::Char('k') | KeyCode::Up => self.line(-1),
            KeyCode::PageDown => self.scroll_focused(-page(self.chat_height)),
            KeyCode::PageUp => self.scroll_focused(page(self.chat_height)),
            KeyCode::Char('g') | KeyCode::Home => {
                if self.focus == Focus::Trace {
                    self.trace_scroll = 0;
                } else {
                    self.chat_scroll = usize::MAX / 2;
                }
            }
            KeyCode::Char('G') | KeyCode::End => {
                if self.focus == Focus::Trace {
                    self.trace_scroll = usize::MAX / 2;
                } else {
                    self.chat_scroll = 0;
                }
            }
            KeyCode::Char('{') => self.step_turn(-1),
            KeyCode::Char('}') => self.step_turn(1),
            KeyCode::Char('>') => self.toggle_steps(),
            KeyCode::Char('t') => {
                self.trace = if self.trace == TraceMode::Pane { TraceMode::Off } else { TraceMode::Pane };
                if self.trace == TraceMode::Off && self.focus == Focus::Trace {
                    self.focus = Focus::Chat;
                }
                if self.width == Width::Narrow || self.width == Width::Mid {
                    self.trace = if self.trace == TraceMode::Off { TraceMode::Off } else { TraceMode::Full };
                }
            }
            KeyCode::Char('T') => {
                self.trace = if self.trace == TraceMode::Full { TraceMode::Off } else { TraceMode::Full };
                self.focus = if self.trace == TraceMode::Full { Focus::Trace } else { Focus::Chat };
            }
            KeyCode::Char('o') => {
                let Some(id) = self.selected.clone() else { return };
                // The newest turn in this lane that did something.
                self.trace_turn = self
                    .lane(&id)
                    .into_iter()
                    .filter(|e| matches!(e.kind, Kind::Tool | Kind::Plan))
                    .map(|e| e.turn)
                    .max();
                self.trace_scroll = 0;
                if self.trace == TraceMode::Off {
                    self.trace = if matches!(self.width, Width::Narrow | Width::Mid) {
                        TraceMode::Full
                    } else {
                        TraceMode::Pane
                    };
                }
                self.focus = Focus::Trace;
            }
            KeyCode::Char('b') => self.compact = !self.compact,
            KeyCode::Char('U') => self.overlays.push(Overlay::Usage(0)),
            KeyCode::Char('M') => self.open_memory(),
            KeyCode::Char('R') => self.open_routines(),
            KeyCode::Char('L') => self.open_library(),
            KeyCode::Char('A') => self.open_market(),
            KeyCode::Char('r' | 'v') if !roster_page && self.selected.is_some() => {
                self.chat_page = true;
                self.focus = Focus::Chat;
                self.step_pick(0);
            }
            KeyCode::Char('P') => self.open_pair(),
            KeyCode::Char('N') => self.open_network(),
            KeyCode::Char('s') => {
                if let Some(b) = self.bot() {
                    if matches!(b.status, Status::Working | Status::NeedsInput) || !b.delivery_controls.is_empty() {
                        let id = b.id.clone();
                        self.call("stop", json!({"botId": id}), After::Nothing);
                        self.flash("Stopping…");
                    } else {
                        self.flash("Not working right now");
                    }
                }
            }
            KeyCode::Char('S') => self.steer_next(),
            KeyCode::Char('D') => self.unqueue_last(),
            KeyCode::Char('*') => self.make_lead(),
            KeyCode::Char('x') => {
                // An older host keeps its lead.
                let kept = self.bot().is_some_and(|b| b.lead) && !self.lead_choice_supported();
                if let Some(b) = self.bot().filter(|_| !kept) {
                    let (detail, note) = if b.group {
                        ("Its conversation goes away.".into(), "Its bots stay.".into())
                    } else {
                        (
                            "Its conversation and settings go away.".into(),
                            format!("Files in {} stay where they are.", tilde(&b.cwd, &self.home)),
                        )
                    };
                    let c = Confirm {
                        title: format!("Delete {}?", b.name),
                        detail,
                        note,
                        button: if b.group { "Delete only group chat" } else { "Delete" },
                        // 老 Host 只有原删除入口；只有群确认框响应彻底删除快捷键。
                        act: if b.group && self.group_purge {
                            ConfirmAct::DeleteGroup(b.id.clone())
                        } else {
                            ConfirmAct::Delete(b.id.clone())
                        },
                    };
                    self.overlays.push(Overlay::Confirm(c));
                }
            }
            KeyCode::Char('e') => self.edit_bot(),
            KeyCode::Char('p') => {
                if let Some(b) = self.bot() {
                    let (id, pinned) = (b.id.clone(), !b.pinned);
                    self.call("updateBot", json!({"id": id, "pinned": pinned}), After::Nothing);
                }
            }
            KeyCode::Char('w') => self.ask_section(),
            KeyCode::Char('W') => self.ask_rename_section(),
            KeyCode::Char('z') => self.toggle_section(),
            KeyCode::Char('c') => self.copy_last(),
            _ => {}
        }
    }

    // ---------- mouse ----------

    /// 鼠标按持久目标分派操作，消息头与成员页复用同一摘要入口。
    pub fn on_mouse(&mut self, m: MouseEvent) {
        let at = Position::new(m.column, m.row);
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let d: isize = if m.kind == MouseEventKind::ScrollUp { -3 } else { 3 };
                if self.hits.trace.contains(at) {
                    self.scroll_trace(d);
                } else if self.hits.chat.contains(at) {
                    self.scroll_chat(-d);
                } else if self.hits.roster.contains(at) {
                    self.move_bot(d.signum());
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self.hits.clicks.iter().rev().find(|(r, _)| r.contains(at)).map(|(_, c)| c.clone());
                match hit {
                    Some(Click::LeadAgent) => self.overlays.push(Overlay::LeadAgent(0)),
                    Some(Click::Bot(id)) => {
                        self.overlays.clear();
                        self.select(&id);
                        self.focus = Focus::Roster;
                        if self.width == Width::Narrow {
                            self.chat_page = true;
                            self.focus = Focus::Chat;
                        }
                    }
                    Some(Click::Option { entry, option }) => self.answer(&entry, &option),
                    Some(Click::Filter(i)) => {
                        if let Some(Overlay::Goto(g)) = self.overlays.last_mut() {
                            g.filter = i;
                            g.cursor = 0;
                        } else {
                            self.overlays.push(Overlay::Goto(Goto { query: Editor::default(), filter: i, cursor: 0 }));
                        }
                    }
                    Some(Click::Composer) => self.start_typing(),
                    Some(Click::Steps) => self.toggle_steps(),
                    Some(Click::DeliveryControl(room, task)) => self.toggle_delivery(&room, &task),
                    Some(Click::BotChat(entry)) => self.open_bot_chat(&entry),
                    Some(Click::DevServers) => self.open_dev_servers(),
                    Some(Click::GroupContexts) => self.open_group_contexts(),
                    Some(Click::MemberSession(room, bot)) => self.open_member_session(room, bot),
                    Some(Click::Section(name)) => {
                        self.click_section(&name);
                        self.focus = Focus::Roster;
                    }
                    None => {
                        if self.overlays.is_empty() {
                            if self.hits.trace.contains(at) {
                                self.focus = Focus::Trace;
                            } else if self.hits.chat.contains(at) {
                                self.focus = Focus::Chat;
                            } else if self.hits.roster.contains(at) {
                                self.focus = Focus::Roster;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Paths a terminal pastes for dropped files (shell-escaped, quoted or `file://`), when every one is a file.
fn dropped_files(s: &str) -> Option<Vec<std::path::PathBuf>> {
    let paths: Vec<std::path::PathBuf> = shlex::split(s.trim())?
        .into_iter()
        .map(|p| match p.strip_prefix("file://") {
            Some(url) => url.replace("%20", " "),
            None => p,
        })
        .map(std::path::PathBuf::from)
        .collect();
    (!paths.is_empty() && paths.iter().all(|p| p.is_absolute() && p.is_file())).then_some(paths)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // Terminals escape dropped paths the way Unix shells do.
    #[test]
    fn dropped_paths_are_files_only() {
        let dir = std::env::temp_dir().join(format!("codync-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let a = dir.join("a b.txt");
        std::fs::write(&a, "x").expect("write");
        let esc = a.to_string_lossy().replace(' ', "\\ ");
        assert_eq!(dropped_files(&esc), Some(vec![a.clone()]));
        assert_eq!(dropped_files(&format!("'{}'", a.display())), Some(vec![a.clone()]));
        assert_eq!(dropped_files(&format!("file://{}", a.to_string_lossy().replace(' ', "%20"))), Some(vec![a]));
        assert_eq!(dropped_files(&dir.to_string_lossy()), None);
        assert_eq!(dropped_files("hello world"), None);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
