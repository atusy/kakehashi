//! Reusable content primitives shared by the semantic-tokens and
//! selection-range paths: clean-content extraction, per-line column offsets,
//! parsing with included ranges, and byte→`Point` coordinate conversion.

use crate::text::clamped_slice;
use crate::text::terminal::escape_terminal_controls;
use serde::{Deserialize, Serialize};

/// Extract clean injection content, stripping child node bytes when `included_ranges` present.
///
/// When `included_ranges` is `Some`, only the gap bytes (actual code content) are
/// concatenated, effectively stripping blockquote prefixes like `> `. When `None`,
/// returns the full content slice as-is.
pub(crate) fn extract_clean_content(
    host_text: &str,
    byte_range: std::ops::Range<usize>,
    included_ranges: Option<&[tree_sitter::Range]>,
) -> String {
    // `clamped_slice` guards against byte offsets from a stale tree that no
    // longer matches `host_text` (out of bounds or mid-codepoint).
    let content = clamped_slice(host_text, byte_range);
    match included_ranges {
        None => content.to_string(),
        Some(ranges) => {
            // The output is a concatenation of sub-slices of `content`, so it
            // can't exceed `content.len()`. Cap the preallocation there (and sum
            // saturating) so stale, oversized ranges can't request a huge buffer.
            let capacity: usize = ranges
                .iter()
                .map(|r| r.end_byte.saturating_sub(r.start_byte))
                .fold(0usize, usize::saturating_add)
                .min(content.len());
            let mut result = String::with_capacity(capacity);
            for range in ranges {
                result.push_str(clamped_slice(content, range.start_byte..range.end_byte));
            }
            result
        }
    }
}

/// Host text that a query leaves out of an injection region, next to text of
/// the region: an expansion (`$(T)`) in a Make recipe, say. The server of the
/// region is not shown it, so what stands on its two sides is one text there.
///
/// Text left out ahead of a line's own, where the line begins, is a line prefix
/// and none of these if it is made of container markers and indentation, or
/// ends with a space (`// `). The line's column offset says how wide it is.
///
/// Written out without the names of the fields: the envelopes that carry it to
/// the client and back repeat it for every item of an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "LeftOutFields", into = "LeftOutFields")]
pub(crate) struct LeftOutText {
    /// The line of the region it is on. It holds a line break itself only when
    /// no text of the region is behind it.
    pub(crate) line: u32,
    /// The UTF-16 character of the region that comes right behind it. 0 when it
    /// opens its line: that line's column offset then has it in already.
    pub(crate) character: u32,
    /// Its width in UTF-16 code units; 0 when no text of the region is behind
    /// it, so that it moves nothing.
    pub(crate) width: u32,
    /// What the region has right ahead of it, if that keeps it apart from, or
    /// joins it to, the rest of its line.
    pub(crate) ahead: Option<Beside>,
    /// The same for what comes right behind it.
    pub(crate) behind: Option<Beside>,
    /// Whether an editor may take its last character for a part of the word
    /// that the text behind it opens with.
    pub(crate) ends_in_word: bool,
}

/// Whether some editor counts `character` as part of a word. What that is
/// differs by editor and language (`-`, `.`, `/` or a combining mark can be), so
/// only whitespace, brackets and a few separators are taken to end one.
pub(crate) fn may_be_in_word(character: char) -> bool {
    !character.is_whitespace()
        && !matches!(
            character,
            '(' | ')' | '[' | ']' | '{' | '}' | '"' | '`' | ',' | ';'
        )
}

type LeftOutFields = (u32, u32, u32, Option<Beside>, Option<Beside>, bool);

impl From<LeftOutFields> for LeftOutText {
    fn from((line, character, width, ahead, behind, ends_in_word): LeftOutFields) -> Self {
        Self {
            line,
            character,
            width,
            ahead,
            behind,
            ends_in_word,
        }
    }
}

impl From<LeftOutText> for LeftOutFields {
    fn from(text: LeftOutText) -> Self {
        (
            text.line,
            text.character,
            text.width,
            text.ahead,
            text.behind,
            text.ends_in_word,
        )
    }
}

/// The kinds of character that can stand beside a [`LeftOutText`]. One turning
/// into another changes what the host reads there (`-c $(T)`, `-c$(T)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Beside {
    #[serde(rename = "b")]
    Blank,
    #[serde(rename = "l")]
    LineBreak,
    #[serde(rename = "t")]
    Text,
}

impl Beside {
    pub(crate) fn of(character: char) -> Self {
        match character {
            '\n' | '\r' => Self::LineBreak,
            _ if character.is_whitespace() => Self::Blank,
            _ => Self::Text,
        }
    }

