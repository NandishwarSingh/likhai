//! The model that answers the # commands, and the others there are.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use anyhow::Result;
use async_channel::Receiver;
use gpui_kit::*;
use likhai_commands::ask::{self, AskError, CancelFlag, Request, Servers};
use likhai_commands::keys::{InMemory, Keychain, Keys, Secret};
use likhai_commands::models::{self, Chosen, CostsMoney, Model, Price, Provider};

use crate::boss::{ModelServers, Programs};
use crate::state::{self, Settings};

/// The one it starts with: good enough at code and quick.
const FIRST: &str = "sonnet";

pub enum ModelsEvent {
    /// Something to say at the bottom of the window.
    Say(SharedString),
}

/// What a provider said about its models.
#[derive(Debug, Clone)]
pub enum Listing {
    Asking,
    Here(Vec<Model>),
    Failed(AskError),
}

/// What comes back while a question is being answered.
pub enum Piece {
    Text(String),
    /// The last one.
    End(Result<String, AskError>),
}

pub struct Models {
    state: PathBuf,
    servers: Servers,
    /// The addresses a local server may have. The one that answers is used.
    locals: Vec<String>,
    keys: Arc<dyn Keys + Send + Sync>,
    chosen: Chosen,
    openrouter: Listing,
    local: Listing,
    /// Whether there is a key for OpenRouter, once that is known.
    has_key: Option<bool>,
    asking: Vec<Task<()>>,
}

impl EventEmitter<ModelsEvent> for Models {}

impl Models {
    pub fn new(state: &Path, programs: &Programs) -> Self {
        let mut servers = Servers::default();
        if let Some(claude) = &programs.claude {
            servers.claude = claude.clone();
        }
        let mut locals = vec![Servers::OLLAMA.to_owned(), Servers::LM_STUDIO.to_owned()];
        let mut keys: Arc<dyn Keys + Send + Sync> = Arc::new(InMemory::default());
        match &programs.models {
            ModelServers::Nowhere => {
                servers.openrouter = String::new();
                locals.clear();
            }
            ModelServers::Real => keys = Arc::new(Keychain),
            ModelServers::At { openrouter, local } => {
                servers.openrouter.clone_from(openrouter);
                locals = vec![local.clone()];
            }
        }
        if let Some(first) = locals.first() {
            servers.local.clone_from(first);
        }
        let saved = Settings::load(state).model.and_then(|saved| read(&saved));
        Self {
            state: state.to_owned(),
            servers,
            locals,
            keys,
            chosen: saved.unwrap_or_else(first),
            openrouter: Listing::Asking,
            local: Listing::Asking,
            has_key: None,
            asking: Vec::new(),
        }
    }

    pub fn model(&self) -> &Model {
        self.chosen.model()
    }

    pub fn listing(&self, provider: Provider) -> Listing {
        match provider {
            Provider::Claude => Listing::Here(models::claude()),
            Provider::OpenRouter => self.openrouter.clone(),
            Provider::Local => self.local.clone(),
        }
    }

    pub fn has_key(&self) -> Option<bool> {
        self.has_key
    }

    /// Every model that is known by now: Claude's, then the ones on this Mac,
    /// then OpenRouter's with the free ones first.
    pub fn known(&self) -> Vec<Model> {
        let mut all = models::claude();
        if let Listing::Here(local) = &self.local {
            all.extend(local.iter().cloned());
        }
        if let Listing::Here(openrouter) = &self.openrouter {
            let mut openrouter = openrouter.clone();
            openrouter.sort_by_cached_key(|it| (!it.price.is_safe(), it.name.to_lowercase()));
            all.extend(openrouter);
        }
        all
    }

    /// Picks a model, unless it costs money: then the person has to say yes.
    pub fn choose(&mut self, model: Model, cx: &mut Context<Self>) -> Result<(), CostsMoney> {
        let chosen = models::choose(model)?;
        self.take(chosen, cx);
        Ok(())
    }

    /// The person said yes to the price.
    pub fn accept(&mut self, costs: CostsMoney, cx: &mut Context<Self>) {
        self.take(costs.accept(), cx);
    }

