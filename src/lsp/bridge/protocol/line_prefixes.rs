//! What the host keeps ahead of an injection region's content on each line.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use crate::text::lsp_lines;

/// The text of the host prefix in front of each line of an injection region:
/// a blockquote's `> `, a list item's indentation. A `RegionOffset`'s columns
/// record only how wide each prefix is; this records what it says, so that an
/// edit adding lines to the region can be given the prefix those lines need.
///
/// It exists only for a region whose lines of text all stand behind container
/// markers (`>`) and indentation; a blank line may have nothing ahead of it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LinePrefixes {
    /// The prefix an added line takes; `None` when it is not known.
    uniform: Option<Box<str>>,
    /// The blank lines behind a bare `>` that is not `uniform`, and the empty
    /// ones behind a prefix that begins with none of those of the lines of
    /// text, by virtual line, ascending.
    short_lines: Vec<(u32, Box<str>)>,
    /// The blank lines that lack nothing, but have another prefix than
    /// `uniform`: indented otherwise ahead of whitespace of the region's own,
    /// or with a space behind the marker (`> ` where `uniform` is `>`).
    /// Ascending as well.
    other_lines: Vec<(u32, Box<str>)>,
}

impl LinePrefixes {
    /// The prefix a line added to the region takes: that of every line of
    /// text. `None` when there is no such line or they do not agree on one, and
    /// when a lone CR ends a line of the region or the one ahead of it, which
    /// an added LF could join into one line break.
    ///
    /// It may be a bare marker (`>a`). Whether the host then reads the first
    /// space of an added line as the marker's, as Markdown does, is not known
    /// here: the line is written as the server has it, and may lose that space.
    pub(super) fn uniform(&self) -> Option<&str> {
        self.uniform.as_deref()
    }

    /// The prefix the host has on `virtual_line`, when that is a blank line
    /// and text put there would lack something of the prefix the lines of
    /// text have (a list item's empty line, other indentation, a bare `>`
    /// among lines behind `> `).
    pub(super) fn of_short_line(&self, virtual_line: u32) -> Option<&str> {
        prefix_of(&self.short_lines, virtual_line)
    }

    /// The prefix the host has on `virtual_line`, when that is a blank line
    /// with all of its prefix, but not the one an added line takes.
    pub(super) fn of_other_line(&self, virtual_line: u32) -> Option<&str> {
        prefix_of(&self.other_lines, virtual_line)
    }

    /// The prefixes of a region, or `None` when its lines show nothing to go
    /// by: the region cannot be read ([`RegionLines::read`]), or has text of
    /// the host's own ahead of any line or behind the last one — a comment
    /// leader or an escape a query left out, a delimiter the region opens
    /// after. A line added next to it may tear it from what it belongs to.
    /// Every line having the same one says nothing either: in a string whose
    /// lines all open with an excluded `\t`, the escape is text of each line.
    fn read(
        host_text: &str,
        byte_range: Range<usize>,
        virtual_content: &str,
        columns: &[u32],
    ) -> Option<Self> {
        let region = RegionLines::read(host_text, byte_range, virtual_content, columns)?;
        if !region.stands_behind_containers() {
            return None;
        }
        let mut text_prefixes: HashSet<&str> = HashSet::new();
        // By line: its prefix, and whether it has nothing behind it.
        let mut blank_lines: Vec<(u32, &str, bool)> = Vec::new();
        for (line, region_line) in (0u32..).zip(&region.lines) {
            if !region_line.is_blank() {
                text_prefixes.insert(region_line.prefix);
            } else if text_prefixes.is_empty() || !region_line.is_behind_the_region() {
                // The host's line behind the region is not a line of it — but
                // with no line of text ahead of it, its column is all there is
                // to keep a text from being put at its start.
                blank_lines.push((line, region_line.prefix, region_line.text.is_empty()));
            }
        }
        // A line of text with nothing ahead of it is in no container: nothing
        // says that a blank line lacks something either.
        if text_prefixes.contains("") {
            return None;
        }
        // Without a line of text, any prefix there is shows the container.
        if text_prefixes.is_empty()
            && region.behind.is_empty()
            && blank_lines.iter().all(|(_, prefix, _)| prefix.is_empty())
        {
            return None;
        }

        let uniform = region.added_line_prefix().filter(|_| !region.has_lone_cr);
        // Looked up by the beginnings of `own`: a region can have as many
        // prefixes as lines.
        let begins_with_one = |own: &str| {
            (0..=own.len())
                .filter_map(|end| own.get(..end))
                .any(|beginning| text_prefixes.contains(beginning))
        };
        let mut short_lines = Vec::new();
        let mut other_lines = Vec::new();
        for (line, own, is_empty) in blank_lines {
            // Whitespace of the region's own is only left where the containers
            // have all of their prefix: such a line lacks nothing, however it
            // is indented. A bare marker is all of it only where every line of
            // text has the same one.
            let is_bare_marker = own.ends_with('>') && uniform != Some(own);
            if is_bare_marker || is_empty && !begins_with_one(own) {
                short_lines.push((line, own.into()));
            } else if uniform.is_some_and(|uniform| uniform != own) {
                other_lines.push((line, own.into()));
            }
        }
        (uniform.is_some() || !short_lines.is_empty()).then(|| Self {
            uniform: uniform.map(Into::into),
            short_lines,
            other_lines,
        })
    }

