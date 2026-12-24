use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tempfile::{TempDir, tempdir};

use super::*;

fn project(files: &[(&str, &[u8])]) -> TempDir {
    let folder = tempdir().unwrap();
    for (path, content) in files {
        let path = folder.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    folder
}

fn run(folder: &TempDir, query: &Query) -> (Vec<FileHits>, Summary) {
    let results = Mutex::new(Vec::new());
    let cancel = Arc::new(AtomicBool::new(false));
    let summary = search(folder.path(), query, cancel, |files| {
        results.lock().unwrap().extend(files);
    })
    .unwrap();
    let mut results = results.into_inner().unwrap();
    results.sort_by(|a, b| a.path.cmp(&b.path));
    let hits: usize = results.iter().map(|file| file.hits.len()).sum();
    assert_eq!(hits, summary.hits);
    (results, summary)
}

fn text(text: &str) -> Query {
    Query {
        text: text.into(),
        ..Query::default()
    }
}

fn regex(pattern: &str) -> Query {
    Query {
        regex: true,
        ..text(pattern)
    }
}

fn paths(folder: &TempDir, query: &Query) -> Vec<String> {
    let files = run(folder, query).0.into_iter();
    files
        .map(|file| file.path.into_os_string().into_string().unwrap())
        .collect()
}

/// The matches in one text, as `line:start-end`.
fn places(content: &str, query: &Query) -> Vec<String> {
    let hits = search_text(content, &build_regex(query).unwrap(), || false);
    let hits = hits.into_iter();
    hits.map(|hit| format!("{}:{}-{}", hit.line, hit.bytes.start, hit.bytes.end))
        .collect()
}

#[test]
fn gives_lines_and_columns() {
    let folder = project(&[
        ("a.txt", "first\nсолнце 😀 sun, sun\n".as_bytes()),
        ("deep/b.txt", b"no\r\nsun\r\n"),
        ("c.txt", b"nothing"),
    ]);
    let (files, summary) = run(&folder, &text("sun"));
    assert_eq!(
        summary,
        Summary {
            hits: 3,
            cut_off: false,
            cancelled: false
        }
    );
    let line = "солнце 😀 sun, sun";
    let hit = |bytes: Range<usize>, utf16| Hit {
        line: 2,
        bytes: bytes.clone(),
        utf16,
        text: line.into(),
        in_text: bytes,
    };
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].path, Path::new("a.txt"));
    assert_eq!(files[0].hits, [hit(18..21, 10..13), hit(23..26, 15..18)]);
    assert_eq!(files[1].path, Path::new("deep/b.txt"));
    assert_eq!(files[1].hits[0].line, 2);
    assert_eq!(files[1].hits[0].text, "sun");
}

#[test]
fn counts_lines_as_the_editor_does() {
    let content = "\u{feff}sun\r\nsun\rsun\n\nsun";
    assert_eq!(
        places(content, &text("sun")),
        ["1:0-3", "2:0-3", "3:0-3", "5:0-3"]
    );
}

#[test]
fn respects_case_and_whole_words() {
    let content = "Sun sun sunny sun_ (sun) Söl söl";
    let query = |query: &str, case, whole_word| {
        let query = Query {
            case,
            whole_word,
            ..text(query)
        };
        places(content, &query).len()
    };
    assert_eq!(query("sun", false, false), 5);
    assert_eq!(query("sun", true, false), 4);
    assert_eq!(query("sun", false, true), 3);
    assert_eq!(query("sun", true, true), 2);
    assert_eq!(query("SÖL", false, true), 2);
    assert_eq!(query("(sun)", false, true), 1);
    assert_eq!(query("(su", false, true), 0);
    // Not a regular expression unless asked for.
    assert_eq!(query("s.n", false, false), 0);
}

