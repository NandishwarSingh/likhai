//! How long a real language server takes to answer while someone types.
//!
//!     cargo run --release -p likhai-lsp --example latency -- PROJECT FILE LINE TEXT [ROUNDS]
//!
//! Types TEXT on a new line under LINE, one letter after the other, and asks
//! for completions after each like the editor does. Nothing is written to the
//! file: only the server sees the text.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use anyhow::{Context as _, Result, bail};
use likhai_lsp::completion::{self, Completion};
use likhai_lsp::edits::Lines;
use likhai_lsp::{Event, Manager, ManagerEvent, path_to_uri, search_path};
use lsp_types::{
    CompletionParams, PartialResultParams, TextDocumentIdentifier, TextDocumentPositionParams,
    WorkDoneProgressParams,
};

/// A server that has said nothing for this long is done with loading.
const QUIET: Duration = Duration::from_secs(3);
/// The time between two keys of someone who types fast.
const BETWEEN_KEYS: Duration = Duration::from_millis(60);
const FOREVER: Duration = Duration::from_secs(180);

fn main() -> Result<()> {
    let arguments: Vec<_> = env::args().skip(1).collect();
    let [root, file, line, typed, rounds @ ..] = &arguments[..] else {
        bail!("usage: latency PROJECT FILE LINE TEXT [ROUNDS]");
    };
    let root = fs::canonicalize(root).context("the project")?;
    let path: PathBuf = root.join(file);
    let before = fs::read_to_string(&path).context("the file")?;
    let line: usize = line.parse().context("the line")?;
    let rounds: usize = rounds.first().map_or(Ok(20), |rounds| rounds.parse())?;
    let at = before
        .split_inclusive('\n')
        .take(line)
        .map(str::len)
        .sum::<usize>();

    let (sender, events) = mpsc::channel();
    let manager = Manager::with_search(vec![root], search_path, move |event| {
        _ = sender.send(event);
    });
    let started = Instant::now();
    manager.open(&path, before.clone());
    loop {
        match events.recv_timeout(FOREVER).context("the server")? {
            ManagerEvent::Server {
                event: Event::Ready(_),
                ..
            } => break,
            ManagerEvent::Missing {
                program, install, ..
            } => bail!("{program} isn't installed: {install}"),
            ManagerEvent::GaveUp { .. } => bail!("the server doesn't start"),
            _ => {}
        }
    }
    println!("answers after {:.1} s", started.elapsed().as_secs_f32());
    let mut last = Instant::now();
    while started.elapsed() < FOREVER && events.recv_timeout(QUIET).is_ok() {
        last = Instant::now();
    }
    println!("loaded after {:.1} s", (last - started).as_secs_f32());

    let client = manager.client(&path).context("the server is gone")?;
    let ask = |text: &str, cursor: usize| -> Result<(Duration, usize)> {
        let position = Lines::new(text, client.encoding()).position(cursor);
        let params = CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: path_to_uri(&path)?,
                },
                position,
            },
            context: None,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let (sender, answer) = mpsc::channel();
        let asked = Instant::now();
        // The whole way: the server reads the text, answers, and the list is read.
        manager.change(&path, text.to_owned());
        client.request::<Completion>(params, move |answer| {
            let count =
                answer.map(|answer| answer.map_or(0, |all| completion::items(all).items.len()));
            _ = sender.send((asked.elapsed(), count));
        });
        let (time, count) = answer.recv().context("no answer")?;
        Ok((time, count?))
    };

    let mut times = Vec::new();
    let mut counts = Vec::new();
    for round in 0..=rounds {
        for (end, letter) in typed.char_indices() {
            let written = &typed[..end + letter.len_utf8()];
            let mut text = before.clone();
            text.insert_str(at, &format!("{written}\n"));
            let (time, count) = ask(&text, at + written.len())?;
            if round == 0 {
                // The first ones find nothing prepared.
                println!(
                    "{written:>24}  {count:>6} items  {:>7.1} ms",
                    milliseconds(time)
                );
            } else {
                times.push(time);
                counts.push(count);
            }
            thread::sleep(BETWEEN_KEYS);
        }
    }
    times.sort();
    let share = |part: usize| milliseconds(times[(times.len() - 1) * part / 100]);
    println!(
        "{} answers, up to {} items: median {:.1} ms, p95 {:.1} ms, worst {:.1} ms",
        times.len(),
        counts.iter().max().unwrap_or(&0),
        share(50),
        share(95),
        share(100),
    );
    manager.quit(Duration::from_secs(2));
    Ok(())
}

fn milliseconds(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.
}
