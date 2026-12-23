//! Turns a worker's log into entries for one screen.
//!
//! Command Code and Claude Code workers write different JSON lines, and both
//! end up as the same [`Entry`] kinds. Everything in a log is written by a
//! worker, so no text leaves here with terminal codes still in it.

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    fs::File,
    io::{self, Read as _, Seek as _, SeekFrom},
    mem,
    path::PathBuf,
};

use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::Value;

const MAX_LINE: usize = 8 * 1024 * 1024;
const MAX_OUTPUT: usize = 16 * 1024;
const MAX_SUMMARY: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Never used twice by one reader.
    pub id: u64,
    pub kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EntryKind {
    /// Markdown the agent wrote.
    Text(String),
    Thinking(String),
    Tool {
        name: String,
        /// One short line: the command, the path or whatever says most.
        summary: String,
        /// The whole input, a `key: value` line for each part.
        detail: String,
        status: ToolStatus,
        output: ToolOutput,
    },
    Note(String),
    Limit {
        name: String,
        /// The part that is used, where 1 is all of it.
        used: f32,
    },
    Finished {
        ok: bool,
        /// Empty when the last text entry already says the same.
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    /// The start is missing, because only the last 16 KB are kept.
    pub cut: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Added(Entry),
    /// Replaces the entry with the same id.
    Updated(Entry),
}

/// Follows one log file while a worker writes to it.
#[derive(Debug)]
pub struct LogReader {
    path: PathBuf,
    offset: u64,
    /// The start of a line whose end isn't written yet.
    line: Vec<u8>,
    /// Inside a line that is too long to keep.
    too_long: bool,
    skipped: u64,
    restarts: u64,
    parser: Parser,
}

impl LogReader {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            line: Vec::new(),
            too_long: false,
            skipped: 0,
            restarts: 0,
            parser: Parser::default(),
        }
    }

    /// Reads what was added since the last call.
    ///
    /// An entry that changed several times comes back once, as it is now. A
    /// log that doesn't exist yet has nothing new.
    pub fn read_new(&mut self) -> io::Result<Vec<Change>> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let length = file.metadata()?.len();
        if length < self.offset {
            self.restart();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        // Stops at the length seen above, so a busy worker can't keep us here.
        let mut file = file.take(length - self.offset);
        let mut buffer = vec![0; 64 * 1024];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    self.offset += count as u64;
                    self.feed(&buffer[..count]);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                // What was read so far comes with the next call.
                Err(error) => return Err(error),
            }
        }
        Ok(self.parser.screen.take_changes())
    }

    /// How many lines were left out because they weren't JSON or too long.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// How often the file got shorter and was read from the start again. When
    /// this goes up, the entries from before no longer count.
    pub fn restarts(&self) -> u64 {
        self.restarts
    }

    fn restart(&mut self) {
        let next_id = self.parser.screen.next_id();
        self.parser = Parser::default();
        self.parser.screen.first_id = next_id;
        self.offset = 0;
        self.line = Vec::new();
        self.too_long = false;
        self.skipped = 0;
        self.restarts += 1;
    }

    fn feed(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            if self.line.len() + part.len() > MAX_LINE {
                self.too_long = true;
                self.line = Vec::new();
            }
            if !self.too_long {
                self.line.extend_from_slice(part);
            }
            if part.ends_with(b"\n") {
                let line = mem::take(&mut self.line);
                if mem::take(&mut self.too_long) || !self.parser.read_line(&line) {
                    self.skipped += 1;
                }
            }
        }
    }
}

/// The entries so far, and which of them the caller hasn't seen yet.
#[derive(Debug, Default)]
struct Screen {
    entries: Vec<Entry>,
    first_id: u64,
    /// How many entries the caller has.
    given: usize,
    touched: BTreeSet<usize>,
    /// Tool entries by the id the worker gave the call.
    tools: HashMap<String, usize>,
    limits: HashMap<String, usize>,
}

impl Screen {
    fn next_id(&self) -> u64 {
        self.first_id + self.entries.len() as u64
    }

    fn add(&mut self, kind: EntryKind) -> usize {
        let id = self.next_id();
        self.entries.push(Entry { id, kind });
        self.entries.len() - 1
    }

    /// Gives an entry to change, and marks it as changed.
    fn change(&mut self, index: usize) -> &mut EntryKind {
        self.touched.insert(index);
        &mut self.entries[index].kind
    }

    fn take_changes(&mut self) -> Vec<Change> {
        let touched = mem::take(&mut self.touched);
        let updated = touched.into_iter().filter(|index| *index < self.given);
        let updated = updated.map(|index| Change::Updated(self.entries[index].clone()));
        let added = self.entries[self.given..].iter().cloned();
        let changes = updated.chain(added.map(Change::Added)).collect();
        self.given = self.entries.len();
        changes
    }