#[test]
fn searches_by_regular_expression() {
    let content = "let a = 1;\nlet bc = 22;\n";
    assert_eq!(places(content, &regex(r"\d+")), ["1:8-9", "2:9-11"]);
    assert_eq!(places(content, &regex("^let|;$")).len(), 4);
    assert_eq!(places(content, &regex(r"LET \w\b")), ["1:0-5"]);
    let whole = Query {
        whole_word: true,
        ..regex("b|bc")
    };
    assert_eq!(places(content, &whole), ["2:4-6"]);
    // Nothing spans lines, and empty matches are not worth showing.
    assert!(places(content, &regex(r";\s+let")).is_empty());
    assert_eq!(places(content, &regex("[^x]*")), ["1:0-10", "2:0-12"]);
    assert!(places(content, &regex("x*")).is_empty());
}

#[test]
fn an_invalid_query_is_a_readable_error() {
    let folder = project(&[("a", b"a")]);
    let error = |query: &Query| {
        let cancel = Arc::new(AtomicBool::new(false));
        let error = search(folder.path(), query, cancel, |_| {}).unwrap_err();
        format!("{error:#}")
    };
    assert_eq!(
        error(&regex("(error: ")),
        "the regular expression isn't valid: unclosed group"
    );
    let whole_word = Query {
        whole_word: true,
        ..regex("a)|(b")
    };
    assert_eq!(
        error(&whole_word),
        "the regular expression isn't valid: unopened group"
    );
    assert_eq!(
        error(&regex(r"\w{1000}{1000}")),
        "the regular expression is too large"
    );
    assert!(error(&text("a\nb")).contains("line break"));
    let glob = Query {
        include: vec!["{a".into()],
        ..text("a")
    };
    assert!(error(&glob).contains("\"{a\""), "{}", error(&glob));
    let missing = search(
        folder.path().join("missing"),
        &text("a"),
        Arc::default(),
        |_| {},
    );
    assert!(missing.is_err());
}

#[test]
fn searches_only_the_chosen_files() {
    let folder = project(&[
        ("a.rs", b"x"),
        ("b.md", b"x"),
        ("src/c.rs", b"x"),
        ("src/deep/d.md", b"x"),
        ("lib/src/e.rs", b"x"),
        ("#f", b"x"),
    ]);
    let chosen = |include: &[&str], exclude: &[&str]| {
        let list = |globs: &[&str]| globs.iter().map(|glob| glob.to_string()).collect();
        let query = Query {
            include: list(include),
            exclude: list(exclude),
            ..text("x")
        };
        paths(&folder, &query)
    };
    assert_eq!(chosen(&[], &[]).len(), 6);
    assert_eq!(chosen(&["*.rs"], &[]), ["a.rs", "lib/src/e.rs", "src/c.rs"]);
    assert_eq!(chosen(&["*.rs"], &["src/"]), ["a.rs"]);
    assert_eq!(chosen(&["*.rs"], &["/src"]), ["a.rs", "lib/src/e.rs"]);
    assert_eq!(chosen(&["./src/**"], &[]), ["src/c.rs", "src/deep/d.md"]);
    assert_eq!(
        chosen(&["src/deep", "*.MD"], &[]),
        ["b.md", "src/deep/d.md"]
    );
    assert_eq!(chosen(&["", " "], &["*.rs", "*.md"]), ["#f"]);
    assert_eq!(chosen(&["#f"], &[]), ["#f"]);
}

#[test]
fn skips_what_is_not_worth_searching() {
    let at_limit = vec![b'x'; MAX_FILE_SIZE as usize];
    let mut large = at_limit.clone();
    large.push(b'x');
    let folder = project(&[
        ("a", b"x"),
        ("binary", b"x\0"),
        ("latin1", b"x \xe9"),
        ("large", &large),
        ("limit", &at_limit),
        ("app.log", b"x"),
        (".git/config", b"x"),
        (".gitignore", b"*.log"),
        (".env", b"x"),
    ]);
    std::os::unix::fs::symlink("a", folder.path().join("link")).unwrap();
    let query = regex("^x+");
    assert_eq!(paths(&folder, &query), [".env", "a", "limit"]);
    // Asking for an ignored file by name doesn't bring it back.
    let query = Query {
        include: vec!["*.log".into(), ".git/".into()],
        ..query
    };
    assert!(paths(&folder, &query).is_empty());
    assert!(paths(&folder, &text("")).is_empty());
}

