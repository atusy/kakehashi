//! Token post-processing and LSP encoding.
//!
//! This module handles the final steps of semantic token processing:
//! - Excluding host tokens inside active injection regions
//! - Splitting overlapping tokens via sweep line algorithm
//! - Converting to LSP SemanticToken format with delta-relative positions
//!
//! Note: The term "delta encoding" in this module refers to the LSP protocol's
//! relative position encoding (delta_line, delta_start), not the
//! SemanticTokensDelta optimization which is handled by the `delta` module.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use tower_lsp_server::ls_types::{SemanticToken, SemanticTokens, SemanticTokensResult};

use super::token_collector::{ActiveInjectionBounds, RawToken, TokenKind};

/// Poll at most once per 64 units of linear work. Expensive library calls such
/// as sorting are surrounded by direct checkpoints because they cannot be
/// interrupted internally.
fn cancellation_requested(
    cancel: Option<&crate::cancel::CancelToken>,
    work_items: &mut usize,
) -> bool {
    crate::cancel::is_cancelled_periodically(cancel, work_items)
}

/// Priority key for token comparison. Higher values win.
///
/// Comparison order: `priority` (from `#set! priority N`, default 100),
/// then `depth` (injection depth), then inverse `node_byte_len` (smaller
/// nodes are more specific and win), then `pattern_index` (later patterns win).
fn token_priority(t: &RawToken) -> (u32, usize, usize, usize) {
    (
        t.priority,
        t.depth,
        usize::MAX - t.node_byte_len,
        t.pattern_index,
    )
}

/// Compute the UTF-16 width of a string.
fn utf16_width(s: &str) -> usize {
    if s.is_ascii() {
        return s.len();
    }
    s.chars().map(|c| c.len_utf16()).sum()
}

fn cached_utf16_width(
    cache: &mut Vec<Option<usize>>,
    lines: &[&str],
    line: usize,
) -> Option<usize> {
    let line_text = lines.get(line)?;
    if line >= cache.len() {
        cache.resize(line + 1, None);
    }
    Some(*cache[line].get_or_insert_with(|| utf16_width(line_text)))
}

type MultilineSpanKey = (usize, usize, usize);

fn multiline_region_key(
    region: &ActiveInjectionBounds,
    lines: &[&str],
    cancel: Option<&crate::cancel::CancelToken>,
    work_items: &mut usize,
) -> Result<Option<MultilineSpanKey>, ()> {
    if region.start_line == region.end_line {
        return Ok(None);
    }
    let Some(start_line) = lines.get(region.start_line) else {
        return Ok(None);
    };
    let end_width = match lines.get(region.end_line) {
        Some(end_line) => utf16_width(end_line),
        None if region.end_line == lines.len() && region.end_col == 0 => 0,
        None => return Ok(None),
    };
    let start_width = utf16_width(start_line);
    if region.start_col > start_width || region.end_col > end_width {
        return Ok(None);
    }
    let Some(mut length) = start_width.checked_sub(region.start_col) else {
        return Ok(None);
    };
    let Some(first_inner_line) = region.start_line.checked_add(1) else {
        return Ok(None);
    };
    for line_index in first_inner_line..region.end_line {
        if cancellation_requested(cancel, work_items) {
            return Err(());
        }
        let Some(line) = lines.get(line_index) else {
            return Ok(None);
        };
        let Some(next_length) = length
            .checked_add(1)
            .and_then(|value| value.checked_add(utf16_width(line)))
        else {
            return Ok(None);
        };
        length = next_length;
    }
    let Some(length) = length
        .checked_add(1)
        .and_then(|value| value.checked_add(region.end_col))
    else {
        return Ok(None);
    };
    Ok(Some((region.start_line, region.start_col, length)))
}

struct MultilineRegionMetadata {
    exact_match_keys: HashSet<MultilineSpanKey>,
    keys_by_region: Vec<Option<MultilineSpanKey>>,
}

