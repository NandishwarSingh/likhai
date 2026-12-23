use serde_json::{Value, json};

use super::*;

fn range(line: u32, start: u32, end: u32) -> Value {
    json!({
        "start": { "line": line, "character": start },
        "end": { "line": line, "character": end },
    })
}

#[test]
fn every_kind_of_hover_becomes_markdown() {
    for (contents, expected) in [
        (json!("**a**"), Some("**a**")),
        (json!(""), None),
        (json!([]), None),
        (
            json!({ "language": "rust", "value": "fn a()\n" }),
            Some("```rust\nfn a()\n```"),
        ),
        (json!({ "language": "rust", "value": "" }), None),
        (
            json!([{ "language": "ts", "value": "a" }, "", "b"]),
            Some("```ts\na\n```\n\nb"),
        ),
        (
            json!({ "language": "md", "value": "```\nx\n```" }),
            Some("````md\n```\nx\n```\n````"),
        ),
        (json!({ "kind": "markdown", "value": "`a`" }), Some("`a`")),
        (
            json!({ "kind": "plaintext", "value": "Vec<T> *x*\n  1. हि\n\n2.5" }),
            Some("Vec\\<T\\> \\*x\\*  \n\u{a0}\u{a0}1\\. हि  \n  \n2\\.5"),
        ),
    ] {
        let read = serde_json::from_value(json!({ "contents": contents })).unwrap();
        assert_eq!(hover(&read).as_deref(), expected, "{contents}");
    }
}

#[test]
fn a_signature_shows_the_current_parameter() {
    let named = json!([{ "label": "a" }, { "label": "b", "documentation": "The *b*" }]);
    // The label is "f🙂(a, é: B)".
    let offsets = json!([{ "label": [4, 5] }, { "label": [6, 11] }]);
    for (label, parameters, active, expected) in [
        ("ab(a, b)", &named, json!(0), "ab\\(**a**, b\\)"),
        (
            "ab(a, b)",
            &named,
            json!(1),
            "ab\\(a, **b**\\)\n\nThe \\*b\\*",
        ),
        ("ab(a, b)", &named, json!(2), "ab\\(a, b\\)"),
        ("ab(a, b)", &named, Value::Null, "ab\\(**a**, b\\)"),
        ("f🙂(a, é: B)", &offsets, json!(0), "f🙂\\(**a**, é: B\\)"),
        // The space in front is left out of the bold part.
        ("f🙂(a, é: B)", &offsets, json!(1), "f🙂\\(a, **é: B**\\)"),
        ("f()", &Value::Null, json!(0), "f\\(\\)"),
        // Offsets and names that aren't in the label.
        ("f", &offsets, json!(1), "f"),
        ("f", &named, json!(0), "f"),
    ] {
        let help = json!({
            "signatures": [{ "label": "other" }, { "label": label, "parameters": parameters }],
            "activeSignature": 1,
            "activeParameter": active,
        });
        let help = serde_json::from_value(help).unwrap();
        let shown = signature(&help).unwrap();
        assert_eq!(shown.trim_end(), expected, "{label} {active}");
    }
    let none = serde_json::from_value(json!({ "signatures": [] })).unwrap();
    assert_eq!(signature(&none), None);
}

#[test]
fn the_signature_may_have_its_own_active_parameter() {
    let help = json!({
        "signatures": [{
            "label": "f(a, b)", "activeParameter": 1,
            "parameters": [{ "label": "a" }, { "label": "b" }],
            "documentation": { "kind": "markdown", "value": "Does **f**." },
        }],
        "activeSignature": 9,
        "activeParameter": 0,
    });
    let shown = signature(&serde_json::from_value(help).unwrap());
    assert_eq!(shown.unwrap(), "f\\(a, **b**\\)\n\nDoes **f**.");
}

#[test]
fn a_definition_has_each_place_once() {
    let location = |uri: &str, line| json!({ "uri": uri, "range": range(line, 0, 3) });
    let link = |uri: &str, line| {
        json!({
            "targetUri": uri,
            "targetRange": range(line, 0, 99),
            "targetSelectionRange": range(line, 0, 3),
        })
    };
    for (response, expected) in [
        (location("file:///a", 1), vec![("file:///a", 1)]),
        (json!([]), vec![]),
        (
            json!([
                location("file:///b/@c", 1),
                location("file:///a", 2),
                location("file:///b/%40c", 1),
                location("jdt://x/A.class", 1),
                location("jdt://x/A.class", 1),
            ]),
            vec![
                ("file:///b/@c", 1),
                ("file:///a", 2),
                ("jdt://x/A.class", 1),
            ],
        ),
        (
            json!([
                link("file:///a", 1),
                link("file:///a", 1),
                link("file:///a", 2)
            ]),
            vec![("file:///a", 1), ("file:///a", 2)],
        ),
    ] {
        let places = definition(&serde_json::from_value(response).unwrap());
        let summary: Vec<_> = places
            .iter()
            .map(|place| (place.uri.as_str(), place.range.start.line))
            .collect();
        assert_eq!(summary, expected);
        for place in places {
            assert_eq!(
                place.path.is_some(),
                place.uri.as_str().starts_with("file:")
            );
            assert_eq!(place.range.end.character, 3);
        }
    }
}

#[test]
fn a_place_is_found_in_its_text() {
    let location = json!({ "uri": "file:///a", "range": range(1, 2, 7) });
    let place = &definition(&serde_json::from_value(location).unwrap())[0];
    let text = "\r\n🙂हिंदी";
    assert_eq!(&text[place.in_text(text, Encoding::Utf16)], "हिंदी");
}

#[test]
fn problems_are_sorted_and_keep_everything() {
    let problems = json!([
        { "range": range(2, 0, 1), "message": "last" },
        { "range": range(0, 4, 5), "message": "hint", "severity": 4, "tags": [1, 9] },
        { "range": range(0, 4, 5), "message": "info", "severity": 3, "tags": [2] },
        {
            "range": range(0, 4, 9), "message": "warning", "severity": 2,
            "source": "ts", "code": 6133,
            "codeDescription": { "href": "https://example.com/6133" },
            "relatedInformation": [{
                "location": { "uri": "file:///b", "range": range(7, 0, 1) },
                "message": "declared here",
            }],
        },
        { "range": range(0, 0, 1), "message": "first", "severity": 1, "code": "E0308" },
    ]);
    let problems: Vec<Diagnostic> = serde_json::from_value(problems).unwrap();
    let problems = diagnostics(&problems);
    let summary: Vec<_> = problems
        .iter()
        .map(|it| (&*it.message, it.severity, it.code.as_deref()))
        .collect();
    assert_eq!(
        summary,
        [
            ("first", Severity::Error, Some("E0308")),
            ("warning", Severity::Warning, Some("6133")),
            ("info", Severity::Info, None),
            ("hint", Severity::Hint, None),
            ("last", Severity::Error, None),
        ]
    );
    let warning = &problems[1];
    assert_eq!(warning.source.as_deref(), Some("ts"));
    assert_eq!(
        warning.link.as_ref().unwrap().as_str(),
        "https://example.com/6133"
    );
    assert_eq!(warning.related[0].message, "declared here");
    assert_eq!(warning.related[0].place.path, Some("/b".into()));
    let tags = problems.iter().map(|it| (it.unnecessary, it.deprecated));
    assert_eq!(tags.filter(|it| *it == (true, false)).count(), 1);
    assert_eq!(
        (problems[3].unnecessary, problems[2].deprecated),
        (true, true)
    );
}
