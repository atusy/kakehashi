//! One edit that replaces the whole text of an injection region.
//!
//! The concatenated formatting pipeline answers with such an edit
//! (concatenated-formatting-pipeline Decision point 4). It is not placed like
//! an edit of a server's own (`place_text_edits_in_region`): every line of the
//! result is known here, so a line that stays in its place keeps the prefix it
//! has, whether or not the region's lines share one.

use tower_lsp_server::ls_types::{Position, Range, TextEdit};

use super::line_prefixes::{RegionLines, is_blank};
use super::workspace_edit::RegionEditRefusal;
use crate::language::injection::{Beside, ResolvedInjection};
use crate::text::{edge_layout::restore_edge_layout, lsp_lines};

/// The edit of `host_text` that gives `region` the text `formatted`, with the
/// region's edge layout kept and every line behind its host prefix. `None`
/// when that leaves the region as it is.
///
/// Refused when host text left out of the region would be overwritten or get
/// another neighbour ([`keeps_left_out_text`]), when a line needs a prefix that
/// the region's lines do not show, or when the host's text behind the region
/// would move up onto a line of it.
pub(crate) fn region_replacement(
    host_text: &str,
    region: &ResolvedInjection,
    formatted: &str,
) -> Result<Option<TextEdit>, RegionEditRefusal> {
    let original = region.virtual_content.as_str();
    let lines = RegionLines::read(
        host_text,
        region.region.byte_range.clone(),
        original,
        &region.line_column_offsets,
    );
    let opens_mid_line = lines
        .as_ref()
        .is_none_or(RegionLines::open_after_a_delimiter);
    let text = restore_edge_layout(original, formatted, opens_mid_line);
    // The formatters may have changed only what the restore just put back:
    // nothing to refuse, whatever the region's lines are.
    if text == original {
        return Ok(None);
    }
    if !keeps_left_out_text(region, &text) {
        return Err(RegionEditRefusal::TouchesLeftOutText);
    }
    lines
        .and_then(|lines| replace_lines(&lines, region.region.line_range.start, &text))
        .map(Some)
        .ok_or(RegionEditRefusal::BreaksLinePrefixes)
}

/// Whether `text`, in the place of all of `region`, spares the host text left
/// out of it: none of it inside a line or ahead of the first one, which the
/// range would take in; what is behind the last line still beside the same kind
/// of character; and a later line that opens with it unchanged and in its
/// place, for nothing tells whether another one there is what became of it. A
/// region that is emptied has nothing left to be kept apart from.
fn keeps_left_out_text(region: &ResolvedInjection, text: &str) -> bool {
    let old_lines: Vec<_> = lsp_lines(&region.virtual_content).collect();
    let new_lines: Vec<_> = lsp_lines(text).collect();
    let same_count = new_lines.len() == old_lines.len();
    region.left_out.iter().all(|left_out| {
        if left_out.width == 0 {
            return text.is_empty() || Beside::is_kept(left_out.ahead, text.chars().next_back());
        }
        let line = left_out.line as usize;
        let opens_a_later_line = left_out.character == 0 && line > 0;
        opens_a_later_line && same_count && new_lines.get(line) == old_lines.get(line)
    })
}