    /// Whether `now`, the character that an edit leaves beside a text left out,
    /// is of the kind that `was` there. Not when the edit only takes text away:
    /// nothing tells what comes to stand there then, and it may be a line break.
    pub(crate) fn is_kept(was: Option<Self>, now: Option<char>) -> bool {
        now.map(Self::of)
            .is_some_and(|now| was.map_or(now != Self::LineBreak, |was| was == now))
    }

    /// The kind of `neighbour`, the region's character next to the `own` edge
    /// of a text left out. `None` where whitespace of its own keeps the two
    /// apart whatever the region has there.
    fn next_to(own: Option<char>, neighbour: Option<char>) -> Option<Self> {
        let neighbour = Self::of(neighbour?);
        let is_apart = own.is_some_and(char::is_whitespace);
        (!is_apart || neighbour == Self::LineBreak).then_some(neighbour)
    }
}

/// Where the lines of an injection region are in the host.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RegionLayout {
    /// The UTF-16 column at which each line's own text starts.
    pub(super) line_column_offsets: Vec<u32>,
    /// In the order of the text.
    pub(super) left_out: Vec<LeftOutText>,
    /// Whether text left out ahead of the region's last holds a line break. The
    /// lines behind it are then not the host's, counted from the region's
    /// first, so `left_out` ends ahead of it: no position there can be told.
    pub(super) skips_lines: bool,
}

/// Compute the [`RegionLayout`] of a region from its included ranges.
///
/// Each column is the width of the blockquote prefix (or other excluded content)
/// ahead of the first range on that line. When `included_ranges` is `None`,
/// the only one is `start_column` — the non-blockquote fallback where only
/// line 0 has an offset.
pub(super) fn compute_region_layout(
    host_text: &str,
    byte_range: std::ops::Range<usize>,
    start_column: u32,
    included_ranges: Option<&[tree_sitter::Range]>,
) -> RegionLayout {
    let mut layout = RegionLayout {
        line_column_offsets: Vec::new(),
        left_out: Vec::new(),
        skips_lines: false,
    };
    let Some(included_ranges) = included_ranges else {
        layout.line_column_offsets.push(start_column);
        return layout;
    };
    // Lines are LSP lines, as the virtual document is read: a lone CR
    // ends one too (the markdown grammar ends a blockquote line there),
    // while tree-sitter rows split only at LF. So the lines and line
    // starts come from scanning the host bytes, not from the ranges'
    // Points. Ranges arrive in document order, so one forward scan serves
    // them all.
    let bytes = host_text.as_bytes();
    let mut scanned = byte_range.start;
    let mut line = 0usize;
    let mut line_start = byte_range.start;
    let mut advance_to = |to: usize, line: &mut usize, line_start: &mut usize| {
        let to = to.min(bytes.len());
        while scanned < to {
            let byte = bytes[scanned];
            scanned += 1;
            if byte == b'\n' || (byte == b'\r' && bytes.get(scanned) != Some(&b'\n')) {
                *line += 1;
                *line_start = scanned;
            }
        }
    };
    let utf16_len = |range| clamped_slice(host_text, range).encode_utf16().count() as u32;
    let offsets = &mut layout.line_column_offsets;
    // Where the previous range ended, in the host and on the region's own line.
    let mut covered_until = byte_range.start;
    let mut character = 0u32;
    for range in included_ranges {
        let start = byte_range.start.saturating_add(range.start_byte);
        let opens_line = character == 0;
        let previous_line = line;
        advance_to(start, &mut line, &mut line_start);
        layout.skips_lines |= line != previous_line;
        if offsets.len() <= line {
            offsets.resize(line + 1, 0);
        }
        // The CR of the host's CRLF is no column of its line.
        let ends_in_cr = start > covered_until
            && bytes.get(start - 1) == Some(&b'\r')
            && bytes.get(start) == Some(&b'\n');
        let line_end = if ends_in_cr { start - 1 } else { start };
        if opens_line {
            // For the first line of the content node, use start_column
            // (which accounts for the full prefix from the line start).
            // For subsequent lines, the prefix runs from the line start to
            // the range — convert its bytes to UTF-16.
            offsets[line] = if line == 0 {
                start_column.saturating_add(utf16_len(byte_range.start..line_end))
            } else {
                utf16_len(line_start..line_end)
            };
        }
        let left_out = clamped_slice(host_text, covered_until..start);
        // The two would be one line break of the region, but are two of the
        // host's.
        layout.skips_lines |= !left_out.is_empty()
            && covered_until > byte_range.start
            && bytes.get(covered_until - 1) == Some(&b'\r')
            && bytes.get(start) == Some(&b'\n');
        let left_out = clamped_slice(host_text, covered_until..line_end);
        if !layout.skips_lines && !left_out.is_empty() && !(opens_line && is_line_prefix(left_out))
        {
            let neighbour =
                |range, at: fn(&str) -> Option<char>| at(clamped_slice(host_text, range));
            let ahead = neighbour(byte_range.start..covered_until, |text| {
                text.chars().next_back()
            });
            let behind = neighbour(start..byte_range.end, |text| text.chars().next());
            layout.left_out.push(LeftOutText {
                line: line as u32,
                character,
                width: left_out.encode_utf16().count() as u32,
                ahead: Beside::next_to(left_out.chars().next(), ahead),
                behind: Beside::next_to(left_out.chars().next_back(), behind),
                ends_in_word: left_out.ends_with(may_be_in_word),
            });
        }
        covered_until = byte_range.start.saturating_add(range.end_byte);
        let first_line = line;
        advance_to(covered_until, &mut line, &mut line_start);
        character = if line == first_line {
            character.saturating_add(utf16_len(start..covered_until))
        } else {
            utf16_len(line_start..covered_until)
        };
        // Only a line's first range carries its column offset; a line that a
        // range runs on to starts at the default 0.
        if offsets.len() <= line {
            offsets.resize(line + 1, 0);
        }
    }
    // What is left out behind the region's last text. Behind a line break it
    // can be what leads up to the line that follows, such as the prefix of a
    // closing fence.
    let left_out = clamped_slice(host_text, covered_until..byte_range.end);
    if !layout.skips_lines && !left_out.is_empty() && !(character == 0 && is_line_prefix(left_out))
    {
        let ahead = clamped_slice(host_text, byte_range.start..covered_until);
        layout.left_out.push(LeftOutText {
            line: line as u32,
            character,
            width: 0,
            ahead: Beside::next_to(left_out.chars().next(), ahead.chars().next_back()),
            behind: None,
            ends_in_word: false,
        });
    }
    if offsets.is_empty() {
        offsets.push(start_column);
    }
    layout
}