#[test]
fn cuts_long_lines_around_the_match() {
    let cut = |line: &str, found: Range<usize>| {
        let (text, in_text) = excerpt(line, found.clone());
        assert!(text.chars().count() <= MAX_LINE);
        assert!(line[found].starts_with(&text[in_text.clone()]));
        (text, in_text)
    };
    let (text, in_text) = cut("short sun", 6..9);
    assert_eq!((text.as_str(), in_text), ("short sun", 6..9));

    let (left, right) = ("é".repeat(1000), "😀".repeat(1000));
    let line = format!("{left}sun{right}");
    let (text, in_text) = cut(&line, 2000..2003);
    assert_eq!(text.chars().count(), 400);
    assert_eq!(&text[in_text.clone()], "sun");
    assert_eq!(text[..in_text.start].chars().count(), 198);

    let line = format!("{left}sun");
    let (text, in_text) = cut(&line, 2000..2003);
    assert_eq!(text.chars().count(), 400);
    assert_eq!(&text[in_text], "sun");

    let line = format!("sun{right}");
    let (text, in_text) = cut(&line, 0..3);
    assert_eq!(text.chars().count(), 400);
    assert_eq!(in_text, 0..3);

    // A match longer than the limit shows its beginning.
    let (text, in_text) = cut(&right, 4..4000);
    assert_eq!(text.chars().count(), 400);
    assert_eq!(in_text, 0..1600);
}

#[test]
fn stops_at_the_most_hits_and_says_so() {
    let hits = |count: usize| "x\n".repeat(count).into_bytes();
    let half = hits(MAX_HITS / 2);
    let folder = project(&[("a", &half), ("b", &half)]);
    let (_, summary) = run(&folder, &text("x"));
    assert_eq!((summary.hits, summary.cut_off), (MAX_HITS, false));

    fs::write(folder.path().join("c"), "x").unwrap();
    let (_, summary) = run(&folder, &text("x"));
    assert_eq!((summary.hits, summary.cut_off), (MAX_HITS, true));

    // One line with far too many hits doesn't take long either.
    let folder = project(&[("a", &vec![b'x'; MAX_FILE_SIZE as usize])]);
    let started = Instant::now();
    let (_, summary) = run(&folder, &text("x"));
    assert_eq!((summary.hits, summary.cut_off), (MAX_HITS, true));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn streams_results_and_stops_when_cancelled() {
    let names: Vec<String> = (0..2000).map(|number| number.to_string()).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), b"sun".as_slice()))
        .collect();
    let folder = project(&files);
    let calls = Mutex::new(0);
    let summary = search(folder.path(), &text("sun"), Arc::default(), |files| {
        assert_eq!(files.len(), 1);
        *calls.lock().unwrap() += 1;
    });
    assert_eq!(summary.unwrap().hits, 2000);
    assert_eq!(calls.into_inner().unwrap(), 2000);

    let cancel = Arc::new(AtomicBool::new(false));
    let calls = Mutex::new(0);
    let summary = search(folder.path(), &text("sun"), cancel.clone(), |_| {
        *calls.lock().unwrap() += 1;
        cancel.store(true, Ordering::Relaxed);
    })
    .unwrap();
    assert_eq!(calls.into_inner().unwrap(), 1);
    assert_eq!((summary.hits, summary.cancelled), (1, true));
}

#[test]
fn stops_in_time_even_inside_a_very_long_line() {
    // This pattern takes seconds for this one line.
    let line = "lét abc = déf(ghi); ".repeat(200_000);
    let folder = project(&[("a", line.as_bytes())]);
    let query = Query {
        whole_word: true,
        ..regex(".{50,200}zq")
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let canceller = thread::spawn({
        let cancel = cancel.clone();
        move || {
            thread::sleep(Duration::from_millis(200));
            cancel.store(true, Ordering::Relaxed);
            Instant::now()
        }
    });
    let summary = search(folder.path(), &query, cancel, |_| {}).unwrap();
    let ended = Instant::now();
    let took = ended.saturating_duration_since(canceller.join().unwrap());
    assert!(ended - started >= Duration::from_millis(200));
    assert!(summary.cancelled);
    // A few milliseconds here, but GitHub's machines are slow and shared.
    assert!(took < Duration::from_millis(500), "{took:?}");
}
