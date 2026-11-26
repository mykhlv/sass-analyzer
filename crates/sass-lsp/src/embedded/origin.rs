use sass_parser::line_index::LineIndex;
use sass_parser::text_range::TextSize;
use tower_lsp_server::ls_types::{Position, Range};

use crate::convert::byte_to_lsp_pos;

/// Where a block's text starts in its host, as an LSP position. The text is one
/// contiguous slice of the host, so a position in the block and the same place in
/// the host differ by this alone: every line shifts down by `line`, and the first
/// line also shifts right by `character`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Origin {
    pub line: u32,
    /// In UTF-16 code units, as an LSP position counts.
    pub character: u32,
}

impl Origin {
    /// The origin of a block that starts at byte `offset` of `host_text`.
    pub(crate) fn at(host_text: &str, line_index: &LineIndex, offset: TextSize) -> Self {
        let (line, character) = byte_to_lsp_pos(host_text, line_index, offset);
        Self { line, character }
    }

    pub(crate) fn to_host(self, pos: Position) -> Position {
        let character = if pos.line == 0 {
            pos.character + self.character
        } else {
            pos.character
        };
        Position::new(pos.line + self.line, character)
    }

    /// `None` for a host position before the block's start. The block's end is
    /// not known here: a position past it maps to one past the block's text.
    pub(crate) fn to_local(self, pos: Position) -> Option<Position> {
        let line = pos.line.checked_sub(self.line)?;
        let character = if line == 0 {
            pos.character.checked_sub(self.character)?
        } else {
            pos.character
        };
        Some(Position::new(line, character))
    }

    pub(crate) fn range_to_host(self, range: Range) -> Range {
        Range::new(self.to_host(range.start), self.to_host(range.end))
    }