/// Whether `left_out`, which opens a line, only leads up to the line's own
/// text: container markers and indentation, or a leader that a space keeps
/// apart from that text.
fn is_line_prefix(left_out: &str) -> bool {
    left_out.ends_with([' ', '\t']) || left_out.chars().all(|c| c == '>' || c.is_whitespace())
}

/// Per-parse wall-clock budget for every native parse that runs on the
/// bounded compute pool — the single source of truth: the parse
/// coordinator's `PARSE_TIMEOUT` is defined as this constant, so host and
/// injected-layer parses cannot silently drift to different budgets.
pub(crate) const NATIVE_PARSE_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// Parse with a wall-clock abort wired into tree-sitter's progress callback.
///
/// Every native parse in the server runs as (part of) a work-unit on the
/// bounded compute pool, where an unbounded `ts_parser_parse` call pins a
/// thread for as long as a pathological parse takes — and the pool is sized
/// as low as ONE thread on small hosts, where a single pin stalls every
/// document's tree-CPU server-wide. An async-side `tokio::time::timeout`
/// cannot help (it only abandons the awaiter); breaking out of the progress
/// callback makes the parse itself return shortly after the deadline,
/// reclaiming the thread. An aborted parser is `reset()` so it carries no
/// half-parse state back into a parser pool or thread-local cache.
pub(crate) fn parse_with_deadline(
    parser: &mut tree_sitter::Parser,
    text: &str,
    old_tree: Option<&tree_sitter::Tree>,
    deadline: std::time::Instant,
) -> Option<tree_sitter::Tree> {
    parse_with_deadline_cancellable(parser, text, old_tree, deadline, None)
}