    /// Adds streamed text to its entry. Gives the entry if this made it.
    fn stream(&mut self, stream: &mut Stream, thinking: bool, delta: &str) -> Option<usize> {
        if let Some(index) = stream.entry {
            if let EntryKind::Text(text) | EntryKind::Thinking(text) = self.change(index) {
                stream.cleaner.push(delta, text);
            }
            return None;
        }
        let mut text = String::new();
        stream.cleaner.push(delta, &mut text);
        stream.entry = self.add_text(thinking, text);
        stream.entry
    }

    fn add_text(&mut self, thinking: bool, text: String) -> Option<usize> {
        if text.is_empty() {
            return None;
        }
        Some(self.add(if thinking {
            EntryKind::Thinking(text)
        } else {
            EntryKind::Text(text)
        }))
    }

    /// Puts the whole text in place of what was streamed.
    fn set_text(&mut self, index: usize, whole: String) {
        if let EntryKind::Text(text) | EntryKind::Thinking(text) = &self.entries[index].kind
            && *text != whole
            && let EntryKind::Text(text) | EntryKind::Thinking(text) = self.change(index)
        {
            *text = whole;
        }
    }

    /// Finds the entry of a tool call, or adds one.
    fn tool(&mut self, id: &str, name: Option<&str>) -> usize {
        if let Some(index) = self.tools.get(id) {
            return *index;
        }
        let index = self.add(EntryKind::Tool {
            name: one_line(name.unwrap_or("unknown tool")),
            summary: String::new(),
            detail: String::new(),
            status: ToolStatus::Running,
            output: ToolOutput::default(),
        });
        self.tools.insert(id.to_owned(), index);
        index
    }

    fn set_input(&mut self, index: usize, input: &Value, first: impl FnOnce() -> Option<String>) {
        let new_summary = summarize(input, first);
        let new_detail = describe(input);
        if let EntryKind::Tool {
            summary, detail, ..
        } = self.change(index)
        {
            *summary = new_summary;
            *detail = new_detail;
        }
    }

    fn set_output(&mut self, id: &str, new_status: ToolStatus, content: &Value) {
        let text = clean(&plain(content));
        // The call itself may have been on a line that was skipped.
        let index = self.tool(id, None);
        if let EntryKind::Tool { status, output, .. } = self.change(index) {
            *status = new_status;
            // An empty result shouldn't wipe what the tool printed on the way.
            if !text.is_empty() {
                *output = keep_end(text);
            }
        }
    }

    fn is_running(&self, id: &str) -> bool {
        self.tools.get(id).is_some_and(|index| {
            matches!(
                self.entries[*index].kind,
                EntryKind::Tool {
                    status: ToolStatus::Running,
                    ..
                }
            )
        })
    }

    fn set_limit(&mut self, name: &str, used: f32) {
        let limit = EntryKind::Limit {
            name: one_line(name),
            used,
        };
        match self.limits.get(name) {
            Some(index) if self.entries[*index].kind == limit => {}
            Some(index) => *self.change(*index) = limit,
            None => {
                let index = self.add(limit);
                self.limits.insert(name.to_owned(), index);
            }
        }
    }

    fn finish(&mut self, ok: bool, text: String) {
        let last = self.entries.iter().rev().find_map(|entry| {
            let EntryKind::Text(text) = &entry.kind else {
                return None;
            };
            Some(text.trim())
        });
        let repeated = last == Some(text.trim());
        self.add(EntryKind::Finished {
            ok,
            text: if repeated { String::new() } else { text },
        });
    }
}

/// Text that arrives in pieces.
#[derive(Debug, Default)]
struct Stream {
    /// Set once there is something to show.
    entry: Option<usize>,
    /// Kept between pieces, because an escape code can be split over two.
    cleaner: Cleaner,
}

#[derive(Debug, Default)]
struct Parser {
    screen: Screen,
    command_code: CommandCodeMessage,
    /// Claude's current message for each subagent, by the tool call that
    /// started it. The main agent has an empty name.
    claude: HashMap<String, ClaudeMessage>,
}

#[derive(Debug, Default)]
struct CommandCodeMessage {
    text: Stream,
    thinking: Stream,
    /// The text entries this message made so far.
    entries: Vec<usize>,
}

#[derive(Debug, Default)]
struct ClaudeMessage {
    id: String,
    blocks: HashMap<u64, Block>,
    /// Streamed entries that the assistant line hasn't repeated yet, and
    /// whether each is thinking.
    unrepeated: Vec<(bool, usize)>,
}

#[derive(Debug, Default)]
struct Block {
    stream: Stream,
    tool: Option<usize>,
    /// The tool's input, which comes as pieces of JSON text.
    input: String,
}

