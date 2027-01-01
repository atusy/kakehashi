//! Shared position/range translation helpers for host <-> virtual coordinate conversion.
//!
//! All translation functions use in-place `&mut` mutation and saturating arithmetic
//! for race-condition safety (stale region data after document edits).

use std::sync::Arc;

use tower_lsp_server::ls_types::{Position, Range, TextEdit};

use super::line_prefixes::{LinePrefixSource, LinePrefixes};
use super::prepare::{Bias, EditMode, FormattingRefusal, PreparedMap};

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
/// place the region the same way — same line, same columns, same prepared
/// map — whether or not either knows what the prefixes say: an offset that
/// crossed the wire in a resolve envelope never does.
///
/// When downstream servers hold a prepared document
/// (`kakehashi/virtualDocument/prepare`), `prepared` maps between it and the
/// virtual document. `line`/`columns` always describe the virtual document,
/// so the translation functions below compose prepared ↔ virtual ↔ host.
#[derive(Debug, Clone)]
pub(crate) struct RegionOffset {
    /// The starting line of the injection region in the host document.
    line: u32,
    /// Per-virtual-line column offsets (UTF-16 code units).
    /// Index = virtual line number, value = column offset for that line.
    columns: Vec<u32>,
    /// Where the text those columns skip is read from.
    line_prefixes: Option<Arc<LinePrefixSource>>,
    /// Prepared ↔ virtual coordinates, when downstream servers hold a
    /// prepared document.
    prepared: Option<Arc<PreparedMap>>,
    /// The host's lifetime and content version the region's text was read
    /// at, when its request knows: what a wait for that text to be held is
    /// given up on once the host moved past it (see
    /// `LanguageServerPool::wait_for_request_text`).
    host_revision: Option<crate::lsp::bridge::HostRevision>,
}

