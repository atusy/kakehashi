//! Token collection from tree-sitter queries.
//!
//! This module handles the collection of raw tokens from a single document's
//! highlight query, including multiline token handling and byte-to-UTF16 conversion.

use std::cell::OnceCell;

use crate::cancel::is_cancelled_periodically;
use crate::config::CaptureMappings;
use crate::language::query_directives::CaptureRange;
use crate::text::position::Utf16LineIndex;
use tree_sitter::{Node, Query, QueryCursor, StreamingIterator, Tree};

use super::interpolation::{CaptureRole, Delimiters, Interpolation, InterpolationFinder};
use super::legend::{CaptureResult, resolve_capture};

/// Check whether an effective capture span is strictly contained within any
/// exclusion range.
///
/// A node is excluded only if it is **properly inside** a range — meaning fully
/// contained but NOT exactly equal. Nodes whose range exactly equals an exclusion
/// range are preserved; conflicts at the same position are resolved downstream
/// by the sweep line algorithm in `finalize_tokens()`.
fn is_in_exclusion_range(capture_range: std::ops::Range<usize>, ranges: &[(usize, usize)]) -> bool {
    let node_start = capture_range.start;
    let node_end = capture_range.end;
    ranges.iter().any(|&(range_start, range_end)| {
        node_start >= range_start
            && node_end <= range_end
            && (node_start != range_start || node_end != range_end)
    })
}

/// Fetch `row`'s cached UTF-16 index, building it on first use for that row.
///
/// A single line commonly receives a start/end pair of `byte_to_utf16`
/// queries per capture, times however many captures land on that line.
/// Returning the index (rather than resolving one column per call) lets a
/// caller reuse a single lookup for both the start and end column of one
/// token, on top of caching by line number turning what would be an
/// O(line_len) rescan per query into one O(line_len) build plus O(log
/// line_len) lookups.
///
/// `row` must be the CONTENT-local row (`start_pos.row` / the multiline
/// loop's `row`), not the host-absolute line — this cache is scoped to one
/// `collect_host_tokens` call, and an injection can start deep into a large
/// host document. Indexing by the absolute host line would resize the
/// vector to cover every line from 0 up to that point (e.g. a one-line
/// injection at host line 10,000 forcing a 10,001-element vector) for a
/// cache that only ever holds a handful of entries. The content-local row
/// is dense and small (bounded by the content's own line count), which is
/// what makes `Vec<Option<_>>` — O(1), no hashing, cache-friendly — a better
/// fit here than a `HashMap`.
fn cached_line_index<'a>(
    cache: &'a mut Vec<Option<Utf16LineIndex>>,
    row: usize,
    line_text: &str,
) -> &'a Utf16LineIndex {
    if row >= cache.len() {
        cache.resize_with(row + 1, || None);
    }
    cache[row].get_or_insert_with(|| Utf16LineIndex::new(line_text))
}

/// The priority of a pattern without `#set! priority`.
const DEFAULT_PRIORITY: u32 = 100;

/// Extract the `#set! priority N` value for a pattern, defaulting to 100.
///
/// Only pattern-level settings (where `capture_id` is `None`) are considered.
/// Per-capture priority (`capture_id: Some(_)`) is ignored — no shipped queries use it.
fn parse_priority_for_pattern(query: &Query, pattern_index: usize) -> u32 {
    for prop in query.property_settings(pattern_index) {
        if prop.key.as_ref() == "priority"
            && prop.capture_id.is_none()
            && let Some(ref value) = prop.value
        {
            match value.parse::<u32>() {
                Ok(n) => return n,
                Err(_) => {
                    log::warn!(
                        target: "kakehashi::semantic",
                        "Invalid #set! priority value {:?} in pattern {}, using default {}",
                        value, pattern_index, DEFAULT_PRIORITY
                    );
                }
            }
        }
    }
    DEFAULT_PRIORITY
}

/// The semantic role of a collected token.
///
/// Mirrors the relevant variants of [`CaptureResult`] but lives on the
/// collected token, encoding token roles as distinct variants rather than
/// magic-string conventions.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TokenKind {
    /// Normal semantic token, pre-resolved to its legend `(token_type, modifiers)`
    /// indices (e.g., keyword → `(1, 0)`, variable.readonly → `(17, 1 << 2)`).
    Mapped(u32, u32),
    /// User-config mapping to a value not in the legend. Competes in the sweep
    /// line like a mapped token but emits nothing at encode time (where the
    /// carried name is logged). Off the hot path — only occurs on misconfig.
    /// Stored as `Box<str>` (not `String`) to keep `TokenKind`/`RawToken` small,
    /// since this variant is the largest and never needs to grow.
    MappedUnknown(Box<str>),
    /// Transparent breakpoint-only token — not emitted as a semantic token.
    Transparent,
    /// `@none` capture, or code interpolated into a string — punches holes in
    /// parent tokens during pre-processing.
    NoneCapture,
}

impl TokenKind {
    /// The kind of token a resolved capture is collected as, or `None` when
    /// it is not collected.
    fn of_capture(result: CaptureResult) -> Option<Self> {
        match result {
            CaptureResult::Suppressed => None,
            CaptureResult::Mapped(token_type, modifiers) => {
                Some(Self::Mapped(token_type, modifiers))
            }
            CaptureResult::MappedUnknown(name) => Some(Self::MappedUnknown(name)),
            CaptureResult::Transparent => Some(Self::Transparent),
            CaptureResult::NoneCapture => Some(Self::NoneCapture),
        }
    }

    /// Returns `true` for tokens that compete for winner selection in the sweep
    /// line. `MappedUnknown` competes (historical behavior) but is dropped at
    /// encode time, so it is included here.
    pub(crate) fn is_emitted(&self) -> bool {
        matches!(self, TokenKind::Mapped(..) | TokenKind::MappedUnknown(_))
    }
}

