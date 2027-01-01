//! Edits beside host text that a query left out of an injection region.
//!
//! The server does not know of a [`LeftOutText`]: it takes what stands on the
//! two sides for one text. So an edit across it says nothing about where it
//! should go, one that only inserts at its place does not say on which side,
//! and one that takes the space beside it away joins it to the text there
//! (`-c $(T)`, `-c$(T)`). All of these are refused, never clamped. But where no
//! text of the region is behind a [`LeftOutText`], an insertion can only be meant
//! for the side ahead, and the caret tells a completion's.

use tower_lsp_server::ls_types::{Position, Range, TextEdit};

use super::line_prefixes::split_at_column;
use super::translation::{
    RegionOffset, translate_host_position_to_virtual, translate_host_range_to_virtual,
};
use crate::language::injection::{Beside, LeftOutText, may_be_in_word};
use crate::text::lsp_lines;

impl RegionOffset {
    /// Whether the host-translated `e` leaves every text left out of the region
    /// as it is, on one side of all that `e` changes and with the same kind of
    /// character beside it.
    pub(super) fn spares_left_out_text(&self, e: &TextEdit) -> bool {
        self.left_out_near(e.range).all(|(left_out, place)| {
            // A position behind the end of its line is that end.
            let at = |position: Position| {
                let is_behind_line_end = left_out.behind == Some(Beside::LineBreak)
                    && position.line == place.end.line
                    && position > place.end;
                if is_behind_line_end {
                    place.end
                } else {
                    position
                }
            };
            let (start, end) = (at(e.range.start), at(e.range.end));
            if end < place.start || place.end < start {
                return true;
            }
            // Nothing of the region is behind one without a width, so there
            // is only one side that an insertion can be meant for.
            if end == place.start && (start < end || left_out.width == 0) {
                Beside::is_kept(left_out.ahead, e.new_text.chars().next_back())
            } else {
                start == place.end
                    && start < end
                    && Beside::is_kept(left_out.behind, e.new_text.chars().next())
            }
        })
    }

    /// Whether any of the `ranges` of edits that are applied together overlap,
    /// with text left out of the region. Such edits are malformed. An editor
    /// that applies them all the same moves the later ones over what is behind
    /// them.
    pub(crate) fn is_unsafe_to_overlap(&self, mut ranges: Vec<Range>) -> bool {
        ranges.sort_by_key(|range| (range.start, range.end));
        !self.left_out_text().is_empty()
            && ranges.windows(2).any(|pair| pair[0].end > pair[1].start)
    }

    /// Whether the server's `range` does not tell on which side of a text left
    /// out it is: it has text on both, or is an insertion at its place.
    pub(crate) fn is_on_no_side(&self, range: Range) -> bool {
        self.left_out_text().iter().any(|left_out| {
            let place = Position::new(left_out.line, left_out.character);
            let is_inside = range.start < place && place < range.end;
            left_out.width > 0 && (is_inside || (range.start == place && place == range.end))
        })
    }

    /// Whether the host-translated `range` has text on both sides of one left
    /// out of the region: what the server took for one word, say.
    pub(crate) fn takes_in_left_out_text(&self, range: Range) -> bool {
        self.left_out_near(range)
            .any(|(_, place)| range.start < place.start && place.end < range.end)
    }

    /// Whether the host-translated `ranges` answer for the `caret` that the
    /// server was asked about: one of them has it. To the server both sides of a
    /// text left out are one place, so it can answer for a name on the other.
    pub(crate) fn answers_for(&self, caret: Position, ranges: &[Range]) -> bool {
        let mut ranges = ranges.iter();
        self.left_out_text().is_empty()
            || ranges.any(|range| (range.start..=range.end).contains(&caret))
    }

    /// Whether the host's `caret` is at a text left out, with the region's own
    /// on both sides.
    pub(crate) fn has_left_out_text_at(&self, caret: Position) -> bool {
        self.left_out_near(Range::new(caret, caret))
            .any(|(left_out, place)| {
                left_out.width > 0 && (place.start..=place.end).contains(&caret)
            })
    }

