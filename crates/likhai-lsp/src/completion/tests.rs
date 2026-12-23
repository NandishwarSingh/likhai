use serde_json::{Value, json};

use super::*;
use crate::edits::apply;

fn list(value: Value) -> List {
    items(serde_json::from_value(value).unwrap())
}

fn item(value: Value) -> Item {
    serde_json::from_value(value).unwrap()
}

fn range(line: u32, start: u32, end: u32) -> Value {
    json!({
        "start": { "line": line, "character": start },
        "end": { "line": line, "character": end },
    })
}

/// Accepts an item where `‸` is, and shows the result with the selection in `‹›`. A `¦`
/// is where the cursor was when the server was asked.
fn accepted(item: &Item, marked: &str, replace: bool) -> String {
    accepted_in(item, marked, replace, Encoding::Utf16)
}

fn accepted_in(item: &Item, marked: &str, replace: bool, encoding: Encoding) -> String {
    let asked_at = marked.replace('‸', "").find('¦');
    let text = marked.replace('¦', "");
    let cursor = text.find('‸').unwrap();
    let text = text.replace('‸', "");
    let settings = Settings {
        encoding,
        tab: "  ",
        asked_at: asked_at.unwrap_or(cursor),
    };
    let accepted = accept(item, &text, cursor, replace, &settings);
    let mut result = apply(&text, &accepted.edits).unwrap();
    assert!(result[accepted.start..].starts_with(&accepted.edits[0].text));
    result.insert(accepted.cursor.end, '›');
    result.insert(accepted.cursor.start, '‹');
    result
}

#[test]
fn reads_both_kinds_of_answer() {
    let plain = list(json!([{ "label": "a" }]));
    assert_eq!(plain.items, [item(json!({ "label": "a" }))]);
    assert!(!plain.incomplete);
    let long = list(json!({ "isIncomplete": true, "items": [{ "label": "a" }] }));
    assert_eq!(long.items, plain.items);
    assert!(long.incomplete);
}

#[test]
fn applies_the_defaults_of_a_list() {
    let own = range(1, 0, 1);
    let list = list(json!({
        "isIncomplete": false,
        "itemDefaults": {
            "commitCharacters": ["."],
            "editRange": range(0, 2, 4),
            "insertTextFormat": 2,
            "data": { "id": 1 },
        },
        "items": [
            { "label": "a", "textEditText": "a($1)", "insertText": "no" },
            { "label": "b", "insertText": "b!" },
            { "label": "c" },
            {
                "label": "d", "insertTextFormat": 1, "commitCharacters": [], "data": 7,
                "textEdit": { "range": own, "newText": "D" }, "textEditText": "no",
            },
        ],
    }));
    let edit = |range: &Value, text: &str| json!({ "range": range, "newText": text });
    let default = range(0, 2, 4);
    for (item, expected) in list.items.iter().zip([
        edit(&default, "a($1)"),
        edit(&default, "b!"),
        edit(&default, "c"),
        edit(&own, "D"),
    ]) {
        assert_eq!(json!(item.text_edit), expected);
    }
    let (first, last) = (&list.items[0], &list.items[3]);
    assert_eq!(first.commit_characters, Some(vec![".".into()]));
    assert_eq!(first.data, Some(json!({ "id": 1 })));
    assert_eq!(first.insert_text_format, Some(InsertTextFormat::SNIPPET));
    assert_eq!(last.commit_characters, Some(vec![]));
    assert_eq!(last.data, Some(json!(7)));
    assert_eq!(last.insert_text_format, Some(InsertTextFormat::PLAIN_TEXT));
}

#[test]
fn the_default_range_can_be_two() {
    let list = list(json!({
        "itemDefaults": {
            "editRange": { "insert": range(0, 0, 2), "replace": range(0, 0, 4) },
        },
        "items": [{ "label": "push" }],
    }));
    assert_eq!(accepted(&list.items[0], "pu‸ll", false), "push‹›ll");
    assert_eq!(accepted(&list.items[0], "pu‸ll", true), "push‹›");
}

#[test]
fn without_an_edit_the_word_is_replaced() {
    let label = item(json!({ "label": "नमस्ते" }));
    let text = item(json!({ "label": "x", "insertText": "$foo" }));
    for (item, before, replace, after) in [
        (&label, "a नम‸", false, "a नमस्ते‹›"),
        (&label, "a नमस्‸ते b", true, "a नमस्ते‹› b"),
        (&label, "‸", false, "नमस्ते‹›"),
        (&text, "🙂.$f‸oo;", false, "🙂.$foo‹›oo;"),
        (&text, "(e\u{301}t‸a)", true, "($foo‹›)"),
        (&text, "a-‸b", false, "a-$foo‹›b"),
    ] {
        assert_eq!(accepted(item, before, replace), after, "{before}");
    }
}

#[test]
fn a_text_edit_says_what_is_replaced() {
    // "🙂 हि." is 5 units and then the dot, and 11 bytes and then the dot.
    for (encoding, start, end) in [(Encoding::Utf16, 5, 6), (Encoding::Utf8, 11, 12)] {
        let edit = json!({ "range": range(1, start, end), "newText": "?.x" });
        let item = item(json!({ "label": "x", "filterText": ".x", "textEdit": edit }));
        assert_eq!(
            accepted_in(&item, "\r\n🙂 हि.‸;", false, encoding),
            "\r\n🙂 हि?.x‹›;"
        );
    }
}