    #[cfg(test)]
    pub(super) fn for_test<'a>(
        uniform: impl Into<Option<&'a str>>,
        short_lines: &[(u32, &str)],
    ) -> Self {
        Self {
            uniform: uniform.into().map(Into::into),
            short_lines: short_lines
                .iter()
                .map(|(line, prefix)| (*line, (*prefix).into()))
                .collect(),
            other_lines: Vec::new(),
        }
    }
}

/// The lines of an injection region, each with the host text ahead of it.
#[derive(Debug)]
pub(super) struct RegionLines<'a> {
    /// At least one, as a text has.
    pub(super) lines: Vec<RegionLine<'a>>,
    /// The rest of the host's text inside the region's range, behind the last
    /// line: a closing fence's prefix, or text a query left out.
    behind: &'a str,
    /// Whether a lone CR ends a line of the region or the one ahead of it.
    has_lone_cr: bool,
    /// Whether every line has a column of its own. Otherwise only the first
    /// one starts inside a line of the host's.
    pub(super) has_line_prefixes: bool,
}

#[derive(Debug)]
pub(super) struct RegionLine<'a> {
    pub(super) prefix: &'a str,
    pub(super) text: &'a str,
    line_break: &'a str,
}

impl<'a> RegionLines<'a> {
    /// Read the lines of the region `virtual_content` was taken from:
    /// `byte_range` of `host_text`, whose lines start `columns` wide (UTF-16)
    /// into the host's.
    ///
    /// Every line of the region must be the host's own line behind its
    /// prefix, character for character. A child excluded in the middle of a
    /// line, or a host text the region was not read from, fails that and
    /// answers `None`: the excluded text is then no line prefix.
    pub(super) fn read(
        host_text: &'a str,
        byte_range: Range<usize>,
        virtual_content: &'a str,
        columns: &[u32],
    ) -> Option<Self> {
        let host_line_start = host_text
            .get(..byte_range.start)?
            .rfind(['\n', '\r'])
            .map_or(0, |line_break| line_break + 1);
        let mut has_lone_cr = host_text[..host_line_start].ends_with('\r');
        let mut host_lines = lsp_lines(&host_text[host_line_start..]);
        let mut at = host_line_start;
        let mut lines = Vec::new();
        for (text, line_break) in lsp_lines(virtual_content) {
            let column = columns.get(lines.len()).copied().unwrap_or(0);
            let is_last = line_break.is_empty();
            let (host_line, host_break) = host_lines.next()?;
            let (prefix, rest) = split_at_column(host_line, column)?;
            let is_the_hosts = if is_last {
                rest.starts_with(text)
            } else {
                rest == text && host_break == line_break
            };
            if !is_the_hosts {
                return None;
            }
            has_lone_cr |= line_break == "\r";
            at += prefix.len() + text.len() + line_break.len();
            lines.push(RegionLine {
                prefix,
                text,
                line_break,
            });
        }
        Some(Self {
            lines,
            behind: host_text.get(at..byte_range.end)?,
            has_lone_cr,
            has_line_prefixes: columns.len() > 1,
        })
    }