    /// Bring the host-translated `range` of a completion's own insertion to the
    /// side of a text left out that the `caret` is on. `false` if the insertion
    /// cannot be made there: its range takes such a text in, or is not around
    /// the caret, as LSP asks. An editor would then replace what is between the
    /// two. Without a caret an insertion at such a text has no known side.
    pub(crate) fn settle_at_caret(&self, range: &mut Range, caret: Option<Position>) -> bool {
        if self.left_out_text().is_empty() {
            return true;
        }
        if range.start == range.end
            && let Some((_, place)) = self.left_out_near(*range).find(|(_, place)| {
                place.start < place.end && (place.start..=place.end).contains(&range.start)
            })
        {
            match caret.filter(|&caret| caret == place.start || caret == place.end) {
                Some(caret) => *range = Range::new(caret, caret),
                None => return false,
            }
        }
        let is_around_caret = caret.is_none_or(|caret| (range.start..=range.end).contains(&caret));
        is_around_caret
            && self
                .left_out_near(*range)
                .all(|(_, place)| range.end <= place.start || place.end <= range.start)
    }

    /// The word around the host's `caret`, all of which an editor may replace
    /// with an item that has no range of its own. `None` if a text left out may
    /// be a part of it: the server, which has `virtual_content`, then completes
    /// another one, or the editor takes the text in.
    pub(crate) fn word_at(&self, caret: Position, virtual_content: &str) -> Option<Range> {
        let mut position = caret;
        translate_host_position_to_virtual(&mut position, self);
        let line = lsp_lines(virtual_content).nth(position.line as usize);
        let line = line.map_or("", |(line, _)| line);
        let (ahead, behind) = split_at_column(line, position.character).unwrap_or((line, ""));
        let word_width = |chars: &mut dyn Iterator<Item = char>| -> u32 {
            chars
                .take_while(|c| may_be_in_word(*c))
                .map(|c| c.len_utf16() as u32)
                .sum()
        };
        let width_ahead = word_width(&mut ahead.chars().rev());
        let width_behind = word_width(&mut behind.chars());
        let is_parted = self
            .left_out_near(Range::new(caret, caret))
            .any(|(left_out, place)| {
                if caret <= place.start {
                    return left_out.character.saturating_sub(position.character) <= width_behind;
                }
                let distance = position.character.saturating_sub(left_out.character);
                width_ahead > distance || (width_ahead == distance && left_out.ends_in_word)
            });
        let start = caret.character.saturating_sub(width_ahead);
        let end = caret.character.saturating_add(width_behind);
        let at = |character| Position::new(caret.line, character);
        (!is_parted).then_some(Range::new(at(start), at(end)))
    }

    /// Whether nothing of the region is in the host's `range`, at most text left
    /// out of it. A server may format the line around an empty range all the same.
    pub(crate) fn has_nothing_in(&self, mut range: Range) -> bool {
        translate_host_range_to_virtual(&mut range, self);
        range.start == range.end
    }