impl Parser {
    /// Gives false for a line that can't be understood.
    fn read_line(&mut self, line: &[u8]) -> bool {
        if line.trim_ascii().is_empty() {
            return true;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return false;
        };
        let Some(kind) = value["type"].as_str() else {
            return false;
        };
        match kind {
            "event" => self.command_code(&value["event"], line),
            "stream_event" => self.claude_stream(parent(&value), &value["event"]),
            "assistant" => self.claude_message(parent(&value), &value["message"], line),
            "user" => self.claude_results(&value["message"]["content"]),
            "system" => self.claude_system(&value),
            "rate_limit_event" => self.claude_limits(&value),
            "result" => self.result(&value),
            // Newer versions may write more kinds of lines.
            _ => {}
        }
        true
    }

    fn command_code(&mut self, event: &Value, line: &[u8]) {
        let message = &mut self.command_code;
        let id = event["toolCallId"].as_str().unwrap_or_default();
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => *message = CommandCodeMessage::default(),
            "text_delta" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                let added = self.screen.stream(&mut message.text, false, delta);
                message.entries.extend(added);
            }
            "message_end" => {
                let whole = clean(&plain(&event["content"]));
                match message.entries[..] {
                    [] => _ = self.screen.add_text(false, whole),
                    [only] if !whole.is_empty() => self.screen.set_text(only, whole),
                    // Split by thinking or tools, so it is all there already.
                    _ => {}
                }
                *message = CommandCodeMessage::default();
            }
            "thinking_start" => {
                message.thinking = Stream::default();
                // Text after this belongs below it.
                message.text = Stream::default();
            }
            "thinking_delta" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                self.screen.stream(&mut message.thinking, true, delta);
            }
            "thinking_end" => message.thinking = Stream::default(),
            "tool_queued" => {
                message.text = Stream::default();
                // A later run in the same log may count its calls from 1 again.
                if !self.screen.is_running(id) {
                    self.screen.tools.remove(id);
                }
                let index = self.screen.tool(id, event["toolName"].as_str());
                self.screen.set_input(index, &event["input"], || {
                    let line: EventLine = serde_json::from_slice(line).ok()?;
                    line.event.input.0
                });
            }
            // Each update holds all the output so far, like the result does.
            "tool_update" if self.screen.is_running(id) => {
                self.screen
                    .set_output(id, ToolStatus::Running, &event["partial"]);
            }
            "tool_completed" => self
                .screen
                .set_output(id, ToolStatus::Done, &event["result"]),
            "tool_errored" => self
                .screen
                .set_output(id, ToolStatus::Failed, &event["error"]),
            _ => {}
        }
    }

    fn claude_stream(&mut self, parent: &str, event: &Value) {
        let message = self.claude.entry(parent.to_owned()).or_default();
        let index = event["index"].as_u64().unwrap_or_default();
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                *message = ClaudeMessage {
                    id: string(&event["message"]["id"]),
                    ..ClaudeMessage::default()
                };
            }
            "content_block_start" => {
                let mut block = Block::default();
                let content = &event["content_block"];
                if content["type"] == "tool_use" {
                    let id = content["id"].as_str().unwrap_or_default();
                    block.tool = Some(self.screen.tool(id, content["name"].as_str()));
                }
                message.blocks.insert(index, block);
                self.claude_text(parent, index, content);
            }
            "content_block_delta" => {
                let delta = &event["delta"];
                if let Some(json) = delta["partial_json"].as_str() {
                    let block = message.blocks.entry(index).or_default();
                    block.input.push_str(json);
                }
                self.claude_text(parent, index, delta);
            }
            "content_block_stop" => {
                if let Some(block) = message.blocks.remove(&index)
                    && let Some(tool) = block.tool
                    && let Ok(input) = serde_json::from_str(&block.input)
                {
                    self.screen.set_input(tool, &input, || {
                        let first: FirstString = serde_json::from_str(&block.input).ok()?;
                        first.0
                    });
                }
            }
            _ => {}
        }
    }

    /// Shows the text or thinking in a block's start or in a piece of it.
    fn claude_text(&mut self, parent: &str, index: u64, piece: &Value) {
        let Some(message) = self.claude.get_mut(parent) else {
            return;
        };
        let block = message.blocks.entry(index).or_default();
        for (key, thinking) in [("text", false), ("thinking", true)] {
            if let Some(text) = piece[key].as_str()
                && let Some(entry) = self.screen.stream(&mut block.stream, thinking, text)
            {
                message.unrepeated.push((thinking, entry));
            }
        }
    }

    /// A whole message, or one block of it. Usually it was streamed before.
    fn claude_message(&mut self, parent: &str, message: &Value, line: &[u8]) {
        let id = message["id"].as_str().unwrap_or_default();
        let streamed = self.claude.entry(parent.to_owned()).or_default();
        let same = id.is_empty() || streamed.id.is_empty() || streamed.id == id;
        // Content is normally a list, but a plain string is allowed too.
        if let Some(text) = message["content"].as_str() {
            self.screen.add_text(false, clean(text));
        }
        for (position, block) in list(&message["content"]).iter().enumerate() {
            let kind = block["type"].as_str().unwrap_or_default();
            match kind {
                "text" | "thinking" => {
                    let thinking = kind == "thinking";
                    let whole = clean(block[kind].as_str().unwrap_or_default());
                    if whole.is_empty() {
                        continue;
                    }
                    let mut unrepeated = streamed.unrepeated.iter();
                    match unrepeated.position(|(is_thinking, _)| *is_thinking == thinking) {
                        Some(found) if same => {
                            let (_, entry) = streamed.unrepeated.remove(found);
                            self.screen.set_text(entry, whole);
                        }
                        _ => _ = self.screen.add_text(thinking, whole),
                    }
                }
                "tool_use" => {
                    let id = block["id"].as_str().unwrap_or_default();
                    let index = self.screen.tool(id, block["name"].as_str());
                    self.screen.set_input(index, &block["input"], || {
                        let line: MessageLine = serde_json::from_slice(line).ok()?;
                        line.message.content.into_iter().nth(position)?.input.0
                    });
                }
                _ => {}
            }
        }
    }

    fn claude_results(&mut self, content: &Value) {
        for block in list(content) {
            if block["type"] == "tool_result" {
                let status = if block["is_error"] == true {
                    ToolStatus::Failed
                } else {
                    ToolStatus::Done
                };
                let id = block["tool_use_id"].as_str().unwrap_or_default();
                self.screen.set_output(id, status, &block["content"]);
            }
        }
    }

    fn claude_system(&mut self, value: &Value) {
        let note = match value["subtype"].as_str() {
            Some("init") => match value["model"].as_str() {
                Some(model) => format!("Started with {}", one_line(model)),
                None => "Started".to_owned(),
            },
            Some("compact_boundary") => "Summarized the conversation to make room".to_owned(),
            _ => return,
        };
        self.screen.add(EntryKind::Note(note));
    }

    fn claude_limits(&mut self, value: &Value) {
        let windows = value["rate_limit_info"]["unifiedWindows"].as_object();
        for (name, window) in windows.into_iter().flatten() {
            if let Some(used) = window["utilization"].as_f64() {
                self.screen.set_limit(name, used as f32);
            }
        }
    }

    /// The last line of a run, which both kinds of workers write.
    fn result(&mut self, value: &Value) {
        let subtype = value["subtype"].as_str().unwrap_or_default();
        let ok = subtype == "success" && value["is_error"] != true;
        let text = ["finalText", "result", "error", "errors"]
            .iter()
            .map(|key| clean(&plain(&value[*key])))
            .find(|text| !text.is_empty())
            // A failure without a word still needs a reason to show.
            .unwrap_or_else(|| if ok { String::new() } else { one_line(subtype) });
        self.screen.finish(ok, text);
    }
}

