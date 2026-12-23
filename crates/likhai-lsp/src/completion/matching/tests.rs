use std::hint::black_box;
use std::time::{Duration, Instant};

use super::*;

fn labels(labels: &[&str]) -> Vec<Item> {
    let item = |label: &&str| Item {
        label: (*label).into(),
        ..Item::default()
    };
    labels.iter().map(item).collect()
}

fn found<'a>(items: &'a [Item], typed: &str) -> Vec<&'a str> {
    let found = matching(items, typed, 100);
    found.iter().map(|it| &*items[it.index].label).collect()
}

#[test]
fn the_best_match_comes_first() {
    for (typed, given, expected) in [
        ("", &["b", "a", "C"][..], &["a", "b", "C"][..]),
        // A prefix, then one in another case, then the rest.
        (
            "str",
            &["to_str", "String", "str"],
            &["str", "String", "to_str"],
        ),
        ("Str", &["str", "String"], &["String", "str"]),
        (
            "us",
            &["focus", "clearUs", "useState"],
            &["useState", "clearUs"],
        ),
        ("gebi", &["getElementById", "get"], &["getElementById"]),
        (
            "c",
            &["description", "WebContext", "Console"],
            &["Console", "WebContext"],
        ),
        ("el", &["HTMLElement", "model"], &["HTMLElement"]),
        ("div", &["/div", "individual"], &["/div"]),
        ("3", &["vec3", "f32"], &["f32", "vec3"]),
        ("नम", &["नमस्ते", "मन"], &["नमस्ते"]),
        ("cafe", &["café"], &["café"]),
        ("café", &["cafe", "Café"], &["Café"]),
        ("xyz", &["x", ""], &[]),
    ] {
        assert_eq!(found(&labels(given), typed), expected, "{typed}");
    }
}

#[test]
fn equal_matches_go_by_what_the_server_says() {
    let mut items = labels(&["foo1", "foo2", "foo3", "foo4"]);
    for (item, sort) in items.iter_mut().zip(["2", "1", "1", "1"]) {
        item.sort_text = Some(sort.into());
    }
    items[2].preselect = Some(true);
    assert_eq!(found(&items, "foo"), ["foo3", "foo2", "foo4", "foo1"]);
    assert_eq!(found(&items, ""), ["foo3", "foo2", "foo4", "foo1"]);
}

#[test]
fn matches_the_filter_text_but_marks_the_label() {
    let mut items = labels(&["foo?", "🙂 Café (हि)", "other"]);
    items[0].filter_text = Some(".foo".into());
    items[1].filter_text = Some(".café".into());
    items[2].filter_text = Some(".fo".into());
    let found = matching(&items, ".fo", 10);
    let summary: Vec<_> = found.iter().map(|it| (it.index, &*it.positions)).collect();
    // The dot isn't in the labels, so nothing in them can be marked.
    assert_eq!(summary, [(0, &[][..]), (2, &[])]);
    let found = matching(&items, "cé", 10);
    assert_eq!((found[0].index, &*found[0].positions), (1, &[5, 8][..]));
}

#[test]
fn says_which_letters_matched() {
    for (label, typed, positions) in [
        ("getById", "gbi", &[0, 3, 5][..]),
        ("é a🙂bc", "ab", &[3, 8]),
        ("abc", "", &[]),
    ] {
        let found = matching(&labels(&[label]), typed, 1);
        assert_eq!(found[0].positions, positions, "{label}");
    }
}

#[test]
fn the_limit_keeps_the_best() {
    let names: Vec<String> = (0..500)
        .map(|n| format!("item{:03}", (n * 7) % 500))
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let items = labels(&names);
    for typed in ["", "item", "i4"] {
        let all = matching(&items, typed, 500);
        for limit in [0, 1, 20] {
            assert_eq!(matching(&items, typed, limit), all[..limit]);
        }
    }
    assert_eq!(matching(&items, &"i".repeat(100_000), 10), []);
}

/// Run it with `cargo test --release -p likhai-lsp -- --ignored --nocapture`.
#[test]
#[ignore = "only means something in a release build"]
fn five_thousand_items_take_under_two_milliseconds() {
    let words = [
        "get", "Element", "use", "State", "on", "Click", "HTML", "Name", "by", "Id",
    ];
    let names: Vec<String> = (0..5000)
        .map(|n| {
            let word = |step: usize| words[(n / step) % words.len()];
            format!("{}{}{}_{n}", word(1), word(10), word(100))
        })
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut items = labels(&names);
    for item in &mut items {
        item.sort_text = Some("11".into());
    }
    for typed in ["", "g", "ge", "get", "usecl", "nothing"] {
        let mut times: Vec<Duration> = (0..100)
            .map(|_| {
                let start = Instant::now();
                black_box(matching(black_box(&items), typed, 100));
                start.elapsed()
            })
            .collect();
        times.sort_unstable();
        println!("{typed:?}: median {:?}, 95th {:?}", times[50], times[95]);
        assert!(times[50] < Duration::from_millis(2), "{typed:?}");
    }
}
