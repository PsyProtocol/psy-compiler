use psy_ast::Location;
use tower_lsp::lsp_types::{Position, Range};
use unicode_segmentation::UnicodeSegmentation;

/// Returns a string from a range of human characters (graphemes). Respects
/// unicode.
pub fn str_range(s: &str, range: &std::ops::Range<usize>) -> String {
    s.graphemes(true).skip(range.start).take(range.len()).collect()
}

pub fn offset_to_position(offset: usize, text: &str) -> Position {
    let mut line = 0u32;
    let mut character = 0u32;

    // Parser locations are UTF-8 byte offsets, while LSP positions use
    // UTF-16 code units. Stop at a character boundary and clamp offsets
    // beyond EOF so diagnostics never point back to column zero.
    for (byte_index, ch) in text.char_indices() {
        if byte_index >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            character = 0;
        } else {
            character += ch.len_utf16() as u32;
        }
    }

    Position { line, character }
}

pub fn end_position(text: &str) -> Position {
    offset_to_position(text.len(), text)
}

pub fn position_to_byte_offset(text: &str, position: Position) -> usize {
    let mut line = 0u32;
    let mut character = 0u32;

    for (byte_index, ch) in text.char_indices() {
        if line == position.line && character >= position.character {
            return byte_index;
        }
        if ch == '\n' {
            if line == position.line {
                return byte_index;
            }
            line += 1;
            character = 0;
            continue;
        }
        if ch == '\r' && line == position.line && text[byte_index..].starts_with("\r\n") {
            return byte_index;
        }
        if line == position.line {
            let next_character = character + ch.len_utf16() as u32;
            if next_character > position.character {
                return byte_index;
            }
            character = next_character;
        }
    }

    text.len()
}

pub fn span_to_range(location: &Location, source: &str) -> Range {
    Range {
        start: offset_to_position(location.start, source),
        end: offset_to_position(location.end, source),
    }
}

#[cfg(test)]
mod tests {
    use psy_common::FileId;

    use super::*;

    #[test]
    fn str_range_uses_grapheme_indices() {
        assert_eq!(str_range("a👨‍👩‍👧‍👦éz", &(1..3)), "👨‍👩‍👧‍👦é");
        assert_eq!(str_range("", &(0..0)), "");
        assert_eq!(str_range("abc", &(1..10)), "bc");
        assert_eq!(str_range("abc", &(5..8)), "");
    }

    #[test]
    fn span_to_range_converts_byte_offsets_to_utf16_positions() {
        let source = "a😀b\n中z";
        let start = source.find('b').unwrap();
        let end = source.find('z').unwrap();
        let range = span_to_range(&Location::new(FileId(0), start, end), source);

        assert_eq!(range.start, Position::new(0, 3));
        assert_eq!(range.end, Position::new(1, 1));
    }

    #[test]
    fn span_to_range_handles_eof_and_clamps_past_eof() {
        let source = "first\nlast";
        let eof = source.len();
        let range = span_to_range(&Location::new(FileId(0), eof, eof + 20), source);

        assert_eq!(range.start, Position::new(1, 4));
        assert_eq!(range.end, Position::new(1, 4));
    }

    #[test]
    fn end_position_handles_empty_newlines_crlf_and_utf16() {
        assert_eq!(end_position(""), Position::new(0, 0));
        assert_eq!(end_position("fn main() {}"), Position::new(0, 12));
        assert_eq!(end_position("fn main() {}\n"), Position::new(1, 0));
        assert_eq!(end_position("first\nlast"), Position::new(1, 4));
        assert_eq!(end_position("first\nlast\n"), Position::new(2, 0));
        assert_eq!(end_position("ab\r\ncd"), Position::new(1, 2));
        assert_eq!(end_position("ab\r\n"), Position::new(1, 0));
        assert_eq!(end_position("a😀b\n中z"), Position::new(1, 2));
        assert_eq!(end_position("😀\n🚀"), Position::new(1, 2));
    }

    #[test]
    fn position_to_byte_offset_handles_utf16_clamping_and_round_trips() {
        let text = "a😀b\n中z\n";
        assert_eq!(position_to_byte_offset("", Position::new(0, 0)), 0);
        assert_eq!(position_to_byte_offset(text, Position::new(0, 2)), text.find('😀').unwrap());
        assert_eq!(position_to_byte_offset(text, Position::new(0, 3)), text.find('b').unwrap());
        assert_eq!(position_to_byte_offset(text, Position::new(0, 99)), text.find('\n').unwrap());
        assert_eq!(position_to_byte_offset(text, Position::new(1, 0)), text.find('中').unwrap());
        assert_eq!(position_to_byte_offset(text, Position::new(1, 1)), text.find('z').unwrap());
        assert_eq!(position_to_byte_offset(text, Position::new(5, 0)), text.len());

        for (byte_index, _) in text.char_indices() {
            assert_eq!(position_to_byte_offset(text, offset_to_position(byte_index, text)), byte_index);
        }
        assert_eq!(position_to_byte_offset(text, end_position(text)), text.len());
    }

    #[test]
    fn position_to_byte_offset_clamps_crlf_over_column_before_cr() {
        let text = "ab\r\ncd\r\n";
        let first_cr = text.find('\r').unwrap();
        let second_cr = text.rfind('\r').unwrap();
        assert_eq!(position_to_byte_offset(text, Position::new(0, 2)), first_cr);
        assert_eq!(position_to_byte_offset(text, Position::new(0, 3)), first_cr);
        assert_eq!(position_to_byte_offset(text, Position::new(0, 99)), first_cr);
        assert_eq!(position_to_byte_offset(text, Position::new(1, 0)), text.find('c').unwrap());
        assert_eq!(position_to_byte_offset(text, Position::new(1, 99)), second_cr);
        assert_eq!(position_to_byte_offset(text, Position::new(2, 0)), text.len());
        assert_eq!(position_to_byte_offset("a😀\r\nc", Position::new(0, 99)), "a😀".len());
    }
}