    /// Whether the region opens in the middle of a host line, after a
    /// delimiter (a Nix `''`): its leading line break is then the host's
    /// layout. A nested fence of one line that nothing closes has one column
    /// as well, but opens at a line's start behind its prefix.
    pub(super) fn open_after_a_delimiter(&self) -> bool {
        !self.has_line_prefixes && !self.open_behind_a_prefix()
    }

    /// Whether what is ahead of the first line is a prefix, made of markers
    /// and indentation. A region with one column that opens with a line break
    /// is behind a delimiter whatever it looks like: the `>` that ends a tag
    /// can be on a line of its own.
    pub(super) fn open_behind_a_prefix(&self) -> bool {
        let first = &self.lines[0];
        is_container_prefix(first.prefix)
            && (self.has_line_prefixes || first.prefix.is_empty() || !first.is_blank())
    }

    /// The prefix a line added to the region takes.
    ///
    /// - Where every line has a column of its own, the one all lines of text
    ///   have. `None` when there is no line of text, they do not agree, or
    ///   the host has text of its own ahead of a line.
    /// - Where only the first line starts inside one of the host's, what is
    ///   ahead of it if that is a prefix ([`Self::open_behind_a_prefix`]),
    ///   and otherwise an empty one: it is a delimiter's line.
    ///
    /// Always `None` when the host has text of its own behind the last line.
    pub(super) fn added_line_prefix(&self) -> Option<&'a str> {
        if self.has_line_prefixes {
            return self
                .shared_prefix()
                .filter(|_| self.stands_behind_containers());
        }
        if !self.ends_behind_a_prefix() {
            return None;
        }
        Some(if self.open_behind_a_prefix() {
            self.lines[0].prefix
        } else {
            ""
        })
    }

    /// What the host has ahead of every line of text, of whatever kind, or
    /// `None` when that differs or there is no line of text.
    pub(super) fn shared_prefix(&self) -> Option<&'a str> {
        let mut prefixes = self
            .lines
            .iter()
            .filter(|line| !line.is_blank())
            .map(|line| line.prefix);
        let prefix = prefixes.next()?;
        prefixes.all(|other| other == prefix).then_some(prefix)
    }

    /// Whether nothing but container markers and indentation stands ahead of
    /// the region's lines and behind its last one.
    fn stands_behind_containers(&self) -> bool {
        self.has_container_prefixes() && self.ends_behind_a_prefix()
    }

    /// Whether nothing but container markers and indentation stands ahead of
    /// the region's lines.
    pub(super) fn has_container_prefixes(&self) -> bool {
        self.lines
            .iter()
            .all(|line| is_container_prefix(line.prefix))
    }

    /// Whether the region's range holds nothing behind its last line, unless
    /// that is the prefix of the host's next line behind a line break.
    fn ends_behind_a_prefix(&self) -> bool {
        let ends_with_a_line_break = matches!(
            self.lines.as_slice(),
            [_, .., last] if last.text.is_empty()
        );
        self.behind.is_empty()
            || ends_with_a_line_break
                && is_container_prefix(self.behind)
                && !self.behind.contains(['\n', '\r'])
    }
}

impl RegionLine<'_> {
    pub(super) fn is_blank(&self) -> bool {
        is_blank(self.text)
    }

    /// Whether this is not a line of the region, but the host's next one: the
    /// region ends with a line break, and with it where that line starts.
    fn is_behind_the_region(&self) -> bool {
        self.line_break.is_empty() && self.text.is_empty() && self.prefix.is_empty()
    }
}