/// The edit that puts `text` in the place of all of `region`, whose first line
/// is `first_line` of the host.
///
/// - **When the number of lines stays the same**, each line keeps the prefix
///   of the one it replaces. But a blank line's prefix may be a shorter one,
///   where prefixes are left out of every line. Unless it begins with the one
///   all lines of text have, text that lands there, whitespace included, takes
///   that of an added line. Where that is not known, the blank line's own will
///   do if only whitespace landed there.
/// - **Otherwise** nothing tells which lines are the old ones, and every line
///   takes the prefix of an added line ([`RegionLines::added_line_prefix`]).
/// - **An empty line** takes its prefix without trailing whitespace, but for
///   the last one: the host's text goes on behind it.
/// - **The first line** has its prefix in the host already, ahead of the
///   range, however many lines follow. The range is drawn out over it where the
///   line needs another one.
///
/// `None` when a line needs the prefix of an added line and there is none, when
/// lines are removed that have the host's own text ahead of them, or when the
/// host's line behind the region, such as a closing fence, would move
/// up onto a line of text.
fn replace_lines(region: &RegionLines<'_>, first_line: u32, text: &str) -> Option<TextEdit> {
    let (first, last) = (region.lines.first()?, region.lines.last()?);
    let new_lines: Vec<_> = lsp_lines(text).collect();
    // An emptied region takes its first prefix along, so the host's line moves
    // to where that began. That needs prefixes that were left out of every
    // line: what only the first one has may be a comment leader that takes in
    // whatever follows it, or the `>` of a tag. The host's line can begin with
    // indentation that is in the region.
    let can_be_emptied = last.text.is_empty()
        && region.open_behind_a_prefix()
        && (region.has_line_prefixes || first.prefix.is_empty());
    let stays_behind_a_break =
        new_lines.len() > 1 && new_lines.last().is_some_and(|(line, _)| *line == last.text);
    if region.lines.len() > 1
        && last.is_blank()
        && !stays_behind_a_break
        && !(text.is_empty() && can_be_emptied)
    {
        return None;
    }
    let same_count = new_lines.len() == region.lines.len();
    // Removing a line would take the host's own text ahead of it along.
    if !same_count && region.has_line_prefixes && !region.has_container_prefixes() {
        return None;
    }
    let added = region.added_line_prefix();
    let shared = region.shared_prefix();
    let prefix_of = |index: usize, line: &str| {
        if index + 1 == new_lines.len() && is_blank(line) && line == last.text {
            // Not an added line, but where the region ends: at the start of
            // the host's next line, or behind its indentation.
            return Some(last.prefix);
        }
        let replaced = region.lines.get(index).filter(|_| same_count || index == 0);
        let prefix = replaced
            .filter(|old| {
                !region.has_line_prefixes
                    || !old.is_blank()
                    || line.is_empty()
                    || line == old.text
                    || shared.is_some_and(|prefix| old.prefix.starts_with(prefix))
            })
            .map(|old| old.prefix)
            .or(added)
            .or_else(|| replaced.filter(|_| is_blank(line)).map(|old| old.prefix))?;
        // Behind the last line comes whatever the host has there.
        Some(if line.is_empty() && index + 1 < new_lines.len() {
            prefix.trim_end()
        } else {
            prefix
        })
    };

    let mut new_text = String::with_capacity(text.len());
    let mut start = utf16_len(first.prefix);
    if region.open_behind_a_prefix() {
        let prefix = prefix_of(0, new_lines[0].0)?;
        if prefix != first.prefix {
            start = 0;
            new_text.push_str(prefix);
        }
    }
    for (index, (line, line_break)) in new_lines.iter().enumerate() {
        if index > 0 {
            new_text.push_str(prefix_of(index, line)?);
        }
        new_text.push_str(line);
        new_text.push_str(line_break);
    }
    let last_line = first_line.checked_add(u32::try_from(region.lines.len() - 1).ok()?)?;
    Some(TextEdit {
        range: Range {
            start: Position {
                line: first_line,
                character: start,
            },
            end: Position {
                line: last_line,
                character: utf16_len(last.prefix) + utf16_len(last.text),
            },
        },
        new_text,
    })
}

fn utf16_len(text: &str) -> u32 {
    text.encode_utf16().count() as u32
}

#[cfg(test)]
mod tests {
    use super::super::nested_fence::resolve;
    use super::*;
    use crate::language::injection::CacheableInjectionRegion;
    use crate::language::injection::marked_region::marked_region as marked_host;
    use crate::text::edit::apply_text_edits;
    use rstest::rstest;

