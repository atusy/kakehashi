//! Interpolated code inside strings, located from what a query captures.
//!
//! Queries capture a string as a whole, so its token also covers the
//! punctuation and spaces of the code interpolated into it. Nothing marks that
//! code as a whole, but queries do capture its delimiters as
//! `@punctuation.special`, and those are enough to tell its extent. Capture
//! names decide, not what the user maps them to, except that strings mapped to
//! nothing are not collected in the first place.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;

use crate::cancel::{CancelToken, is_cancelled_periodically};
use crate::language::query_directives::CaptureRange;
use tree_sitter::Node;

/// What a capture tells about interpolations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureRole {
    String,
    Delimiter,
    Other,
}

impl CaptureRole {
    pub(super) fn of(capture_name: &str) -> Self {
        if capture_name == "punctuation.special" {
            Self::Delimiter
        } else if capture_name == "string" || capture_name.starts_with("string.") {
            Self::String
        } else {
            Self::Other
        }
    }
}

/// The delimiters that one query match captured, from the first to the last.
#[derive(Clone, Copy)]
pub(super) struct Delimiters<'tree> {
    first: Node<'tree>,
    last: Node<'tree>,
}

impl<'tree> Delimiters<'tree> {
    /// Extend the delimiters seen so far in a match by its next one.
    pub(super) fn extended(seen: Option<Self>, node: Node<'tree>) -> Self {
        Self {
            first: seen.map_or(node, |seen| seen.first),
            last: node,
        }
    }

    /// Where the delimited code extends to, delimiters included.
    ///
    /// Queries that match the delimiters one by one, or that have only an
    /// opening one (`$name`), leave the extent to the node that it opens.
    /// `string` is an ancestor of the first delimiter, and `next` is the
    /// first delimiter of the match after this one.
    fn range(
        &self,
        string: Node<'tree>,
        next: Option<Node<'tree>>,
        text: &str,
    ) -> Option<CaptureRange> {
        if self.is_single() {
            // Literal delimiters nested in each other would take quadratic time, but no
            // known grammar nests them. CMake's stand side by side in one node.
            let node = parent_within(string, self.first)?;
            let is_opened = node.start_byte() == self.first.start_byte()
                && node.end_byte() > self.first.end_byte();
            let is_code = is_opened
                && !next.is_some_and(|next| is_literal_before(self.first, next, node))
                && !has_text_of_its_own(&node, text);
            is_code.then(|| range_between(&node, &node))
        } else {
            Some(range_between(&self.first, &self.last))
        }
    }

    fn is_single(&self) -> bool {
        self.first == self.last
    }
}

/// The parent of `node`, looked up from its ancestor `within`, because
/// [`Node::parent`] searches the tree from its root each time.
fn parent_within<'tree>(within: Node<'tree>, node: Node<'tree>) -> Option<Node<'tree>> {
    let mut parent = within;
    loop {
        let child = parent.child_with_descendant(node)?;
        if child == node {
            return Some(parent);
        }
        parent = child;
    }
}

/// Whether `delimiter`, which starts `node`, is text because the next child of
/// `node` begins with `next`, another delimiter of its kind, as in CMake's
/// `"$${name}"`, `"$ ${name}"` or `"$$"`. Both are code if they open nested nodes
/// of one kind, as in `${${name}}` in properties files, even if the inner one has
/// no code yet, as in an unfinished `"$$"` in Fish.
fn is_literal_before(delimiter: Node, next: Node, node: Node) -> bool {
    next.kind_id() == delimiter.kind_id()
        && node
            .child(1)
            .is_some_and(|child| child.start_byte() == next.start_byte())
        && parent_within(node, next)
            .is_some_and(|opened| opened == node || opened.kind_id() != node.kind_id())
}

/// Whether `node` has text other than whitespace that belongs to none of its
/// children. The code in an interpolation usually has none, but the text of a
/// string often has no node, so a node with such text is a part of a string.
fn has_text_of_its_own(node: &Node, text: &str) -> bool {
    let is_blank = |range: Range<usize>| {
        text.get(range)
            .is_none_or(|text| text.trim_start().is_empty())
    };
    let mut end = node.start_byte();
    for child in node.children(&mut node.walk()) {
        if !is_blank(end..child.start_byte()) {
            return true;
        }
        end = child.end_byte();
    }
    !is_blank(end..node.end_byte())
}

fn range_between(first: &Node, last: &Node) -> CaptureRange {
    CaptureRange {
        start_byte: first.start_byte(),
        end_byte: last.end_byte(),
        start_point: first.start_position(),
        end_point: last.end_position(),
    }
}

