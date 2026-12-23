//! One HTTP request, given back piece by piece.

use std::{
    io::{self, Read as _},
    ops::Deref,
    sync::mpsc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use ureq::{
    Agent, SendBody, Timeout,
    http::{HeaderMap, HeaderValue, header},
};

use super::{AskError, CONNECT, CancelFlag, Quiet, error::tidy, wait};
use crate::{keys::Secret, models::Provider};

/// The most of an error page that is read.
const MAX_ERROR: usize = 64 * 1024;

pub struct Call<'a> {
    pub provider: Provider,
    pub server: &'a str,
    pub path: &'a str,
    /// Posted when there is one.
    pub body: Option<Value>,
    pub key: Option<&'a Secret>,
    pub model: &'a str,
    pub silence: Duration,
}

/// What the thread at the socket tells the one that asked.
enum Heard {
    Head(Head),
    Bytes(Vec<u8>),
    Failed(ureq::Error),
}

struct Head {
    status: u16,
    retry_after: Option<Duration>,
}

/// Closes the connection when it's dropped, even while the other thread is
/// reading from it. Otherwise the model would go on writing for nobody.
struct Connection(Agent);

impl Deref for Connection {
    type Target = Agent;

    fn deref(&self) -> &Agent {
        &self.0
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.clone().shutdown();
    }
}

impl Call<'_> {
    /// Gives the bytes of a good answer to `on_bytes`. True when that said it
    /// has enough, false when the server was done first.
    pub fn send(
        &self,
        cancel: &CancelFlag,
        on_bytes: &mut dyn FnMut(&[u8]) -> Result<bool, AskError>,
    ) -> Result<bool, AskError> {
        let connection = Connection(self.agent());
        let heard = self.start(&connection)?;
        let mut head: Option<Head> = None;
        let mut refusal = Vec::new();
        loop {
            match (wait(&heard, self.silence, cancel), &head) {
                (Ok(Heard::Head(new)), _) => head = Some(new),
                (Ok(Heard::Bytes(bytes)), Some(Head { status: 200, .. })) => {
                    if on_bytes(&bytes)? {
                        return Ok(true);
                    }
                }
                (Ok(Heard::Bytes(bytes)), _) if refusal.len() < MAX_ERROR => {
                    refusal.extend(bytes);
                }
                (Err(Quiet::Cancelled), _) => return Err(AskError::Cancelled),
                (Err(Quiet::Closed), Some(Head { status: 200, .. })) => return Ok(false),
                (Ok(Heard::Failed(_)) | Err(Quiet::TooLong), Some(Head { status: 200, .. })) => {
                    return Err(AskError::CutOff);
                }
                // An error page doesn't have to be complete to be understood.
                (_, Some(head)) => {
                    return Err(self.refused(head.status, head.retry_after, &refusal));
                }
                (Ok(Heard::Failed(error)), None) => return Err(self.unreachable(&error)),
                (Ok(Heard::Bytes(_)) | Err(Quiet::Closed), None) => {
                    return Err(self.down(""));
                }
                (Err(Quiet::TooLong), None) => return Err(self.down("It didn't answer in time.")),
            }
        }
    }

    fn agent(&self) -> Agent {
        let mut config = Agent::config_builder()
            .user_agent("likhai")
            .http_status_as_error(false)
            // A key and someone's code only go where they were sent.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_resolve(Some(CONNECT))
            .timeout_connect(Some(CONNECT));
        if self.provider == Provider::Local || self.server.starts_with("http://") {
            // Meant for this Mac. A proxy from the environment would take the
            // code off it.
            config = config.proxy(None);
        }
        config.build().into()
    }

    fn start(&self, agent: &Agent) -> Result<mpsc::Receiver<Heard>, AskError> {
        let address = format!("{}{}", self.server.trim_end_matches('/'), self.path);
        let mut headers = HeaderMap::new();
        if let Some(key) = self.key {
            // A key that doesn't fit in a header can't be a real one.
            let mut value = HeaderValue::from_str(&format!("Bearer {}", key.expose()))
                .map_err(|_| AskError::KeyRefused(self.provider))?;
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
        }
        let body = self.body.as_ref().map(Value::to_string);
        let agent = agent.clone();
        let (tell, heard) = mpsc::channel();
        thread::Builder::new()
            .name("ask-http".into())
            .spawn(move || {
                if let Err(error) = exchange(&agent, &address, headers, body, &tell) {
                    let _ = tell.send(Heard::Failed(error));
                }
            })
            .map_err(|_| self.down(""))?;
        Ok(heard)
    }

    fn down(&self, said: &str) -> AskError {
        AskError::ServerDown {
            provider: self.provider,
            said: said.into(),
        }
    }

    /// Why there was no answer at all.
    fn unreachable(&self, error: &ureq::Error) -> AskError {
        use io::ErrorKind as Kind;
        let not_found = matches!(
            error,
            ureq::Error::HostNotFound | ureq::Error::Timeout(Timeout::Resolve)
        );
        let kind = match error {
            ureq::Error::Io(error) => Some(error.kind()),
            _ => None,
        };
        if self.provider == Provider::Local {
            let nobody_there = not_found
                || kind == Some(Kind::ConnectionRefused)
                || matches!(
                    error,
                    ureq::Error::ConnectionFailed | ureq::Error::Timeout(Timeout::Connect)
                );
            if nobody_there {
                return AskError::LocalNotRunning {
                    address: self.server.into(),
                };
            }
        }
        let cut_off_here = matches!(
            kind,
            Some(Kind::NetworkUnreachable | Kind::HostUnreachable | Kind::NetworkDown)
        );
        if not_found || cut_off_here {
            return AskError::NoNetwork;
        }
        self.down("")
    }

    /// What a status other than 200 means. Also used for errors that arrive in
    /// the middle of an answer, which carry the same numbers.
    pub fn refused(&self, status: u16, retry_after: Option<Duration>, body: &[u8]) -> AskError {
        let body = String::from_utf8_lossy(body);
        let json = serde_json::from_str::<Value>(&body).unwrap_or_default();
        self.refused_with(status, retry_after, &message(&json))
    }

    pub fn refused_with(&self, status: u16, retry_after: Option<Duration>, said: &str) -> AskError {
        let provider = self.provider;
        let said = tidy(&self.key.map_or_else(|| said.into(), |key| key.scrub(said)));
        let gone = AskError::ModelGone {
            model: self.model.into(),
        };
        match status {
            400 if said.contains("not a valid model") => gone,
            401 => AskError::KeyRefused(provider),
            // With a time to wait it's a limit on spending per minute.
            402 if retry_after.is_none() => AskError::OutOfCredits(provider),
            402 | 429 => AskError::RateLimited {
                provider,
                retry_after,
            },
            404 => gone,
            408 | 500.. => AskError::ServerDown { provider, said },
            _ => AskError::Refused { provider, said },
        }
    }
}

