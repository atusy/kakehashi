//! Shared position/range translation helpers for host <-> virtual coordinate conversion.
//!
//! All translation functions use in-place `&mut` mutation and saturating arithmetic
//! for race-condition safety (stale region data after document edits).

use std::sync::Arc;

use tower_lsp_server::ls_types::{Position, Range};

use super::line_prefixes::{LinePrefixSource, LinePrefixes};
use crate::language::injection::{LeftOutText, ResolvedInjection};

/// The starting offset of an injection region in the host document.
///
/// Bundles the line offset and per-virtual-line column offsets that are always
/// passed together through the bridge request/response pipeline for coordinate
/// translation.
///
/// For non-blockquote injections, `columns` is `vec![start_column]`:
/// virtual line 0 gets `start_column`, line 1+ gets `0` (via fallback).
///
/// For blockquoted injections, `columns` has one entry per virtual line,
/// each representing the width of the blockquote prefix (e.g., `> ` = 2) —
/// plus, when the content ends with a newline, a trailing `0` entry for the
/// row where the included ranges end (the closing-fence line). That row's
/// real prefix is unrecorded; `workspace_edit_preserves_line_prefixes`
/// derives its boundary semantics from the region end instead.
///
/// Host text left out in the middle of a line ([`LeftOutText`]) moves what
/// stands behind it on that line, so a line may need more than its column.
///
/// An offset built from a live parse of the host can also tell the TEXT of
/// those prefixes ([`RegionOffset::with_host_text`]), which is what lets
/// an edit that adds lines be given them. Two offsets are equal when they
/// place the region the same way — same line, same columns, same text left
/// out — whether or not either knows what the prefixes say: an offset that
/// crossed the wire in a resolve envelope never does.
#[derive(Debug, Clone)]
pub(crate) struct RegionOffset {
    /// The starting line of the injection region in the host document.
    line: u32,
    /// Per-virtual-line column offsets (UTF-16 code units).
    /// Index = virtual line number, value = column offset for that line.
    columns: Vec<u32>,
    /// Host text left out of the region's lines, in the order of the text.
    left_out: Vec<LeftOutText>,
    /// Where the text those columns skip is read from.
    line_prefixes: Option<Arc<LinePrefixSource>>,
}

impl PartialEq for RegionOffset {
    fn eq(&self, other: &Self) -> bool {
        self.line == other.line && self.columns == other.columns && self.left_out == other.left_out
    }
}

impl Eq for RegionOffset {}

impl RegionOffset {
    /// Where discovery found `region` in its host.
    pub(crate) fn of(region: &ResolvedInjection) -> Self {
        Self::with_per_line_offsets(
            region.region.line_range.start,
            region.line_column_offsets.clone(),
        )
        .with_left_out_text(region.left_out.clone())
    }

    /// The same offset for a region that `left_out` was left out of.
    pub(crate) fn with_left_out_text(mut self, left_out: Vec<LeftOutText>) -> Self {
        self.left_out = left_out;
        self
    }

    /// Construct a `RegionOffset` with a single column offset (non-blockquote case).
    pub(crate) fn new(line: u32, column: u32) -> Self {
        Self {
            line,
            columns: vec![column],
            left_out: Vec::new(),
            line_prefixes: None,
        }
    }

    /// Construct a `RegionOffset` with per-line column offsets (blockquote case).
    pub(crate) fn with_per_line_offsets(line: u32, columns: Vec<u32>) -> Self {
        Self {
            line,
            columns,
            left_out: Vec::new(),
            line_prefixes: None,
        }
    }

    /// The same offset, able to tell what its lines' prefixes say.
    /// `virtual_content` is the region's text and `byte_range` its content in
    /// `host_text`.
    pub(crate) fn with_host_text(
        mut self,
        host_text: &Arc<str>,
        byte_range: std::ops::Range<usize>,
        virtual_content: impl Into<Arc<str>>,
    ) -> Self {
        self.line_prefixes =
            LinePrefixSource::new(host_text, byte_range, virtual_content, &self.columns)
                .map(Arc::new);
        self
    }

    /// What is known of the region's line prefixes: `None` when this offset
    /// was built without the host text, the region had other text left out,
    /// which a line added next to it may tear from what it belongs to, or its
    /// lines show nothing to go by ([`LinePrefixes`]).
    pub(super) fn line_prefixes(&self) -> Option<&LinePrefixes> {
        if !self.left_out.is_empty() {
            return None;
        }
        self.line_prefixes.as_ref()?.prefixes(&self.columns)
    }