#[test]
fn follows_what_was_typed_since_the_server_was_asked() {
    let edit = |start, end| {
        item(json!({
            "label": "push",
            "textEdit": { "range": range(0, start, end), "newText": "push" },
            "additionalTextEdits": [{ "range": range(0, 6, 6), "newText": "!" }],
        }))
    };
    for (item, before, after) in [
        (edit(2, 2), "a.‸ b c", "a.push‹› b c!"),
        (edit(2, 2), "a.¦pu‸ b c", "a.push‹› b c!"),
        (edit(2, 3), "a.p¦é‸ b ", "a.push‹› b !"),
        // The rest of the word is part of the range.
        (edit(2, 5), "a.p¦u‸sh;", "a.push‹›;!"),
    ] {
        assert_eq!(accepted(&item, before, false), after, "{before}");
    }
    // One letter was deleted, so the cursor was one further.
    let settings = Settings {
        encoding: Encoding::Utf16,
        tab: "",
        asked_at: 4,
    };
    let after_deleting = accept(&edit(2, 4), "a.p b c", 3, false, &settings);
    assert_eq!(after_deleting.edits[0].range, 2..3);
    // Whatever nonsense comes in, nothing panics.
    for asked_at in [0, 1, 99, usize::MAX] {
        let settings = Settings {
            asked_at,
            ..settings
        };
        accept(&edit(2, 4), "a🙂", 99, true, &settings);
        accept(&edit(0, 9), "", 0, false, &settings);
    }
}

#[test]
fn an_import_far_above_moves_the_cursor_along() {
    let edits = json!([
        { "range": range(0, 0, 0), "newText": "import { é } from '🙂';\n" },
        { "range": range(1, 0, 4), "newText": "" },
        { "range": range(4, 0, 0), "newText": "// below" },
    ]);
    let plain = item(json!({ "label": "éa", "additionalTextEdits": edits }));
    assert_eq!(
        accepted(&plain, "// a\ngone\n\nx = é‸;\n", false),
        "import { é } from '🙂';\n// a\n\n\nx = éa‹›;\n// below"
    );
    let snippet = item(json!({
        "label": "use", "insertText": "use(${1:é}, $2)", "insertTextFormat": 2,
        "additionalTextEdits": edits,
    }));
    assert_eq!(
        accepted(&snippet, "// a\ngone\n\nu‸;\n", false),
        "import { é } from '🙂';\n// a\n\n\nuse(‹é›, );\n// below"
    );
}

#[test]
fn an_import_at_the_very_same_place_comes_first_or_last_but_never_inside() {
    let edit = json!([{ "range": range(0, 0, 0), "newText": "import a;\n" }]);
    let item = item(json!({ "label": "abc", "additionalTextEdits": edit }));
    assert_eq!(accepted(&item, "ab‸", false), "import a;\nabc‹›");
    assert_eq!(accepted(&item, "‸", false), "abc‹›import a;\n");
}

#[test]
fn a_snippet_fits_into_its_line() {
    let source = "for $1 {\n\t$TM_LINE_NUMBER$0\n}";
    let block = |mode: Value| {
        item(json!({
            "label": "for", "insertText": source,
            "insertTextFormat": 2, "insertTextMode": mode,
        }))
    };
    for (mode, before, after) in [
        (json!(2), "a\n\tf‸", "a\n\tfor ‹› {\n\t  2\n\t}"),
        (Value::Null, "\r\n x f‸", "\r\n x for ‹› {\r\n   2\r\n }"),
        (json!(1), "  f‸", "  for ‹› {\n\t1\n}"),
    ] {
        assert_eq!(accepted(&block(mode), before, false), after, "{before:?}");
    }
}

#[test]
fn only_a_snippet_is_read_as_one() {
    let settings = Settings {
        encoding: Encoding::Utf16,
        tab: "\t",
        asked_at: 0,
    };
    for (value, text, is_snippet) in [
        (json!({ "label": "a", "insertText": "$1" }), "$1", false),
        (json!({ "label": "$1", "insertTextFormat": 2 }), "$1", false),
        (
            json!({ "label": "a", "insertText": "$1", "insertTextFormat": 2 }),
            "",
            true,
        ),
    ] {
        let accepted = accept(&item(value), "", 0, false, &settings);
        assert_eq!(accepted.edits[0].text, text);
        assert_eq!(accepted.snippet.is_some(), is_snippet);
    }
}

#[test]
fn what_was_typed_starts_where_the_items_do() {
    let edit = |line, start| {
        let edit = json!({ "range": range(line, start, start + 1), "newText": "" });
        vec![item(json!({ "label": "a", "textEdit": edit }))]
    };
    for (items, text, expected) in [
        (vec![], "é background-col", "col"),
        (vec![], "a.", ""),
        (edit(0, 2), "é background-col", "background-col"),
        (edit(0, 99), "abc", ""),
        // A leftover from another line.
        (edit(3, 0), "a bc", "bc"),
    ] {
        assert_eq!(typed(&items, text, text.len(), Encoding::Utf16), expected);
    }
}