    /// The texts left out of the lines that the host's `range` is on, each with
    /// the host's range of it.
    fn left_out_near(&self, range: Range) -> impl Iterator<Item = (&LeftOutText, Range)> {
        let first_line = range.start.line.saturating_sub(self.line());
        let last_line = range.end.line.saturating_sub(self.line());
        let left_out = self.left_out_text();
        let first = left_out.partition_point(|left_out| left_out.line < first_line);
        // The width of what was left out inside a line so far.
        let mut shift = (first_line, 0u32);
        left_out[first..]
            .iter()
            .take_while(move |left_out| left_out.line <= last_line)
            .map(move |left_out| {
                let column = self.column_for_line(left_out.line);
                let (start, end) = if left_out.character == 0 {
                    // The line's column is the one behind it.
                    (column.saturating_sub(left_out.width), column)
                } else {
                    if shift.0 != left_out.line {
                        shift = (left_out.line, 0);
                    }
                    let start = column
                        .saturating_add(left_out.character)
                        .saturating_add(shift.1);
                    shift.1 = shift.1.saturating_add(left_out.width);
                    (start, start.saturating_add(left_out.width))
                };
                let line = self.line().saturating_add(left_out.line);
                let place = Range::new(Position::new(line, start), Position::new(line, end));
                (left_out, place)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::nested_fence;
    use super::super::region_replacement::region_replacement;
    use super::super::translation::translate_virtual_range_to_host;
    use super::super::virtual_uri::VirtualDocumentUri;
    use super::super::workspace_edit::{
        RegionEditRefusal, place_text_edits_in_region, region_host_end,
        transform_workspace_edit_into_region,
    };
    use super::*;
    use crate::language::injection::marked_region::marked_region;
    use crate::text::edit::apply_text_edits;
    use proptest::prelude::*;
    use rstest::rstest;
    use tower_lsp_server::ls_types::{Uri, WorkspaceEdit};

    fn edit(start: (u32, u32), end: (u32, u32), new_text: &str) -> TextEdit {
        TextEdit {
            range: Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1)),
            new_text: new_text.to_string(),
        }
    }

    /// The host of `marked` after a server's `edits` of its region.
    fn host_after(marked: &str, edits: &[TextEdit]) -> Result<String, RegionEditRefusal> {
        let (host, region) = marked_region(marked);
        let offset = RegionOffset::of(&region);
        let region_end = region_host_end(&region.virtual_content, &offset);
        let mut edits = edits.to_vec();
        for e in &mut edits {
            translate_virtual_range_to_host(&mut e.range, &offset);
        }
        place_text_edits_in_region(&mut edits, &offset, region_end)?;
        Ok(apply_text_edits(&host, &edits))
    }

    /// The region is `echo    y  z`.
    const RECIPE: &str = "a:\n\t«echo  ‹$(T)›  y  z»\n";

    #[rstest]
    #[case::ahead(RECIPE, (0, 0), (0, 4), "ls", "a:\n\tls  $(T)  y  z\n")]
    #[case::behind(RECIPE, (0, 9), (0, 11), " ", "a:\n\techo  $(T)  y z\n")]
    #[case::up_to_it(RECIPE, (0, 4), (0, 6), " ", "a:\n\techo $(T)  y  z\n")]
    #[case::from_it_on(RECIPE, (0, 6), (0, 8), " ", "a:\n\techo  $(T) y  z\n")]
    #[case::a_word_ahead("«foo‹$x› b»", (0, 0), (0, 3), "qux", "qux$x b")]
    #[case::between_two("«a ‹$x› bb ‹$y› c»", (0, 3), (0, 5), "dd", "a $x dd $y c")]
    #[case::lines_ahead("''«\na\nb\nc ‹$x›»''", (1, 0), (2, 1), "d\ne", "''\nd\ne\nc $x''")]
    #[case::a_word_behind("«a ‹$x›foo»", (0, 2), (0, 5), "qux", "a $xqux")]
    #[case::inserted_ahead_of_one_behind_all("«cd fo‹$x›»", (0, 5), (0, 5), "o", "cd foo$x")]
    #[case::on_a_line_without_one("''«\n a ‹$x› b\n  c»''", (2, 0), (2, 2), "", "''\n a $x b\nc''")]
    #[case::ahead_on_a_later_line("''«\n a ‹$x› b»''", (1, 1), (1, 2), "cc", "''\n cc $x b''")]
    #[case::a_line_added_ahead("''«\n a ‹$x› b»''", (1, 0), (1, 0), "x\n", "''\nx\n a $x b''")]
    fn an_edit_on_one_side_is_applied(
        #[case] marked: &str,
        #[case] start: (u32, u32),
        #[case] end: (u32, u32),
        #[case] new_text: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            host_after(marked, &[edit(start, end, new_text)]).as_deref(),
            Ok(expected)
        );
    }