/// Identify multiline host tokens whose original span exactly matches an active
/// injection region before per-line normalization destroys that information.
fn multiline_region_metadata(
    regions: &[ActiveInjectionBounds],
    lines: &[&str],
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<MultilineRegionMetadata> {
    if crate::cancel::is_cancelled(cancel) {
        return None;
    }
    let mut work_items = 0usize;
    let mut keys = HashSet::new();
    let mut keys_by_region = Vec::with_capacity(regions.len());
    for region in regions {
        if cancellation_requested(cancel, &mut work_items) {
            return None;
        }
        match multiline_region_key(region, lines, cancel, &mut work_items) {
            Ok(Some(key)) => {
                keys.insert(key);
                keys_by_region.push(Some(key));
            }
            Ok(None) => keys_by_region.push(None),
            Err(()) => return None,
        }
    }
    Some(MultilineRegionMetadata {
        exact_match_keys: keys,
        keys_by_region,
    })
}

fn partition_multiline_exact_matches(
    tokens: Vec<RawToken>,
    multiline_exact_matches: &HashSet<MultilineSpanKey>,
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<(Vec<RawToken>, Vec<RawToken>)> {
    let is_exact_match = |token: &RawToken| {
        token.depth == 0
            && multiline_exact_matches.contains(&(token.line, token.column, token.length))
    };
    let mut scan_work_items = 0usize;
    let mut has_exact_match = false;
    for token in &tokens {
        if cancellation_requested(cancel, &mut scan_work_items) {
            return None;
        }
        if is_exact_match(token) {
            has_exact_match = true;
            break;
        }
    }
    if !has_exact_match {
        if crate::cancel::is_cancelled(cancel) {
            return None;
        }
        return Some((Vec::new(), tokens));
    }

    let mut exact_match_tokens = Vec::new();
    let mut filterable_tokens = Vec::with_capacity(tokens.len());
    let mut work_items = 0usize;
    for token in tokens {
        if cancellation_requested(cancel, &mut work_items) {
            return None;
        }
        if is_exact_match(&token) {
            exact_match_tokens.push(token);
        } else {
            filterable_tokens.push(token);
        }
    }
    if crate::cancel::is_cancelled(cancel) {
        return None;
    }
    Some((exact_match_tokens, filterable_tokens))
}

/// Split multiline tokens into per-line fragments, skipping empty multiline fragments.
///
/// The sweep line algorithm groups tokens by `token.line` and treats
/// `[column, column+length)` as a 1D interval on that line. Multiline
/// tokens encode their total UTF-16 length (including +1 per inter-line
/// newline) in `length`, producing invalid fragments when the sweep line
/// splits around other tokens on the same start line.
#[cfg(test)]
fn split_multiline_tokens(tokens: Vec<RawToken>, lines: &[&str]) -> Vec<RawToken> {
    split_multiline_tokens_cancellable(tokens, lines, None)
        .expect("collection without a cancellation token cannot be cancelled")
}

fn split_multiline_tokens_cancellable(
    tokens: Vec<RawToken>,
    lines: &[&str],
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<Vec<RawToken>> {
    if crate::cancel::is_cancelled(cancel) {
        return None;
    }

    let mut result = Vec::with_capacity(tokens.len());
    let mut line_widths: Vec<Option<usize>> = Vec::new();
    let mut work_items = 0usize;
    for token in tokens {
        if cancellation_requested(cancel, &mut work_items) {
            return None;
        }
        // If the token's line is beyond the lines array, keep as-is (no line
        // info to determine whether it's multiline).
        let Some(line_width) = cached_utf16_width(&mut line_widths, lines, token.line) else {
            result.push(token);
            continue;
        };

        // Single-line token: column + length fits within the line
        if token.column + token.length <= line_width {
            result.push(token);
            continue;
        }

        // Multiline token: split into per-line fragments
        let mut remaining = token.length;
        let mut current_line = token.line;
        let mut start_col = token.column;

        while remaining > 0 && current_line < lines.len() {
            if cancellation_requested(cancel, &mut work_items) {
                return None;
            }
            let current_line_width =
                cached_utf16_width(&mut line_widths, lines, current_line).unwrap_or(0);
            let per_line_len = remaining.min(current_line_width.saturating_sub(start_col));

            if per_line_len > 0 {
                result.push(token.with_span(current_line, start_col, per_line_len));
            }

            // Subtract per_line_len + 1 (the +1 accounts for the newline between lines)
            remaining = remaining.saturating_sub(per_line_len + 1);
            current_line += 1;
            start_col = 0; // subsequent lines start at column 0
        }
    }
    Some(result)
}

/// Active-token candidate in the sweep-line heap, ordered by `token_priority`
/// with ties broken by `line_index` (later token in the sorted-by-column
/// order wins), matching the last-max semantics of `Iterator::max_by_key`.
/// `end` is carried along but excluded from `Ord` — it's only needed to
/// detect expiry, not to rank candidates.
struct HeapEntry {
    priority: (u32, usize, usize, usize),
    end: usize,
    line_index: usize,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.line_index == other.line_index
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then(self.line_index.cmp(&other.line_index))
    }
}

/// Split overlapping tokens on the same line using a sweep line algorithm.
///
/// For each line, collects breakpoints (start/end columns of all tokens),
/// then for each interval picks the highest-priority token as the winner.
/// Priority is determined by `(priority DESC, depth DESC, node_byte_len ASC, pattern_index DESC)`.
/// Transparent tokens (`TokenKind::Transparent`) are excluded from winner selection.
///
/// This replaces the previous dedup-at-same-position approach, producing
/// non-overlapping fragments that preserve both parent and child semantics.
///
/// Winner selection uses a max-heap of currently-active (emitted) tokens with
/// lazy expiry instead of rescanning every line-token per interval: each
/// token enters and leaves the heap exactly once, so this is O(k log k) per
/// line rather than the O(k) per-interval rescan (O(k^2) per line) it
/// replaced. This relies on breakpoints already covering every token's start
/// and end, so within one interval "active" (start <= interval_start < end)
/// is equivalent to "fully covers the interval".
#[cfg(test)]
fn split_overlapping_tokens(tokens: Vec<RawToken>) -> Vec<RawToken> {
    split_overlapping_tokens_cancellable(tokens, None)
        .expect("collection without a cancellation token cannot be cancelled")
}

fn split_overlapping_tokens_cancellable(
    mut tokens: Vec<RawToken>,
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<Vec<RawToken>> {
    if crate::cancel::is_cancelled(cancel) {
        return None;
    }
    if tokens.is_empty() {
        return Some(tokens);
    }

    // Sort by line first, then by start column for grouping
    tokens.sort_by(|a, b| a.line.cmp(&b.line).then(a.column.cmp(&b.column)));
    if crate::cancel::is_cancelled(cancel) {
        return None;
    }

    let mut result = Vec::with_capacity(tokens.len());

    // Reused across lines (`.clear()` at the top of each iteration) instead
    // of reallocating per line — a document sweep touches one of these per
    // line, so this avoids thousands of small heap allocations on large
    // documents.
    let mut breakpoints: Vec<usize> = Vec::new();
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();

    // Group tokens by line and process each line independently
    let mut line_start = 0;
    let mut work_items = 0usize;
    while line_start < tokens.len() {
        if cancellation_requested(cancel, &mut work_items) {
            return None;
        }
        let current_line = tokens[line_start].line;
        let mut line_end = line_start;
        while line_end < tokens.len() && tokens[line_end].line == current_line {
            line_end += 1;
        }

        let line_tokens = &tokens[line_start..line_end];

        // 1. Collect all breakpoints (start and end columns)
        breakpoints.clear();
        breakpoints.reserve(line_tokens.len() * 2);
        for t in line_tokens {
            if cancellation_requested(cancel, &mut work_items) {
                return None;
            }
            breakpoints.push(t.column);
            breakpoints.push(t.column + t.length);
        }
        breakpoints.sort_unstable();
        breakpoints.dedup();
        if crate::cancel::is_cancelled(cancel) {
            return None;
        }

        // 2. Sweep the intervals, maintaining a max-heap of active tokens.
        // Transparent tokens are never pushed — they only contributed
        // breakpoints above and never compete for winning.
        heap.clear();
        heap.reserve(line_tokens.len());
        let mut next_token = 0;

        for window in breakpoints.windows(2) {
            if cancellation_requested(cancel, &mut work_items) {
                return None;
            }
            let interval_start = window[0];
            let interval_end = window[1];

            if interval_start == interval_end {
                continue; // zero-length interval
            }

            while next_token < line_tokens.len() && line_tokens[next_token].column <= interval_start
            {
                let t = &line_tokens[next_token];
                if t.kind.is_emitted() {
                    heap.push(HeapEntry {
                        priority: token_priority(t),
                        end: t.column + t.length,
                        line_index: next_token,
                    });
                }
                next_token += 1;
            }

            while let Some(top) = heap.peek() {
                if top.end <= interval_start {
                    heap.pop();
                } else {
                    break;
                }
            }

            if let Some(top) = heap.peek() {
                let winner = &line_tokens[top.line_index];
                result.push(winner.with_span(
                    current_line,
                    interval_start,
                    interval_end - interval_start,
                ));
            }
        }

        line_start = line_end;
    }

    // Merge adjacent fragments with the same properties to reduce output size
    if !merge_adjacent_fragments(&mut result, cancel) {
        return None;
    }

    Some(result)
}

/// Merge adjacent fragments on the same line that have the same token type.
///
/// After sweep line splitting, fragments like `keyword[0,3) + keyword[3,5)` can
/// be merged into a single `keyword[0,5)` to reduce the number of tokens in output.
fn merge_adjacent_fragments(
    tokens: &mut Vec<RawToken>,
    cancel: Option<&crate::cancel::CancelToken>,
) -> bool {
    if tokens.len() < 2 {
        return !crate::cancel::is_cancelled(cancel);
    }
    let mut write = 0;
    let mut work_items = 0usize;
    for read in 1..tokens.len() {
        if cancellation_requested(cancel, &mut work_items) {
            return false;
        }
        let can_merge = tokens[write].line == tokens[read].line
            && tokens[write].column + tokens[write].length == tokens[read].column
            && tokens[write].kind == tokens[read].kind
            && tokens[write].depth == tokens[read].depth
            && tokens[write].pattern_index == tokens[read].pattern_index
            && tokens[write].priority == tokens[read].priority;

        if can_merge {
            tokens[write].length += tokens[read].length;
        } else {
            write += 1;
            if write != read {
                tokens[write] = tokens[read].clone();
            }
        }
    }
    tokens.truncate(write + 1);
    true
}

/// Check whether a single-line token is fully inside one active injection region.
///
/// Uses lexicographic tuple comparison: `(line, col) >= (start_line, start_col)`
/// covers all four cases (middle line, start line, end line, single-line region).
fn token_fully_in_region(token: &RawToken, r: &ActiveInjectionBounds) -> bool {
    let token_end = token.column + token.length;
    (token.line, token.column) >= (r.start_line, r.start_col)
        && (token.line, token_end) <= (r.end_line, r.end_col)
}

/// Check whether a token exactly matches one active injection region's bounds.
///
/// This mirrors the exact-match exception in `is_in_exclusion_range()`: when
/// a host capture sits on the same tree-sitter node as `@injection.content`
/// (e.g., fish `(comment) @comment` + `(comment) @injection.content`), the
/// host token should survive to the sweep-line algorithm, which splits it
/// around injection tokens and preserves the host type in uncovered gaps.
fn token_exact_matches_region(token: &RawToken, r: &ActiveInjectionBounds) -> bool {
    let token_end = token.column + token.length;
    token.line == r.start_line
        && token.line == r.end_line
        && token.column == r.start_col
        && token_end == r.end_col
}

/// Collect the injection region intervals that overlap a host token's line.
///
/// For each region that overlaps the token's line, returns the `(start_col, end_col)`
/// interval on that line. Multi-line regions produce intervals that extend to
/// line-end or start from column 0 as appropriate.
///
/// Used in tests as a helper to produce precomputed intervals for
/// `split_host_token_around_regions`. Production code uses
/// `build_region_intervals_map` which precomputes intervals for all lines in one pass.
#[cfg(test)]
fn region_intervals_on_line(
    token_line: usize,
    line_width: usize,
    regions: &[ActiveInjectionBounds],
) -> Vec<(usize, usize)> {
    let mut intervals = Vec::new();
    for r in regions {
        // Region must overlap this line
        if token_line < r.start_line || token_line > r.end_line {
            continue;
        }
        // Determine the interval on this line
        let start_col = if token_line == r.start_line {
            r.start_col
        } else {
            0
        };
        let end_col = if token_line == r.end_line {
            r.end_col
        } else {
            line_width
        };
        if start_col < end_col {
            intervals.push((start_col, end_col));
        }
    }
    // Sort intervals by (start_col, end_col). Overlaps are handled correctly
    // by the consumer's cursor-based subtraction (cursor advances past the
    // further end of overlapping intervals).
    intervals.sort_unstable();
    intervals
}

/// Precompute per-line region intervals from all injection regions.
///
/// Builds a map from line number to sorted `(start_col, end_col)` intervals,
/// so that `split_host_token_around_regions` can look up intervals in O(1)
/// instead of scanning all regions per token.
fn build_region_intervals_map(
    regions: &[ActiveInjectionBounds],
    lines: &[&str],
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<HashMap<usize, Vec<(usize, usize)>>> {
    if crate::cancel::is_cancelled(cancel) {
        return None;
    }
    let mut map: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
    let mut work_items = 0usize;
    for r in regions {
        for line_idx in r.start_line..=r.end_line {
            if cancellation_requested(cancel, &mut work_items) {
                return None;
            }
            if line_idx >= lines.len() {
                break;
            }
            let line_width = utf16_width(lines[line_idx]);
            let start_col = if line_idx == r.start_line {
                r.start_col
            } else {
                0
            };
            let end_col = if line_idx == r.end_line {
                r.end_col
            } else {
                line_width
            };
            if start_col < end_col {
                map.entry(line_idx).or_default().push((start_col, end_col));
            }
        }
    }
    // Sort each line's intervals
    for intervals in map.values_mut() {
        intervals.sort_unstable();
        if crate::cancel::is_cancelled(cancel) {
            return None;
        }
    }
    Some(map)
}

/// Split a host token around injection region intervals, keeping only the
/// fragments that fall outside all regions.
///
/// Used by both injection region exclusion (multiline partial overlaps) and
/// `@none` pre-processing to punch holes in parent tokens.
fn split_host_token_around_regions(
    token: &RawToken,
    intervals: &[(usize, usize)],
) -> Vec<RawToken> {
    if intervals.is_empty() {
        return vec![token.clone()];
    }

    let token_start = token.column;
    let token_end = token.column + token.length;

    // Subtract region intervals from the token's range
    let mut fragments = Vec::new();
    let mut cursor = token_start;

    for (region_start, region_end) in intervals {
        if cursor >= token_end {
            break;
        }
        // Fragment before this region
        if cursor < *region_start {
            let frag_end = (*region_start).min(token_end);
            if cursor < frag_end {
                fragments.push(token.with_span(token.line, cursor, frag_end - cursor));
            }
        }
        cursor = (*region_end).max(cursor);
    }

    // Fragment after all regions
    if cursor < token_end {
        fragments.push(token.with_span(token.line, cursor, token_end - cursor));
    }

    fragments
}

/// Split parent tokens around `@none` regions (nvim-treesitter convention) and
/// around code interpolated into strings, which is collected like `@none`.
///
/// `@none` punches holes in parent highlighting (e.g., `(interpolation) @none`
/// removes `@string` coverage from f-string interpolation slots). Tokens whose
/// `node_byte_len` is strictly larger than the `@none` token (ancestor nodes)
/// are split around `@none` intervals; child tokens (smaller `node_byte_len`)
/// are preserved unchanged. `@none` tokens themselves are discarded.
/// Interpolated code only splits the string and the tokens around it, so its
/// `node_byte_len` is just below that of the string.
fn apply_none_preprocessing(
    tokens: Vec<RawToken>,
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<Vec<RawToken>> {
    if crate::cancel::is_cancelled(cancel) {
        return None;
    }
    let (none_tokens, tokens): (Vec<_>, Vec<_>) = tokens
        .into_iter()
        .partition(|t| t.kind == TokenKind::NoneCapture);

    if none_tokens.is_empty() {
        return Some(tokens);
    }

    // Build per-line @none intervals with their node sizes for O(1) lookup.
    let mut none_intervals: HashMap<usize, Vec<(usize, usize, usize)>> = HashMap::new();
    let mut work_items = 0usize;
    for t in &none_tokens {
        if cancellation_requested(cancel, &mut work_items) {
            return None;
        }
        none_intervals.entry(t.line).or_default().push((
            t.column,
            t.column + t.length,
            t.node_byte_len,
        ));
    }
    for intervals in none_intervals.values_mut() {
        intervals.sort_unstable();
        if crate::cancel::is_cancelled(cancel) {
            return None;
        }
    }

    let mut result = Vec::with_capacity(tokens.len());
    for token in tokens {
        if cancellation_requested(cancel, &mut work_items) {
            return None;
        }
        if let Some(line_intervals) = none_intervals.get(&token.line) {
            // Find @none intervals that are within this token AND have
            // smaller node_byte_len (meaning @none is on a child node).
            // Looking only at those that start inside the token matters on
            // long lines, such as minified code, with many of both.
            let token_end = token.column + token.length;
            let first = line_intervals.partition_point(|(start, ..)| *start < token.column);
            let dominated: Vec<(usize, usize)> = line_intervals[first..]
                .iter()
                .take_while(|(start, ..)| *start < token_end)
                .filter(|(_, end, none_len)| *none_len < token.node_byte_len && *end <= token_end)
                .map(|(start, end, _)| (*start, *end))
                .collect();

            if !dominated.is_empty() {
                result.extend(split_host_token_around_regions(&token, &dominated));
                continue;
            }
        }
        result.push(token);
    }
    Some(result)
}

/// Request-local region metadata shared by ordinary and exact-host filtering.
struct InjectionRegionIndex {
    regions_by_line: HashMap<usize, Vec<usize>>,
    region_intervals: HashMap<usize, Vec<(usize, usize)>>,
    multiline_keys: Vec<Option<MultilineSpanKey>>,
}

fn build_injection_region_index(
    regions: &[ActiveInjectionBounds],
    lines: &[&str],
    multiline_keys: Vec<Option<MultilineSpanKey>>,
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<InjectionRegionIndex> {
    Some(InjectionRegionIndex {
        regions_by_line: build_regions_by_line(regions, cancel)?,
        region_intervals: build_region_intervals_map(regions, lines, cancel)?,
        multiline_keys,
    })
}

/// Filter host tokens (depth=0) against pre-indexed active injection regions.
///
/// - Depth > 0 tokens pass through unchanged.
/// - Exact-match tokens are kept for sweep-line resolution (fish comment pattern).
/// - Fully-contained tokens are removed (prevents code block host token leaks).
/// - Single-line partial overlaps are kept whole so the sweep line can use the
///   host token as a gap filler (e.g., a heading token covering plain text that
///   markdown_inline doesn't capture; blockquote prose gaps are trimmed to this
///   shape at the push site — see `rebuild_context`).
/// - Multiline partial overlaps are split; only fragments outside the region
///   are kept (e.g., in a blockquoted code fence the `> ` prefix survives,
///   the code content is removed).
fn filter_by_injection_regions_indexed(
    tokens: Vec<RawToken>,
    regions: &[ActiveInjectionBounds],
    lines: &[&str],
    index: &InjectionRegionIndex,
    exempt_multiline_key: Option<MultilineSpanKey>,
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<Vec<RawToken>> {
    let mut filtered = Vec::with_capacity(tokens.len());
    let mut work_items = 0usize;
    for token in tokens {
        if cancellation_requested(cancel, &mut work_items) {
            return None;
        }
        if token.depth > 0 {
            filtered.push(token);
            continue;
        }
        let line_regions = index
            .regions_by_line
            .get(&token.line)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        let is_exempt = |region_index: usize| {
            exempt_multiline_key.is_some_and(|key| {
                index.multiline_keys.get(region_index).copied().flatten() == Some(key)
            })
        };
        if line_regions
            .iter()
            .any(|&i| !is_exempt(i) && token_exact_matches_region(&token, &regions[i]))
        {
            filtered.push(token);
            continue;
        }
        if line_regions
            .iter()
            .any(|&i| !is_exempt(i) && token_fully_in_region(&token, &regions[i]))
        {
            continue;
        }
        // Partial overlap: check if any overlapping region is single-line.
        // Single-line regions indicate a direct child injection (e.g.,
        // markdown_inline within a heading, or a newline-trimmed blockquote
        // prose gap) where the host token should fill gaps. Multiline
        // regions indicate container injections (e.g., blockquoted code
        // fence content) where the host should not leak.
        //
        // Note: a token overlapping both single-line and multiline regions
        // simultaneously is not a practical concern — the hierarchical
        // injection architecture processes each depth level separately,
        // so a given depth's active regions are homogeneous in nature.
        let token_end = token.column + token.length;
        let overlaps_single_line_region = line_regions.iter().any(|&i| {
            let r = &regions[i];
            !is_exempt(i)
                && r.start_line == r.end_line
                && r.start_line == token.line
                && r.start_col < token_end
                && r.end_col > token.column
        });
        if overlaps_single_line_region {
            filtered.push(token);
        } else {
            let mut unexempted_intervals = Vec::new();
            let intervals = if exempt_multiline_key.is_some() {
                let line_width = lines.get(token.line).map(|line| utf16_width(line));
                if let Some(line_width) = line_width {
                    for &i in line_regions {
                        if is_exempt(i) {
                            continue;
                        }
                        let region = &regions[i];
                        let start_col = if token.line == region.start_line {
                            region.start_col
                        } else {
                            0
                        };
                        let end_col = if token.line == region.end_line {
                            region.end_col
                        } else {
                            line_width
                        };
                        if start_col < end_col {
                            unexempted_intervals.push((start_col, end_col));
                        }
                    }
                    unexempted_intervals.sort_unstable();
                }
                unexempted_intervals.as_slice()
            } else {
                index
                    .region_intervals
                    .get(&token.line)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[])
            };
            filtered.extend(split_host_token_around_regions(&token, intervals));
        }
    }
    Some(filtered)
}

/// Index active injection regions by every host line they span.
///
/// Returns a map from line number to the indices (into `regions`) of the
/// regions that touch that line. A token on line L only needs to consider
/// regions in `map[L]`, turning the per-token region checks in
/// [`filter_by_injection_regions`] from O(regions) into O(regions-on-line)
/// — amortized O(1) for the common case of few regions per line.
// NOTE (vs `build_region_intervals_map`'s `line_idx >= lines.len()` guard):
// this map is keyed purely by line NUMBER and never indexes the `lines` slice,
// so it must index EVERY line a region spans regardless of `lines.len()`. Tokens
// are matched by line number here; clamping to `lines.len()` would drop region
// lines that tokens still fall on (a finalize test exercises exactly this with
// an empty `lines` slice). Active regions are document-bounded in practice, so
// the range is not actually unbounded.
fn build_regions_by_line(
    regions: &[ActiveInjectionBounds],
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<HashMap<usize, Vec<usize>>> {
    if crate::cancel::is_cancelled(cancel) {
        return None;
    }
    let mut map: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut work_items = 0usize;
    for (i, r) in regions.iter().enumerate() {
        for line in r.start_line..=r.end_line {
            if cancellation_requested(cancel, &mut work_items) {
                return None;
            }
            map.entry(line).or_default().push(i);
        }
    }
    Some(map)
}

/// Post-process and delta-encode raw tokens into SemanticTokensResult.
///
/// This shared helper:
/// 1. Removes host tokens fully inside active injection regions
/// 2. Splits overlapping tokens via sweep line
/// 3. Delta-encodes for LSP protocol
#[cfg(test)]
pub(super) fn finalize_tokens(
    all_tokens: Vec<RawToken>,
    active_injection_regions: &[ActiveInjectionBounds],
    lines: &[&str],
) -> Option<SemanticTokensResult> {
    finalize_tokens_cancellable(all_tokens, active_injection_regions, lines, None)
}

fn filter_multiline_exact_match_tokens(
    tokens: Vec<RawToken>,
    active_injection_regions: &[ActiveInjectionBounds],
    lines: &[&str],
    index: &InjectionRegionIndex,
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<Vec<RawToken>> {
    let mut filtered = Vec::new();
    let mut work_items = 0usize;
    for token in tokens {
        if cancellation_requested(cancel, &mut work_items) {
            return None;
        }
        let token_key = (token.line, token.column, token.length);
        // The exact-match exception is region-local. Exclude only regions with
        // these original bounds, then apply normal Stage 1 filtering for any
        // other overlapping active region before restoring the fragments.
        let fragments = split_multiline_tokens_cancellable(vec![token], lines, cancel)?;
        filtered.extend(filter_by_injection_regions_indexed(
            fragments,
            active_injection_regions,
            lines,
            index,
            Some(token_key),
            cancel,
        )?);
    }
    Some(filtered)
}

pub(super) fn finalize_tokens_cancellable(
    all_tokens: Vec<RawToken>,
    active_injection_regions: &[ActiveInjectionBounds],
    lines: &[&str],
    cancel: Option<&crate::cancel::CancelToken>,
) -> Option<SemanticTokensResult> {
    if crate::cancel::is_cancelled(cancel) {
        return None;
    }

    // Preserve the exact-match exception across normalization. Once a multiline
    // host token is split into per-line fragments, none of those fragments can
    // equal the original multiline injection region, so Stage 1 would mistake
    // them for fully-contained host leakage. Partial overlaps (notably Markdown
    // fenced-code containers) remain in `filterable_tokens` and are still
    // removed inside the region. Preserved exact hosts are later filtered
    // against every *other* overlapping region; the exception is not global.
    let multiline_regions = multiline_region_metadata(active_injection_regions, lines, cancel)?;
    let (exact_match_tokens, filterable_tokens) = if multiline_regions.exact_match_keys.is_empty() {
        (Vec::new(), all_tokens)
    } else {
        partition_multiline_exact_matches(all_tokens, &multiline_regions.exact_match_keys, cancel)?
    };
    let region_index = build_injection_region_index(
        active_injection_regions,
        lines,
        multiline_regions.keys_by_region,
        cancel,
    )?;

    // Split multiline tokens into per-line tokens before the sweep line,
    // which treats [column, column+length) as a 1D interval on a single line.
    let mut all_tokens = split_multiline_tokens_cancellable(filterable_tokens, lines, cancel)?;

    // Filter out zero-length tokens before the sweep line overlap resolution.
    // Unknown captures are already filtered at collection time (CaptureResult::Suppressed → continue).
    all_tokens.retain(|token| token.length > 0);

    let mut all_tokens = filter_by_injection_regions_indexed(
        all_tokens,
        active_injection_regions,
        lines,
        &region_index,
        None,
        cancel,
    )?;
    all_tokens.extend(filter_multiline_exact_match_tokens(
        exact_match_tokens,
        active_injection_regions,
        lines,
        &region_index,
        cancel,
    )?);

    let all_tokens = apply_none_preprocessing(all_tokens, cancel)?;

    // Split overlapping tokens using sweep line algorithm.
    // This replaces the old sort + dedup approach, producing non-overlapping
    // fragments that preserve both parent and child semantics.
    let all_tokens = split_overlapping_tokens_cancellable(all_tokens, cancel)?;

    if all_tokens.is_empty() {
        return None;
    }

    // Delta-encode
    let mut data = Vec::with_capacity(all_tokens.len());
    let mut last_line = 0usize;
    let mut last_start = 0usize;
    let mut work_items = 0usize;

    for token in all_tokens {
        if cancellation_requested(cancel, &mut work_items) {
            return None;
        }
        let (token_type, token_modifiers_bitset) = match token.kind {
            // Token type/modifiers were resolved to legend indices at collection
            // time, so encoding is just a copy here (no per-token re-parse).
            TokenKind::Mapped(token_type, modifiers) => (token_type, modifiers),
            // Invalid user mapping: competed in the sweep line but emits nothing.
            TokenKind::MappedUnknown(ref type_name) => {
                log::warn!(
                    target: "kakehashi::semantic",
                    "Skipping token with unknown type '{}' at line {} col {}",
                    type_name, token.line, token.column
                );
                continue;
            }
            // Transparent or NoneCapture tokens should not reach delta encoding,
            // but if they do, skip silently.
            TokenKind::Transparent | TokenKind::NoneCapture => continue,
        };

        let delta_line = token.line.saturating_sub(last_line);
        let delta_start = if delta_line == 0 {
            token.column.saturating_sub(last_start)
        } else {
            token.column
        };

        data.push(SemanticToken {
            delta_line: delta_line as u32,
            delta_start: delta_start as u32,
            length: token.length as u32,
            token_type,
            token_modifiers_bitset,
        });

        last_line = token.line;
        last_start = token.column;
    }

    if crate::cancel::is_cancelled(cancel) {
        return None;
    }

    Some(SemanticTokensResult::Tokens(SemanticTokens {
        result_id: None,
        data,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::legend::map_capture_to_token_type_and_modifiers;
    use super::*;
    use rstest::rstest;

    /// Shorthand for a token kind from a name, so tests read in terms of names.
    ///
    /// Legend names resolve to `Mapped(token_type, modifiers)`; non-legend names
    /// (e.g., "markup.raw.block") map to `MappedUnknown` — the kind that, like a
    /// misconfigured user mapping, competes in the sweep line but emits nothing.
    fn mapped(name: &str) -> TokenKind {
        match map_capture_to_token_type_and_modifiers(name) {
            Some((token_type, modifiers)) => TokenKind::Mapped(token_type, modifiers),
            None => TokenKind::MappedUnknown(name.into()),
        }
    }

    /// Helper to create a RawToken with explicit priority (node_byte_len defaults to 0)
    fn make_token_with_priority(
        line: usize,
        column: usize,
        length: usize,
        name: &str,
        depth: usize,
        pattern_index: usize,
        priority: u32,
    ) -> RawToken {
        RawToken {
            line,
            column,
            length,
            kind: mapped(name),
            depth,
            pattern_index,
            priority,
            node_byte_len: 0,
        }
    }

    /// Helper to create a RawToken with all fields explicit.
    #[allow(clippy::too_many_arguments)]
    fn make_token_full(
        line: usize,
        column: usize,
        length: usize,
        kind: TokenKind,
        depth: usize,
        pattern_index: usize,
        priority: u32,
        node_byte_len: usize,
    ) -> RawToken {
        RawToken {
            line,
            column,
            length,
            kind,
            depth,
            pattern_index,
            priority,
            node_byte_len,
        }
    }

    /// Helper to create a RawToken for testing (priority defaults to 100, node_byte_len to 0)
    fn make_token(
        line: usize,
        column: usize,
        length: usize,
        name: &str,
        depth: usize,
        pattern_index: usize,
    ) -> RawToken {
        make_token_with_priority(line, column, length, name, depth, pattern_index, 100)
    }

    #[test]
    fn finalize_tokens_cancellable_stops_when_cancelled() {
        let cancel = crate::cancel::CancelToken::default();
        cancel.cancel();
        let tokens = vec![make_token_with_priority(0, 0, 3, "keyword", 0, 0, 100)];

        assert!(finalize_tokens_cancellable(tokens, &[], &[], Some(&cancel)).is_none());
    }

    #[test]
    fn finalize_tokens_cancellable_stops_at_periodic_mid_pass_checkpoint() {
        let cancel = crate::cancel::CancelToken::default();
        cancel.cancel_after_polls(3);
        let tokens = (0..512)
            .map(|line| make_token(line, 0, 1, "variable", 0, 0))
            .collect();
        let lines = vec!["x"; 512];

        assert!(finalize_tokens_cancellable(tokens, &[], &lines, Some(&cancel)).is_none());
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn exact_match_partition_stops_at_periodic_mid_pass_checkpoint() {
        let cancel = crate::cancel::CancelToken::default();
        cancel.cancel_after_polls(1);
        let tokens = (0..512)
            .map(|line| make_token(line, 0, 1, "variable", 0, 0))
            .collect();
        let keys = HashSet::from([(0, 0, 1)]);

        assert!(
            partition_multiline_exact_matches(tokens, &keys, Some(&cancel)).is_none(),
            "classification must remain cancellable on large token sets"
        );
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn exact_match_partition_reuses_input_when_no_token_matches() {
        let tokens = vec![make_token(0, 0, 1, "variable", 0, 0)];
        let input_ptr = tokens.as_ptr();
        let keys = HashSet::from([(1, 0, 1)]);

        let (exact, filterable) = partition_multiline_exact_matches(tokens, &keys, None).unwrap();

        assert!(exact.is_empty());
        assert_eq!(
            filterable.as_ptr(),
            input_ptr,
            "a nonmatching pass must return the original allocation"
        );
    }

    #[test]
    fn exact_match_key_collection_does_not_scan_lines_after_region() {
        let cancel = crate::cancel::CancelToken::default();
        cancel.cancel_after_polls(3);
        let lines = vec!["x"; 512];
        let regions = [ActiveInjectionBounds {
            start_line: 0,
            start_col: 0,
            end_line: 1,
            end_col: 1,
        }];

        let metadata = multiline_region_metadata(&regions, &lines, Some(&cancel));

        assert_eq!(
            metadata.map(|metadata| metadata.exact_match_keys),
            Some(HashSet::from([(0, 0, 3)]))
        );
        assert!(
            !cancel.is_cancelled(),
            "unrelated lines after the region must not be visited"
        );
    }

    #[test]
    fn exact_match_key_collection_checks_cancellation_for_single_line_regions() {
        let cancel = crate::cancel::CancelToken::default();
        cancel.cancel_after_polls(2);
        let lines = vec!["x"; 512];
        let regions: Vec<_> = (0..512)
            .map(|line| ActiveInjectionBounds {
                start_line: line,
                start_col: 0,
                end_line: line,
                end_col: 1,
            })
            .collect();

        assert!(
            multiline_region_metadata(&regions, &lines, Some(&cancel)).is_none(),
            "the all-single-line region pass must remain cancellable"
        );
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn finalize_tokens_returns_none_for_empty_input() {
        let tokens: Vec<RawToken> = vec![];
        assert!(finalize_tokens(tokens, &[], &[]).is_none());
    }

    #[test]
    fn finalize_tokens_filters_zero_length_tokens() {
        let tokens = vec![
            make_token(0, 0, 0, "keyword", 0, 0), // zero length - should be filtered
            make_token(0, 5, 3, "variable", 0, 0), // valid
        ];
        let result = finalize_tokens(tokens, &[], &[]);
        assert!(result.is_some());

        if let Some(SemanticTokensResult::Tokens(semantic_tokens)) = result {
            assert_eq!(semantic_tokens.data.len(), 1);
            assert_eq!(semantic_tokens.data[0].delta_start, 5);
        } else {
            panic!("Expected Tokens variant");
        }
    }

    #[test]
    fn finalize_tokens_returns_none_when_all_tokens_are_zero_length() {
        let tokens = vec![
            make_token(0, 0, 0, "keyword", 0, 0),
            make_token(1, 5, 0, "variable", 0, 0),
        ];
        assert!(finalize_tokens(tokens, &[], &[]).is_none());
    }

    #[test]
    fn finalize_tokens_skips_zero_length_multiline_fragments() {
        let lines = &["abc", "de"];
        let tokens = vec![make_token(0, 3, 3, "string", 0, 0)];

        let SemanticTokensResult::Tokens(semantic_tokens) =
            finalize_tokens(tokens, &[], lines).expect("should produce tokens")
        else {
            panic!("Expected Tokens variant");
        };

        assert!(semantic_tokens.data.iter().all(|token| token.length > 0));
        assert_eq!(semantic_tokens.data.len(), 1);
        assert_eq!(semantic_tokens.data[0].delta_line, 1);
        assert_eq!(semantic_tokens.data[0].delta_start, 0);
        assert_eq!(semantic_tokens.data[0].length, 2);
    }

    #[test]
    fn finalize_tokens_sorts_by_position() {
        let tokens = vec![
            make_token(1, 0, 3, "keyword", 0, 0),  // line 1
            make_token(0, 10, 3, "string", 0, 0),  // line 0, col 10
            make_token(0, 0, 3, "function", 0, 0), // line 0, col 0
        ];
        let result = finalize_tokens(tokens, &[], &[]);
        assert!(result.is_some());

        if let Some(SemanticTokensResult::Tokens(semantic_tokens)) = result {
            assert_eq!(semantic_tokens.data.len(), 3);
            // First token: line 0, col 0 (delta_line=0, delta_start=0)
            assert_eq!(semantic_tokens.data[0].delta_line, 0);
            assert_eq!(semantic_tokens.data[0].delta_start, 0);
            // Second token: line 0, col 10 (delta_line=0, delta_start=10)
            assert_eq!(semantic_tokens.data[1].delta_line, 0);
            assert_eq!(semantic_tokens.data[1].delta_start, 10);
            // Third token: line 1, col 0 (delta_line=1, delta_start=0)
            assert_eq!(semantic_tokens.data[2].delta_line, 1);
            assert_eq!(semantic_tokens.data[2].delta_start, 0);
        } else {
            panic!("Expected Tokens variant");
        }
    }

    #[test]
    fn finalize_tokens_delta_encoding_same_line() {
        // Multiple tokens on the same line use delta_start relative to previous token
        let tokens = vec![
            make_token(0, 0, 3, "keyword", 0, 0),
            make_token(0, 5, 4, "function", 0, 0),
            make_token(0, 12, 2, "variable", 0, 0),
        ];
        let result = finalize_tokens(tokens, &[], &[]);
        assert!(result.is_some());

        if let Some(SemanticTokensResult::Tokens(semantic_tokens)) = result {
            assert_eq!(semantic_tokens.data.len(), 3);
            // First: delta_line=0, delta_start=0
            assert_eq!(semantic_tokens.data[0].delta_line, 0);
            assert_eq!(semantic_tokens.data[0].delta_start, 0);
            // Second: delta_line=0, delta_start=5 (relative to previous start=0)
            assert_eq!(semantic_tokens.data[1].delta_line, 0);
            assert_eq!(semantic_tokens.data[1].delta_start, 5);
            // Third: delta_line=0, delta_start=7 (12 - 5 = 7)
            assert_eq!(semantic_tokens.data[2].delta_line, 0);
            assert_eq!(semantic_tokens.data[2].delta_start, 7);
        } else {
            panic!("Expected Tokens variant");
        }
    }

    #[test]
    fn finalize_tokens_delta_encoding_new_line_resets_column() {
        // When moving to a new line, delta_start is absolute column (not relative)
        let tokens = vec![
            make_token(0, 5, 3, "keyword", 0, 0),
            make_token(1, 10, 4, "function", 0, 0),
        ];
        let result = finalize_tokens(tokens, &[], &[]);
        assert!(result.is_some());

        if let Some(SemanticTokensResult::Tokens(semantic_tokens)) = result {
            assert_eq!(semantic_tokens.data.len(), 2);
            // First: delta_line=0, delta_start=5
            assert_eq!(semantic_tokens.data[0].delta_line, 0);
            assert_eq!(semantic_tokens.data[0].delta_start, 5);
            // Second: delta_line=1, delta_start=10 (absolute, not relative)
            assert_eq!(semantic_tokens.data[1].delta_line, 1);
            assert_eq!(semantic_tokens.data[1].delta_start, 10);
        } else {
            panic!("Expected Tokens variant");
        }
    }

    // ── sweep line (split_overlapping_tokens) tests ──────────────────

    /// Helper to extract RawTokens from split_overlapping_tokens output for assertion.
    /// Returns (column, length, kind) tuples sorted by position.
    fn extract_fragments(tokens: Vec<RawToken>) -> Vec<(usize, usize, TokenKind)> {
        let result = split_overlapping_tokens(tokens);
        result
            .into_iter()
            .map(|t| (t.column, t.length, t.kind))
            .collect()
    }

    #[test]
    fn split_no_overlap_both_survive() {
        // Two disjoint tokens on the same line → both survive unchanged.
        let tokens = vec![
            make_token(0, 0, 3, "keyword", 0, 0),
            make_token(0, 5, 4, "variable", 0, 0),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![(0, 3, mapped("keyword")), (5, 4, mapped("variable")),]
        );
    }

    #[test]
    fn split_full_containment_parent_splits_into_two() {
        // Parent [0,10) at pattern_index=0, child [3,7) at pattern_index=1.
        // Child's later pattern_index wins; parent should split into [0,3) and [7,10).
        let tokens = vec![
            make_token(0, 0, 10, "keyword", 0, 0),
            make_token(0, 3, 4, "variable", 0, 1),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![
                (0, 3, mapped("keyword")),
                (3, 4, mapped("variable")),
                (7, 3, mapped("keyword")),
            ]
        );
    }

    #[test]
    fn split_multiple_children_three_fragments() {
        // Parent [0,15) at pattern_index=0.
        // Child A [2,5) at pattern_index=1, Child B [8,12) at pattern_index=1.
        // Expected: parent [0,2), child A [2,5), parent [5,8), child B [8,12), parent [12,15).
        let tokens = vec![
            make_token(0, 0, 15, "keyword", 0, 0),
            make_token(0, 2, 3, "variable", 0, 1),
            make_token(0, 8, 4, "string", 0, 1),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![
                (0, 2, mapped("keyword")),
                (2, 3, mapped("variable")),
                (5, 3, mapped("keyword")),
                (8, 4, mapped("string")),
                (12, 3, mapped("keyword")),
            ]
        );
    }

    #[test]
    fn split_adjacent_children_no_gap() {
        // Parent [0,10) at pattern_index=0.
        // Child A [0,5) and Child B [5,10) at pattern_index=1 — no gap.
        // Parent should produce no fragments (entirely covered by children).
        let tokens = vec![
            make_token(0, 0, 10, "keyword", 0, 0),
            make_token(0, 0, 5, "variable", 0, 1),
            make_token(0, 5, 5, "string", 0, 1),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![(0, 5, mapped("variable")), (5, 5, mapped("string")),]
        );
    }

    #[test]
    fn split_same_position_same_depth_latest_pattern_wins() {
        // Two tokens at the same position and depth.
        // Higher pattern_index wins — no split needed.
        let tokens = vec![
            make_token(0, 0, 5, "variable", 0, 0),
            make_token(0, 0, 5, "type.builtin", 0, 10),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(fragments, vec![(0, 5, mapped("type.builtin"))]);
    }

    #[test]
    fn split_same_position_different_depth_higher_wins() {
        // Two tokens at same position, different injection depth.
        // Higher injection depth wins.
        let tokens = vec![
            make_token(0, 0, 5, "string", 0, 0),
            make_token(0, 0, 5, "keyword", 1, 0),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(fragments, vec![(0, 5, mapped("keyword"))]);
    }

    #[test]
    fn split_three_level_nesting() {
        // heading [0,20) pi=0, bold [5,15) pi=1, italic [8,12) pi=2.
        // Expected: heading [0,5), bold [5,8), italic [8,12), bold [12,15), heading [15,20).
        let tokens = vec![
            make_token(0, 0, 20, "keyword", 0, 0),
            make_token(0, 5, 10, "variable", 0, 1),
            make_token(0, 8, 4, "string", 0, 2),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![
                (0, 5, mapped("keyword")),
                (5, 3, mapped("variable")),
                (8, 4, mapped("string")),
                (12, 3, mapped("variable")),
                (15, 5, mapped("keyword")),
            ]
        );
    }

    #[test]
    fn split_zero_length_fragment_filtered() {
        // Parent [0,5) at pattern_index=0, child [0,5) at pattern_index=1.
        // Parent is entirely covered → produces zero-length fragments → filtered.
        let tokens = vec![
            make_token(0, 0, 5, "keyword", 0, 0),
            make_token(0, 0, 5, "variable", 0, 1),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(fragments, vec![(0, 5, mapped("variable"))]);
    }

    #[test]
    fn split_partial_overlap_without_containment() {
        // Token A [0,10) at pattern_index=0, Token B [5,15) at pattern_index=1.
        // Expected: A [0,5), B [5,15).
        let tokens = vec![
            make_token(0, 0, 10, "keyword", 0, 0),
            make_token(0, 5, 10, "variable", 0, 1),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![(0, 5, mapped("keyword")), (5, 10, mapped("variable")),]
        );
    }

    #[test]
    fn split_across_multiple_lines() {
        // Line 0: parent [0,10) pi=0, child [3,7) pi=1.
        // Line 1: single token [2,5) pi=0.
        // Each line processed independently.
        let tokens = vec![
            make_token(0, 0, 10, "keyword", 0, 0),
            make_token(0, 3, 4, "variable", 0, 1),
            make_token(1, 2, 3, "string", 0, 0),
        ];
        let result = split_overlapping_tokens(tokens);
        let line0: Vec<_> = result
            .iter()
            .filter(|t| t.line == 0)
            .map(|t| (t.column, t.length, t.kind.clone()))
            .collect();
        let line1: Vec<_> = result
            .iter()
            .filter(|t| t.line == 1)
            .map(|t| (t.column, t.length, t.kind.clone()))
            .collect();
        assert_eq!(
            line0,
            vec![
                (0, 3, mapped("keyword")),
                (3, 4, mapped("variable")),
                (7, 3, mapped("keyword")),
            ]
        );
        assert_eq!(line1, vec![(2, 3, mapped("string"))]);
    }

    #[test]
    fn split_higher_pattern_index_beats_deeper_node() {
        // Simulates Rust `///` doc comments: the anonymous `"/"` node is deeper
        // in the AST (node_depth=3) than `line_comment` (node_depth=1), but
        // `@comment` appears later in the query file (pattern_index=10 > 5).
        // Neovim uses pattern_index to resolve this; node_depth should NOT override it.
        let tokens = vec![
            make_token(0, 0, 3, "operator", 0, 5), // earlier pattern
            make_token(0, 0, 3, "comment", 0, 10), // later pattern — wins
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(fragments, vec![(0, 3, mapped("comment"))]);
    }

    // ── injection region exclusion tests ──────────────────────────────

    #[test]
    fn finalize_excludes_host_token_inside_active_injection_region() {
        // Host token (depth=0) on line 3 falls inside injection region lines 2-4.
        // Should be excluded.
        let tokens = vec![
            make_token(0, 0, 5, "keyword", 0, 0), // line 0 — outside region
            make_token(3, 0, 12, "string", 0, 0), // line 3 — inside region
        ];
        let regions = vec![ActiveInjectionBounds {
            start_line: 2,
            start_col: 0,
            end_line: 4,
            end_col: 0,
        }];
        let result = finalize_tokens(tokens, &regions, &[]);
        assert!(result.is_some());
        let SemanticTokensResult::Tokens(st) = result.unwrap() else {
            panic!("Expected Tokens");
        };
        // Only line 0 token should survive
        assert_eq!(
            st.data.len(),
            1,
            "Host token inside injection should be excluded"
        );
        assert_eq!(st.data[0].delta_line, 0);
        assert_eq!(st.data[0].delta_start, 0);
        assert_eq!(st.data[0].length, 5);
    }

    #[test]
    fn finalize_preserves_injection_tokens_inside_region() {
        // depth=1 tokens (injection) should always be kept.
        let tokens = vec![
            make_token(3, 0, 5, "keyword", 1, 0), // injection token
        ];
        let regions = vec![ActiveInjectionBounds {
            start_line: 2,
            start_col: 0,
            end_line: 4,
            end_col: 0,
        }];
        let result = finalize_tokens(tokens, &regions, &[]);
        assert!(result.is_some(), "Injection tokens should always survive");
    }

    #[test]
    fn finalize_no_exclusion_when_no_active_regions() {
        // No active regions → all host tokens survive.
        let tokens = vec![make_token(3, 0, 12, "string", 0, 0)];
        let result = finalize_tokens(tokens, &[], &[]);
        assert!(result.is_some());
    }

    // At same position, the sweep line picks the winner by priority (depth DESC, pattern_index DESC).
    #[rstest]
    #[case::deeper_injection_wins(
        ("string", 0, 0), ("keyword", 1, 0), "keyword"
    )]
    #[case::latest_pattern_wins(
        ("variable", 0, 0), ("type.builtin", 0, 10), "type.builtin"
    )]
    #[case::latest_pattern_wins_reversed_insertion(
        ("type.builtin", 0, 10), ("variable", 0, 0), "type.builtin"
    )]
    #[case::depth_beats_pattern_index(
        ("variable", 0, 99), ("keyword", 1, 0), "keyword"
    )]
    fn finalize_tokens_sweep_priority(
        #[case] token_a: (&str, usize, usize),
        #[case] token_b: (&str, usize, usize),
        #[case] expected_winner: &str,
    ) {
        let tokens = vec![
            make_token(0, 0, 5, token_a.0, token_a.1, token_a.2),
            make_token(0, 0, 5, token_b.0, token_b.1, token_b.2),
        ];
        let result = finalize_tokens(tokens, &[], &[]);

        let SemanticTokensResult::Tokens(semantic_tokens) = result.expect("should produce tokens")
        else {
            panic!("Expected Tokens variant");
        };
        assert_eq!(semantic_tokens.data.len(), 1);
        let (expected_type, _) = map_capture_to_token_type_and_modifiers(expected_winner)
            .expect("expected_winner should be a known capture");
        assert_eq!(semantic_tokens.data[0].token_type, expected_type);
    }

    // ── split_multiline_tokens tests ─────────────────────────────────

    /// Helper to extract (line, column, length) tuples from split_multiline_tokens output.
    fn extract_split(tokens: Vec<RawToken>, lines: &[&str]) -> Vec<(usize, usize, usize)> {
        split_multiline_tokens(tokens, lines)
            .into_iter()
            .map(|t| (t.line, t.column, t.length))
            .collect()
    }

    #[test]
    fn split_multiline_single_line_passthrough() {
        // Token fits within line → kept as-is.
        let lines = &["hello world"];
        let tokens = vec![make_token(0, 0, 5, "keyword", 0, 0)];
        let result = extract_split(tokens, lines);
        assert_eq!(result, vec![(0, 0, 5)]);
    }

    #[test]
    fn split_multiline_two_line_token() {
        // Line 0: "abcdef" (width 6), Line 1: "ghij" (width 4)
        // Token at (line=0, col=3, length=8): occupies col 3..6 on line 0 (len=3),
        // then +1 for newline (remaining = 8-3-1=4), then col 0..4 on line 1 (len=4).
        let lines = &["abcdef", "ghij"];
        let tokens = vec![make_token(0, 3, 8, "string", 0, 0)];
        let result = extract_split(tokens, lines);
        assert_eq!(result, vec![(0, 3, 3), (1, 0, 4)]);
    }

    #[test]
    fn split_multiline_three_lines_with_empty_middle() {
        // Line 0: "abc" (width 3), Line 1: "" (width 0), Line 2: "de" (width 2)
        // Total length encoding: line0_content(3) + newline(1) + line1_content(0) + newline(1) + line2_content(2) = 7
        // But we want length=6 to test partial coverage of last line:
        // line0: 3, newline: 1, line1: 0, newline: 1, line2: 1 → total = 6
        let lines = &["abc", "", "de"];
        let tokens = vec![make_token(0, 0, 6, "string", 0, 0)];
        let result = extract_split(tokens, lines);
        // line 0: min(6, 3-0)=3, remaining=6-3-1=2
        // line 1: min(2, 0-0)=0, skipped, remaining=2-0-1=1
        // line 2: min(1, 2-0)=1, remaining=1-1-1=0 (saturating)
        assert_eq!(result, vec![(0, 0, 3), (2, 0, 1)]);
    }

    #[test]
    fn split_multiline_unicode_content() {
        // CJK characters: 1 UTF-16 code unit each, but 3 bytes in UTF-8.
        // Line 0: "あいう" (UTF-16 width = 3), Line 1: "えお" (UTF-16 width = 2)
        // Token at (line=0, col=1, length=5): line 0 len=min(5,3-1)=2, remaining=5-2-1=2,
        // line 1 len=min(2,2-0)=2, remaining=2-2-1=0 (saturating)
        let lines = &["あいう", "えお"];
        let tokens = vec![make_token(0, 1, 5, "string", 0, 0)];
        let result = extract_split(tokens, lines);
        assert_eq!(result, vec![(0, 1, 2), (1, 0, 2)]);
    }

    #[test]
    fn split_multiline_token_at_eof() {
        // Token extends beyond available lines → splits what it can,
        // remaining is discarded when current_line >= lines.len().
        let lines = &["abc"];
        // Token claims to span 2 lines but only 1 line exists
        let tokens = vec![make_token(0, 0, 5, "string", 0, 0)];
        let result = extract_split(tokens, lines);
        // line 0: min(5, 3-0)=3, remaining=5-3-1=1, then current_line=1 >= lines.len()=1 → stop
        assert_eq!(result, vec![(0, 0, 3)]);
    }

    #[test]
    fn split_multiline_no_lines_passthrough() {
        // When lines is empty, tokens pass through unchanged (no line info to judge).
        let tokens = vec![make_token(0, 0, 10, "string", 0, 0)];
        let result = extract_split(tokens, &[]);
        assert_eq!(result, vec![(0, 0, 10)]);
    }

    #[test]
    fn split_priority_overrides_pattern_index() {
        // Token A: "markup.raw.block" at (0,0,10) with depth=0, pattern_index=10, priority=90
        // Token B: "keyword" at (0,0,10) with depth=0, pattern_index=5, priority=100
        // priority 100 > 90 should win, despite B having lower pattern_index
        let tokens = vec![
            make_token_with_priority(0, 0, 10, "markup.raw.block", 0, 10, 90),
            make_token_with_priority(0, 0, 10, "keyword", 0, 5, 100),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![(0, 10, mapped("keyword"))],
            "priority 100 should beat priority 90, regardless of pattern_index"
        );
    }

    #[test]
    fn split_winner_reverts_to_lower_priority_token_after_higher_one_expires() {
        // Long low-priority token [0,20) pi=0 spans the whole line.
        // Short high-priority token [5,10) pi=1 wins only inside its own span;
        // the sweep must revert to the low-priority token once the high one
        // expires, i.e. the heap can't just remember "last winner" — it needs
        // to expose the next-highest active token as older ones expire.
        let tokens = vec![
            make_token_with_priority(0, 0, 20, "keyword", 0, 0, 50),
            make_token_with_priority(0, 5, 5, "variable", 0, 1, 100),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![
                (0, 5, mapped("keyword")),
                (5, 5, mapped("variable")),
                (10, 10, mapped("keyword")),
            ]
        );
    }

    #[test]
    fn split_many_overlapping_tokens_picks_correct_winner_per_interval() {
        // Five tokens with increasing priority, each nested inside the previous
        // one's span but ending at different points, so several expire mid-sweep
        // in a non-trivial order — a straightforward stress case for the heap's
        // active-set tracking beyond simple two/three-token nesting.
        let tokens = vec![
            make_token_with_priority(0, 0, 20, "keyword", 0, 0, 10),
            make_token_with_priority(0, 2, 16, "variable", 0, 1, 20),
            make_token_with_priority(0, 4, 8, "string", 0, 2, 30),
            make_token_with_priority(0, 6, 10, "comment", 0, 3, 40),
            make_token_with_priority(0, 8, 2, "operator", 0, 4, 50),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![
                (0, 2, mapped("keyword")),
                (2, 2, mapped("variable")),
                (4, 2, mapped("string")),
                (6, 2, mapped("comment")),
                (8, 2, mapped("operator")),
                (10, 6, mapped("comment")),
                (16, 2, mapped("variable")),
                (18, 2, mapped("keyword")),
            ]
        );
    }

    #[test]
    fn split_identical_priority_tuple_later_token_wins_tie() {
        // Parent [0,10) and child [3,7) share an IDENTICAL token_priority tuple
        // (priority, depth, node_byte_len, pattern_index all equal) — this is
        // the one case the heap's HeapEntry::Ord needs its line_index tie-break
        // for, since BinaryHeap has no other way to prefer one over the other.
        // The child appears later in the column-sorted line_tokens slice, so it
        // must win the overlap, reproducing Iterator::max_by_key's documented
        // "last element wins on ties" semantics that the old rescan relied on.
        let tokens = vec![
            make_token_full(0, 0, 10, mapped("keyword"), 0, 5, 100, 3),
            make_token_full(0, 3, 4, mapped("variable"), 0, 5, 100, 3),
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![
                (0, 3, mapped("keyword")),
                (3, 4, mapped("variable")),
                (7, 3, mapped("keyword")),
            ]
        );
    }

    // ── region_intervals_on_line tests ─────────────────────────────

    #[test]
    fn region_intervals_no_overlap_returns_empty() {
        // Token on line 5, region on lines 0-2 → no overlap
        let regions = vec![ActiveInjectionBounds {
            start_line: 0,
            start_col: 0,
            end_line: 2,
            end_col: 10,
        }];
        let result = region_intervals_on_line(5, 80, &regions);
        assert!(result.is_empty());
    }

    #[test]
    fn region_intervals_single_line_region() {
        // Region entirely on line 3: cols 5..15
        let regions = vec![ActiveInjectionBounds {
            start_line: 3,
            start_col: 5,
            end_line: 3,
            end_col: 15,
        }];
        let result = region_intervals_on_line(3, 80, &regions);
        assert_eq!(result, vec![(5, 15)]);
    }

    #[test]
    fn region_intervals_multiline_start_line() {
        // Region on lines 3..5, querying line 3 → start_col..line_width
        let regions = vec![ActiveInjectionBounds {
            start_line: 3,
            start_col: 10,
            end_line: 5,
            end_col: 20,
        }];
        let result = region_intervals_on_line(3, 80, &regions);
        assert_eq!(result, vec![(10, 80)]);
    }

    #[test]
    fn region_intervals_multiline_middle_line() {
        // Region on lines 3..5, querying line 4 → 0..line_width
        let regions = vec![ActiveInjectionBounds {
            start_line: 3,
            start_col: 10,
            end_line: 5,
            end_col: 20,
        }];
        let result = region_intervals_on_line(4, 80, &regions);
        assert_eq!(result, vec![(0, 80)]);
    }

    #[test]
    fn region_intervals_multiline_end_line() {
        // Region on lines 3..5, querying line 5 → 0..end_col
        let regions = vec![ActiveInjectionBounds {
            start_line: 3,
            start_col: 10,
            end_line: 5,
            end_col: 20,
        }];
        let result = region_intervals_on_line(5, 80, &regions);
        assert_eq!(result, vec![(0, 20)]);
    }

    #[test]
    fn region_intervals_multiple_regions_sorted() {
        // Two regions on line 1: cols 5..10 and cols 2..4 → sorted by start
        let regions = vec![
            ActiveInjectionBounds {
                start_line: 1,
                start_col: 5,
                end_line: 1,
                end_col: 10,
            },
            ActiveInjectionBounds {
                start_line: 1,
                start_col: 2,
                end_line: 1,
                end_col: 4,
            },
        ];
        let result = region_intervals_on_line(1, 80, &regions);
        assert_eq!(result, vec![(2, 4), (5, 10)]);
    }

    // ── split_host_token_around_regions tests ────────────────────

    #[test]
    fn split_around_no_overlap_token_survives() {
        // Token at cols 0..5, region at cols 10..20 → no overlap on token range
        let token = make_token(1, 0, 5, "string", 0, 0);
        let regions = vec![ActiveInjectionBounds {
            start_line: 1,
            start_col: 10,
            end_line: 1,
            end_col: 20,
        }];
        let intervals = region_intervals_on_line(1, 80, &regions);
        let frags = split_host_token_around_regions(&token, &intervals);
        assert_eq!(frags.len(), 1);
        assert_eq!((frags[0].column, frags[0].length), (0, 5));
    }

    #[test]
    fn split_around_partial_overlap_prefix_survives() {
        // Token at cols 0..15, region at cols 5..15 → prefix [0,5) survives
        let token = make_token(1, 0, 15, "string", 0, 0);
        let regions = vec![ActiveInjectionBounds {
            start_line: 1,
            start_col: 5,
            end_line: 1,
            end_col: 15,
        }];
        let intervals = region_intervals_on_line(1, 80, &regions);
        let frags = split_host_token_around_regions(&token, &intervals);
        assert_eq!(frags.len(), 1);
        assert_eq!((frags[0].column, frags[0].length), (0, 5));
    }

    #[test]
    fn split_around_partial_overlap_suffix_survives() {
        // Token at cols 5..20, region at cols 5..15 → suffix [15,20) survives
        let token = make_token(1, 5, 15, "string", 0, 0);
        let regions = vec![ActiveInjectionBounds {
            start_line: 1,
            start_col: 5,
            end_line: 1,
            end_col: 15,
        }];
        let intervals = region_intervals_on_line(1, 80, &regions);
        let frags = split_host_token_around_regions(&token, &intervals);
        assert_eq!(frags.len(), 1);
        assert_eq!((frags[0].column, frags[0].length), (15, 5));
    }

    #[test]
    fn split_around_region_in_middle_two_fragments() {
        // Token at cols 0..20, region at cols 5..15 → [0,5) and [15,20)
        let token = make_token(1, 0, 20, "string", 0, 0);
        let regions = vec![ActiveInjectionBounds {
            start_line: 1,
            start_col: 5,
            end_line: 1,
            end_col: 15,
        }];
        let intervals = region_intervals_on_line(1, 80, &regions);
        let frags = split_host_token_around_regions(&token, &intervals);
        assert_eq!(frags.len(), 2);
        assert_eq!((frags[0].column, frags[0].length), (0, 5));
        assert_eq!((frags[1].column, frags[1].length), (15, 5));
    }

    #[test]
    fn split_around_multiple_regions_three_fragments() {
        // Token at cols 0..30, regions at cols 5..10 and 15..20
        // → [0,5), [10,15), [20,30)
        let token = make_token(1, 0, 30, "string", 0, 0);
        let regions = vec![
            ActiveInjectionBounds {
                start_line: 1,
                start_col: 5,
                end_line: 1,
                end_col: 10,
            },
            ActiveInjectionBounds {
                start_line: 1,
                start_col: 15,
                end_line: 1,
                end_col: 20,
            },
        ];
        let intervals = region_intervals_on_line(1, 80, &regions);
        let frags = split_host_token_around_regions(&token, &intervals);
        assert_eq!(frags.len(), 3);
        assert_eq!((frags[0].column, frags[0].length), (0, 5));
        assert_eq!((frags[1].column, frags[1].length), (10, 5));
        assert_eq!((frags[2].column, frags[2].length), (20, 10));
    }

    #[test]
    fn split_around_fully_covered_returns_empty() {
        // Token at cols 5..10, region at cols 0..20 → fully covered
        let token = make_token(1, 5, 5, "string", 0, 0);
        let regions = vec![ActiveInjectionBounds {
            start_line: 1,
            start_col: 0,
            end_line: 1,
            end_col: 20,
        }];
        let intervals = region_intervals_on_line(1, 80, &regions);
        let frags = split_host_token_around_regions(&token, &intervals);
        assert!(frags.is_empty());
    }

    #[test]
    fn split_around_preserves_token_metadata() {
        // Verify fragments retain kind, depth, pattern_index, priority
        let token = make_token(1, 0, 20, "markup.raw.block", 0, 5);
        let regions = vec![ActiveInjectionBounds {
            start_line: 1,
            start_col: 5,
            end_line: 1,
            end_col: 15,
        }];
        let intervals = region_intervals_on_line(1, 80, &regions);
        let frags = split_host_token_around_regions(&token, &intervals);
        assert_eq!(frags.len(), 2);
        for frag in &frags {
            assert_eq!(frag.kind, mapped("markup.raw.block"));
            assert_eq!(frag.depth, 0);
            assert_eq!(frag.pattern_index, 5);
            assert_eq!(frag.priority, 100);
        }
    }

    #[test]
    fn region_intervals_zero_width_region_filtered_out() {
        // A zero-width region (start_col == end_col) should produce no interval
        let regions = vec![ActiveInjectionBounds {
            start_line: 1,
            start_col: 5,
            end_line: 1,
            end_col: 5,
        }];
        let result = region_intervals_on_line(1, 80, &regions);
        assert!(result.is_empty());
    }

    #[test]
    fn region_intervals_overlapping_regions_both_emitted() {
        // Two overlapping regions on the same line: (2,8) and (5,12)
        // Both are emitted sorted; the consumer's cursor handles overlap.
        let regions = vec![
            ActiveInjectionBounds {
                start_line: 1,
                start_col: 2,
                end_line: 1,
                end_col: 8,
            },
            ActiveInjectionBounds {
                start_line: 1,
                start_col: 5,
                end_line: 1,
                end_col: 12,
            },
        ];
        let result = region_intervals_on_line(1, 80, &regions);
        assert_eq!(result, vec![(2, 8), (5, 12)]);
    }

    #[test]
    fn split_around_overlapping_regions_merged_by_cursor() {
        // Token at cols 0..20, overlapping regions (2,8) and (5,12)
        // Cursor advancement merges overlaps: → [0,2) and [12,20)
        let token = make_token(1, 0, 20, "string", 0, 0);
        let regions = vec![
            ActiveInjectionBounds {
                start_line: 1,
                start_col: 2,
                end_line: 1,
                end_col: 8,
            },
            ActiveInjectionBounds {
                start_line: 1,
                start_col: 5,
                end_line: 1,
                end_col: 12,
            },
        ];
        let intervals = region_intervals_on_line(1, 80, &regions);
        let frags = split_host_token_around_regions(&token, &intervals);
        assert_eq!(frags.len(), 2);
        assert_eq!((frags[0].column, frags[0].length), (0, 2));
        assert_eq!((frags[1].column, frags[1].length), (12, 8));
    }

    #[test]
    fn split_multiline_preserves_metadata() {
        // Verify that split fragments retain depth, pattern_index, and kind.
        let lines = &["ab", "cd"];
        let tokens = vec![make_token(0, 0, 5, "string", 1, 42)];
        let result = split_multiline_tokens(tokens, lines);
        assert_eq!(result.len(), 2);
        for frag in &result {
            assert_eq!(frag.kind, mapped("string"));
            assert_eq!(frag.depth, 1);
            assert_eq!(frag.pattern_index, 42);
        }
        assert_eq!(
            (result[0].line, result[0].column, result[0].length),
            (0, 0, 2)
        );
        assert_eq!(
            (result[1].line, result[1].column, result[1].length),
            (1, 0, 2)
        );
    }

    #[test]
    fn none_splits_parent_string_and_preserves_child_number() {
        // @string (node_byte_len=40) covers [0, 20)
        // @none (node_byte_len=10) covers [5, 15) — punches a hole in @string
        // @number (node_byte_len=1) covers [6, 7) — inside the hole
        // Result: string[0,5), number[6,7), string[15,20)
        // The @none intervals [5,6) and [7,15) should be empty (no token)
        let tokens = vec![
            make_token_full(0, 0, 20, mapped("string"), 0, 25, 100, 40),
            make_token_full(0, 5, 10, TokenKind::NoneCapture, 0, 1, 100, 10),
            make_token_full(0, 6, 1, mapped("number"), 0, 20, 100, 1),
        ];
        let result = finalize_tokens(tokens, &[], &["12345678901234567890"]);
        let SemanticTokensResult::Tokens(st) = result.expect("should produce tokens") else {
            panic!("Expected Tokens variant");
        };
        let (string_type, _) = map_capture_to_token_type_and_modifiers("string").unwrap();
        let (number_type, _) = map_capture_to_token_type_and_modifiers("number").unwrap();
        let types: Vec<(u32, u32, u32)> = st
            .data
            .iter()
            .map(|t| (t.delta_start, t.length, t.token_type))
            .collect();
        // Delta encoding: all on line 0, so delta_start = col - prev_col
        // string at col 0: delta_start=0
        // number at col 6: delta_start=6-0=6
        // string at col 15: delta_start=15-6=9
        assert_eq!(
            types,
            vec![
                (0, 5, string_type), // string[0,5)
                (6, 1, number_type), // number[6,7)
                (9, 5, string_type), // string[15,20)
            ]
        );
    }

    #[test]
    fn split_transparent_token_creates_breakpoint_only() {
        // A transparent token (`TokenKind::Transparent`) creates breakpoints but
        // does not compete for winning — the best visible token wins each interval.
        //
        // Simulates: block_continuation `> ` at col 0-2 (transparent, p=100, nbl=3)
        //            fenced_code_block at col 0-10 (visible "string", p=90, nbl=50)
        //            block_quote at col 0-10 (visible "keyword", p=90, nbl=200)
        //
        // Expected: fenced_code_block wins both intervals (smaller nbl at same priority)
        //           → merged into single [0,10) "string" token
        let tokens = vec![
            make_token_full(0, 0, 2, TokenKind::Transparent, 0, 50, 100, 3), // transparent
            make_token_full(0, 0, 10, mapped("string"), 0, 47, 90, 50),      // fenced_code_block
            make_token_full(0, 0, 10, mapped("keyword"), 0, 107, 90, 200),   // block_quote
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![(0, 10, mapped("string"))],
            "Transparent tokens are breakpoint-only; best visible token wins"
        );
    }

    #[test]
    fn split_transparent_only_interval_produces_no_token() {
        // When ALL tokens covering an interval are transparent,
        // no token is emitted for that interval.
        let tokens = vec![
            make_token_full(0, 0, 5, TokenKind::Transparent, 0, 10, 100, 5), // transparent
            make_token_full(0, 5, 5, mapped("keyword"), 0, 10, 100, 5),      // visible
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![(5, 5, mapped("keyword"))],
            "Transparent-only interval [0,5) should produce no token"
        );
    }

    #[test]
    fn split_smaller_node_byte_len_wins_at_same_priority_and_depth() {
        // Two overlapping tokens at same priority (90) and depth (0), but different node_byte_len.
        // The smaller node (fenced_code_block, nbl=50) should win over the larger node
        // (block_quote, nbl=200) because it's more specific.
        let tokens = vec![
            make_token_full(0, 0, 10, mapped("keyword"), 0, 107, 90, 200), // block_quote → markup.quote (larger node)
            make_token_full(0, 0, 10, mapped("string"), 0, 47, 90, 50), // fenced_code_block → markup.raw.block (smaller node)
        ];
        let fragments = extract_fragments(tokens);
        assert_eq!(
            fragments,
            vec![(0, 10, mapped("string"))],
            "Smaller node_byte_len (more specific) should win at same priority/depth"
        );
    }

    #[test]
    fn finalize_host_token_fills_gaps_in_active_injection_region() {
        // Reproduces the heading bug: `## heading **with** decorations`
        // The host heading token covers the full line, and the injection region
        // covers everything after `## `. Only **with** gets an injection token.
        // The host token should fill gaps where injection produces nothing.
        //
        // Input:  "## heading **with** decorations"
        //          0         1         2         3
        //          0123456789012345678901234567890
        //
        // Host:   class [0, 31) depth=0
        // Inj:    keyword [11, 19) depth=1  (**with**)
        // Region: [3, 31)
        let line_text = "## heading **with** decorations";
        let lines: Vec<&str> = vec![line_text];
        let tokens = vec![
            make_token(0, 0, 31, "class", 0, 0),   // host heading (full line)
            make_token(0, 11, 8, "keyword", 1, 0), // injection emphasis (**with**)
        ];
        let regions = vec![ActiveInjectionBounds {
            start_line: 0,
            start_col: 3,
            end_line: 0,
            end_col: 31,
        }];

        let result = finalize_tokens(tokens, &regions, &lines);
        assert!(result.is_some());

        let SemanticTokensResult::Tokens(st) = result.unwrap() else {
            panic!("Expected Tokens");
        };

        let (class_type, _) = map_capture_to_token_type_and_modifiers("class").unwrap();
        let (keyword_type, _) = map_capture_to_token_type_and_modifiers("keyword").unwrap();

        let positions: Vec<(u32, u32, u32)> = st
            .data
            .iter()
            .map(|t| (t.delta_start, t.length, t.token_type))
            .collect();

        // Expected: class[0,11) + keyword[11,19) + class[19,31)
        assert_eq!(
            positions,
            vec![
                (0, 11, class_type),   // class [0, 11)  "## heading "
                (11, 8, keyword_type), // keyword [11, 19)  "**with**"  delta=11
                (8, 12, class_type),   // class [19, 31)  " decorations" delta=19-11=8
            ],
            "Host heading should fill gaps in injection region"
        );
    }

    #[test]
    fn finalize_preserves_host_token_when_injection_region_inactive() {
        // Heading without inline decorations: `## plain heading`
        // The markdown_inline injection region exists but produces no tokens
        // (plain text has no captures), so it's INACTIVE. Host token survives
        // because inactive regions don't trigger exclusion at all.
        let line_text = "## plain heading";
        let lines: Vec<&str> = vec![line_text];
        let tokens = vec![
            make_token(0, 0, 16, "class", 0, 0), // host heading (full line)
        ];
        // No active injection regions (markdown_inline produced nothing)
        let regions: Vec<ActiveInjectionBounds> = vec![];

        let result = finalize_tokens(tokens, &regions, &lines);
        assert!(result.is_some());

        let SemanticTokensResult::Tokens(st) = result.unwrap() else {
            panic!("Expected Tokens");
        };

        let (class_type, _) = map_capture_to_token_type_and_modifiers("class").unwrap();
        assert_eq!(st.data.len(), 1, "Single heading token should survive");
        assert_eq!(st.data[0].delta_line, 0);
        assert_eq!(st.data[0].delta_start, 0);
        assert_eq!(st.data[0].length, 16);
        assert_eq!(st.data[0].token_type, class_type);
    }

    #[test]
    fn finalize_splits_host_token_for_multiline_region_partial_overlap() {
        // Host token (depth=0) on line 0 partially overlaps a multiline
        // injection region starting at (line 0, col 3). The prefix [0,3)
        // survives; the content [3,10) inside the region is removed.
        //
        // This exercises the multiline split path: when the overlapping
        // region is multiline, the host token is split (not kept whole).
        let line_text = ">> foo bar";
        let lines: Vec<&str> = vec![line_text, ">> baz", ">> end"];
        let tokens = vec![
            make_token(0, 0, 10, "string", 0, 0), // host container token
            make_token(0, 3, 3, "keyword", 1, 0), // injection token
        ];
        let regions = vec![ActiveInjectionBounds {
            start_line: 0,
            start_col: 3,
            end_line: 2,
            end_col: 6,
        }];

        let result = finalize_tokens(tokens, &regions, &lines);
        assert!(result.is_some());

        let SemanticTokensResult::Tokens(st) = result.unwrap() else {
            panic!("Expected Tokens");
        };

        let (string_type, _) = map_capture_to_token_type_and_modifiers("string").unwrap();
        let (keyword_type, _) = map_capture_to_token_type_and_modifiers("keyword").unwrap();

        let positions: Vec<(u32, u32, u32, u32)> = st
            .data
            .iter()
            .map(|t| (t.delta_line, t.delta_start, t.length, t.token_type))
            .collect();

        // Only prefix survives from host; injection keyword kept
        assert_eq!(
            positions,
            vec![
                (0, 0, 3, string_type),  // string [0,3)  ">> "
                (0, 3, 3, keyword_type), // keyword [3,6) "foo"
            ],
            "Host token should be split for multiline region, keeping only prefix"
        );
    }

    #[test]
    fn finalize_preserves_host_token_exactly_matching_active_injection_region() {
        // Reproduces the fish comment bug: a host `comment` token (depth=0)
        // exactly matches an active injection region because `(comment) @comment`
        // and `(comment) @injection.content` capture the same node.
        //
        // The comment grammar produces `number` tokens for `#123` but leaves
        // the rest of the comment uncovered. The sweep-line should split the
        // host comment around the injection numbers.
        //
        // Input:  "# comment with #123 text"
        //          0         1         2
        //          0123456789012345678901234
        //
        // Host:   comment [0, 24) depth=0
        // Inj:    number  [15, 19) depth=1  (#123)
        let line_text = "# comment with #123 text";
        let lines: Vec<&str> = vec![line_text];
        let tokens = vec![
            make_token(0, 0, 24, "comment", 0, 0), // host comment (full line)
            make_token(0, 15, 4, "number", 1, 0),  // injection number (#123)
        ];
        // The injection region exactly matches the host comment token
        let regions = vec![ActiveInjectionBounds {
            start_line: 0,
            start_col: 0,
            end_line: 0,
            end_col: 24,
        }];

        let result = finalize_tokens(tokens, &regions, &lines);
        assert!(result.is_some(), "Should produce tokens");

        let SemanticTokensResult::Tokens(st) = result.unwrap() else {
            panic!("Expected Tokens");
        };

        // Expect 3 tokens: comment[0,15) + number[15,19) + comment[19,24)
        let positions: Vec<(u32, u32, u32)> = st
            .data
            .iter()
            .map(|t| (t.delta_start, t.length, t.token_type))
            .collect();
        let (comment_type, _) = map_capture_to_token_type_and_modifiers("comment").unwrap();
        let (number_type, _) = map_capture_to_token_type_and_modifiers("number").unwrap();

        // delta_start is relative to previous token on the same line
        assert_eq!(
            positions,
            vec![
                (0, 15, comment_type), // comment [0, 15)
                (15, 4, number_type),  // number  [15, 19)  delta=15-0=15
                (4, 5, comment_type),  // comment [19, 24)  delta=19-15=4
            ],
            "Host comment should be split around injection number by sweep-line"
        );
    }

    #[test]
    fn finalize_preserves_multiline_host_token_exactly_matching_active_injection_region() {
        let lines: Vec<&str> = vec!["/**", " * ERROR text", " */"];
        let tokens = vec![
            // Multiline lengths include one UTF-16 unit for each newline.
            make_token(0, 0, 21, "comment.documentation", 0, 0),
            make_token(1, 3, 5, "keyword", 1, 0),
        ];
        let regions = vec![ActiveInjectionBounds {
            start_line: 0,
            start_col: 0,
            end_line: 2,
            end_col: 3,
        }];

        let SemanticTokensResult::Tokens(st) =
            finalize_tokens(tokens, &regions, &lines).expect("should produce tokens")
        else {
            panic!("Expected Tokens");
        };
        let (comment_type, comment_modifiers) =
            map_capture_to_token_type_and_modifiers("comment.documentation").unwrap();
        let (keyword_type, keyword_modifiers) =
            map_capture_to_token_type_and_modifiers("keyword").unwrap();

        let positions: Vec<(u32, u32, u32, u32, u32)> = st
            .data
            .iter()
            .map(|t| {
                (
                    t.delta_line,
                    t.delta_start,
                    t.length,
                    t.token_type,
                    t.token_modifiers_bitset,
                )
            })
            .collect();
        assert_eq!(
            positions,
            vec![
                (0, 0, 3, comment_type, comment_modifiers),
                (1, 0, 3, comment_type, comment_modifiers),
                (0, 3, 5, keyword_type, keyword_modifiers),
                (0, 5, 5, comment_type, comment_modifiers),
                (1, 0, 3, comment_type, comment_modifiers),
            ],
        );
    }

    #[test]
    fn finalize_preserves_exact_multiline_host_ending_after_trailing_newline() {
        // `str::lines()` omits the virtual empty line after the final newline.
        let lines: Vec<&str> = "a\nb\n".lines().collect();
        let tokens = vec![
            make_token(0, 0, 4, "comment.documentation", 0, 0),
            make_token(0, 0, 1, "keyword", 1, 0),
        ];
        let regions = vec![ActiveInjectionBounds {
            start_line: 0,
            start_col: 0,
            end_line: 2,
            end_col: 0,
        }];

        let SemanticTokensResult::Tokens(st) =
            finalize_tokens(tokens, &regions, &lines).expect("should produce tokens")
        else {
            panic!("Expected Tokens");
        };
        let (comment_type, _) =
            map_capture_to_token_type_and_modifiers("comment.documentation").unwrap();

        assert!(
            st.data
                .iter()
                .any(|token| token.delta_line == 1 && token.token_type == comment_type),
            "the exact host must remain on the second line: {:?}",
            st.data
        );
    }

    #[test]
    fn multiline_exact_host_is_still_filtered_by_other_overlapping_region() {
        let lines = vec!["abcdef", "ghijkl", "mnop"];
        let tokens = vec![
            make_token(0, 0, 18, "comment.documentation", 0, 0),
            make_token(0, 0, 1, "keyword", 1, 0),
        ];
        let regions = vec![
            // The host is exempt from this exact region only.
            ActiveInjectionBounds {
                start_line: 0,
                start_col: 0,
                end_line: 2,
                end_col: 4,
            },
            // This overlapping multiline container must still punch a hole.
            ActiveInjectionBounds {
                start_line: 1,
                start_col: 2,
                end_line: 2,
                end_col: 2,
            },
        ];

        let SemanticTokensResult::Tokens(st) =
            finalize_tokens(tokens, &regions, &lines).expect("should produce tokens")
        else {
            panic!("Expected Tokens");
        };
        let (comment_type, _) =
            map_capture_to_token_type_and_modifiers("comment.documentation").unwrap();
        let (keyword_type, _) = map_capture_to_token_type_and_modifiers("keyword").unwrap();
        let positions: Vec<_> = st
            .data
            .iter()
            .map(|token| {
                (
                    token.delta_line,
                    token.delta_start,
                    token.length,
                    token.token_type,
                )
            })
            .collect();

        assert_eq!(
            positions,
            vec![
                (0, 0, 1, keyword_type),
                (0, 1, 5, comment_type),
                (1, 0, 2, comment_type),
                (1, 2, 2, comment_type),
            ]
        );
    }
}