/// Code interpolated into a string.
pub(super) struct Interpolation<'tree> {
    /// The innermost string around the code.
    pub(super) string: Node<'tree>,
    pub(super) range: CaptureRange,
}

/// Gathers the captures of one query run that locate interpolations.
#[derive(Default)]
pub(super) struct InterpolationFinder<'tree> {
    strings: Vec<Node<'tree>>,
    /// The shortest match for each start of an opening delimiter, separately for
    /// delimiters matched alone. Patterns over siblings pair every delimiter with
    /// all later ones, so keeping all matches would take quadratic memory.
    delimiters: HashMap<(usize, bool), Delimiters<'tree>>,
}

impl<'tree> InterpolationFinder<'tree> {
    pub(super) fn add_string(&mut self, node: Node<'tree>) {
        self.strings.push(node);
    }

    pub(super) fn add_delimiters(&mut self, delimiters: Delimiters<'tree>) {
        self.delimiters
            .entry((delimiters.first.start_byte(), delimiters.is_single()))
            .and_modify(|shortest| {
                if delimiters.last.end_byte() < shortest.last.end_byte() {
                    *shortest = delimiters;
                }
            })
            .or_insert(delimiters);
    }

    /// The interpolations lying strictly inside a string, ordered by their first
    /// delimiters.
    ///
    /// Runs in one pass over the sorted captures: syntax nodes nest, so the
    /// strings around a position form a stack. Returns `None` when cancelled.
    pub(super) fn find(
        mut self,
        text: &str,
        cancel: Option<&CancelToken>,
        work_items: &mut usize,
    ) -> Option<Vec<Interpolation<'tree>>> {
        let mut found: Vec<Interpolation> = Vec::new();
        if self.strings.is_empty() || self.delimiters.is_empty() {
            return Some(found);
        }
        self.strings
            .sort_unstable_by_key(|string| (string.start_byte(), Reverse(string.end_byte())));
        // A match of an opening delimiter alone spans the whole node, so it comes
        // after the one that pairs it, and counts only if that one does not.
        let mut delimiters: Vec<_> = self.delimiters.into_iter().collect();
        delimiters.sort_unstable_by_key(|(opening, _)| *opening);

        let mut strings = self.strings.into_iter().peekable();
        // Each with the end of the last interpolation located in it.
        let mut open_strings: Vec<(Node, usize)> = Vec::new();
        for (index, (_, current)) in delimiters.iter().enumerate() {
            if is_cancelled_periodically(cancel, work_items) {
                return None;
            }
            let opening = current.first.byte_range();
            while let Some(string) = strings.next_if(|s| s.start_byte() <= opening.start) {
                if is_cancelled_periodically(cancel, work_items) {
                    return None;
                }
                while open_strings
                    .pop_if(|(outer, _)| outer.end_byte() <= string.start_byte())
                    .is_some()
                {}
                open_strings.push((string, 0));
            }
            while open_strings
                .pop_if(|(string, _)| string.end_byte() < opening.end)
                .is_some()
            {}
            let Some((string, located_end)) = open_strings
                .iter_mut()
                .rfind(|(string, _)| string.byte_range().len() > opening.len())
            else {
                continue;
            };
            // Located already, unless in a nested string. That holds for the closing
            // delimiter too, which would otherwise open the text up to the next one.
            if opening.start < *located_end {
                continue;
            }
            let string = *string;

            // One match is enough here, although others can capture delimiters of other
            // kinds at the same position. Upstream's queries do that only in unclosed
            // code, where the parser inserts a closing delimiter of no width.
            let next = delimiters.get(index + 1).map(|(_, next)| next.first);
            let Some(range) = current.range(string, next, text) else {
                continue;
            };
            // Delimiters of the string itself yield the whole string.
            if range.end_byte <= string.end_byte()
                && range.end_byte - range.start_byte < string.byte_range().len()
            {
                *located_end = range.end_byte;
                found.push(Interpolation { string, range });
            }
        }
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::super::finalize::finalize_tokens_cancellable;
    use super::super::token_collector::{
        RawToken, TokenKind, build_line_start_bytes, collect_host_tokens,
    };
    use super::{Delimiters, InterpolationFinder};
    use crate::cancel::CancelToken;
    use crate::config::{CaptureMappings, QueryTypeMappings, WILDCARD_KEY};
    use rstest::rstest;
    use tower_lsp_server::ls_types::SemanticTokensResult;
    use tree_sitter::{Language, Parser, Query};

