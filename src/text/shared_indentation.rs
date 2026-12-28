//! Keep the indentation that the lines of an injection region share through
//! formatting.
//!
//! A region that opens in the middle of a host line, after a delimiter (YAML's
//! `|`, a `<script>` tag, Nix's `''`), has the indentation of its lines in its
//! text. It places the block in the host, and may be what holds the block
//! together, but a formatter lays the text out from column 0. A region that
//! opens at the start of a line (a Markdown fence) says nothing of the kind:
//! an indentation there is the text's own, and the formatter's to remove.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use super::lsp_lines;

/// Which lines of a formatted text the formatter had a say in.
pub(crate) enum FormattedLines<'a> {
    /// All of them.
    All,
    /// Those the function picks: it is given where a line starts and where its
    /// text does. The others stand as they stood. Of lines without text only
    /// one with blanks is asked for: what is typed next goes there.
    Some(&'a dyn Fn(Range<usize>) -> bool),
}

/// The token that blanks at a line's start are text of, such as a string that
/// goes on over the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndentationOwner {
    /// Where the token is in the text, or the part of it the blanks are in.
    pub(crate) bytes: Range<usize>,
    /// Whether the grammar lets the token stand anywhere, as it does comments.
    pub(crate) is_extra: bool,
}

/// What the tree of a text has at the start of one of its lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LinePlace {
    /// Lines with the same number open with nodes of one kind in one parent,
    /// which code that is laid out has on one column.
    pub(crate) peers: Option<usize>,
    /// Whether the node is one of the text's outermost.
    pub(crate) is_outermost: bool,
    /// The line that the node opens on whose last sign, such as a bracket, this
    /// line begins with.
    pub(crate) closes: Option<usize>,
    pub(crate) opens_with_a_comment: bool,
    /// Whether some code starts on the line, be it behind a comment.
    pub(crate) has_code: bool,
    /// The innermost node that goes on over this line's start and has a comment
    /// right ahead of it.
    pub(crate) behind_a_comment: Option<Range<usize>>,
}

/// What a grammar tells about the lines of a text.
pub(crate) struct LineSyntax {
    /// The owner of each indentation that was asked for. One between two tokens
    /// has none.
    pub(crate) owners: Vec<Option<IndentationOwner>>,
    /// For each line of the text.
    pub(crate) places: Vec<LinePlace>,
}

/// Reads the given text, and finds the owners of the indentations in the given
/// ranges, which are in text order and each at a line's start. `None` when that
/// is not known, for want of the text's grammar or of time.
pub(crate) type ReadSyntax<'a> = &'a dyn Fn(&str, &[Range<usize>]) -> Option<LineSyntax>;

/// Why a formatted text cannot be given its indentation back safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndentationLost {
    /// The edits do not make a text.
    EditsOverlap,
    /// Text on the delimiter's line changed, which may not be code.
    DelimiterLineChanged,
    /// The first line can set the indentation of the block.
    FirstLineDeeper,
    /// The formatter took the text for unfinished.
    TextFinished,
    /// A line looks as before, and nothing tells whether it was laid out.
    MayBeUntouched,
    /// Code behind a comment looks as before, and nothing tells whether the
    /// comment has the formatter ignore it.
    MayBeIgnored,
}

impl std::fmt::Display for IndentationLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::EditsOverlap => "the edits overlap or are reversed",
            Self::DelimiterLineChanged => "text on the line the block opens on changed",
            Self::FirstLineDeeper => {
                "the first line of the block is indented more than others, and was not before"
            }
            Self::TextFinished => {
                "lines that were left alone end with one of them once more (an indented heredoc?)"
            }
            Self::MayBeUntouched => {
                "a line may be part of a string that the formatter left alone (without a parser \
                 for the language, or when parsing takes too long, that is not known)"
            }
            Self::MayBeIgnored => {
                "code behind a comment may be what the comment tells the formatter to ignore"
            }
        })
    }
}

/// The spaces and tabs that all lines of text of `region` begin with, but for
/// the first one, which goes on behind `ahead` on a line of the host's. Where
/// `ahead` is indentation, that line counts as well, `ahead` included. `None`
/// when they share none, or when the region opens at a line's start.
pub(crate) fn shared_indentation<'a>(region: &'a str, ahead: &str) -> Option<&'a str> {
    if ahead.is_empty() {
        return None;
    }
    let shared = common_indentation(later_lines(region))?;
    let shared = if is_blank(ahead) {
        &shared[..common_len(shared, ahead)]
    } else {
        shared
    };
    (!shared.is_empty()).then_some(shared)
}

