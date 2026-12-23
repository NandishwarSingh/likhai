//! Places in a text. A language server counts the letters of a line in one
//! way and the editor in another.

use gpui_kit::component::input::{Position, Rope, RopeExt as _};
use likhai_lsp::edits::Encoding;

/// The byte that a server's place stands for. One that isn't in the text means
/// the end of its line or of the text.
pub fn from_server(text: &Rope, place: Position, encoding: Encoding) -> usize {
    let row = place.line as usize;
    if row >= text.lines_len() {
        return text.len();
    }
    let line = text.slice_line(row);
    let column = place.character as usize;
    let column = match encoding {
        Encoding::Utf8 => line.floor_char_boundary(column.min(line.len())),
        Encoding::Utf16 => line.utf16_to_byte_idx(column.min(line.len_utf16())),
    };
    text.line_start_offset(row) + column
}

pub fn to_server(text: &Rope, offset: usize, encoding: Encoding) -> Position {
    let point = text.offset_to_point(offset);
    let column = match encoding {
        Encoding::Utf8 => point.column,
        Encoding::Utf16 => text.slice_line(point.row).byte_to_utf16_idx(point.column),
    };
    let number = |number| u32::try_from(number).unwrap_or(u32::MAX);
    Position::new(number(point.row), number(column))
}

#[cfg(test)]
mod tests {
    use super::{Encoding, Position, Rope, from_server, to_server};

    #[test]
    fn columns_count_what_the_server_counts() {
        let text = Rope::from("ab\naé\u{1F600}b\n");
        // The b after a letter of two bytes and one of four.
        let b = 3 + 1 + 2 + 4;
        assert_eq!(to_server(&text, b, Encoding::Utf8), Position::new(1, 7));
        assert_eq!(to_server(&text, b, Encoding::Utf16), Position::new(1, 4));
        for encoding in [Encoding::Utf8, Encoding::Utf16] {
            for offset in [0, 1, 2, 3, 4, 6, 10, 11, 12] {
                let place = to_server(&text, offset, encoding);
                assert_eq!(from_server(&text, place, encoding), offset);
            }
            let past = |line, column| from_server(&text, Position::new(line, column), encoding);
            assert_eq!((past(0, 99), past(1, 99)), (2, 11));
            assert_eq!((past(2, 0), past(2, 5), past(9, 0)), (12, 12, 12));
        }
        // Inside of a letter is its start.
        assert_eq!(from_server(&text, Position::new(1, 2), Encoding::Utf8), 4);
    }
}