    /// `host` with the text of `region` replaced, or `None` when refused.
    fn replaced(host: &str, region: &ResolvedInjection, formatted: &str) -> Option<String> {
        let edit = region_replacement(host, region, formatted).ok()?;
        Some(apply_text_edits(host, edit.as_slice()))
    }

    /// The same for the Markdown fence in `host`.
    fn fence_after(host: &str, formatted: &str) -> Option<String> {
        replaced(host, &resolve(host).expect("the fence resolves"), formatted)
    }

    /// The region between the `«»` of `marked`, whose text is `virtual_content`
    /// and whose lines start at `columns`, and the host without the marks.
    fn marked_region(
        marked: &str,
        virtual_content: &str,
        columns: &[u32],
    ) -> (String, ResolvedInjection) {
        let start = marked.find('«').expect("marks the region's start");
        let host = marked.replace(['«', '»'], "");
        let end = marked.find('»').expect("marks the region's end") - '«'.len_utf8();
        let first_line = lsp_lines(&host[..start]).count() as u32 - 1;
        let region = ResolvedInjection {
            region: CacheableInjectionRegion {
                language: "json".to_string(),
                byte_range: start..end,
                line_range: first_line..first_line + 1,
                start_column: columns[0],
                region_id: "region".to_string(),
                content_hash: 0,
            },
            injection_language: "json".to_string(),
            virtual_content: virtual_content.to_string(),
            line_column_offsets: columns.to_vec(),
            left_out: Vec::new(),
            contiguous: true,
            skips_lines: false,
        };
        (host, region)
    }

    /// The same for a region nothing is left out of.
    fn plain_after(marked: &str, formatted: &str) -> Option<String> {
        let (ahead, rest) = marked.split_once('«').expect("marks the region's start");
        let (text, _) = rest.split_once('»').expect("marks the region's end");
        let column = utf16_len(lsp_lines(ahead).last().expect("never empty").0);
        let (host, region) = marked_region(marked, text, &[column]);
        replaced(&host, &region, formatted)
    }

