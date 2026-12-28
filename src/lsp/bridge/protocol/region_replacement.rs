//! One edit that replaces the whole text of an injection region.
//!
//! The concatenated formatting pipeline answers with such an edit
//! (concatenated-formatting-pipeline Decision point 4). It is not placed like
//! an edit of a server's own (`place_text_edits_in_region`): every line of the
//! result is known here, so a line that stays in its place keeps the prefix it
//! has, whether or not the region's lines share one.

use tower_lsp_server::ls_types::{Position, Range, TextEdit};

use super::line_prefixes::{RegionLines, is_blank};
use crate::language::injection::ResolvedInjection;
use crate::text::edge_layout::restore_edge_layout;
use crate::text::lsp_lines;
use crate::text::shared_indentation::{
    FormattedLines, IndentationLost, ReadSyntax, restore_shared_indentation, shared_indentation,
};

/// Why a region cannot be replaced as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegionReplacementRefusal {
    /// A line needs a prefix that is not known, or host text beside or behind
    /// the region would be overwritten or moved.
    OverwritesHostText,
    LosesIndentation(IndentationLost),
}

impl std::fmt::Display for RegionReplacementRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OverwritesHostText => f.write_str(
                "a line needs a host prefix that is not known, or host text beside or behind \
                 the region would be overwritten or moved",
            ),
            Self::LosesIndentation(reason) => write!(
                f,
                "the indentation that the region's lines share cannot be kept safely: {reason}"
            ),
        }
    }
}