    /// The same offset with the prefix every line of text has, and the
    /// shorter ones of its blank lines.
    #[cfg(test)]
    pub(crate) fn with_line_prefixes_for_test<'a>(
        mut self,
        uniform: impl Into<Option<&'a str>>,
        short_lines: &[(u32, &str)],
    ) -> Self {
        self.line_prefixes = Some(Arc::new(LinePrefixSource::known(LinePrefixes::for_test(
            uniform,
            short_lines,
        ))));
        self
    }

    /// Get the starting line of the injection region.
    pub(crate) fn line(&self) -> u32 {
        self.line
    }

    /// Get a slice of all per-line column offsets.
    pub(crate) fn columns(&self) -> &[u32] {
        &self.columns
    }

    /// Whether the region opens mid-line, after a host delimiter on the same
    /// line (a Nix `''`), rather than at a line start. A region with one
    /// column offset past 0 does; a prefixed (blockquote) region has a column
    /// per line, and one opening with a line break spans at least two lines.
    ///
    /// One line is ambiguous: a blockquoted fence ending at EOF without a
    /// line break has one column offset too, and reads as opening mid-line.
    pub(crate) fn opens_mid_line(&self) -> bool {
        matches!(self.columns.as_slice(), [column] if *column > 0)
    }

    /// Get the column offset for the given virtual line.
    ///
    /// Returns the per-line offset if available, otherwise 0.
    pub(crate) fn column_for_line(&self, virtual_line: u32) -> u32 {
        self.columns
            .get(virtual_line as usize)
            .copied()
            .unwrap_or(0)
    }

    /// Host text left out of the region's lines, in the order of the text.
    pub(crate) fn left_out_text(&self) -> &[LeftOutText] {
        &self.left_out
    }

    /// The host text left out of `virtual_line` behind text of the region's.
    fn left_out_inside(&self, virtual_line: u32) -> impl Iterator<Item = &LeftOutText> {
        let first = self
            .left_out
            .partition_point(|left_out| (left_out.line, left_out.character) < (virtual_line, 1));
        self.left_out[first..]
            .iter()
            .take_while(move |left_out| left_out.line == virtual_line)
    }

    /// The width of the host text left out ahead of `virtual_line`'s first
    /// character. The line's column has it in.
    fn width_left_out_ahead_of(&self, virtual_line: u32) -> u32 {
        self.left_out
            .binary_search_by_key(&(virtual_line, 0), |left_out| {
                (left_out.line, left_out.character)
            })
            .map_or(0, |index| self.left_out[index].width)
    }

    /// The host column of `character` on `virtual_line`: on the given `side` of
    /// the text left out there, if any.
    pub(crate) fn host_character(&self, virtual_line: u32, character: u32, side: Side) -> u32 {
        if character == 0 && side == Side::Ahead {
            return self
                .column_for_line(virtual_line)
                .saturating_sub(self.width_left_out_ahead_of(virtual_line));
        }
        self.left_out_inside(virtual_line)
            .take_while(|left_out| match side {
                Side::Ahead => left_out.character < character,
                Side::Behind => left_out.character <= character,
            })
            .fold(
                character.saturating_add(self.column_for_line(virtual_line)),
                |character, left_out| character.saturating_add(left_out.width),
            )
    }

    /// The character of `virtual_line` at `host_character`, and whether that is
    /// a place in the region: not ahead of the line's own text, nor inside a
    /// text left out. The character is then that of the text behind it.
    fn virtual_character(&self, virtual_line: u32, host_character: u32) -> (u32, bool) {
        let column = self.column_for_line(virtual_line);
        let mut character = host_character.saturating_sub(column);
        for left_out in self.left_out_inside(virtual_line) {
            if character <= left_out.character {
                break;
            }
            if character - left_out.character < left_out.width {
                return (left_out.character, false);
            }
            character -= left_out.width;
        }
        let is_in_region = self.is_from_text_on(virtual_line, host_character);
        (character, is_in_region)
    }

    /// Whether the `host_character` is not ahead of the region's own text on
    /// `virtual_line`, or right ahead of text left out that opens the line.
    pub(super) fn is_from_text_on(&self, virtual_line: u32, host_character: u32) -> bool {
        host_character >= self.column_for_line(virtual_line)
            || host_character == self.host_character(virtual_line, 0, Side::Ahead)
    }
}