/// `formatted`, a new text for the region `original`, with the
/// [`shared_indentation`] of its lines given back where the formatter took it
/// off. What the formatter changed relative to it stays.
///
/// - **When every line still has it**, nothing was taken off.
/// - **Otherwise** the formatter laid the text out from a column of its own,
///   and every line it had a say in is moved from there. A line that belongs
///   to a token it left alone, such as the rest of a string, was not laid out
///   and stays. So does code that it was told to ignore.
/// - **The first line** behind a delimiter is the delimiter's: YAML's `|-`
///   leaves the `-` in the region, and a comment there needs its space.
///
/// Refused, because the host could read the block otherwise:
///
/// - text of the first line that changed;
/// - a first line of text that was among the least indented and is not any
///   more: it can set the indentation of the block;
/// - a line on a column of before, when neither the grammar nor the token it
///   belongs to tells whether it was left alone;
/// - code behind a comment that looks as before, when nothing around it tells
///   whether the comment has the formatter ignore it;
/// - lines left alone of which one comes again behind them. The formatter then
///   took the text for unfinished: the end of a heredoc is no end to it when
///   indented, and it writes another one.
pub(crate) fn restore_shared_indentation(
    original: &str,
    ahead: &str,
    formatted: &str,
    lines: &FormattedLines<'_>,
    read_syntax: ReadSyntax<'_>,
) -> Result<String, IndentationLost> {
    let Some(shared) = shared_indentation(original, ahead) else {
        return Ok(formatted.to_string());
    };
    if formatted == original {
        return Ok(formatted.to_string());
    }
    let behind_a_delimiter = !is_blank(ahead);
    let (original_first, original_break) = first_line(original);
    let (first, first_break) = first_line(formatted);
    if behind_a_delimiter && first.trim() != original_first.trim() {
        return Err(IndentationLost::DelimiterLineChanged);
    }
    if is_blank_text(formatted) {
        return Ok(formatted.to_string());
    }
    let mut later = Vec::new();
    let mut is_behind_text = false;
    let mut start = first.len() + first_break.len();
    for (text, line_break) in lsp_lines(formatted).skip(1) {
        let indentation = start..start + indentation_of(text).len();
        let is_the_formatters = match lines {
            FormattedLines::All => !is_blank(text),
            // YAML allows no blank line ahead of the text that is deeper than it.
            FormattedLines::Some(is_one) => {
                !text.is_empty()
                    && (is_behind_text || !is_blank(text))
                    && is_one(indentation.clone())
            }
        };
        is_behind_text |= !is_blank(text);
        start += text.len() + line_break.len();
        later.push(Line {
            text,
            line_break,
            indentation,
            moves: is_the_formatters,
        });
    }
    if later
        .iter()
        .any(|line| line.moves && !line.text.starts_with(shared))
    {
        if repeats_a_line_left_alone(original, formatted, shared) {
            return Err(IndentationLost::TextFinished);
        }
        keep_untouched_lines(original, formatted, shared, &mut later, read_syntax)?;
    } else {
        later.iter_mut().for_each(|line| line.moves = false);
    }

    // Where a formatter keeps some indentation of its own on all lines, such
    // as tabs for the spaces, that takes the place of the shared one. A part of
    // the text does not tell.
    let from = match lines {
        FormattedLines::All if behind_a_delimiter => {
            common_indentation(later.iter().filter(|line| line.moves).map(|line| line.text))
                .unwrap_or_default()
        }
        _ => "",
    };
    let moved = later.iter().filter(|line| line.moves).count();
    let mut restored = String::with_capacity(formatted.len() + moved * shared.len());
    if behind_a_delimiter {
        restored.push_str(original_first);
        // Its line break is the host's as well.
        restored.push_str(if first_break.is_empty() {
            ""
        } else {
            original_break
        });
    } else {
        restored.push_str(first);
        restored.push_str(first_break);
    }
    for line in &later {
        if line.moves {
            restored.push_str(shared);
            restored.push_str(&line.text[from.len()..]);
        } else {
            restored.push_str(line.text);
        }
        restored.push_str(line.line_break);
    }

    let keeps_the_block = later_lines(&restored).all(|line| line.starts_with(shared))
        && (!behind_a_delimiter
            || !opens_least_indented(original)
            || opens_least_indented(&restored));
    keeps_the_block
        .then_some(restored)
        .ok_or(IndentationLost::FirstLineDeeper)
}

/// A line of a formatted text behind the first one.
struct Line<'a> {
    text: &'a str,
    line_break: &'a str,
    /// Where its indentation is in the formatted text.
    indentation: Range<usize>,
    /// Whether it is given the shared indentation.
    moves: bool,
}

