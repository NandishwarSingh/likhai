//! One chat with agentNet's boss.

use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_agentnet::{ToolOutput, ToolStatus, clean, describe_tool, keep_end};
use likhai_chat::{Answer, Event, HistoryEntry, Session, load_session, sessions_folder};
use likhai_review::{Recorder, Scope, Touched};
use serde_json::Value;

use crate::ask::{Ask, Decision, Pick, Questions, file_of};
use crate::boss::Programs;
use crate::composer::{Composer, ComposerEvent};
use crate::files::DraggedFile;
use crate::message::{note, take_apart};
use crate::review::Watch;
use crate::state;
use crate::transcript::{Count, Row, Tool, Transcript, TranscriptEvent, tool_name};

const WIDTH: Pixels = px(780.);
const MAX_NAME: usize = 48;
/// What likhai says to the boss by itself starts with this.
pub const FROM_AGENTNET: &str = "[agentNet] ";
/// How long a reply gets to stop before its program is ended.
const PATIENCE: Duration = Duration::from_secs(3);
const EARLIER: usize = 8;

/// Where and with what all chats of a window run.
pub struct Setting {
    pub root: PathBuf,
    /// likhai's own folder.
    pub state: PathBuf,
    pub programs: Programs,
    /// Knows what each chat changed.
    pub recorder: Arc<Recorder>,
}

pub enum ChatEvent {
    /// The person sent a message.
    Sent,
    /// A tool just changed these places.
    Touched(Vec<Touched>),
    /// What one of its replies changed, to look through.
    ShowChanges(u64),
    /// Its name, what it does or what it waits for is different now.
    Changed,
    /// It's done with a reply, or asks for something.
    NeedsYou,
    OpenFile {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
    /// Something to run in a terminal, like a login.
    Run(Vec<OsString>),
    /// Go on with this conversation from before.
    Resume(String),
    /// It needs agentNet's service from now on.
    Starting,
    /// It queued this task.
    Queued(i64),
}

/// The dot in front of a chat's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    None,
    Working,
    /// It finished, and nobody has looked since.
    Unseen,
    /// It can't go on without an answer.
    Asks,
}

enum Problem {
    NoClaude,
    LoggedOut,
}

pub struct Chat {
    setting: Rc<Setting>,
    name: SharedString,
    /// Named by the person, so the first message doesn't.
    named: bool,
    /// Which conversation it is. None before its first message.
    session: Option<String>,
    process: Option<likhai_chat::Chat>,
    listening: Option<Task<()>>,
    touching: Option<Task<()>>,
    transcript: Entity<Transcript>,
    composer: Entity<Composer>,
    working: Option<Instant>,
    /// Counts the replies, also for the tools that run in them.
    reply: Arc<AtomicU64>,
    stopping: Option<Task<()>>,
    asks: VecDeque<Ask>,
    /// The agentNet tasks it queued.
    tasks: BTreeSet<i64>,
    /// Calls that queue a task, until their answer has its number.
    queueing: BTreeSet<String>,
    /// What agentNet had to say while nobody was here. Goes along with the
    /// next message.
    missed: Vec<String>,
    unseen: bool,
    problem: Option<Problem>,
    model: SharedString,
    /// Chats from before, shown while this one is empty.
    earlier: Rc<[Session]>,
    loading: bool,
    clock: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChatEvent> for Chat {}

impl Focusable for Chat {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.focus_handle(cx)
    }
}