/// [`parse_with_deadline`] with a version-scoped cooperative cancellation hook.
pub(crate) fn parse_with_deadline_cancellable(
    parser: &mut tree_sitter::Parser,
    text: &str,
    old_tree: Option<&tree_sitter::Tree>,
    deadline: std::time::Instant,
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<tree_sitter::Tree> {
    if crate::cancel::is_cancelled(cancel) {
        parser.reset();
        return None;
    }
    let bytes = text.as_bytes();
    // The callback fires at tree-sitter's internal progress intervals, which
    // can be very frequent on large inputs; sample the clock every 128
    // invocations so the steady-state cost is a counter increment, not a
    // syscall. Worst-case abort delay stays far below the whole-parse
    // budget's scale.
    let mut calls: u32 = 0;
    let mut on_progress = |_: &tree_sitter::ParseState| {
        calls = calls.wrapping_add(1);
        let cancelled = calls.is_multiple_of(64) && crate::cancel::is_cancelled(cancel);
        let timed_out = calls.is_multiple_of(128) && std::time::Instant::now() >= deadline;
        if cancelled || timed_out {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    let result = parser.parse_with_options(
        &mut |i, _| bytes.get(i..).unwrap_or(&[]),
        old_tree,
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut on_progress)),
    );
    if result.is_none() {
        parser.reset();
    }
    result
}

/// Parse text with optional included ranges, resetting parser state afterward.
///
/// Shared protocol for Tree-sitter's `set_included_ranges` API; both semantic
/// tokens and selection range paths delegate here to avoid divergence. The reset
/// to `&[]` is unconditional (even on the failure path) so parsers returned to
/// pools or caches never carry stale included-range state. The parse itself is
/// bounded by [`NATIVE_PARSE_BUDGET`] via [`parse_with_deadline`]: injected
/// re-parses run on the bounded compute pool too, where an unbounded parse
/// would pin a thread.
pub(crate) fn parse_with_ranges(
    parser: &mut tree_sitter::Parser,
    text: &str,
    included_ranges: Option<&[tree_sitter::Range]>,
    log_target: &str,
    lang_name: &str,
) -> Option<tree_sitter::Tree> {
    // Tree-sitter treats an empty included-range slice like a reset to the
    // default whole-document range.  Here it means child/parent exclusions
    // removed every byte, so there is intentionally nothing to parse.
    if included_ranges.is_some_and(<[tree_sitter::Range]>::is_empty) {
        let _ = parser.set_included_ranges(&[]);
        return None;
    }

    if let Some(ranges) = included_ranges
        && let Err(e) = parser.set_included_ranges(ranges)
    {
        log::warn!(
            target: log_target,
            "Failed to set included ranges for {}: {}. Skipping parse.",
            escape_terminal_controls(lang_name), e
        );
        let _ = parser.set_included_ranges(&[]);
        return None;
    }

    let deadline = std::time::Instant::now() + NATIVE_PARSE_BUDGET;
    let tree = parse_with_deadline(parser, text, None, deadline);
    if tree.is_none() {
        log::warn!(
            target: log_target,
            "Injected parse for {} yielded no tree (aborted at the {}s budget or failed)",
            escape_terminal_controls(lang_name),
            NATIVE_PARSE_BUDGET.as_secs()
        );
    }

    // Always reset included ranges after parsing to prevent stale state
    let _ = parser.set_included_ranges(&[]);

    tree
}

/// Convert an absolute byte offset to a `tree_sitter::Point` (byte-based
/// column). Used when an offset directive shifts the injection boundary away
/// from a known node position, so we can't reuse the content node's
/// start/end points.
pub(crate) fn byte_to_point(text: &str, byte: usize) -> tree_sitter::Point {
    // Align first — slicing `&text[..clamped]` on a mid-character byte would
    // panic and crash the LSP server.
    let clamped = text.floor_char_boundary(byte);
    let prefix = &text[..clamped];
    let row = prefix.bytes().filter(|b| *b == b'\n').count();
    let last_nl = prefix.rfind('\n');
    let column = match last_nl {
        Some(idx) => clamped - idx - 1,
        None => clamped,
    };
    tree_sitter::Point { row, column }
}

/// Like [`byte_to_point`], but scans only the span between a known anchor
/// and `byte` instead of the whole prefix of `text` — the anchor is
/// typically a tree-sitter node's cached `start_position()`. The anchored fast
/// path is taken only when `anchor_byte` is an in-bounds char boundary and
/// `anchor_point` is its Point in `text`; otherwise — `byte` before the anchor
/// (e.g. a negative `#offset!`), or a stale anchor that's out of bounds or
/// mid-codepoint — it falls back to the full scan, which trusts neither.
pub(crate) fn byte_to_point_anchored(
    text: &str,
    byte: usize,
    anchor_byte: usize,
    anchor_point: tree_sitter::Point,
) -> tree_sitter::Point {
    let clamped = text.floor_char_boundary(byte);
    // Reuse the cached `anchor_point` only when `anchor_byte` is a real position
    // in the current text: if it's past the target, out of bounds, or
    // mid-codepoint (a stale tree), `anchor_point` no longer matches it and the
    // `text[anchor_byte..clamped]` slice could panic — fall back to a full scan,
    // which depends on neither.
    if clamped < anchor_byte || !text.is_char_boundary(anchor_byte) {
        return byte_to_point(text, clamped);
    }
    let segment = &text[anchor_byte..clamped];
    match segment.rfind('\n') {
        Some(last_nl) => tree_sitter::Point {
            row: anchor_point.row + segment.bytes().filter(|b| *b == b'\n').count(),
            column: segment.len() - last_nl - 1,
        },
        None => tree_sitter::Point {
            row: anchor_point.row,
            column: anchor_point.column + segment.len(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language::injection::marked_region::marked_region;
    use crate::language::injection::{collect_all_injections, compute_included_ranges};
    use rstest::rstest;
    use tree_sitter::{Parser, Query, StreamingIterator};

    #[test]
    fn native_parse_stops_for_cancelled_version() {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let cancel = crate::cancel::CancelToken::default();
        cancel.cancel();

        let parsed = parse_with_deadline_cancellable(
            &mut parser,
            "fn main() {}",
            None,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
            Some(&cancel),
        );

        assert!(parsed.is_none(), "obsolete parse must stop without a tree");
    }

    /// Helper to set up a markdown parser and injection query, parse text,
    /// and return the first injection's content node byte range and included ranges.
    fn blockquote_injection_data(
        text: &str,
    ) -> (std::ops::Range<usize>, u32, Option<Vec<tree_sitter::Range>>) {
        let mut parser = Parser::new();
        let md_language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        parser
            .set_language(&md_language)
            .expect("load markdown grammar");

        let injection_query_str = r#"
            (fenced_code_block
              (info_string (language) @injection.language)
              (code_fence_content) @injection.content)
        "#;
        let injection_query =
            Query::new(&md_language, injection_query_str).expect("valid injection query");

        let tree = parser.parse(text, None).expect("parse markdown");
        let root = tree.root_node();

        let injections = collect_all_injections(&root, text, Some(&injection_query))
            .expect("Should find injections");
        assert!(!injections.is_empty(), "Should find at least one injection");

        let region = &injections[0];
        let byte_range = region.content_node.byte_range();
        let included_ranges =
            compute_included_ranges(&region.content_node, region.include_children);

        // Compute start_column (UTF-16)
        let byte_column = region.content_node.start_position().column;
        let line_start_byte = region.content_node.start_byte() - byte_column;
        let line_prefix = &text[line_start_byte..region.content_node.start_byte()];
        let start_column = line_prefix.encode_utf16().count() as u32;

        (byte_range, start_column, included_ranges)
    }

    #[test]
    fn test_byte_to_point_anchored_matches_full_scan() {
        // Exhaustive equivalence with the full-prefix scan, covering the
        // before-anchor fallback, same-row and cross-row targets, and
        // mid-codepoint clamping (bytes inside あ floor to its start).
        let text = "abc\ndefあ\nghi";
        let anchor_byte = 4; // start of "def"
        let anchor_point = byte_to_point(text, anchor_byte);
        for byte in 0..=text.len() {
            assert_eq!(
                byte_to_point_anchored(text, byte, anchor_byte, anchor_point),
                byte_to_point(text, byte),
                "anchored and full scans must agree at byte {byte}"
            );
        }
    }

    #[test]
    fn test_blockquote_bridge_content_strips_prefixes() {
        // Verify that extract_clean_content strips blockquote prefixes so that
        // downstream language servers receive parseable code.
        let text = "> ```lua\n> local x = 1\n> local y = 2\n> ```\n";
        let (byte_range, _start_column, included_ranges) = blockquote_injection_data(text);

        let clean = extract_clean_content(text, byte_range, included_ranges.as_deref());
        assert!(
            !clean.contains("> "),
            "Clean content should NOT contain blockquote prefixes: {:?}",
            clean
        );
        assert!(
            clean.contains("local x = 1"),
            "Clean content should contain the code: {:?}",
            clean
        );
        assert!(
            clean.contains("local y = 2"),
            "Clean content should contain the code: {:?}",
            clean
        );
    }

    #[test]
    fn extract_clean_content_without_ranges_returns_full_text() {
        // When called with None for included_ranges, returns the full content slice
        let text = "hello world";
        let clean = extract_clean_content(text, 0..text.len(), None);
        assert_eq!(clean, text);
    }

    #[test]
    fn extract_clean_content_with_ranges_strips_prefixes() {
        // Blockquote case: included_ranges present → only gap content
        let text = "> ```lua\n> local x = 1\n> local y = 2\n> ```\n";
        let (byte_range, _start_column, included_ranges) = blockquote_injection_data(text);
        assert!(
            included_ranges.is_some(),
            "Blockquote should have included ranges"
        );

        let clean = extract_clean_content(text, byte_range, included_ranges.as_deref());
        assert!(
            !clean.contains("> "),
            "Clean content should not contain blockquote prefixes: {:?}",
            clean
        );
        assert!(
            clean.contains("local x = 1"),
            "Clean content should contain the code: {:?}",
            clean
        );
        assert!(
            clean.contains("local y = 2"),
            "Clean content should contain the code: {:?}",
            clean
        );
    }

    #[test]
    fn region_layout_without_ranges_returns_start_column() {
        // When called with None for included_ranges, returns vec![start_column]
        let offsets = compute_region_layout("hello", 0..5, 4, None).line_column_offsets;
        assert_eq!(offsets, vec![4]);
    }

    #[test]
    fn region_layout_with_ranges_returns_per_line() {
        // Blockquote case: "> " prefix on each line → 2 UTF-16 units per line
        let text = "> ```lua\n> local x = 1\n> local y = 2\n> ```\n";
        let (byte_range, start_column, included_ranges) = blockquote_injection_data(text);
        assert!(included_ranges.is_some());

        let offsets =
            compute_region_layout(text, byte_range, start_column, included_ranges.as_deref())
                .line_column_offsets;
        // Virtual lines 0 and 1 contain actual code after "> " prefixes.
        // Line 2 may be trailing content (the "> " before "```") — its offset
        // is 0 because there's no gap range starting on that line.
        assert!(
            offsets.len() >= 2,
            "Should have at least 2 line offsets: {:?}",
            offsets
        );
        assert_eq!(
            offsets[0], 2,
            "Line 0 should have offset 2 (for '> ' prefix)"
        );
        assert_eq!(
            offsets[1], 2,
            "Line 1 should have offset 2 (for '> ' prefix)"
        );
    }

    #[test]
    fn region_layout_counts_a_lone_cr_as_a_line_end() {
        // A lone CR ends an LSP line, and the markdown grammar ends a
        // blockquote line there too, but tree-sitter rows split only at LF.
        // Offsets are read per LSP line of the virtual document, so every
        // line after the lone CR must still carry its "> " prefix.
        let text = "> ```lua\n> local x = 1\r> local y = 2\n> local z = 3\n> ```\n";
        let (byte_range, start_column, included_ranges) = blockquote_injection_data(text);

        let offsets =
            compute_region_layout(text, byte_range, start_column, included_ranges.as_deref())
                .line_column_offsets;

        assert_eq!(offsets[..3], [2, 2, 2], "{offsets:?}");
    }

    #[test]
    fn region_layout_converts_non_ascii_prefix_to_utf16() {
        // The offsets contract is UTF-16 code units. A fullwidth prefix
        // "\u{ff1e} " is 4 UTF-8 bytes but 2 UTF-16 units — a byte-derived
        // width would mint 4 here and shift every translated column. Ranges
        // carry raw BYTE columns (tree_sitter::Point), so this pins the
        // byte→UTF-16 conversion at the mint site.
        //
        // Text: "\u{ff1e} let x = 1;\n\u{ff1e} let y = 2;\n"
        //   line 0: bytes  0..15 (prefix 0..4,  code 4..14,  \n at 14)
        //   line 1: bytes 15..30 (prefix 15..19, code 19..29, \n at 29)
        let text = "\u{ff1e} let x = 1;\n\u{ff1e} let y = 2;\n";
        assert_eq!(&text[15..19], "\u{ff1e} ");
        let included_ranges = vec![
            tree_sitter::Range {
                start_byte: 4,
                end_byte: 15,
                start_point: tree_sitter::Point { row: 0, column: 4 },
                end_point: tree_sitter::Point { row: 0, column: 15 },
            },
            tree_sitter::Range {
                start_byte: 19,
                end_byte: 30,
                start_point: tree_sitter::Point { row: 1, column: 4 },
                end_point: tree_sitter::Point { row: 1, column: 15 },
            },
        ];

        // start_column is that of the region's first byte, as in production.
        let offsets =
            compute_region_layout(text, 0..30, 0, Some(&included_ranges)).line_column_offsets;

        // A third, zero slot covers the line the second range's newline
        // ends on.
        assert_eq!(
            offsets[..2],
            [2, 2],
            "each line must mint the UTF-16 width (2), not the 4-byte width"
        );
    }

    /// Tree-sitter assigns column positions from Range.start_point, not byte offset.
    ///
    /// When `set_included_ranges` is called with ranges whose `start_point.column = 2`,
    /// tree-sitter reports parsed nodes at column 2 — not column 0 — even though the
    /// bytes start at offset 2 within the raw text.
    ///
    /// This is the invariant that makes blockquote injection work correctly:
    /// `compute_included_ranges` builds ranges with `start_point.column = prefix_len`
    /// (e.g. 2 for `> `), so injected keywords appear at their true host column.
    #[test]
    fn test_parse_with_included_ranges_preserves_start_point_column() {
        // Simulate "> let x = 1;\n> let y = 2;\n" with included_ranges skipping `> `
        // Line 0: "> let x = 1;\n" = 13 bytes (0..13, \n at byte 12)
        // Line 1: "> let y = 2;\n" = 13 bytes (13..26, \n at byte 25)
        // Content ranges (skipping 2-byte `> ` prefix on each line):
        //   Range 0: bytes  2..13 = "let x = 1;\n", start_point {row:0, col:2}
        //   Range 1: bytes 15..26 = "let y = 2;\n", start_point {row:1, col:2}
        let content_text = "> let x = 1;\n> let y = 2;\n";
        let included_ranges = vec![
            tree_sitter::Range {
                start_byte: 2,
                end_byte: 13,
                start_point: tree_sitter::Point { row: 0, column: 2 },
                end_point: tree_sitter::Point { row: 1, column: 0 },
            },
            tree_sitter::Range {
                start_byte: 15,
                end_byte: 26,
                start_point: tree_sitter::Point { row: 1, column: 2 },
                end_point: tree_sitter::Point { row: 2, column: 0 },
            },
        ];

        let rust_language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let mut parser = Parser::new();
        parser.set_language(&rust_language).unwrap();
        let tree = parse_with_ranges(
            &mut parser,
            content_text,
            Some(&included_ranges),
            "test",
            "rust",
        )
        .expect("should parse");

        let query = Query::new(&rust_language, "(let_declaration) @decl").unwrap();
        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(&query, tree.root_node(), content_text.as_bytes());

        let mut let_columns: Vec<usize> = Vec::new();
        while let Some(m) = matches.next() {
            for c in m.captures() {
                let node = c.node;
                let mut walk = node.walk();
                for child in node.children(&mut walk) {
                    if child.kind() == "let" {
                        let_columns.push(child.start_position().column);
                    }
                }
            }
        }

        assert_eq!(
            let_columns,
            vec![2, 2],
            "Both 'let' keywords should be at column 2 (from Range.start_point), not 0"
        );
    }

    #[test]
    fn parse_with_empty_included_ranges_skips_instead_of_parsing_everything() {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        parser
            .set_included_ranges(&[tree_sitter::Range {
                start_byte: 0,
                end_byte: 1,
                start_point: tree_sitter::Point::new(0, 0),
                end_point: tree_sitter::Point::new(0, 1),
            }])
            .unwrap();

        assert!(
            parse_with_ranges(&mut parser, "fn main() {}", Some(&[]), "test", "rust").is_none()
        );
        let reparsed = parser
            .parse("fn main() {}", None)
            .expect("empty-range skip must leave the parser unrestricted");
        assert_eq!(reparsed.root_node().byte_range(), 0..12);
    }

    // --- stale-tree hardening: byte offsets that no longer match `text` must
    // degrade gracefully instead of panicking (#401). ---

    fn range_at(
        start_byte: usize,
        end_byte: usize,
        row: usize,
        column: usize,
    ) -> tree_sitter::Range {
        tree_sitter::Range {
            start_byte,
            end_byte,
            start_point: tree_sitter::Point { row, column },
            end_point: tree_sitter::Point { row, column },
        }
    }

    #[test]
    fn extract_clean_content_out_of_bounds_does_not_panic() {
        assert_eq!(extract_clean_content("hi", 0..100, None), "hi");
        assert_eq!(extract_clean_content("hi", 50..100, None), "");
        // Included sub-ranges past the end of the (clamped) content are skipped.
        let oversized = [range_at(0, 999, 0, 0)];
        assert_eq!(extract_clean_content("hi", 0..2, Some(&oversized)), "hi");
    }

    #[test]
    fn region_layout_oversized_column_does_not_panic() {
        // A stale range whose Point claims a later row and an oversized
        // column must not underflow or slice past the end. Lines and line
        // starts come from the bytes, so the range sits on line 0, behind two
        // bytes that it leaves out.
        let ranges = [range_at(2, 3, 1, 100)];
        let offsets = compute_region_layout("hello", 0..5, 0, Some(&ranges)).line_column_offsets;
        assert_eq!(offsets, vec![2]);
    }

    #[test]
    fn byte_to_point_anchored_stale_anchor_does_not_panic() {
        // "あ" is 3 bytes; an anchor landing mid-codepoint (byte 1) or past the
        // end must not panic the `text[anchor..clamped]` slice.
        let p = byte_to_point_anchored("あ", 3, 1, tree_sitter::Point { row: 0, column: 0 });
        assert_eq!(p.row, 0);
        let _ = byte_to_point_anchored("あ", 99, 50, tree_sitter::Point { row: 0, column: 0 });
    }

    fn left_out(line: u32, character: u32, width: u32, sides: [Option<Beside>; 2]) -> LeftOutText {
        let [ahead, behind] = sides;
        LeftOutText {
            line,
            character,
            width,
            ahead,
            behind,
            ends_in_word: false,
        }
    }

    fn ending_in_word(left_out: LeftOutText) -> LeftOutText {
        LeftOutText {
            ends_in_word: true,
            ..left_out
        }
    }

    #[rstest]
    #[case::inside_a_line(
        "\t«echo  ‹$(T)›  y»\n", &[1],
        vec![left_out(0, 6, 4, [Some(Beside::Blank), Some(Beside::Blank)])]
    )]
    #[case::opening_the_region(
        "\t«‹$(CC)›  -c»\n", &[6],
        vec![left_out(0, 0, 5, [None, Some(Beside::Blank)])]
    )]
    #[case::closing_the_region(
        "\t«cd; ‹$(T)›»\n", &[1],
        vec![left_out(0, 4, 0, [Some(Beside::Blank), None])]
    )]
    #[case::two_on_one_line_the_first_of_two_children(
        "«a‹é𠮷›‹$›b‹$(T)› c»", &[0],
        vec![
            ending_in_word(left_out(0, 1, 4, [Some(Beside::Text), Some(Beside::Text)])),
            left_out(0, 2, 4, [Some(Beside::Text), Some(Beside::Blank)]),
        ]
    )]
    // The column is that of the line's first text, not of its last.
    #[case::inside_a_later_line(
        "''«\n  a ‹${x}› b\n  c»''", &[2, 0, 0],
        vec![left_out(1, 4, 4, [Some(Beside::Blank), Some(Beside::Blank)])]
    )]
    #[case::opening_a_later_line(
        "«a\n‹$(T)›b»\n", &[0, 4],
        vec![left_out(1, 0, 4, [Some(Beside::LineBreak), Some(Beside::Text)])]
    )]
    #[case::closing_a_line(
        "«a ‹$x›\nb»\n", &[0, 0],
        vec![ending_in_word(left_out(0, 2, 2, [Some(Beside::Blank), Some(Beside::LineBreak)]))]
    )]
    #[case::behind_a_quote_marker(
        "> «a ‹$x› b\n‹> ›c ‹$y› d\n»> \n", &[2, 2, 0],
        vec![
            ending_in_word(left_out(0, 2, 2, [Some(Beside::Blank), Some(Beside::Blank)])),
            ending_in_word(left_out(1, 2, 2, [Some(Beside::Blank), Some(Beside::Blank)])),
        ]
    )]
    // Whitespace of its own keeps it apart from the text beside it, but not
    // from the end of the line.
    #[case::with_whitespace_at_its_edges(
        "«a‹ # b ›\nc‹ # ›d»", &[0, 0],
        vec![
            left_out(0, 1, 5, [None, Some(Beside::LineBreak)]),
            left_out(1, 1, 3, [None, None]),
        ]
    )]
    fn region_layout_tells_of_text_left_out_beside_the_regions_own(
        #[case] marked: &str,
        #[case] columns: &[u32],
        #[case] expected: Vec<LeftOutText>,
    ) {
        let (_, region) = marked_region(marked);
        assert_eq!(region.line_column_offsets, columns);
        assert_eq!(region.left_out, expected);
        assert!(region.contiguous);
    }

    #[rstest]
    #[case::quote_markers("> «a\n‹> ›b\n‹> ›»```\n", &[2, 2, 0])]
    #[case::comment_leaders("// «a\n‹// ›b»\n", &[3, 3])]
    fn region_layout_takes_a_line_prefix_for_none(#[case] marked: &str, #[case] columns: &[u32]) {
        let (_, region) = marked_region(marked);
        assert_eq!(region.line_column_offsets, columns);
        assert_eq!(region.left_out, []);
    }

    #[rstest]
    #[case::inside("«a ‹$(b \\\n c)› d»")]
    #[case::opening("«‹$(b \\\n c)› d»")]
    #[case::between_a_cr_and_an_lf("«a\r‹$x›\nb»")]
    fn a_line_break_left_out_ahead_of_text_leaves_no_position_to_tell(#[case] marked: &str) {
        let (_, region) = marked_region(marked);
        assert!(!region.contiguous);
        assert_eq!(region.left_out, []);
    }

    #[test]
    fn text_left_out_ahead_of_a_line_break_left_out_is_still_told_of() {
        let (_, region) = marked_region("«a‹$(x)›b\nc‹(\n)›d ‹$(y)› e»");
        assert!(!region.contiguous);
        assert_eq!(
            region.left_out,
            [left_out(0, 1, 4, [Some(Beside::Text), Some(Beside::Text)])]
        );
    }

    #[test]
    fn a_line_break_begun_in_text_left_out_does_not_widen_it() {
        let (_, region) = marked_region("«a‹)\r›\nb»");
        assert_eq!(
            region.left_out,
            [left_out(
                0,
                1,
                1,
                [Some(Beside::Text), Some(Beside::LineBreak)]
            )]
        );
    }

    #[test]
    fn a_line_break_begun_in_text_that_opens_a_line_does_not_widen_it() {
        let (_, region) = marked_region("«a\n‹)\r›\nb»");
        assert_eq!(region.line_column_offsets, [0, 1, 0]);
        assert_eq!(region.left_out[0].width, 1);
    }

    #[test]
    fn text_left_out_on_a_last_line_of_its_own_is_told_of() {
        let (_, region) = marked_region("«a\n‹$x›»");
        assert_eq!(
            region.left_out,
            [left_out(1, 0, 0, [Some(Beside::LineBreak), None])]
        );
        let (_, region) = marked_region("> «a\n‹> ›»");
        assert_eq!(region.left_out, []);
    }

    #[test]
    fn a_line_break_left_out_behind_all_text_moves_nothing() {
        let (_, region) = marked_region("«a ‹$(b \\\n c)›»");
        assert!(region.contiguous);
        assert_eq!(
            region.left_out,
            [left_out(0, 2, 0, [Some(Beside::Blank), None])]
        );
    }
}
