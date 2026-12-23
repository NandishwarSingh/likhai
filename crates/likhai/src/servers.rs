//! The language servers of one window, and what they say about its files.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::{Context, EventEmitter, SharedString, Task};
use likhai_lsp::show::{self, Problem, Severity};
use likhai_lsp::{Condition, Event, Language, Level, Manager, ManagerEvent, uri_to_path};

use crate::boss::Programs;

/// How often to look whether a server is installed by now, and how many times.
const LOOK_EVERY: Duration = Duration::from_secs(1);
const LOOKS: usize = 600;

pub enum ServersEvent {
    /// The errors in this file aren't what they were.
    Problems(PathBuf),
    /// A language has no server yet. Comes once.
    Missing(Language, Missing),
    /// Something is wrong that the person should know of.
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Missing {
    pub program: &'static str,
    /// The command that installs it.
    pub install: &'static str,
}

/// How things are for the file in front, when that's worth a word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// It's starting, or reading the project.
    Working(SharedString),
    Missing(Language, Missing),
    Failed(SharedString),
}

struct Found {
    language: Language,
    root: PathBuf,
    problems: Rc<[Problem]>,
}

/// Something a server takes its time for.
struct Work {
    language: Language,
    title: String,
    detail: String,
}

pub struct Servers {
    manager: Rc<Manager>,
    /// By file, also the ones that aren't open.
    found: BTreeMap<PathBuf, Found>,
    work: Vec<Work>,
    missing: HashMap<Language, Missing>,
    failed: HashMap<Language, SharedString>,
    /// Errors that were already shown.
    told: HashSet<String>,
    programs: Programs,
    expecting: Option<Task<()>>,
}

impl EventEmitter<ServersEvent> for Servers {}