/// Represents a token before delta encoding with all position information.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RawToken {
    /// 0-indexed line number in the host document
    pub line: usize,
    /// UTF-16 column position within the line
    pub column: usize,
    /// Length in UTF-16 code units
    pub length: usize,
    /// The semantic role of this token.
    pub kind: TokenKind,
    /// Injection depth (0 = host document)
    pub depth: usize,
    /// Index of the query pattern that produced this token.
    /// Within a single query, later patterns (higher index) are more specific
    /// and override earlier ones when priority, depth, and node_byte_len all tie.
    pub pattern_index: usize,
    /// Priority from `#set! priority N` directive (default 100).
    /// Higher values win during overlap resolution.
    pub priority: u32,
    /// Byte length of the tree-sitter node that produced this token. For code
    /// interpolated into a string, one less than that of the string, so that
    /// only the string and larger nodes count as its ancestors.
    ///
    /// Encodes node specificity (smaller nodes are more specific than larger
    /// ancestor nodes). Used in two places:
    /// 1. Sweep-line overlap resolution: smaller nodes win over larger nodes
    ///    at the same priority and depth (via inverse comparison in `token_priority`)
    /// 2. `@none` pre-processing: determines parent/child relationships when
    ///    splitting tokens around `@none` regions
    pub node_byte_len: usize,
}

impl RawToken {
    /// Create a new token with the same identity (kind, depth, pattern_index,
    /// priority, node_byte_len) but at a different position and length.
    pub(crate) fn with_span(&self, line: usize, column: usize, length: usize) -> Self {
        Self {
            line,
            column,
            length,
            ..self.clone()
        }
    }
}

/// Represents the line/column boundaries of an injection region in the host document.
///
/// Used to exclude host tokens that fall inside active injection regions during finalization.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ActiveInjectionBounds {
    /// Start line (0-indexed)
    pub start_line: usize,
    /// Start column (UTF-16)
    pub start_col: usize,
    /// End line (0-indexed)
    pub end_line: usize,
    /// End column (UTF-16)
    pub end_col: usize,
}

/// Build an ascending index of the byte offset at which each line starts.
///
/// `line_starts[0]` is always 0; every subsequent entry is the byte just after
/// a `\n`. Built once per request and shared across all injections so that
/// byte→line/col conversions are binary searches instead of O(offset) scans of
/// the host text (which made token collection O(injections × document size)).
/// Scanning raw bytes for `\n` is safe because UTF-8 never places `0x0A` inside
/// a multi-byte sequence.
pub(super) fn build_line_start_bytes(host_text: &str) -> Vec<usize> {
    let mut starts = Vec::with_capacity(host_text.len() / 32 + 1);
    starts.push(0);
    for (i, b) in host_text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

/// Calculate the `(line_start_byte, line_end_byte)` host-coordinate offsets for one
/// row of a multiline token, mapping from injected-content to host coordinates.
fn calculate_line_byte_offsets(
    row: usize,
    start_pos: tree_sitter::Point,
    end_pos: tree_sitter::Point,
    content_start_col: usize,
    content_line_len: usize,
    prefix_byte_widths: &[usize],
) -> (usize, usize) {
    // For blockquote injections, continuation lines have a byte prefix (e.g., "> ")
    // that shifts the actual content start. For normal injections this is 0.
    let prefix_width = prefix_byte_widths.get(row).copied().unwrap_or(0);

    // Calculate start byte offset for this line
    let line_start = if row == start_pos.row {
        if row == 0 {
            content_start_col + start_pos.column
        } else {
            start_pos.column
        }
    } else {
        // Continuation lines start after the prefix (e.g., after "> ")
        prefix_width
    };

    // Calculate end byte offset for this line
    let line_end = if row == end_pos.row {
        if row == 0 {
            content_start_col + end_pos.column
        } else {
            end_pos.column
        }
    } else {
        // Non-final lines: end at injected content's line end (not host line end)
        if row == 0 {
            content_start_col + content_line_len
        } else {
            content_line_len
        }
    };

    (line_start, line_end)
}

/// Compute effective per-line byte prefix widths for a multiline token.
///
/// For both host-level and injection-level tokens, detects **structural prefix
/// children** — named descendants that start at or before the line-leading prefix
/// boundary, span a single line, and end after the boundary — to prevent tokens
/// from spanning line-leading prefixes (e.g., blockquote `> ` markers).
///
/// For host-level tokens (`prefix_byte_widths` is empty), the prefix boundary is
/// column 0. For injection-level tokens (`prefix_byte_widths` is non-empty), the
/// boundary is the outer prefix width for each row.
///
/// A **relative inner-prefix width bound** (`inner_prefix_max = start_col - outer_at_start_row`)
/// is applied uniformly to all rows to prevent false positives. A candidate structural
/// prefix on row R is accepted only when its inner width `(ce.column - row_outer)`
/// does not exceed this bound. This correctly identifies blockquote `> ` continuations
/// (same inner width as the start row's inner prefix) while rejecting content nodes
/// like Python `string_end """` that end further past the outer boundary.
fn effective_prefix_widths(node: &Node, prefix_byte_widths: &[usize]) -> Vec<usize> {
    let start_col = node.start_position().column;
    let start_row = node.start_position().row;

    // For host-level tokens starting at col 0 with no outer prefix: no prefix to detect.
    if start_col == 0 && prefix_byte_widths.is_empty() {
        return Vec::new();
    }

    // Start with the outer prefix widths (empty for host-level tokens).
    let mut prefix_widths = prefix_byte_widths.to_vec();

    // The maximum inner-prefix width (relative to the outer prefix boundary) is
    // determined by the node's start row: `start_col - outer_at_start_row`.
    // Structural prefix children on ALL rows (start and continuation) must have
    // inner width ≤ this bound. This prevents content nodes that happen to start
    // at the outer prefix boundary (e.g., Python `string_end """`) from being
    // mistaken for structural prefixes.
    let row_0_outer = prefix_byte_widths.get(start_row).copied().unwrap_or(0);
    let inner_prefix_max = start_col.saturating_sub(row_0_outer);

    if inner_prefix_max == 0 {
        // No inner prefix possible (node starts exactly at the outer prefix boundary).
        return prefix_widths;
    }

    // Walk ALL named descendants (not just direct children) to find structural
    // prefix nodes. In Markdown, block_continuation nodes may be nested inside
    // intermediate nodes like code_fence_content or atx_heading.
    //
    // A structural prefix child on row R must:
    //   - start at or before the outer prefix boundary for row R
    //   - span exactly one line
    //   - end after the outer prefix boundary
    //   - have inner width (ce.column - row_outer) ≤ inner_prefix_max
    //     (guards against content nodes starting at the boundary on any row)
    let mut cursor = node.walk();
    let mut descended = cursor.goto_first_child();
    while descended {
        let child = cursor.node();
        if child.is_named() {
            let cs = child.start_position();
            let ce = child.end_position();
            let row_outer = prefix_byte_widths.get(cs.row).copied().unwrap_or(0);
            if cs.column <= row_outer
                && ce.row == cs.row
                && ce.column > row_outer
                && (ce.column - row_outer) <= inner_prefix_max
            {
                let row = cs.row;
                if row >= prefix_widths.len() {
                    prefix_widths.resize(row + 1, 0);
                }
                if prefix_widths[row] < ce.column {
                    prefix_widths[row] = ce.column;
                }
            }
        }
        // Depth-first traversal: try child, then sibling, then backtrack
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                descended = false;
                break;
            }
        }
    }
    prefix_widths
}

