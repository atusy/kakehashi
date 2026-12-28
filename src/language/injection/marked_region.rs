//! Injection regions written out as text, for tests.

use super::content::{compute_region_layout, extract_clean_content};
use super::discovery::{CacheableInjectionRegion, ResolvedInjection};
use crate::text::lsp_lines;

/// The region between the `«»` of `marked`, without the parts between `‹›`,
/// as discovery makes it of a node whose children those parts are, and the host
/// without the marks.
pub(crate) fn marked_region(marked: &str) -> (String, ResolvedInjection) {
    let mut host = String::with_capacity(marked.len());
    let (mut start, mut end) = (None, None);
    let mut ranges = Vec::new();
    let mut included_from = 0;
    let mut has_left_out = false;
    for c in marked.chars() {
        match c {
            '«' => {
                start = Some(host.len());
                included_from = host.len();
            }
            '‹' | '»' => {
                if included_from < host.len() {
                    ranges.push(included_from..host.len());
                }
                has_left_out |= c == '‹';
                if c == '»' {
                    end = Some(host.len());
                }
            }
            '›' => included_from = host.len(),
            c => host.push(c),
        }
    }
    let start = start.expect("marks the region's start");
    let end = end.expect("marks the region's end");
    let point = tree_sitter::Point::new(0, 0);
    let included: Vec<_> = ranges
        .into_iter()
        .map(|range| tree_sitter::Range {
            start_byte: range.start - start,
            end_byte: range.end - start,
            start_point: point,
            end_point: point,
        })
        .collect();
    let included = has_left_out.then_some(included.as_slice());
    let lines_ahead = lsp_lines(&host[..start]).collect::<Vec<_>>();
    let start_column = lines_ahead
        .last()
        .expect("never empty")
        .0
        .encode_utf16()
        .count() as u32;
    let first_line = lines_ahead.len() as u32 - 1;
    let virtual_content = extract_clean_content(&host, start..end, included);
    let layout = compute_region_layout(&host, start..end, start_column, included);
    let region = ResolvedInjection {
        region: CacheableInjectionRegion {
            language: "test".to_string(),
            byte_range: start..end,
            line_range: first_line..first_line + 1,
            start_column,
            region_id: "region".to_string(),
            content_hash: 0,
        },
        injection_language: "test".to_string(),
        virtual_content,
        line_column_offsets: layout.line_column_offsets,
        left_out: layout.left_out,
        contiguous: !layout.skips_lines,
        skips_lines: layout.skips_lines,
    };
    (host, region)
}
