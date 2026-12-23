//! The pieces of a change between two texts, and putting one piece back.
//!
//! Everything here works on whole lines and keeps the line ends, so joining
//! the pieces with the lines between them gives back both files byte for byte.

use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::time::{Duration, Instant};

use similar::{Algorithm, DiffOp, capture_diff_deadline};

/// One piece of a change: the lines it took out and the lines it put in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// Hash of the piece's texts and the lines around it.
    pub id: u64,
    /// The lines this piece takes out of the old text.
    pub old_lines: Range<usize>,
    /// The lines this piece puts into the new text.
    pub new_lines: Range<usize>,
    pub old_text: String,
    pub new_text: String,
    around: Around,
}

impl Hunk {
    /// The new text's lines right above the piece, nearest first.
    pub fn above(&self) -> &[String] {
        &self.around.new_before
    }

    /// The new text's lines right below it.
    pub fn below(&self) -> &[String] {
        &self.around.new_after
    }
}

/// The lines next to a piece, nearest first, on both sides of the change. A
/// neighbour that was put back reads like the old text again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Around {
    old_before: Vec<String>,
    new_before: Vec<String>,
    old_after: Vec<String>,
    new_after: Vec<String>,
}

/// Why a piece could not be put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoError {
    /// No piece with this id exists between the two texts.
    UnknownHunk,
    /// The piece is no longer in the file.
    NotFound,
    /// Two places match equally well, so nothing was changed.
    Ambiguous,
}

impl fmt::Display for UndoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            UndoError::UnknownHunk => "no such piece in this change",
            UndoError::NotFound => "the piece is no longer in the file",
            UndoError::Ambiguous => "the piece is in two places at once",
        };
        f.write_str(text)
    }
}

impl std::error::Error for UndoError {}

/// Lines of context hashed into an id.
const CONTEXT: usize = 3;
/// Most context an id may use before identical pieces are numbered instead.
const MAX_CONTEXT: usize = 8;
/// Above this much work the diff stops being fine grained.
const WORK_LIMIT: usize = 200_000_000;
/// How long the diff may run before it falls back to coarser pieces.
const DIFF_BUDGET: Duration = Duration::from_millis(700);

/// Splits a change into pieces.
pub fn hunks(old: &str, new: &str) -> Vec<Hunk> {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let mut pieces: Vec<Hunk> = Vec::new();
    let mut open: Option<(Range<usize>, Range<usize>)> = None;

    for op in diff_ops(&old_lines, &new_lines) {
        if matches!(op, DiffOp::Equal { .. }) {
            if let Some((old_range, new_range)) = open.take() {
                pieces.push(piece(&old_lines, &new_lines, old_range, new_range));
            }
            continue;
        }
        let (old_range, new_range) = (op.old_range(), op.new_range());
        open = Some(match open {
            Some((o, n)) => (o.start..old_range.end, n.start..new_range.end),
            None => (old_range, new_range),
        });
    }
    if let Some((old_range, new_range)) = open {
        pieces.push(piece(&old_lines, &new_lines, old_range, new_range));
    }

    let ids = piece_ids(&pieces, &new_lines);
    for (piece, id) in pieces.iter_mut().zip(ids) {
        piece.id = id;
    }
    pieces
}

/// Puts one piece back, leaving every other piece as it is in `new`.
pub fn undo(old: &str, new: &str, id: u64) -> Result<String, UndoError> {
    let piece = hunks(old, new)
        .into_iter()
        .find(|hunk| hunk.id == id)
        .ok_or(UndoError::UnknownHunk)?;
    let new_lines = split_lines(new);
    let start = offset_of(&new_lines, piece.new_lines.start);
    let end = offset_of(&new_lines, piece.new_lines.end);
    Ok(splice(new, start, end, &piece.old_text))
}

/// Puts one piece back in a file that was edited by hand after the change.
///
/// The piece is looked for by its exact `new_text`, or, when it only deleted
/// lines, by the lines around the gap. The place whose surroundings look most
/// like the piece's own wins. Two that look the same and are equally near are
/// refused, and nothing is changed.
pub fn undo_in_edited(hunk: &Hunk, current: &str) -> Result<String, UndoError> {
    let lines = split_lines(current);
    let index = place(hunk, &lines)?;
    let start = offset_of(&lines, index);
    Ok(splice(
        current,
        start,
        start + hunk.new_text.len(),
        &hunk.old_text,
    ))
}