/// Leave the `lines` where they are that the formatter left alone, for a token
/// owns them or it was told to ignore them: they have their indentation still.
///
/// A token that is in `original` as it stands was left alone, but for one that
/// opens a line on the very column it had there: it may have been moved as a
/// whole. Comments are, by most formatters. For any other token, and for one
/// whose text changed, nothing tells about a line on a column of before.
fn keep_untouched_lines(
    original: &str,
    formatted: &str,
    shared: &str,
    lines: &mut [Line<'_>],
    read_syntax: ReadSyntax<'_>,
) -> Result<(), IndentationLost> {
    let candidates: Vec<usize> = (0..lines.len())
        .filter(|&index| lines[index].moves && lines[index].text.starts_with(shared))
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let indentations: Vec<_> = candidates
        .iter()
        .map(|&index| lines[index].indentation.clone())
        .collect();
    // What the formatter laid out anew can be on a column of before by chance,
    // but not on another one if it left the line alone.
    let columns_before: HashSet<_> = lsp_lines(original)
        .skip(1)
        .map(|(line, _)| indentation_of(line))
        .collect();
    let is_on_an_old_column =
        |index: usize| columns_before.contains(indentation_of(lines[index].text));

    let Some(syntax) = read_syntax(formatted, &indentations) else {
        return if candidates.iter().any(|&index| is_on_an_old_column(index)) {
            Err(IndentationLost::MayBeUntouched)
        } else {
            Ok(())
        };
    };
    let joints_before = line_joints(original);
    let after: Vec<_> = lsp_lines(formatted).map(|(text, _)| text).collect();
    let mut left_alone = Vec::new();
    let mut tokens = TokensBefore::new(original);
    let mut last: Option<(Range<usize>, TokenBefore)> = None;
    for (index, owner) in candidates.into_iter().zip(syntax.owners) {
        let Some(owner) = owner else { continue };
        let before = match &last {
            Some((bytes, before)) if *bytes == owner.bytes => *before,
            _ => tokens
                .find(formatted, &owner.bytes, shared)
                .ok_or(IndentationLost::MayBeUntouched)?,
        };
        last = Some((owner.bytes, before));
        match before {
            TokenBefore::Same => left_alone.push(index),
            // `lines` begins with the second line of the text.
            TokenBefore::Blank
                if joints_before.contains(&joint(after[index], after[index + 1])) =>
            {
                left_alone.push(index);
            }
            TokenBefore::SameColumn | TokenBefore::Changed | TokenBefore::Blank
                if !owner.is_extra && is_on_an_old_column(index) =>
            {
                return Err(IndentationLost::MayBeUntouched);
            }
            TokenBefore::SameColumn | TokenBefore::Changed | TokenBefore::Blank => {}
        }
    }
    for &index in &left_alone {
        lines[index].moves = false;
    }
    keep_ignored_code(
        (original, formatted),
        shared,
        lines,
        &left_alone,
        &syntax.places,
        &mut tokens,
    )
}

/// Leave the runs of `lines` where they are that the formatter was told to
/// ignore: their text came back as it was, indentation included, while the code
/// around them lost its own. The line that an ignored node opens on may have
/// been laid out all the same.
///
/// Code that was indented by just as much looks the same. Its layout tells: laid
/// out, nodes of one kind next to each other are on one column, and a closing
/// bracket is not between the column of its opening line and that of the lines
/// within. Where neither says anything, a run without a comment was laid out,
/// for what to ignore is said in one.
fn keep_ignored_code(
    texts: (&str, &str),
    shared: &str,
    lines: &mut [Line<'_>],
    tokens_left_alone: &[usize],
    places: &[LinePlace],
    tokens: &mut TokensBefore,
) -> Result<(), IndentationLost> {
    let (original, formatted) = texts;
    let lines_before: Vec<_> = lsp_lines(original)
        .map(|(line, _)| line.trim_end())
        .collect();
    let mut occurrences: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, line) in lines_before.iter().enumerate().skip(1) {
        occurrences.entry(line).or_default().push(index);
    }
    let is_as_before: Vec<bool> = lines
        .iter()
        .map(|line| {
            line.moves
                && line.text.starts_with(shared)
                && occurrences.contains_key(line.text.trim_end())
        })
        .collect();
    // `lines` begins with the second line of the text.
    let place = |index: usize| &places[index + 1];
    let column = |index: usize| indentation_of(lines[index].text);
    let is_laid_out = |index: usize| lines[index].moves && !is_as_before[index];

    let mut columns_of_peers: HashMap<usize, HashSet<&str>> = HashMap::new();
    let mut outermost_columns = HashSet::new();
    for index in (0..lines.len()).filter(|&index| is_laid_out(index)) {
        if let Some(peers) = place(index).peers {
            let columns = columns_of_peers.entry(peers).or_default();
            columns.insert(column(index));
        }
        if place(index).is_outermost {
            outermost_columns.insert(column(index));
        }
    }
    // The columns of the line behind each one, blank ones left out.
    let mut next_columns = vec![""; lines.len()];
    for index in (1..lines.len()).rev() {
        next_columns[index - 1] = if is_blank(lines[index].text) {
            next_columns[index]
        } else {
            column(index)
        };
    }
    // The column of the line that opens what this one closes, and that of the
    // first line within. Where a sign opens that line, as in `? {`, what is
    // behind it can be closed on a column of its own.
    let opening_and_body = |index: usize| {
        let opening = place(index).closes?.checked_sub(1)?;
        (is_laid_out(opening) && place(opening).peers.is_some())
            .then(|| (column(opening), next_columns[opening]))
    };

    let mut ignored = Vec::new();
    let mut row_budget = ROW_BUDGET;
    let mut spend = |steps| {
        row_budget = usize::checked_sub(row_budget, steps).ok_or(IndentationLost::MayBeIgnored)?;
        Ok(())
    };
    let mut next = 0;
    while next < lines.len() {
        if !is_as_before[next] {
            next += 1;
            continue;
        }
        // The lines of a run were in a row before as well.
        let first = next;
        let first_before = &occurrences[lines[first].text.trim_end()];
        spend(first_before.len())?;
        let mut last_before = first_before.clone();
        next += 1;
        while next < lines.len()
            && (is_as_before[next]
                || is_blank(lines[next].text)
                || tokens_left_alone.binary_search(&next).is_ok())
        {
            spend(last_before.len())?;
            let line_now = lines[next].text.trim_end();
            last_before.retain_mut(|line| {
                *line += 1;
                lines_before.get(*line) == Some(&line_now)
            });
            if last_before.is_empty() {
                break;
            }
            next += 1;
        }
        let run = || (first..next).filter(|&index| is_as_before[index]);
        // Comments alone are nothing to ignore.
        if !run().any(|index| place(index).has_code) {
            continue;
        }

        let mut looks_left_alone = false;
        let mut looks_laid_out = false;
        for index in run() {
            if let Some((opening, body)) = opening_and_body(index) {
                let closing = column(index);
                looks_laid_out |= closing == opening;
                looks_left_alone |=
                    closing != opening && closing != body && body.starts_with(closing);
            }
            let peers = place(index).peers;
            if let Some(columns) = peers.and_then(|peers| columns_of_peers.get(&peers)) {
                looks_laid_out |= columns.contains(column(index));
                looks_left_alone |= columns.iter().any(|other| *other != column(index));
            }
        }
        if looks_laid_out && !looks_left_alone {
            continue;
        }
        if !looks_left_alone || looks_laid_out {
            let mut is_behind_a_comment = run().any(|index| place(index).opens_with_a_comment);
            let mut last_node = None;
            for node in run().filter_map(|index| place(index).behind_a_comment.as_ref()) {
                if !is_behind_a_comment && last_node.replace(node) != Some(node) {
                    let before = tokens
                        .find(formatted, node, shared)
                        .ok_or(IndentationLost::MayBeIgnored)?;
                    is_behind_a_comment = !matches!(before, TokenBefore::Changed);
                }
            }
            if !is_behind_a_comment {
                continue;
            }
            // The outermost nodes of any kind are on one column.
            let is_beside_the_outermost = !outermost_columns.is_empty()
                && run().any(|index| {
                    place(index).is_outermost && !outermost_columns.contains(column(index))
                });
            if looks_laid_out || !is_beside_the_outermost {
                return Err(IndentationLost::MayBeIgnored);
            }
        }
        ignored.extend(run());
    }
    for index in ignored {
        lines[index].moves = false;
    }
    Ok(())
}

/// How a token of a formatted text was in the original.
#[derive(Clone, Copy)]
enum TokenBefore {
    /// It was there as it is.
    Same,
    /// So it was, and it opened a line on the column where it opens one now.
    SameColumn,
    /// It is not there.
    Changed,
    /// It has nothing but blanks to know it by.
    Blank,
}

/// How many bytes to go through for the tokens of one text: about a second's
/// worth. Thousands of comments that all changed take as many whole searches.
const SEARCH_BUDGET: usize = 1 << 30;

/// How many lines to compare for the runs of one text that were in a row before:
/// much less than a second's worth. Thousands of lines that are all the same
/// can each be any of the others.
const ROW_BUDGET: usize = 1 << 24;

/// Looks tokens up in an original text. Line breaks and blanks at a line's end
/// make no difference.
struct TokensBefore {
    original: String,
    /// Where the last token was: the next one is likely behind it.
    cursor: usize,
    budget: usize,
}

impl TokensBefore {
    fn new(original: &str) -> Self {
        Self {
            original: comparable(original),
            cursor: 0,
            budget: SEARCH_BUDGET,
        }
    }

    /// `None` when the budget is spent.
    fn find(&mut self, formatted: &str, bytes: &Range<usize>, shared: &str) -> Option<TokenBefore> {
        let mut token = comparable(&formatted[bytes.clone()]);
        if token.trim().is_empty() {
            return Some(TokenBefore::Blank);
        }
        let line_start = formatted[..bytes.start]
            .rfind(['\n', '\r'])
            .map_or(0, |line_break| line_break + 1);
        let ahead = &formatted[line_start..bytes.start];
        if ahead.is_empty() && bytes.start > 0 && token.starts_with([' ', '\t']) {
            // It has the line's indentation in it, all of which counts.
            token.insert(0, '\n');
        }
        let found = match self.original[self.cursor..].find(&token) {
            Some(at) => {
                self.budget = self.budget.checked_sub(at)?;
                self.cursor + at
            }
            None => {
                self.budget = self.budget.checked_sub(self.original.len())?;
                match self.original.find(&token) {
                    Some(at) => at,
                    None => return Some(TokenBefore::Changed),
                }
            }
        };
        // The same token can come again.
        self.cursor = found + token.chars().next().map_or(0, char::len_utf8);
        let opens_a_line = !ahead.is_empty() && is_blank(ahead) && ahead.starts_with(shared);
        let is_on_its_column = self.original[..found]
            .strip_suffix(ahead)
            .is_some_and(|before| before.ends_with('\n'));
        Some(if opens_a_line && is_on_its_column {
            TokenBefore::SameColumn
        } else {
            TokenBefore::Same
        })
    }
}

/// `text` with LF line breaks and no blanks ahead of them.
fn comparable(text: &str) -> String {
    let mut comparable = String::with_capacity(text.len());
    for (line, line_break) in lsp_lines(text) {
        if line_break.is_empty() {
            comparable.push_str(line);
        } else {
            comparable.push_str(line.trim_end_matches([' ', '\t']));
            comparable.push('\n');
        }
    }
    comparable
}

/// The last character of a line, and the indentation of the next one with the
/// first character behind it.
type Joint<'a> = (Option<char>, &'a str, Option<char>);

