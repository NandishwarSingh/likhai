//! The chat completions that OpenRouter and local servers share.

use serde_json::{Value, json};

use super::{Answer, AskError, CancelFlag, Request, error::tidy, http, sse::Events};
use crate::models::{Model, Price, Provider};

/// How much of an answer that isn't a stream is kept to find an error in it.
const MAX_PLAIN: usize = 64 * 1024;

pub fn body(request: &Request, model: &Model) -> Value {
    let mut body = json!({
        "model": model.id,
        "stream": true,
        "messages": [
            { "role": "system", "content": request.system },
            { "role": "user", "content": request.prompt },
        ],
    });
    // A model that was free when it was chosen may cost money by now. With this
    // OpenRouter turns the question down instead of sending a bill.
    if (model.provider, model.price) == (Provider::OpenRouter, Price::Free) {
        body["provider"] = json!({ "max_price": { "prompt": 0, "completion": 0 } });
    }
    body
}

pub fn read(
    call: &http::Call,
    cancel: &CancelFlag,
    on_text: &mut dyn FnMut(&str),
) -> Result<Answer, AskError> {
    let mut events = Events::default();
    let mut text = String::new();
    let mut plain = Vec::new();
    let mut on_bytes = |bytes: &[u8]| {
        if text.is_empty() && plain.len() < MAX_PLAIN {
            plain.extend_from_slice(bytes);
        }
        for data in events.feed(bytes) {
            if cancel.is_cancelled() {
                return Err(AskError::Cancelled);
            }
            if on_event(call, &data, &mut text, on_text)? {
                return Ok(true);
            }
        }
        Ok(false)
    };
    // Some servers leave out the empty line after the last event.
    if call.send(cancel, &mut on_bytes)? || on_bytes(b"\n\n")? {
        return Ok(Answer { text });
    }
    // Some report an error as if it were an answer.
    if let Ok(json) = serde_json::from_slice::<Value>(&plain)
        && let Some(error) = error(call, &json)
    {
        return Err(error);
    }
    Err(AskError::CutOff)
}

/// Takes in one event. True when it was the last one.
fn on_event(
    call: &http::Call,
    data: &str,
    text: &mut String,
    on_text: &mut dyn FnMut(&str),
) -> Result<bool, AskError> {
    if data.trim() == "[DONE]" {
        return Ok(true);
    }
    let Ok(event) = serde_json::from_str::<Value>(data) else {
        // A hole in the middle of code is worse than no answer.
        return Err(AskError::CutOff);
    };
    if let Some(error) = error(call, &event) {
        return Err(error);
    }
    if let Some(more) = event
        .pointer("/choices/0/delta/content")
        .and_then(Value::as_str)
        && !more.is_empty()
    {
        text.push_str(more);
        on_text(more);
    }
    let reason = event
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str);
    match reason {
        None | Some("") => Ok(false),
        Some("length" | "error") => Err(AskError::CutOff),
        Some("content_filter") => Err(AskError::Refused {
            provider: call.provider,
            said: tidy("A content filter stopped it."),
        }),
        Some(_) => Ok(true),
    }
}

fn error(call: &http::Call, json: &Value) -> Option<AskError> {
    let error = [json.get("error"), json.pointer("/choices/0/error")]
        .into_iter()
        .flatten()
        .find(|error| !error.is_null())?;
    let status = error
        .get("code")
        .and_then(Value::as_u64)
        .and_then(|code| u16::try_from(code).ok())
        .unwrap_or(500);
    let said = http::message(&json!({ "error": error }));
    Some(call.refused_with(status, None, &said))
}