/// Where a region's [`LinePrefixes`] are read from. They are read when an
/// edit is first placed, not when the region is discovered: discovery visits
/// every region on every change of the host, and few of them are ever edited.
#[derive(Debug)]
pub(super) struct LinePrefixSource {
    host_text: Arc<str>,
    byte_range: Range<usize>,
    virtual_content: Arc<str>,
    prefixes: OnceLock<Option<LinePrefixes>>,
}

impl LinePrefixSource {
    /// `None` for a region with a single one of `columns`: no line behind the
    /// first has a prefix, and the first line's column may as well be that of
    /// a delimiter the region opens after.
    pub(super) fn new(
        host_text: &Arc<str>,
        byte_range: Range<usize>,
        virtual_content: impl Into<Arc<str>>,
        columns: &[u32],
    ) -> Option<Self> {
        (columns.len() > 1).then(|| Self {
            host_text: Arc::clone(host_text),
            byte_range,
            virtual_content: virtual_content.into(),
            prefixes: OnceLock::new(),
        })
    }

    pub(super) fn prefixes(&self, columns: &[u32]) -> Option<&LinePrefixes> {
        self.prefixes
            .get_or_init(|| {
                LinePrefixes::read(
                    &self.host_text,
                    self.byte_range.clone(),
                    &self.virtual_content,
                    columns,
                )
            })
            .as_ref()
    }

    #[cfg(test)]
    pub(super) fn known(prefixes: LinePrefixes) -> Self {
        Self {
            host_text: "".into(),
            byte_range: 0..0,
            virtual_content: "".into(),
            prefixes: OnceLock::from(Some(prefixes)),
        }
    }
}

/// The host text ahead of each line of the region `virtual_content` was
/// taken from, as [`RegionLines::read`] reads it; `None` when the region is
/// not made of the host's own lines, as where a child is left out in the
/// middle of one: an edit placed by the region's columns would overwrite it.
///
/// Reads the region's lines only, not the host's ahead of them.
pub(crate) fn region_line_prefixes(
    host_text: &str,
    byte_range: Range<usize>,
    virtual_content: &str,
    columns: &[u32],
) -> Option<Vec<String>> {
    let region = RegionLines::read(host_text, byte_range, virtual_content, columns)?;
    Some(
        region
            .lines
            .iter()
            .map(|line| line.prefix.to_string())
            .collect(),
    )
}

/// The prefix of `virtual_line` in `lines`, which are in ascending order.
fn prefix_of(lines: &[(u32, Box<str>)], virtual_line: u32) -> Option<&str> {
    lines
        .binary_search_by_key(&virtual_line, |(line, _)| *line)
        .ok()
        .map(|index| &*lines[index].1)
}

/// `line` split behind its first `column` UTF-16 code units, or `None` when
/// it has fewer or the column is inside a character.
fn split_at_column(line: &str, column: u32) -> Option<(&str, &str)> {
    let mut left = column as usize;
    let mut chars = line.chars();
    while left > 0 {
        left = left.checked_sub(chars.next()?.len_utf16())?;
    }
    Some(line.split_at(line.len() - chars.as_str().len()))
}

/// Whether nothing but spaces and tabs is on `line`.
pub(super) fn is_blank(line: &str) -> bool {
    line.bytes().all(|byte| matches!(byte, b' ' | b'\t'))
}

