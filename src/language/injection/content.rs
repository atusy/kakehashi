//! Reusable content primitives shared by the semantic-tokens and
//! selection-range paths: clean-content extraction, per-line column offsets,
//! parsing with included ranges, and byte→`Point` coordinate conversion.

use std::collections::HashSet;

use crate::text::clamped_slice;
use crate::text::terminal::escape_terminal_controls;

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

/// Compute per-virtual-line UTF-16 column offsets from included ranges.
///
/// Each offset is the width of the blockquote prefix (or other excluded content)
/// before the gap on that line. When `included_ranges` is `None`, returns
/// `vec![start_column]` — the non-blockquote fallback where only line 0 has an offset.
pub(super) fn compute_line_column_offsets(
    host_text: &str,
    byte_range: std::ops::Range<usize>,
    start_column: u32,
    included_ranges: Option<&[tree_sitter::Range]>,
) -> Vec<u32> {
    match included_ranges {
        None => vec![start_column],
        Some(ranges) => {
            // Build a map from virtual line → column offset.
            // Each gap range starts at a known point with a column value.
            // The column value represents how many columns of prefix exist
            // before the actual code on that line.
            //
            // Lines are LSP lines, as the virtual document is read: a lone CR
            // ends one too (the markdown grammar ends a blockquote line there),
            // while tree-sitter rows split only at LF. So the lines and line
            // starts come from scanning the host bytes, not from the ranges'
            // Points. Gaps arrive in document order, so one forward scan serves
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
            let mut offsets = Vec::new();
            for range in ranges {
                let gap_abs_byte = byte_range.start.saturating_add(range.start_byte);
                advance_to(gap_abs_byte, &mut line, &mut line_start);
                let gap_start_line = line;
                // The column offset is the gap's start column within the host line.
                // For the first line of the content node, use start_column
                // (which accounts for the full prefix from the line start).
                // For subsequent lines, the prefix runs from the line start to
                // the gap — convert its bytes to UTF-16.
                let column = if gap_start_line == 0 {
                    start_column
                } else {
                    let prefix = clamped_slice(host_text, line_start..gap_abs_byte);
                    prefix.encode_utf16().count() as u32
                };
                advance_to(
                    byte_range.start.saturating_add(range.end_byte),
                    &mut line,
                    &mut line_start,
                );
                // Only the gap's start line carries a column offset; the rest of
                // its spanned lines stay at the default 0.
                if offsets.len() <= line {
                    offsets.resize(line + 1, 0);
                }
                if let Some(slot) = offsets.get_mut(gap_start_line) {
                    *slot = column;
                }
            }
            if offsets.is_empty() {
                vec![start_column]
            } else {
                offsets
            }
        }
    }
}

/// The text of the host prefix in front of each line of an injection region:
/// a blockquote's `> `, a list item's indentation — whatever the host keeps
/// ahead of the region's content on a line. [`compute_line_column_offsets`]
/// records only how wide each prefix is; this records what it says, so that
/// an edit adding lines to the region can be given the prefix those lines
/// need.
///
/// It exists only for a region whose lines of text stand behind container
/// markers (`>`) and indentation. A blank line may carry another prefix than
/// they do (a blockquote keeps a bare `>` there, a list item nothing at all)
/// and is recorded on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinePrefixes {
    /// The prefix of every line that holds text; `None` when those lines do
    /// not agree on one beyond its trailing whitespace. Never empty.
    uniform: Option<Box<str>>,
    /// The blank lines whose prefix no line of text has, by virtual line,
    /// ascending.
    blank_lines: Vec<(u32, Box<str>)>,
    /// Whether a lone CR ends a line of the region, or the host line ahead
    /// of it.
    has_lone_cr: bool,
}

impl LinePrefixes {
    /// The prefix of every line that holds text, if they agree on one.
    pub(crate) fn uniform(&self) -> Option<&str> {
        self.uniform.as_deref()
    }

    /// The prefix the host has on `virtual_line`, when that is a blank line
    /// with a prefix no line of text has.
    ///
    /// The line after the region's final line break is not a line of the
    /// region: the host continues there with text of its own (a closing
    /// fence behind its own prefix).
    pub(crate) fn of_blank_line(&self, virtual_line: u32) -> Option<&str> {
        self.blank_lines
            .binary_search_by_key(&virtual_line, |(line, _)| *line)
            .ok()
            .map(|index| &*self.blank_lines[index].1)
    }

