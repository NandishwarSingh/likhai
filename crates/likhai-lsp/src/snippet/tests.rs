use super::*;

fn known(name: &str) -> Option<String> {
    match name {
        "TM_FILENAME" => Some("राम.ts".into()),
        "EMPTY" => Some(String::new()),
        _ => None,
    }
}

fn read(text: &str) -> Snippet {
    parse(text, &known)
}

/// Like `1@0..3,5..8 0@8..8`.
fn stops(snippet: &Snippet) -> String {
    let stops = snippet.stops.iter().map(|stop| {
        let ranges: Vec<String> = stop.ranges.iter().map(|r| format!("{r:?}")).collect();
        format!("{}@{}", stop.number, ranges.join(","))
    });
    stops.collect::<Vec<_>>().join(" ")
}

#[test]
fn reads_the_whole_syntax() {
    for (source, text, expected) in [
        ("", "", "0@0..0"),
        ("plain", "plain", "0@5..5"),
        ("a$1b$0c", "abc", "1@1..1 0@2..2"),
        ("${2}x${1}", "x", "1@1..1 2@0..0 0@1..1"),
        ("${10:a}${9:b}", "ab", "9@1..2 10@0..1 0@2..2"),
        ("<${1:div}></$1>$0", "<div></div>", "1@1..4,7..10 0@11..11"),
        ("$1 ${1:late}", "late late", "1@0..4,5..9 0@9..9"),
        ("${1:a ${2:b} c}", "a b c", "1@0..5 2@2..3 0@5..5"),
        ("${1:$2} ${2:x}", "x x", "1@0..1 2@0..1,2..3 0@3..3"),
        ("${0:done}", "done", "0@0..4"),
        ("${1|one,two|}!", "one!", "1@0..3 0@4..4"),
        ("🙂${1:हिंदी}é$0", "🙂हिंदीé", "1@4..19 0@21..21"),
        // Variables.
        ("$TM_FILENAME", "राम.ts", "0@12..12"),
        ("${TM_FILENAME:x}!", "राम.ts!", "0@13..13"),
        ("[$NO][${NO}][${NO:or $1}]", "[][][or ]", "1@8..8 0@9..9"),
        ("[${EMPTY:x}]", "[]", "0@2..2"),
        ("${TM_FILENAME/(.*)\\..+$/$1/}", "राम.ts", "0@12..12"),
        // Escapes.
        (r"\$1 \} \\ \n", r"$1 } \ \n", "0@9..9"),
        (r"${1:a\}b}", "a}b", "1@0..3 0@3..3"),
        // Transforms.
        (
            "${1:ab}${1/(.)/${1:/upcase}/g}",
            "abab",
            "1@0..2,2..4 0@4..4",
        ),
        (r"${1/a\/b/x}y/}!", "!", "1@0..0 0@1..1"),
    ] {
        let snippet = read(source);
        assert_eq!(snippet.text, text, "{source}");
        assert_eq!(stops(&snippet), expected, "{source}");
    }
}

#[test]
fn what_makes_no_sense_stays_as_it_is() {
    for text in [
        "$",
        "a $ b",
        "${",
        "${}",
        "${1",
        "${1:",
        "${1:abc",
        "${1:a${x",
        "${1|a,b",
        "${1|a,b}",
        "${1|a|b|}",
        "${x|a,b|}",
        "${1/a/b",
        "${1/a/b/g",
        "${1/a/b/ g}",
        "${1 }",
        "${-1}",
        "${1é}",
        "$99999999999",
        "${99999999999:a}",
        "}",
        "\\",
        "\\é",
        "$é",
    ] {
        assert_eq!(read(text).text, text);
        assert_eq!(read(text).stops.len(), 1, "{text}");
    }
    // What does make sense inside of it still counts.
    let snippet = read("${1:a ${2:b}");
    assert_eq!(snippet.text, "${1:a b");
    assert_eq!(stops(&snippet), "2@6..7 0@7..7");
}

#[test]
fn keeps_the_choices() {
    let snippet = read(r"${1|a\,b,c\|d,\\,|} $1");
    assert_eq!(snippet.stops[0].choices, ["a,b", "c|d", "\\", ""]);
    assert_eq!(snippet.text, "a,b a,b");
    assert_eq!(snippet.stops[0].ranges, [0..3, 4..7]);
    assert!(snippet.stops[1].choices.is_empty());
}

#[test]
fn a_stop_inside_itself_is_only_text() {
    for (source, text, expected) in [
        ("${1:a$1}", "a", "1@0..1 0@1..1"),
        ("${1:a${1:b}}", "ab", "1@0..2 0@2..2"),
    ] {
        let snippet = read(source);
        assert_eq!(snippet.text, text);
        assert_eq!(stops(&snippet), expected);
    }
    read("${1:$2}${2:$1}$1$2");
}

#[test]
fn hostile_snippets_end_soon() {
    let deep = "${1:".repeat(20_000);
    assert_eq!(read(&deep).text, deep);
    read(&format!("{deep}{}", "}".repeat(20_000)));

    let doubling: String = (1..60)
        .map(|n| format!("${{{n}:${}${}}}", n + 1, n + 1))
        .collect();
    read(&doubling);
    let long = read(&format!("{doubling}${{60:x}}"));
    assert!(long.text.len() < 2 * MAX_REPEATED);

    let chain: String = (1..20_000)
        .map(|n| format!("${{{n}:${}}}", n + 1))
        .collect();
    read(&chain);
}

/// Every short text made of the characters that mean something.
#[test]
fn no_short_text_panics() {
    let parts = ["$", "{", "}", "1", "x", ":", "|", ",", "/", "\\", "é"];
    for number in 0..parts.len().pow(4) {
        let mut left = number;
        let mut text = String::from("${1");
        for _ in 0..4 {
            text.push_str(parts[left % parts.len()]);
            left /= parts.len();
        }
        for text in [&text[..], &text[3..]] {
            let snippet = indent(read(text), "  ", " ");
            assert_eq!(snippet.stops.last().unwrap().number, 0);
            for range in snippet.stops.iter().flat_map(|stop| &stop.ranges) {
                assert!(snippet.text.get(range.clone()).is_some(), "{text}");
            }
        }
    }
}

#[test]
fn indents_later_lines_and_moves_the_stops() {
    let source = "if ${1:x} {\n\t$0\n}\t${2:é\n}$2";
    let snippet = indent(read(source), "  ", "    ");
    assert_eq!(snippet.text, "if x {\n      \n  }    é\n  é\n  ");
    assert_eq!(stops(&snippet), "1@3..4 2@21..26,26..31 0@13..13");

    let tabs = indent(read("a\n\tb$1"), "\t", "\t");
    assert_eq!(tabs.text, "a\n\t\tb");
    assert_eq!(stops(&tabs), "1@5..5 0@5..5");
}

#[test]
fn line_endings_follow_the_file() {
    for source in ["a\n$1b", "a\r\n$1b"] {
        let snippet = end_lines_with(read(source), "\r\n");
        assert_eq!(snippet.text, "a\r\nb");
        assert_eq!(stops(&snippet), "1@3..3 0@4..4");
        assert_eq!(end_lines_with(read(source), "\n").text, "a\nb");
    }
}