fn joint<'a>(ahead: &str, line: &'a str) -> Joint<'a> {
    (
        ahead.trim_end().chars().next_back(),
        indentation_of(line),
        line.trim_start().chars().next(),
    )
}

/// The places where a line of `text` goes on from the one ahead of it.
fn line_joints(text: &str) -> HashSet<Joint<'_>> {
    let lines: Vec<_> = lsp_lines(text).map(|(line, _)| line).collect();
    lines
        .windows(2)
        .map(|pair| joint(pair[0], pair[1]))
        .collect()
}

/// Whether `formatted` has a line with the `shared` indentation still, and
/// further down the same once more without it: the end of a heredoc, which is
/// none when indented. All that follows it was left alone, and the formatter
/// wrote another one.
///
/// Brackets alone repeat where code is laid out on more lines, and are no such
/// end.
fn repeats_a_line_left_alone(original: &str, formatted: &str, shared: &str) -> bool {
    // How many more of each line there were before.
    let mut fewer: HashMap<&str, isize> = HashMap::new();
    for line in later_lines(original) {
        *fewer.entry(line.trim()).or_default() += 1;
    }
    for line in later_lines(formatted) {
        // One that is new does not repeat any.
        if let Some(fewer) = fewer.get_mut(line.trim()) {
            *fewer -= 1;
        }
    }
    let is_bracket = |c| matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';');
    let mut left_alone = HashSet::new();
    for line in later_lines(formatted) {
        let text = line.trim();
        // It has more ahead of that in a `<<-` heredoc, and code of its own depth
        // has more behind it.
        if indentation_of(line).contains(shared) {
            left_alone.insert(text);
        } else if left_alone.contains(text)
            && fewer.get(text).is_some_and(|fewer| *fewer < 0)
            && !text.chars().all(is_bracket)
        {
            return true;
        }
    }
    false
}

/// Whether the first line of text behind the first line of `text` is indented
/// no more than any other.
fn opens_least_indented(text: &str) -> bool {
    later_lines(text).next().map(indentation_of) == common_indentation(later_lines(text))
}

/// The lines of `text` that hold more than blanks, but for its first line.
fn later_lines(text: &str) -> impl Iterator<Item = &str> {
    lsp_lines(text)
        .skip(1)
        .map(|(line, _)| line)
        .filter(|line| !is_blank(line))
}

fn first_line(text: &str) -> (&str, &str) {
    lsp_lines(text).next().unwrap_or_default()
}

/// The indentation all `lines` begin with, character for character. `None`
/// without a line.
fn common_indentation<'a>(mut lines: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let first = indentation_of(lines.next()?);
    Some(lines.fold(first, |common, line| {
        &common[..common_len(common, indentation_of(line))]
    }))
}

pub(crate) fn indentation_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// How many bytes two indentations share from their start.
fn common_len(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count()
}

fn is_blank(text: &str) -> bool {
    indentation_of(text).len() == text.len()
}