    /// Whether text put on `virtual_line` lacks a part of the prefix the
    /// region's lines of text have: a blank line whose own prefix is, but
    /// for trailing whitespace, no more than the beginning of theirs. The
    /// line a region opens on behind a delimiter is none — the host's own
    /// text stands there, and nothing of a prefix is missing.
    pub(crate) fn is_short_at(&self, virtual_line: u32) -> bool {
        self.of_blank_line(virtual_line).is_some_and(|own| {
            self.uniform()
                .is_none_or(|uniform| uniform.starts_with(own.trim_end()))
        })
    }

    /// Whether a line of the region may start right behind a lone CR, which
    /// an LF put there would join into one line break. Where in the region is
    /// not said: such documents are rare enough to treat every line alike.
    pub(crate) fn has_lone_cr(&self) -> bool {
        self.has_lone_cr
    }

    #[cfg(test)]
    pub(crate) fn for_test<'a>(
        uniform: impl Into<Option<&'a str>>,
        blank_lines: &[(u32, &str)],
    ) -> Self {
        Self {
            uniform: uniform.into().map(Into::into),
            blank_lines: blank_lines
                .iter()
                .map(|(line, prefix)| (*line, (*prefix).into()))
                .collect(),
            has_lone_cr: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_lone_cr_for_test(mut self) -> Self {
        self.has_lone_cr = true;
        self
    }
}

/// Read the text of a region's line prefixes from the host, or `None` when
/// they tell nothing about where an edit's text belongs.
///
/// The region must be made of whole lines behind their prefixes: each
/// included range opens a line, right after the host bytes excluded ahead of
/// it, and runs to a line end (the last one may stop short). A range that
/// resumes a line the previous one left — a child excluded mid-line — makes
/// the excluded bytes something other than a line prefix. That answers
/// `None`, as does a region with no included ranges (nothing is excluded),
/// one whose prefix is empty (nothing to add), and one whose prefix holds
/// anything but `>` markers and whitespace: text a query left out of the
/// region, like a comment's `// `, is not a prefix the host's structure gives
/// every line.
///
/// Two lines of text with different prefixes leave no telling which one a new
/// line takes. If they differ in trailing whitespace alone (`>` and `> `, or
/// indentation by tabs and by spaces), they are still prefixes of one
/// container, and the region is recorded without a uniform one, for the
/// blank lines whose prefix is none of theirs: text put there needs one of
/// them, and which is not known. Any other difference (a lazy continuation
/// line, a child excluded at a line's start) says nothing about its blank
/// lines either, and answers `None`.
///
/// Lines are LSP lines, as in [`compute_line_column_offsets`]: a lone CR
/// ends one too.
pub(super) fn compute_line_prefixes(
    host_text: &str,
    byte_range: std::ops::Range<usize>,
    start_column: u32,
    included_ranges: Option<&[tree_sitter::Range]>,
) -> Option<LinePrefixes> {
    let ranges = included_ranges?;
    let bytes = host_text.as_bytes();
    // Whether the byte at `at` is the last of a line break.
    let ends_line = |at: usize| match bytes.get(at) {
        Some(b'\n') => true,
        Some(b'\r') => bytes.get(at + 1) != Some(&b'\n'),
        _ => false,
    };
    let is_blank = |line: &str| {
        line.bytes()
            .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    };

    // The prefixes the lines of text have, and what those share: all of the
    // prefix but its trailing whitespace.
    let mut text_prefixes: HashSet<&str> = HashSet::new();
    let mut marker: Option<&str> = None;
    let mut blank_lines: Vec<(u32, &str)> = Vec::new();
    let mut has_lone_cr = false;
    let mut line: u32 = 0;
    let mut previous_end: Option<usize> = None;
    for (index, range) in ranges.iter().enumerate() {
        let start = byte_range.start.checked_add(range.start_byte)?;
        let end = byte_range.start.checked_add(range.end_byte)?;
        if start > end || end > bytes.len() {
            return None;
        }
        let last = index + 1 == ranges.len();
        if start == end && !last {
            return None;
        }
        // The excluded bytes ahead of the range: from the line's start for
        // the first range, from the end of the previous range for the others
        // — which must then have ended its line.
        let prefix_start = match previous_end {
            None => {
                let mut at = start;
                while at > 0 && !ends_line(at - 1) {
                    at -= 1;
                }
                has_lone_cr |= at > 0 && bytes[at - 1] == b'\r';
                at
            }
            Some(previous) => {
                if previous == 0 || !ends_line(previous - 1) {
                    return None;
                }
                previous
            }
        };
        let prefix = host_text.get(prefix_start..start)?;
        if prefix.bytes().any(|byte| matches!(byte, b'\n' | b'\r')) {
            return None;
        }
        if previous_end.is_none() && prefix.encode_utf16().count() as u64 != start_column as u64 {
            return None;
        }

        // A blank line is kept with whatever prefix it has; the lines of text
        // must agree on theirs, but for trailing whitespace.
        let mut record = |line: u32, prefix_start: usize, prefix_end: usize, content: &str| {
            let Some(prefix) = host_text.get(prefix_start..prefix_end) else {
                return false;
            };
            if is_blank(content) {
                blank_lines.push((line, prefix));
                true
            } else {
                text_prefixes.insert(prefix);
                *marker.get_or_insert(prefix.trim_end()) == prefix.trim_end()
            }
        };
        let mut line_start = start;
        // A line the range opens has the excluded bytes ahead of it for a
        // prefix; a line it runs into has none.
        let mut line_prefix = prefix_start..start;
        for at in start..end {
            if ends_line(at) {
                has_lone_cr |= bytes.get(at) == Some(&b'\r');
                if !record(
                    line,
                    line_prefix.start,
                    line_prefix.end,
                    host_text.get(line_start..=at)?,
                ) {
                    return None;
                }
                line = line.checked_add(1)?;
                line_start = at + 1;
                line_prefix = line_start..line_start;
            }
        }
        // What the range holds after its last line break: a line the region
        // ends in the middle of, or — the range being empty — one it ends at
        // the start of. A range that ends with a line break leaves nothing.
        if (line_start < end || start == end)
            && !record(
                line,
                line_prefix.start,
                line_prefix.end,
                host_text.get(line_start..end)?,
            )
        {
            return None;
        }
        previous_end = Some(end);
    }

    // A line prefix is made of container markers and indentation, as the
    // formatting pipeline reads one: any other text ahead of a line (a
    // comment leader a query left out, a delimiter the region opens after)
    // is the host's own, and nothing says the lines an edit adds repeat it.
    // Every line having the same one says nothing either: in a string whose
    // lines all open with an excluded `\t`, the escape is text of each line.
    let marker = marker?;
    if !marker.chars().all(|c| c == '>' || c.is_whitespace()) {
        return None;
    }
    blank_lines.retain(|(_, prefix)| !text_prefixes.contains(prefix));
    let uniform = if text_prefixes.len() == 1 {
        let uniform = text_prefixes.into_iter().next()?;
        if uniform.is_empty() {
            return None;
        }
        Some(uniform)
    } else {
        blank_lines.retain(|(_, prefix)| marker.starts_with(prefix.trim_end()));
        if blank_lines.is_empty() {
            return None;
        }
        None
    };
    Some(LinePrefixes {
        uniform: uniform.map(Into::into),
        blank_lines: blank_lines
            .into_iter()
            .map(|(line, prefix)| (line, prefix.into()))
            .collect(),
        has_lone_cr,
    })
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
    use crate::language::injection::{collect_all_injections, compute_included_ranges};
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
    fn compute_line_column_offsets_without_ranges_returns_start_column() {
        // When called with None for included_ranges, returns vec![start_column]
        let offsets = compute_line_column_offsets("hello", 0..5, 4, None);
        assert_eq!(offsets, vec![4]);
    }

    #[test]
    fn compute_line_column_offsets_with_ranges_returns_per_line() {
        // Blockquote case: "> " prefix on each line → 2 UTF-16 units per line
        let text = "> ```lua\n> local x = 1\n> local y = 2\n> ```\n";
        let (byte_range, start_column, included_ranges) = blockquote_injection_data(text);
        assert!(included_ranges.is_some());

        let offsets =
            compute_line_column_offsets(text, byte_range, start_column, included_ranges.as_deref());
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
    fn compute_line_column_offsets_counts_a_lone_cr_as_a_line_end() {
        // A lone CR ends an LSP line, and the markdown grammar ends a
        // blockquote line there too, but tree-sitter rows split only at LF.
        // Offsets are read per LSP line of the virtual document, so every
        // line after the lone CR must still carry its "> " prefix.
        let text = "> ```lua\n> local x = 1\r> local y = 2\n> local z = 3\n> ```\n";
        let (byte_range, start_column, included_ranges) = blockquote_injection_data(text);

        let offsets =
            compute_line_column_offsets(text, byte_range, start_column, included_ranges.as_deref());

        assert_eq!(offsets[..3], [2, 2, 2], "{offsets:?}");
    }

    #[test]
    fn compute_line_column_offsets_converts_non_ascii_prefix_to_utf16() {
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

        // start_column mirrors production (already UTF-16, content.rs mints it
        // via encode_utf16 from the line-0 prefix).
        let offsets = compute_line_column_offsets(text, 0..30, 2, Some(&included_ranges));

        // A third, zero slot covers the line the second range's newline
        // ends on.
        assert_eq!(
            offsets[..2],
            [2, 2],
            "line 1 must mint the UTF-16 width (2), not the 4-byte width"
        );
    }

    /// The prefixes of the first fence in `text`, as discovery reads them.
    fn line_prefixes_of(text: &str) -> Option<LinePrefixes> {
        let (byte_range, start_column, included_ranges) = blockquote_injection_data(text);
        compute_line_prefixes(text, byte_range, start_column, included_ranges.as_deref())
    }

    /// Included ranges over the given byte spans. The points are unused.
    fn ranges(spans: &[std::ops::Range<usize>]) -> Vec<tree_sitter::Range> {
        spans
            .iter()
            .map(|span| tree_sitter::Range {
                start_byte: span.start,
                end_byte: span.end,
                start_point: tree_sitter::Point { row: 0, column: 0 },
                end_point: tree_sitter::Point { row: 0, column: 0 },
            })
            .collect()
    }

    #[test]
    fn line_prefixes_read_a_blockquote_marker_from_every_line() {
        let prefixes = line_prefixes_of("> ```lua\n> local x = 1\n> local y = 2\n> ```\n")
            .expect("one prefix on every line");

        assert_eq!(prefixes, LinePrefixes::for_test("> ", &[]));
        assert_eq!(prefixes.uniform(), Some("> "));
        assert_eq!(prefixes.of_blank_line(0), None);
    }

    #[test]
    fn line_prefixes_keep_what_a_blank_line_carries_instead() {
        // A blockquote keeps a bare `>` on a blank line.
        let quoted = line_prefixes_of("> ```lua\n> local x = 1\n>\n> local y = 2\n> ```\n")
            .expect("the lines holding text share a prefix");
        assert_eq!(quoted, LinePrefixes::for_test("> ", &[(1, ">")]));
        assert_eq!(quoted.of_blank_line(1), Some(">"));
        assert_eq!(quoted.of_blank_line(2), None);

        // A list item keeps nothing at all.
        let listed =
            line_prefixes_of("- item\n\n  ```lua\n  local x = 1\n\n  local y = 2\n  ```\n")
                .expect("the lines holding text share a prefix");
        assert_eq!(listed, LinePrefixes::for_test("  ", &[(1, "")]));
    }

    #[test]
    fn line_prefixes_follow_lsp_lines_and_non_ascii_prefixes() {
        let crlf = line_prefixes_of("> ```lua\r\n> local x = 1\r\n>\r\n> local y = 2\r\n> ```\r\n")
            .expect("CRLF lines share a prefix");
        assert_eq!(crlf, LinePrefixes::for_test("> ", &[(1, ">")]));

        // A lone CR ends the first line; the prefix is 3 bytes, 1 UTF-16 unit.
        let text = "\u{3000}let x = 1;\r\u{3000}let y = 2;\n";
        assert_eq!(
            compute_line_prefixes(text, 0..28, 1, Some(&ranges(&[3..14, 17..28]))),
            Some(LinePrefixes::for_test("\u{3000}", &[]).with_lone_cr_for_test())
        );
        // So does one ending the host line the region opens after.
        let text = "x\r> ab\n> c\n";
        assert_eq!(
            compute_line_prefixes(text, 4..11, 2, Some(&ranges(&[0..3, 5..7]))),
            Some(LinePrefixes::for_test("> ", &[]).with_lone_cr_for_test())
        );
    }

    #[test]
    fn line_prefixes_need_excluded_bytes_to_be_line_prefixes() {
        // Nothing excluded: nothing to read.
        assert_eq!(compute_line_prefixes("ab\ncd\n", 0..6, 0, None), None);
        // Nothing but line starts excluded: no prefix to add.
        assert_eq!(
            compute_line_prefixes("ab\ncd\n", 0..6, 0, Some(&ranges(&[0..3, 3..6]))),
            None
        );
        // A child excluded in the middle of a line.
        assert_eq!(
            compute_line_prefixes(
                "> ab${x}cd\n> ef\n",
                0..16,
                2,
                Some(&ranges(&[2..4, 8..11, 13..16]))
            ),
            None
        );
        // The first line's prefix is not what its column offset measures.
        assert_eq!(
            compute_line_prefixes("> ab\n> cd\n", 0..10, 0, Some(&ranges(&[2..5, 7..10]))),
            None
        );
    }

    #[test]
    fn line_prefixes_need_one_prefix_for_every_line_of_text() {
        // A lazy continuation line: text behind no prefix at all.
        assert_eq!(
            compute_line_prefixes("> ab\ncd\n> ef\n", 0..13, 2, Some(&ranges(&[2..8, 10..13]))),
            None
        );
        // Two markers of different widths.
        assert_eq!(
            compute_line_prefixes("> ab\n>cd\n", 0..9, 2, Some(&ranges(&[2..5, 6..9]))),
            None
        );
        // No line of text to take the prefix from.
        assert_eq!(
            compute_line_prefixes(">\n>\n", 0..4, 1, Some(&ranges(&[1..2, 3..4]))),
            None
        );
    }

    #[test]
    fn line_prefixes_that_differ_in_whitespace_are_kept_for_the_blank_lines() {
        // Which of the two a text on the blank line needs is not known, but
        // that it needs one is.
        assert_eq!(
            line_prefixes_of("> ```lua\n>a\n>\n> b\n>\t\n> ```\n"),
            // The bare `>` is what the first line of text has: nothing is
            // missing there.
            Some(LinePrefixes::for_test(None, &[(3, ">\t")]))
        );
        assert_eq!(
            line_prefixes_of("- item\n\n  ```lua\n\ta\n\n  b\n  ```\n"),
            Some(LinePrefixes::for_test(None, &[(1, "")]))
        );

        // A lazy continuation line has no such prefix, and neither has a
        // line opening with a child the region leaves out.
        for (text, spans) in [
            ("> ab\n>\ncd\n", [2..5, 6..7, 7..10]),
            ("{x}a\n\nbcd\n", [3..5, 5..6, 6..10]),
        ] {
            let start_column = spans[0].start as u32;
            let end = text.len();
            assert_eq!(
                compute_line_prefixes(text, 0..end, start_column, Some(&ranges(&spans))),
                None,
                "{text:?}"
            );
        }
    }

    #[test]
    fn line_prefixes_are_container_markers_and_indentation_only() {
        // A comment leader a query left out of the region is on every line,
        // but it is the host's text: nothing says a new line repeats it.
        assert_eq!(
            compute_line_prefixes("// ab\n// cd\n", 0..12, 3, Some(&ranges(&[3..6, 9..12]))),
            None
        );
        assert_eq!(
            compute_line_prefixes(
                ">\t> ab\n>\t> cd\n",
                0..14,
                4,
                Some(&ranges(&[4..7, 11..14]))
            ),
            Some(LinePrefixes::for_test(">\t> ", &[]))
        );
    }

    #[test]
    fn line_prefixes_cover_a_line_the_region_ends_inside() {
        // The region stops before the host's closing delimiter on its line...
        assert_eq!(
            compute_line_prefixes("> ab\n> cd'''\n", 0..9, 2, Some(&ranges(&[2..5, 7..9]))),
            Some(LinePrefixes::for_test("> ", &[]))
        );
        // ... or at the start of that line, right behind its prefix.
        assert_eq!(
            compute_line_prefixes("> ab\n> '''\n", 0..7, 2, Some(&ranges(&[2..5, 7..7]))),
            Some(LinePrefixes::for_test("> ", &[]))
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
    fn compute_line_column_offsets_oversized_column_does_not_panic() {
        // A stale range whose Point claims a later row and an oversized
        // column must not underflow or slice past the end. Lines and line
        // starts come from the bytes, so the range sits on line 0.
        let ranges = [range_at(2, 3, 1, 100)];
        let offsets = compute_line_column_offsets("hello", 0..5, 0, Some(&ranges));
        assert_eq!(offsets, vec![0]);
    }

    #[test]
    fn byte_to_point_anchored_stale_anchor_does_not_panic() {
        // "あ" is 3 bytes; an anchor landing mid-codepoint (byte 1) or past the
        // end must not panic the `text[anchor..clamped]` slice.
        let p = byte_to_point_anchored("あ", 3, 1, tree_sitter::Point { row: 0, column: 0 });
        assert_eq!(p.row, 0);
        let _ = byte_to_point_anchored("あ", 99, 50, tree_sitter::Point { row: 0, column: 0 });
    }
}
