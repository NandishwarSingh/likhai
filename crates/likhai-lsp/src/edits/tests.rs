use serde_json::{Value, json};

use super::*;

/// An emoji of several characters, Hindi, a combining mark, tabs and every line end.
const MIXED: &str = "a🙂b\r\n\tहिंदी = 1;\ne\u{301}é\r\r\n\n👩‍👩‍👧\tx\n";

fn edit(start: (u32, u32), end: (u32, u32), text: &str) -> TextEdit {
    let range = Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1));
    TextEdit::new(range, text.into())
}

fn change(range: ops::Range<usize>, text: &str) -> TextChange {
    TextChange {
        range,
        text: text.into(),
    }
}

#[test]
fn finds_positions_in_both_encodings() {
    // Line, then the column in UTF-8 and in UTF-16, then the byte.
    for (text, line, utf8, utf16, byte) in [
        ("abc", 0, 2, 2, 2),
        ("a🙂b", 0, 5, 3, 5),
        ("x\nहिंदी!", 1, 15, 5, 17),
        ("e\u{301}!", 0, 3, 2, 3),
        ("a\r\n\tb", 1, 1, 1, 4),
        ("a\rb", 1, 1, 1, 3),
        ("a\n\n", 2, 0, 0, 3),
    ] {
        for (encoding, column) in [(Encoding::Utf8, utf8), (Encoding::Utf16, utf16)] {
            let lines = Lines::new(text, encoding);
            let position = Position::new(line, column);
            assert_eq!(lines.offset(position), byte, "{text:?} {encoding:?}");
            assert_eq!(lines.position(byte), position, "{text:?} {encoding:?}");
        }
    }
}

#[test]
fn every_boundary_survives_the_round_trip() {
    for encoding in [Encoding::Utf8, Encoding::Utf16] {
        let lines = Lines::new(MIXED, encoding);
        for at in (0..=MIXED.len()).filter(|&at| MIXED.is_char_boundary(at)) {
            let inside_crlf = MIXED[..at].ends_with('\r') && MIXED[at..].starts_with('\n');
            let expected = if inside_crlf { at - 1 } else { at };
            assert_eq!(lines.offset(lines.position(at)), expected, "{encoding:?}");
        }
    }
}

#[test]
fn clamps_what_is_not_there() {
    for (text, line, column, byte) in [
        ("", 0, 0, 0),
        ("", 7, 7, 0),
        ("ab\r\ncd", 0, 99, 2),
        ("ab\ncd", 0, u32::MAX, 2),
        ("ab\ncd", 1, 99, 5),
        ("ab\ncd", 2, 0, 5),
        ("ab\ncd", u32::MAX, u32::MAX, 5),
        // Inside a character.
        ("a🙂b", 0, 2, 1),
    ] {
        for encoding in [Encoding::Utf8, Encoding::Utf16] {
            let lines = Lines::new(text, encoding);
            assert_eq!(lines.offset(Position::new(line, column)), byte, "{text:?}");
        }
    }
    let lines = Lines::new("a🙂", Encoding::Utf16);
    assert_eq!(lines.position(99), Position::new(0, 3));
    assert_eq!(lines.position(3), Position::new(0, 1));
    let backwards = Range::new(Position::new(0, 3), Position::new(0, 0));
    assert_eq!(lines.range(backwards), 0..5);
}

#[test]
fn makes_all_changes_at_once() {
    for (text, changes, expected) in [
        ("abc", vec![], "abc"),
        ("abc", vec![change(2..3, "C"), change(0..1, "")], "bC"),
        ("ab", vec![change(1..1, "x"), change(1..1, "y")], "axyb"),
        ("ab", vec![change(0..1, "A"), change(1..2, "B")], "AB"),
        ("ab", vec![change(0..1, "A"), change(0..0, "x")], "xAb"),
        ("ab", vec![change(2..2, "\n"), change(0..2, "é")], "é\n"),
    ] {
        assert_eq!(apply(text, &changes).unwrap(), expected);
    }
}

#[test]
fn refuses_changes_that_cannot_be_made() {
    for (changes, error) in [
        (vec![change(0..2, ""), change(1..3, "")], EditError::Overlap),
        (
            vec![change(1..1, "x"), change(0..3, "")],
            EditError::Overlap,
        ),
        (
            vec![change(0..1, "x"), change(0..1, "x")],
            EditError::Overlap,
        ),
        (vec![change(0..9, "")], EditError::OutOfText),
        (vec![change(4..4, "")], EditError::OutOfText),
    ] {
        assert_eq!(apply("abcé", &changes), Err(error), "{changes:?}");
    }
}

