//! What the boss prints, as events, and what we write back.

use serde_json::{Value, json};

/// In seconds. The tool goes on without us after it.
const HOOK_TIMEOUT: u32 = 600;

/// Longest piece of a tool's output kept for the chat. The full text stays in
/// the session's own log.
const MAX_TOOL_OUTPUT: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The session is up. Comes again at the start of every turn.
    Started {
        session: String,
        model: String,
    },
    /// A turn is running.
    Working,
    /// More of the text being written now.
    TextDelta(String),
    /// Thinking started or went on. The text is only there when the model shares it.
    Thinking(String),
    /// A finished piece of text. Replaces the deltas since the last one.
    Text(String),
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        id: String,
        text: String,
        is_error: bool,
    },
    Permission(Permission),
    Question {
        request: String,
        input: Value,
        questions: Vec<Question>,
    },
    /// A request we were asked to answer was withdrawn.
    RequestCancelled(String),
    /// How much of the plan is used, from 0 to 1, for each window it names.
    Limit {
        window: String,
        used: f64,
        resets_at: i64,
    },
    /// The turn is over and the boss waits for the next message.
    Done {
        is_error: bool,
        text: String,
        usage: Usage,
    },
    /// The process is gone. `code` is missing when it was killed.
    Stopped {
        code: Option<i32>,
        stderr: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Permission {
    pub request: String,
    pub tool: String,
    pub description: String,
    pub input: Value,
    /// The [`Event::ToolUse`] it's about.
    pub tool_use: String,
    /// What "always allow" would add, as the boss suggested it.
    pub suggestions: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub header: String,
    pub text: String,
    pub multiple: bool,
    pub choices: Vec<QuestionChoice>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuestionChoice {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
}

/// The answer to a permission request.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Allow,
    /// Allow, and don't ask again for the same thing.
    AllowAlways,
    Deny(String),
}

fn text_of(value: &Value) -> String {
    let mut out = match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    if out.len() > MAX_TOOL_OUTPUT {
        let mut end = MAX_TOOL_OUTPUT;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push_str("\n[cut off]");
    }
    out
}

fn string(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn number(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Reads one line. Lines we don't know give no events, so a newer Claude Code
/// doesn't break the chat.
pub fn parse(line: &str) -> Vec<Event> {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    // Subagents share the stream. Only the main conversation is shown.
    if value
        .get("parent_tool_use_id")
        .is_some_and(|v| !v.is_null())
    {
        return Vec::new();
    }
    match value.get("type").and_then(Value::as_str) {
        Some("system") => system(&value),
        Some("stream_event") => stream(&value),
        kind @ Some("assistant" | "user") => blocks(&value)
            .iter()
            .filter_map(|block| message_event(kind, block))
            .collect(),
        Some("control_request") => control(&value).into_iter().collect(),
        Some("control_cancel_request") => {
            vec![Event::RequestCancelled(string(&value, "request_id"))]
        }
        Some("rate_limit_event") => limits(&value),
        Some("result") => vec![result(&value)],
        _ => Vec::new(),
    }
}

/// One block of a message, for a live line and for a saved one.
pub(crate) fn message_event(kind: Option<&str>, block: &Value) -> Option<Event> {
    match kind? {
        "assistant" => assistant_block(block),
        "user" => user_block(block),
        _ => None,
    }
}

pub(crate) fn blocks(value: &Value) -> Vec<Value> {
    value
        .pointer("/message/content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn system(value: &Value) -> Vec<Event> {
    match value.get("subtype").and_then(Value::as_str) {
        Some("init") => vec![
            Event::Started {
                session: string(value, "session_id"),
                model: string(value, "model"),
            },
            Event::Working,
        ],
        _ => Vec::new(),
    }
}

fn stream(value: &Value) -> Vec<Event> {
    let Some(delta) = value.pointer("/event/delta") else {
        return Vec::new();
    };
    match delta.get("type").and_then(Value::as_str) {
        Some("text_delta") => vec![Event::TextDelta(string(delta, "text"))],
        Some("thinking_delta") => vec![Event::Thinking(string(delta, "thinking"))],
        _ => Vec::new(),
    }
}

fn assistant_block(block: &Value) -> Option<Event> {
    match block.get("type").and_then(Value::as_str)? {
        "text" => Some(Event::Text(string(block, "text"))),
        "tool_use" => Some(Event::ToolUse {
            id: string(block, "id"),
            name: string(block, "name"),
            input: block.get("input").cloned().unwrap_or(Value::Null),
        }),
        _ => None,
    }
}

fn user_block(block: &Value) -> Option<Event> {
    (block.get("type").and_then(Value::as_str)? == "tool_result").then(|| Event::ToolResult {
        id: string(block, "tool_use_id"),
        text: text_of(block.get("content").unwrap_or(&Value::Null)),
        is_error: block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn control(value: &Value) -> Option<Event> {
    let request = value.get("request")?;
    if request.get("subtype").and_then(Value::as_str)? != "can_use_tool" {
        return None;
    }
    let id = string(value, "request_id");
    let tool = string(request, "tool_name");
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    if tool == "AskUserQuestion" {
        let questions = questions(&input);
        if !questions.is_empty() {
            return Some(Event::Question {
                request: id,
                input,
                questions,
            });
        }
    }
    Some(Event::Permission(Permission {
        request: id,
        tool,
        description: string(request, "description"),
        input,
        tool_use: string(request, "tool_use_id"),
        suggestions: request
            .get("permission_suggestions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }))
}

fn questions(input: &Value) -> Vec<Question> {
    let Some(list) = input.get("questions").and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .map(|q| Question {
            header: string(q, "header"),
            text: string(q, "question"),
            multiple: q
                .get("multiSelect")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            choices: q
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .map(|o| QuestionChoice {
                            label: string(o, "label"),
                            description: string(o, "description"),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect()
}

fn limits(value: &Value) -> Vec<Event> {
    let Some(windows) = value
        .pointer("/rate_limit_info/unifiedWindows")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    windows
        .iter()
        .filter_map(|(name, window)| {
            Some(Event::Limit {
                window: name.clone(),
                used: window.get("utilization")?.as_f64()?,
                resets_at: window
                    .get("resetsAt")
                    .and_then(Value::as_i64)
                    .unwrap_or_default(),
            })
        })
        .collect()
}

fn result(value: &Value) -> Event {
    let usage = value.get("usage").unwrap_or(&Value::Null);
    Event::Done {
        is_error: value
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        text: string(value, "result"),
        usage: Usage {
            input: number(usage, "input_tokens"),
            output: number(usage, "output_tokens"),
            cached: number(usage, "cache_read_input_tokens"),
        },
    }
}

/// An image sent along with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub media_type: String,
    pub base64: String,
}

pub fn user_message(text: &str, images: &[Image]) -> Value {
    let mut content: Vec<Value> = images
        .iter()
        .map(|image| {
            json!({"type": "image", "source": {
                "type": "base64", "media_type": image.media_type, "data": image.base64
            }})
        })
        .collect();
    content.push(json!({"type": "text", "text": text}));
    json!({"type": "user", "message": {"role": "user", "content": content}})
}

fn control_response(request: &str, response: Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": request, "response": response
    }})
}

pub fn permission_response(permission: &Permission, answer: &Answer) -> Value {
    let response = match answer {
        Answer::Allow => json!({"behavior": "allow", "updatedInput": permission.input}),
        Answer::AllowAlways => json!({
            "behavior": "allow",
            "updatedInput": permission.input,
            // Only the rules for this tool. The other suggestions would open a
            // whole folder or stop asking about edits, which is more than the
            // button says.
            "updatedPermissions": permission.suggestions.iter()
                .filter(|s| s.get("type").and_then(Value::as_str) == Some("addRules"))
                .collect::<Vec<_>>(),
        }),
        Answer::Deny(why) => json!({
            "behavior": "deny",
            "message": if why.trim().is_empty() { "The user said no to this." } else { why },
        }),
    };
    control_response(&permission.request, response)
}

/// `answers` pairs each question's text with what was picked or typed.
pub fn question_response(request: &str, input: &Value, answers: &[(String, String)]) -> Value {
    let mut input = input.clone();
    if let Some(object) = input.as_object_mut() {
        let answers = answers
            .iter()
            .map(|(q, a)| (q.clone(), Value::String(a.clone())))
            .collect();
        object.insert("answers".into(), Value::Object(answers));
    }
    control_response(request, json!({"behavior": "allow", "updatedInput": input}))
}

pub fn question_dismissed(request: &str) -> Value {
    control_response(
        request,
        json!({"behavior": "deny", "message": "The user closed the question without answering."}),
    )
}

/// With `hooks`, every tool waits for a [`hook_response`] before it starts and
/// after it ends.
pub fn initialize(hooks: bool) -> Value {
    let hook = |name: &str| json!([{"hookCallbackIds": [name], "timeout": HOOK_TIMEOUT}]);
    let hooks = hooks.then(|| {
        json!({
            "PreToolUse": hook("before"),
            "PostToolUse": hook("after"),
            "PostToolUseFailure": hook("after"),
        })
    });
    json!({"type": "control_request", "request_id": "likhai-init",
           "request": {"subtype": "initialize", "hooks": hooks}})
}

/// A tool that waits for us before it starts, or that has ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Hook {
    pub request: String,
    /// It ended, and otherwise it's about to start.
    pub ended: bool,
    pub call: ToolCall,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

pub fn parse_hook(line: &str) -> Option<Hook> {
    // Every line comes through here, and most are text that streams in.
    if !line.contains("hook_callback") {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type").and_then(Value::as_str)? != "control_request" {
        return None;
    }
    let request = value.get("request")?;
    if request.get("subtype").and_then(Value::as_str)? != "hook_callback" {
        return None;
    }
    let input = request.get("input")?;
    Some(Hook {
        request: string(&value, "request_id"),
        ended: request.get("callback_id").and_then(Value::as_str) == Some("after"),
        call: ToolCall {
            id: string(input, "tool_use_id"),
            name: string(input, "tool_name"),
            input: input.get("tool_input").cloned().unwrap_or(Value::Null),
        },
    })
}

/// Lets the tool go on. Whether it may run at all is decided elsewhere.
pub fn hook_response(hook: &Hook) -> Value {
    control_response(&hook.request, json!({}))
}

pub fn interrupt(number: u64) -> Value {
    json!({"type": "control_request", "request_id": format!("likhai-stop-{number}"),
           "request": {"subtype": "interrupt"}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_say_which_tool_waits() {
        let line = |callback: &str| {
            format!(
                r#"{{"type":"control_request","request_id":"h1","request":{{"subtype":"hook_callback","callback_id":"{callback}","input":{{"hook_event_name":"PreToolUse","tool_name":"Edit","tool_input":{{"file_path":"/x/a"}},"tool_use_id":"t1"}},"tool_use_id":"t1"}}}}"#
            )
        };
        let hook = parse_hook(&line("before")).unwrap();
        assert!(!hook.ended);
        assert_eq!(
            (hook.call.id.as_str(), hook.call.name.as_str()),
            ("t1", "Edit")
        );
        assert_eq!(hook.call.input["file_path"], "/x/a");
        assert!(parse_hook(&line("after")).unwrap().ended);
        assert_eq!(hook_response(&hook)["response"]["request_id"], "h1");
        // It's no permission, and text about hooks isn't one.
        assert_eq!(parse(&line("before")), vec![]);
        assert_eq!(
            parse_hook(r#"{"type":"assistant","x":"hook_callback"}"#),
            None
        );
        assert!(initialize(false)["request"]["hooks"].is_null());
    }

    #[test]
    fn unknown_and_broken_lines_are_ignored() {
        for line in [
            "",
            "not json",
            "{}",
            "[]",
            r#"{"type":"something_new","x":1}"#,
            r#"{"type":"assistant"}"#,
        ] {
            assert_eq!(parse(line), vec![], "{line}");
        }
    }

    #[test]
    fn subagent_lines_stay_out_of_the_chat() {
        let line = r#"{"type":"assistant","parent_tool_use_id":"toolu_1","message":{"content":[{"type":"text","text":"inner"}]}}"#;
        assert_eq!(parse(line), vec![]);
        let main = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"outer"}]}}"#;
        assert_eq!(parse(main), vec![Event::Text("outer".into())]);
    }

    #[test]
    fn permission_request_and_its_answers() {
        let line = r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"},"description":"List","permission_suggestions":[{"type":"addRules","rules":[]},{"type":"setMode","mode":"acceptEdits"}]}}"#;
        let events = parse(line);
        let [Event::Permission(p)] = events.as_slice() else {
            panic!("{events:?}")
        };
        assert_eq!((p.tool.as_str(), p.description.as_str()), ("Bash", "List"));
        let allow = permission_response(p, &Answer::Allow);
        assert_eq!(allow["response"]["request_id"], "r1");
        assert_eq!(
            allow["response"]["response"]["updatedInput"]["command"],
            "ls"
        );
        let always = permission_response(p, &Answer::AllowAlways);
        let rules = always["response"]["response"]["updatedPermissions"]
            .as_array()
            .unwrap();
        assert_eq!(
            rules.len(),
            1,
            "a wider suggestion must not slip in: {rules:?}"
        );
        let deny = permission_response(p, &Answer::Deny(" ".into()));
        assert_eq!(deny["response"]["response"]["behavior"], "deny");
        assert!(
            !deny["response"]["response"]["message"]
                .as_str()
                .unwrap()
                .trim()
                .is_empty()
        );
    }

    #[test]
    fn question_round_trip() {
        let line = r#"{"type":"control_request","request_id":"q1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"Which?","header":"Pick","multiSelect":true,"options":[{"label":"A","description":"first"},{"label":"B","description":""}]}]}}}"#;
        let events = parse(line);
        let [
            Event::Question {
                request,
                input,
                questions,
            },
        ] = events.as_slice()
        else {
            panic!("{events:?}")
        };
        assert!(questions[0].multiple);
        assert_eq!(questions[0].choices[1].label, "B");
        let reply = question_response(request, input, &[("Which?".into(), "A, B".into())]);
        assert_eq!(
            reply["response"]["response"]["updatedInput"]["answers"]["Which?"],
            "A, B"
        );
        assert!(reply["response"]["response"]["updatedInput"]["questions"].is_array());
    }

    #[test]
    fn long_tool_output_is_cut_on_a_character() {
        let long = "é".repeat(MAX_TOOL_OUTPUT);
        let line = json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":long}]}});
        let events = parse(&line.to_string());
        let [Event::ToolResult { text, .. }] = events.as_slice() else {
            panic!()
        };
        assert!(text.len() < MAX_TOOL_OUTPUT + 20 && text.ends_with("[cut off]"));
    }
}
