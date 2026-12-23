//! What can go wrong with a question, in words for the person who asked it.

use std::{fmt, time::Duration};

use crate::models::Provider;

/// The longest message from a server that is passed on.
const MAX_SAID: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskError {
    Cancelled,
    NoKey(Provider),
    /// The Keychain wouldn't give us the key, and why.
    Keychain(String),
    KeyRefused(Provider),
    OutOfCredits(Provider),
    RateLimited {
        provider: Provider,
        /// How long to wait, when the server says.
        retry_after: Option<Duration>,
    },
    /// The provider doesn't have this model, or not any more.
    ModelGone {
        model: String,
    },
    /// It's reachable but not working. `said` is its own explanation, or empty.
    ServerDown {
        provider: Provider,
        said: String,
    },
    NoNetwork,
    LocalNotRunning {
        address: String,
    },
    ClaudeNotInstalled,
    ClaudeNotLoggedIn,
    /// The answer stopped before its end, so it can't be trusted.
    CutOff,
    /// It understood the question and won't answer it.
    Refused {
        provider: Provider,
        said: String,
    },
}

impl AskError {
    /// Whether the provider's other models would fail the same way, so that the
    /// next one offered should come from somewhere else.
    pub fn blames_provider(&self) -> bool {
        match self {
            Self::NoKey(_)
            | Self::Keychain(_)
            | Self::KeyRefused(_)
            | Self::OutOfCredits(_)
            | Self::NoNetwork
            | Self::LocalNotRunning { .. }
            | Self::ClaudeNotInstalled
            | Self::ClaudeNotLoggedIn => true,
            Self::Cancelled
            | Self::RateLimited { .. }
            | Self::ModelGone { .. }
            | Self::ServerDown { .. }
            | Self::CutOff
            | Self::Refused { .. } => false,
        }
    }
}

fn name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude",
        Provider::OpenRouter => "OpenRouter",
        Provider::Local => "The local server",
    }
}

impl fmt::Display for AskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Stopped."),
            Self::NoKey(p) => write!(f, "There is no key for {} yet.", name(*p)),
            Self::Keychain(why) => write!(f, "The Keychain didn't give out the key: {why}."),
            Self::KeyRefused(p) => write!(f, "{} didn't accept the key.", name(*p)),
            Self::OutOfCredits(p) => write!(f, "Your {} credits are used up.", owner(*p)),
            Self::RateLimited {
                provider,
                retry_after,
            } => {
                write!(f, "{} has had too many questions for now.", name(*provider))?;
                match retry_after {
                    Some(wait) => write!(f, " Try again in {}.", in_words(*wait)),
                    None => f.write_str(" Try again later."),
                }
            }
            Self::ModelGone { model } => write!(f, "The model {model} isn't available."),
            Self::ServerDown { provider, said } => {
                write!(f, "{} isn't working right now.", name(*provider))?;
                explain(f, said)
            }
            Self::NoNetwork => {
                f.write_str("There is no connection. Check that you're on the internet.")
            }
            Self::LocalNotRunning { address } => write!(
                f,
                "No local server is running at {address}. Start Ollama or LM Studio first."
            ),
            Self::ClaudeNotInstalled => f.write_str("Claude Code isn't installed."),
            Self::ClaudeNotLoggedIn => {
                f.write_str("Claude Code isn't logged in. Run claude in a terminal to log in.")
            }
            Self::CutOff => f.write_str("The answer was cut off before its end."),
            Self::Refused { provider, said } => {
                write!(f, "{} didn't answer this question.", name(*provider))?;
                explain(f, said)
            }
        }
    }
}

impl std::error::Error for AskError {}

fn owner(provider: Provider) -> &'static str {
    match provider {
        Provider::Local => "local server's",
        other => name(other),
    }
}

fn explain(f: &mut fmt::Formatter<'_>, said: &str) -> fmt::Result {
    if said.is_empty() {
        return Ok(());
    }
    write!(f, " {said}")
}

fn in_words(wait: Duration) -> String {
    let seconds = wait.as_secs().max(1);
    let (count, unit) = match seconds {
        ..=90 => (seconds, "second"),
        91..=5400 => (seconds.div_ceil(60), "minute"),
        5401..=172_800 => (seconds.div_ceil(3600), "hour"),
        _ => (seconds.div_ceil(86400), "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

/// Makes a message from outside fit to show: one line, not too long, and
/// nothing in it that a terminal would act on.
pub(super) fn tidy(said: &str) -> String {
    let words: Vec<_> = said
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    let said = words.join(" ");
    match said.char_indices().nth(MAX_SAID) {
        Some((end, _)) => format!("{}…", &said[..end]),
        None => said,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_is_a_sentence() {
        let provider = Provider::OpenRouter;
        for error in [
            AskError::Cancelled,
            AskError::NoKey(provider),
            AskError::Keychain("it is locked".into()),
            AskError::KeyRefused(provider),
            AskError::OutOfCredits(provider),
            AskError::RateLimited {
                provider,
                retry_after: None,
            },
            AskError::ModelGone { model: "m".into() },
            AskError::ServerDown {
                provider,
                said: String::new(),
            },
            AskError::NoNetwork,
            AskError::LocalNotRunning {
                address: "http://localhost:1".into(),
            },
            AskError::ClaudeNotInstalled,
            AskError::ClaudeNotLoggedIn,
            AskError::CutOff,
            AskError::Refused {
                provider,
                said: String::new(),
            },
        ] {
            let said = error.to_string();
            assert!(said.ends_with('.'), "{said}");
            assert!(said.starts_with(char::is_uppercase), "{said}");
            for code in ["401", "402", "404", "429", "500"] {
                assert!(!said.contains(code), "{said}");
            }
        }
    }

    #[test]
    fn a_wait_is_said_in_words() {
        for (seconds, words) in [
            (0, "1 second"),
            (20, "20 seconds"),
            (120, "2 minutes"),
            (7200, "2 hours"),
            (200_000, "3 days"),
        ] {
            assert_eq!(in_words(Duration::from_secs(seconds)), words);
        }
    }

    #[test]
    fn a_message_from_outside_is_made_safe_to_show() {
        assert_eq!(tidy("a\u{1b}[2J\n\n b\t"), "a [2J b");
        assert_eq!(tidy(&"é".repeat(400)).chars().count(), MAX_SAID + 1);
    }
}