    fn collect(language: &Language, query: &str, text: &str) -> Vec<RawToken> {
        collect_with(language, query, text, None, &[], &[])
    }

    fn collect_with(
        language: &Language,
        query: &str,
        text: &str,
        mappings: Option<&CaptureMappings>,
        prefix_byte_widths: &[usize],
        exclusion_ranges: &[(usize, usize)],
    ) -> Vec<RawToken> {
        let mut parser = Parser::new();
        parser.set_language(language).unwrap();
        let tree = parser.parse(text, None).unwrap();
        let mut tokens = Vec::new();
        assert!(collect_host_tokens(
            text,
            &tree,
            &Query::new(language, query).unwrap(),
            None,
            mappings,
            text,
            &text.lines().collect::<Vec<_>>(),
            &build_line_start_bytes(text),
            0,
            0,
            false,
            exclusion_ranges,
            prefix_byte_widths,
            None,
            &mut tokens,
        ));
        tokens
    }

    /// The parts of an ASCII text that are cut out of the tokens around them.
    fn cut<'a>(tokens: &[RawToken], text: &'a str) -> Vec<&'a str> {
        let lines: Vec<_> = text.lines().collect();
        tokens
            .iter()
            .filter(|token| token.kind == TokenKind::NoneCapture)
            .map(|token| &lines[token.line][token.column..][..token.length])
            .collect()
    }

    /// The parts of an ASCII text that the final tokens cover.
    fn covered(tokens: Vec<RawToken>, text: &str) -> Vec<&str> {
        let lines: Vec<_> = text.lines().collect();
        let Some(SemanticTokensResult::Tokens(tokens)) =
            finalize_tokens_cancellable(tokens, &[], &lines, None)
        else {
            return Vec::new();
        };
        let (mut line, mut start) = (0, 0);
        tokens
            .data
            .iter()
            .map(|token| {
                if token.delta_line > 0 {
                    line += token.delta_line as usize;
                    start = 0;
                }
                start += token.delta_start as usize;
                &lines[line][start..][..token.length as usize]
            })
            .collect()
    }

    const EACH_DELIMITER: &str = r#"
        (template_string) @string
        (template_substitution ["${" "}"] @punctuation.special)
    "#;
    const BOTH_DELIMITERS: &str = r#"
        (template_string) @string
        (template_substitution "${" @punctuation.special "}" @punctuation.special)
    "#;
    /// Delimiters without a node of their own around the code: `true` opens,
    /// `false` closes, and nothing keeps a match from pairing distant ones.
    const SIBLING_DELIMITERS: &str = r#"
        (array) @string
        (array (true) @punctuation.special (identifier) (false) @punctuation.special)
    "#;

    #[rstest]
    #[case::each_delimiter_matched_alone(EACH_DELIMITER, "`a ${ b } c ${ d }`", &["${ b }", "${ d }"])]
    #[case::both_delimiters_in_one_match(BOTH_DELIMITERS, "`a ${ b } c ${ d }`", &["${ b }", "${ d }"])]
    #[case::after_a_nested_string(EACH_DELIMITER, "`${ `n` } ${ c }`", &["${ `n` }", "${ c }"])]
    #[case::siblings(
        SIBLING_DELIMITERS,
        "[a, true, b, false, c, true, d, false, e]",
        &["true, b, false", "true, d, false"]
    )]
    #[case::sibling_in_nested_string(
        SIBLING_DELIMITERS,
        "[true, b, [0, true, c, false], false, d]",
        &["true, b, [0, true, c, false], false", "true, c, false"]
    )]
    #[case::siblings_alike(
        "(array) @string (array (null) @punctuation.special (null) @punctuation.special)",
        "[a, null, b, null, c, null, d, null, e]",
        &["null, b, null", "null, d, null"]
    )]
    #[case::overlapping_siblings(
        r#"
        (array) @string
        (array (null) @punctuation.special (null) @punctuation.special)
        (array (true) @punctuation.special (true) @punctuation.special)
        "#,
        "[0, null, 1, true, 2, null, 3, true, 4, null, 5]",
        &["null, 1, true, 2, null"]
    )]
    #[case::opening_one_also_matched_alone(
        r#"
        (array) @string
        (true) @punctuation.special
        (sequence_expression (true) @punctuation.special (false) @punctuation.special)
        "#,
        "[(true, b, false, 1)]",
        &["true, b, false"]
    )]
    #[case::special_string(
        r#"
        (template_string) @string.special
        (template_substitution ["${" "}"] @punctuation.special)
        "#,
        "`a ${ b }`",
        &["${ b }"]
    )]
    #[case::other_punctuation(
        r#"
        (template_string) @string
        (template_substitution ["${" "}"] @punctuation.bracket)
        "#,
        "`a ${ b }`",
        &[]
    )]
    #[case::delimiters_are_strings_too(
        r#"
        (template_string) @string
        (template_substitution ["${" "}"] @punctuation.special @string.special)
        "#,
        "`${ `n` } ${ b }`",
        &["${ `n` }", "${ b }"]
    )]
    #[case::other_enclosing_capture(
        r#"
        (template_string) @markup.raw
        (template_substitution ["${" "}"] @punctuation.special)
        "#,
        "`a ${ b }`",
        &[]
    )]
    #[case::delimiters_of_the_string_itself(
        "(template_string \"`\" @punctuation.special) @string",
        "`a ${ b }`",
        &[]
    )]
    #[case::pair_of_delimiters_of_the_string_itself(
        "(template_string \"`\" @punctuation.special \"`\" @punctuation.special) @string",
        "`a ${ b }`",
        &[]
    )]
    #[case::pair_leaving_its_string(
        r#"
        (array) @string
        (array (array (true) @punctuation.special) (false) @punctuation.special)
        "#,
        "[[longer, than, the, pair, true], b, false]",
        &[]
    )]
    #[case::adjacent(EACH_DELIMITER, "`${ a }${ b }`", &["${ a }", "${ b }"])]
    #[case::inside_a_located_interpolation(
        r#"
        (template_string) @string
        (template_substitution "${" @punctuation.special "}" @punctuation.special)
        (array "[" @punctuation.special)
        "#,
        "`a ${ [b] }`",
        &["${ [b] }"]
    )]
    #[case::next_to_a_string(
        r#"
        (string) @string
        (statement_block ["{" "}"] @punctuation.special)
        "#,
        "'longer than the block'; { b } 'c'",
        &[]
    )]
    fn delimiters_locate_interpolations_inside_strings(
        #[case] query: &str,
        #[case] text: &str,
        #[case] expected: &[&str],
    ) {
        let tokens = collect(&tree_sitter_javascript::LANGUAGE.into(), query, text);

        assert_eq!(cut(&tokens, text), expected);
    }

    #[rstest]
    #[case::each_delimiter_matched_alone(EACH_DELIMITER)]
    #[case::both_delimiters_in_one_match(BOTH_DELIMITERS)]
    fn nested_interpolations_are_each_located_once(#[case] query: &str) {
        let text = "`a ${ `b ${ c }` } d`";

        let tokens = collect(&tree_sitter_javascript::LANGUAGE.into(), query, text);

        assert_eq!(cut(&tokens, text), ["${ `b ${ c }` }", "${ c }"]);
    }

    #[rstest]
    #[case::inside_a_string("(string) @string", "echo \"a $b c\"")]
    #[case::at_the_start_of_a_string("(concatenation) @string", "echo $b/c")]
    fn opening_delimiter_alone_locates_the_node_it_belongs_to(
        #[case] string: &str,
        #[case] text: &str,
    ) {
        let query = format!(r#"{string} (simple_expansion "$" @punctuation.special)"#);

        let tokens = collect(&tree_sitter_bash::LANGUAGE.into(), &query, text);

        assert_eq!(cut(&tokens, text), ["$b"]);
    }

    /// The node of a lone delimiter is not always an interpolation. As in CMake's
    /// `"^(a|b)$"`, it can hold the text of the string, which has no node.
    #[rstest]
    #[case::next_to_text("(format_specifier \":\" @punctuation.special)", "f'{x:>10}'")]
    #[case::between_punctuation_and_code(
        "(format_specifier \":\" @punctuation.special)",
        "f'{x:>{y}}'"
    )]
    #[case::between_text_and_code("(format_specifier \":\" @punctuation.special)", "f'{x:>10{y}}'")]
    #[case::not_opening("(argument_list \",\" @punctuation.special)", "(f(a, b), c)")]
    #[case::nothing_opened("(pass_statement \"pass\" @punctuation.special)", "if a: pass")]
    fn lone_delimiter_outside_of_an_interpolation_locates_none(
        #[case] delimiter: &str,
        #[case] text: &str,
    ) {
        let query = format!("(module) @string {delimiter}");

        let tokens = collect(&tree_sitter_python::LANGUAGE.into(), &query, text);

        assert_eq!(cut(&tokens, text), [""; 0]);
    }

    /// Several kinds of JavaScript nodes start with `(`, like those of CMake with
    /// `$`: `"$${name}"` is `(quoted_element "$" (variable_ref (normal_var "$" ..)))`.
    #[rstest]
    #[case::literal_before_an_interpolation("[((a) => b)]", &["(a)"])]
    #[case::literal_and_space_before_an_interpolation("[( (a) => b)]", &["(a)"])]
    #[case::two_literal_ones("[``]", &[])]
    #[case::nested_nodes_of_one_kind("[((a))]", &["((a))"])]
    #[case::nested_with_a_node_between("[((a).b)]", &["((a).b)"])]
    #[case::nested_without_code("function* f() { [yield yield] }", &["yield yield"])]
    #[case::one_after_another("[(a)(b)]", &["(a)", "(b)"])]
    #[case::code_before_the_next("[(a, (b) => c)]", &["(a, (b) => c)"])]
    #[case::next_of_another_kind("[([a])]", &["([a])"])]
    fn lone_delimiter_directly_before_another_is_text_unless_nodes_of_one_kind_nest(
        #[case] text: &str,
        #[case] expected: &[&str],
    ) {
        let tokens = collect(
            &tree_sitter_javascript::LANGUAGE.into(),
            r#"(array) @string ["(" "[" "`" "yield"] @punctuation.special"#,
            text,
        );

        assert_eq!(cut(&tokens, text), expected);
    }

    #[rstest]
    #[case::not_captured("", "((a) => b)")]
    #[case::captured_in_a_pair(
        r#"(formal_parameters "(" @punctuation.special ")" @punctuation.special)"#,
        "(a)"
    )]
    fn delimiter_after_a_lone_one_counts_if_captured(#[case] next: &str, #[case] expected: &str) {
        let text = "[((a) => b)]";
        let query = format!(
            r#"(array) @string (parenthesized_expression "(" @punctuation.special) {next}"#
        );

        let tokens = collect(&tree_sitter_javascript::LANGUAGE.into(), &query, text);

        assert_eq!(cut(&tokens, text), [expected]);
    }

    #[test]
    fn interpolation_in_an_injected_region_is_left_to_the_injection() {
        let text = "`a ${ b } ${ c }`";

        let tokens = collect_with(
            &tree_sitter_javascript::LANGUAGE.into(),
            EACH_DELIMITER,
            text,
            None,
            &[],
            &[(2, 10)],
        );

        assert_eq!(cut(&tokens, text), ["${ c }"]);
    }

    #[test]
    fn mapping_to_other_types_does_not_matter() {
        let text = "`a ${ b }`";
        let highlights = [("string", "comment"), ("punctuation.special", "")]
            .map(|(name, mapped)| (name.to_owned(), mapped.to_owned()))
            .into();
        let mappings = CaptureMappings::from([(
            WILDCARD_KEY.to_owned(),
            QueryTypeMappings {
                highlights: Some(highlights),
            },
        )]);

        let tokens = collect_with(
            &tree_sitter_javascript::LANGUAGE.into(),
            EACH_DELIMITER,
            text,
            Some(&mappings),
            &[],
            &[],
        );

        assert_eq!(cut(&tokens, text), ["${ b }"]);
    }

    #[rstest]
    #[case::each_delimiter_matched_alone(EACH_DELIMITER)]
    #[case::both_delimiters_in_one_match(BOTH_DELIMITERS)]
    fn line_prefixes_are_not_part_of_an_interpolation(#[case] query: &str) {
        let text = "`a ${ b +\n  c } d`";

        let tokens = collect_with(
            &tree_sitter_javascript::LANGUAGE.into(),
            query,
            text,
            None,
            &[0, 2],
            &[],
        );

        assert_eq!(cut(&tokens, text), ["${ b +", "c }"]);
    }

    #[rstest]
    #[case::many_delimiters(1, 200)]
    #[case::many_strings_before_a_delimiter(200, 1)]
    fn cancellation_is_noticed_while_locating_interpolations(
        #[case] strings: usize,
        #[case] delimiters: usize,
    ) {
        let text = format!("[{}]", "a,".repeat(200));
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_javascript::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(&text, None).unwrap();
        let array = tree.root_node().named_descendant_for_byte_range(0, 1);
        let array = array.unwrap();
        let elements: Vec<_> = array.named_children(&mut array.walk()).collect();
        let find = |cancel: &CancelToken| {
            let mut finder = InterpolationFinder::default();
            for string in &elements[..strings] {
                finder.add_string(*string);
            }
            for delimiter in &elements[elements.len() - delimiters..] {
                finder.add_delimiters(Delimiters::extended(None, *delimiter));
            }
            finder.find(&text, Some(cancel), &mut 0).is_some()
        };
        assert!(find(&CancelToken::default()));

        let cancelled = CancelToken::default();
        cancelled.cancel();

        assert!(!find(&cancelled));
    }

    #[test]
    fn cancelled_collection_is_not_reported_as_complete() {
        let text = format!("`{}`", "${ b }".repeat(200));
        let language = tree_sitter_javascript::LANGUAGE.into();
        let mut parser = Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(&text, None).unwrap();

        let collect = |query: &Query, cancel: &CancelToken| {
            let mut tokens = Vec::new();
            collect_host_tokens(
                &text,
                &tree,
                query,
                None,
                None,
                &text,
                &[&text],
                &build_line_start_bytes(&text),
                0,
                0,
                false,
                &[],
                &[],
                Some(cancel),
                &mut tokens,
            )
            .then_some(tokens.len())
        };
        // How often a collection checks for cancellation until it is complete.
        let checks = |query: &str| {
            let query = Query::new(&language, query).unwrap();
            let complete = collect(&query, &CancelToken::default());
            assert!(complete.is_some());
            (1..)
                .find(|polls| {
                    let cancel = CancelToken::default();
                    cancel.cancel_after_polls(*polls);
                    let collected = collect(&query, &cancel);
                    assert!(
                        collected.is_none() || collected == complete,
                        "cancelled at poll {polls}"
                    );
                    collected.is_some()
                })
                .unwrap()
        };

        // One of 64 work items checks: 200 opening and 200 closing delimiters
        // are looked at, and 200 interpolations are emitted.
        let without_strings = EACH_DELIMITER.replace("@string", "@_ignored");
        assert!(checks(EACH_DELIMITER) - checks(&without_strings) >= 600 / 64);
    }

    /// The `a` looks like a line prefix to the inner string, but not to the
    /// outer one, which starts at the beginning of its line.
    #[test]
    fn lines_of_nested_interpolations_start_where_their_own_string_does() {
        let text = "`\n${ `${\na }` }`";

        let tokens = collect(
            &tree_sitter_javascript::LANGUAGE.into(),
            EACH_DELIMITER,
            text,
        );

        assert_eq!(covered(tokens, text), ["`", "`", "`", "`"]);
    }

    #[test]
    fn token_of_the_interpolation_itself_is_kept() {
        let text = "`a ${ b }`";

        let tokens = collect(
            &tree_sitter_javascript::LANGUAGE.into(),
            &format!("{EACH_DELIMITER} (template_substitution) @variable"),
            text,
        );

        assert_eq!(covered(tokens, text), ["`a ", "${ b }", "`"]);
    }

    #[test]
    fn no_break_spaces_in_an_interpolation_are_not_string_text() {
        let tokens = collect(
            &tree_sitter_javascript::LANGUAGE.into(),
            EACH_DELIMITER,
            "`a ${\u{a0}b\u{a0}}`",
        );

        let cuts: Vec<_> = tokens
            .iter()
            .filter(|token| token.kind == TokenKind::NoneCapture)
            .map(|token| (token.column, token.length))
            .collect();
        assert_eq!(cuts, [(3, 6)]);
    }

    /// Like the whole `${name}` in Perl, where only the braces are delimiters.
    #[test]
    fn token_around_the_interpolation_is_kept_inside_the_string() {
        let text = "`a ${[b]} c`";

        let tokens = collect(
            &tree_sitter_javascript::LANGUAGE.into(),
            r#"
            (template_string) @string
            (template_substitution) @variable
            (array "[" @punctuation.special "]" @punctuation.special)
            "#,
            text,
        );

        assert_eq!(covered(tokens, text), ["`a ", "${[b]}", " c`"]);
    }

    /// The interpolation looks like a line prefix to the string, but not to the
    /// statement.
    #[test]
    fn interpolation_mistaken_for_a_line_prefix_is_cut_out_of_other_tokens() {
        let text = "const s = `a\n${ b } c`";

        let tokens = collect(
            &tree_sitter_javascript::LANGUAGE.into(),
            &format!("{EACH_DELIMITER} (lexical_declaration) @comment"),
            text,
        );

        assert_eq!(covered(tokens, text), ["const s = ", "`a", " c`"]);
    }
}