/// The edit of `host_text` that gives `region` the text `formatted`, with the
/// region's edge layout and the indentation its lines share kept, and every
/// line behind its host prefix. `None` when that leaves the region as it is.
/// `read_syntax` asks the grammar of the region's language.
///
/// Refused when the region is not made of the host's own lines (a child
/// excluded in the middle of one would be overwritten), when a line needs a
/// prefix that the region's lines do not show, when the host's text behind
/// the region would move up onto a line of it, or when the shared indentation
/// cannot be given back ([`restore_shared_indentation`]).
pub(crate) fn region_replacement(
    host_text: &str,
    region: &ResolvedInjection,
    formatted: &str,
    read_syntax: ReadSyntax<'_>,
) -> Result<Option<TextEdit>, RegionReplacementRefusal> {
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
    let ahead = lines.as_ref().map_or("", RegionLines::ahead);
    let text = restore_edge_layout(original, formatted, opens_mid_line);
    let text =
        restore_shared_indentation(original, ahead, &text, &FormattedLines::All, read_syntax)
            .map_err(RegionReplacementRefusal::LosesIndentation)?;
    // The formatters may have changed only what the restore just put back:
    // nothing to refuse, whatever the region's lines are.
    if text == original {
        return Ok(None);
    }
    lines
        .and_then(|lines| {
            let added = lines.added_line_prefix().map(|prefix| {
                // An indentation that the lines share is in their text.
                shared_indentation(original, ahead).map_or(prefix, |_| "")
            });
            replace_lines(&lines, region.region.line_range.start, &text, added)
        })
        .map(Some)
        .ok_or(RegionReplacementRefusal::OverwritesHostText)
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
///   takes the prefix of an added line, `added`.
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
fn replace_lines(
    region: &RegionLines<'_>,
    first_line: u32,
    text: &str,
    added: Option<&str>,
) -> Option<TextEdit> {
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
    use crate::text::edit::apply_text_edits;
    use crate::text::shared_indentation::{LinePlace, LineSyntax};
    use rstest::rstest;

    /// A grammar by which no token goes on over a line.
    fn no_tokens(text: &str, indentations: &[std::ops::Range<usize>]) -> Option<LineSyntax> {
        Some(LineSyntax {
            owners: vec![None; indentations.len()],
            places: vec![LinePlace::default(); lsp_lines(text).count()],
        })
    }

    /// `host` with the text of `region` replaced, or `None` when refused.
    fn replaced(host: &str, region: &ResolvedInjection, formatted: &str) -> Option<String> {
        let edit = region_replacement(host, region, formatted, &no_tokens).ok()?;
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
            contiguous: true,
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
    #[case::several_lines(
        "x = ''«\n  a\n  »'';\n",
        "\na\n  b\n  ",
        "x = ''\n  a\n    b\n  '';\n"
    )]
    #[case::leading_line_break_stripped("x = ''«\n  a\n  »'';\n", "a\n", "x = ''\n  a\n  '';\n")]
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
        assert_eq!(
            region_replacement(&host, &region, formatted, &no_tokens),
            Ok(None)
        );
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

    /// The lines have the item's indentation in their text already.
    #[test]
    fn a_line_added_behind_indentation_has_it_once() {
        let (host, region) = marked_region(
            "- a\n\n  «<b>\n    <i>\n  </b>»\n",
            "<b>\n    <i>\n  </b>",
            &[2],
        );
        assert_eq!(
            replaced(&host, &region, "<b>\n  <i>\n  <u>\n</b>").as_deref(),
            Some("- a\n\n  <b>\n    <i>\n    <u>\n  </b>\n")
        );
    }

    /// Behind the item's own, the indentation of a fence's text is the code's.
    #[test]
    fn a_nested_fence_can_lose_the_indentation_of_its_code() {
        assert_eq!(
            fence_after("- ```lua\n      a\n      b\n  ```\n", "a\nb\n").as_deref(),
            Some("- ```lua\n  a\n  b\n  ```\n")
        );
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
        let edit = region_replacement(host, &region, "x\n", &no_tokens)
            .expect("not refused")
            .expect("a change");
        assert_eq!(
            (edit.range.start, edit.range.end, edit.new_text.as_str()),
            (Position::new(1, 2), Position::new(2, 0), "x\n")
        );
    }

    mod block_scalar {
        //! A YAML block scalar whose lines are laid out anew is the same block
        //! when the host is read again, and holds what the formatter wrote.

        use super::*;
        use crate::language::{InjectionResolver, LanguageCoordinator, NodeTracker};
        use proptest::prelude::*;

        const QUERY: &str = r#"
((block_scalar) @injection.content
  (#set! injection.language "x")
  (#offset! @injection.content 0 1 0 0))"#;

        fn blocks(host: &str) -> Vec<ResolvedInjection> {
            let language = tree_sitter_yaml::LANGUAGE.into();
            let mut parser = tree_sitter::Parser::new();
            parser.set_language(&language).expect("compatible");
            let tree = parser.parse(host, None).expect("no deadline is set");
            assert!(!tree.root_node().has_error(), "no YAML: {host:?}");
            InjectionResolver::resolve_all(
                &LanguageCoordinator::new(),
                &NodeTracker::new(),
                &url::Url::parse("file:///test.yaml").expect("a URL"),
                &tree,
                host,
                &tree_sitter::Query::new(&language, QUERY).expect("a query"),
                0,
            )
        }

        /// Lines by their depth behind the first one's; `None` is a blank one.
        type Lines = Vec<Option<(usize, &'static str)>>;

        fn lines() -> impl Strategy<Value = Lines> {
            let line = prop_oneof![
                1 => Just(None),
                4 => (0_usize..5, prop_oneof![Just("a b"), Just("c"), Just("- d: e"), Just("# f")])
                    .prop_map(Some),
            ];
            proptest::collection::vec(line, 0..7).prop_map(|mut lines| {
                lines.insert(0, Some((0, "x")));
                lines
            })
        }

        fn written(lines: &Lines, indentation: usize) -> String {
            let line = |line: &Option<(usize, &str)>| match line {
                Some((depth, text)) => format!("\n{:1$}{text}", "", indentation + depth),
                None => "\n".to_string(),
            };
            lines.iter().map(line).collect()
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn a_block_laid_out_anew_reads_back_as_one(
                before in lines(),
                after in lines(),
                header in prop_oneof![Just("|"), Just("|-"), Just("|+"), Just(">"), Just(">-")],
                (indentation, left) in (4_usize..12).prop_flat_map(|width| (Just(width), 0..width)),
            ) {
                let host_of = |lines: &Lines| {
                    format!("- a: {header}{}\n- b: c\n", written(lines, indentation))
                };
                let host = host_of(&before);
                let found = blocks(&host);
                prop_assert_eq!(found.len(), 1);
                let formatted = format!("{}{}\n", &header[1..], written(&after, left));
                let Some(result) = replaced(&host, &found[0], &formatted) else {
                    // Refused where the formatter seems to have left a line
                    // alone and written it once more.
                    let count = |lines: &Lines, text| {
                        lines.iter().flatten().filter(|(_, other)| *other == text).count()
                    };
                    prop_assert!(
                        after.iter().flatten().any(|&(_, text)| {
                            count(&after, text) > count(&before, text).max(1)
                        }),
                        "{:?}",
                        formatted
                    );
                    return Ok(());
                };
                let read_back = blocks(&result);
                prop_assert_eq!(read_back.len(), 1, "in {:?}", result);
                let without_blanks = |text: &str| text.trim_end().to_string();
                prop_assert_eq!(
                    without_blanks(&read_back[0].virtual_content),
                    without_blanks(&format!("{}{}", &header[1..], written(&after, indentation))),
                    "in {:?}", result
                );
                prop_assert!(result.ends_with("\n- b: c\n"), "{:?}", result);
            }
        }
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
}