impl Chat {
    pub fn new(
        setting: Rc<Setting>,
        saved: state::Chat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let root = setting.root.clone();
        let transcript = cx.new(|cx| Transcript::new(&root, cx));
        let composer =
            cx.new(|cx| Composer::new(&root, "Message agentNet", &saved.draft, window, cx));
        let (recorder, key) = (setting.recorder.clone(), cx.entity_id().as_u64());
        let subscriptions = vec![
            cx.on_release(move |_, cx| {
                cx.background_executor()
                    .spawn(async move { recorder.forget(key) })
                    .detach();
            }),
            cx.subscribe_in(
                &composer,
                window,
                |this, _, event, window, cx| match event {
                    ComposerEvent::Send => this.send(window, cx),
                    ComposerEvent::Stop => this.stop(cx),
                    ComposerEvent::Changed => cx.emit(ChatEvent::Changed),
                },
            ),
            cx.subscribe(&transcript, |_, _, event, cx| {
                cx.emit(match event {
                    TranscriptEvent::OpenFile { path, line, column } => ChatEvent::OpenFile {
                        path: path.clone(),
                        line: *line,
                        column: *column,
                    },
                    TranscriptEvent::ShowChanges(reply) => ChatEvent::ShowChanges(*reply),
                });
            }),
        ];
        let mut chat = Self {
            setting,
            named: !saved.name.is_empty(),
            name: if saved.name.is_empty() {
                "New chat".into()
            } else {
                saved.name.into()
            },
            session: None,
            process: None,
            listening: None,
            touching: None,
            transcript,
            composer,
            working: None,
            reply: Arc::default(),
            stopping: None,
            asks: VecDeque::new(),
            tasks: saved.tasks,
            queueing: BTreeSet::new(),
            missed: Vec::new(),
            unseen: false,
            problem: None,
            model: SharedString::default(),
            earlier: Rc::default(),
            loading: false,
            clock: None,
            _subscriptions: subscriptions,
        };
        if let Some(session) = saved.session {
            chat.load(session, cx);
        }
        chat
    }

    pub fn saved(&self, cx: &App) -> state::Chat {
        state::Chat {
            name: if self.named {
                self.name.to_string()
            } else {
                String::new()
            },
            session: self.session.clone(),
            draft: self.composer.read(cx).text(cx).to_string(),
            tasks: self.tasks.clone(),
        }
    }

    pub fn name(&self) -> &SharedString {
        &self.name
    }

    pub fn rename(&mut self, name: &str, cx: &mut Context<Self>) {
        let name = name.trim();
        if !name.is_empty() {
            self.name = name.to_owned().into();
            self.named = true;
            cx.emit(ChatEvent::Changed);
            cx.notify();
        }
    }

    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    pub fn composer(&self) -> &Entity<Composer> {
        &self.composer
    }

    pub fn transcript(&self) -> &Entity<Transcript> {
        &self.transcript
    }

    pub fn is_working(&self) -> bool {
        self.working.is_some()
    }

    /// Nothing was ever said in it.
    pub fn is_fresh(&self, cx: &App) -> bool {
        self.session.is_none()
            && self.transcript.read(cx).is_empty()
            && self.composer.read(cx).is_empty(cx)
    }

    pub fn mark(&self) -> Mark {
        if !self.asks.is_empty() {
            Mark::Asks
        } else if self.unseen {
            Mark::Unseen
        } else if self.is_working() {
            Mark::Working
        } else {
            Mark::None
        }
    }

    /// What it waits for or did, for a notification.
    pub fn in_short(&self) -> String {
        match self.asks.front() {
            Some(ask) => ask.in_short(&self.setting.root),
            None => "Finished".into(),
        }
    }

    /// It's in front of the person now.
    pub fn seen(&mut self, cx: &mut Context<Self>) {
        if self.unseen {
            self.unseen = false;
            cx.emit(ChatEvent::Changed);
        }
    }

    pub fn owns_task(&self, id: i64) -> bool {
        self.tasks.contains(&id)
    }

    pub fn set_earlier(&mut self, earlier: Rc<[Session]>, cx: &mut Context<Self>) {
        self.earlier = earlier;
        cx.notify();
    }