impl Servers {
    pub fn new(root: PathBuf, programs: &Programs, cx: &mut Context<Self>) -> Self {
        let (heard, events) = async_channel::unbounded();
        let search = programs.clone();
        let manager = Manager::with_search(
            vec![root],
            move |name| search.language_server(name),
            move |event| {
                // Fails once the window is gone.
                let _ = heard.try_send(event);
            },
        );
        cx.spawn(async move |this, cx| {
            while let Ok(first) = events.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = events.try_recv() {
                    batch.push(more);
                }
                let heard = this.update(cx, |this, cx| {
                    for event in batch {
                        this.hear(event, cx);
                    }
                    cx.notify();
                });
                if heard.is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            manager: Rc::new(manager),
            found: BTreeMap::new(),
            work: Vec::new(),
            missing: HashMap::new(),
            failed: HashMap::new(),
            told: HashSet::new(),
            programs: programs.clone(),
            expecting: None,
        }
    }

    pub fn manager(&self) -> &Rc<Manager> {
        &self.manager
    }

    /// What is wrong in a file, from top to bottom.
    pub fn problems(&self, path: &Path) -> Rc<[Problem]> {
        let found = self.found.get(path);
        found.map_or_else(|| Rc::from([]), |found| found.problems.clone())
    }

    /// Every file with something in it to look at.
    pub fn all(&self) -> impl Iterator<Item = (&Path, &[Problem])> {
        self.found
            .iter()
            .map(|(path, found)| (path.as_path(), &*found.problems))
    }

    /// The errors and warnings in all files.
    pub fn count(&self) -> (usize, usize) {
        let all = self.all().flat_map(|(_, problems)| problems);
        all.fold((0, 0), |(errors, warnings), problem| {
            match problem.severity {
                Severity::Error => (errors + 1, warnings),
                Severity::Warning => (errors, warnings + 1),
                _ => (errors, warnings),
            }
        })
    }

    pub fn status(&self, path: &Path) -> Option<Status> {
        let language = Language::from_path(path)?;
        let condition = self.manager.condition(path)?;
        let work = self.work.iter().rfind(|work| work.language == language);
        match condition {
            Condition::Missing => {
                let missing = *self.missing.get(&language)?;
                Some(Status::Missing(language, missing))
            }
            Condition::GaveUp => self.failed.get(&language).cloned().map(Status::Failed),
            Condition::Starting if work.is_none() => {
                let text = format!("{} is starting", name(language));
                Some(Status::Working(text.into()))
            }
            _ => work.map(|work| Status::Working(work.text().into())),
        }
    }

    /// The command that installs a server is running. Starts the server as
    /// soon as it's there.
    pub fn expect(&mut self, missing: Missing, cx: &mut Context<Self>) {
        let programs = self.programs.clone();
        self.expecting = Some(cx.spawn(async move |this, cx| {
            for _ in 0..LOOKS {
                cx.background_executor().timer(LOOK_EVERY).await;
                if programs.language_server(missing.program).is_some() {
                    this.update(cx, |this, cx| {
                        this.manager.retry();
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            }
        }));
    }

    fn hear(&mut self, event: ManagerEvent, cx: &mut Context<Self>) {
        match event {
            ManagerEvent::Server {
                language,
                root,
                event,
            } => self.hear_server(language, root, event, cx),
            ManagerEvent::Missing {
                language,
                program,
                install,
            } => {
                let missing = Missing { program, install };
                self.missing.insert(language, missing);
                cx.emit(ServersEvent::Missing(language, missing));
            }
            ManagerEvent::GaveUp {
                language, reason, ..
            } => {
                let text = format!("{}'s language server stopped: {reason}", name(language));
                self.failed.insert(language, text.clone().into());
                self.tell(text, cx);
            }
        }
    }

    fn hear_server(
        &mut self,
        language: Language,
        root: PathBuf,
        event: Event,
        cx: &mut Context<Self>,
    ) {
        match event {
            Event::Ready(_) => {
                self.failed.remove(&language);
            }
            Event::Diagnostics(sent) => {
                let Some(path) = uri_to_path(&sent.uri) else {
                    return;
                };
                let problems = show::diagnostics(&sent.diagnostics);
                if problems.is_empty() {
                    self.found.remove(&path);
                } else {
                    let found = Found {
                        language,
                        root,
                        problems: problems.into(),
                    };
                    self.found.insert(path.clone(), found);
                }
                cx.emit(ServersEvent::Problems(path));
            }
            Event::Progress {
                title,
                message,
                percentage,
                done,
            } => {
                self.work
                    .retain(|work| work.language != language || work.title != title);
                if !done {
                    let percentage = percentage.map(|percentage| format!("{percentage}%"));
                    let detail = percentage.or(message).unwrap_or_default();
                    self.work.push(Work {
                        language,
                        title,
                        detail,
                    });
                }
            }
            Event::Message {
                level: Level::Error,
                text,
            } => self.tell(text, cx),
            Event::Message { .. } => {}
            Event::Stopped { .. } => {
                self.work.retain(|work| work.language != language);
                let gone: Vec<_> = self
                    .found
                    .iter()
                    .filter(|(_, found)| found.language == language && found.root == root)
                    .map(|(path, _)| path.clone())
                    .collect();
                for path in gone {
                    self.found.remove(&path);
                    cx.emit(ServersEvent::Problems(path));
                }
            }
        }
    }

    /// Says something once, however often a server repeats it.
    fn tell(&mut self, text: String, cx: &mut Context<Self>) {
        if self.told.insert(text.clone()) {
            cx.emit(ServersEvent::Failed(text));
        }
    }
}

impl Work {
    fn text(&self) -> String {
        const MOST: usize = 48;
        let mut text = [self.title.trim(), self.detail.trim()].join(" ");
        if text.chars().count() > MOST {
            text = text.chars().take(MOST - 1).collect();
            text.push('\u{2026}');
        }
        text.trim_end().to_owned()
    }
}

pub fn name(language: Language) -> &'static str {
    match language {
        Language::TypeScript => "TypeScript",
        Language::Html => "HTML",
        Language::Css => "CSS",
        Language::Rust => "Rust",
        Language::Python => "Python",
        Language::Java => "Java",
    }
}

#[cfg(test)]
mod tests {
    use super::{Language, Work};

    #[test]
    fn work_fits_the_bottom_line() {
        let work = |title: &str, detail: &str| {
            let work = Work {
                language: Language::Rust,
                title: title.into(),
                detail: detail.into(),
            };
            work.text()
        };
        assert_eq!(work("Indexing", "45%"), "Indexing 45%");
        assert_eq!(work("cargo check", ""), "cargo check");
        assert_eq!(work("Loading", &"é".repeat(99)).chars().count(), 48);
    }
}
