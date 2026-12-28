//! What an injected block's own grammar tells about its text.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tree_sitter::Tree;

use super::LanguageCoordinator;
use super::injection::parse_with_deadline;
use crate::text::lsp_lines;
use crate::text::shared_indentation::{IndentationOwner, LinePlace, LineSyntax, indentation_of};

/// How long one parse and the look at its tree may take. It is part of
/// answering a formatting request, and done without if it takes longer.
const PARSE_BUDGET: Duration = Duration::from_millis(500);

/// The grammar of an injected block, loaded when it is first asked.
#[derive(Clone)]
pub(crate) struct BlockGrammar {
    coordinator: Arc<LanguageCoordinator>,
    language: String,
}

impl std::fmt::Debug for BlockGrammar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("BlockGrammar").field(&self.language).finish()
    }
}

impl BlockGrammar {
    pub(crate) fn new(coordinator: &Arc<LanguageCoordinator>, language: &str) -> Self {
        Self {
            coordinator: Arc::clone(coordinator),
            language: language.to_string(),
        }
    }

    /// `grammar` under the name of `language`.
    #[cfg(test)]
    pub(crate) fn for_test(language: &str, grammar: tree_sitter::Language) -> Self {
        let coordinator = Arc::new(LanguageCoordinator::new());
        coordinator
            .language_registry_for_parallel()
            .register(language.to_string(), grammar);
        Self::new(&coordinator, language)
    }

    /// The token of `text` that owns each of the `indentations`, which are in
    /// text order, each at a line's start, and what each line opens with. `None`
    /// when the language has no grammar here, or `text` cannot be parsed in time.
    pub(crate) fn line_syntax(
        &self,
        text: &str,
        indentations: &[Range<usize>],
    ) -> Option<LineSyntax> {
        off_the_async_worker(|| {
            let (language, _) = self
                .coordinator
                .resolve_injection_language(&self.language, text)?;
            let mut parser = self
                .coordinator
                .create_document_parser_pool()
                .acquire(&language)?;
            let deadline = Instant::now() + PARSE_BUDGET;
            let tree = parse_with_deadline(&mut parser, text, None, deadline)?;
            Some(LineSyntax {
                owners: owners_in(&tree, text, indentations, deadline)?,
                places: places_in(&tree, text, deadline)?,
            })
        })
    }
}

/// Run what loads a grammar and parses, so that other requests go on.
fn off_the_async_worker<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// The parts of `tree` that the blanks in each of the `indentations` are text
/// of: a token that covers them, or what a node has for text of its own between
/// two of its children (some grammars make no node of a string's content).
/// `None` for blanks that only keep two tokens apart, and for all of them when
/// one is where `text` does not parse. Children are walked once for all
/// indentations: a list can have thousands.
fn owners_in(
    tree: &Tree,
    text: &str,
    indentations: &[Range<usize>],
    deadline: Instant,
) -> Option<Vec<Option<IndentationOwner>>> {
    let mut owners = vec![None; indentations.len()];
    let root = tree.root_node();
    let mut nodes = vec![(root, 0..indentations.len())];
    let mut cursor = tree.walk();
    while let Some((node, mut open)) = nodes.pop() {
        if Instant::now() >= deadline {
            return None;
        }
        // A comment moves as a whole, so where it opens counts.
        let owner = |bytes| IndentationOwner {
            bytes: if node.is_extra() {
                node.byte_range()
            } else {
                bytes
            },
            is_extra: node.is_extra(),
        };
        if node.child_count() == 0 {
            owners[open].fill(Some(owner(node.byte_range())));
            continue;
        }
        // The text between two children, and the indentations that are in it.
        let mut gaps: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let mut has_text = false;
        let mut end_of_last = node.start_byte();
        cursor.reset(node);
        let mut has_child = cursor.goto_first_child();
        while !open.is_empty() || !gaps.is_empty() {
            let child = has_child.then(|| cursor.node());
            let gap = end_of_last..child.map_or(node.end_byte(), |child| child.start_byte());
            has_text |= text.get(gap.clone()).is_some_and(is_text);
            let in_gap = open.start
                + indentations[open.clone()].partition_point(|range| range.end <= gap.end);
            if in_gap > open.start {
                // The grammar did not make out what is there.
                if node.is_error() {
                    return None;
                }
                // A node begins and ends with its text, not with what is around
                // it. That says nothing about blanks between its children: some
                // end with a line break that has no node.
                let is_at_an_edge = gap.start == node.start_byte() || gap.end == node.end_byte();
                if is_at_an_edge && node.id() != root.id() {
                    owners[open.start..in_gap].fill(Some(owner(gap)));
                } else {
                    gaps.push((gap, open.start..in_gap));
                }
                open.start = in_gap;
            }
            let Some(child) = child else { break };
            let reached = open.start
                + indentations[open.clone()]
                    .partition_point(|range| range.start < child.end_byte());
            let covered = open.start
                + indentations[open.start..reached].partition_point(|range| {
                    child.start_byte() <= range.start && range.end <= child.end_byte()
                });
            if covered > open.start {
                nodes.push((child, open.start..covered));
            }
            // One the child begins or ends in is the child's text.
            owners[covered..reached].fill(Some(IndentationOwner {
                bytes: child.byte_range(),
                is_extra: child.is_extra(),
            }));
            open.start = reached;
            end_of_last = child.end_byte();
            has_child = cursor.goto_next_sibling();
        }
        if has_text {
            for (gap, indentations) in gaps {
                owners[indentations].fill(Some(owner(gap)));
            }
        }
    }
    Some(owners)
}