    /// Goes on with a conversation from before.
    pub fn load(&mut self, session: String, cx: &mut Context<Self>) {
        let programs = &self.setting.programs;
        let folder = sessions_folder(&programs.claude_config, &self.setting.root);
        let path = folder.join(format!("{session}.jsonl"));
        self.session = Some(session);
        self.loading = true;
        let loading = cx
            .background_executor()
            .spawn(async move { load_session(&path) });
        cx.spawn(async move |this, cx| {
            let entries = loading.await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match entries {
                    Ok(entries) => this.fill(entries, cx),
                    // Claude Code clears old conversations away.
                    Err(_) => {
                        this.session = None;
                        let note = "This conversation isn't on this Mac any more.";
                        this.transcript
                            .update(cx, |all, cx| all.note(note, false, cx));
                    }
                }
                cx.emit(ChatEvent::Changed);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn fill(&mut self, entries: Vec<HistoryEntry>, cx: &mut Context<Self>) {
        for entry in entries {
            match entry {
                HistoryEntry::User(text) => {
                    if let Some(told) = text.strip_prefix(FROM_AGENTNET) {
                        let told = told.to_owned();
                        self.transcript
                            .update(cx, |all, cx| all.note(told, false, cx));
                        continue;
                    }
                    let (typed, names) = take_apart(&text);
                    self.name_after(typed, cx);
                    let names = names.into_iter().map(SharedString::from).collect();
                    let typed = typed.to_owned();
                    self.transcript
                        .update(cx, |all, cx| all.sent(typed, names, cx));
                }
                HistoryEntry::Boss(event) => self.take_in(event, cx),
            }
        }
        // What was running when it ended has no result in there.
        self.transcript.update(cx, |all, cx| all.settle(cx));
    }

    fn name_after(&mut self, message: &str, cx: &mut Context<Self>) {
        let first = message.trim().lines().next().unwrap_or_default();
        if self.named || first.is_empty() || self.name != "New chat" {
            return;
        }
        let mut name: String = first.chars().take(MAX_NAME).collect();
        if name.len() < first.len() {
            name.push('…');
        }
        self.name = name.into();
        cx.emit(ChatEvent::Changed);
    }

    /// Starts Claude Code for this chat, if it isn't running yet.
    fn start(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if self.process.is_some() {
            return true;
        }
        let setting = &self.setting;
        let options = setting
            .programs
            .options(&setting.root, &setting.state, self.session.clone());
        let mut options = match options {
            Ok(Some(options)) => options,
            Ok(None) => {
                self.problem = Some(Problem::NoClaude);
                cx.notify();
                return false;
            }
            Err(error) => {
                self.fail(&format!("The chat didn't start: {error}."), cx);
                return false;
            }
        };
        let recorder = setting.recorder.clone();
        let (touch, touched) = async_channel::unbounded();
        options.tools = Some(Arc::new(Watch {
            recorder: recorder.clone(),
            chat: self.key(cx),
            message: self.reply.clone(),
            tell: touch,
        }));
        cx.background_executor()
            .spawn(async move { recorder.prepare() })
            .detach();
        let (tell, told) = async_channel::unbounded();
        let started = likhai_chat::Chat::start(&options, move |event| {
            // Fails once the chat is closed.
            let _ = tell.send_blocking(event);
        });
        match started {
            Ok(process) => self.process = Some(process),
            Err(error) => {
                self.fail(&format!("The chat didn't start: {error:#}."), cx);
                return false;
            }
        }
        self.problem = None;
        cx.emit(ChatEvent::Starting);
        self.touching = Some(cx.spawn(async move |this, cx| {
            while let Ok(places) = touched.recv().await {
                let told = this.update(cx, |_, cx| cx.emit(ChatEvent::Touched(places)));
                if told.is_err() {
                    return;
                }
            }
        }));
        self.listening = Some(cx.spawn_in(window, async move |this, cx| {
            while let Ok(first) = told.recv().await {
                // Everything there is at once, so a fast reply draws once a
                // frame and not once a word.
                let more = std::iter::from_fn(|| told.try_recv().ok());
                let events: Vec<_> = std::iter::once(first).chain(more).collect();
                let heard = this.update(cx, |this, cx| {
                    for event in events {
                        this.hear(event, cx);
                    }
                });
                if heard.is_err() {
                    return;
                }
            }
        }));
        true
    }

    fn fail(&mut self, message: &str, cx: &mut Context<Self>) {
        let message = clean(message);
        self.transcript
            .update(cx, |all, cx| all.note(message, true, cx));
        cx.notify();
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // While a question is open the words are its answer.
        if let Some(Ask::Question(_)) = self.asks.front() {
            let typed = self.composer.read(cx).text(cx);
            let decision = match self.asks.front_mut() {
                Some(Ask::Question(questions)) if typed.trim().is_empty() => questions.done(),
                Some(Ask::Question(questions)) => questions.answer(typed.trim().to_owned()),
                _ => None,
            };
            self.composer
                .update(cx, |composer, cx| composer.set_text("", window, cx));
            self.decide(decision, window, cx);
            return;
        }
        if self.loading || !self.start(window, cx) {
            return;
        }
        let message = self
            .composer
            .update(cx, |composer, cx| composer.take(window, cx));
        let Some(message) = message else { return };
        self.name_after(&message.typed, cx);
        let mut text = message.text;
        if !self.missed.is_empty() {
            let missed = std::mem::take(&mut self.missed).join("\n");
            text = format!("{text}{}", note("news from agentNet", &missed));
        }
        self.transcript.update(cx, |all, cx| {
            all.sent(message.typed, message.names, cx);
        });
        self.begin(cx);
        if let Some(process) = &self.process {
            process.send(&text, &message.images);
        }
        cx.emit(ChatEvent::Sent);
    }

    /// Passes on what happened with one of its tasks. When likhai was closed
    /// back then, it waits for the next message: nobody may be there to see
    /// what the boss would start doing.
    pub fn tell(&mut self, news: &str, late: bool, window: &Window, cx: &mut Context<Self>) {
        let shown = news.to_owned();
        self.transcript
            .update(cx, |all, cx| all.note(shown, false, cx));
        if late || !self.start(window, cx) {
            self.missed.push(news.to_owned());
            self.unseen = true;
            cx.emit(ChatEvent::Changed);
            return;
        }
        self.begin(cx);
        if let Some(process) = &self.process {
            process.send(&format!("{FROM_AGENTNET}{news}"), &[]);
        }
    }

    fn begin(&mut self, cx: &mut Context<Self>) {
        if self.working.is_none() {
            self.working = Some(Instant::now());
            self.reply.fetch_add(1, Ordering::Relaxed);
            // Only counts seconds while there's something to count.
            self.clock = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        return;
                    }
                }
            }));
        }
        self.unseen = false;
        self.show_busy(cx);
        cx.emit(ChatEvent::Changed);
        cx.notify();
    }

    fn end(&mut self, cx: &mut Context<Self>) {
        let was_working = self.working.take().is_some();
        if was_working {
            self.count(self.reply(), true, cx);
        }
        self.clock = None;
        self.stopping = None;
        self.asks.clear();
        self.transcript.update(cx, |all, cx| all.settle(cx));
        self.show_busy(cx);
        self.unseen = was_working;
        cx.emit(ChatEvent::Changed);
        if was_working {
            cx.emit(ChatEvent::NeedsYou);
        }
        cx.notify();
    }

    /// What this chat is to the recorder.
    fn key(&self, cx: &Context<Self>) -> u64 {
        cx.entity_id().as_u64()
    }

    /// The number of the last reply.
    pub fn reply(&self) -> u64 {
        self.reply.load(Ordering::Relaxed)
    }

    pub fn recorder(&self) -> &Arc<Recorder> {
        &self.setting.recorder
    }

    /// Says under a reply how much it changed.
    fn count(&self, reply: u64, ended: bool, cx: &mut Context<Self>) {
        let (recorder, key) = (self.setting.recorder.clone(), self.key(cx));
        let counting = cx.background_executor().spawn(async move {
            if ended {
                recorder.end_turn(key, reply);
            }
            let changes = recorder.changes(key, Scope::Message(reply));
            let hunks = || changes.iter().flat_map(|change| &change.hunks);
            Count {
                files: changes.len(),
                added: hunks().map(|hunk| hunk.new_lines.len()).sum(),
                removed: hunks().map(|hunk| hunk.old_lines.len()).sum(),
            }
        });
        cx.spawn(async move |this, cx| {
            let count = counting.await;
            this.update(cx, |this, cx| {
                this.transcript
                    .update(cx, |all, cx| all.changes(reply, count, cx));
            })
            .ok();
        })
        .detach();
    }

    /// Some changes were undone, so the numbers are different.
    pub fn count_again(&self, cx: &mut Context<Self>) {
        let rows = self.transcript.read(cx).rows();
        let replies: Vec<u64> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Changes { reply, .. } => Some(*reply),
                _ => None,
            })
            .collect();
        for reply in replies {
            self.count(reply, false, cx);
        }
    }

    fn show_busy(&self, cx: &mut Context<Self>) {
        let busy = self.is_working();
        self.composer.update(cx, |composer, cx| {
            composer.busy = busy;
            cx.notify();
        });
    }

    /// Stops the reply. A program that doesn't listen is ended, and the next
    /// message starts it again where the conversation was.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(process) = self.process.as_ref().filter(|_| self.is_working()) else {
            return;
        };
        if self.stopping.is_some() {
            self.give_up(cx);
            return;
        }
        process.interrupt();
        self.asks.clear();
        self.stopping = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PATIENCE).await;
            this.update(cx, |this, cx| {
                if this.is_working() {
                    this.give_up(cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn give_up(&mut self, cx: &mut Context<Self>) {
        self.process = None;
        self.listening = None;
        self.transcript
            .update(cx, |all, cx| all.note("Stopped", false, cx));
        self.end(cx);
    }

    /// Something the running program said.
    fn hear(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Started { session, model } => {
                if self.session.as_deref() != Some(&session) {
                    self.session = Some(session);
                    cx.emit(ChatEvent::Changed);
                }
                self.model = model.into();
            }
            // A turn may start by itself, when something it waits for is done.
            Event::Working => self.begin(cx),
            Event::Permission(permission) => self.ask(Ask::Permission(permission), cx),
            Event::Question {
                request, questions, ..
            } => self.ask(Ask::Question(Questions::new(request, questions)), cx),
            Event::RequestCancelled(request) => {
                self.asks.retain(|ask| ask.request() != request);
                cx.emit(ChatEvent::Changed);
                cx.notify();
            }
            Event::Done { is_error, text, .. } => {
                let stopped = self.stopping.is_some();
                if stopped {
                    self.transcript
                        .update(cx, |all, cx| all.note("Stopped", false, cx));
                } else if is_error {
                    if is_logged_out(&text) {
                        self.problem = Some(Problem::LoggedOut);
                    }
                    let text = if text.is_empty() {
                        "The reply ended with an error."
                    } else {
                        &text
                    };
                    self.fail(text, cx);
                }
                self.end(cx);
            }
            Event::Stopped { code, stderr } => {
                self.process = None;
                let stderr = stderr.trim();
                if is_logged_out(stderr) {
                    self.problem = Some(Problem::LoggedOut);
                }
                if self.is_working() {
                    let code = code.map(|code| format!(" (code {code})"));
                    let code = code.unwrap_or_default();
                    let said = if stderr.is_empty() {
                        "Send a message to go on.".to_owned()
                    } else {
                        stderr.to_owned()
                    };
                    self.fail(&format!("Claude Code ended{code}. {said}"), cx);
                }
                self.end(cx);
            }
            Event::Limit { .. } => {}
            event => self.take_in(event, cx),
        }
    }

    /// What's part of the conversation, live or from a saved one.
    fn take_in(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::TextDelta(more) => self
                .transcript
                .update(cx, |all, cx| all.stream(&clean(&more), cx)),
            Event::Text(text) => self
                .transcript
                .update(cx, |all, cx| all.say(clean(&text), cx)),
            Event::Thinking(text) => self
                .transcript
                .update(cx, |all, cx| all.think(clean(&text), cx)),
            Event::ToolUse { id, name, input } => {
                if name == "mcp__agentNet__task_create" {
                    self.queueing.insert(id.clone());
                }
                let tool = self.describe(&name, &input);
                self.transcript.update(cx, |all, cx| all.tool(id, tool, cx));
            }
            Event::ToolResult { id, text, is_error } => {
                if self.queueing.remove(&id)
                    && let Some(task) = queued_task(&text)
                {
                    self.tasks.insert(task);
                    cx.emit(ChatEvent::Queued(task));
                }
                let output = keep_end(clean(&text));
                self.transcript.update(cx, |all, cx| {
                    all.tool_ended(&id, is_error, output, cx);
                });
            }
            _ => {}
        }
    }

    fn describe(&self, name: &str, input: &Value) -> Tool {
        let (summary, detail) = describe_tool(input);
        let file = file_of(input).map(|path| self.setting.root.join(path));
        Tool {
            name: tool_name(name),
            summary: summary.into(),
            detail: detail.into(),
            status: ToolStatus::Running,
            output: ToolOutput::default(),
            file: file.filter(|_| matches!(name, "Edit" | "Write" | "Read" | "MultiEdit")),
        }
    }

    fn ask(&mut self, ask: Ask, cx: &mut Context<Self>) {
        self.asks.push_back(ask);
        cx.emit(ChatEvent::Changed);
        cx.emit(ChatEvent::NeedsYou);
        cx.notify();
    }

    fn pick(&mut self, number: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ask) = self.asks.front_mut() else {
            return;
        };
        let decision = ask.pick(number);
        self.decide(decision, window, cx);
    }

    /// Answers the request in front. Without a decision only the card changes.
    fn decide(&mut self, decision: Option<Decision>, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        let Some(decision) = decision else { return };
        let Some(ask) = self.asks.pop_front() else {
            return;
        };
        let Some(process) = &self.process else { return };
        let request = ask.request();
        match &decision {
            Decision::Allow => _ = process.answer_permission(request, &Answer::Allow),
            Decision::AllowAlways => {
                process.answer_permission(request, &Answer::AllowAlways);
            }
            Decision::Deny => {
                // The reason, when there is one.
                let why = self.composer.read(cx).text(cx).to_string();
                process.answer_permission(request, &Answer::Deny(why.clone()));
                if !why.trim().is_empty() {
                    self.composer
                        .update(cx, |composer, cx| composer.set_text("", window, cx));
                }
                let said = if why.trim().is_empty() {
                    "You said no".to_owned()
                } else {
                    format!("You said no: {}", why.trim())
                };
                self.transcript
                    .update(cx, |all, cx| all.note(said, false, cx));
            }
            Decision::Answers(answers) => {
                process.answer_question(request, Some(answers));
                let said: Vec<_> = answers
                    .iter()
                    .map(|(question, answer)| format!("{question}\n{answer}"))
                    .collect();
                self.transcript.update(cx, |all, cx| {
                    all.sent(said.join("\n\n"), Vec::new(), cx);
                });
            }
        }
        cx.emit(ChatEvent::Changed);
    }

    fn close_question(&mut self, cx: &mut Context<Self>) {
        if let (Some(ask), Some(process)) = (self.asks.pop_front(), &self.process) {
            process.answer_question(ask.request(), None);
        }
        cx.emit(ChatEvent::Changed);
        cx.notify();
    }

    fn draw_ask(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ask = self.asks.front()?;
        let this = cx.entity().downgrade();
        let (picked, done, closed) = (this.clone(), this.clone(), this);
        Some(ask.draw(
            &self.setting.root,
            move |number, window, cx| {
                _ = picked.update(cx, |this, cx| this.pick(number, window, cx));
            },
            move |window, cx| {
                _ = done.update(cx, |this, cx| {
                    let decision = match this.asks.front_mut() {
                        Some(Ask::Question(questions)) => questions.done(),
                        _ => None,
                    };
                    this.decide(decision, window, cx);
                });
            },
            move |_, cx| {
                _ = closed.update(cx, |this, cx| this.close_question(cx));
            },
            cx,
        ))
    }

    fn draw_problem(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let (text, button) = match self.problem.as_ref()? {
            Problem::NoClaude => (
                "Claude Code isn't installed. The chat runs on it. Install it in a terminal \
                 with: curl -fsSL https://claude.ai/install.sh | bash",
                None,
            ),
            Problem::LoggedOut => (
                "Claude Code isn't logged in. Log in once in a terminal, then send your \
                 message again.",
                self.setting.programs.claude.clone(),
            ),
        };
        Some(
            h_flex()
                .w_full()
                .px_3()
                .py_2()
                .gap_3()
                .rounded(theme.radius)
                .bg(theme.warning.opacity(0.12))
                .text_sm()
                .child(div().flex_1().min_w_0().child(text))
                .children(button.map(|claude| {
                    Button::new("log in")
                        .small()
                        .label("Log in")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.problem = None;
                            // The old one goes on without the new login.
                            this.process = None;
                            let command = vec![claude.clone().into(), "/login".into()];
                            cx.emit(ChatEvent::Run(command));
                            cx.notify();
                        }))
                }))
                .into_any_element(),
        )
    }

    fn draw_status(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let working = self.working?;
        let seconds = working.elapsed().as_secs();
        let text = if self.stopping.is_some() {
            "Stopping".to_owned()
        } else if self.asks.is_empty() {
            format!("Working {}:{:02}", seconds / 60, seconds % 60)
        } else {
            "Waiting for you".to_owned()
        };
        Some(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(text),
        )
    }

    fn draw_earlier(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, hover, radius) = (theme.muted_foreground, theme.list_hover, theme.radius);
        v_flex()
            .size_full()
            .items_center()
            .justify_end()
            .px_5()
            .pb_6()
            .when(!self.earlier.is_empty(), |all| {
                all.child(
                    v_flex()
                        .w_full()
                        .max_w(WIDTH)
                        .text_sm()
                        .child(div().px_2().pb_1().text_color(muted).child("Earlier chats"))
                        .children(self.earlier.iter().take(EARLIER).map(|session| {
                            let id = session.id.clone();
                            h_flex()
                                .id(ElementId::Name(id.clone().into()))
                                .px_2()
                                .h(px(28.))
                                .gap_3()
                                .rounded(radius)
                                .cursor_pointer()
                                .hover(move |line| line.bg(hover))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(ChatEvent::Resume(id.clone()));
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(clean(&session.title)),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(ago(session.modified)),
                                )
                        })),
                )
            })
    }

    /// Files dropped on the chat go along with the next message.
    fn drop_files(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, cx| composer.attach_paths(paths, window, cx));
        window.focus(&self.focus_handle(cx), cx);
    }
}