    #[rstest]
    #[case::top_level("```lua\na\nb\n```\n", "a\n\nx\n", "```lua\na\n\nx\n```\n")]
    #[case::top_level_leading_blank("```lua\n\na\n```\n", "a\n", "```lua\na\n```\n")]
    #[case::quote(
        "> ```lua\n> a\n> ```\n",
        "a\n\n  x\n",
        "> ```lua\n> a\n>\n>   x\n> ```\n"
    )]
    #[case::list(
        "- ```lua\n  a\n  b\n  ```\n",
        "a\n\nx\nb\n",
        "- ```lua\n  a\n\n  x\n  b\n  ```\n"
    )]
    #[case::fewer_lines("> ```lua\n> a\n> b\n> ```\n", "ab\n", "> ```lua\n> ab\n> ```\n")]
    #[case::crlf(
        "> ```lua\r\n> a\r\n> ```\r\n",
        "a\r\nx\r\n",
        "> ```lua\r\n> a\r\n> x\r\n> ```\r\n"
    )]
    // Every line is written anew, so no line break added here can join the CR.
    #[case::lone_cr(
        "> ```lua\n> a\r> b\n> ```\n",
        "a\rx\nb\n",
        "> ```lua\n> a\r> x\n> b\n> ```\n"
    )]
    // The block is written right behind its marker, and so are added lines.
    #[case::bare_marker(">```lua\n>a\n>```\n", "a\nx\n", ">```lua\n>a\n>x\n>```\n")]
    fn an_added_line_takes_the_prefix_of_the_lines_of_text(
        #[case] host: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(fence_after(host, formatted).as_deref(), Some(expected));
    }

    /// A list item leaves a blank line without its indentation, and a
    /// blockquote writes `>` for `> `: neither is the prefix of an added line.
    #[rstest]
    #[case::list(
        "- ```lua\n  a\n\n  b\n  ```\n",
        "a\n\n\nb\n",
        "- ```lua\n  a\n\n\n  b\n  ```\n"
    )]
    #[case::half_indented(
        "- ```lua\n  a\n \n  ```\n",
        "a\n  x\n\nb\n",
        "- ```lua\n  a\n    x\n\n  b\n  ```\n"
    )]
    #[case::quote(
        "> ```lua\n> a\n>\n> ```\n",
        "a\n  x\n}\n\n",
        "> ```lua\n> a\n>   x\n> }\n>\n> ```\n"
    )]
    fn a_blank_line_says_nothing_about_the_prefix(
        #[case] host: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(fence_after(host, formatted).as_deref(), Some(expected));
    }

    #[rstest]
    #[case::list(
        "- ```lua\n  a\n\n  b\n  ```\n",
        "a\nb\nc\n",
        "- ```lua\n  a\n  b\n  c\n  ```\n"
    )]
    #[case::quote(
        "> ```lua\n> a\n>\n> b\n> ```\n",
        "a\n  b\nc\n",
        "> ```lua\n> a\n>   b\n> c\n> ```\n"
    )]
    // The first line's own prefix is ahead of the region, in the host.
    #[case::first_of_a_list(
        "- ```lua\n\n  a\n  b\n  ```\n",
        "a\nb\n",
        "- ```lua\n  a\n  b\n  ```\n"
    )]
    #[case::first_of_a_quote(
        "> ```lua\n>\n> a\n> b\n> ```\n",
        "a\nb\n",
        "> ```lua\n> a\n> b\n> ```\n"
    )]
    fn text_on_a_blank_line_takes_the_whole_prefix(
        #[case] host: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(fence_after(host, formatted).as_deref(), Some(expected));
    }

    #[rstest]
    #[case::marker_with_and_without_a_space("> ```lua\n> a\n>b\n>\n> ```\n")]
    #[case::marker_indented("> ```lua\n> a\n > b\n>\n> ```\n")]
    #[case::tab_and_spaces("1.  i\n\n    ```lua\n\ta\n    b\n\n    ```\n")]
    fn a_line_that_stays_in_its_place_keeps_its_own_prefix(#[case] host: &str) {
        let expected = host.replace("a\n", "x\n").replace("```lux", "```lua");
        assert_eq!(fence_after(host, "x\nb\n\n"), Some(expected));
    }

    /// A common beginning of the prefixes may be none at all, and would end
    /// the container.
    #[rstest]
    #[case::line_added("a\nx\nb\n\n")]
    #[case::line_removed("a\nb\n")]
    #[case::text_on_a_blank_line("a\nb\nx\n")]
    fn different_prefixes_say_nothing_about_a_line_without_a_place(#[case] formatted: &str) {
        let host = "> ```lua\n> a\n>b\n>\n> ```\n";
        assert_eq!(fence_after(host, formatted), None);
    }

    #[test]
    fn the_first_line_has_its_place_whatever_follows() {
        assert_eq!(
            fence_after("> ```lua\n> a\n>b\n> ```\n", "ab\n").as_deref(),
            Some("> ```lua\n> ab\n> ```\n")
        );
    }

    #[test]
    fn an_emptied_line_keeps_no_trailing_whitespace() {
        assert_eq!(
            fence_after("> ```lua\n> a\n> b\n> c\n> ```\n", "a\n\nc\n").as_deref(),
            Some("> ```lua\n> a\n>\n> c\n> ```\n")
        );
    }

    /// Behind the blank line's own prefix, whitespace would be read as the rest
    /// of the item's indentation.
    #[test]
    fn whitespace_on_a_blank_line_takes_the_whole_prefix() {
        assert_eq!(
            fence_after("- ```lua\n  a\n\n  b\n  ```\n", "a\n  \nc\n").as_deref(),
            Some("- ```lua\n  a\n    \n  c\n  ```\n")
        );
    }

    /// The blank line's prefix is a whole one, though of a kind that is not
    /// given to added lines.
    #[test]
    fn text_on_a_blank_line_keeps_a_prefix_that_all_lines_have() {
        let (host, region) = marked_region(
            "// «a
// 
// b»
",
            "a

b",
            &[3, 3, 3],
        );
        assert_eq!(
            replaced(
                &host, &region, "a
x
b"
            )
            .as_deref(),
            Some(
                "// a
// x
// b
"
            )
        );
    }

    /// Markdown reads the space as the marker's, so without it the text would
    /// lose its first one.
    #[test]
    fn text_on_a_blank_line_keeps_a_prefix_longer_than_that_of_the_others() {
        assert_eq!(
            fence_after(">```lua\n>a\n> \n>b\n>```\n", "a\n  x\nb\n").as_deref(),
            Some(">```lua\n>a\n>   x\n>b\n>```\n")
        );
    }

    #[test]
    fn whitespace_on_a_blank_line_is_no_reason_to_refuse() {
        let host = "> ```lua
> a
>
>b
> ```
";
        assert_eq!(
            fence_after(
                host, "a
 
c
"
            )
            .as_deref(),
            Some(
                "> ```lua
> a
> 
>c
> ```
"
            )
        );
    }

    #[test]
    fn removing_all_lines_takes_the_first_prefix_with_them() {
        assert_eq!(
            fence_after("> ```lua\n> a\n> b\n> ```\n", "").as_deref(),
            Some("> ```lua\n> ```\n")
        );
    }

    #[test]
    fn an_empty_first_line_leaves_no_trailing_whitespace() {
        assert_eq!(
            fence_after("> ```lua\n> a\n> ```\n", "\na\n").as_deref(),
            Some("> ```lua\n>\n> a\n> ```\n")
        );
    }

    #[test]
    fn a_closing_fence_stays_on_its_own_line() {
        assert_eq!(fence_after("> ```lua\n> a\n> ```\n", " "), None);
        assert_eq!(fence_after("> ```lua\n> a\n> ```\n", "\n "), None);
        // A line break of its own keeps it there.
        assert_eq!(
            fence_after("> ```lua\n> a\n> b\n> ```\n", "\n").as_deref(),
            Some("> ```lua\n>\n> ```\n")
        );
    }

    /// The line behind the region would move up behind the text ahead of it,
    /// here code into a comment.
    #[test]
    fn a_region_behind_other_host_text_is_not_emptied() {
        assert_eq!(plain_after("/// «a\n»fn f() {}\n", ""), None);
        assert_eq!(plain_after("x([[«a\n»]])\n", ""), None);
        assert_eq!(plain_after("<s\n  t\n>«a;\n»</s>\n", ""), None);
        assert_eq!(plain_after("- a\n\n  «<b>\n  </b>\n»- c\n", ""), None);
        assert_eq!(plain_after("  /// «a\n  »fn f() {}\n", ""), None);
        assert_eq!(plain_after("  /// «a\n  »fn f() {}\n", "\n"), None);
        assert_eq!(
            plain_after("x([[«a»]])\n", "").as_deref(),
            Some("x([[]])\n")
        );
    }

    /// Nothing is excluded from a nested fence of one line that nothing
    /// closes, so it has one column offset, as a region opening after a
    /// delimiter has.
    #[rstest]
    #[case::quote("> ```lua\n> a", "a\nx", "> ```lua\n> a\n> x")]
    #[case::quote_with_a_line_break("> ```lua\n> a\n", "a\nx\n", "> ```lua\n> a\n> x\n")]
    #[case::a_blank_line_added_first("> ```lua\n> a", "\na", "> ```lua\n>\n> a")]
    #[case::list_with_a_blank_line("- ```lua\n  a\n\n", "a\nx\n\n", "- ```lua\n  a\n  x\n\n")]
    #[case::two_lines("> ```lua\n> a\n> b", "a\nx\nb", "> ```lua\n> a\n> x\n> b")]
    fn a_fence_at_the_end_of_the_document_keeps_its_prefix(
        #[case] host: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(fence_after(host, formatted).as_deref(), Some(expected));
    }

    /// The text ahead of a region that opens after a delimiter is the
    /// delimiter's line, not a prefix.
    #[rstest]
    #[case::inline(
        "d = ''«{\"a\":1}»''; e",
        "{\n  \"a\": 1\n}",
        "d = ''{\n  \"a\": 1\n}''; e"
    )]
    // Characters of one, two and three bytes, and of two UTF-16 code units.
    #[case::wide_characters("éあ𠮷 = ''«a é𠮷»''; e", "a  é𠮷", "éあ𠮷 = ''a  é𠮷''; e")]
    #[case::several_lines("x = ''«\n  a\n  »'';\n", "\na\n  b\n  ", "x = ''\na\n  b\n  '';\n")]
    #[case::leading_line_break_stripped("x = ''«\n  a\n  »'';\n", "a\n", "x = ''\na\n  '';\n")]
    #[case::text_behind_the_delimiter("x([[«a\nb\n»]])\n", "a\nx\nb\n", "x([[a\nx\nb\n]])\n")]
    fn a_region_opening_after_a_delimiter_has_no_prefix(
        #[case] marked: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(plain_after(marked, formatted).as_deref(), Some(expected));
    }

    #[rstest]
    #[case::behind_a_delimiter("x = ''«\n  a\n  »'';\n", "\n  a\n  ", &[6], "  a\n  ")]
    #[case::behind_a_prefix("> «a\n> »b\n", "a\n", &[2, 2], "a\n\n")]
    // A child excluded from the middle of the line: any change is refused.
    #[case::with_host_text_left_out("a:\n\t«x  $(T) y»\n", "x   y", &[1], "x   y\n")]
    fn a_change_of_the_edges_alone_is_none(
        #[case] marked: &str,
        #[case] virtual_content: &str,
        #[case] columns: &[u32],
        #[case] formatted: &str,
    ) {
        let (host, region) = marked_region(marked, virtual_content, columns);
        assert_eq!(region_replacement(&host, &region, formatted), Ok(None));
    }

    /// The indentation of the host's next line can be in the region, and is no
    /// line of its own.
    #[test]
    fn the_line_behind_the_region_stays_where_it_is() {
        assert_eq!(
            plain_after("- a\n\n  «<b>\n  x</b>\n  »next\n", "<b>\n  x\n</b>\n").as_deref(),
            Some("- a\n\n  <b>\n    x\n  </b>\n  next\n")
        );
    }

    /// A tag's `>` on a line of its own is no quote marker.
    #[test]
    fn a_region_opening_with_a_line_break_is_behind_a_delimiter() {
        let host = "<script\n  defer\n>«\na;\n»</script>\n";
        assert_eq!(
            plain_after(host, "a;\nb;\n").as_deref(),
            Some("<script\n  defer\n>\na;\nb;\n</script>\n")
        );
        assert_eq!(plain_after(host, ""), None);
    }

    /// What is ahead of the first line alone may be no prefix at all, so a line
    /// that stays in its place is not given it.
    #[test]
    fn text_on_a_blank_line_takes_no_prefix_where_only_the_first_line_has_one() {
        assert_eq!(
            plain_after("<s\n  t\n>«a;\n\nb;\n»</s>\n", "a;\nx;\nb;\n").as_deref(),
            Some("<s\n  t\n>a;\nx;\nb;\n</s>\n")
        );
    }

    /// A query can include the prefixes in the region, as Markdown's does for
    /// an HTML block in a list item. The later lines then have none left out.
    #[test]
    fn a_region_behind_indentation_alone_repeats_it_on_added_lines() {
        assert_eq!(
            plain_after(
                "- a\n\n  «<b>\n  <i>x</i>\n  </b>\n»- c\n",
                "<b>\n  <i>\n    x\n  </i>\n</b>\n"
            )
            .as_deref(),
            Some("- a\n\n  <b>\n    <i>\n      x\n    </i>\n  </b>\n- c\n")
        );
        // The later lines of a Make recipe that keep their number.
        assert_eq!(
            plain_after("a:\n\t«x; \\\n\ty»\n", "z; \\\n\ty").as_deref(),
            Some("a:\n\tz; \\\n\ty\n")
        );
    }

    #[test]
    fn host_text_left_out_of_the_region_is_not_overwritten() {
        // A Make recipe with an expansion in the middle of its line…
        let (host, region) = marked_region("a:\n\t«x  $(T) y»\n", "x   y", &[1]);
        assert_eq!(replaced(&host, &region, "x  y"), None);
        // …and one with it at the end, where a line can be changed but not
        // split: the expansion would go to the added line.
        let (host, region) = marked_region("a:\n\t«x  y; $(T)»\n", "x  y; ", &[1]);
        assert_eq!(
            replaced(&host, &region, "x y; ").as_deref(),
            Some("a:\n\tx y; $(T)\n")
        );
        assert_eq!(replaced(&host, &region, "x\ny; "), None);
        let (host, region) = marked_region("«a\nb $x»\n", "a\nb ", &[0, 0]);
        assert_eq!(replaced(&host, &region, "a\nb\nc "), None);
        assert_eq!(replaced(&host, &region, "ab ").as_deref(), Some("ab $x\n"));
    }

    #[test]
    fn host_text_behind_an_emptied_region_keeps_the_prefix() {
        let (host, region) = marked_region("a:\n\t«x  y; $(T)»\n", "x  y; ", &[1]);
        assert_eq!(
            replaced(&host, &region, "").as_deref(),
            Some("a:\n\t$(T)\n")
        );
    }

    #[test]
    fn text_other_than_container_markers_is_kept_but_never_added_or_removed() {
        // Comment leaders a query left out.
        let (host, region) = marked_region("// «a\n// b»\n", "a\nb", &[3, 3]);
        assert_eq!(
            replaced(&host, &region, "A\nB").as_deref(),
            Some("// A\n// B\n")
        );
        assert_eq!(replaced(&host, &region, "a\nx\nb"), None);
        // An expansion ahead of a line would go with it.
        let (host, region) = marked_region("«a\n$(T)b»\n", "a\nb", &[0, 4]);
        assert_eq!(replaced(&host, &region, "ab"), None);
    }

    #[test]
    fn a_region_the_host_does_not_have_is_refused() {
        let (_, region) = marked_region("«a\nb\n»", "a\nb\n", &[0]);
        assert_eq!(replaced("a\nc\n", &region, "x\n"), None);
    }

    #[test]
    fn the_edit_leaves_a_first_prefix_that_stays_alone() {
        let host = "> ```lua\n> a\n> ```\n";
        let region = resolve(host).expect("the fence resolves");
        let edit = region_replacement(host, &region, "x\n")
            .expect("not refused")
            .expect("a change");
        assert_eq!(
            (edit.range.start, edit.range.end, edit.new_text.as_str()),
            (Position::new(1, 2), Position::new(2, 0), "x\n")
        );
    }

    mod round_trip {
        //! What the pipeline writes over a nested fence reads back as the text
        //! it wrote, with the document around the fence untouched.

        use super::super::super::nested_fence::*;
        use super::*;
        use proptest::prelude::*;

        fn formatted_text() -> impl Strategy<Value = String> {
            let piece = prop_oneof![
                Just("x"),
                Just("  y"),
                Just("\tz"),
                Just("\n"),
                Just("\n"),
                Just("\n"),
                Just("\r\n"),
                Just(" "),
            ];
            proptest::collection::vec(piece, 0..10).prop_map(|pieces| pieces.concat())
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 3000,
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn a_replaced_region_reads_back_as_the_new_text(
                (container, lines) in document(),
                line_break in prop_oneof![3 => Just("\n"), 1 => Just("\r\n"), 1 => Just("\r")],
                formatted in formatted_text(),
            ) {
                // An LF opening the text behind a line that ends in a lone CR
                // joins it into one line break: the blank line is lost, there
                // as in a fence at the top level, and nothing else is.
                prop_assume!(line_break != "\r" || !formatted.starts_with('\n'));
                let host = host_of(&container, &lines, line_break);
                let region = resolve(&host).expect("the fence resolves");
                let after = replaced(&host, &region, &formatted);
                let mut expected =
                    restore_edge_layout(&region.virtual_content, &formatted, false);
                // All lines of text of these fences have the same prefix, so
                // only the closing fence can be in the way.
                let keeps_the_fence_off = expected.is_empty()
                    || expected.ends_with(['\n', '\r'])
                    || expected == region.virtual_content;
                prop_assert_eq!(after.is_some(), keeps_the_fence_off, "for {:?}", host);
                prop_assume!(after.is_some());
                let after = after.expect("checked");

                if container.prefix == BARE_MARKER && expected != region.virtual_content {
                    let first_line = region.region.line_range.start as usize;
                    expected = read_behind_bare_markers(&expected, &after, first_line);
                }
                // A fence left without a line has no content to resolve.
                let read_back = resolve(&after)
                    .map(|region| region.virtual_content)
                    .unwrap_or_default();
                prop_assert_eq!(
                    without_blanks(&read_back),
                    without_blanks(&expected),
                    "host {:?} became {:?}",
                    host,
                    after
                );
                let above = format!("# T\n\n{}{}```lua\n", container.above, container.prefix)
                    .replace('\n', line_break);
                let below = format!("{}```\n\nafter\n", container.prefix)
                    .replace('\n', line_break);
                prop_assert!(
                    after.starts_with(&above) && after.ends_with(&below),
                    "the document around the fence changed: {after:?}"
                );
            }
        }
    }

    #[rstest]
    #[case::inside_a_line("«a  ‹$x›  b»", "a b")]
    #[case::opening_the_region("«‹$x›  b»", "  c")]
    #[case::the_space_ahead_of_the_end("«a  ‹$x›»", "a")]
    #[case::the_space_behind_one_that_opens_a_line("''«\n‹$x› b»''", "\nb")]
    #[case::a_line_added_to_one_that_opens_a_line("''«\n‹$x›b»''", "\na\nb")]
    #[case::another_text_behind_one_that_opens_a_line(
        "''«\na; b\n‹$x›  c \\\n  e»''",
        "\na\nb\n  c e"
    )]
    fn text_left_out_keeps_its_place_and_its_neighbours(
        #[case] marked: &str,
        #[case] formatted: &str,
    ) {
        let (host, region) = marked_host(marked);
        assert_eq!(
            region_replacement(&host, &region, formatted),
            Err(RegionEditRefusal::TouchesLeftOutText)
        );
        // An answer that leaves the region as it is has nothing to refuse.
        assert_eq!(
            region_replacement(&host, &region, &region.virtual_content),
            Ok(None)
        );
    }

    #[rstest]
    #[case::behind_the_last_line("«a  b ‹$x›»;", "a b ", "a b $x;")]
    #[case::opening_another_line("''«\n‹$x›b\nc  d»''", "\nb\nc d", "''\n$xb\nc d''")]
    fn text_beside_what_is_left_out_is_replaced(
        #[case] marked: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        let (host, region) = marked_host(marked);
        assert_eq!(
            replaced(&host, &region, formatted).as_deref(),
            Some(expected)
        );
    }
}