/// A node whose children are being looked at.
struct OpenNode {
    id: usize,
    /// The line it opens on.
    line: usize,
    has_a_comment_ahead: bool,
    /// The line that its last child so far opens, if that is a sign.
    last_sign: Option<usize>,
}

/// What each line of `text` opens with in `tree`.
fn places_in(tree: &Tree, text: &str, deadline: Instant) -> Option<Vec<LinePlace>> {
    // Where each line starts, and its text.
    let mut starts = Vec::new();
    let mut start = 0;
    for (line, line_break) in lsp_lines(text) {
        starts.push((start, start + indentation_of(line).len()));
        start += line.len() + line_break.len();
    }
    let mut places = vec![LinePlace::default(); starts.len()];
    let mut peers = HashMap::new();
    let mut open: Vec<OpenNode> = Vec::new();
    let mut behind_comments: Vec<Range<usize>> = Vec::new();
    let mut is_behind_a_comment = false;
    let mut line = 0;
    let mut last_opened = None;
    let mut visited = 0_usize;
    let mut cursor = tree.walk();
    loop {
        visited += 1;
        if visited.is_multiple_of(1024) && Instant::now() >= deadline {
            return None;
        }
        // Nodes come in the order they start in, the outer ones first.
        let node = cursor.node();
        while starts
            .get(line + 1)
            .is_some_and(|(start, _)| *start <= node.start_byte())
        {
            line += 1;
        }
        let is_a_leaf = node.child_count() == 0;
        let opens_the_line = node.start_byte() == starts[line].1
            && node.end_byte() > node.start_byte()
            && !open.is_empty()
            && last_opened.replace(line) != Some(line);
        if let Some(parent) = open.last_mut() {
            parent.last_sign = (opens_the_line && is_a_leaf && !node.is_named()).then_some(line);
            if opens_the_line {
                let is_code = node.is_named() && !node.is_extra();
                let next = peers.len();
                places[line] = LinePlace {
                    peers: is_code
                        .then(|| *peers.entry((parent.id, node.kind_id())).or_insert(next)),
                    is_outermost: is_code && parent.id == tree.root_node().id(),
                    closes: None,
                    opens_with_a_comment: node.is_extra(),
                    has_code: false,
                    behind_a_comment: behind_comments.last().cloned(),
                };
            }
        }
        let has_a_comment_ahead = is_behind_a_comment && !node.is_extra();
        if node.is_extra() {
            // One behind code on its line is about that.
            is_behind_a_comment = node.start_byte() == starts[line].1;
        } else if is_a_leaf && node.end_byte() > node.start_byte() {
            is_behind_a_comment = false;
            // Some grammars have a node for a line break.
            let first = text.as_bytes()[node.start_byte()];
            places[line].has_code |= !first.is_ascii_whitespace();
        }
        if !node.is_extra() && cursor.goto_first_child() {
            if has_a_comment_ahead {
                behind_comments.push(node.byte_range());
            }
            open.push(OpenNode {
                id: node.id(),
                line,
                has_a_comment_ahead,
                last_sign: None,
            });
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(places);
            }
            let closed = open.pop()?;
            if let Some(sign) = closed.last_sign.filter(|sign| *sign > closed.line) {
                places[sign].closes = Some(closed.line);
            }
            if closed.has_a_comment_ahead {
                behind_comments.pop();
            }
        }
    }
}