/// Equal as coordinates: the revision the text was read at names no
/// coordinate, and an offset rebuilt from an envelope carries none.
impl PartialEq for RegionOffset {
    fn eq(&self, other: &Self) -> bool {
        self.line == other.line && self.columns == other.columns && self.prepared == other.prepared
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
            prepared: None,
            host_revision: None,
        }
    }

    /// Construct a `RegionOffset` with per-line column offsets (blockquote case).
    pub(crate) fn with_per_line_offsets(line: u32, columns: Vec<u32>) -> Self {
        Self {
            line,
            columns,
            line_prefixes: None,
            prepared: None,
            host_revision: None,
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

    /// Attach the prepared ↔ virtual map of the text downstream servers hold.
    pub(crate) fn with_prepared(mut self, prepared: Arc<PreparedMap>) -> Self {
        self.prepared = Some(prepared);
        self
    }

    /// Note the host revision the region's text was read at.
    pub(crate) fn read_at(mut self, revision: Option<crate::lsp::bridge::HostRevision>) -> Self {
        self.host_revision = revision;
        self
    }

    /// The host revision the region's text was read at, when known.
    pub(crate) fn host_revision(&self) -> Option<crate::lsp::bridge::HostRevision> {
        self.host_revision
    }

    /// The prepared ↔ virtual map, when downstream servers hold a prepared
    /// document.
    pub(crate) fn prepared(&self) -> Option<&PreparedMap> {
        self.prepared.as_deref()
    }

    /// [`Self::prepared`], shared: sent along with the prepared text.
    pub(crate) fn prepared_map(&self) -> Option<&Arc<PreparedMap>> {
        self.prepared.as_ref()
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
    translate_virtual_position_to_host_biased(pos, offset, Bias::Start);
}

fn translate_virtual_position_to_host_biased(
    pos: &mut Position,
    offset: &RegionOffset,
    bias: Bias,
) {
    if let Some(prepared) = offset.prepared() {
        *pos = prepared.to_virtual(*pos, bias);
    }
    translate_unprepared_virtual_position_to_host(pos, offset);
}

/// V → host only, ignoring `offset`'s prepared map: for coordinates already
/// mapped out of the prepared document.
fn translate_unprepared_virtual_position_to_host(pos: &mut Position, offset: &RegionOffset) {
    let virtual_line = pos.line;
    pos.line = pos.line.saturating_add(offset.line());
    pos.character = pos
        .character
        .saturating_add(offset.column_for_line(virtual_line));
}

/// Translate a range and one LSP requires it to contain (a symbol's
/// selection, a link's target selection) to host coordinates. Mapped on its
/// own through a prepared map, the inner one can land outside the outer (a
/// selection at a dedented line's start, or at an emptied gap): it is then
/// clamped back into it.
pub(crate) fn translate_contained_ranges_to_host(
    outer: &mut Range,
    inner: &mut Range,
    offset: &RegionOffset,
) {
    translate_virtual_range_to_host(outer, offset);
    translate_virtual_range_to_host(inner, offset);
    if offset.prepared().is_some() {
        clamp_range_into(inner, *outer);
    }
}

/// Clamp `inner` into `outer`; an inverted `outer` (a malformed answer)
/// leaves it as is.
pub(crate) fn clamp_range_into(inner: &mut Range, outer: Range) {
    if outer.start > outer.end {
        return;
    }
    inner.start = inner.start.clamp(outer.start, outer.end);
    inner.end = inner.end.clamp(inner.start, outer.end);
}

/// Translate a virtual range to host coordinates.
///
/// Applies position translation to both start and end. Through a prepared
/// map, a range end strictly inside a replaced gap maps to the gap's end, so
/// the range covers the host text the gap stands for.
pub(crate) fn translate_virtual_range_to_host(range: &mut Range, offset: &RegionOffset) {
    // Empty as the prepared document reads it: endpoints past a line's end
    // clamp onto one offset, which opposite biases would map apart.
    let empty = range.start == range.end
        || offset
            .prepared()
            .is_some_and(|prepared| prepared.same_prepared_offset(range.start, range.end));
    translate_virtual_position_to_host_biased(&mut range.start, offset, Bias::Start);
    // An empty range stays empty: biasing its end differently from its start
    // could turn it inside out at a prepared gap.
    if empty {
        range.end = range.start;
    } else {
        translate_virtual_position_to_host_biased(&mut range.end, offset, Bias::End);
    }
}

/// [`translate_virtual_range_to_host`] for a range that stands for its
/// text: one a client shows as what an action works on (prepareRename's,
/// which the client highlights and fills the new name in from) or edits
/// through in place (linked ranges typed into together). `false`, with
/// `range` left as it came, when on a prepared document it would cover
/// other host text than it covers there: text V lacks (see
/// [`PreparedMap::map_ranges_alike`]), or a line prefix the host has and V
/// leaves out (a blockquote's `> ` past a line break it reaches across).
pub(crate) fn translate_editable_virtual_range_to_host(
    range: &mut Range,
    offset: &RegionOffset,
) -> bool {
    translate_editable_virtual_ranges_to_host(std::slice::from_mut(range), offset)
}

/// [`translate_editable_virtual_range_to_host`] for several ranges, all
/// or none (linked ranges, typed into together): `false`, with `ranges`
/// left as they came, when any is refused. Through a prepared map their
/// ends are converted all at once (see [`PreparedMap::map_ranges_alike`]).
pub(crate) fn translate_editable_virtual_ranges_to_host(
    ranges: &mut [Range],
    offset: &RegionOffset,
) -> bool {
    let Some(prepared) = offset.prepared() else {
        for range in ranges.iter_mut() {
            translate_virtual_range_to_host(range, offset);
        }
        return true;
    };
    let Some(mapped) = prepared.map_ranges_alike(ranges) else {
        return false;
    };
    if mapped
        .iter()
        .any(|range| crosses_a_line_prefix(*range, offset))
    {
        return false;
    }
    for (range, mut mapped) in ranges.iter_mut().zip(mapped) {
        translate_unprepared_virtual_position_to_host(&mut mapped.start, offset);
        translate_unprepared_virtual_position_to_host(&mut mapped.end, offset);
        *range = mapped;
    }
    true
}

/// Whether a V range reaches past a line break onto a line the host opens
/// with a prefix V leaves out (a blockquote's `> `): in the host it covers
/// that prefix too, text the server never saw.
fn crosses_a_line_prefix(range: Range, offset: &RegionOffset) -> bool {
    (range.start.line.saturating_add(1)..=range.end.line)
        .any(|line| offset.column_for_line(line) > 0)
}

/// Translate, in place, a set of edits a downstream server made to one
/// virtual document into host coordinates, as `mode` reads them; `false` —
/// the caller drops the set or its carrier — when the set is refused, with
/// `edits` left as they came.
///
/// An edit to a prepared document must also restore the indentation its new
/// lines lost and keep off the host text the peer hid (gaps, deleted edge
/// lines), so the set goes through [`PreparedMap::map_edits`]. An
/// unprepared document's edits translate one by one, as ranges, allocating
/// nothing.
pub(crate) fn translate_virtual_text_edits_to_host(
    edits: &mut [TextEdit],
    offset: &RegionOffset,
    mode: EditMode,
) -> bool {
    let Some(prepared) = offset.prepared() else {
        for edit in edits.iter_mut() {
            translate_virtual_range_to_host(&mut edit.range, offset);
        }
        return true;
    };
    // Only a mode mapping one edit for each, in order: a replayed set may
    // come back with others (see `translate_virtual_replayed_edits_to_host`).
    debug_assert_ne!(mode, EditMode::Replay, "edits mapped one for each");
    let Some(mapped) = map_to_host(prepared, edits, offset, mode) else {
        return false;
    };
    // One for each, in order (see [`EditMode`]).
    for (edit, mapped) in edits.iter_mut().zip(mapped) {
        *edit = mapped;
    }
    true
}

/// [`translate_virtual_text_edits_to_host`] for a formatting answer
/// ([`PreparedMap::map_formatting_answer`]), saying why when it is
/// refused. Mapped, the set may hold other edits than it came with: it is
/// replaced whole.
pub(crate) fn translate_virtual_formatting_edits_to_host(
    edits: &mut Vec<TextEdit>,
    offset: &RegionOffset,
) -> Result<(), FormattingRefusal> {
    let Some(prepared) = offset.prepared() else {
        for edit in edits.iter_mut() {
            translate_virtual_range_to_host(&mut edit.range, offset);
        }
        return Ok(());
    };
    let mut mapped = prepared.map_formatting_answer(edits)?;
    shift_to_host(&mut mapped, offset);
    *edits = mapped;
    Ok(())
}

/// [`translate_virtual_text_edits_to_host`] for one document's edits a
/// client applies together (a rename's, a code action's workspace edit),
/// replayed on a prepared document ([`EditMode::Replay`]). Mapped, the set
/// may hold other edits than it came with: it is replaced whole; `false`,
/// with `edits` left as they came, when refused.
pub(crate) fn translate_virtual_replayed_edits_to_host(
    edits: &mut Vec<TextEdit>,
    offset: &RegionOffset,
) -> bool {
    let Some(prepared) = offset.prepared() else {
        for edit in edits.iter_mut() {
            translate_virtual_range_to_host(&mut edit.range, offset);
        }
        return true;
    };
    let Some(mapped) = map_to_host(prepared, edits, offset, EditMode::Replay) else {
        return false;
    };
    *edits = mapped;
    true
}

/// Where a prepared document's virtual text starts and ends in the host,
/// the edge lines its peer deleted included: the host text whose every
/// edit must go through the map. `None` for an unprepared document.
pub(crate) fn prepared_region_host_span(offset: &RegionOffset) -> Option<Range> {
    let prepared = offset.prepared()?;
    let mut start = Position::new(0, 0);
    let mut end = prepared.virtual_end();
    translate_unprepared_virtual_position_to_host(&mut start, offset);
    translate_unprepared_virtual_position_to_host(&mut end, offset);
    Some(Range { start, end })
}

/// [`translate_virtual_text_edits_to_host`] for one edit keeping its
/// extent (a completion's main edit, an edit probed for where it lands),
/// which maps to one edit; `false`, with `edit` left as it came, when
/// refused.
pub(crate) fn translate_virtual_text_edit_to_host(
    edit: &mut TextEdit,
    offset: &RegionOffset,
) -> bool {
    let Some(prepared) = offset.prepared() else {
        translate_virtual_range_to_host(&mut edit.range, offset);
        return true;
    };
    let Some(Ok([mapped])) = map_to_host(
        prepared,
        std::slice::from_ref(edit),
        offset,
        EditMode::Extent,
    )
    .map(<[TextEdit; 1]>::try_from) else {
        return false;
    };
    *edit = mapped;
    true
}

/// `edits` to the prepared document `prepared` describes, mapped onto the
/// virtual document as `mode` reads them and placed in host coordinates;
/// `None` when refused. What both forms of the seam share past the
/// unprepared case.
fn map_to_host(
    prepared: &PreparedMap,
    edits: &[TextEdit],
    offset: &RegionOffset,
    mode: EditMode,
) -> Option<Vec<TextEdit>> {
    let mut mapped = prepared.map_edits(edits, mode)?;
    shift_to_host(&mut mapped, offset);
    Some(mapped)
}

/// Place `edits`, already mapped out of the prepared document onto the
/// virtual one, in host coordinates.
fn shift_to_host(edits: &mut [TextEdit], offset: &RegionOffset) {
    for edit in edits {
        translate_unprepared_virtual_position_to_host(&mut edit.range.start, offset);
        translate_unprepared_virtual_position_to_host(&mut edit.range.end, offset);
    }
}

/// Translate, in place, a main edit and the additional edits a client
/// applies together with it, each keeping its extent
/// ([`EditMode::Extent`], one edit mapped for each). `mains` is the main edit
/// once per range the client may apply it through (an insert/replace edit
/// has two; none for an item with no main edit), each translated alone.
/// `None` — the caller drops the carrier — when a main edit is refused;
/// otherwise whether the additional edits were kept (`true` without any),
/// refused ones left as they came for the caller to drop.
///
/// A prepared document maps each main edit with the additional ones as the
/// one set the client applies: edits harmless one by one can together
/// corrupt host text the document hides. The additional edits are kept only
/// when every set maps, with its main edit mapping as it does alone (so the
/// edits sent are the set checked), and the additional edits mapping alike
/// in every set. With no main edit there is no set to check: refused. An
/// unprepared document's main edits translate as ranges, allocating
/// nothing; its additional edits are not passed here (callers translate
/// them once the main edit is accepted, as no set needs checking).
pub(crate) fn translate_virtual_main_and_additional_edits_to_host(
    mains: &mut [TextEdit],
    additional: Option<&mut Vec<TextEdit>>,
    offset: &RegionOffset,
) -> Option<bool> {
    // No additional edits is nothing to check or drop.
    let additional = additional.filter(|additional| !additional.is_empty());
    debug_assert!(
        additional.is_none() || offset.prepared().is_some(),
        "an unprepared document's additional edits are translated by the caller"
    );
    // The main edits as sent, to map with the additional ones: cloned only
    // when there are any.
    let sent: Vec<TextEdit> = match &additional {
        Some(_) => mains.to_vec(),
        None => Vec::new(),
    };
    for main in mains.iter_mut() {
        if !translate_virtual_text_edit_to_host(main, offset) {
            return None;
        }
    }
    let Some(additional) = additional else {
        return Some(true);
    };
    let mut agreed: Option<Vec<TextEdit>> = None;
    for (sent, mapped) in sent.into_iter().zip(mains.iter()) {
        let mut set = Vec::with_capacity(additional.len() + 1);
        set.push(sent);
        set.extend(additional.iter().cloned());
        // Each edit maps from P and itself alone (touching edits whose texts
        // would bear on each other are refused), so the main edit maps in
        // the set as alone and the additional edits alike for every main:
        // these comparisons guard that the set sent is the set checked.
        // (The count is kept by extents; checked rather than assumed.)
        if !translate_virtual_text_edits_to_host(&mut set, offset, EditMode::Extent)
            || set.len() != additional.len() + 1
            || set[0] != *mapped
        {
            return Some(false);
        }
        let set = set.split_off(1);
        if agreed.as_ref().is_some_and(|agreed| *agreed != set) {
            return Some(false);
        }
        agreed = Some(set);
    }
    match agreed {
        Some(mapped) => {
            *additional = mapped;
            Some(true)
        }
        None => Some(false),
    }
}

/// Translate, in place, the additional edits a server gives for a main
/// edit that was translated and sent on before them (a completion item's,
/// added on resolve), each keeping its extent. `mains` is that main edit in
/// host coordinates as it went out, once per range the client may apply it
/// through (an insert/replace edit has two).
///
/// Only a prepared document's: `false` — the caller drops the additional
/// edits — without a map or a main edit to check them beside (as
/// [`translate_virtual_main_and_additional_edits_to_host`] refuses a set
/// with no main edit), when a main edit lies outside the region, when the
/// map refuses the edits beside one (see `PreparedMap::map_edits_beside`),
/// or when they map otherwise beside another.
pub(crate) fn translate_virtual_edits_beside_host_mains(
    additional: &mut Vec<TextEdit>,
    mains: &[TextEdit],
    offset: &RegionOffset,
) -> bool {
    let Some(prepared) = offset.prepared() else {
        return false;
    };
    let mut agreed: Option<Vec<TextEdit>> = None;
    for main in mains {
        if !host_position_within_region(main.range.start, offset)
            || !host_position_within_region(main.range.end, offset)
        {
            return false;
        }
        let mut beside = main.clone();
        translate_host_position_to_unprepared_virtual(&mut beside.range.start, offset);
        translate_host_position_to_unprepared_virtual(&mut beside.range.end, offset);
        let Some(mut mapped) = prepared.map_edits_beside(additional, &beside) else {
            return false;
        };
        shift_to_host(&mut mapped, offset);
        if agreed.as_ref().is_some_and(|agreed| *agreed != mapped) {
            return false;
        }
        agreed = Some(mapped);
    }
    match agreed {
        Some(mapped) => {
            *additional = mapped;
            true
        }
        None => false,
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

/// Whether `host_position` lies where the prepared document downstream
/// servers hold has no position of its own: strictly inside a gap (host text
/// such as an interpolation, which the prepared document shows replaced), or
/// on blank lines the peer deleted from the document's edges. A request
/// there would be answered for another place — the gap's start, the next or
/// previous line — so it is not made at all.
pub(crate) fn host_position_hidden_by_prepare(
    host_position: Position,
    offset: &RegionOffset,
) -> bool {
    let Some(prepared) = offset.prepared() else {
        return false;
    };
    let mut position = host_position;
    translate_host_position_to_unprepared_virtual(&mut position, offset);
    prepared.virtual_position_in_gap(position)
        || prepared.virtual_position_in_removed_lines(position)
}

/// Whether the host range reaches into a gap of the prepared document
/// `offset` maps to: host-owned text a downstream answer keyed to that range
/// (a color presentation's label) would overwrite — the prepared range may
/// even be empty there, where an edit would only insert beside it.
pub(crate) fn host_range_in_prepared_gap(host_range: Range, offset: &RegionOffset) -> bool {
    let Some(prepared) = offset.prepared() else {
        return false;
    };
    let mut range = host_range;
    translate_host_position_to_unprepared_virtual(&mut range.start, offset);
    translate_host_position_to_unprepared_virtual(&mut range.end, offset);
    prepared.virtual_range_in_gap(range)
}

/// Whether `host_position` lies within indentation or blank lines the
/// prepare peer removed from the document `offset` maps to, starts included
/// (and from where the deleted closing lines start). Downstream sees the
/// caret elsewhere instead — at the line's content, the document's start or
/// the content's end — so an edit it anchors there (a completion's replace
/// range) would not contain the caret the client asked at.
pub(crate) fn host_position_in_removed_indent(
    host_position: Position,
    offset: &RegionOffset,
) -> bool {
    let Some(prepared) = offset.prepared() else {
        return false;
    };
    let mut position = host_position;
    translate_host_position_to_unprepared_virtual(&mut position, offset);
    prepared.virtual_position_in_removed_indent(position)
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

/// Why a host position is not sent to a region's downstream servers (see
/// [`host_position_admitted`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PositionRefusal {
    /// [`host_position_hidden_by_prepare`]: no place in the prepared
    /// document.
    HiddenByPrepare,
    /// Not [`host_position_within_region_bounds`].
    OutsideRegion,
}

/// Whether a position request at `host_position` is sent to the region's
/// downstream servers, or why not: one rule for every path that answers
/// for such a request, so a shortcut answering without sending agrees with
/// the request it stands in for.
pub(crate) fn host_position_admitted(
    host_position: Position,
    offset: &RegionOffset,
    region_end: Position,
) -> Result<(), PositionRefusal> {
    if host_position_hidden_by_prepare(host_position, offset) {
        return Err(PositionRefusal::HiddenByPrepare);
    }
    if !host_position_within_region_bounds(host_position, offset, region_end) {
        return Err(PositionRefusal::OutsideRegion);
    }
    Ok(())
}

/// Translate a single host position to virtual coordinates.
///
/// Subtracts the line offset, then applies the per-line column offset for the
/// resulting virtual line. When the line underflows (stale region data / race
/// condition), column offset is NOT applied to avoid compounding the error.
/// Uses saturating arithmetic for race-condition safety.
pub(crate) fn translate_host_position_to_virtual(pos: &mut Position, offset: &RegionOffset) {
    translate_host_position_to_virtual_biased(pos, offset, Bias::Start);
}

fn translate_host_position_to_virtual_biased(
    pos: &mut Position,
    offset: &RegionOffset,
    bias: Bias,
) {
    translate_host_position_to_unprepared_virtual(pos, offset);
    if let Some(prepared) = offset.prepared() {
        *pos = prepared.to_prepared(*pos, bias);
    }
}

/// Host → V only, ignoring `offset`'s prepared map: the virtual document's
/// coordinates, before the prepared document's.
fn translate_host_position_to_unprepared_virtual(pos: &mut Position, offset: &RegionOffset) {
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
    let empty = range.start == range.end;
    translate_host_position_to_virtual_biased(&mut range.start, offset, Bias::Start);
    if empty {
        range.end = range.start;
    } else {
        translate_host_position_to_virtual_biased(&mut range.end, offset, Bias::End);
    }
}

/// Whether non-empty host `range` holds nothing of the document `offset`
/// translates it into: through a prepared map, a selection of only what the
/// peer removed (a line's indentation, a blank line at the document's edge)
/// is empty there, as no position of the prepared text lies inside it.
pub(crate) fn host_range_selects_nothing(range: Range, offset: &RegionOffset) -> bool {
    let mut virtual_range = range;
    translate_host_range_to_virtual(&mut virtual_range, offset);
    virtual_range.start >= virtual_range.end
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

    fn prepared(
        virtual_text: &str,
        layout: &super::super::prepare::VirtualLayout,
        answer: serde_json::Value,
    ) -> Arc<PreparedMap> {
        let result = serde_json::from_value(answer).unwrap();
        super::super::prepare::apply_prepare_result(virtual_text, layout, Some(result))
            .unwrap()
            .map
    }

    /// A region at host line 10, column 4, whose two virtual lines lost a
    /// two-space indent to the prepare peer.
    fn prepared_offset() -> RegionOffset {
        let virtual_text = "  if x:\n    y\n";
        let layout = super::super::prepare::VirtualLayout::single(virtual_text);
        let map = prepared(
            virtual_text,
            &layout,
            serde_json::json!({"segments": [{"type": "content", "changes": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""},
                {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": ""}
            ]}]}),
        );
        RegionOffset::new(10, 4).with_prepared(map)
    }

    #[test]
    fn a_host_position_inside_a_removed_indent_snaps_to_its_prepared_line_start() {
        // Host (11, 1) is inside V line 1's removed two-space indent: a
        // request there (on-type formatting typed on that line, say) names
        // P (1, 0), the line's start, as no column of P lies in the indent.
        let offset = prepared_offset();
        assert!(host_position_in_removed_indent(
            Position::new(11, 1),
            &offset
        ));
        let mut pos = Position::new(11, 1);
        translate_host_position_to_virtual(&mut pos, &offset);
        assert_eq!(pos, Position::new(1, 0));
    }

    #[test]
    fn a_host_range_of_only_a_removed_indent_selects_nothing() {
        let offset = prepared_offset();
        // Host line 11 is V line 1, `    y`, which lost two spaces.
        let range = |start: (u32, u32), end: (u32, u32)| {
            Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1))
        };
        assert!(host_range_selects_nothing(range((11, 0), (11, 2)), &offset));
        assert!(host_range_selects_nothing(range((11, 1), (11, 2)), &offset));
        // One kept space, or the line break before the indent, is something.
        assert!(!host_range_selects_nothing(
            range((11, 0), (11, 3)),
            &offset
        ));
        assert!(!host_range_selects_nothing(
            range((10, 11), (11, 2)),
            &offset
        ));
        // Unprepared, every character is kept.
        assert!(!host_range_selects_nothing(
            range((11, 0), (11, 2)),
            &RegionOffset::new(10, 4)
        ));
    }

    #[test]
    fn prepared_positions_compose_with_the_region_offset() {
        let offset = prepared_offset();
        // P (1, 2) is `y`: V (1, 4), host (11, 4).
        let mut pos = Position::new(1, 2);
        translate_virtual_position_to_host(&mut pos, &offset);
        assert_eq!(pos, Position::new(11, 4));
        translate_host_position_to_virtual(&mut pos, &offset);
        assert_eq!(pos, Position::new(1, 2));
    }

    #[test]
    fn a_range_ending_at_a_dedented_line_start_covers_none_of_its_indent() {
        let offset = prepared_offset();
        // P (0,0)-(1,0): the whole first line, line break included.
        let mut range = Range::new(Position::new(0, 0), Position::new(1, 0));
        translate_virtual_range_to_host(&mut range, &offset);
        assert_eq!(
            range,
            Range::new(Position::new(10, 6), Position::new(11, 0))
        );
    }

    #[test]
    fn a_host_caret_in_removed_indent_is_recognized() {
        // `prepared_offset`: host line 11 is V line 1 (`    y`), from column
        // 0, its first two columns removed.
        let offset = prepared_offset();
        for character in [0, 1] {
            assert!(
                host_position_in_removed_indent(Position::new(11, character), &offset),
                "{character}"
            );
        }
        assert!(!host_position_in_removed_indent(
            Position::new(11, 2),
            &offset
        ));
        assert!(!host_position_in_removed_indent(
            Position::new(11, 1),
            &RegionOffset::new(10, 4)
        ));
    }

    #[test]
    fn prepared_text_edits_restore_the_indent_in_host_coordinates() {
        let offset = prepared_offset();
        // A line inserted after `y` (P (1, 2)) regains the removed indent.
        let mut edits = vec![TextEdit {
            range: Range::new(Position::new(1, 3), Position::new(1, 3)),
            new_text: "\n  z".to_string(),
        }];
        assert!(translate_virtual_text_edits_to_host(
            &mut edits,
            &offset,
            EditMode::Extent
        ));
        assert_eq!(
            edits[0].range,
            Range::new(Position::new(11, 5), Position::new(11, 5))
        );
        assert_eq!(edits[0].new_text, "\n    z");
        // A refused set is left as it came.
        let reversed = TextEdit {
            range: Range::new(Position::new(1, 3), Position::new(0, 0)),
            new_text: "x".to_string(),
        };
        let mut edits = vec![reversed.clone()];
        assert!(!translate_virtual_text_edits_to_host(
            &mut edits,
            &offset,
            EditMode::Extent
        ));
        assert_eq!(edits, [reversed]);
    }

    #[test]
    fn a_refused_single_edit_is_left_as_it_came() {
        let offset = prepared_offset();
        let mut edit = TextEdit {
            range: Range::new(Position::new(1, 3), Position::new(1, 3)),
            new_text: "\n  z".to_string(),
        };
        assert!(translate_virtual_text_edit_to_host(&mut edit, &offset));
        assert_eq!(
            edit.range,
            Range::new(Position::new(11, 5), Position::new(11, 5))
        );
        let reversed = TextEdit {
            range: Range::new(Position::new(1, 3), Position::new(0, 0)),
            new_text: "x".to_string(),
        };
        let mut edit = reversed.clone();
        assert!(!translate_virtual_text_edit_to_host(&mut edit, &offset));
        assert_eq!(edit, reversed);
        // A main edit refused drops its carrier, additional edits or not.
        let mut mains = [reversed.clone()];
        assert_eq!(
            translate_virtual_main_and_additional_edits_to_host(&mut mains, None, &offset),
            None
        );
        let mut additional = vec![TextEdit {
            range: Range::new(Position::new(0, 0), Position::new(0, 0)),
            new_text: "y".to_string(),
        }];
        assert_eq!(
            translate_virtual_main_and_additional_edits_to_host(
                &mut mains,
                Some(&mut additional),
                &offset
            ),
            None
        );
    }

    #[test]
    fn edits_added_later_translate_beside_a_main_edit_already_in_host_coordinates() {
        let offset = prepared_offset();
        let edit = |start: (u32, u32), end: (u32, u32), new_text: &str| TextEdit {
            range: Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1)),
            new_text: new_text.to_string(),
        };
        // A completion rewriting `y` (P (1, 2)), with a line added at the
        // top: together as they are listed, or the line later, on resolve,
        // beside the main edit as it went out.
        let added = vec![edit((0, 0), (0, 0), "import a\n")];
        let mut mains = [edit((1, 2), (1, 3), "yield")];
        let mut together = added.clone();
        assert_eq!(
            translate_virtual_main_and_additional_edits_to_host(
                &mut mains,
                Some(&mut together),
                &offset
            ),
            Some(true)
        );
        assert_eq!(mains[0].range.start, Position::new(11, 4));
        let mut later = added.clone();
        assert!(translate_virtual_edits_beside_host_mains(
            &mut later, &mains, &offset
        ));
        assert_eq!(later, together);
        // After the first line's removed indent, in the host's columns
        // (the region starts at column 4), giving the indent back after it.
        assert_eq!(later, vec![edit((10, 6), (10, 6), "import a\n  ")]);

        // Beside both ranges of an insert/replace edit, mapping alike.
        let both = [
            edit((11, 4), (11, 4), "yield"),
            edit((11, 4), (11, 5), "yield"),
        ];
        let mut later = added.clone();
        assert!(translate_virtual_edits_beside_host_mains(
            &mut later, &both, &offset
        ));
        assert_eq!(later, together);

        // Refused, the edits left as they came: no main edit to check them
        // beside, one outside the region, one they meet, or no map.
        let refused = |added: &[TextEdit], mains: &[TextEdit], offset: &RegionOffset| {
            let mut later = added.to_vec();
            let kept = translate_virtual_edits_beside_host_mains(&mut later, mains, offset);
            assert_eq!(later, added);
            !kept
        };
        assert!(refused(&added, &[], &offset));
        assert!(refused(&added, &[edit((9, 0), (9, 1), "yield")], &offset));
        assert!(refused(&added, &[edit((10, 2), (10, 3), "yield")], &offset));
        assert!(refused(&[edit((1, 3), (1, 3), "z")], &mains, &offset));
        assert!(refused(&added, &mains, &RegionOffset::new(10, 4)));
    }

    #[test]
    fn unprepared_text_edits_translate_as_ranges() {
        let mut edits = vec![TextEdit {
            range: Range::new(Position::new(0, 1), Position::new(1, 0)),
            new_text: "\nz".to_string(),
        }];
        assert!(translate_virtual_text_edits_to_host(
            &mut edits,
            &RegionOffset::new(10, 4),
            EditMode::Extent
        ));
        assert_eq!(
            edits[0].range,
            Range::new(Position::new(10, 5), Position::new(11, 0))
        );
        assert_eq!(edits[0].new_text, "\nz");
    }

    #[test]
    fn offsets_compare_unequal_once_a_prepared_map_differs() {
        assert_ne!(prepared_offset(), RegionOffset::new(10, 4));
        assert_eq!(prepared_offset(), prepared_offset());
    }

    #[test]
    fn a_host_position_inside_a_prepared_gap_is_hidden() {
        use super::super::prepare::{SegmentKind, VirtualLayout};
        // `x = ${a}` at host line 10, the interpolation a gap.
        let virtual_text = "x =     \n";
        let layout = VirtualLayout::from_pieces(
            virtual_text,
            [
                (SegmentKind::Content, 0..4, String::new()),
                (SegmentKind::Gap, 4..8, "${a}".to_string()),
                (SegmentKind::Content, 8..9, String::new()),
            ],
        );
        let map = prepared(
            virtual_text,
            &layout,
            serde_json::json!({"segments": [
                {"type": "content"}, {"type": "gap", "content": "None"}, {"type": "content"}
            ]}),
        );
        let offset = RegionOffset::new(10, 0).with_prepared(map);
        assert!(host_position_hidden_by_prepare(
            Position::new(10, 6),
            &offset
        ));
        // Its edges are not inside it.
        for character in [2, 4, 8] {
            assert!(
                !host_position_hidden_by_prepare(Position::new(10, character), &offset),
                "{character}"
            );
        }
        // An unprepared offset hides nothing.
        assert!(!host_position_hidden_by_prepare(
            Position::new(10, 6),
            &RegionOffset::new(10, 0)
        ));
    }

    #[test]
    fn a_host_position_on_removed_edge_lines_is_hidden() {
        use super::super::prepare::VirtualLayout;
        // `''\n  foo\n''` at host line 10: the opening line goes, and the
        // indent of `foo`.
        let virtual_text = "\n  foo\n";
        let map = prepared(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            serde_json::json!({"segments": [{"type": "content", "changes": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}}, "newText": ""},
                {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": ""}
            ]}]}),
        );
        let offset = RegionOffset::new(10, 0).with_prepared(map);
        assert!(host_position_hidden_by_prepare(
            Position::new(10, 0),
            &offset
        ));
        // A removed indent is no removed line: a request there stands for
        // the line's content.
        assert!(!host_position_hidden_by_prepare(
            Position::new(11, 0),
            &offset
        ));
        assert!(!host_position_hidden_by_prepare(
            Position::new(11, 3),
            &offset
        ));
    }

    #[test]
    fn an_empty_host_range_inside_a_replaced_gap_stays_empty() {
        use super::super::prepare::{SegmentKind, VirtualLayout};
        // `x = ${a}` at host line 10, the interpolation shown as `None`.
        let virtual_text = "x =     \n";
        let layout = VirtualLayout::from_pieces(
            virtual_text,
            [
                (SegmentKind::Content, 0..4, String::new()),
                (SegmentKind::Gap, 4..8, "${a}".to_string()),
                (SegmentKind::Content, 8..9, String::new()),
            ],
        );
        let map = prepared(
            virtual_text,
            &layout,
            serde_json::json!({"segments": [
                {"type": "content"}, {"type": "gap", "content": "None"}, {"type": "content"}
            ]}),
        );
        let offset = RegionOffset::new(10, 0).with_prepared(map);
        let mut range = Range::new(Position::new(10, 6), Position::new(10, 6));
        translate_host_range_to_virtual(&mut range, &offset);
        assert_eq!(range.start, range.end, "{range:?}");
    }

    #[test]
    fn a_range_clamping_to_one_prepared_offset_stays_empty() {
        use super::super::prepare::{SegmentKind, VirtualLayout};
        // `ab${x}` on host line 10, the interpolation prepared as nothing.
        let virtual_text = "ab    \ncd";
        let layout = VirtualLayout::from_pieces(
            virtual_text,
            [
                (SegmentKind::Content, 0..2, String::new()),
                (SegmentKind::Gap, 2..6, "${x}".to_string()),
                (SegmentKind::Content, 6..9, String::new()),
            ],
        );
        let map = prepared(
            virtual_text,
            &layout,
            serde_json::json!({"segments": [
                {"type": "content"}, {"type": "gap", "content": ""}, {"type": "content"}
            ]}),
        );
        let offset = RegionOffset::new(10, 0).with_prepared(map);
        let mut range = Range::new(Position::new(0, 2), Position::new(0, 100));
        translate_virtual_range_to_host(&mut range, &offset);
        assert_eq!(range.start, range.end, "{range:?}");
    }

    #[test]
    fn a_range_ending_inside_a_replaced_gap_covers_its_host_text() {
        use super::super::prepare::{SegmentKind, VirtualLayout};
        // `x = ${a}` at host line 10, the interpolation shown as `None`.
        let virtual_text = "x =     \n";
        let layout = VirtualLayout::from_pieces(
            virtual_text,
            [
                (SegmentKind::Content, 0..4, String::new()),
                (SegmentKind::Gap, 4..8, "${a}".to_string()),
                (SegmentKind::Content, 8..9, String::new()),
            ],
        );
        let map = prepared(
            virtual_text,
            &layout,
            serde_json::json!({"segments": [
                {"type": "content"}, {"type": "gap", "content": "None"}, {"type": "content"}
            ]}),
        );
        let offset = RegionOffset::new(10, 0).with_prepared(map);
        // A diagnostic on `No` of `None`: the gap's start through its end.
        let mut range = Range::new(Position::new(0, 4), Position::new(0, 6));
        translate_virtual_range_to_host(&mut range, &offset);
        assert_eq!(
            range,
            Range::new(Position::new(10, 4), Position::new(10, 8))
        );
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
}