impl Render for Chat {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = self.transcript.read(cx).is_empty() && !self.loading;
        let drop = cx.theme().drop_target;
        let below = v_flex()
            .w_full()
            .max_w(WIDTH)
            .gap_2()
            .children(self.draw_problem(cx))
            .children(self.draw_ask(cx))
            .children(self.draw_status(cx))
            .child(self.composer.clone());
        v_flex()
            .id("chat")
            .key_context("Chat")
            .size_full()
            .bg(cx.theme().background)
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(drop))
            .drag_over::<DraggedFile>(move |style, _, _, _| style.bg(drop))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.drop_files(paths.paths(), window, cx);
            }))
            .on_drop(cx.listener(|this, file: &DraggedFile, window, cx| {
                this.drop_files(std::slice::from_ref(&file.path), window, cx);
            }))
            .on_action(cx.listener(|this, Pick(number), window, cx| {
                this.pick(*number, window, cx);
            }))
            .child(div().flex_1().min_h_0().map(|middle| {
                if empty {
                    middle.child(self.draw_earlier(cx))
                } else {
                    middle.child(self.transcript.clone())
                }
            }))
            .child(
                h_flex()
                    .flex_none()
                    .justify_center()
                    .px_5()
                    .pb_4()
                    .pt_1()
                    .child(below),
            )
    }
}