    #[rstest]
    #[case::the_whole_text(RECIPE, (0, 0), (0, 12), "echo y z")]
    #[case::the_space_around_it(RECIPE, (0, 5), (0, 8), "")]
    #[case::one_that_changes_nothing(RECIPE, (0, 5), (0, 7), "  ")]
    #[case::inserted_at_it(RECIPE, (0, 6), (0, 6), "x")]
    #[case::the_space_behind_it("«‹$(CC)›  -c»", (0, 0), (0, 2), "")]
    #[case::the_space_and_text_behind_it("«‹$(CC)›  -c»", (0, 0), (0, 4), "-c")]
    #[case::the_space_ahead_of_it("«echo  ‹$(T)›»", (0, 0), (0, 6), "echo")]
    #[case::a_space_put_behind_it("«‹$(T)›x»", (0, 0), (0, 1), " x")]
    #[case::a_line_break_ahead_of_it("«a ‹$x› b»", (0, 1), (0, 2), "\n")]
    // Whitespace of its own keeps it apart from other text, not from a line.
    #[case::the_text_between_it_and_a_line_break("«foo\nbar‹ $x›»", (1, 0), (1, 3), "")]
    #[case::a_line_break_ahead_of_its_whitespace("«a‹ # b ›c»", (0, 0), (0, 1), "b\n")]
    #[case::inserted_between_two_halves_of_a_word("«fo‹$x›o»", (0, 2), (0, 2), "x")]
    #[case::the_line_break_behind_it("''«\na ‹$x›\nb»''", (1, 2), (2, 0), " ")]
    #[case::behind_the_end_of_its_line("''«\na ‹$x›\nb»''", (1, 9), (1, 9), "c")]
    #[case::a_line_it_is_on("''«\na ‹$x› b\nc»''", (1, 0), (2, 0), "")]
    #[case::a_later_line_it_opens("''«\na\n‹$x› b»''", (1, 0), (2, 2), "a\nb")]
    fn an_edit_across_or_at_a_left_out_text_is_refused(
        #[case] marked: &str,
        #[case] start: (u32, u32),
        #[case] end: (u32, u32),
        #[case] new_text: &str,
    ) {
        assert_eq!(
            host_after(marked, &[edit(start, end, new_text)]),
            Err(RegionEditRefusal::TouchesLeftOutText)
        );
    }

    #[test]
    fn one_edit_that_is_refused_takes_the_others_with_it() {
        let edits = [edit((0, 5), (0, 8), ""), edit((0, 10), (0, 11), "")];
        assert_eq!(
            host_after(RECIPE, &edits),
            Err(RegionEditRefusal::TouchesLeftOutText)
        );
    }

    #[test]
    fn a_selection_of_text_left_out_alone_has_nothing_of_the_region() {
        let (_, region) = marked_region("«echo  ‹$(T)›  y»");
        let offset = RegionOffset::of(&region);
        let has_nothing_in = |start, end| {
            offset.has_nothing_in(Range::new(Position::new(0, start), Position::new(0, end)))
        };
        assert!(has_nothing_in(6, 10));
        assert!(has_nothing_in(7, 9));
        assert!(!has_nothing_in(5, 9));
        assert!(!has_nothing_in(7, 11));
    }

    /// The text left out behind all others can go on over lines.
    #[test]
    fn a_selection_of_text_left_out_at_the_end_has_nothing_of_the_region() {
        let (_, region) = marked_region("«echo ‹$(T\nU)›»");
        let offset = RegionOffset::of(&region);
        let has_nothing_in =
            |start: (u32, u32), end: (u32, u32)| offset.has_nothing_in(edit(start, end, "").range);
        assert!(has_nothing_in((0, 5), (0, 8)));
        assert!(has_nothing_in((0, 7), (1, 2)));
        assert!(has_nothing_in((1, 0), (1, 1)));
        assert!(!has_nothing_in((0, 4), (0, 8)));
    }