/// A side of a [`LeftOutText`]. Both are one position to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Ahead,
    Behind,
}

// =============================================================================
// Virtual -> Host (response direction)
// =============================================================================

/// Translate a single virtual position to host coordinates.
///
/// Applies the per-line column offset for the virtual line, then adds the
/// line offset. For non-blockquote injections (single-element `columns`),
/// only line 0 gets a column adjustment (line 1+ falls back to 0).
/// A position with host text left out at it is the one behind that text.
/// Uses saturating arithmetic for race-condition safety.
pub(super) fn translate_virtual_position_to_host(pos: &mut Position, offset: &RegionOffset) {
    translate_to_side(pos, offset, Side::Behind);
}

pub(crate) fn translate_to_side(pos: &mut Position, offset: &RegionOffset, side: Side) {
    pos.character = offset.host_character(pos.line, pos.character, side);
    pos.line = pos.line.saturating_add(offset.line());
}

/// Translate a virtual range to host coordinates.
///
/// Applies position translation to both start and end. A range that only
/// touches host text left out does not take it in, also not where it ends at
/// the start of a line that such text opens.
pub(crate) fn translate_virtual_range_to_host(range: &mut Range, offset: &RegionOffset) {
    let end_side = if range.start == range.end {
        Side::Behind
    } else {
        Side::Ahead
    };
    translate_to_side(&mut range.start, offset, Side::Behind);
    translate_to_side(&mut range.end, offset, end_side);
}

/// The same for the range of an item and the `selection` in it, such as the name
/// in a declaration. The two can end at one text left out and yet come to stand
/// on different sides of it. LSP asks for the selection to be inside the range,
/// so it is drawn back into it.
pub(crate) fn translate_virtual_ranges_to_host(
    range: &mut Range,
    selection: &mut Range,
    offset: &RegionOffset,
) {
    translate_virtual_range_to_host(range, offset);
    translate_virtual_range_to_host(selection, offset);
    if !offset.left_out.is_empty() && range.start <= range.end {
        selection.start = selection.start.clamp(range.start, range.end);
        selection.end = selection.end.clamp(range.start, range.end);
    }
}

// =============================================================================
// Host -> Virtual (request direction)
// =============================================================================

/// Whether `host_position` can be translated into virtual coordinates without
/// underflow, i.e. it does not fall before the injection region's *leading*
/// boundary. This checks the lower bound only — a position past the region's
/// end still returns `true` here; for the trailing bound see
/// [`host_position_within_region_bounds`].
///
/// A position *above* the region (`line < region start line`) signals stale
/// region data — typically an in-flight request whose region was shifted by a
/// concurrent host edit. A position on a region line but *before* that line's
/// content start column (e.g. the cursor is on the markdown fence backticks or
/// inside a blockquote `> ` prefix rather than the injected content) is
/// likewise outside, and so is one inside host text left out of the region.
///
/// Either case would otherwise be silently mistranslated by the `saturating_sub`
/// in [`translate_host_position_to_virtual`] and forwarded as wrong coordinates:
/// a line above the region clamps the line to 0 (the column is deliberately left
/// unadjusted there, so the character is preserved → `(0, character)`), while a
/// position before the start column on an in-range line clamps the character to 0
/// (→ `(virtual_line, 0)`). The column boundary is checked against the same
/// per-virtual-line offset used by translation, so non-blockquote lines past the
/// first (offset 0) never trigger a false abort.
pub(crate) fn host_position_within_region(host_position: Position, offset: &RegionOffset) -> bool {
    if host_position.line < offset.line() {
        return false;
    }
    let virtual_line = host_position.line - offset.line();
    offset
        .virtual_character(virtual_line, host_position.character)
        .1
}

/// [`host_position_within_region`] plus the trailing bound: the position must
/// also not lie past `region_end` — the region's end-of-content mapped to host
/// coordinates (`region_host_end(virtual_content, offset)`).
///
/// `<=` at the end is INCLUSIVE on purpose: end-of-content is a valid LSP
/// position (the caret at the tail of the injected text maps to the virtual
/// document's EOF), the same rule the code-action diagnostic filter pins.
/// A position past it has no virtual coordinate at all — `saturating_sub`
/// translation would forward it as a plausible-but-wrong position beyond the
/// virtual document's end (e.g. inside a trailing named child the query
/// excluded from the virtual content).
pub(crate) fn host_position_within_region_bounds(
    host_position: Position,
    offset: &RegionOffset,
    region_end: Position,
) -> bool {
    host_position_within_region(host_position, offset) && host_position <= region_end
}

