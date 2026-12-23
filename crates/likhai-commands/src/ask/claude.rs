//! Asks through the `claude` program, so it's the user's own login that pays.

use std::{
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    os::unix::process::CommandExt as _,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;

use super::{Answer, AskError, CancelFlag, Quiet, Request, error::tidy, http::until, wait};
use crate::models::{Model, Provider};

/// How much of its error output is kept.
const MAX_STDERR: usize = 4096;

/// The exact arguments. The question isn't one of them: it goes to stdin, where
/// other programs on this Mac can't read it.
pub fn arguments(model: &str, system: &str) -> Vec<String> {
    [
        "-p",
        "--output-format",
        "stream-json",
        "--include-partial-messages",
        "--verbose",
        // No tools at all: it has everything it needs in the question, and code
        // from a file must never get something to run.
        "--tools",
        "",
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--no-session-persistence",
        "--model",
        model,
        "--system-prompt",
        system,
    ]
    .map(String::from)
    .into()
}

enum Heard {
    Line(String),
    Stderr(Vec<u8>),
}

/// The running program. Dropping it kills it and what it started.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = kill_process_group(Pid::from_child(&self.0), Signal::KILL);
            let _ = self.0.wait();
        }
    }
}

pub fn ask(
    silence: Duration,
    request: &Request,
    model: &Model,
    cancel: &CancelFlag,
    on_text: &mut dyn FnMut(&str),
) -> Result<Answer, AskError> {
    if cancel.is_cancelled() {
        return Err(AskError::Cancelled);
    }
    let (_running, heard) = start(request, model).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => AskError::ClaudeNotInstalled,
        _ => down(&error.to_string()),
    })?;
    let mut reading = Reading::new(&model.id);
    let mut stderr = Vec::new();
    loop {
        match wait(&heard, silence, cancel) {
            Ok(Heard::Line(line)) => {
                if let Some(result) = reading.line(&line, on_text) {
                    return result;
                }
            }
            Ok(Heard::Stderr(bytes)) => {
                stderr.extend(bytes);
                stderr.truncate(MAX_STDERR);
            }
            Err(Quiet::Cancelled) => return Err(AskError::Cancelled),
            Err(_) if !reading.text.is_empty() => return Err(AskError::CutOff),
            Err(Quiet::TooLong) => return Err(down("It didn't answer in time.")),
            Err(Quiet::Closed) => {
                return Err(reading.failure(None, &String::from_utf8_lossy(&stderr)));
            }
        }
    }
}

fn down(said: &str) -> AskError {
    AskError::ServerDown {
        provider: Provider::Claude,
        said: tidy(said),
    }
}

fn start(request: &Request, model: &Model) -> io::Result<(Running, mpsc::Receiver<Heard>)> {
    let child = Command::new(&request.servers.claude)
        .args(arguments(&model.id, &request.system))
        // Away from the project, whose settings could make it run something.
        .current_dir(std::env::temp_dir())
        // The user's own hooks and instructions aren't meant for this either.
        // As a variable, because older versions refuse a flag they don't know.
        .env("CLAUDE_CODE_SAFE_MODE", "1")
        // With one of these set it would bill the key instead of the plan.
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        // Set when likhai itself was started from inside a Claude Code session.
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own group, so that what it started can be ended with it.
        .process_group(0)
        .spawn()?;
    let mut running = Running(child);
    let missing = || io::Error::other("it has no pipes");
    let mut stdin = running.0.stdin.take().ok_or_else(missing)?;
    let stdout = running.0.stdout.take().ok_or_else(missing)?;
    let mut stderr = running.0.stderr.take().ok_or_else(missing)?;

    let prompt = request.prompt.clone();
    // On its own thread: a long question doesn't fit in the pipe at once.
    thread::Builder::new()
        .name("ask-write".into())
        .spawn(move || {
            // Fails only when the program is gone, and its output says why.
            let _ = stdin.write_all(prompt.as_bytes());
        })?;
    let (tell, heard) = mpsc::channel();
    let tell_stderr = tell.clone();
    thread::Builder::new()
        .name("ask-stderr".into())
        .spawn(move || {
            let mut chunk = [0; MAX_STDERR];
            while let Ok(n @ 1..) = stderr.read(&mut chunk) {
                if tell_stderr.send(Heard::Stderr(chunk[..n].into())).is_err() {
                    return;
                }
            }
        })?;
    thread::Builder::new()
        .name("ask-read".into())
        .spawn(move || {
            let mut lines = BufReader::new(stdout);
            let mut line = Vec::new();
            while let Ok(1..) = lines.read_until(b'\n', &mut line) {
                let text = String::from_utf8_lossy(&line).into_owned();
                line.clear();
                if tell.send(Heard::Line(text)).is_err() {
                    return;
                }
            }
        })?;
    Ok((running, heard))
}

/// What has been understood of its output so far.
struct Reading<'a> {
    model: &'a str,
    text: String,
    /// The kind of error the last message had.
    error: Option<String>,
    /// When a used up limit is over, in seconds since 1970.
    resets_at: Option<u64>,
}

impl<'a> Reading<'a> {
    fn new(model: &'a str) -> Self {
        Self {
            model,
            text: String::new(),
            error: None,
            resets_at: None,
        }
    }

    /// Takes in one line. Gives something back once it's over.
    fn line(
        &mut self,
        line: &str,
        on_text: &mut dyn FnMut(&str),
    ) -> Option<Result<Answer, AskError>> {
        let json = serde_json::from_str::<Value>(line).ok()?;
        let string = |at: &str| json.pointer(at).and_then(Value::as_str);
        match string("/type")? {
            "stream_event" if string("/event/delta/type") == Some("text_delta") => {
                self.say(string("/event/delta/text")?, on_text);
            }
            "assistant" => self.error = string("/error").map(Into::into),
            "rate_limit_event" if string("/rate_limit_info/status") == Some("rejected") => {
                self.resets_at = json
                    .pointer("/rate_limit_info/resetsAt")
                    .and_then(Value::as_u64);
            }
            "result" => return Some(self.result(&json, on_text)),
            _ => {}
        }
        None
    }