/// The tool call that started the subagent a Claude line is from.
fn parent(value: &Value) -> &str {
    value["parent_tool_use_id"].as_str().unwrap_or_default()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// The text in a string, an object that holds one, or a list of those.
fn plain(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(object) => ["text", "message", "content"]
            .iter()
            .filter_map(|key| object.get(*key))
            .map(plain)
            .find(|text| !text.is_empty())
            .unwrap_or_default(),
        Value::Array(items) => {
            let mut all = String::new();
            for item in items {
                // Lists can also hold thinking, images and tool calls.
                if item.get("type").is_some_and(|kind| kind != "text") {
                    continue;
                }
                if !all.is_empty() && !all.ends_with('\n') {
                    all.push('\n');
                }
                all.push_str(&plain(item));
            }
            all
        }
        _ => String::new(),
    }
}

/// One line that says what a tool call is about. `first` finds the first string
/// of the input as it was written, because `Value` may sort the keys.
fn summarize(input: &Value, first: impl FnOnce() -> Option<String>) -> String {
    let known = ["command", "file_path", "path", "pattern", "url"]
        .iter()
        .filter_map(|key| input[*key].as_str())
        .map(one_line)
        .find(|line| !line.is_empty());
    known
        .or_else(|| input.as_str().map(one_line))
        .or_else(|| first().map(|text| one_line(&text)))
        .unwrap_or_default()
}

/// What a tool call is about: one short line, and the whole input with a
/// `key: value` line for each part.
pub fn describe_tool(input: &Value) -> (String, String) {
    let first = || {
        let mut values = input.as_object()?.values();
        Some(values.find_map(Value::as_str)?.to_owned())
    };
    (summarize(input, first), describe(input))
}

