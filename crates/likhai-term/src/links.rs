//! Finds what can be opened in a line of a terminal.

use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    Url(String),
    /// Something that looks like a file, which may not exist.
    File {
        path: String,
        line: Option<u32>,
        column: Option<u32>,
    },
}

/// The link at a character of a line, and the characters it covers.
pub(crate) fn at(chars: &[char], column: usize) -> Option<(Range<usize>, Link)> {
    if column >= chars.len() || !in_link(chars[column]) {
        return None;
    }
    let mut start = column;
    while start > 0 && in_link(chars[start - 1]) {
        start -= 1;
    }
    let mut end = column + 1;
    while end < chars.len() && in_link(chars[end]) {
        end += 1;
    }
    // `see (https://x.y/a).` and `"src/a.rs",` have more around them than the
    // link. A bracket stays when the link itself opened it.
    while start < end && matches!(chars[start], '(' | '[' | '{' | '\'' | '"' | '`' | '<' | '=') {
        start += 1;
    }
    while end > start {
        let last = chars[end - 1];
        let opened = |open: char, close: char| {
            let count = |c| chars[start..end].iter().filter(|x| **x == c).count();
            last == close && count(open) >= count(close)
        };
        let keep = !matches!(
            last,
            ')' | ']' | '}' | '\'' | '"' | '`' | '>' | '.' | ',' | ';' | ':' | '!' | '?'
        ) || opened('(', ')')
            || opened('[', ']');
        if keep {
            break;
        }
        end -= 1;
    }
    if !(start..end).contains(&column) {
        return None;
    }
    let text: String = chars[start..end].iter().collect();
    // The Mac would start an app that such an address names, so it only counts
    // as a file to look at.
    if let Some(at) = text.find("file://") {
        let skipped = text[..at].chars().count();
        let range = start + skipped..end;
        let after = &text[at + "file://".len()..];
        let path = &after[after.find('/')?..];
        return range
            .contains(&column)
            .then(|| file(&decoded(path)))
            .flatten()
            .map(|link| (range, link));
    }
    if let Some(at) = ["https://", "http://"]
        .iter()
        .find_map(|scheme| text.find(scheme))
    {
        let skipped = text[..at].chars().count();
        let range = start + skipped..end;
        return range
            .contains(&column)
            .then(|| (range, Link::Url(text[at..].to_string())));
    }
    file(&text).map(|link| (start..end, link))
}

/// `%20` as the space it stands for.
fn decoded(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let code = after
            .get(..2)
            .filter(|_| *first == b'%')
            .and_then(|two| std::str::from_utf8(two).ok())
            .filter(|two| two.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|two| u8::from_str_radix(two, 16).ok());
        bytes.push(code.unwrap_or(*first));
        rest = if code.is_some() { &after[2..] } else { after };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn in_link(c: char) -> bool {
    !c.is_whitespace() && !c.is_control() && !matches!(c, '│' | '─' | '┃' | '╭' | '╰' | '●' | '⎿')
}

/// `src/main.rs`, `src/main.rs:12`, `src/main.rs:12:5` or `a.ts(12,5)`.
fn file(text: &str) -> Option<Link> {
    let (path, line, column) = if let Some((path, place)) = text
        .strip_suffix(')')
        .and_then(|text| text.rsplit_once('('))
        .filter(|(_, place)| place.starts_with(|c: char| c.is_ascii_digit()))
    {
        let mut numbers = place.split(',').map(|n| n.trim().parse().ok());
        (path, numbers.next().flatten(), numbers.next().flatten())
    } else {
        let mut parts = text.splitn(4, ':');
        let path = parts.next()?;
        let mut number = || {
            parts
                .next()
                .and_then(|part| part.parse::<u32>().ok())
                .filter(|n| *n > 0)
        };
        let line = number();
        (path, line, line.and_then(|_| number()))
    };
    let name = path.rsplit('/').next()?;
    let extension = name.rsplit_once('.').is_some_and(|(stem, end)| {
        !stem.is_empty()
            && (1..=8).contains(&end.len())
            && end.chars().all(|c| c.is_ascii_alphanumeric())
            && end.chars().any(|c| c.is_ascii_alphabetic())
    });
    // Without a line number, a word has to look like a path.
    let likely = (extension && (path.contains('/') || line.is_some()))
        || (path.starts_with(['/', '~']) && path.len() > 1)
        || path.starts_with("./")
        || path.starts_with("../");
    (likely && !name.is_empty()).then(|| Link::File {
        path: path.to_string(),
        line,
        column,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Option<(String, Link)> {
        let column = text.chars().position(|c| c == '|').unwrap();
        let chars: Vec<char> = text.chars().filter(|c| *c != '|').collect();
        let (range, link) = at(&chars, column)?;
        Some((chars[range].iter().collect(), link))
    }

    fn file(path: &str, line: Option<u32>, column: Option<u32>) -> Link {
        Link::File {
            path: path.into(),
            line,
            column,
        }
    }

    #[test]
    fn finds_addresses_without_what_is_around_them() {
        for (text, expected) in [
            ("see (https://a.b/|c).", "https://a.b/c"),
            (
                "https://en.wikipedia.org/wiki/A_(|b) x",
                "https://en.wikipedia.org/wiki/A_(b)",
            ),
            (
                "url=http://localhost:5|173/?a=b,",
                "http://localhost:5173/?a=b",
            ),
            ("\"https://x.|y\"", "https://x.y"),
        ] {
            assert_eq!(
                found(text),
                Some((expected.into(), Link::Url(expected.into()))),
                "{text}"
            );
        }
    }

    #[test]
    fn finds_files_with_their_line() {
        for (text, link) in [
            (
                "  --> src/ma|in.rs:12:5",
                file("src/main.rs", Some(12), Some(5)),
            ),
            ("main.rs:|7: warning", file("main.rs", Some(7), None)),
            (
                "at src/a.ts(|3,14): error",
                file("src/a.ts", Some(3), Some(14)),
            ),
            ("~/no|tes", file("~/notes", None, None)),
            ("a `./run|.sh` b", file("./run.sh", None, None)),
        ] {
            assert_eq!(found(text).map(|(_, link)| link), Some(link), "{text}");
        }
    }

    #[test]
    fn a_file_address_is_never_for_the_mac_to_open() {
        for (text, path) in [
            (
                "file:///Applications/Cal|culator.app",
                "/Applications/Calculator.app",
            ),
            (
                "see file://mac.local/tmp/a%20b|.command",
                "/tmp/a b.command",
            ),
            ("x=file:///tmp/1%|zz%C3%A9.txt", "/tmp/1%zzé.txt"),
        ] {
            assert_eq!(
                found(text).map(|(_, link)| link),
                Some(file(path, None, None))
            );
        }
        assert_eq!(found("file://|"), None);
    }

    #[test]
    fn leaves_ordinary_words_alone() {
        for text in [
            "he|llo",
            "a| b",
            "1.|5",
            "version 1.2.|3",
            "10:3|0",
            "foo.b|ar",
            "and/|or",
            "|/",
        ] {
            assert_eq!(found(text), None, "{text}");
        }
    }
}
