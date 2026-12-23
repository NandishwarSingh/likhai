//! Answers like the real servers give them, from the JSON to the changed text. They are
//! written by hand and shortened, not recorded.

use likhai_lsp::completion::{
    Accepted, Completion, List, Settings, accept, items, matching, typed,
};
use likhai_lsp::edits::{Encoding, apply};
use likhai_lsp::show::{Severity, definition, diagnostics, hover};
use lsp_types::request::Request;
use serde_json::{Value, json};

fn range(line: u32, start: u32, end: u32) -> Value {
    json!({
        "start": { "line": line, "character": start },
        "end": { "line": line, "character": end },
    })
}

fn list(answer: Value) -> List {
    let answer: <Completion as Request>::Result = serde_json::from_value(answer).unwrap();
    items(answer.unwrap())
}

/// Takes the best item, and gives its label, the new text and what was changed.
fn take_best(list: &List, text: &str, encoding: Encoding) -> (String, String, Accepted) {
    let cursor = text.find('‸').unwrap();
    let text = text.replace('‸', "");
    let typed = typed(&list.items, &text, cursor, encoding);
    let best = &list.items[matching(&list.items, typed, 10)[0].index];
    let settings = Settings {
        encoding,
        tab: "  ",
        asked_at: cursor,
    };
    let accepted = accept(best, &text, cursor, false, &settings);
    let result = apply(&text, &accepted.edits).unwrap();
    (best.label.clone(), result, accepted)
}

#[test]
fn vtsls() {
    let text = "// हिंदी 🙂\nimport React from 'react';\n\nconst [a, b] = useSt‸\n";
    let list = list(json!({
        "isIncomplete": true,
        "itemDefaults": {
            "commitCharacters": [".", ",", ";"],
            "editRange": { "insert": range(3, 15, 20), "replace": range(3, 15, 20) },
        },
        "items": [
            {
                "label": "useSyncExternalStore", "kind": 3, "sortText": "\u{ffff}16",
                "labelDetails": { "description": "react" },
                "data": { "providerId": 3, "resolveId": 0 },
            },
            {
                "label": "useState", "kind": 3, "sortText": "\u{ffff}16",
                "filterText": "useState", "insertText": "useState",
                "labelDetails": { "description": "react" },
                "detail": "Add import from \"react\"\n\nfunction useState<S>(initialState: S | (() => S)): [S, Dispatch<SetStateAction<S>>]",
                "documentation": { "kind": "markdown", "value": "Returns a stateful value." },
                "additionalTextEdits": [
                    { "range": range(1, 12, 12), "newText": ", { useState }" },
                ],
                "data": { "providerId": 3, "resolveId": 1 },
            },
            { "label": "structuredClone", "kind": 3, "sortText": "15" },
        ],
    }));
    assert!(list.incomplete);
    let (label, result, accepted) = take_best(&list, text, Encoding::Utf16);
    assert_eq!(label, "useState");
    assert_eq!(
        result,
        "// हिंदी 🙂\nimport React, { useState } from 'react';\n\nconst [a, b] = useState\n"
    );
    assert_eq!(accepted.cursor, result.len() - 1..result.len() - 1);
    assert_eq!(accepted.snippet, None);

    let unused = json!([{
        "range": range(3, 7, 8), "severity": 4, "code": 6133, "source": "ts",
        "message": "'a' is declared but its value is never read.",
        "tags": [1], "relatedInformation": [],
    }]);
    let problems = diagnostics(&serde_json::from_value::<Vec<_>>(unused).unwrap());
    assert_eq!(problems[0].severity, Severity::Hint);
    assert_eq!(problems[0].code.as_deref(), Some("6133"));
    assert!(problems[0].unnecessary);
}