/// The line a piece starts at in a file edited by hand.
fn place(hunk: &Hunk, lines: &[&str]) -> Result<usize, UndoError> {
    let piece = split_lines(&hunk.new_text);
    let mut candidates: Vec<(usize, usize)> = Vec::new();
    for index in 0..=lines.len().saturating_sub(piece.len()) {
        if !lines[index..].starts_with(&piece) {
            continue;
        }
        let before: Vec<&str> = lines[..index].iter().rev().take(CONTEXT).copied().collect();
        let after: Vec<&str> = lines[index + piece.len()..]
            .iter()
            .take(CONTEXT)
            .copied()
            .collect();
        let around = &hunk.around;
        let above = alike(&around.old_before, &before).max(alike(&around.new_before, &before));
        let below = alike(&around.old_after, &after).max(alike(&around.new_after, &after));
        // A gap has nothing of its own to recognise, so its neighbours have to
        // match: both of them, or one with another line behind it.
        if piece.is_empty() && (above == 0 || below == 0) && above + below < 2 {
            continue;
        }
        candidates.push((above + below, index));
    }
    let best = candidates
        .iter()
        .map(|c| c.0)
        .max()
        .ok_or(UndoError::NotFound)?;
    let distance = |index: usize| index.abs_diff(hunk.new_lines.start);
    let mut nearest = candidates
        .iter()
        .filter(|c| c.0 == best)
        .map(|c| c.1)
        .collect::<Vec<_>>();
    nearest.sort_by_key(|index| distance(*index));
    match nearest[..] {
        [first, second, ..] if distance(first) == distance(second) => Err(UndoError::Ambiguous),
        [first, ..] => Ok(first),
        [] => Err(UndoError::NotFound),
    }
}

/// How many lines next to a piece are still there, counted outwards until the
/// first that isn't. Reaching the end of the file together counts as a line.
fn alike(known: &[String], found: &[&str]) -> usize {
    let same = known.iter().zip(found).take_while(|(a, b)| a == *b).count();
    let both_end = known.len() < CONTEXT && same == known.len() && same == found.len();
    same + usize::from(both_end)
}

fn split_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

fn offset_of(lines: &[&str], index: usize) -> usize {
    lines[..index].iter().map(|line| line.len()).sum()
}

fn splice(text: &str, start: usize, end: usize, with: &str) -> String {
    let mut out = String::with_capacity(text.len() + with.len());
    out.push_str(&text[..start]);
    out.push_str(with);
    out.push_str(&text[end..]);
    out
}

fn piece(
    old_lines: &[&str],
    new_lines: &[&str],
    old_range: Range<usize>,
    new_range: Range<usize>,
) -> Hunk {
    let above = |lines: &[&str], end: usize| {
        let near = lines[..end].iter().rev().take(CONTEXT);
        near.map(|l| (*l).to_owned()).collect()
    };
    let below = |lines: &[&str], start: usize| {
        let near = lines[start..].iter().take(CONTEXT);
        near.map(|l| (*l).to_owned()).collect()
    };
    Hunk {
        id: 0,
        around: Around {
            old_before: above(old_lines, old_range.start),
            new_before: above(new_lines, new_range.start),
            old_after: below(old_lines, old_range.end),
            new_after: below(new_lines, new_range.end),
        },
        old_lines: old_range.clone(),
        new_lines: new_range.clone(),
        old_text: old_lines[old_range].concat(),
        new_text: new_lines[new_range].concat(),
    }
}