    fn take(&mut self, chosen: Chosen, cx: &mut Context<Self>) {
        self.chosen = chosen;
        let model = self.chosen.model();
        // A model that costs money is asked about again after a restart.
        let saved = model.price.is_safe().then(|| write(model));
        let result = Settings::update(&self.state, |all| all.model = saved);
        if let Err(error) = result {
            cx.emit(ModelsEvent::Say(
                format!("The model isn't remembered: {error}").into(),
            ));
        }
        cx.notify();
    }

    /// Asks everyone what they have.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.asking.clear();
        let (servers, keys) = (self.servers.clone(), self.keys.clone());
        let openrouter = work(move || {
            let key = keys.get(Provider::OpenRouter);
            let models = models::list(
                Provider::OpenRouter,
                &servers,
                &*keys,
                &CancelFlag::default(),
            );
            (matches!(key, Ok(Some(_))), models)
        });
        self.asking.push(cx.spawn(async move |this, cx| {
            let Ok((has_key, models)) = openrouter.recv().await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.has_key = Some(has_key);
                keep(&mut this.openrouter, models);
                cx.notify();
            })
            .ok();
        }));

        let (servers, keys, locals) =
            (self.servers.clone(), self.keys.clone(), self.locals.clone());
        let local = work(move || {
            let ask = |address: String| {
                let servers = Servers {
                    local: address.clone(),
                    ..servers.clone()
                };
                let models =
                    models::list(Provider::Local, &servers, &*keys, &CancelFlag::default());
                (address, models)
            };
            let nobody = AskError::LocalNotRunning {
                address: "this Mac".into(),
            };
            let mut answers = locals.into_iter().map(ask);
            let first = answers.next().unwrap_or((String::new(), Err(nobody)));
            match first {
                (_, Err(_)) => answers.find(|(_, models)| models.is_ok()).unwrap_or(first),
                first => first,
            }
        });
        self.asking.push(cx.spawn(async move |this, cx| {
            let Ok((address, models)) = local.recv().await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.servers.local = address;
                this.local = match models {
                    Ok(models) => Listing::Here(models),
                    Err(error) => Listing::Failed(error),
                };
                cx.notify();
            })
            .ok();
        }));
    }

    /// Keeps a key for OpenRouter, or removes it without one.
    pub fn set_key(&mut self, key: Option<Secret>, cx: &mut Context<Self>) -> Task<Result<()>> {
        let keys = self.keys.clone();
        let has_key = key.is_some();
        let done = work(move || match key {
            Some(key) => keys.set(Provider::OpenRouter, key),
            None => keys.remove(Provider::OpenRouter),
        });
        cx.spawn(async move |this, cx| {
            done.recv().await??;
            this.update(cx, |this, cx| {
                this.has_key = Some(has_key);
                cx.notify();
            })
        })
    }

    /// Asks a model. The question is over when the answer is dropped.
    pub fn ask(&self, mut request: Request, model: Model) -> Answering {
        request.servers = self.servers.clone();
        let (tell, pieces) = async_channel::unbounded();
        let cancel = CancelFlag::default();
        let (keys, stop) = (self.keys.clone(), cancel.clone());
        let failed = tell.clone();
        let started = thread::Builder::new().name("ask".into()).spawn(move || {
            let answer = ask::ask(request, &model, &*keys, stop, |text| {
                // Nobody listens any more once it's cancelled.
                let _ = tell.send_blocking(Piece::Text(text.to_owned()));
            });
            let _ = tell.send_blocking(Piece::End(answer.map(|answer| answer.text)));
        });
        if let Err(error) = started {
            let _ = failed.try_send(Piece::End(Err(AskError::ServerDown {
                provider: self.model().provider,
                said: error.to_string(),
            })));
        }
        Answering { pieces, cancel }
    }

    /// The model to offer after these failed. `last` is why the latest did.
    pub fn next_after(&self, failed: &[Model], last: &AskError) -> Option<Model> {
        let mut known = self.known();
        if self.has_key != Some(true) {
            known.retain(|model| model.provider != Provider::OpenRouter);
        }
        let mut failed = failed.to_vec();
        if last.blames_provider()
            && let Some(latest) = failed.pop()
        {
            let same = known.iter().filter(|it| it.provider == latest.provider);
            failed.extend(same.cloned());
            failed.push(latest);
        }
        models::next_after(&failed, &known).cloned()
    }
}

/// An answer on its way.
pub struct Answering {
    pub pieces: Receiver<Piece>,
    cancel: CancelFlag,
}