/// Whether `text` is made of container markers and indentation alone.
pub(super) fn is_container_prefix(text: &str) -> bool {
    text.chars().all(|c| c == '>' || c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The prefixes of a region of `host` that covers `byte_range`, whose
    /// text is `virtual_content`.
    fn read(
        host: &str,
        byte_range: Range<usize>,
        virtual_content: &str,
        columns: &[u32],
    ) -> Option<LinePrefixes> {
        LinePrefixes::read(host, byte_range, virtual_content, columns)
    }

    #[test]
    fn every_line_of_text_shows_the_prefix() {
        assert_eq!(
            read("> a\n>\n> b\n> ```\n", 2..12, "a\n\nb\n", &[2, 1, 2, 0]),
            Some(LinePrefixes::for_test("> ", &[(1, ">")]))
        );
        assert_eq!(
            read("  a\r\n\r\n  b\r\n", 2..12, "a\r\n\r\nb\r\n", &[2, 0, 2, 0]),
            Some(LinePrefixes::for_test("  ", &[(1, "")]))
        );
        // Columns count UTF-16 code units: this one is 3 bytes.
        assert_eq!(
            read("\u{3000}a\n\u{3000}b\n", 3..10, "a\nb\n", &[1, 1, 0]),
            Some(LinePrefixes::for_test("\u{3000}", &[]))
        );
        // The last line is one of the region's if it has a prefix.
        assert_eq!(
            read("> a\n>", 2..5, "a\n", &[2, 1]),
            Some(LinePrefixes::for_test("> ", &[(1, ">")]))
        );
        // The region may end inside a line of the host, or right behind the
        // prefix of one.
        assert_eq!(
            read("> a\n> b''\n", 2..7, "a\nb", &[2, 2]),
            Some(LinePrefixes::for_test("> ", &[]))
        );
        assert_eq!(
            read("> a\n> ''\n", 2..6, "a\n", &[2, 2]),
            Some(LinePrefixes::for_test("> ", &[]))
        );
    }

    #[test]
    fn lines_that_differ_show_which_blank_ones_are_short() {
        // Which prefix a text on the blank line needs is not known, but that
        // it needs one is.
        assert_eq!(
            read("\ta\n\n  b\n", 1..8, "a\n\nb\n", &[1, 0, 2, 0]),
            Some(LinePrefixes::for_test(None, &[(1, "")]))
        );
        // The marker is one line's prefix, but takes a space from a text.
        assert_eq!(
            read(">a\n>\n> b\n> \n", 1..12, "a\n\nb\n\n", &[1, 1, 2, 2, 0]),
            Some(LinePrefixes::for_test(None, &[(1, ">")]))
        );
        assert_eq!(read("> a\n  b\n", 2..8, "a\nb\n", &[2, 2, 0]), None);
    }

    #[test]
    fn a_bare_marker_all_lines_of_text_share_is_their_prefix() {
        // A blank line with the same marker lacks nothing.
        assert_eq!(
            read(">a\n>\n>b\n", 1..8, "a\n\nb\n", &[1, 1, 1, 0]),
            Some(LinePrefixes::for_test(">", &[]))
        );
        // One whose marker is indented differently does.
        assert_eq!(
            read(">a\n >\n>b\n", 1..9, "a\n\nb\n", &[1, 2, 1, 0]),
            Some(LinePrefixes::for_test(">", &[(1, " >")]))
        );
    }

    #[test]
    fn a_line_added_behind_a_lone_cr_has_no_known_prefix() {
        assert_eq!(read("> a\r> b\n", 2..8, "a\rb\n", &[2, 2, 0]), None);
        // The line break ahead of the region counts too.
        assert_eq!(read("x\r> a\n> b\n", 4..10, "a\nb\n", &[2, 2, 0]), None);
        assert_eq!(
            read("x\r> a\n>\n> b\n", 4..12, "a\n\nb\n", &[2, 1, 2, 0]),
            Some(LinePrefixes::for_test(None, &[(1, ">")]))
        );
        // What a blank line lacks is known all the same.
        assert_eq!(
            read("> a\r>\r", 2..6, "a\r\r", &[2, 1, 0]),
            Some(LinePrefixes::for_test(None, &[(1, ">")]))
        );
    }

    #[test]
    fn text_left_out_of_a_region_is_no_line_prefix() {
        // A comment leader, or an escape opening every line.
        assert_eq!(read("// a\n// b\n", 3..10, "a\nb\n", &[3, 3, 0]), None);
        // The host's own text ahead of the region.
        assert_eq!(read("x = ''\n  a\n", 6..11, "\na\n", &[6, 2, 0]), None);
        // On a blank line, in the middle of a line, and behind the last one:
        // a line added next to it could tear it from what it belongs to.
        assert_eq!(read("  a\n\n$x\n", 2..8, "a\n\n\n", &[2, 0, 2, 0]), None);
        assert_eq!(read("  a $x\n  b\n", 2..11, "a \nb\n", &[2, 2, 0]), None);
        assert_eq!(read("  a\n  b $x\n", 2..10, "a\nb ", &[2, 2]), None);
        assert_eq!(read("  a\n  $x\n", 2..8, "a\n", &[2, 2]), None);
        // A lazy continuation line stands in no container.
        assert_eq!(read("> a\n>\nb\n", 2..8, "a\n\nb\n", &[2, 1, 0]), None);
    }

    #[test]
    fn blank_lines_alone_are_short_in_a_container_only() {
        // The closing fence's indentation shows the container.
        assert_eq!(
            read("\n\n  ```\n", 0..4, "\n\n", &[0, 0, 0]),
            Some(LinePrefixes::for_test(None, &[(0, ""), (1, ""), (2, "")]))
        );
        assert_eq!(read("\n\n```\n", 0..2, "\n\n", &[0, 0, 0]), None);
        // So does another line's own, whose whitespace shows that it has all
        // of the prefix itself.
        assert_eq!(
            read("\n\t\t\n", 0..4, "\n\t\n", &[0, 1, 0]),
            Some(LinePrefixes::for_test(None, &[(0, ""), (2, "")]))
        );
        // So does a marker of their own, where nothing closes the fence.
        assert_eq!(
            read(">\n>\n", 1..4, "\n\n", &[1, 1, 0]),
            Some(LinePrefixes::for_test(None, &[(0, ">"), (1, ">"), (2, "")]))
        );
    }

    #[test]
    fn a_text_the_region_was_not_read_from_shows_nothing() {
        let columns = [2, 2, 0];
        assert_eq!(read("> a\n> c\n", 2..8, "a\nb\n", &columns), None);
        assert_eq!(read("> a\n", 2..8, "a\nb\n", &columns), None);
        assert_eq!(read("", 2..8, "a\nb\n", &columns), None);
        assert_eq!(read("> a\r> b\r", 2..8, "a\nb\n", &columns), None);
        // More lines in the host than in the region.
        assert_eq!(read("  a\n  b >\n", 2..9, "a\nb", &[2, 2]), None);
        assert_eq!(read("> a\n>\n> ```\n", 2..8, "a\n", &[2, 0]), None);
        // A line break of the region that is half of one in the host.
        assert_eq!(
            read("> a\r> \n> b\n", 2..11, "a\r\nb\n", &[2, 2, 2, 0]),
            None
        );
    }

    #[test]
    fn region_line_prefixes_are_the_host_text_ahead_of_each_line() {
        assert_eq!(
            region_line_prefixes("> a\n>b\n> ```\n", 2..9, "a\nb\n", &[2, 1, 0]),
            Some(vec!["> ".to_string(), ">".to_string(), String::new()])
        );
        // Lines without a column of their own have none.
        assert_eq!(
            region_line_prefixes("x = ''\n  a\n'';\n", 6..11, "\n  a\n", &[6]),
            Some(vec!["x = ''".to_string(), String::new(), String::new()])
        );
        // A child left out in the middle of a line: the region's text is not
        // the host's line.
        assert_eq!(
            region_line_prefixes("  x  $(T) y", 0..11, "  x   y", &[0]),
            None
        );
    }

    #[test]
    fn a_region_of_one_line_shows_nothing() {
        // The recipe goes on behind the region: a line added to it would cut
        // the recipe in two.
        let host = "  cd sub; $(T)\n".into();
        assert!(LinePrefixSource::new(&host, 2..14, "cd sub; ", &[2]).is_none());
    }
}