fn describe(input: &Value) -> String {
    let show = |value: &Value| match value {
        Value::String(text) => clean(text),
        Value::Null => String::new(),
        other => clean(&other.to_string()),
    };
    let Some(object) = input.as_object() else {
        return show(input);
    };
    let lines = object
        .iter()
        .map(|(key, value)| format!("{}: {}", one_line(key), show(value)));
    lines.collect::<Vec<_>>().join("\n")
}

fn one_line(text: &str) -> String {
    let words = clean(text);
    let line = words.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().nth(MAX_SUMMARY).is_none() {
        return line;
    }
    let mut short: String = line.chars().take(MAX_SUMMARY - 1).collect();
    short.push('…');
    short
}

/// Keeps the end, where a command says how it went.
pub fn keep_end(mut text: String) -> ToolOutput {
    let cut = text.len() > MAX_OUTPUT;
    if cut {
        let start = text.ceil_char_boundary(text.len() - MAX_OUTPUT);
        text = text[start..].to_owned();
    }
    ToolOutput { text, cut }
}

/// Removes terminal escape codes, and control characters except newline and
/// tab.
pub fn clean(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    Cleaner::default().push(text, &mut cleaned);
    cleaned
}

/// Where in an escape code the text is.
#[derive(Debug, Default, Clone, Copy)]
enum Cleaner {
    #[default]
    Text,
    /// After the escape character.
    Escape,
    /// In a code like a color, which ends with a letter.
    Sequence,
    /// In a code with free text, like a window title or a link.
    Title,
}

impl Cleaner {
    fn push(&mut self, text: &str, cleaned: &mut String) {
        for c in text.chars() {
            *self = match (*self, c) {
                (_, '\u{1b}') => Self::Escape,
                (_, '\u{9b}') | (Self::Escape, '[') => Self::Sequence,
                (_, '\u{90}' | '\u{98}' | '\u{9d}'..='\u{9f}')
                | (Self::Escape, ']' | 'P' | 'X' | '^' | '_') => Self::Title,
                (Self::Title, '\u{7}' | '\u{9c}') => Self::Text,
                // A title never ends in a new line, so an unfinished one can't
                // hide everything after it.
                (Self::Title, c) if c != '\n' => Self::Title,
                (Self::Escape, ' '..='/') => Self::Escape,
                (Self::Sequence, ' '..='?') => Self::Sequence,
                (Self::Escape, '0'..='~') | (Self::Sequence, '@'..='~') => Self::Text,
                (_, c) => {
                    if c == '\n' || c == '\t' || !c.is_control() {
                        cleaned.push(c);
                    }
                    Self::Text
                }
            };
        }
    }
}

// Just enough of each line's shape to read a tool's input in written order.

#[derive(Deserialize)]
struct EventLine {
    event: InputHolder,
}

#[derive(Deserialize)]
struct MessageLine {
    message: MessageContent,
}

#[derive(Deserialize)]
struct MessageContent {
    content: Vec<InputHolder>,
}

#[derive(Deserialize)]
struct InputHolder {
    #[serde(default)]
    input: FirstString,
}

/// The first string among an object's values.
#[derive(Default)]
struct FirstString(Option<String>);