#[test]
fn edits_become_changes_in_bytes() {
    let edits = [edit((1, 1), (1, 6), "x"), edit((9, 0), (9, 0), "end")];
    let changes = changes(&edits, &Lines::new(MIXED, Encoding::Utf16));
    let text = apply(MIXED, &changes).unwrap();
    assert_eq!(text, format!("{}end", MIXED.replacen("हिंदी", "x", 1)));
}

fn read(value: Value) -> Result<Vec<FileChange>, EditError> {
    workspace(&serde_json::from_value(value).unwrap())
}

fn file(path: &str, version: Option<i32>, edits: Vec<TextEdit>) -> FileChange {
    FileChange::Edit(FileEdit {
        path: path.into(),
        version,
        edits,
    })
}

#[test]
fn reads_plain_changes_in_a_steady_order() {
    let insert = edit((0, 0), (0, 0), "x");
    let found = read(json!({ "changes": {
        "file:///b.ts": [insert],
        "file:///%40a.ts": [insert],
        "file:///@a.ts": [insert],
    } }));
    assert_eq!(
        found.unwrap(),
        [
            file("/@a.ts", None, vec![insert.clone(), insert.clone()]),
            file("/b.ts", None, vec![insert]),
        ]
    );
    assert_eq!(read(json!({})).unwrap(), []);
}

#[test]
fn reads_document_changes_in_order() {
    let insert = edit((0, 0), (0, 0), "x");
    let change = |path: &str, version: Value| {
        json!({
            "textDocument": { "uri": path, "version": version },
            "edits": [insert],
        })
    };
    let found = read(json!({
        "changes": { "file:///ignored": [] },
        "documentChanges": [
            change("file:///a", json!(3)),
            change("file:///b", Value::Null),
            change("file:///a", json!(3)),
            { "kind": "create", "uri": "file:///c", "options": { "ignoreIfExists": true } },
            { "kind": "create", "uri": "file:///c" },
            {
                "kind": "rename", "oldUri": "file:///a", "newUri": "file:///d",
                "options": { "overwrite": true, "ignoreIfExists": true },
            },
            { "kind": "delete", "uri": "file:///e", "options": { "recursive": true } },
            change("file:///a", json!(3)),
        ],
    }));
    let twice = vec![insert.clone(), insert.clone()];
    assert_eq!(
        found.unwrap(),
        [
            file("/a", Some(3), twice),
            file("/b", None, vec![insert.clone()]),
            FileChange::Create {
                path: "/c".into(),
                if_exists: IfExists::Skip,
            },
            FileChange::Create {
                path: "/c".into(),
                if_exists: IfExists::Fail,
            },
            FileChange::Rename {
                from: "/a".into(),
                to: "/d".into(),
                if_exists: IfExists::Overwrite,
            },
            FileChange::Delete {
                path: "/e".into(),
                recursive: true,
                ignore_missing: false,
            },
            file("/a", Some(3), vec![insert]),
        ]
    );
}

#[test]
fn an_address_that_is_no_file_is_an_error() {
    let found = read(json!({ "changes": { "untitled:Untitled-1": [] } }));
    assert_eq!(
        found,
        Err(EditError::NotAFile("untitled:Untitled-1".into()))
    );
}

#[test]
fn checks_the_version_before_anything_changes() {
    let mut file = FileEdit {
        path: "/a".into(),
        version: Some(3),
        edits: vec![edit((0, 1), (0, 3), "")],
    };
    let changes = |file: &FileEdit, open| file.changes("a🙂", open, Encoding::Utf16);
    let outdated = Err(EditError::Outdated { path: "/a".into() });
    assert_eq!(changes(&file, Some(3)).unwrap(), [change(1..5, "")]);
    assert_eq!(changes(&file, Some(4)), outdated);
    assert_eq!(changes(&file, None), outdated);
    file.version = None;
    assert!(changes(&file, Some(4)).is_ok());
    file.edits.push(edit((0, 0), (0, 3), ""));
    assert_eq!(changes(&file, None), Err(EditError::Overlap));
}
