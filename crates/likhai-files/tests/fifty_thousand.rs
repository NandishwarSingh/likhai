//! Find and search in a folder of 50,000 files. The times only count in release:
//! `cargo test --release -p likhai-files --test fifty_thousand -- --ignored --nocapture`

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use likhai_files::find::Index;
use likhai_files::search::{MAX_HITS, Query, search};

const FOLDERS: usize = 500;
const FILES: usize = 100;
const WORDS: [&str; 8] = [
    "user", "Editor", "save", "tree", "watch", "Panel", "layout", "chat",
];

/// 500 folders with 100 files each. Every file has 10 lines, and one in 100 has a needle.
fn make_project(root: &Path) {
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                loop {
                    let folder = next.fetch_add(1, Ordering::Relaxed);
                    if folder >= FOLDERS {
                        return;
                    }
                    make_folder(root, folder);
                }
            });
        }
    });
}

fn make_folder(root: &Path, folder: usize) {
    let word = |number: usize| WORDS[number % WORDS.len()];
    let path = root.join(format!(
        "crates/{}-{}/src/{}{folder}",
        word(folder),
        word(folder / 8),
        word(folder / 64)
    ));
    fs::create_dir_all(&path).unwrap();
    for file in 0..FILES {
        let mut text = String::new();
        for line in 0..10 {
            text += &format!("    let {}{line} = {folder} + {file};\n", word(file + line));
        }
        if file == 50 {
            text += "// a needle in the haystack\n";
        }
        let name = format!("{}_{}{file}.rs", word(file), word(file / 8));
        fs::write(path.join(name), text).unwrap();
    }
}

fn check_time(what: &str, took: Duration, limit: Duration) {
    println!("{what}: {took:.1?}");
    if !cfg!(debug_assertions) {
        assert!(took < limit, "{what} took {took:?}");
    }
}

#[test]
#[ignore = "takes 9 seconds, mostly for making and removing the files"]
fn finds_and_searches_in_50_000_files() {
    let folder = tempfile::tempdir().unwrap();
    let started = Instant::now();
    make_project(folder.path());
    println!("making the files: {:.1?}", started.elapsed());

    let started = Instant::now();
    let mut index = Index::new(folder.path()).unwrap();
    println!("building the index: {:.1?}", started.elapsed());
    assert_eq!(index.len(), FOLDERS * FILES);

    // From matching everything to matching nothing.
    let queries = [
        "",
        "e",
        "rs",
        "crates",
        "save",
        "editor",
        "Panel",
        "usersave12",
        "src/tree layout",
        "crates/save-tree/src/user",
        "nothing at all",
    ];
    for query in queries {
        let started = Instant::now();
        let matches = index.query(query, 100);
        let took = started.elapsed();
        assert_eq!(matches.is_empty(), query == "nothing at all", "{query}");
        check_time(&format!("find {query:?}"), took, Duration::from_millis(30));
    }

    let new = index.root().join("crates/new.rs");
    fs::write(&new, "").unwrap();
    let started = Instant::now();
    index.update(&[new]);
    check_time(
        "one changed file",
        started.elapsed(),
        Duration::from_millis(30),
    );
    assert_eq!(index.len(), FOLDERS * FILES + 1);

    let queries = [
        ("needle", false, FOLDERS),
        (r"needle\s\w+", true, FOLDERS),
        ("let", false, MAX_HITS),
        ("not in there", false, 0),
    ];
    for (text, regex, expected) in queries {
        let query = Query {
            text: text.into(),
            regex,
            ..Query::default()
        };
        let first = OnceLock::new();
        let started = Instant::now();
        let summary = search(folder.path(), &query, Arc::default(), |_| {
            first.get_or_init(|| started.elapsed());
        })
        .unwrap();
        println!("search {text:?}: {:.1?}", started.elapsed());
        assert_eq!(summary.hits, expected);
        assert_eq!(summary.cut_off, expected == MAX_HITS);
        if let Some(&first) = first.get() {
            check_time("  first result", first, Duration::from_millis(100));
        }
    }

    // Nothing matches, so the search is still going when it's cancelled from outside.
    let cancel = Arc::new(AtomicBool::new(false));
    let query = Query {
        text: "not in there".into(),
        ..Query::default()
    };
    let (summary, took) = thread::scope(|scope| {
        let search = scope.spawn(|| {
            let summary = search(folder.path(), &query, cancel.clone(), |_| {}).unwrap();
            (summary, Instant::now())
        });
        thread::sleep(Duration::from_millis(20));
        let cancelled = Instant::now();
        cancel.store(true, Ordering::Relaxed);
        let (summary, ended) = search.join().unwrap();
        (summary, ended.saturating_duration_since(cancelled))
    });
    assert!(summary.cancelled);
    check_time("stopping a search", took, Duration::from_millis(50));
}