fn is_blank_text(text: &str) -> bool {
    lsp_lines(text).all(|(line, _)| is_blank(line))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rstest::rstest;

    /// Without a grammar.
    fn unknown(_: &str, _: &[Range<usize>]) -> Option<LineSyntax> {
        None
    }

    /// Strings between `"` go on over lines, as do comments between `#`;
    /// nothing else does.
    fn strings(text: &str, indentations: &[Range<usize>]) -> Option<LineSyntax> {
        let owner = |indentation: &Range<usize>| {
            ['"', '#'].into_iter().find_map(|sign| {
                let signs: Vec<_> = text.match_indices(sign).map(|(at, _)| at).collect();
                signs
                    .chunks(2)
                    .map(|pair| pair[0]..pair.get(1).map_or(text.len(), |end| end + 1))
                    .find(|token| token.contains(&indentation.start))
                    .map(|bytes| IndentationOwner {
                        bytes,
                        is_extra: sign == '#',
                    })
            })
        };
        Some(LineSyntax {
            owners: indentations.iter().map(owner).collect(),
            places: vec![LinePlace::default(); lsp_lines(text).count()],
        })
    }

    fn restored(original: &str, ahead: &str, formatted: &str) -> Option<String> {
        restore_shared_indentation(original, ahead, formatted, &FormattedLines::All, &strings).ok()
    }

    #[rstest]
    #[case::behind_a_delimiter("\n    a\n      b\n\n    c\n", "x: |", Some("    "))]
    #[case::tabs("\n\t\ta\n\tb\n", "''", Some("\t"))]
    #[case::text_behind_the_delimiter("-\n  a\n", "x: |", Some("  "))]
    #[case::closing_line("\n    a\n  ", "''", Some("    "))]
    #[case::less_than_the_first("\n    a\n  b\n", "''", Some("  "))]
    #[case::behind_indentation("<b>\n    <i>\n  </b>", "  ", Some("  "))]
    #[case::less_than_ahead("<b>\n </b>", "  ", Some(" "))]
    // A fence at column 0: the indentation is the code's own.
    #[case::at_a_line_start("    a\n    b\n", "", None)]
    #[case::none("\n  a\nb\n", "[[", None)]
    #[case::tab_and_spaces("\n\ta\n    b\n", "[[", None)]
    #[case::one_line("a", "x: ", None)]
    #[case::blank("\n  \n", "''", None)]
    fn the_indentation_all_lines_share(
        #[case] region: &str,
        #[case] ahead: &str,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(shared_indentation(region, ahead), expected);
    }

    #[rstest]
    #[case::taken_off("\n    a\n    b\n", "\na\n  b\n", "\n    a\n      b\n")]
    #[case::kept("\n    a\n    b\n", "\n    a\n      b\n", "\n    a\n      b\n")]
    #[case::blank_lines("\n  a\n\n  b\n", "\na\n\n\nb\n", "\n  a\n\n\n  b\n")]
    #[case::taken_off_in_part("\n    a\n    b\n", "\n  a\n    b\n", "\n    a\n      b\n")]
    #[case::written_otherwise("\n\ta\n\tb\n", "\n    a\n        b\n", "\n\ta\n\t    b\n")]
    #[case::tabs_inside("\n  a\n  b\n", "\na\n\tb\n", "\n  a\n  \tb\n")]
    #[case::crlf("\r\n  a\r\n  b\r\n", "\r\na\r\nb\r\n", "\r\n  a\r\n  b\r\n")]
    #[case::emptied("\n  a\n", "\n", "\n")]
    fn the_shared_indentation_comes_back(
        #[case] original: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            restored(original, "x: |", formatted).as_deref(),
            Some(expected)
        );
    }

    #[rstest]
    #[case::left_alone(
        "\n    x  = \"a\n    b\"\n",
        "\nx = \"a\n    b\"\n",
        "\n    x = \"a\n    b\"\n"
    )]
    #[case::left_alone_and_deeper(
        "\n  x \"a\n      b\n  \"\n",
        "\nx \"a\n      b\n  \"\n",
        "\n  x \"a\n      b\n  \"\n"
    )]
    // One level of the formatter's is as wide as the shared indentation.
    #[case::laid_out_onto_its_old_column(
        "\n    if\n    y\n    fi\n",
        "\nif\n    y\nfi\n",
        "\n    if\n        y\n    fi\n"
    )]
    // The token's lines were moved as well.
    #[case::a_changed_token("\n  \"a\n  b\"\n", "\n\"a\nb\"\n", "\n  \"a\n  b\"\n")]
    #[case::code_behind_the_token(
        "\n    a \"\n    \"  | b\n",
        "\na \"\n    \" | b\n",
        "\n    a \"\n    \" | b\n"
    )]
    #[case::a_changed_token_laid_out_anew(
        "\n    \"a\n          b\"\n    c\n",
        "\n\"a\n      b\"\nc\n",
        "\n    \"a\n          b\"\n    c\n"
    )]
    #[case::a_comment_laid_out_onto_its_old_column(
        "\n  a\n    #b\n     c#\n",
        "\na\n    #b\n     c#\n",
        "\n  a\n      #b\n       c#\n"
    )]
    #[case::the_same_comment_twice(
        "\n  a  #b\n     c#\n    #b\n     c#\n",
        "\na #b\n     c#\n    #b\n     c#\n",
        "\n  a #b\n     c#\n      #b\n       c#\n"
    )]
    #[case::not_ascii("\n  a  \"é\n  é\"\n", "\na \"é\n  é\"\n", "\n  a \"é\n  é\"\n")]
    #[case::a_comment_left_alone(
        "\n    #a  \n    b#\n    c\n",
        "\n#a\n    b#\nc\n",
        "\n    #a\n    b#\n    c\n"
    )]
    #[case::lone_cr("\r  \"a\r  b\"\r", "\n\"a\n  b\"\n", "\r  \"a\n  b\"\n")]
    #[case::other_line_breaks("\r\n  \"a\r\n  b\"\r\n", "\n\"a\n  b\"\n", "\r\n  \"a\n  b\"\n")]
    fn a_line_of_a_token_left_alone_stays(
        #[case] original: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            restored(original, "x: |", formatted).as_deref(),
            Some(expected)
        );
    }

    /// The grammar tells that the line is a token's, but not what the formatter
    /// did to that.
    #[rstest]
    #[case::changed_around_the_indentation("\n    a  \"b\n    `c`\"\n", "\na \"b\n    $(c)\"\n")]
    #[case::changed_around_the_line_break(
        "\n    a  \"`b`\n    `c`\"\n",
        "\na \"$(b)\n    $(c)\"\n"
    )]
    #[case::changed_ahead_of_the_line("\n    a  \"b\n    c\"\n", "\na \"x\n    c\"\n")]
    #[case::changed_behind_the_token_too("\n    a  \"b\n    c\"\n", "\na \"x\n    c\";\n")]
    #[case::on_its_old_column("\n  a\n    \"b\n    c\"\n", "\na\n    \"b\n    c\"\n")]
    fn a_line_of_a_token_that_may_have_been_moved_is_refused(
        #[case] original: &str,
        #[case] formatted: &str,
    ) {
        assert_eq!(restored(original, "x: |", formatted), None);
    }

    /// Without the grammar, a line that is as it was may have been laid out or
    /// left alone.
    #[rstest]
    #[case::left_alone("\n    x  \"a\n    b\"\n", "\nx \"a\n    b\"\n", None)]
    #[case::other_quotes(
        "\n    x  = '''\n    a\n    '''\n",
        "\nx = \"\"\"\n    a\n    \"\"\"\n",
        None
    )]
    #[case::code_behind_it("\n  x \"\n  \"  y\n", "\nx \"\n  \" y\n", None)]
    #[case::laid_out("\n    if\n    y\n", "\nif\n    y\n", None)]
    #[case::changed_ahead_of_the_line("\n    a  \"`b`\n    c\"\n", "\na \"$(b)\n    c\"\n", None)]
    #[case::on_the_column_of_another("\n  a\n    b\n", "\nc\n    d\n", None)]
    #[case::on_the_column_of_a_like_line("\n  {\n    {\n    }\n  }\n", "\n{\n  {\n  }\n}\n", None)]
    #[case::on_another_column(
        "\n  if\n      y\n  fi\n",
        "\nif\n    y\nfi\n",
        Some("\n  if\n      y\n  fi\n")
    )]
    fn a_line_that_may_have_been_left_alone_needs_the_grammar(
        #[case] original: &str,
        #[case] formatted: &str,
        #[case] expected: Option<&str>,
    ) {
        let restored =
            restore_shared_indentation(original, "x: |", formatted, &FormattedLines::All, &unknown);
        assert_eq!(restored.ok().as_deref(), expected);
    }

    #[rstest]
    #[case::block_header("-\n  a\n", "-\na\n", Some("-\n  a\n"))]
    #[case::comment(" # c\n  a\n", "# c\na\n", Some(" # c\n  a\n"))]
    #[case::emptied("-\n  a\n", "", None)]
    #[case::joined("-\n  a\n", "-a\n", None)]
    #[case::pulled_up("\n  a\n  b\n", "a\nb\n", None)]
    #[case::changed("f( )\n  g( )\n", "f()\ng()\n", None)]
    fn the_delimiters_line_stays_as_it_is(
        #[case] original: &str,
        #[case] formatted: &str,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(restored(original, "x: |", formatted).as_deref(), expected);
    }

    /// Behind indentation the first line is one of the text's.
    #[rstest]
    #[case::taken_off(
        "<b>\n  <i>x</i>\n  </b>",
        "<b>\n  <i>x</i>\n</b>",
        "<b>\n    <i>x</i>\n  </b>"
    )]
    #[case::changed("<b >\n  </b>", "<b>\n</b>", "<b>\n  </b>")]
    fn a_first_line_behind_indentation_is_laid_out(
        #[case] original: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            restored(original, "  ", formatted).as_deref(),
            Some(expected)
        );
    }

    /// A block scalar takes its indentation from its first line.
    #[test]
    fn a_first_line_deeper_than_the_others_is_refused() {
        assert_eq!(restored("\n  a\n  b\n", "x: |", "\n  a\nb\n"), None);
        assert_eq!(
            restored("\n    a\n  b\n", "''", "\n  a\nb\n").as_deref(),
            Some("\n    a\n  b\n")
        );
    }

    /// Indented, the end of a heredoc does not end it: shfmt writes another.
    #[rstest]
    #[case::heredoc("\n  cat  <<E\n  z\n  E", "\ncat <<E\n  z\n  E\nE", true)]
    #[case::heredoc_dash("\n  cat  <<-E\n  z\n  E", "\ncat <<-E\n\t  z\n\t  E\nE", true)]
    #[case::heredoc_changed(
        "\n  cat  <<-E\n  `d`\n  E",
        "\ncat <<-E\n\t\t  $(d)\n\t\t  E\nE",
        true
    )]
    #[case::heredoc_ahead_of_code("\n  a <<E;  b\n  E", "\na <<E\n  E\nE\nb", true)]
    #[case::heredoc_with_changed_text_behind(
        "\n  cat  <<-E\n  h\n  E\n  x `d`",
        "\ncat <<-E\n\t\t  h\n\t\t  E\n\t\t  x $(d)\nE",
        true
    )]
    #[case::heredoc_ahead_of_tabs(
        "\n  a  <<E\n  h\n  E\n  {\n  \tb\n  }",
        "\na <<E\n  h\n  E\n  {\n  \tb\n  }\nE",
        true
    )]
    #[case::heredoc_ahead_of_a_substitution(
        "\n  a <<E\n  h\n  E\n  v=$(\n    c\n  )",
        "\na <<E\n  h\n  E\n  v=$(\n  c\n)\nE",
        true
    )]
    #[case::heredoc_with_a_sign_for_its_end("\n  a  <<_\n  h\n  _", "\na <<_\n  h\n  _\n_", true)]
    #[case::text_behind_a_heredoc(
        "\n  a <<E; b  c\n  E\n  x   y",
        "\na <<E\n  E\n  x   y\nE\nb c",
        true
    )]
    #[case::brackets_of_a_line("\n  {\n  a {b}\n  }", "\n{\n  a {\n    b\n  }\n}", false)]
    #[case::heredocs(
        "\n  cat  <<A 4<<B\n  x\n  A\n  y\n  B",
        "\ncat <<A 4<<B\n  x\n  A\n  y\n  B\nA\nB",
        true
    )]
    #[case::heredocs_in_a_line(
        "\n  cat  <<A; cat <<B\n  x\n  A\n  y\n  B",
        "\ncat <<A\n  x\n  A\n  y\n  B\nA\ncat <<B\nB",
        true
    )]
    // Each line looks like the last one.
    #[case::the_same_lines("\n  a\n  a\n  a", "\na\n  a\n  a", false)]
    #[case::the_same_lines_and_more("\n  b\n  a\n  a", "\nb\n  a\n  a\na", true)]
    #[case::brackets(
        "\n  {\n    {\n      {\n      }\n    }\n  }",
        "\n{\n  {\n    {\n    }\n  }\n}",
        false
    )]
    #[case::brackets_added("\n  a(b(\n  c))", "\na(\n  b(\n    c\n  )\n)", false)]
    #[case::a_line_added("\n  a\n  b", "\na\nb\nc", false)]
    fn a_text_the_formatter_finished_is_refused(
        #[case] original: &str,
        #[case] formatted: &str,
        #[case] refused: bool,
    ) {
        assert_eq!(
            repeats_a_line_left_alone(original, formatted, "  "),
            refused
        );
        assert_eq!(restored(original, "x: |", formatted).is_none(), refused);
    }

    /// By the grammar of JavaScript, whose comments are what says to ignore code.
    fn restored_script(original: &str, formatted: &str) -> Result<String, IndentationLost> {
        let grammar =
            crate::language::BlockGrammar::for_test("x", tree_sitter_javascript::LANGUAGE.into());
        restore_shared_indentation(
            original,
            "<script>",
            formatted,
            &FormattedLines::All,
            &|text, indentations| grammar.line_syntax(text, indentations),
        )
    }

    #[rstest]
    // The formatter lays out the line that the ignored node opens on.
    #[case::from_where_it_opens(
        "\n    a( );\n    // ignore\n    b = [\n      1,  0,\n    ];\n",
        "\na();\n// ignore\nb = [\n      1,  0,\n    ];\n",
        "\n    a();\n    // ignore\n    b = [\n      1,  0,\n    ];\n"
    )]
    #[case::whole_lines(
        "\n    a( );\n    // ignore\n    b(  1);\n    c(  1);\n    d( );\n",
        "\na();\n    // ignore\n    b(  1);\n    c(  1);\nd();\n",
        "\n    a();\n    // ignore\n    b(  1);\n    c(  1);\n    d();\n"
    )]
    #[case::with_a_string_in_it(
        "\n    a( );\n    // ignore\n    b(  `\n    `);\n    c(  1);\n",
        "\na();\n    // ignore\n    b(  `\n    `);\nc(1);\n",
        "\n    a();\n    // ignore\n    b(  `\n    `);\n    c(1);\n"
    )]
    #[case::the_only_one_of_its_kind(
        "\n    a( );\n    // ignore\n    let b  = 1;\n",
        "\na();\n    // ignore\n    let b  = 1;\n",
        "\n    a();\n    // ignore\n    let b  = 1;\n"
    )]
    #[case::in_a_block(
        "\n    if (a) {\n      // ignore\n      b(  1);\n      c( );\n    }\n",
        "\nif (a) {\n      // ignore\n      b(  1);\n  c();\n}\n",
        "\n    if (a) {\n      // ignore\n      b(  1);\n      c();\n    }\n"
    )]
    #[case::told_by_something_else_than_a_comment(
        "\n    a( );\n    b = [\n      1,  0,\n    ];\n",
        "\na();\nb = [\n      1,  0,\n    ];\n",
        "\n    a();\n    b = [\n      1,  0,\n    ];\n"
    )]
    #[case::behind_a_blank_line(
        "\n    // ignore\n    b = {\n\n      c:  0,\n    };\n",
        "\n// ignore\nb = {\n\n      c:  0,\n    };\n",
        "\n    // ignore\n    b = {\n\n      c:  0,\n    };\n"
    )]
    // The line behind it reads like the last one of the block, and is not that.
    #[case::ahead_of_a_line_that_reads_like_another(
        "\n  if (a) {\n    if (b) {\n      // ignore\n      c = [\n        1,  2,\n      ];\n    }\n  }\n",
        "\nif (a) {\n  if (b) {\n    // ignore\n    c = [\n        1,  2,\n      ];\n  }\n}\n",
        "\n  if (a) {\n    if (b) {\n      // ignore\n      c = [\n        1,  2,\n      ];\n    }\n  }\n"
    )]
    fn code_the_formatter_was_told_to_ignore_stays(
        #[case] original: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            restored_script(original, formatted).as_deref(),
            Ok(expected)
        );
    }

    /// It is on the column of before, by which it was indented.
    #[rstest]
    #[case::without_a_comment(
        "\n    if (a) {\n    b();\n    }\n",
        "\nif (a) {\n    b();\n}\n",
        "\n    if (a) {\n        b();\n    }\n"
    )]
    #[case::a_comment_alone(
        "\n    if (a) {\n    // c\n    b( );\n    }\n",
        "\nif (a) {\n    // c\n    b();\n}\n",
        "\n    if (a) {\n        // c\n        b();\n    }\n"
    )]
    #[case::beside_code_that_changed(
        "\n    if (a) {\n    // c\n    b();\n    d( );\n    }\n",
        "\nif (a) {\n    // c\n    b();\n    d();\n}\n",
        "\n    if (a) {\n        // c\n        b();\n        d();\n    }\n"
    )]
    #[case::behind_a_comment_that_ends_a_line(
        "\n    a(); // c\n    b\n    .d();\n",
        "\na(); // c\nb\n    .d();\n",
        "\n    a(); // c\n    b\n        .d();\n"
    )]
    #[case::closed_at_its_own_depth(
        "\n  a([\n    [\n      1, 0,\n    ],\n  ]);\n",
        "\na([\n    [\n        1, 0,\n    ],\n]);\n",
        "\n  a([\n      [\n          1, 0,\n      ],\n  ]);\n"
    )]
    #[case::reading_like_other_lines(
        "\n  if (a) {\n    // c\n    b();\n  }\n  // c\n  d( );\n  b();\n",
        "\nif (a) {\n  // c\n  b();\n}\n// c\nd();\nb();\n",
        "\n  if (a) {\n    // c\n    b();\n  }\n  // c\n  d();\n  b();\n"
    )]
    #[case::closed_on_the_column_of_its_opening(
        "\n    if (a) {\n    if (b ) {\n        // c\n        d();\n    }\n    }\n",
        "\nif (a) {\n    if (b) {\n        // c\n        d();\n    }\n}\n",
        "\n    if (a) {\n        if (b) {\n            // c\n            d();\n        }\n    }\n"
    )]
    // The bracket is closed below itself, not below the sign.
    #[case::opened_behind_a_sign(
        "\n  x = y\n    ?  {\n          b: 1,\n      }\n    :  c;\n",
        "\nx = y\n    ? {\n          b: 1,\n      }\n    : c;\n",
        "\n  x = y\n      ? {\n            b: 1,\n        }\n      : c;\n"
    )]
    fn code_that_was_laid_out_moves(
        #[case] original: &str,
        #[case] formatted: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            restored_script(original, formatted).as_deref(),
            Ok(expected)
        );
    }

    /// One formatter could have indented it, another one left it alone.
    #[rstest]
    #[case::the_whole_block(
        "\n    if (a) {\n    // c\n    b();\n    }\n",
        "\nif (a) {\n    // c\n    b();\n}\n"
    )]
    #[case::from_where_it_opens(
        "\n    // c\n    a(1,\n    0);\n    b( );\n",
        "\n// c\na(1,\n    0);\nb();\n"
    )]
    #[case::with_a_comment_ahead_of_it_on_its_line(
        "\n    // c\n    a(1,\n    /* d */ 0);\n    b( );\n",
        "\n// c\na(1,\n    /* d */ 0);\nb();\n"
    )]
    fn code_that_a_comment_may_have_ignored_is_refused(
        #[case] original: &str,
        #[case] formatted: &str,
    ) {
        assert_eq!(
            restored_script(original, formatted),
            Err(IndentationLost::MayBeIgnored)
        );
    }

    /// Each line can be any of the others.
    #[test]
    fn thousands_of_ignored_lines_that_are_the_same_are_not_compared_for_long() {
        let ones = "      1,\n".repeat(50_000);
        assert_eq!(
            restored_script(
                &format!("\n    // ignore\n    a = [\n{ones}    ];\n    b( );\n"),
                &format!("\n// ignore\na = [\n{ones}    ];\nb();\n"),
            ),
            Err(IndentationLost::MayBeIgnored)
        );
    }

    #[test]
    fn a_blank_line_ahead_of_the_text_is_not_moved() {
        assert_eq!(
            restore_shared_indentation(
                "\n\n    a\n",
                "x: |",
                "\n  \n    a\n",
                &FormattedLines::Some(&|indentation| indentation.start == 1),
                &unknown
            )
            .as_deref(),
            Ok("\n  \n    a\n")
        );
    }

    #[test]
    fn only_the_formatters_lines_are_moved() {
        let original = "\n    a\n    b\n    c\n";
        let formatted = "\n    a\n  b\n    c\n";
        let is_written = |indentation: Range<usize>| indentation.start == 7;
        assert_eq!(
            restore_shared_indentation(
                original,
                "x: |",
                formatted,
                &FormattedLines::Some(&is_written),
                &unknown
            )
            .as_deref(),
            Ok("\n    a\n      b\n    c\n")
        );
    }

    /// A block's lines: how deep each is behind the shared indentation, and
    /// its text, or `None` for a blank line. The first is the least indented.
    fn block() -> impl Strategy<Value = Vec<Option<(usize, String)>>> {
        let line = proptest::option::weighted(0.8, (0_usize..5, "[a-c]{1,2}( [a-c]){0,2}"));
        ("[a-c]", proptest::collection::vec(line, 0..8)).prop_map(|(first, lines)| {
            let mut block = vec![Some((0, first))];
            block.extend(lines);
            block
        })
    }

    fn written(lines: &[Option<(usize, String)>], shared: &str) -> String {
        let line = |line: &Option<(usize, String)>| match line {
            Some((depth, text)) => format!("\n{shared}{}{text}", " ".repeat(*depth)),
            None => "\n".to_string(),
        };
        lines.iter().map(line).collect()
    }

    /// Statements of a script: one that is laid out, or one that is ignored,
    /// with the depths of the line within and of the closing one.
    #[derive(Debug, Clone)]
    enum Statement {
        LaidOut,
        Ignored(usize, usize),
    }

    /// The script with `shared` ahead of all lines but, when it is `formatted`,
    /// of those that a formatter lays out. One that keeps `whole_lines` leaves
    /// the ignored ones alone from their comment on.
    fn script(statements: &[Statement], shared: &str, formatted: Option<bool>) -> String {
        let laid_out = if formatted.is_some() { "" } else { shared };
        let opening = if formatted == Some(false) { "" } else { shared };
        let blanks = if formatted.is_some() { "" } else { " " };
        let statement = |statement: &Statement| match statement {
            Statement::LaidOut => format!("\n{laid_out}a({blanks});"),
            Statement::Ignored(within, closing) => format!(
                "\n{opening}// ignore\n{opening}b = [\n{shared}{:within$}1,  0,\n{shared}{:closing$}];",
                "", ""
            ),
        };
        statements.iter().map(statement).collect::<String>() + "\n"
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// It stays where it is or the answer is refused, so formatting again
        /// and again never moves it.
        #[test]
        fn ignored_code_never_moves(
            statements in proptest::collection::vec(
                prop_oneof![
                    Just(Statement::LaidOut),
                    (0_usize..5, 0_usize..5)
                        .prop_map(|(within, closing)| Statement::Ignored(within, closing)),
                ],
                0..6,
            ),
            shared in "[ ]{1,8}|\t{1,2}",
            keeps_whole_lines in any::<bool>(),
        ) {
            let mut statements = statements;
            statements.push(Statement::LaidOut);
            let original = script(&statements, &shared, None);
            let formatted = script(&statements, &shared, Some(keeps_whole_lines));
            let expected = original.replace("a( )", "a()");
            if let Ok(restored) = restored_script(&original, &formatted) {
                prop_assert_eq!(restored, expected);
            } else {
                // Only brackets that do not tell are left to doubt.
                prop_assert!(!keeps_whole_lines);
                prop_assert!(statements.iter().any(|statement| matches!(
                    statement,
                    Statement::Ignored(within, closing) if within <= closing || *closing == 0
                )));
            }
        }

        /// Whatever a formatter dedents a block by and however it indents the
        /// lines anew, the block has its indentation, the lines have the
        /// formatter's behind it, and doing it again changes nothing.
        #[test]
        fn a_block_laid_out_anew_keeps_its_indentation(
            lines in block(),
            depths in proptest::collection::vec(0_usize..9, 9),
            (shared, left) in "[ ]{1,8}|\t{1,2}"
                .prop_flat_map(|shared| { let width = shared.len(); (Just(shared), 0..width) }),
        ) {
            let mut laid_out = lines.clone();
            for (line, depth) in laid_out.iter_mut().skip(1).zip(depths) {
                if let Some((old, _)) = line {
                    *old = depth;
                }
            }
            let original = written(&lines, &shared);
            let formatted = written(&laid_out, &shared[..left]);
            let expected = written(&laid_out, &shared);
            prop_assert_eq!(restored(&original, "x: |", &formatted), Some(expected.clone()));
            prop_assert_eq!(restored(&expected, "x: |", &formatted), Some(expected));
        }
    }
}
