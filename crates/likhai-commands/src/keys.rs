//! Where the API keys are kept.

use std::{
    collections::HashMap,
    fmt,
    sync::{Mutex, PoisonError},
};

use anyhow::{Context as _, Result};
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};

use crate::models::Provider;

const SERVICE: &str = "likhai";
/// The Keychain's way of saying there is no such entry.
const NOT_FOUND: i32 = -25300;

/// An API key. It has no Display and its Debug is blank, so it can't end up in
/// a log by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Spaces and line ends around it are dropped: they come along when a key is pasted.
    pub fn new(value: &str) -> Self {
        Self(value.trim().to_owned())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The text without this key in it. Servers sometimes repeat the key they refuse.
    pub(crate) fn scrub(&self, text: &str) -> String {
        if self.0.is_empty() {
            return text.to_owned();
        }
        text.replace(&self.0, "[key]")
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret")
    }
}

pub trait Keys {
    /// `None` when there is no key for this provider.
    fn get(&self, provider: Provider) -> Result<Option<Secret>>;
    fn set(&self, provider: Provider, key: Secret) -> Result<()>;
    /// Fine to call when there is no key.
    fn remove(&self, provider: Provider) -> Result<()>;
}

/// The Mac's Keychain. The first read may wait for the user to allow it.
#[derive(Debug, Default, Clone, Copy)]
pub struct Keychain;

fn account(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::OpenRouter => "openrouter",
        Provider::Local => "local",
    }
}

impl Keys for Keychain {
    fn get(&self, provider: Provider) -> Result<Option<Secret>> {
        match get_generic_password(SERVICE, account(provider)) {
            // The error of a failed conversion would carry the bytes, so it's dropped.
            Ok(bytes) => match std::str::from_utf8(&bytes) {
                Ok(text) => Ok(Some(Secret::new(text))),
                Err(_) => anyhow::bail!("the key in the Keychain isn't text"),
            },
            Err(error) if error.code() == NOT_FOUND => Ok(None),
            Err(error) => Err(error).context("couldn't read the key from the Keychain"),
        }
    }

    fn set(&self, provider: Provider, key: Secret) -> Result<()> {
        set_generic_password(SERVICE, account(provider), key.expose().as_bytes())
            .context("couldn't save the key in the Keychain")
    }

    fn remove(&self, provider: Provider) -> Result<()> {
        match delete_generic_password(SERVICE, account(provider)) {
            Err(error) if error.code() != NOT_FOUND => {
                Err(error).context("couldn't remove the key from the Keychain")
            }
            _ => Ok(()),
        }
    }
}

/// Forgets everything when it's dropped. For tests.
#[derive(Debug, Default)]
pub struct InMemory(Mutex<HashMap<Provider, Secret>>);

impl InMemory {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<Provider, Secret>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Keys for InMemory {
    fn get(&self, provider: Provider) -> Result<Option<Secret>> {
        Ok(self.map().get(&provider).cloned())
    }

    fn set(&self, provider: Provider, key: Secret) -> Result<()> {
        self.map().insert(provider, key);
        Ok(())
    }

    fn remove(&self, provider: Provider) -> Result<()> {
        self.map().remove(&provider);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_nothing_of_the_key() {
        let keys = InMemory::default();
        keys.set(Provider::OpenRouter, Secret::new("sk-or-1234"))
            .unwrap();
        let shown = format!("{keys:?} {:#?}", keys.get(Provider::OpenRouter).unwrap());
        assert!(shown.contains("Secret"), "{shown}");
        assert!(!shown.contains("sk-") && !shown.contains("1234"), "{shown}");
    }

    #[test]
    fn a_key_can_be_set_and_removed() {
        let keys = InMemory::default();
        assert_eq!(keys.get(Provider::OpenRouter).unwrap(), None);
        keys.set(Provider::OpenRouter, Secret::new(" sk-1\n"))
            .unwrap();
        let key = keys.get(Provider::OpenRouter).unwrap().unwrap();
        assert_eq!(key.expose(), "sk-1");
        assert_eq!(keys.get(Provider::Local).unwrap(), None);
        keys.remove(Provider::OpenRouter).unwrap();
        keys.remove(Provider::OpenRouter).unwrap();
        assert_eq!(keys.get(Provider::OpenRouter).unwrap(), None);
    }

    #[test]
    fn scrubbing_takes_every_copy_out() {
        assert_eq!(Secret::new("sk-1").scrub("sk-1, sk-1."), "[key], [key].");
        assert_eq!(Secret::new("").scrub("abc"), "abc");
    }
}