/// Diffs two files line by line.
///
/// The shared first and last lines are cut off first, which keeps a small
/// edit in a big file cheap. What is left is diffed with a deadline, and a
/// file pair too far apart to be worth it becomes a single piece.
fn diff_ops(old: &[&str], new: &[&str]) -> Vec<DiffOp> {
    let mut start = 0;
    while start < old.len() && start < new.len() && old[start] == new[start] {
        start += 1;
    }
    let mut old_end = old.len();
    let mut new_end = new.len();
    while old_end > start && new_end > start && old[old_end - 1] == new[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let mut ops = Vec::new();
    if start > 0 {
        ops.push(DiffOp::Equal {
            old_index: 0,
            new_index: 0,
            len: start,
        });
    }
    let old_len = old_end - start;
    let new_len = new_end - start;
    if old_len > 0 || new_len > 0 {
        let work = (old_len + new_len).saturating_mul(old_len + new_len);
        if work > WORK_LIMIT {
            ops.push(coarse_op(start, old_len, new_len));
        } else {
            let deadline = Instant::now() + DIFF_BUDGET;
            ops.extend(capture_diff_deadline(
                Algorithm::Myers,
                old,
                start..old_end,
                new,
                start..new_end,
                Some(deadline),
            ));
        }
    }
    if old_end < old.len() {
        ops.push(DiffOp::Equal {
            old_index: old_end,
            new_index: new_end,
            len: old.len() - old_end,
        });
    }
    ops
}

fn coarse_op(at: usize, old_len: usize, new_len: usize) -> DiffOp {
    if old_len == 0 {
        DiffOp::Insert {
            old_index: at,
            new_index: at,
            new_len,
        }
    } else if new_len == 0 {
        DiffOp::Delete {
            old_index: at,
            old_len,
            new_index: at,
        }
    } else {
        DiffOp::Replace {
            old_index: at,
            old_len,
            new_index: at,
            new_len,
        }
    }
}

/// Ids for the pieces of one file.
///
/// An id covers the piece's texts and the lines around it, so a piece keeps
/// its id when lines are added somewhere else. Pieces that still come out the
/// same take in more context, and are numbered only if that is not enough.
fn piece_ids(pieces: &[Hunk], new_lines: &[&str]) -> Vec<u64> {
    let mut ids: Vec<u64> = pieces
        .iter()
        .map(|piece| id_with_context(piece, new_lines, CONTEXT))
        .collect();
    let mut radius = CONTEXT;
    loop {
        let repeats = repeated(&ids);
        if repeats.is_empty() {
            return ids;
        }
        radius += 1;
        if radius > MAX_CONTEXT {
            break;
        }
        for (index, piece) in pieces.iter().enumerate() {
            if repeats.contains(&index) {
                ids[index] = id_with_context(piece, new_lines, radius);
            }
        }
    }

    let mut seen: HashMap<u64, u64> = HashMap::new();
    for id in ids.iter_mut() {
        let count = seen.entry(*id).or_insert(0);
        *id = mix(*id, *count);
        *count += 1;
    }
    ids
}

fn repeated(ids: &[u64]) -> Vec<usize> {
    let mut counts: HashMap<u64, usize> = HashMap::new();
    for id in ids {
        *counts.entry(*id).or_insert(0) += 1;
    }
    (0..ids.len())
        .filter(|index| counts[&ids[*index]] > 1)
        .collect()
}

fn id_with_context(piece: &Hunk, new_lines: &[&str], radius: usize) -> u64 {
    let start = piece.new_lines.start;
    let end = piece.new_lines.end;
    let before = &new_lines[start.saturating_sub(radius)..start];
    let after = &new_lines[end..(end + radius).min(new_lines.len())];
    piece_id(&piece.old_text, &piece.new_text, before, after)
}

fn piece_id(old_text: &str, new_text: &str, before: &[&str], after: &[&str]) -> u64 {
    let mut hash = Hasher::new();
    hash.add(b"likhai hunk");
    hash.add_text(old_text);
    hash.add_text(new_text);
    hash.add(b"before");
    for line in before {
        hash.add_text(line);
    }
    hash.add(b"after");
    for line in after {
        hash.add_text(line);
    }
    hash.finish()
}

/// FNV-1a with a final mix, so ids are the same on every run.
struct Hasher(u64);

impl Hasher {
    fn new() -> Self {
        Hasher(0xcbf2_9ce4_8422_2325)
    }

    fn add(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn add_text(&mut self, text: &str) {
        self.add(&(text.len() as u64).to_le_bytes());
        self.add(text.as_bytes());
    }

    fn finish(self) -> u64 {
        mix(self.0, 0)
    }
}

fn mix(value: u64, salt: u64) -> u64 {
    let mut z = value.wrapping_add(salt).wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small xorshift, so the rounds are the same on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }
    }

    /// Puts the pieces back between the lines they left alone.
    fn rebuild(text: &str, pieces: impl Iterator<Item = (Range<usize>, String)>) -> String {
        let lines = split_lines(text);
        let mut out = String::new();
        let mut at = 0;
        for (range, piece_text) in pieces {
            out.push_str(&lines[at..range.start].concat());
            out.push_str(&piece_text);
            at = range.end;
        }
        out.push_str(&lines[at..].concat());
        out
    }

    fn old_from(text: &str, pieces: &[Hunk]) -> String {
        rebuild(
            text,
            pieces
                .iter()
                .map(|hunk| (hunk.old_lines.clone(), hunk.old_text.clone())),
        )
    }

    fn new_from(text: &str, pieces: &[Hunk]) -> String {
        rebuild(
            text,
            pieces
                .iter()
                .map(|hunk| (hunk.new_lines.clone(), hunk.new_text.clone())),
        )
    }

    #[test]
    fn joining_the_pieces_gives_back_both_files() {
        let old = "one\ntwo\nthree\nfour\n";
        let new = "one\ntwo and a half\nthree\nfour\nfive\n";
        let pieces = hunks(old, new);
        assert_eq!(old_from(old, &pieces), old);
        assert_eq!(new_from(new, &pieces), new);
    }

    #[test]
    fn crlf_line_ends_are_kept() {
        let old = "one\r\ntwo\r\nthree\r\n";
        let new = "one\r\ntwo\r\nthree and more\r\n";
        let pieces = hunks(old, new);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].old_text, "three\r\n");
        assert_eq!(pieces[0].new_text, "three and more\r\n");
        assert_eq!(undo(old, new, pieces[0].id).unwrap(), old);
    }

    #[test]
    fn a_missing_last_newline_is_a_change_of_its_own() {
        let old = "one\ntwo";
        let new = "one\ntwo\n";
        let pieces = hunks(old, new);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].old_text, "two");
        assert_eq!(pieces[0].new_text, "two\n");
        assert_eq!(undo(old, new, pieces[0].id).unwrap(), old);
    }

    #[test]
    fn empty_to_something_and_back() {
        let new = "one\ntwo\n";
        let pieces = hunks("", new);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].old_lines, 0..0);
        assert_eq!(pieces[0].new_text, new);
        assert_eq!(undo("", new, pieces[0].id).unwrap(), "");

        let back = hunks(new, "");
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].new_lines, 0..0);
        assert_eq!(undo(new, "", back[0].id).unwrap(), new);
    }

    #[test]
    fn two_empty_files_have_no_pieces() {
        assert!(hunks("", "").is_empty());
        assert!(hunks("same\n", "same\n").is_empty());
    }

    #[test]
    fn repeated_blocks_are_separate_pieces_with_their_own_ids() {
        let old = "start\nblock\nend\nblock\nend\n";
        let new = "start\nblock changed\nend\nblock changed\nend\n";
        let pieces = hunks(old, new);
        assert_eq!(pieces.len(), 2);
        assert_ne!(pieces[0].id, pieces[1].id);
        assert_eq!(pieces[0].old_text, "block\n");
        assert_eq!(pieces[1].old_text, "block\n");
    }

    #[test]
    fn identical_pieces_in_the_same_surroundings_still_differ() {
        let old = "a\nb\nx\ny\na\nb\nx\ny\n";
        let new = "a\nb\nz\ny\na\nb\nz\ny\n";
        let pieces = hunks(old, new);
        assert_eq!(pieces.len(), 2);
        assert_ne!(pieces[0].id, pieces[1].id);
    }

    #[test]
    fn a_piece_keeps_its_id_when_lines_are_added_elsewhere() {
        // Its id covers three lines on each side, so "elsewhere" is past those.
        let old = "zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\n";
        let new = "zero\none\ntwo\nthree changed\nfour\nfive\nsix\nseven\n";
        let before = hunks(old, new);
        assert_eq!(before.len(), 1);

        let later = format!("{new}eight\nnine\n");
        let after = hunks(old, &later);
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].id, before[0].id);

        let above = format!("minus one\n{new}");
        let after = hunks(old, &above);
        assert_eq!(after.len(), 2);
        assert_eq!(after[1].id, before[0].id);
    }

    #[test]
    fn unicode_survives() {
        let old = "नमस्ते\nlikhai\n";
        let new = "नमस्ते\nलिखाई\n";
        let pieces = hunks(old, new);
        assert_eq!(pieces[0].new_text, "लिखाई\n");
        assert_eq!(undo(old, new, pieces[0].id).unwrap(), old);
    }

    #[test]
    fn undoing_one_piece_leaves_the_others() {
        let old = "a\nb\nc\nd\ne\nf\ng\n";
        let new = "a\nB\nc\nd\ne\nF\ng\n";
        let pieces = hunks(old, new);
        assert_eq!(pieces.len(), 2);
        let undone = undo(old, new, pieces[0].id).unwrap();
        assert_eq!(undone, "a\nb\nc\nd\ne\nF\ng\n");
        assert!(undone.contains(&pieces[1].new_text));
        let both = undo(old, &undone, pieces[1].id).unwrap();
        assert_eq!(both, old);
    }

    #[test]
    fn an_unknown_id_is_refused() {
        assert_eq!(undo("a\n", "b\n", 42), Err(UndoError::UnknownHunk));
    }

    #[test]
    fn a_piece_can_be_put_back_in_a_file_edited_by_hand() {
        let old = "one\ntwo\nthree\nfour\nfive\n";
        let new = "one\ntwo\nTHREE\nfour\nfive\n";
        let piece = hunks(old, new).remove(0);
        let edited = format!("{new}six\nseven\n");
        let undone = undo_in_edited(&piece, &edited).unwrap();
        assert_eq!(undone, "one\ntwo\nthree\nfour\nfive\nsix\nseven\n");
    }

    #[test]
    fn a_deletion_can_be_put_back_in_a_file_edited_by_hand() {
        let old = "one\ntwo\nthree\nfour\nfive\n";
        let new = "one\ntwo\nfour\nfive\n";
        let piece = hunks(old, new).remove(0);
        assert_eq!(piece.new_text, "");
        let edited = format!("{new}six\n");
        let undone = undo_in_edited(&piece, &edited).unwrap();
        assert_eq!(undone, "one\ntwo\nthree\nfour\nfive\nsix\n");
    }

    #[test]
    fn a_piece_that_is_gone_is_refused() {
        let old = "one\ntwo\nthree\n";
        let new = "one\nTWO\nthree\n";
        let piece = hunks(old, new).remove(0);
        assert_eq!(
            undo_in_edited(&piece, "one\nthree\n"),
            Err(UndoError::NotFound)
        );
    }

    #[test]
    fn two_equally_near_places_are_refused() {
        let old = "a\nb\nc\n";
        let new = "a\nX\nb\nX\nc\n";
        let pieces = hunks(old, new);
        assert_eq!(pieces.len(), 2);
        // Both pieces read the same and sit the same distance from the middle.
        let same = Hunk {
            around: Around {
                old_before: vec!["gone\n".to_owned(); CONTEXT],
                new_before: vec!["gone\n".to_owned(); CONTEXT],
                old_after: vec!["gone\n".to_owned(); CONTEXT],
                new_after: vec!["gone\n".to_owned(); CONTEXT],
            },
            ..pieces[0].clone()
        };
        assert_eq!(
            undo_in_edited(&same, "X\nb\nX\n"),
            Err(UndoError::Ambiguous)
        );
    }

    #[test]
    fn the_nearest_place_wins_when_they_are_not_equally_near() {
        let old = "a\nb\nc\nd\n";
        let new = "a\nX\nb\nc\nX\nd\n";
        let pieces = hunks(old, new);
        assert_eq!(pieces.len(), 2);
        let first = undo_in_edited(&pieces[0], new).unwrap();
        assert_eq!(first, "a\nb\nc\nX\nd\n");
        let second = undo_in_edited(&pieces[1], new).unwrap();
        assert_eq!(second, "a\nX\nb\nc\nd\n");
    }

    #[test]
    fn surroundings_beat_nearness_after_lines_were_added_above() {
        let old = "fn a() {\n}\n\nfn b() {\n}\n";
        let new = "fn a() {\n    log();\n}\n\nfn b() {\n    log();\n}\n";
        let pieces = hunks(old, new);
        assert_eq!(pieces.len(), 2);
        // Four new lines put a() where b() used to be.
        let edited = format!("// 1\n// 2\n// 3\n// 4\n{new}");
        assert_eq!(
            undo_in_edited(&pieces[1], &edited).unwrap(),
            "// 1\n// 2\n// 3\n// 4\nfn a() {\n    log();\n}\n\nfn b() {\n}\n"
        );
    }

    #[test]
    fn a_deletion_whose_neighbours_are_gone_is_refused() {
        let piece = hunks("a\nb\nc\nd\ne\n", "a\nb\nd\ne\n").remove(0);
        assert_eq!(
            undo_in_edited(&piece, "x\ny\nz\n"),
            Err(UndoError::NotFound)
        );
    }

    #[test]
    fn two_unrelated_big_files_stay_under_two_seconds() {
        let old: String = (0..50_000).map(|i| format!("old line {i}\n")).collect();
        let new: String = (0..50_000).map(|i| format!("new line {i}\n")).collect();
        let started = Instant::now();
        let pieces = hunks(&old, &new);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!pieces.is_empty());
        assert_eq!(old_from(&old, &pieces), old);
        assert_eq!(new_from(&new, &pieces), new);
    }

    /// Two texts built from random edits, with line ends and a last newline
    /// that vary. Every line reads differently, so each piece can only be in
    /// one place and putting them back in any order has to give the old text.
    fn round(rng: &mut Rng, serial: &mut u64) -> (String, String) {
        let count = 1 + rng.below(12);
        let mut old_lines: Vec<String> = Vec::new();
        for _ in 0..count {
            *serial += 1;
            let end = if rng.below(3) == 0 { "\r\n" } else { "\n" };
            old_lines.push(format!("line {serial} {}{end}", rng.below(1000)));
        }

        let mut new_lines = old_lines.clone();
        for _ in 0..rng.below(4) {
            let at = rng.below(new_lines.len() + 1);
            *serial += 1;
            match rng.below(3) {
                0 => new_lines.insert(at, format!("added {serial}\n")),
                1 => {
                    if at < new_lines.len() {
                        new_lines.remove(at);
                    }
                }
                _ => {
                    if at < new_lines.len() {
                        new_lines[at] = format!("changed {serial}\n");
                    }
                }
            }
        }

        if rng.below(3) == 0 && !old_lines.is_empty() {
            let last = old_lines.len() - 1;
            old_lines[last] = old_lines[last].trim_end_matches(['\r', '\n']).to_string();
        }
        if rng.below(3) == 0 && !new_lines.is_empty() {
            let last = new_lines.len() - 1;
            new_lines[last] = new_lines[last].trim_end_matches(['\r', '\n']).to_string();
        }

        (old_lines.concat(), new_lines.concat())
    }

    #[test]
    fn random_changes_undo_piece_by_piece() {
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut serial = 0;
        for _ in 0..2000 {
            let (old, new) = round(&mut rng, &mut serial);
            let pieces = hunks(&old, &new);
            assert_eq!(old_from(&old, &pieces), old);
            assert_eq!(new_from(&new, &pieces), new);

            let mut order: Vec<usize> = (0..pieces.len()).collect();
            for index in (1..order.len()).rev() {
                let swap = rng.below(index + 1);
                order.swap(index, swap);
            }

            let mut current = new.clone();
            let mut waiting: Vec<usize> = order.clone();
            for picked in order {
                let undone = undo_in_edited(&pieces[picked], &current)
                    .expect("the piece is still in the file");
                waiting.retain(|index| *index != picked);
                for other in &waiting {
                    let piece = &pieces[*other];
                    if !piece.new_text.is_empty() {
                        assert!(
                            undone.contains(&piece.new_text),
                            "old {old:?}\nnew {new:?}\npicked {picked} {:?}\nother {other} {:?}\ncurrent {current:?}\nundone {undone:?}",
                            pieces[picked],
                            piece
                        );
                    }
                }
                current = undone;
            }
            assert_eq!(current, old);

            for piece in &pieces {
                let single = undo(&old, &new, piece.id).unwrap();
                for other in pieces.iter().filter(|other| other.id != piece.id) {
                    if !other.new_text.is_empty() {
                        assert!(single.contains(&other.new_text));
                    }
                }
            }
        }
    }
}