/// Turns capture ranges into tokens in host document coordinates.
struct TokenEmitter<'a> {
    host_lines: &'a [&'a str],
    content_lines: Vec<&'a str>,
    content_start_line: usize,
    content_start_col: usize,
    supports_multiline: bool,
    /// Lazily-built byte->UTF-16 lookup per content line, shared across every
    /// range emitted. See `cached_line_index`.
    utf16_cache: Vec<Option<Utf16LineIndex>>,
    cancel: Option<&'a crate::cancel::CancelToken>,
}

impl TokenEmitter<'_> {
    /// Append `token` to `out`, positioned at `range`; a range over several
    /// lines may become one token per line, starting after the byte widths that
    /// `prefix_widths` gives for each.
    ///
    /// Returns `false` when cancelled, leaving `out` incomplete.
    fn emit<W: AsRef<[usize]>>(
        &mut self,
        range: &CaptureRange,
        prefix_widths: impl FnOnce() -> W,
        token: RawToken,
        work_items: &mut usize,
        out: &mut Vec<RawToken>,
    ) -> bool {
        let start_pos = range.start_point;
        let end_pos = range.end_point;

        // A trailing-newline range is only normalized early when raw
        // multiline identity is not requested. Top-level host collection
        // keeps that endpoint so finalize can recognize an exact injection
        // span before converting it back to single-line LSP tokens.
        let is_single_line = start_pos.row == end_pos.row;
        let is_trailing_newline = end_pos.row == start_pos.row + 1 && end_pos.column == 0;

        if is_single_line || (is_trailing_newline && !self.supports_multiline) {
            // Single-line token: emit as before
            let host_line = self.content_start_line + start_pos.row;
            let host_line_text = self.host_lines.get(host_line).unwrap_or(&"");

            let byte_offset_in_host = if start_pos.row == 0 {
                self.content_start_col + start_pos.column
            } else {
                start_pos.column
            };
            let line_index =
                cached_line_index(&mut self.utf16_cache, start_pos.row, host_line_text);
            let start_utf16 = line_index.byte_to_utf16(byte_offset_in_host);

            // For trailing newline case, use the line length as end position
            let end_byte_offset_in_host = if is_trailing_newline {
                host_line_text.len()
            } else if start_pos.row == 0 {
                self.content_start_col + end_pos.column
            } else {
                end_pos.column
            };
            let end_utf16 = line_index.byte_to_utf16(end_byte_offset_in_host);

            out.push(RawToken {
                line: host_line,
                column: start_utf16,
                length: end_utf16 - start_utf16,
                ..token
            });
        } else {
            let prefix_widths = prefix_widths();
            let prefix_widths = prefix_widths.as_ref();

            if self.supports_multiline && prefix_widths.is_empty() {
                // Multiline token with client support AND no prefix widths:
                // emit a single token spanning multiple lines.
                let host_start_line = self.content_start_line + start_pos.row;
                let host_end_line = self.content_start_line + end_pos.row;

                let host_start_line_text = self.host_lines.get(host_start_line).unwrap_or(&"");
                let start_byte_offset = if start_pos.row == 0 {
                    self.content_start_col + start_pos.column
                } else {
                    start_pos.column
                };
                let start_utf16 =
                    cached_line_index(&mut self.utf16_cache, start_pos.row, host_start_line_text)
                        .byte_to_utf16(start_byte_offset);

                let mut total_length_utf16 = 0usize;
                for row in start_pos.row..=end_pos.row {
                    if is_cancelled_periodically(self.cancel, work_items) {
                        return false;
                    }
                    let host_row = self.content_start_line + row;
                    let line_text = self.host_lines.get(host_row).unwrap_or(&"");
                    let content_line_len =
                        self.content_lines.get(row).map(|l| l.len()).unwrap_or(0);

                    let (line_start, line_end) = calculate_line_byte_offsets(
                        row,
                        start_pos,
                        end_pos,
                        self.content_start_col,
                        content_line_len,
                        prefix_widths,
                    );

                    let line_index = cached_line_index(&mut self.utf16_cache, row, line_text);
                    let line_start_utf16 = line_index.byte_to_utf16(line_start);
                    let line_end_utf16 = line_index.byte_to_utf16(line_end);
                    total_length_utf16 += line_end_utf16 - line_start_utf16;

                    if row < end_pos.row {
                        total_length_utf16 += 1;
                    }
                }

                log::trace!(
                    target: "kakehashi::semantic",
                    "[MULTILINE_TOKEN] kind={:?} lines={}..{} host_lines={}..{} length={}",
                    token.kind, start_pos.row, end_pos.row,
                    host_start_line, host_end_line, total_length_utf16
                );

                out.push(RawToken {
                    line: host_start_line,
                    column: start_utf16,
                    length: total_length_utf16,
                    ..token
                });
            } else {
                // Either no multiline support OR prefix widths present:
                // split into per-line tokens.
                for row in start_pos.row..=end_pos.row {
                    if is_cancelled_periodically(self.cancel, work_items) {
                        return false;
                    }
                    let host_row = self.content_start_line + row;
                    let host_line_text = self.host_lines.get(host_row).unwrap_or(&"");
                    let content_line_len =
                        self.content_lines.get(row).map(|l| l.len()).unwrap_or(0);

                    let (line_start_byte, line_end_byte) = calculate_line_byte_offsets(
                        row,
                        start_pos,
                        end_pos,
                        self.content_start_col,
                        content_line_len,
                        prefix_widths,
                    );

                    let line_index = cached_line_index(&mut self.utf16_cache, row, host_line_text);
                    let start_utf16 = line_index.byte_to_utf16(line_start_byte);
                    let end_utf16 = line_index.byte_to_utf16(line_end_byte);

                    if end_utf16 > start_utf16 {
                        out.push(token.with_span(host_row, start_utf16, end_utf16 - start_utf16));
                    }
                }
            }
        }
        true
    }
}

