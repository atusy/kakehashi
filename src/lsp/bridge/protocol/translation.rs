//! Shared position/range translation helpers for host <-> virtual coordinate conversion.
//!
//! All translation functions use in-place `&mut` mutation and saturating arithmetic
//! for race-condition safety (stale region data after document edits).

use std::borrow::Cow;
use std::sync::Arc;

use tower_lsp_server::ls_types::{Position, Range};

use super::line_prefixes::{LinePrefixSource, LinePrefixes};
use super::prepare::{Answer, Bias};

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
/// An offset built from a live parse of the host can also tell the TEXT of
/// those prefixes ([`RegionOffset::with_host_text`]), which is what lets
/// an edit that adds lines be given them. Two offsets are equal when they
/// place the region the same way — same line, same columns — whether or not
/// either knows what the prefixes say: an offset that crossed the wire in a
/// resolve envelope never does.
#[derive(Debug, Clone)]
pub(crate) struct RegionOffset {
    /// The starting line of the injection region in the host document.
    line: u32,
    /// Per-virtual-line column offsets (UTF-16 code units).
    /// Index = virtual line number, value = column offset for that line.
    columns: Vec<u32>,
    /// Where the text those columns skip is read from.
    line_prefixes: Option<Arc<LinePrefixSource>>,
    /// How the text the servers have differs from the region, if a peer changed
    /// it. The lines and columns above are the region's.
    answer: Option<Arc<Answer>>,
}

impl PartialEq for RegionOffset {
    fn eq(&self, other: &Self) -> bool {
        self.line == other.line && self.columns == other.columns
    }
}

impl Eq for RegionOffset {}

impl RegionOffset {
    /// Construct a `RegionOffset` with a single column offset (non-blockquote case).
    pub(crate) fn new(line: u32, column: u32) -> Self {
        Self {
            line,
            columns: vec![column],
            line_prefixes: None,
            answer: None,
        }
    }

    /// Construct a `RegionOffset` with per-line column offsets (blockquote case).
    pub(crate) fn with_per_line_offsets(line: u32, columns: Vec<u32>) -> Self {
        Self {
            line,
            columns,
            line_prefixes: None,
            answer: None,
        }
    }

    /// The same offset, for positions in the text a peer made of the region.
    pub(crate) fn with_answer(mut self, answer: Option<Arc<Answer>>) -> Self {
        self.answer = answer;
        self
    }