    #[rstest]
    #[case::overlapping([edit((0, 0), (0, 5), "x"), edit((0, 2), (0, 5), "")])]
    #[case::twice([edit((0, 0), (0, 4), "x"), edit((0, 0), (0, 4), "x")])]
    fn overlapping_edits_are_refused(#[case] edits: [TextEdit; 2]) {
        assert_eq!(
            host_after(RECIPE, &edits),
            Err(RegionEditRefusal::TouchesLeftOutText)
        );
    }

    /// The arrays of a `WorkspaceEdit` apply one after another.
    #[test]
    fn an_edit_that_counts_on_an_earlier_array_is_refused() {
        let (_, region) = marked_region(RECIPE);
        let offset = RegionOffset::of(&region);
        let region_end = region_host_end(&region.virtual_content, &offset);
        let host: Uri = "file:///Makefile".parse().unwrap();
        let block = VirtualDocumentUri::new(&host, "test", "region").to_uri_string();
        let result = |arrays: &[Vec<TextEdit>]| {
            let changes: Vec<_> = arrays
                .iter()
                .map(
                    |edits| serde_json::json!({ "textDocument": { "uri": block }, "edits": edits }),
                )
                .collect();
            let mut edit: WorkspaceEdit =
                serde_json::from_value(serde_json::json!({ "documentChanges": changes })).unwrap();
            transform_workspace_edit_into_region(&mut edit, &block, &host, &offset, region_end)
        };
        let shorter = vec![edit((0, 0), (0, 4), "ls")];
        assert_eq!(result(std::slice::from_ref(&shorter)), Ok(()));
        assert_eq!(result(&[shorter.clone(), vec![]]), Ok(()));
        assert_eq!(
            result(&[shorter, vec![edit((0, 3), (0, 4), "z")]]),
            Err(RegionEditRefusal::TouchesLeftOutText)
        );
    }

    /// Beside a file operation, the block's own are not placed as one array.
    #[test]
    fn overlapping_edits_beside_a_file_operation_are_refused() {
        let (_, region) = marked_region("«abcd‹$(T)›ef»");
        let offset = RegionOffset::of(&region);
        let region_end = region_host_end(&region.virtual_content, &offset);
        let host: Uri = "file:///Makefile".parse().unwrap();
        let block = VirtualDocumentUri::new(&host, "test", "region").to_uri_string();
        let result = |second: (u32, u32)| {
            let edits = [edit((0, 0), (0, 3), "x"), edit(second, (0, 4), "x")];
            let mut edit: WorkspaceEdit =
                serde_json::from_value(serde_json::json!({ "documentChanges": [
                    { "kind": "create", "uri": "file:///other" },
                    { "textDocument": { "uri": block }, "edits": edits },
                ] }))
                .unwrap();
            transform_workspace_edit_into_region(&mut edit, &block, &host, &offset, region_end)
        };
        assert_eq!(result((0, 1)), Err(RegionEditRefusal::TouchesLeftOutText));
        assert_eq!(result((0, 3)), Ok(()));
    }

    /// Such edits are relayed as they come, so nothing else looks at them.
    #[rstest]
    #[case::overlapping((0, 1), Err(RegionEditRefusal::TouchesLeftOutText))]
    #[case::side_by_side((0, 3), Ok(()))]
    fn overlapping_edits_addressed_to_the_host_are_refused(
        #[case] second: (u32, u32),
        #[case] expected: Result<(), RegionEditRefusal>,
        #[values("changes", "documentChanges")] held_in: &str,
    ) {
        let (_, region) = marked_region("«abcd‹$(T)›ef»");
        let offset = RegionOffset::of(&region);
        let region_end = region_host_end(&region.virtual_content, &offset);
        let host: Uri = "file:///Makefile".parse().unwrap();
        let block = VirtualDocumentUri::new(&host, "test", "region").to_uri_string();
        let edits = [edit((0, 0), (0, 3), "x"), edit(second, (0, 4), "x")];
        let held = match held_in {
            "changes" => serde_json::json!({ host.as_str(): edits }),
            _ => serde_json::json!([{ "textDocument": { "uri": host }, "edits": edits }]),
        };
        let mut edit: WorkspaceEdit =
            serde_json::from_value(serde_json::json!({ held_in: held })).unwrap();
        assert_eq!(
            transform_workspace_edit_into_region(&mut edit, &block, &host, &offset, region_end),
            expected
        );
    }

