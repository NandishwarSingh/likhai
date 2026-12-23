//! Asks a model one question and streams its answer.
//!
//! [`ask`] blocks, so it belongs on a thread of its own. What waits for bytes
//! runs on another one still, and this side only waits for that in short
//! steps: that's how a cancelled question ends at once, whatever the network
//! or the program is doing.

mod chat;
mod claude;
mod error;
mod http;
mod sse;
#[cfg(test)]
mod tests;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

pub use claude::arguments as claude_arguments;
pub use error::AskError;

use crate::{
    keys::{Keys, Secret},
    models::{Model, Provider},
};

const CONNECT: Duration = Duration::from_secs(10);
/// How long a server or program may send nothing at all.
const SILENCE: Duration = Duration::from_secs(60);
/// How often a waiting question looks whether it was cancelled.
const STEP: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// How to answer. Never holds anything from a file.
    pub system: String,
    pub prompt: String,
    pub servers: Servers,
}

impl Request {
    pub fn new(system: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            system: system.into(),
            prompt: prompt.into(),
            servers: Servers::default(),
        }
    }
}

/// Where each provider is found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Servers {
    pub openrouter: String,
    pub local: String,
    /// The Claude Code program.
    pub claude: PathBuf,
}

impl Servers {
    pub const OLLAMA: &str = "http://localhost:11434/v1";
    pub const LM_STUDIO: &str = "http://localhost:1234/v1";
}

impl Default for Servers {
    fn default() -> Self {
        Self {
            openrouter: "https://openrouter.ai/api/v1".into(),
            local: Self::OLLAMA.into(),
            claude: "claude".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub text: String,
}

/// Stops a question from another thread. Clones share the same flag.
#[derive(Debug, Clone, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Asks, and gives each new piece of the answer to `on_text` on this thread.
/// The answer only counts when this returns `Ok`: pieces may have come before
/// an error too.
pub fn ask(
    request: Request,
    model: &Model,
    keys: &dyn Keys,
    cancel: CancelFlag,
    on_text: impl FnMut(&str),
) -> Result<Answer, AskError> {
    ask_within(SILENCE, &request, model, keys, &cancel, on_text)
}

fn ask_within(
    silence: Duration,
    request: &Request,
    model: &Model,
    keys: &dyn Keys,
    cancel: &CancelFlag,
    mut on_text: impl FnMut(&str),
) -> Result<Answer, AskError> {
    if model.provider == Provider::Claude {
        return claude::ask(silence, request, model, cancel, &mut on_text);
    }
    let key = key_for(model.provider, keys)?;
    let call = http::Call {
        provider: model.provider,
        server: server(model.provider, &request.servers),
        path: "/chat/completions",
        body: Some(chat::body(request, model)),
        key: key.as_ref(),
        model: &model.id,
        silence,
    };
    chat::read(&call, cancel, &mut on_text)
}

/// The raw answer to "which models do you have".
pub(crate) fn get_models(
    provider: Provider,
    servers: &Servers,
    keys: &dyn Keys,
    cancel: &CancelFlag,
) -> Result<String, AskError> {
    let key = match provider {
        // Its list is public, so the key stays out of it.
        Provider::OpenRouter => None,
        _ => key_for(provider, keys)?,
    };
    let mut answer = Vec::new();
    http::Call {
        provider,
        server: server(provider, servers),
        path: "/models",
        body: None,
        key: key.as_ref(),
        model: "",
        silence: SILENCE,
    }
    .send(cancel, &mut |bytes| {
        answer.extend_from_slice(bytes);
        Ok(false)
    })?;
    Ok(String::from_utf8_lossy(&answer).into_owned())
}

fn server(provider: Provider, servers: &Servers) -> &str {
    match provider {
        Provider::Local => &servers.local,
        _ => &servers.openrouter,
    }
}

/// A local server rarely wants a key, so only OpenRouter has to have one.
fn key_for(provider: Provider, keys: &dyn Keys) -> Result<Option<Secret>, AskError> {
    let key = keys
        .get(provider)
        .map_err(|error| AskError::Keychain(error.to_string()))?
        .filter(|key| !key.expose().is_empty());
    if key.is_none() && provider == Provider::OpenRouter {
        return Err(AskError::NoKey(provider));
    }
    Ok(key)
}

/// Why waiting ended without anything new.
enum Quiet {
    Cancelled,
    /// Nothing came for too long.
    TooLong,
    /// The other side is done.
    Closed,
}

fn wait<T>(from: &Receiver<T>, silence: Duration, cancel: &CancelFlag) -> Result<T, Quiet> {
    let started = Instant::now();
    loop {
        if cancel.is_cancelled() {
            return Err(Quiet::Cancelled);
        }
        let left = silence.saturating_sub(started.elapsed());
        match from.recv_timeout(left.min(STEP)) {
            Ok(next) => return Ok(next),
            Err(RecvTimeoutError::Disconnected) => return Err(Quiet::Closed),
            Err(RecvTimeoutError::Timeout) if left.is_zero() => return Err(Quiet::TooLong),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}