impl<'de> Deserialize<'de> for FirstString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;

        impl<'de> Visitor<'de> for Object {
            type Value = FirstString;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<FirstString, A::Error> {
                let mut first = None;
                while let Some((_, value)) = map.next_entry::<String, Value>()? {
                    if let Value::String(text) = value
                        && !text.is_empty()
                    {
                        first.get_or_insert(text);
                    }
                }
                Ok(FirstString(first))
            }
        }

        deserializer.deserialize_map(Object)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write as _, time::Instant};

    use serde_json::json;

    use super::*;

    struct Log {
        _folder: tempfile::TempDir,
        path: PathBuf,
        reader: LogReader,
        /// What a screen would show after applying every change.
        shown: Vec<Entry>,
    }

    impl Log {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("events.ndjson");
            Self {
                reader: LogReader::new(path.clone()),
                _folder: folder,
                path,
                shown: Vec::new(),
            }
        }

        fn write(&mut self, bytes: &[u8]) -> Vec<Change> {
            let mut file = File::options()
                .create(true)
                .append(true)
                .open(&self.path)
                .unwrap();
            file.write_all(bytes).unwrap();
            self.read()
        }

        fn read(&mut self) -> Vec<Change> {
            let changes = self.reader.read_new().unwrap();
            for change in &changes {
                match change {
                    Change::Added(entry) => {
                        assert!(self.shown.iter().all(|shown| shown.id != entry.id));
                        self.shown.push(entry.clone());
                    }
                    Change::Updated(entry) => {
                        let mut shown = self.shown.iter_mut();
                        *shown.find(|shown| shown.id == entry.id).unwrap() = entry.clone();
                    }
                }
            }
            changes
        }

        fn kinds(&self) -> Vec<EntryKind> {
            self.shown.iter().map(|entry| entry.kind.clone()).collect()
        }
    }

    fn lines(values: &[Value]) -> Vec<u8> {
        let lines = values.iter().map(|value| format!("{value}\n"));
        lines.collect::<String>().into_bytes()
    }

    /// The entries of a log, read whole and then again one byte at a time.
    fn entries(values: &[Value]) -> Vec<EntryKind> {
        let bytes = lines(values);
        let mut whole = Log::new();
        whole.write(&bytes);
        let mut slow = Log::new();
        for byte in bytes {
            slow.write(&[byte]);
        }
        assert_eq!(whole.shown, slow.shown);
        assert_eq!(whole.reader.skipped(), 0);
        whole.kinds()
    }

    fn event(event: Value) -> Value {
        json!({"type": "event", "event": event})
    }

    fn stream(event: Value) -> Value {
        json!({"type": "stream_event", "event": event})
    }

    fn assistant(content: Value) -> Value {
        json!({"type": "assistant", "message": {"id": "m1", "content": content}})
    }

    fn text(text: &str) -> EntryKind {
        EntryKind::Text(text.into())
    }

    fn thinking(text: &str) -> EntryKind {
        EntryKind::Thinking(text.into())
    }

    fn tool(
        name: &str,
        summary: &str,
        detail: &str,
        status: ToolStatus,
        output: &str,
    ) -> EntryKind {
        EntryKind::Tool {
            name: name.into(),
            summary: summary.into(),
            detail: detail.into(),
            status,
            output: ToolOutput {
                text: output.into(),
                cut: false,
            },
        }
    }

    fn finished(ok: bool, text: &str) -> EntryKind {
        EntryKind::Finished {
            ok,
            text: text.into(),
        }
    }

    #[test]
    fn command_code_log() {
        let entries = entries(&[
            event(json!({"type": "run_start"})),
            event(json!({"type": "turn_start"})),
            event(json!({"type": "thinking_start"})),
            event(json!({"type": "thinking_delta", "delta": "Let me "})),
            event(json!({"type": "thinking_delta", "delta": "look."})),
            event(json!({"type": "thinking_end"})),
            event(json!({"type": "message_start"})),
            event(json!({"type": "text_delta", "delta": "I'll run "})),
            event(json!({"type": "text_delta", "delta": "the tests. é"})),
            event(json!({"type": "model_request_end", "usage": {"input": 5}})),
            event(json!({"type": "message_end",
                "content": [{"type": "text", "text": "I'll run the tests. é"}]})),
            event(
                json!({"type": "tool_queued", "toolCallId": "1", "toolName": "shell",
                "input": {"command": "cargo\ntest"}}),
            ),
            event(
                json!({"type": "tool_queued", "toolCallId": "2", "toolName": "read",
                "input": {"path": "a.rs", "limit": 5}}),
            ),
            event(
                json!({"type": "tool_queued", "toolCallId": "3", "toolName": "read",
                "input": {"path": "b.rs"}}),
            ),
            event(json!({"type": "tool_running", "toolCallId": "1"})),
            event(json!({"type": "tool_update", "toolCallId": "1", "partial": "one"})),
            event(json!({"type": "tool_update", "toolCallId": "3", "partial": {"text": "half"}})),
            event(json!({"type": "tool_errored", "toolCallId": "2",
                "error": {"message": "no such file"}})),
            event(json!({"type": "tool_completed", "toolCallId": "1",
                "result": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]})),
            event(json!({"type": "message_start"})),
            event(json!({"type": "message_end", "content": "All good."})),
            event(json!({"type": "turn_end"})),
            event(json!({"type": "run_end", "result": "All good."})),
            json!({"type": "result", "subtype": "success", "finalText": "All good.",
                "usage": {}, "durationMs": 12}),
        ]);
        let expected = [
            thinking("Let me look."),
            text("I'll run the tests. é"),
            tool(
                "shell",
                "cargo test",
                "command: cargo\ntest",
                ToolStatus::Done,
                "one\ntwo",
            ),
            tool(
                "read",
                "a.rs",
                "limit: 5\npath: a.rs",
                ToolStatus::Failed,
                "no such file",
            ),
            tool("read", "b.rs", "path: b.rs", ToolStatus::Running, "half"),
            text("All good."),
            finished(true, ""),
        ];
        assert_eq!(entries, expected);
    }

    /// What Claude Code writes for one message, with or without the stream.
    fn claude_log(streamed: bool) -> Vec<Value> {
        let log = [
            json!({"type": "system", "subtype": "init", "model": "claude-x"}),
            stream(json!({"type": "message_start", "message": {"id": "m1"}})),
            stream(json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}})),
            stream(json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "Hm"}})),
            stream(json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "m."}})),
            assistant(json!([{"type": "thinking", "thinking": "Hmm."}])),
            stream(json!({"type": "content_block_stop", "index": 0})),
            stream(json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "text", "text": ""}})),
            stream(json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "text_delta", "text": "Reading "}})),
            stream(json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "text_delta", "text": "it."}})),
            assistant(json!([{"type": "text", "text": "Reading it."}])),
            stream(json!({"type": "content_block_stop", "index": 1})),
            stream(json!({"type": "content_block_start", "index": 2,
                "content_block": {"type": "tool_use", "id": "t1", "name": "Read", "input": {}}})),
            stream(json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"file_pa"}})),
            stream(json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "th\": \"/a.rs\"}"}})),
            assistant(json!([{"type": "tool_use", "id": "t1", "name": "Read",
                "input": {"file_path": "/a.rs"}}])),
            stream(json!({"type": "content_block_stop", "index": 2})),
            stream(json!({"type": "message_stop"})),
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "gone", "is_error": true}
            ]}}),
            json!({"type": "rate_limit_event", "rate_limit_info": {"unifiedWindows": {
                "five_hour": {"utilization": 0.25}, "seven_day": {"utilization": 0.5}}}}),
            json!({"type": "rate_limit_event", "rate_limit_info": {"unifiedWindows": {
                "five_hour": {"utilization": 0.75}, "seven_day": {}}}}),
            json!({"type": "result", "subtype": "error_max_turns", "is_error": true}),
        ];
        let kept = log
            .into_iter()
            .filter(|line| streamed || line["type"] != "stream_event");
        kept.collect()
    }

    #[test]
    fn claude_log_shows_nothing_twice() {
        let limit = |name: &str, used| EntryKind::Limit {
            name: name.into(),
            used,
        };
        let expected = [
            EntryKind::Note("Started with claude-x".into()),
            thinking("Hmm."),
            text("Reading it."),
            tool(
                "Read",
                "/a.rs",
                "file_path: /a.rs",
                ToolStatus::Failed,
                "gone",
            ),
            limit("five_hour", 0.75),
            limit("seven_day", 0.5),
            finished(false, "error_max_turns"),
        ];
        assert_eq!(entries(&claude_log(true)), expected);
        assert_eq!(entries(&claude_log(false)), expected);
    }

    #[test]
    fn a_whole_claude_message_after_its_stream_is_not_repeated() {
        let start = |index: u64| {
            stream(json!({"type": "content_block_start", "index": index,
                "content_block": {"type": "text", "text": ""}}))
        };
        let delta = |index: u64, text: &str| {
            stream(json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "text_delta", "text": text}}))
        };
        // No message ids here, and the same words in both blocks.
        let entries = entries(&[
            stream(json!({"type": "message_start"})),
            start(0),
            delta(0, "Yes."),
            start(1),
            delta(1, "Yes."),
            stream(json!({"type": "message_stop"})),
            json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": "Yes."}, {"type": "text", "text": "Yes."}]}}),
            json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": "New."}]}}),
            json!({"type": "result", "subtype": "success", "is_error": false, "result": "New."}),
        ]);
        let expected = [text("Yes."), text("Yes."), text("New."), finished(true, "")];
        assert_eq!(entries, expected);
    }

    #[test]
    fn a_streaming_message_updates_one_entry() {
        let mut log = Log::new();
        let delta = |text: &str| lines(&[event(json!({"type": "text_delta", "delta": text}))]);
        assert!(matches!(log.write(&delta("a"))[..], [Change::Added(_)]));
        assert!(matches!(log.write(&delta("b"))[..], [Change::Updated(_)]));
        assert!(log.read().is_empty());
        assert_eq!(log.kinds(), [text("ab")]);
    }

    #[test]
    fn a_half_line_waits_for_its_end() {
        let mut log = Log::new();
        assert!(log.read().is_empty());
        let line = lines(&[assistant(json!([{"type": "text", "text": "hi"}]))]);
        let (start, end) = line.split_at(20);
        assert!(log.write(start).is_empty());
        assert_eq!(log.reader.skipped(), 0);
        log.write(end);
        assert_eq!(log.kinds(), [text("hi")]);
    }

    #[test]
    fn a_shortened_file_is_read_again() {
        let mut log = Log::new();
        log.write(&lines(&[
            assistant(json!([{"type": "text", "text": "the first try"}])),
            assistant(json!([{"type": "text", "text": "goes on"}])),
        ]));
        log.write(b"{\"half");
        let again = lines(&[assistant(json!([{"type": "text", "text": "again"}]))]);
        fs::write(&log.path, again).unwrap();
        log.read();
        assert_eq!(log.reader.restarts(), 1);
        // New ids, so the old entries aren't mistaken for the new one.
        let expected = [text("the first try"), text("goes on"), text("again")];
        assert_eq!(log.kinds(), expected);
    }

    #[test]
    fn broken_and_huge_lines_are_counted_and_skipped() {
        let mut log = Log::new();
        log.write(b"not json\n\n[1]\n\xff\n{\"type\":\"new\"}\n{\"type\":\"event\"}\n");
        assert_eq!(log.reader.skipped(), 3);
        log.write(&vec![b'x'; MAX_LINE + 1]);
        assert_eq!(log.reader.line.capacity(), 0);
        log.write(b"the rest of it\n");
        assert_eq!(log.reader.skipped(), 4);
        log.write(&lines(&[assistant(
            json!([{"type": "text", "text": "fine"}]),
        )]));
        assert_eq!(log.kinds(), [text("fine")]);
    }

    #[test]
    fn escape_codes_are_stripped() {
        assert_eq!(clean("\u{1b}[1;31mred\u{1b}[0m\ta\r\nb\u{7}"), "red\ta\nb");
        assert_eq!(clean("\u{1b}]0;title\u{7}a\u{1b}]8;;x\u{1b}\\b"), "ab");
        assert_eq!(clean("\u{9b}2Ja\u{9d}title\u{9c}b\u{1b}(Bc\u{85}"), "abc");
        assert_eq!(clean("\u{1b}]never ends\nstill here"), "\nstill here");
        let entries = entries(&[
            event(json!({"type": "text_delta", "delta": "a\u{1b}[3"})),
            event(json!({"type": "text_delta", "delta": "1mb"})),
            event(
                json!({"type": "tool_queued", "toolCallId": "1", "toolName": "\u{1b}[1msh",
                "input": {"command": "\u{1b}]0;x\u{7}ls"}}),
            ),
            event(json!({"type": "tool_completed", "toolCallId": "1", "result": "\u{1b}[2Jok"})),
        ]);
        let expected = [
            text("ab"),
            tool("sh", "ls", "command: ls", ToolStatus::Done, "ok"),
        ];
        assert_eq!(entries, expected);
    }

    #[test]
    fn long_output_keeps_its_end() {
        let output = keep_end(format!("start{}end", "é".repeat(MAX_OUTPUT)));
        assert!(output.cut);
        assert!(output.text.len() <= MAX_OUTPUT);
        assert!(output.text.ends_with("éend"));
        assert!(!keep_end("x".repeat(MAX_OUTPUT)).cut);
    }

    #[test]
    fn a_summary_is_one_short_line() {
        let summary = |input: Value| summarize(&input, || Some("first".into()));
        assert_eq!(summary(json!({"command": "a\n  b", "path": "p"})), "a b");
        assert_eq!(summary(json!({"pattern": "*.rs", "limit": 1})), "*.rs");
        assert_eq!(summary(json!({"question": "why"})), "first");
        let long = summary(json!({"url": "é".repeat(300)}));
        assert_eq!(long.chars().count(), MAX_SUMMARY);
    }

    #[test]
    fn other_inputs_use_their_first_string_as_written() {
        let mut log = Log::new();
        let input = r#"{"n":1,"zeta":"first","alpha":"second"}"#;
        let half = json!(input);
        let written = format!(
            r#"{{"type":"event","event":{{"type":"tool_queued","toolCallId":"1","input":{input}}}}}
{{"type":"assistant","message":{{"content":[{{"type":"text","text":""}},{{"type":"tool_use","id":"2","input":{input}}}]}}}}
{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"3"}}}}}}
{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"partial_json":{half}}}}}}}
{{"type":"stream_event","event":{{"type":"content_block_stop","index":0}}}}
"#
        );
        log.write(written.as_bytes());
        assert_eq!(log.shown.len(), 3);
        for kind in log.kinds() {
            assert!(matches!(kind, EntryKind::Tool { summary, .. } if summary == "first"));
        }
    }

    #[test]
    fn a_big_log_is_read_quickly() {
        let mut bytes = Vec::new();
        while bytes.len() < 800 * 1024 {
            let id = bytes.len().to_string();
            for _ in 0..200 {
                bytes.extend(lines(&[event(
                    json!({"type": "text_delta", "delta": "word "}),
                )]));
            }
            bytes.extend(lines(&[
                event(
                    json!({"type": "tool_queued", "toolCallId": id, "toolName": "shell",
                    "input": {"command": "ls"}}),
                ),
                event(json!({"type": "tool_completed", "toolCallId": id,
                    "result": "line\n".repeat(2000)})),
            ]));
        }
        let mut log = Log::new();
        fs::write(&log.path, bytes).unwrap();
        let start = Instant::now();
        let changes = log.reader.read_new().unwrap();
        let took = start.elapsed();
        println!("read in {took:?}");
        assert!(changes.len() > 20);
        assert!(took.as_secs_f32() < 1.0, "took {took:?}");
    }
}