    /// This offset for positions in the text that `answer` made, or in the
    /// region's own. If the answer of this one has the same text, that one's
    /// positions are the newer ones: the server had no reason to tell them again.
    pub(crate) fn for_text_of(&self, answer: Option<Arc<Answer>>) -> Cow<'_, Self> {
        let has_the_same_text = match (&self.answer, &answer) {
            (None, None) => true,
            (Some(now), Some(then)) => now.text() == then.text(),
            _ => false,
        };
        if has_the_same_text {
            Cow::Borrowed(self)
        } else {
            Cow::Owned(self.clone().with_answer(answer))
        }
    }

    pub(crate) fn answer(&self) -> Option<&Arc<Answer>> {
        self.answer.as_ref()
    }

    pub(crate) fn is_prepared(&self) -> bool {
        self.answer.is_some()
    }

    /// Whether the text the servers have shows nothing of a host position in
    /// the region, so that they cannot be asked about it.
    pub(crate) fn hides(&self, mut position: Position) -> bool {
        self.answer.as_ref().is_some_and(|answer| {
            region_position(&mut position, self);
            answer.is_hidden(position)
        })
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
    /// was built without the host text, or the region's lines show nothing to
    /// go by ([`LinePrefixes`]).
    pub(super) fn line_prefixes(&self) -> Option<&LinePrefixes> {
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
}

// =============================================================================
// Virtual -> Host (response direction)
// =============================================================================

/// Translate a single virtual position to host coordinates.
///
/// Applies the per-line column offset for the virtual line, then adds the
/// line offset. For non-blockquote injections (single-element `columns`),
/// only line 0 gets a column adjustment (line 1+ falls back to 0).
/// Uses saturating arithmetic for race-condition safety.
pub(crate) fn translate_virtual_position_to_host(pos: &mut Position, offset: &RegionOffset) {
    virtual_position_to_host(pos, offset, Bias::Start);
}

fn virtual_position_to_host(pos: &mut Position, offset: &RegionOffset, bias: Bias) {
    if let Some(answer) = &offset.answer {
        *pos = answer.to_virtual(*pos, bias);
    }
    let virtual_line = pos.line;
    pos.line = pos.line.saturating_add(offset.line());
    pos.character = pos
        .character
        .saturating_add(offset.column_for_line(virtual_line));
}

/// Translate a virtual range to host coordinates.
///
/// Applies position translation to both start and end.
pub(crate) fn translate_virtual_range_to_host(range: &mut Range, offset: &RegionOffset) {
    translate_virtual_position_to_host(&mut range.start, offset);
    virtual_position_to_host(&mut range.end, offset, Bias::End);
    // An empty range has text on neither side to go by.
    if offset.is_prepared() {
        range.end = range.end.max(range.start);
    }
}

/// [`translate_virtual_range_to_host`] for a range and the selection inside it,
/// which stays inside.
pub(crate) fn translate_virtual_range_and_selection_to_host(
    range: &mut Range,
    selection: &mut Range,
    offset: &RegionOffset,
) {
    let inside = range.start <= selection.start
        && selection.start <= selection.end
        && selection.end <= range.end;
    translate_virtual_range_to_host(range, offset);
    translate_virtual_range_to_host(selection, offset);
    if offset.is_prepared() && inside {
        selection.start = selection.start.min(range.end);
        selection.end = selection.end.min(range.end);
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
/// likewise outside.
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
    host_position.character >= offset.column_for_line(virtual_line)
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
/// Subtracts the line offset, then applies the per-line column offset for the
/// resulting virtual line. When the line underflows (stale region data / race
/// condition), column offset is NOT applied to avoid compounding the error.
/// Uses saturating arithmetic for race-condition safety.
pub(crate) fn translate_host_position_to_virtual(pos: &mut Position, offset: &RegionOffset) {
    host_position_to_virtual(pos, offset, Bias::Start);
}

fn host_position_to_virtual(pos: &mut Position, offset: &RegionOffset, bias: Bias) {
    region_position(pos, offset);
    if let Some(answer) = &offset.answer {
        *pos = answer.to_prepared(*pos, bias);
    }
}

/// Where a host position lies in the region's own text.
fn region_position(pos: &mut Position, offset: &RegionOffset) {
    let underflowed = pos.line < offset.line();
    pos.line = pos.line.saturating_sub(offset.line());
    if !underflowed {
        pos.character = pos
            .character
            .saturating_sub(offset.column_for_line(pos.line));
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
    host_position_to_virtual(&mut range.end, offset, Bias::End);
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn a_selection_stays_in_its_range_across_an_emptied_gap() {
        let place = |range: [u32; 2], selection: [u32; 2]| {
            // The gap is gone from the text the server has: `ab`.
            let answer = crate::lsp::bridge::protocol::answer_for_test("a    b", 1..5, "${x}", "");
            let offset = RegionOffset::new(3, 0).with_answer(Some(answer));
            let line = |[start, end]: [u32; 2]| Range {
                start: Position::new(0, start),
                end: Position::new(0, end),
            };
            let (mut range, mut selection) = (line(range), line(selection));
            translate_virtual_range_and_selection_to_host(&mut range, &mut selection, &offset);
            [range, selection].map(|range| (range.start.character, range.end.character))
        };
        // Behind `a`: the range ends before the gap, a start would be after it.
        assert_eq!(place([0, 1], [1, 1]), [(0, 1), (1, 1)]);
        assert_eq!(place([0, 2], [1, 2]), [(0, 6), (5, 6)]);
        // A server's own mistake is not made another one.
        assert_eq!(place([0, 1], [1, 2]), [(0, 1), (5, 6)]);
    }

    #[test]
    fn an_empty_range_beside_an_emptied_gap_stays_empty() {
        let answer = crate::lsp::bridge::protocol::answer_for_test("a    b", 1..5, "${x}", "");
        let offset = RegionOffset::new(3, 0).with_answer(Some(answer));
        let mut range = Range::new(Position::new(0, 1), Position::new(0, 1));
        translate_virtual_range_to_host(&mut range, &offset);
        assert_eq!(range.start, range.end);
    }
}