/// Finds the explanation in an error, wherever this server puts it.
pub fn message(json: &Value) -> String {
    ["/error/message", "/error", "/message"]
        .iter()
        .find_map(|at| json.pointer(at)?.as_str())
        .unwrap_or_default()
        .to_owned()
}

fn exchange(
    agent: &Agent,
    address: &str,
    headers: HeaderMap,
    body: Option<String>,
    tell: &mpsc::Sender<Heard>,
) -> Result<(), ureq::Error> {
    let mut request = ureq::http::Request::builder().uri(address);
    if let Some(all) = request.headers_mut() {
        all.extend(headers);
    }
    let response = match body {
        Some(body) => {
            let request = request
                .method("POST")
                .header(header::CONTENT_TYPE, "application/json");
            agent.run(request.body(body)?)?
        }
        None => agent.run(request.body(SendBody::none())?)?,
    };
    let head = Head {
        status: response.status().as_u16(),
        retry_after: retry_after(response.headers()),
    };
    if tell.send(Heard::Head(head)).is_err() {
        return Ok(());
    }
    let mut body = response.into_body().into_reader();
    let mut chunk = [0; 8192];
    loop {
        match body.read(&mut chunk)? {
            0 => return Ok(()),
            n if tell.send(Heard::Bytes(chunk[..n].to_vec())).is_err() => return Ok(()),
            _ => {}
        }
    }
}

/// Retry-After counts seconds. X-RateLimit-Reset is OpenRouter's, a time in
/// milliseconds.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let number = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse().ok();
    number("retry-after")
        .map(Duration::from_secs)
        .or_else(|| until(Duration::from_millis(number("x-ratelimit-reset")?)))
}

/// From now until a time given as its distance from 1970.
pub fn until(time: Duration) -> Option<Duration> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    time.checked_sub(now)
}