    /// Characters that nothing but text left out has, the last one whitespace.
    fn is_left_out(c: char) -> bool {
        ('①'..='⑪').contains(&c) || c == '🄰' || c == '\u{2003}'
    }

    /// A region of a few lines, and the texts left out of it, in order.
    fn marked_text() -> impl Strategy<Value = String> {
        let own = |text| Ok::<_, [&str; 2]>(text);
        let piece = prop_oneof![
            4 => prop::sample::select(vec!["a", "é𠮷", " ", "  ", "\t", "b c"]).prop_map(own),
            1 => prop::sample::select(vec!["\n", "\r\n"]).prop_map(own),
            3 => prop::sample::select(vec![["", ""], ["", "🄰"], ["\u{2003}", ""], ["", "\u{2003}"]])
                .prop_map(Err),
        ];
        (
            prop::sample::select(vec!["", "x\n\t", "é = ''"]),
            prop::collection::vec(piece, 1..12),
            prop::sample::select(vec!["", "\n", "''; y\n"]),
        )
            .prop_map(|(ahead, pieces, behind)| {
                let mut numbers = '①'..='⑪';
                let mut marked = format!("{ahead}«");
                for piece in pieces {
                    match piece {
                        Ok(text) => marked.push_str(text),
                        Err([before, after]) => {
                            let number = numbers.next().expect("no more than eleven pieces");
                            marked.push_str(&format!("‹{before}{number}{after}›"));
                        }
                    }
                }
                format!("{marked}»{behind}")
            })
    }

    /// Where an edit starts, by place in the text, how many places it covers
    /// and its new text.
    type Cut = (prop::sample::Index, usize, String);

    fn cuts() -> impl Strategy<Value = Vec<Cut>> {
        prop::collection::vec(
            (any::<prop::sample::Index>(), 0usize..4, "[ab \n]{0,3}"),
            1..4,
        )
    }

    /// The `cuts` that do not overlap an earlier one, as edits of `text`.
    fn edits_of(text: &str, mut cuts: Vec<Cut>) -> Vec<TextEdit> {
        let places: Vec<usize> = text
            .char_indices()
            .map(|(at, _)| at)
            .chain([text.len()])
            .filter(|&at| !(text[..at].ends_with('\r') && text[at..].starts_with('\n')))
            .collect();
        let mapper = crate::text::PositionMapper::new(text);
        let position = |place: usize| mapper.byte_to_position(places[place]).unwrap();
        cuts.sort_by_key(|(start, ..)| start.index(places.len()));
        let mut covered_until = 0;
        let mut edits = Vec::new();
        for (start, length, new_text) in cuts {
            let start = start.index(places.len());
            if start < covered_until {
                continue;
            }
            let end = (start + length).min(places.len() - 1);
            covered_until = end + 1;
            edits.push(TextEdit {
                range: Range::new(position(start), position(end)),
                new_text,
            });
        }
        edits
    }

    fn left_out(host: &str) -> String {
        host.chars().filter(|c| is_left_out(*c)).collect()
    }

    /// What stands on the two sides of each character left out. The start of the
    /// host is that of a line, as behind a line break. Beside whitespace only
    /// a line break matters.
    fn neighbours(host: &str) -> Vec<Option<Beside>> {
        let chars: Vec<char> = host.chars().collect();
        let mut kinds = Vec::new();
        for (index, own) in chars.iter().enumerate().filter(|(_, c)| is_left_out(**c)) {
            let ahead = Some(index.checked_sub(1).map_or('\n', |index| chars[index]));
            let behind = chars.get(index + 1).copied();
            kinds.extend([ahead, behind].map(|c| {
                c.map(Beside::of)
                    .filter(|kind| !own.is_whitespace() || *kind == Beside::LineBreak)
            }));
        }
        kinds
    }