/// Whether what a node has between its children is text. Lone signs there are
/// ones that carry the code over line breaks.
fn is_text(gap: &str) -> bool {
    gap.split_whitespace().any(|word| {
        let mut signs = word.chars();
        signs.next().is_some_and(char::is_alphanumeric) || signs.next().is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// The owner of the indentation of each line of `text` that has one.
    fn owners(language: tree_sitter::Language, text: &str) -> Vec<Option<&str>> {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("compatible");
        let tree = parser.parse(text, None).expect("no deadline is set");
        let mut start = 0;
        let mut indentations = Vec::new();
        for line in text.split_inclusive('\n') {
            let width = line.len() - line.trim_start().len();
            if width > 0 {
                indentations.push(start..start + width);
            }
            start += line.len();
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        owners_in(&tree, text, &indentations, deadline)
            .expect("in time")
            .into_iter()
            .map(|owner| owner.map(|owner| &text[owner.bytes]))
            .collect()
    }

    #[rstest]
    #[case::code("if a; then\n  b\n  c\nfi\n", &[None, None])]
    #[case::raw_string("a '\n  b'\n", &[Some("'\n  b'")])]
    #[case::string("a \"\n  b\n  $c\"\n", &[Some("  b"), Some("  $")])]
    #[case::closing_quote("a \"\n  b\n  \"\n", &[Some("  b"), Some("  \"")])]
    #[case::heredoc("a <<E\nb $c\n  d\nE\n", &[Some("  d\n")])]
    // The line break ahead of `fi` is in the clause, but in no child of it.
    #[case::clause("if a; then\n  b\nelif c; then\n    d\nfi\n", &[None, None])]
    #[case::continued("a \\\n  b\n", &[None])]
    #[case::continued_twice("a \\\n  \\\n  b\n", &[None, None])]
    #[case::substitution("a=\"$(\n  b\n)\"\n", &[None])]
    fn a_bash_token_owns_the_indentation_in_it(
        #[case] text: &str,
        #[case] expected: &[Option<&str>],
    ) {
        assert_eq!(owners(tree_sitter_bash::LANGUAGE.into(), text), expected);
    }

    #[rstest]
    #[case::code("if (a) {\n  b(\n    c)\n}\n", &[None, None])]
    #[case::template("a = `\n  b ${c}\n  d`\n", &[Some("\n  b "), Some("\n  d")])]
    #[case::not_ascii("a = `é${b}é\n  é`\n", &[Some("é\n  é")])]
    #[case::closing_quote("a = `${b}\n  `\n", &[Some("\n  ")])]
    #[case::comment("/* a\n  b */\n", &[Some("/* a\n  b */")])]
    fn a_javascript_token_owns_the_indentation_in_it(
        #[case] text: &str,
        #[case] expected: &[Option<&str>],
    ) {
        assert_eq!(
            owners(tree_sitter_javascript::LANGUAGE.into(), text),
            expected
        );
    }

    #[test]
    fn a_python_string_owns_the_indentation_in_it() {
        assert_eq!(
            owners(
                tree_sitter_python::LANGUAGE.into(),
                "if a:\n  b = \"\"\"\n  c\n  \"\"\"\n"
            ),
            [None, Some("\n  c\n  "), Some("\n  c\n  ")]
        );
    }

    /// The node of the string's text has the escape sequence for its child.
    #[rstest]
    #[case::with_text("a = \"\"\"\n  \\t b\n  c\"\"\"\n", &[Some("\n  "), Some(" b\n  c")])]
    #[case::ahead_of_the_end("a = \"\"\"\\t\n  \"\"\"\n", &[Some("\n  ")])]
    #[case::alone("a = \"\"\"\n  \\t\"\"\"\n", &[Some("\n  ")])]
    fn a_line_that_opens_with_a_child_of_a_token_is_the_tokens(
        #[case] text: &str,
        #[case] expected: &[Option<&str>],
    ) {
        assert_eq!(owners(tree_sitter_python::LANGUAGE.into(), text), expected);
    }

    /// The marks a comment is between are its children, its text is not.
    #[test]
    fn a_rust_comment_is_the_owner_as_a_whole() {
        assert_eq!(
            owners(
                tree_sitter_rust::LANGUAGE.into(),
                "  /* a\n   * b */\nfn c() {}\n"
            ),
            [None, Some("/* a\n   * b */")]
        );
    }

    /// The grammar has no node for what is between the quotes.
    #[test]
    fn a_yaml_scalar_owns_the_indentation_in_it() {
        assert_eq!(
            owners(
                tree_sitter_yaml::LANGUAGE.into(),
                "a:\n  b: \"c\n    d\n    \"\n"
            ),
            [None, Some("c\n    d\n    "), Some("c\n    d\n    ")]
        );
    }

    fn places(language: tree_sitter::Language, text: &str) -> Vec<LinePlace> {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("compatible");
        let tree = parser.parse(text, None).expect("no deadline is set");
        let deadline = Instant::now() + Duration::from_secs(60);
        places_in(&tree, text, deadline).expect("in time")
    }

    #[test]
    fn nodes_of_one_kind_in_one_parent_are_peers() {
        let places = places(
            tree_sitter_javascript::LANGUAGE.into(),
            "a();\nif (b) {\n  c();\n\n  d();\n}\ne();\n",
        );
        let peers: Vec<_> = places.iter().map(|place| place.peers).collect();
        assert_eq!(peers[0], peers[6]);
        assert_eq!(peers[2], peers[4]);
        assert_ne!(peers[0], peers[1]);
        assert_ne!(peers[0], peers[2]);
        assert_eq!((peers[3], peers[5]), (None, None));
        let is_outermost: Vec<_> = places.iter().map(|place| place.is_outermost).collect();
        assert_eq!(
            is_outermost,
            [true, true, false, false, false, false, true, false]
        );
    }

    /// The first operand opens a line of its own as the whole does.
    #[test]
    fn a_line_opens_with_the_outermost_node_there() {
        let places = places(tree_sitter_bash::LANGUAGE.into(), "a |\n  b |\n  c\n");
        assert_ne!(places[0].peers, places[1].peers);
        assert_eq!(places[1].peers, places[2].peers);
    }

    #[test]
    fn a_line_that_opens_with_the_last_sign_of_a_node_closes_it() {
        let places = places(
            tree_sitter_javascript::LANGUAGE.into(),
            "a = [\n  {\n    b: 1\n  }\n];\nc(d\n  .e)\n",
        );
        let closes: Vec<_> = places.iter().map(|place| place.closes).collect();
        assert_eq!(
            closes,
            [None, None, None, Some(1), Some(0), None, None, None]
        );
    }

    /// Bash has a node for the line break behind the comment.
    #[test]
    fn code_can_be_behind_a_comment_on_its_line() {
        let has_code = |language, text| {
            let places = places(language, text);
            places
                .iter()
                .map(|place| place.has_code)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            has_code(tree_sitter_bash::LANGUAGE.into(), "# a\nb # c\n"),
            [false, true, false]
        );
        assert_eq!(
            has_code(
                tree_sitter_javascript::LANGUAGE.into(),
                "/* a\n*/ b\n/* c */ d();\n"
            ),
            [false, true, true, false]
        );
    }

    #[test]
    fn a_comment_is_ahead_of_the_code_on_the_next_line() {
        let text = "// a\nb(\n  c); // d\ne(\n  f);\n";
        let places = places(tree_sitter_javascript::LANGUAGE.into(), text);
        let behind: Vec<_> = places
            .iter()
            .map(|place| place.behind_a_comment.clone().map(|node| &text[node]))
            .collect();
        assert_eq!(behind, [None, None, Some("b(\n  c)"), None, None, None]);
        let opens_with_a_comment: Vec<_> = places
            .iter()
            .map(|place| place.opens_with_a_comment)
            .collect();
        assert_eq!(
            opens_with_a_comment,
            [true, false, false, false, false, false]
        );
    }

    #[test]
    fn blanks_where_the_text_does_not_parse_are_not_known() {
        let grammar = BlockGrammar::for_test("x", tree_sitter_javascript::LANGUAGE.into());
        let owner = |text, indentation| {
            grammar
                .line_syntax(text, std::slice::from_ref(&indentation))
                .map(|syntax| syntax.owners)
        };
        assert_eq!(owner("a(\n  b)\n", 3..5), Some(vec![None]));
        assert_eq!(owner("a ( = \n  ] b\n", 7..9), None);
    }

    #[test]
    fn a_language_without_a_grammar_is_not_known() {
        let grammar = BlockGrammar::new(&Arc::new(LanguageCoordinator::new()), "nothing");
        let indentation = 2..4;
        assert!(
            grammar
                .line_syntax("a\n  b\n", std::slice::from_ref(&indentation))
                .is_none()
        );
    }
}