    pub(crate) fn range_to_local(self, range: Range) -> Option<Range> {
        Some(Range::new(
            self.to_local(range.start)?,
            self.to_local(range.end)?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::lsp_position_to_offset;

    fn pos(line: u32, character: u32) -> Position {
        Position::new(line, character)
    }

    /// The origin of the block that starts where `block` does in `host`.
    fn origin_of(host: &str, block: &str) -> (Origin, usize) {
        let start = host.find(block).expect("block not found in host");
        let line_index = LineIndex::new(host);
        #[allow(clippy::cast_possible_truncation)]
        let origin = Origin::at(host, &line_index, TextSize::from(start as u32));
        (origin, start)
    }

    /// Every position of `block` maps to the host position of the same byte, and
    /// back to itself.
    fn assert_maps_every_position(host: &str, block: &str) {
        let (origin, start) = origin_of(host, block);
        let host_index = LineIndex::new(host);
        let block_index = LineIndex::new(block);
        for (offset, _) in block.char_indices().chain([(block.len(), ' ')]) {
            // No position lies between the two bytes of a `\r\n`.
            if offset > 0 && block.as_bytes()[offset - 1..].starts_with(b"\r\n") {
                continue;
            }
            #[allow(clippy::cast_possible_truncation)]
            let (local, expected) = (
                byte_to_lsp_pos(block, &block_index, TextSize::from(offset as u32)),
                byte_to_lsp_pos(host, &host_index, TextSize::from((start + offset) as u32)),
            );
            let local = pos(local.0, local.1);
            let in_host = origin.to_host(local);
            assert_eq!(in_host, pos(expected.0, expected.1), "offset {offset}");
            assert_eq!(origin.to_local(in_host), Some(local), "offset {offset}");
            assert_eq!(
                lsp_position_to_offset(host, &host_index, in_host).map(usize::from),
                Some(start + offset),
                "offset {offset}"
            );
        }
    }

    #[test]
    fn block_on_its_own_line() {
        let block = ".a {\n  color: red;\n}\n";
        let host = format!("<template/>\n\n<style lang=\"scss\">\n{block}</style>\n");
        assert_eq!(
            origin_of(&host, block).0,
            Origin {
                line: 3,
                character: 0
            }
        );
        assert_maps_every_position(&host, block);
    }

    #[test]
    fn block_starting_mid_line() {
        let block = ".a {\n  color: red;\n}";
        let host = format!("<template/>\n<style lang=\"scss\">{block}</style>\n");
        assert_eq!(
            origin_of(&host, block).0,
            Origin {
                line: 1,
                character: 19
            }
        );
        assert_maps_every_position(&host, block);
    }

    #[test]
    fn mid_line_origin_shifts_the_first_line_only() {
        let origin = Origin {
            line: 4,
            character: 19,
        };
        assert_eq!(origin.to_host(pos(0, 0)), pos(4, 19));
        assert_eq!(origin.to_host(pos(0, 3)), pos(4, 22));
        assert_eq!(origin.to_host(pos(1, 3)), pos(5, 3));
        assert_eq!(origin.to_local(pos(4, 22)), Some(pos(0, 3)));
        assert_eq!(origin.to_local(pos(5, 3)), Some(pos(1, 3)));
        assert_eq!(origin.to_local(pos(5, 0)), Some(pos(1, 0)));
    }

    #[test]
    fn multibyte_characters_on_the_tag_line() {
        // `é` is 2 bytes and 1 UTF-16 unit, `😀` is 4 bytes and 2 units.
        let block = "$ключ: \"😀\";\n.a { b: $ключ }";
        let host = format!("<p>é😀</p><style lang=\"scss\" title=\"é😀\">{block}</style>");
        let (origin, start) = origin_of(&host, block);
        assert_eq!(start, 47);
        assert_eq!(
            origin,
            Origin {
                line: 0,
                character: 41
            }
        );
        assert_maps_every_position(&host, block);
    }

    #[test]
    fn crlf_and_lone_cr_line_breaks() {
        let block = ".a {\r\n  color: red;\r\n}\r\n";
        let host = format!("<template/>\r\n<style lang=\"scss\">\r\n{block}</style>\r\n");
        assert_eq!(
            origin_of(&host, block).0,
            Origin {
                line: 2,
                character: 0
            }
        );
        assert_maps_every_position(&host, block);

        let block = ".a {\r  color: red;\r}\r";
        let host = format!("<template/>\r<style lang=\"scss\">\r{block}</style>\r");
        assert_eq!(
            origin_of(&host, block).0,
            Origin {
                line: 2,
                character: 0
            }
        );
        assert_maps_every_position(&host, block);
    }

    #[test]
    fn standalone_document_is_the_zero_origin() {
        let origin = Origin::default();
        for p in [pos(0, 0), pos(0, 7), pos(3, 0), pos(3, 9)] {
            assert_eq!(origin.to_host(p), p);
            assert_eq!(origin.to_local(p), Some(p));
        }
    }

    #[test]
    fn position_before_the_block_has_no_local_position() {
        let origin = Origin {
            line: 4,
            character: 19,
        };
        assert_eq!(origin.to_local(pos(0, 0)), None);
        assert_eq!(origin.to_local(pos(3, 40)), None);
        assert_eq!(origin.to_local(pos(4, 0)), None);
        assert_eq!(origin.to_local(pos(4, 18)), None);
        assert_eq!(origin.to_local(pos(4, 19)), Some(pos(0, 0)));
    }

    #[test]
    fn ranges_map_both_ends() {
        let origin = Origin {
            line: 4,
            character: 19,
        };
        let local = Range::new(pos(0, 2), pos(2, 1));
        let host = Range::new(pos(4, 21), pos(6, 1));
        assert_eq!(origin.range_to_host(local), host);
        assert_eq!(origin.range_to_local(host), Some(local));
    }

    #[test]
    fn range_starting_before_the_block_has_no_local_range() {
        let origin = Origin {
            line: 4,
            character: 19,
        };
        assert_eq!(
            origin.range_to_local(Range::new(pos(4, 10), pos(4, 25))),
            None
        );
        assert_eq!(
            origin.range_to_local(Range::new(pos(2, 0), pos(6, 0))),
            None
        );
        assert_eq!(
            origin
                .range_to_local(Range::new(pos(4, 19), pos(4, 19)))
                .map(|r| r.start),
            Some(pos(0, 0))
        );
    }
}