/// Collect tokens from a single document's highlight query (no injection processing),
/// mapping positions from content-local to host document coordinates.
///
/// `host_line_starts` must come from [`build_line_start_bytes`] for `host_text`;
/// it is built once per request so the per-injection byte→line/col mapping below
/// is a binary search rather than an O(content_start_byte) scan.
///
/// When `supports_multiline` is false, multiline tokens are split into per-line tokens
/// for clients that lack `multilineTokenSupport` (LSP 3.16.0+).
///
/// Returns `false` when collection observes cancellation. Any tokens already
/// appended in that case are incomplete and must be discarded by the caller.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_host_tokens(
    text: &str,
    tree: &Tree,
    query: &Query,
    filetype: Option<&str>,
    capture_mappings: Option<&CaptureMappings>,
    host_text: &str,
    host_lines: &[&str],
    host_line_starts: &[usize],
    content_start_byte: usize,
    depth: usize,
    supports_multiline: bool,
    exclusion_ranges: &[(usize, usize)],
    prefix_byte_widths: &[usize],
    cancel: Option<&crate::cancel::CancelToken>,
    all_tokens: &mut Vec<RawToken>,
) -> bool {
    // Validate content_start_byte is within bounds to prevent slice panics
    // This can happen during concurrent edits when document text shortens
    if content_start_byte > host_text.len() {
        return false;
    }

    if crate::cancel::is_cancelled(cancel) {
        return false;
    }

    // One atomic cancellation load per 64 query/capture/line work items keeps
    // cancellation latency bounded without putting an atomic on every token.
    let mut work_items = 0usize;

    // Calculate position mapping from content-local to host document.
    // Largest line whose start byte is <= content_start_byte; line_starts[0] == 0,
    // so the predicate holds for at least one element.
    let content_start_line = host_line_starts
        .partition_point(|&s| s <= content_start_byte)
        .saturating_sub(1);
    let content_start_col = content_start_byte
        - host_line_starts
            .get(content_start_line)
            .copied()
            .unwrap_or(0);

    let mut emitter = TokenEmitter {
        host_lines,
        content_lines: text.lines().collect(),
        content_start_line,
        content_start_col,
        supports_multiline,
        utf16_cache: Vec::new(),
        cancel,
    };

    // A document repeats a few capture names many times, and resolving one
    // hashes it once per mapping layer.
    let captures = vec![OnceCell::new(); query.capture_names().len()];

    let mut interpolations = InterpolationFinder::default();

    // Collect tokens from this document's highlight query
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), text.as_bytes());

    while let Some(m) = matches.next() {
        if is_cancelled_periodically(cancel, &mut work_items) {
            return false;
        }
        let priority = parse_priority_for_pattern(query, m.pattern_index);
        let filtered_captures = crate::language::filter_captures(query, m, text);
        let mut delimiters = None;

        for c in filtered_captures {
            if is_cancelled_periodically(cancel, &mut work_items) {
                return false;
            }
            let node = c.node;
            let capture_range =
                crate::language::query_directives::capture_range(query, m, c.index, node, text);

            // Node byte length for specificity: smaller nodes win in sweep line
            let node_byte_len = node.end_byte() - node.start_byte();

            let (role, kind) = captures[c.index as usize].get_or_init(|| {
                let name = query.capture_names()[c.index as usize];
                let resolved = resolve_capture(name, filetype, capture_mappings);
                (CaptureRole::of(name), TokenKind::of_capture(resolved))
            });
            if *role == CaptureRole::Delimiter {
                delimiters = Some(Delimiters::extended(delimiters, node));
            }
            let Some(kind) = kind else {
                continue;
            };

            // Skip captures that fall within a child injection region
            if is_in_exclusion_range(
                capture_range.start_byte..capture_range.end_byte,
                exclusion_ranges,
            ) {
                continue;
            }

            if *role == CaptureRole::String {
                interpolations.add_string(node);
            }

            let token = RawToken {
                line: 0,
                column: 0,
                length: 0,
                kind: kind.clone(),
                depth,
                pattern_index: m.pattern_index,
                priority,
                node_byte_len,
            };
            // Compute effective prefix widths: injection-level widths
            // are passed in; HOST-level nodes detect structural prefix
            // children to avoid spanning line-leading prefixes.
            let prefix_widths = || effective_prefix_widths(&node, prefix_byte_widths);
            if !emitter.emit(
                &capture_range,
                prefix_widths,
                token,
                &mut work_items,
                all_tokens,
            ) {
                return false;
            }
        }
        if let Some(delimiters) = delimiters {
            interpolations.add_delimiters(delimiters);
        }
    }

    let Some(interpolations) = interpolations.find(text, cancel, &mut work_items) else {
        return false;
    };
    // The strings around the current interpolation, with their prefix widths.
    let mut open_strings: Vec<(Node, Vec<usize>)> = Vec::new();
    for Interpolation { string, range } in interpolations {
        if is_cancelled_periodically(cancel, &mut work_items) {
            return false;
        }
        if is_in_exclusion_range(range.start_byte..range.end_byte, exclusion_ranges) {
            continue;
        }
        // Code is not string text, so treat it like an explicit `@none`.
        let token = RawToken {
            line: 0,
            column: 0,
            length: 0,
            kind: TokenKind::NoneCapture,
            depth,
            pattern_index: 0,
            priority: DEFAULT_PRIORITY,
            // Cuts reach the tokens of larger nodes. Those smaller than the string
            // are inside it, like a variable with a computed name.
            node_byte_len: string.byte_range().len() - 1,
        };
        let emitted = emitter.emit(
            &range,
            // Further lines have to start where those of the string token start.
            || {
                // The widths go by line of the document, so keeping those of
                // every string would take memory quadratic in the length of the document.
                open_strings.retain(|(open, _)| open.end_byte() > range.start_byte);
                let known = open_strings.iter().position(|(open, _)| *open == string);
                let index = known.unwrap_or_else(|| {
                    let widths = effective_prefix_widths(&string, prefix_byte_widths);
                    open_strings.push((string, widths));
                    open_strings.len() - 1
                });
                &open_strings[index].1
            },
            token,
            &mut work_items,
            all_tokens,
        );
        if !emitted {
            return false;
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── TokenKind::is_emitted tests ──────────────────────────────────

    #[test]
    fn is_emitted_returns_true_for_mapped() {
        assert!(TokenKind::Mapped(1, 0).is_emitted());
    }

    #[test]
    fn is_emitted_returns_true_for_mapped_unknown() {
        // MappedUnknown competes in the sweep line (then dropped at encode),
        // matching the historical behavior of an invalid user mapping.
        assert!(TokenKind::MappedUnknown("bogus".into()).is_emitted());
    }

    #[test]
    fn is_emitted_returns_false_for_transparent() {
        assert!(!TokenKind::Transparent.is_emitted());
    }

    #[test]
    fn is_emitted_returns_false_for_none_capture() {
        assert!(!TokenKind::NoneCapture.is_emitted());
    }

    // ── is_in_exclusion_range tests ──────────────────────────────────

    fn parse_with_language(text: &str, language: tree_sitter::Language) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        parser.parse(text, None).unwrap()
    }

    /// Helper: parse `text` with the given language and return the root node's
    /// first child (or root itself) for exclusion-range testing.
    fn parse_rust_tree(text: &str) -> tree_sitter::Tree {
        parse_with_language(text, tree_sitter_rust::LANGUAGE.into())
    }

    #[test]
    fn is_in_exclusion_range_empty_ranges_returns_false() {
        let tree = parse_rust_tree("fn main() {}");
        let root = tree.root_node();
        assert!(
            !is_in_exclusion_range(root.byte_range(), &[]),
            "Empty exclusion ranges should never match"
        );
    }

    #[test]
    fn is_in_exclusion_range_exact_match_not_excluded() {
        let tree = parse_rust_tree("fn main() {}");
        let root = tree.root_node();
        // Root node spans [0, 12) — exactly matches the exclusion range.
        // Exact match should NOT be excluded (the sweep line splitter in
        // `finalize_tokens` resolves same-position conflicts).
        // This matches the Markdown heading case: @markup.heading.1 is captured on
        // the same node as the markdown_inline injection content.
        assert!(
            !is_in_exclusion_range(root.byte_range(), &[(0, 12)]),
            "Exact match should NOT be excluded"
        );
    }

    #[test]
    fn effective_prefix_widths_variable_width_block_continuation() {
        // In `> # foo\n>\n`, the atx_heading spans [0,2]-[1,1].
        // The block_continuation on line 1 is just `>` (no trailing space),
        // ending at col 1 — shorter than the heading's start_col of 2.
        // The prefix detection must still recognize this as a structural prefix
        // to prevent the heading token from leaking onto the empty `>` line.
        let text = "> # foo\n>\n> bar\n>\n";
        let tree = parse_with_language(text, tree_sitter_md::LANGUAGE.into());
        // Navigate: document > section > block_quote > section > atx_heading
        let root = tree.root_node();
        let block_quote = root.child(0).unwrap().child(0).unwrap();
        assert_eq!(block_quote.kind(), "block_quote");
        let section = block_quote.named_child(1).unwrap();
        assert_eq!(section.kind(), "section");
        let heading = section.named_child(0).unwrap();
        assert_eq!(heading.kind(), "atx_heading");
        assert_eq!(heading.start_position().column, 2);
        assert_eq!(heading.end_position().row, 1);

        let widths = effective_prefix_widths(&heading, &[]);
        // Row 1 must have a non-zero width to prevent the heading from leaking
        assert!(
            widths.len() > 1 && widths[1] > 0,
            "Variable-width block_continuation (`>` without space) must still be \
             detected as structural prefix. Got widths: {:?}",
            widths
        );
    }

    #[test]
    fn is_in_exclusion_range_strictly_contained() {
        // "fn" keyword node spans bytes [0, 2), which is strictly inside [0, 12)
        let tree = parse_rust_tree("fn main() {}");
        let fn_node = tree.root_node().child(0).unwrap().child(0).unwrap();
        assert_eq!((fn_node.start_byte(), fn_node.end_byte()), (0, 2));
        assert!(
            is_in_exclusion_range(fn_node.byte_range(), &[(0, 12)]),
            "Node strictly inside range should be excluded"
        );
    }

    #[test]
    fn is_in_exclusion_range_partial_overlap_start_not_excluded() {
        let tree = parse_rust_tree("fn main() {}");
        let root = tree.root_node();
        // Root [0, 12), range [0, 3) — root extends beyond range → not contained
        assert!(
            !is_in_exclusion_range(root.byte_range(), &[(0, 3)]),
            "Node extending beyond range should NOT be excluded"
        );
    }

    #[test]
    fn is_in_exclusion_range_partial_overlap_end_not_excluded() {
        let tree = parse_rust_tree("fn main() {}");
        let root = tree.root_node();
        // Root [0, 12), range [10, 15) — root starts before range → not contained
        assert!(
            !is_in_exclusion_range(root.byte_range(), &[(10, 15)]),
            "Node starting before range should NOT be excluded"
        );
    }

    #[test]
    fn is_in_exclusion_range_no_overlap_before() {
        // "fn" keyword node spans bytes [0, 2)
        let tree = parse_rust_tree("fn main() {}");
        let fn_node = tree.root_node().child(0).unwrap().child(0).unwrap(); // fn keyword
        let start = fn_node.start_byte();
        let end = fn_node.end_byte();
        assert_eq!((start, end), (0, 2));
        // Range is entirely after the node
        assert!(!is_in_exclusion_range(fn_node.byte_range(), &[(5, 10)]));
    }

    #[test]
    fn is_in_exclusion_range_no_overlap_after() {
        let tree = parse_rust_tree("fn main() {}");
        let fn_node = tree.root_node().child(0).unwrap().child(0).unwrap();
        // Range is entirely before the node (empty range at byte 0 doesn't overlap [0, 2))
        // Actually [0, 0) is empty so no overlap. Let's use a range that ends at node start.
        assert!(!is_in_exclusion_range(fn_node.byte_range(), &[(10, 12)]));
    }

    #[test]
    fn is_in_exclusion_range_adjacent_not_overlapping() {
        // Node [0, 2), range [2, 5) — these are adjacent but NOT overlapping
        let tree = parse_rust_tree("fn main() {}");
        let fn_node = tree.root_node().child(0).unwrap().child(0).unwrap();
        assert_eq!(fn_node.end_byte(), 2);
        assert!(
            !is_in_exclusion_range(fn_node.byte_range(), &[(2, 5)]),
            "Adjacent range should NOT overlap"
        );
    }

    #[test]
    fn is_in_exclusion_range_multiple_ranges_one_hits() {
        // "fn" keyword at [0, 2), check against multiple ranges
        let tree = parse_rust_tree("fn main() {}");
        let fn_node = tree.root_node().child(0).unwrap().child(0).unwrap();
        assert_eq!((fn_node.start_byte(), fn_node.end_byte()), (0, 2));
        // First range misses, second strictly contains [0, 2)
        assert!(is_in_exclusion_range(
            fn_node.byte_range(),
            &[(100, 200), (0, 12)]
        ));
    }

    // ── collect_host_tokens exclusion behavior ───────────────────────

    #[test]
    fn collect_host_tokens_stops_before_work_when_cancelled() {
        let code = "fn main() {}";
        let tree = parse_rust_tree(code);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(&language, "(identifier) @variable").unwrap();
        let lines: Vec<&str> = code.lines().collect();
        let cancel = crate::cancel::CancelToken::default();
        cancel.cancel();
        let mut tokens = Vec::new();

        let completed = collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            0,
            0,
            false,
            &[],
            &[],
            Some(&cancel),
            &mut tokens,
        );

        assert!(!completed, "cancelled collection must be incomplete");
        assert!(
            tokens.is_empty(),
            "cancelled collection must not emit tokens"
        );
    }

    #[test]
    fn collect_host_tokens_marks_out_of_bounds_projection_incomplete() {
        let code = "fn main() {}";
        let tree = parse_rust_tree(code);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(&language, "(identifier) @variable").unwrap();
        let lines: Vec<&str> = code.lines().collect();
        let mut tokens = Vec::new();

        let completed = collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            code.len() + 1,
            0,
            false,
            &[],
            &[],
            None,
            &mut tokens,
        );

        assert!(!completed);
        assert!(tokens.is_empty());
    }

    #[test]
    fn collect_host_tokens_stops_after_periodic_mid_walk_cancel() {
        let declarations = (0..256)
            .map(|index| format!("let value_{index} = {index};"))
            .collect::<Vec<_>>()
            .join("\n");
        let code = format!("fn main() {{\n{declarations}\n}}");
        let tree = parse_rust_tree(&code);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(&language, "(identifier) @variable").unwrap();
        let lines: Vec<&str> = code.lines().collect();
        let cancel = crate::cancel::CancelToken::default();
        cancel.cancel_after_polls(3);
        let mut tokens = Vec::new();

        let completed = collect_host_tokens(
            &code,
            &tree,
            &query,
            Some("rust"),
            None,
            &code,
            &lines,
            &build_line_start_bytes(&code),
            0,
            0,
            false,
            &[],
            &[],
            Some(&cancel),
            &mut tokens,
        );

        assert!(!completed);
        assert!(cancel.is_cancelled());
        assert!(
            !tokens.is_empty(),
            "cancellation should land after collection began, not at entry"
        );
    }

    #[test]
    fn collect_host_tokens_exclusion_suppresses_strictly_contained_tokens() {
        // "fn main() {}" — "main" identifier node is at [3, 7)
        let code = "fn main() {}";
        let tree = parse_rust_tree(code);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(&language, "(identifier) @variable").unwrap();
        let lines: Vec<&str> = code.lines().collect();

        // Without exclusion: should get the "main" identifier token
        let mut tokens_no_excl = Vec::new();
        collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            0,
            0,
            false,
            &[],
            &[],
            None,
            &mut tokens_no_excl,
        );
        assert!(
            !tokens_no_excl.is_empty(),
            "Without exclusion should produce tokens"
        );

        // Exclusion range [0, 12) strictly contains the identifier [3, 7) → suppressed
        let mut tokens_excl = Vec::new();
        collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            0,
            0,
            false,
            &[(0, code.len())],
            &[],
            None,
            &mut tokens_excl,
        );
        assert!(
            tokens_excl.is_empty(),
            "Identifier strictly inside exclusion range should be suppressed"
        );
    }

    #[test]
    fn collect_host_tokens_exclusion_exact_match_not_suppressed() {
        // "fn main() {}" — "main" identifier node is at [3, 7)
        let code = "fn main() {}";
        let tree = parse_rust_tree(code);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(&language, "(identifier) @variable").unwrap();
        let lines: Vec<&str> = code.lines().collect();

        // Exclusion range [3, 7) exactly matches the identifier node → NOT suppressed.
        // This models the Markdown heading case where @markup.heading.1 is captured
        // on the same node that is the injection content.
        let mut tokens = Vec::new();
        collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            0,
            0,
            false,
            &[(3, 7)],
            &[],
            None,
            &mut tokens,
        );
        assert!(
            !tokens.is_empty(),
            "Token with exact-match exclusion range should NOT be suppressed"
        );
    }

    #[test]
    fn collect_host_tokens_utf16_columns_correct_for_multiple_tokens_after_cjk_prefix() {
        // Two identifiers on the same line, with a 3-char CJK string literal
        // between them, so both byte->UTF-16 conversions land on the SAME
        // host_line (exercising the Utf16LineIndex cache across two lookups
        // on one line) and the second identifier's byte and UTF-16 columns
        // genuinely diverge (each CJK char is 3 bytes but 1 UTF-16 unit).
        let code = "let x = \"あいう\"; let y = 1;";
        let tree = parse_rust_tree(code);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(&language, "(identifier) @variable").unwrap();
        let lines: Vec<&str> = code.lines().collect();

        let mut tokens = Vec::new();
        collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            0,
            0,
            false,
            &[],
            &[],
            None,
            &mut tokens,
        );

        // collect_host_tokens doesn't guarantee match/emission order, so sort
        // by column before asserting rather than relying on tree-sitter's
        // query-iteration order to place x before y.
        tokens.sort_by_key(|t| t.column);

        assert_eq!(tokens.len(), 2);
        assert_eq!(
            (tokens[0].column, tokens[0].length),
            (4, 1),
            "x: byte col 4 == utf16 col 4 (pure ASCII prefix)"
        );
        assert_eq!(
            (tokens[1].column, tokens[1].length),
            (19, 1),
            "y: byte col 25, but utf16 col 19 (three 3-byte CJK chars each collapse to 1 utf16 unit)"
        );
    }

    #[test]
    fn collect_host_tokens_applies_capture_offset_directive() {
        let code = r#""abc""#;
        let tree = parse_rust_tree(code);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &language,
            r#"((string_literal) @string (#offset! @string 0 1 0 -1))"#,
        )
        .unwrap();
        let lines: Vec<&str> = code.lines().collect();
        let mut tokens = Vec::new();

        collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            0,
            0,
            false,
            &[],
            &[],
            None,
            &mut tokens,
        );

        assert_eq!(tokens.len(), 1);
        assert_eq!((tokens[0].column, tokens[0].length), (1, 3));
    }

    #[test]
    fn collect_host_tokens_excludes_the_adjusted_capture_span() {
        let code = r#""abc""#;
        let tree = parse_rust_tree(code);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &language,
            r#"((string_literal) @string (#offset! @string 0 1 0 -1))"#,
        )
        .unwrap();
        let lines: Vec<&str> = code.lines().collect();
        let mut tokens = Vec::new();

        collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            0,
            0,
            false,
            &[(0, 4)],
            &[],
            None,
            &mut tokens,
        );

        assert!(tokens.is_empty());
    }

    #[test]
    fn collect_host_tokens_exclusion_preserves_tokens_outside_range() {
        // "fn main() {}" — "fn" is at [0,2), "main" identifier at [3,7)
        let code = "fn main() {}";
        let tree = parse_rust_tree(code);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        // Query that matches both "fn" keyword and "main" identifier
        let query = tree_sitter::Query::new(&language, r#"["fn"] @keyword (identifier) @variable"#)
            .unwrap();
        let lines: Vec<&str> = code.lines().collect();

        // Exclusion range [0, 12) strictly contains both "fn" [0,2) and "main" [3,7)
        let mut tokens = Vec::new();
        collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            0,
            0,
            false,
            &[(0, code.len())],
            &[],
            None,
            &mut tokens,
        );

        // Both are strictly contained → both suppressed
        assert!(
            tokens.is_empty(),
            "All tokens strictly inside exclusion should be suppressed"
        );

        // But with a range that only strictly contains "main" [3,7):
        // Use [2, 8) which contains [3,7) but not [0,2)
        let mut tokens2 = Vec::new();
        collect_host_tokens(
            code,
            &tree,
            &query,
            Some("rust"),
            None,
            code,
            &lines,
            &build_line_start_bytes(code),
            0,
            0,
            false,
            &[(2, 8)],
            &[],
            None,
            &mut tokens2,
        );

        use super::super::legend::map_capture_to_token_type_and_modifiers as resolve;
        let keyword = resolve("keyword").unwrap();
        let variable = resolve("variable").unwrap();
        let has_keyword = tokens2
            .iter()
            .any(|t| t.kind == TokenKind::Mapped(keyword.0, keyword.1));
        let has_variable = tokens2
            .iter()
            .any(|t| t.kind == TokenKind::Mapped(variable.0, variable.1));
        assert!(has_keyword, "fn keyword outside exclusion should be kept");
        assert!(
            !has_variable,
            "main identifier strictly inside exclusion should be dropped"
        );
    }

    // ── effective_prefix_widths tests ──────────────────────────────

    #[test]
    fn effective_prefix_widths_returns_empty_for_indented_multiline_rust_node() {
        // A multiline struct field list starts at col > 0 but has no structural
        // prefix children (no named child at col 0 ending at the node's start col).
        // This must return empty to avoid false-positive prefix trimming.
        let code = "struct S {\n    x: i32,\n    y: bool,\n}";
        let tree = parse_rust_tree(code);
        let root = tree.root_node();
        // The struct body `{ x: i32, y: bool, }` is a field_declaration_list
        // starting at col 9 on line 0, spanning multiple lines.
        let item = root.child(0).expect("struct item");
        let field_list = item
            .child_by_field_name("body")
            .expect("field_declaration_list");
        assert!(
            field_list.start_position().column > 0,
            "field_declaration_list should start at col > 0"
        );
        assert!(
            field_list.end_position().row > field_list.start_position().row,
            "field_declaration_list should span multiple lines"
        );

        let widths = effective_prefix_widths(&field_list, &[]);
        assert!(
            widths.is_empty(),
            "Indented multiline Rust node with no structural prefix children \
             should return empty prefix widths, got: {:?}",
            widths
        );
    }

    #[test]
    fn effective_prefix_widths_passthrough_when_already_provided() {
        // When prefix_byte_widths is non-empty (injection-level) and the node
        // has no inner structural prefix children, return as-is.
        let code = "fn main() {}";
        let tree = parse_rust_tree(code);
        let root = tree.root_node();
        let provided = vec![0, 2, 2];
        let widths = effective_prefix_widths(&root, &provided);
        assert_eq!(widths, provided);
    }

    #[test]
    fn effective_prefix_widths_combines_outer_and_inner_prefix() {
        // Simulate injection: markdown parsed with included_ranges that exclude
        // the outer ">> " prefix. The inner "> " prefix inside the blockquote
        // must be detected and combined with the outer prefix widths.
        //
        // Content: ">> > # foo\n>> > bar\n"
        // Included ranges skip ">> " (bytes 0-2) on each line.
        // The injection parser sees "> # foo\n" and "> bar\n".
        // The heading/section node starts at col 5 (after ">> > ").
        // The block_continuation "> " at (1, 3)-(1, 5) is an inner prefix.
        let mut parser = tree_sitter::Parser::new();
        let language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        parser.set_language(&language).unwrap();

        let text = ">> > # foo\n>> > bar\n";
        parser
            .set_included_ranges(&[
                tree_sitter::Range {
                    start_byte: 3,
                    end_byte: 11,
                    start_point: tree_sitter::Point { row: 0, column: 3 },
                    end_point: tree_sitter::Point { row: 1, column: 0 },
                },
                tree_sitter::Range {
                    start_byte: 14,
                    end_byte: 20,
                    start_point: tree_sitter::Point { row: 1, column: 3 },
                    end_point: tree_sitter::Point { row: 2, column: 0 },
                },
            ])
            .unwrap();

        let tree = parser.parse(text, None).unwrap();
        let root = tree.root_node();

        // Navigate to the section or heading node that spans multiple lines.
        // Tree structure: document > (section >) block_quote > section > atx_heading
        // Find the multiline node with start_col > 0.
        let mut target_node = None;
        let mut cursor = root.walk();
        // Find the atx_heading node (which contains block_continuation as a child)
        fn find_atx_heading<'a>(
            cursor: &mut tree_sitter::TreeCursor<'a>,
            target: &mut Option<tree_sitter::Node<'a>>,
        ) {
            let node = cursor.node();
            if node.kind() == "atx_heading" {
                *target = Some(node);
                return;
            }
            if cursor.goto_first_child() {
                loop {
                    find_atx_heading(cursor, target);
                    if target.is_some() {
                        return;
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
                cursor.goto_parent();
            }
        }
        find_atx_heading(&mut cursor, &mut target_node);
        let node = target_node.expect("Should find atx_heading node");

        // Outer prefix widths: ">> " = 3 bytes on each line
        let outer_prefix_widths = vec![3, 3];
        let widths = effective_prefix_widths(&node, &outer_prefix_widths);

        // Row 1 should have width >= 5 (3 for ">> " outer + 2 for "> " inner)
        // because the block_continuation "> " at (1, 3)-(1, 5) is a structural
        // prefix child that extends the effective prefix beyond the outer width.
        assert!(
            widths.len() > 1 && widths[1] >= 5,
            "Row 1 effective prefix should be >= 5 (outer 3 + inner 2). \
             Got widths: {:?}. The inner '> ' prefix must be detected even \
             when outer prefix_byte_widths is provided.",
            widths
        );
    }

    #[test]
    fn effective_prefix_widths_returns_empty_for_col_zero_node() {
        // A node starting at column 0 has no prefix to strip.
        let code = "struct S {\n    x: i32,\n}";
        let tree = parse_rust_tree(code);
        let root = tree.root_node();
        assert_eq!(root.start_position().column, 0);
        let widths = effective_prefix_widths(&root, &[]);
        assert!(widths.is_empty());
    }
}