    fn say(&mut self, text: &str, on_text: &mut dyn FnMut(&str)) {
        if !text.is_empty() {
            self.text.push_str(text);
            on_text(text);
        }
    }

    fn result(&mut self, json: &Value, on_text: &mut dyn FnMut(&str)) -> Result<Answer, AskError> {
        let string = |key: &str| json.get(key).and_then(Value::as_str);
        let said = string("result")
            .or_else(|| json.pointer("/errors/0").and_then(Value::as_str))
            .unwrap_or_default();
        let failed = json.get("is_error").and_then(Value::as_bool) == Some(true)
            || string("subtype").is_some_and(|kind| kind != "success");
        if failed || self.error.is_some() {
            let status = json.get("api_error_status").and_then(Value::as_u64);
            return Err(self.failure(status, said));
        }
        match string("stop_reason") {
            Some("max_tokens") => return Err(AskError::CutOff),
            Some("refusal") => {
                return Err(AskError::Refused {
                    provider: Provider::Claude,
                    said: String::new(),
                });
            }
            _ => {}
        }
        // After trouble with streaming it may fall back to one whole answer.
        if self.text.is_empty() {
            self.say(said, on_text);
        }
        Ok(Answer {
            text: std::mem::take(&mut self.text),
        })
    }

    /// Goes by the kind of error it names and the status, then by the words
    /// that older versions only have.
    fn failure(&self, status: Option<u64>, said: &str) -> AskError {
        let provider = Provider::Claude;
        let lower = said.to_lowercase();
        let says = |words: &[&str]| words.iter().any(|w| lower.contains(w));
        let kind = self.error.as_deref().unwrap_or_default();
        if says(&["may be incomplete"]) || kind == "max_output_tokens" {
            return AskError::CutOff;
        }
        if says(&["unable to connect", "enotfound"]) {
            return AskError::NoNetwork;
        }
        if kind == "authentication_failed"
            || status == Some(401)
            || says(&["not logged in", "/login", "invalid api key"])
        {
            return AskError::ClaudeNotLoggedIn;
        }
        if kind == "billing_error"
            || status == Some(402)
            || says(&["credit balance", "requires usage credits"])
        {
            return AskError::OutOfCredits(provider);
        }
        if kind == "rate_limit"
            || status == Some(429)
            || says(&["you've hit your", "limit reached"])
        {
            return AskError::RateLimited {
                provider,
                retry_after: self
                    .resets_at
                    .and_then(|time| until(Duration::from_secs(time))),
            };
        }
        if kind == "model_not_found" || status == Some(404) {
            return AskError::ModelGone {
                model: self.model.into(),
            };
        }
        let unexplained = status.is_none() && matches!(kind, "" | "unknown");
        if matches!(kind, "overloaded" | "server_error")
            || status.is_some_and(|s| s >= 500)
            || unexplained
        {
            return down(said);
        }
        AskError::Refused {
            provider,
            said: tidy(said),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error that these lines of output lead to.
    fn error_of(output: &str) -> AskError {
        let mut reading = Reading::new("opus");
        let result = output
            .lines()
            .find_map(|line| reading.line(line, &mut |_| {}));
        result.unwrap().unwrap_err()
    }

    #[test]
    fn what_claude_says_went_wrong() {
        let provider = Provider::Claude;
        let result = |said: &str| {
            format!(r#"{{"type":"result","subtype":"success","is_error":true,"result":"{said}"}}"#)
        };
        let named = |kind: &str| {
            let result = result("API Error");
            format!("{{\"type\":\"assistant\",\"error\":\"{kind}\"}}\n{result}")
        };
        for (output, expected) in [
            (
                result("Not logged in · Please run /login"),
                AskError::ClaudeNotLoggedIn,
            ),
            (named("authentication_failed"), AskError::ClaudeNotLoggedIn),
            (named("billing_error"), AskError::OutOfCredits(provider)),
            (
                result("Credit balance is too low"),
                AskError::OutOfCredits(provider),
            ),
            (
                result("You've hit your session limit"),
                AskError::RateLimited {
                    provider,
                    retry_after: None,
                },
            ),
            (
                named("model_not_found"),
                AskError::ModelGone {
                    model: "opus".into(),
                },
            ),
            (
                named("overloaded"),
                AskError::ServerDown {
                    provider,
                    said: "API Error".into(),
                },
            ),
            (
                named("invalid_request"),
                AskError::Refused {
                    provider,
                    said: "API Error".into(),
                },
            ),
            (
                result("API Error: Unable to connect to API (ENOTFOUND)"),
                AskError::NoNetwork,
            ),
            (
                result(
                    "API Error: Connection lost mid-response. The response above may be incomplete.",
                ),
                AskError::CutOff,
            ),
            (
                r#"{"type":"result","subtype":"success","result":"a","stop_reason":"max_tokens"}"#
                    .into(),
                AskError::CutOff,
            ),
        ] {
            assert_eq!(error_of(&output), expected, "{output}");
        }

        let limited = error_of(&format!(
            "{}\n{}",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":99999999999}}"#,
            named("rate_limit")
        ));
        assert!(
            matches!(
                limited,
                AskError::RateLimited {
                    retry_after: Some(_),
                    ..
                }
            ),
            "{limited:?}"
        );
    }
}