#[test]
fn rust_analyzer() {
    let text = "use std::fs;\n\nfn main() {\n    let नाम = \"🙂\"; HashM‸\n}\n";
    // It picks UTF-8, so these are bytes.
    let edit = |new: &str| {
        let range = range(3, 28, 33);
        json!({ "newText": new, "insert": range, "replace": range })
    };
    let list = list(json!({
        "isIncomplete": true,
        "items": [
            {
                "label": "HashMap", "kind": 22, "sortText": "7ffffff0", "filterText": "HashMap",
                "labelDetails": {
                    "detail": "(use std::collections::HashMap)",
                    "description": "HashMap<{unknown}, {unknown}>",
                },
                "deprecated": false, "preselect": true,
                "textEdit": edit("HashMap"),
                "additionalTextEdits": [
                    { "range": range(0, 9, 11), "newText": "{collections::HashMap, fs}" },
                ],
            },
            {
                "label": "hash_map(…)", "kind": 3, "sortText": "7fffffff",
                "filterText": "hash_map", "insertTextFormat": 2,
                "textEdit": edit("hash_map(${1:value})$0"),
            },
        ],
    }));
    let (label, result, accepted) = take_best(&list, text, Encoding::Utf8);
    assert_eq!(label, "HashMap");
    assert_eq!(
        result,
        "use std::{collections::HashMap, fs};\n\nfn main() {\n    let नाम = \"🙂\"; HashMap\n}\n"
    );
    assert!(result[..accepted.cursor.start].ends_with("HashMap"));

    let answer = json!({
        "contents": {
            "kind": "markdown",
            "value": "\n```rust\nalloc::string\n```\n\n```rust\npub struct String\n```\n\n---\n\nA UTF-8–encoded, growable string.",
        },
        "range": range(3, 8, 17),
    });
    let shown = hover(&serde_json::from_value(answer).unwrap()).unwrap();
    assert!(shown.contains("pub struct String"));

    let answer = json!([{
        "originSelectionRange": range(3, 8, 17),
        "targetUri": "file:///Users/me/.rustup/toolchains/stable/lib/rustlib/src/rust/library/alloc/src/string.rs",
        "targetRange": { "start": { "line": 357, "character": 0 }, "end": { "line": 362, "character": 1 } },
        "targetSelectionRange": range(361, 11, 17),
    }]);
    let places = definition(&serde_json::from_value(answer).unwrap());
    assert_eq!(places[0].range.start.line, 361);

    let mismatch = json!([
        {
            "range": range(3, 20, 26), "severity": 1, "code": "E0308", "source": "rustc",
            "codeDescription": { "href": "https://doc.rust-lang.org/error-index.html#E0308" },
            "message": "mismatched types\nexpected `u32`, found `&str`",
            "relatedInformation": [{
                "location": { "uri": "file:///p/src/main.rs", "range": range(3, 8, 11) },
                "message": "expected due to this",
            }],
            "data": { "rendered": "error[E0308]: mismatched types\n" },
        },
        { "range": range(0, 4, 11), "severity": 2, "source": "rustc", "message": "unused import",
          "code": "unused_imports", "tags": [1] },
    ]);
    let problems = diagnostics(&serde_json::from_value::<Vec<_>>(mismatch).unwrap());
    assert_eq!(problems[0].code.as_deref(), Some("unused_imports"));
    assert_eq!(problems[1].related[0].message, "expected due to this");
}

#[test]
fn vscode_html_language_server() {
    let text = "<ul>\r\n\t<li>é 🙂 <bu‸\r\n</ul>\r\n";
    let tag = |label: &str| {
        json!({
            "label": label, "kind": 10,
            "documentation": { "kind": "markdown", "value": "A `button`." },
            "textEdit": { "range": range(1, 11, 13), "newText": label },
            "insertTextFormat": 1,
        })
    };
    let list = list(json!({
        "isIncomplete": false,
        "items": [tag("blockquote"), tag("button"), tag("body")],
    }));
    let (label, result, _) = take_best(&list, text, Encoding::Utf16);
    assert_eq!(label, "button");
    assert_eq!(result, "<ul>\r\n\t<li>é 🙂 <button\r\n</ul>\r\n");

    let text = "<button cl‸";
    let list = self::list(json!({
        "isIncomplete": false,
        "items": [
            {
                "label": "class", "kind": 12, "insertTextFormat": 2,
                "textEdit": { "range": range(0, 8, 10), "newText": "class=\"$1\"" },
                "command": { "title": "Suggest", "command": "editor.action.triggerSuggest" },
            },
        ],
    }));
    let (_, result, accepted) = take_best(&list, text, Encoding::Utf16);
    assert_eq!(result, "<button class=\"\"");
    assert_eq!(accepted.cursor, 15..15);
    assert_eq!(accepted.snippet.unwrap().stops.len(), 2);
}

#[test]
fn vscode_css_language_server() {
    let text = "/* 🙂 */ .a { background-c‸ }";
    let property = |label: &str, sort: &str| {
        json!({
            "label": label, "kind": 10, "sortText": sort, "insertTextFormat": 2,
            "documentation": {
                "kind": "markdown", "value": "Sets the background color of an element.",
            },
            "tags": [],
            "textEdit": { "range": range(0, 14, 26), "newText": format!("{label}: $0;") },
            "command": { "title": "Suggest", "command": "editor.action.triggerSuggest" },
        })
    };
    let list = list(json!({
        "isIncomplete": false,
        "itemDefaults": { "editRange": {
            "insert": range(0, 14, 26), "replace": range(0, 14, 26),
        } },
        "items": [
            property("background", "d_ffce"),
            property("background-clip", "d_ffd1"),
            property("background-color", "d_ffcd"),
            property("color", "d_ff00"),
        ],
    }));
    let (label, result, accepted) = take_best(&list, text, Encoding::Utf16);
    assert_eq!(label, "background-color");
    assert_eq!(result, "/* 🙂 */ .a { background-color: ; }");
    assert!(result[accepted.cursor.start..].starts_with("; }"));

    let answer = json!({
        "contents": [
            { "language": "html", "value": "<element class=\"a\">" },
            "[Selector Specificity](https://developer.mozilla.org/docs/Web/CSS/Specificity): (0, 1, 0)",
        ],
        "range": range(0, 9, 11),
    });
    let shown = hover(&serde_json::from_value(answer).unwrap()).unwrap();
    assert!(shown.starts_with("```html\n<element class=\"a\">\n```\n\n[Selector"));

    let problems = json!([{
        "range": range(0, 14, 24), "severity": 2, "code": "unknownProperties", "source": "css",
        "message": "Unknown property: 'background'",
    }]);
    let problems = diagnostics(&serde_json::from_value::<Vec<_>>(problems).unwrap());
    assert_eq!(problems[0].severity, Severity::Warning);
}
