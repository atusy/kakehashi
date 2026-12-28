//! What an injected block's own grammar tells about its text.

use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tree_sitter::Tree;

use super::LanguageCoordinator;
use super::injection::parse_with_deadline;
use crate::text::shared_indentation::{IndentationOwner, LineSyntax};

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
    /// text order, each at a line's start. `None` when the language has no
    /// grammar here, or `text` cannot be parsed in time.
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