/// Translate a single host position to virtual coordinates.
///
/// Subtracts the line offset, then the per-line column offset for the
/// resulting virtual line and the width of what is left out ahead of the
/// position. When the line underflows (stale region data / race
/// condition), column offset is NOT applied to avoid compounding the error.
/// Uses saturating arithmetic for race-condition safety. A position behind the
/// start of text left out at the region's end is the end of the server's text.
pub(crate) fn translate_host_position_to_virtual(pos: &mut Position, offset: &RegionOffset) {
    let underflowed = pos.line < offset.line();
    pos.line = pos.line.saturating_sub(offset.line());
    if !underflowed {
        pos.character = offset.virtual_character(pos.line, pos.character).0;
    }
    if let Some(last) = offset.left_out.last().filter(|last| last.width == 0) {
        *pos = (*pos).min(Position::new(last.line, last.character));
    }
}

/// Translate a host range to virtual coordinates.
///
/// Applies position translation to both start and end **independently**.
/// This means asymmetric column treatment is possible: if the start line
/// underflows (stale region data) but the end line does not, only the start
/// will skip column adjustment. This is intentional — each endpoint should
/// degrade independently rather than coupling their error behavior.
pub(crate) fn translate_host_range_to_virtual(range: &mut Range, offset: &RegionOffset) {
    translate_host_position_to_virtual(&mut range.start, offset);
    translate_host_position_to_virtual(&mut range.end, offset);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language::injection::marked_region::marked_region;
    use rstest::rstest;

    #[test]
    fn a_region_opens_mid_line_only_after_a_delimiter_on_its_line() {
        // A Nix `''` string's content follows the delimiter on its line.
        assert!(RegionOffset::new(1, 19).opens_mid_line());
        // A fence's content opens at a line start.
        assert!(!RegionOffset::new(1, 0).opens_mid_line());
        // Blockquoted and list-item fences: a prefix column per line.
        assert!(!RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]).opens_mid_line());
        assert!(!RegionOffset::with_per_line_offsets(3, vec![2, 0]).opens_mid_line());
    }

    // ======================================================================
    // Host text left out inside the region's lines
    // ======================================================================

    /// The part of `text` that `range` covers.
    fn covered(text: &str, range: Range) -> &str {
        let mapper = crate::text::PositionMapper::new(text);
        let byte = |position| mapper.position_to_byte(position).expect("in the text");
        &text[byte(range.start)..byte(range.end)]
    }

    #[rstest]
    #[case("a:\n\t«echo  ‹$(T)›  y  z»\n")]
    #[case("a:\n\t«‹$(CC)›  -c ‹$(X)›x‹$(Y)›»\n")]
    #[case("s = ''«\n  é𠮷 ‹${é𠮷}› b‹$c›d\n‹${e}›f\n  g ‹${h}›\ni»'';\n")]
    #[case("> «a ‹$x› b\n‹> ›c ‹$y› d\n»> \n")]
    fn text_behind_a_left_out_one_is_found_where_the_host_has_it(#[case] marked: &str) {
        let (host, region) = marked_region(marked);
        let offset = RegionOffset::of(&region);
        for (line, (text, _)) in (0..).zip(crate::text::lsp_lines(&region.virtual_content)) {
            let mut character = 0;
            for c in text.chars() {
                let start = Position::new(line, character);
                character += c.len_utf16() as u32;
                let in_region = Range::new(start, Position::new(line, character));
                let mut range = in_region;
                translate_virtual_range_to_host(&mut range, &offset);
                assert_eq!(covered(&host, range), c.to_string(), "{in_region:?}");
                assert!(host_position_within_region(range.start, &offset));
                assert!(host_position_within_region(range.end, &offset));
                translate_host_range_to_virtual(&mut range, &offset);
                assert_eq!(range, in_region);
            }
        }
    }

    #[test]
    fn a_range_takes_in_only_the_text_left_out_between_its_ends() {
        let (host, region) = marked_region("«ab‹$(T)›cd‹$(U)›»\n");
        let offset = RegionOffset::of(&region);
        let host_text = |start, end| {
            let mut range = Range::new(Position::new(0, start), Position::new(0, end));
            translate_virtual_range_to_host(&mut range, &offset);
            covered(&host, range).to_string()
        };
        assert_eq!(host_text(0, 2), "ab");
        assert_eq!(host_text(1, 3), "b$(T)c");
        assert_eq!(host_text(2, 4), "cd");
        assert_eq!(host_text(0, 4), "ab$(T)cd");
        assert_eq!(host_text(4, 4), "");
    }

    /// As of a class whose name is an expansion: there is none to the server.
    #[test]
    fn a_range_of_whole_lines_ends_ahead_of_text_that_opens_the_next() {
        let (_, region) = marked_region("«a\n‹$(T)›b\nc»");
        let offset = RegionOffset::of(&region);
        let translated = |start: (u32, u32), end: (u32, u32)| {
            let mut range =
                Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1));
            translate_virtual_range_to_host(&mut range, &offset);
            (range.start.line, range.start.character)..(range.end.line, range.end.character)
        };
        assert_eq!(translated((0, 0), (1, 0)), (0, 0)..(1, 0));
        assert_eq!(translated((1, 0), (1, 0)), (1, 4)..(1, 4));
        assert_eq!(translated((1, 0), (2, 0)), (1, 4)..(2, 0));
    }

    #[test]
    fn a_selection_stays_inside_the_range_it_is_of() {
        let (_, region) = marked_region("«class ‹$x›\ny»");
        let mut range = Range::new(Position::new(0, 0), Position::new(0, 6));
        let mut selection = Range::new(Position::new(0, 6), Position::new(0, 6));
        translate_virtual_ranges_to_host(&mut range, &mut selection, &RegionOffset::of(&region));
        assert_eq!(range, Range::new(Position::new(0, 0), Position::new(0, 6)));
        assert_eq!(
            selection,
            Range::new(Position::new(0, 6), Position::new(0, 6))
        );
    }

    #[test]
    fn a_place_inside_a_text_left_out_is_not_in_the_region() {
        // The span of `$(T)` is 3 to 7.
        let (_, region) = marked_region("«ab ‹$(T)›cd»\n");
        let offset = RegionOffset::of(&region);
        let within: Vec<u32> = (0..=9)
            .filter(|&character| host_position_within_region(Position::new(0, character), &offset))
            .collect();
        assert_eq!(within, [0, 1, 2, 3, 7, 8, 9]);
        // A range's end there is taken to where the text around it meets.
        let mut inside = Position::new(0, 5);
        translate_host_position_to_virtual(&mut inside, &offset);
        assert_eq!(inside, Position::new(0, 3));
    }

    // ======================================================================
    // translate_virtual_position_to_host
    // ======================================================================

    #[test]
    fn position_to_host_first_line_adds_column_offset() {
        let mut pos = Position {
            line: 0,
            character: 5,
        };
        translate_virtual_position_to_host(&mut pos, &RegionOffset::new(10, 4));
        assert_eq!(pos.line, 10);
        assert_eq!(pos.character, 9); // 5 + 4
    }

    #[test]
    fn position_to_host_non_first_line_ignores_column_offset() {
        let mut pos = Position {
            line: 2,
            character: 5,
        };
        translate_virtual_position_to_host(&mut pos, &RegionOffset::new(10, 4));
        assert_eq!(pos.line, 12);
        assert_eq!(pos.character, 5); // unchanged
    }

    #[test]
    fn position_to_host_column_offset_saturates_on_overflow() {
        let mut pos = Position {
            line: 0,
            character: u32::MAX,
        };
        translate_virtual_position_to_host(&mut pos, &RegionOffset::new(10, 4));
        assert_eq!(pos.character, u32::MAX);
    }

    // ======================================================================
    // translate_virtual_range_to_host
    // ======================================================================

    #[test]
    fn range_to_host_first_line_range_adds_column_offset() {
        let mut range = Range {
            start: Position {
                line: 0,
                character: 2,
            },
            end: Position {
                line: 0,
                character: 8,
            },
        };
        translate_virtual_range_to_host(&mut range, &RegionOffset::new(5, 3));
        assert_eq!(range.start.line, 5);
        assert_eq!(range.start.character, 5); // 2 + 3
        assert_eq!(range.end.line, 5);
        assert_eq!(range.end.character, 11); // 8 + 3
    }

    #[test]
    fn range_to_host_spanning_lines_only_adjusts_first_line_column() {
        let mut range = Range {
            start: Position {
                line: 0,
                character: 2,
            },
            end: Position {
                line: 1,
                character: 8,
            },
        };
        translate_virtual_range_to_host(&mut range, &RegionOffset::new(5, 3));
        assert_eq!(range.start.line, 5);
        assert_eq!(range.start.character, 5); // 2 + 3
        assert_eq!(range.end.line, 6);
        assert_eq!(range.end.character, 8); // unchanged
    }

    #[test]
    fn range_to_host_non_first_line_range_ignores_column_offset() {
        let mut range = Range {
            start: Position {
                line: 1,
                character: 2,
            },
            end: Position {
                line: 3,
                character: 8,
            },
        };
        translate_virtual_range_to_host(&mut range, &RegionOffset::new(5, 3));
        assert_eq!(range.start.line, 6);
        assert_eq!(range.start.character, 2); // unchanged
        assert_eq!(range.end.line, 8);
        assert_eq!(range.end.character, 8); // unchanged
    }

    // ======================================================================
    // translate_host_position_to_virtual
    // ======================================================================

    #[test]
    fn position_to_virtual_first_line_subtracts_column_offset() {
        // Host line 10, char 9; region starts at line 10, col 4
        // -> virtual line 0, char 5 (9 - 4)
        let mut pos = Position {
            line: 10,
            character: 9,
        };
        translate_host_position_to_virtual(&mut pos, &RegionOffset::new(10, 4));
        assert_eq!(pos.line, 0);
        assert_eq!(pos.character, 5); // 9 - 4
    }

    #[test]
    fn position_to_virtual_non_first_line_ignores_column_offset() {
        // Host line 12, char 5; region starts at line 10, col 4
        // -> virtual line 2, char 5 (unchanged)
        let mut pos = Position {
            line: 12,
            character: 5,
        };
        translate_host_position_to_virtual(&mut pos, &RegionOffset::new(10, 4));
        assert_eq!(pos.line, 2);
        assert_eq!(pos.character, 5); // unchanged
    }

    #[test]
    fn position_to_virtual_line_saturates_on_underflow() {
        let mut pos = Position {
            line: 5,
            character: 8,
        };
        translate_host_position_to_virtual(&mut pos, &RegionOffset::new(10, 4));
        assert_eq!(pos.line, 0);
        // Line underflowed (stale data), so column offset is NOT applied
        assert_eq!(pos.character, 8);
    }

    #[test]
    fn position_to_virtual_column_saturates_on_underflow() {
        let mut pos = Position {
            line: 10,
            character: 2,
        };
        translate_host_position_to_virtual(&mut pos, &RegionOffset::new(10, 10));
        assert_eq!(pos.line, 0);
        assert_eq!(pos.character, 0); // saturated
    }

    // ======================================================================
    // translate_host_range_to_virtual
    // ======================================================================

    #[test]
    fn range_to_virtual_first_line_range_subtracts_column_offset() {
        let mut range = Range {
            start: Position {
                line: 5,
                character: 7,
            },
            end: Position {
                line: 5,
                character: 13,
            },
        };
        translate_host_range_to_virtual(&mut range, &RegionOffset::new(5, 3));
        assert_eq!(range.start.line, 0);
        assert_eq!(range.start.character, 4); // 7 - 3
        assert_eq!(range.end.line, 0);
        assert_eq!(range.end.character, 10); // 13 - 3
    }

    #[test]
    fn range_to_virtual_spanning_lines_only_adjusts_first_line_column() {
        let mut range = Range {
            start: Position {
                line: 5,
                character: 7,
            },
            end: Position {
                line: 6,
                character: 8,
            },
        };
        translate_host_range_to_virtual(&mut range, &RegionOffset::new(5, 3));
        assert_eq!(range.start.line, 0);
        assert_eq!(range.start.character, 4); // 7 - 3
        assert_eq!(range.end.line, 1);
        assert_eq!(range.end.character, 8); // unchanged
    }

    #[test]
    fn range_to_virtual_non_first_line_range_ignores_column_offset() {
        let mut range = Range {
            start: Position {
                line: 6,
                character: 2,
            },
            end: Position {
                line: 8,
                character: 8,
            },
        };
        translate_host_range_to_virtual(&mut range, &RegionOffset::new(5, 3));
        assert_eq!(range.start.line, 1);
        assert_eq!(range.start.character, 2); // unchanged
        assert_eq!(range.end.line, 3);
        assert_eq!(range.end.character, 8); // unchanged
    }

    // ======================================================================
    // Per-line column offset tests (blockquote case)
    // ======================================================================

    #[test]
    fn position_to_host_blockquote_adds_per_line_column_offset() {
        // Blockquote: virtual (1, 5) with per-line offsets [2, 2]
        // Virtual line 1 → host line (start_line + 1), char (5 + 2) = 7
        let mut pos = Position {
            line: 1,
            character: 5,
        };
        let offset = RegionOffset::with_per_line_offsets(10, vec![2, 2]);
        translate_virtual_position_to_host(&mut pos, &offset);
        assert_eq!(pos.line, 11);
        assert_eq!(pos.character, 7); // 5 + 2
    }

    #[test]
    fn position_to_virtual_blockquote_subtracts_per_line_column_offset() {
        // Host (start_line + 1, 7) with per-line offsets [2, 2]
        // → virtual (1, 5): char (7 - 2) = 5
        let mut pos = Position {
            line: 11,
            character: 7,
        };
        let offset = RegionOffset::with_per_line_offsets(10, vec![2, 2]);
        translate_host_position_to_virtual(&mut pos, &offset);
        assert_eq!(pos.line, 1);
        assert_eq!(pos.character, 5); // 7 - 2
    }

    #[test]
    fn position_to_host_blockquote_line_beyond_offsets_no_column_adjust() {
        // Virtual line 3 is beyond offsets [2, 2] (len=2)
        // column_for_line(3) returns 0 → no column adjustment
        let mut pos = Position {
            line: 3,
            character: 5,
        };
        let offset = RegionOffset::with_per_line_offsets(10, vec![2, 2]);
        translate_virtual_position_to_host(&mut pos, &offset);
        assert_eq!(pos.line, 13);
        assert_eq!(pos.character, 5); // unchanged
    }

    #[test]
    fn position_to_virtual_blockquote_column_saturates_on_underflow() {
        // Host char 1 with per-line offset 2 → saturates to 0
        let mut pos = Position {
            line: 10,
            character: 1,
        };
        let offset = RegionOffset::with_per_line_offsets(10, vec![2]);
        translate_host_position_to_virtual(&mut pos, &offset);
        assert_eq!(pos.line, 0);
        assert_eq!(pos.character, 0); // saturated
    }

    #[test]
    fn range_to_host_blockquote_spanning_lines() {
        // Range from virtual (0, 3) to (1, 7) with per-line offsets [2, 2]
        // Start: (0+10, 3+2) = (10, 5)
        // End:   (1+10, 7+2) = (11, 9)
        let mut range = Range {
            start: Position {
                line: 0,
                character: 3,
            },
            end: Position {
                line: 1,
                character: 7,
            },
        };
        let offset = RegionOffset::with_per_line_offsets(10, vec![2, 2]);
        translate_virtual_range_to_host(&mut range, &offset);
        assert_eq!(range.start.line, 10);
        assert_eq!(range.start.character, 5); // 3 + 2
        assert_eq!(range.end.line, 11);
        assert_eq!(range.end.character, 9); // 7 + 2
    }

    // ======================================================================
    // host_position_within_region
    // ======================================================================

    #[test]
    fn position_within_region_when_on_start_line_at_or_after_start_column() {
        // On the start line, at the start column → inside.
        let pos = Position {
            line: 10,
            character: 4,
        };
        assert!(host_position_within_region(pos, &RegionOffset::new(10, 4)));
    }

    #[test]
    fn position_within_region_when_below_start_line() {
        // Non-blockquote: lines past the first have column offset 0, so any
        // character is inside — no false abort.
        let pos = Position {
            line: 15,
            character: 0,
        };
        assert!(host_position_within_region(pos, &RegionOffset::new(10, 4)));
    }

    #[test]
    fn position_outside_region_when_above_start_line() {
        // Stale region data: host position is above where the region starts.
        let pos = Position {
            line: 9,
            character: 0,
        };
        assert!(!host_position_within_region(pos, &RegionOffset::new(10, 4)));
    }

    #[test]
    fn position_outside_region_when_before_start_column_on_start_line() {
        // On the start line but left of the start column (e.g. cursor on the
        // fence backticks) → outside; translation would clamp to (0, 0).
        let pos = Position {
            line: 10,
            character: 2,
        };
        assert!(!host_position_within_region(pos, &RegionOffset::new(10, 4)));
    }

    #[test]
    fn position_outside_region_within_blockquote_prefix() {
        // Blockquote: every virtual line carries a `> ` prefix width of 2.
        // A cursor inside that prefix on line 1 (char 1) is outside the content.
        let offset = RegionOffset::with_per_line_offsets(10, vec![2, 2]);
        let inside_prefix = Position {
            line: 11,
            character: 1,
        };
        assert!(!host_position_within_region(inside_prefix, &offset));

        let at_content = Position {
            line: 11,
            character: 2,
        };
        assert!(host_position_within_region(at_content, &offset));
    }

    // ======================================================================
    // host_position_within_region_bounds
    // ======================================================================

    #[test]
    fn bounds_rejects_position_past_region_end() {
        let offset = RegionOffset::new(2, 4);
        let region_end = Position {
            line: 2,
            character: 10,
        };
        // Past the end on the same line, and on a later line: either would
        // translate to a virtual coordinate beyond the document's EOF.
        assert!(!host_position_within_region_bounds(
            Position {
                line: 2,
                character: 11,
            },
            &offset,
            region_end,
        ));
        assert!(!host_position_within_region_bounds(
            Position {
                line: 3,
                character: 0,
            },
            &offset,
            region_end,
        ));
    }

    #[test]
    fn bounds_accepts_region_end_inclusive_and_keeps_lower_bound() {
        let offset = RegionOffset::new(2, 4);
        let region_end = Position {
            line: 2,
            character: 10,
        };
        // End-of-content is a valid caret position (virtual EOF) — inclusive.
        assert!(host_position_within_region_bounds(
            Position {
                line: 2,
                character: 10,
            },
            &offset,
            region_end,
        ));
        assert!(host_position_within_region_bounds(
            Position {
                line: 2,
                character: 4,
            },
            &offset,
            region_end,
        ));
        // The lower bound from host_position_within_region still applies.
        assert!(!host_position_within_region_bounds(
            Position {
                line: 2,
                character: 3,
            },
            &offset,
            region_end,
        ));
        assert!(!host_position_within_region_bounds(
            Position {
                line: 1,
                character: 9,
            },
            &offset,
            region_end,
        ));
    }

    #[test]
    fn bounds_compare_lexicographically_across_lines() {
        // Multi-line region ending at (4, 2). A component-wise comparison
        // (line <= end.line && character <= end.character) would wrongly
        // reject any character above 2 on the earlier lines.
        let offset = RegionOffset::new(2, 4);
        let region_end = Position {
            line: 4,
            character: 2,
        };
        assert!(host_position_within_region_bounds(
            Position {
                line: 2,
                character: 15,
            },
            &offset,
            region_end,
        ));
        assert!(host_position_within_region_bounds(
            Position {
                line: 3,
                character: 99,
            },
            &offset,
            region_end,
        ));
        // Past the end on the end line itself.
        assert!(!host_position_within_region_bounds(
            Position {
                line: 4,
                character: 3,
            },
            &offset,
            region_end,
        ));
    }

    #[test]
    fn bounds_compose_with_blockquote_prefix_offsets() {
        // Blockquote: `> ` prefix width 2 on both virtual lines; region ends
        // mid-line at (11, 8). The leading (per-line prefix) and trailing
        // bounds must both hold.
        let offset = RegionOffset::with_per_line_offsets(10, vec![2, 2]);
        let region_end = Position {
            line: 11,
            character: 8,
        };
        // Inside the prefix on the end line: below the leading bound.
        assert!(!host_position_within_region_bounds(
            Position {
                line: 11,
                character: 1,
            },
            &offset,
            region_end,
        ));
        // End-of-content: accepted, inclusive.
        assert!(host_position_within_region_bounds(
            Position {
                line: 11,
                character: 8,
            },
            &offset,
            region_end,
        ));
        // One past the end: rejected.
        assert!(!host_position_within_region_bounds(
            Position {
                line: 11,
                character: 9,
            },
            &offset,
            region_end,
        ));
    }

    #[rstest]
    #[case::ahead_of_the_text_left_out(2, true)]
    #[case::inside_it(3, false)]
    #[case::behind_it(4, true)]
    #[case::ahead_of_the_region(1, false)]
    fn a_position_beside_text_that_opens_the_region_is_in_it(
        #[case] character: u32,
        #[case] expected: bool,
    ) {
        let (_, region) = marked_region("> «‹$x› b»");
        let offset = RegionOffset::of(&region);
        let position = Position::new(0, character);
        let region_end = Position::new(0, 6);
        assert_eq!(
            host_position_within_region_bounds(position, &offset, region_end),
            expected
        );
    }
}