impl Drop for Answering {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A list that was there before is better than none.
fn keep(listing: &mut Listing, answer: Result<Vec<Model>, AskError>) {
    match (answer, &listing) {
        (Ok(models), _) => *listing = Listing::Here(models),
        (Err(_), Listing::Here(_)) => {}
        (Err(error), _) => *listing = Listing::Failed(error),
    }
}

/// Runs something that waits for the network or the Keychain on its own
/// thread, because the ones for the background are few.
fn work<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (done, result) = async_channel::bounded(1);
    // Without a thread the other end hears that nothing will come.
    let _ = thread::Builder::new().name("models".into()).spawn(move || {
        let _ = done.send_blocking(work());
    });
    result
}

fn first() -> Chosen {
    let all = models::claude().into_iter();
    let safe = all.filter_map(|model| Some((model.id == FIRST, models::choose(model).ok()?)));
    let mut safe: Vec<_> = safe.collect();
    safe.sort_by_key(|(first, _)| !first);
    safe.swap_remove(0).1
}

const NAMES: [(Provider, &str); 3] = [
    (Provider::Claude, "claude"),
    (Provider::OpenRouter, "openrouter"),
    (Provider::Local, "local"),
];

fn write(model: &Model) -> state::Model {
    let name = NAMES.iter().find(|(it, _)| *it == model.provider);
    state::Model {
        provider: name.map_or("", |(_, name)| *name).to_owned(),
        id: model.id.clone(),
        name: model.name.clone(),
    }
}

/// Only free ones are written down. If one costs money by now, OpenRouter
/// doesn't answer, because the question says that it has to be free.
fn read(saved: &state::Model) -> Option<Chosen> {
    let (provider, _) = NAMES.iter().find(|(_, name)| *name == saved.provider)?;
    let price = match provider {
        Provider::Claude => Price::Plan,
        Provider::OpenRouter | Provider::Local => Price::Free,
    };
    models::choose(Model {
        id: saved.id.clone(),
        name: saved.name.clone(),
        provider: *provider,
        price,
    })
    .ok()
}

#[cfg(test)]
mod tests {
    use super::{AskError, Listing, Model, Models, Price, Programs, Provider, first};

    fn free(id: &str, provider: Provider) -> Model {
        Model {
            id: id.into(),
            name: id.into(),
            provider,
            price: Price::Free,
        }
    }

    fn models() -> Models {
        let state = tempfile::tempdir().unwrap();
        let mut models = Models::new(state.path(), &Programs::default());
        let paid = Price::Paid {
            input: 1.,
            output: 2.,
            extras: false,
        };
        models.openrouter = Listing::Here(vec![
            Model {
                price: paid,
                ..free("a-paid", Provider::OpenRouter)
            },
            free("z-free", Provider::OpenRouter),
        ]);
        models.local = Listing::Here(vec![free("here", Provider::Local)]);
        models
    }

    #[test]
    fn starts_with_a_model_of_the_plan() {
        assert_eq!(first().model().id, "sonnet");
    }

    #[test]
    fn free_ones_come_before_those_that_cost_money() {
        let known = models().known();
        let ids: Vec<_> = known.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["opus", "sonnet", "haiku", "here", "z-free", "a-paid"]);
    }

    #[test]
    fn what_is_offered_next_can_be_used_and_is_free() {
        let mut models = models();
        let sonnet = first().model().clone();
        let next = |models: &Models, failed: &[Model], error: &AskError| {
            models.next_after(failed, error).map(|model| model.id)
        };
        let failed = [sonnet];
        // One model has a problem.
        assert_eq!(
            next(&models, &failed, &AskError::CutOff).as_deref(),
            Some("haiku")
        );
        // All of Claude has.
        let out = AskError::ClaudeNotLoggedIn;
        assert_eq!(next(&models, &failed, &out).as_deref(), Some("here"));
        let failed = [failed[0].clone(), free("here", Provider::Local)];
        let gone = AskError::LocalNotRunning { address: "".into() };
        // Without a key OpenRouter is no help, so it's back to Claude.
        assert_eq!(next(&models, &failed, &gone).as_deref(), Some("opus"));
        models.has_key = Some(true);
        assert_eq!(next(&models, &failed, &gone).as_deref(), Some("z-free"));
    }
}