    #[rstest]
    #[case::the_space_ahead_of_it("cmd« foo ‹$(T)›»", "")]
    #[case::the_text_ahead_of_it("x «foo‹$(T)›»", "")]
    fn a_region_with_text_left_out_behind_it_is_not_emptied(
        #[case] marked: &str,
        #[case] formatted: &str,
    ) {
        let (host, region) = marked_region(marked);
        assert_eq!(
            region_replacement(&host, &region, formatted),
            Err(RegionEditRefusal::TouchesLeftOutText)
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1000))]

        /// Whatever edits a server sends, the text left out is in the host
        /// afterwards, unchanged and in order, and between the same texts as
        /// far as the server can have meant them. Only edits at such a text are
        /// refused for it.
        #[test]
        fn placed_edits_do_in_the_host_what_they_do_in_the_region(
            marked in marked_text(),
            cuts in cuts(),
        ) {
            let (host, region) = marked_region(&marked);
            let text = &region.virtual_content;
            prop_assume!(region.contiguous && !text.is_empty());
            let edits = edits_of(text, cuts);
            match host_after(&marked, &edits) {
                Ok(after) => {
                    prop_assert_eq!(left_out(&after), left_out(&host));
                    prop_assert_eq!(neighbours(&after), neighbours(&host));
                    let range = region.region.byte_range.clone();
                    let shown: String = after[range.start..after.len() - (host.len() - range.end)]
                        .chars()
                        .filter(|c| !is_left_out(*c))
                        .collect();
                    prop_assert_eq!(shown, apply_text_edits(text, &edits));
                }
                Err(RegionEditRefusal::TouchesLeftOutText) => {
                    let is_touched = region.left_out.iter().any(|left_out| {
                        let place = Position::new(left_out.line, left_out.character);
                        edits
                            .iter()
                            .any(|e| (e.range.start..=e.range.end).contains(&place))
                    });
                    prop_assert!(is_touched, "{:?} of {:?}", edits, region.left_out);
                }
                Err(_) => {}
            }
        }

        /// The prefixes of a fence in quotes and lists are none of it: its edits
        /// go by the rules for line prefixes alone.
        #[test]
        fn a_fence_in_a_container_has_no_text_left_out(
            (container, lines) in nested_fence::document(),
            line_break in prop::sample::select(vec!["\n", "\r\n", "\r"]),
        ) {
            let host = nested_fence::host_of(&container, &lines, line_break);
            if let Some(region) = nested_fence::resolve(&host) {
                prop_assert!(region.contiguous, "{host:?}");
                prop_assert_eq!(region.left_out, [], "{:?}", host);
            }
        }

        /// The same for a pipeline's answer, one text for the whole region. But
        /// text that ends in whitespace and opens a line is a prefix, which an
        /// empty line gets without that.
        #[test]
        fn a_replaced_region_keeps_the_text_left_out(marked in marked_text(), cuts in cuts()) {
            let (host, region) = marked_region(&marked);
            let text = &region.virtual_content;
            prop_assume!(region.contiguous && !text.is_empty());
            let formatted = apply_text_edits(text, &edits_of(text, cuts));
            if let Ok(Some(edit)) = region_replacement(&host, &region, &formatted) {
                let trim_lines = |text: &str| text.replace("\u{2003}\r", "\r").replace("\u{2003}\n", "\n");
                let after = trim_lines(&apply_text_edits(&host, &[edit]));
                let host = trim_lines(&host);
                prop_assert_eq!(left_out(&after), left_out(&host));
                prop_assert_eq!(neighbours(&after), neighbours(&host));
            }
        }
    }
}