pub fn bind(cx: &mut App) {
    const KEYS: [&str; 9] = [
        "cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5", "cmd-6", "cmd-7", "cmd-8", "cmd-9",
    ];
    let keys = KEYS.iter().zip(1..);
    cx.bind_keys(keys.map(|(key, number)| KeyBinding::new(key, Pick(number), Some("Chat"))));
}

/// The number in agentNet's answer, `queued task 12 for ...`.
fn queued_task(answer: &str) -> Option<i64> {
    let rest = answer.split_once("queued task ")?.1;
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

fn is_logged_out(text: &str) -> bool {
    let text = text.to_lowercase();
    ["/login", "not logged in", "invalid api key"]
        .iter()
        .any(|words| text.contains(words))
}

/// How long ago, in one word.
pub fn ago(time: SystemTime) -> String {
    let seconds = time.elapsed().unwrap_or_default().as_secs();
    match seconds {
        0..60 => "now".into(),
        60..3600 => format!("{} min", seconds / 60),
        3600..86400 => format!("{} h", seconds / 3600),
        _ => format!("{} d", seconds / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::{is_logged_out, queued_task};

    #[test]
    fn the_number_of_a_queued_task() {
        let answer = "queued task 17 for claude-1: /work/x at 14f1dcce3237";
        assert_eq!(queued_task(answer), Some(17));
        assert_eq!(queued_task("no such repo"), None);
        assert_eq!(queued_task("queued task "), None);
    }

    #[test]
    fn knows_a_missing_login() {
        assert!(is_logged_out("Not logged in · Please run /login"));
        assert!(!is_logged_out("API Error: 529 overloaded"));
    }
}
