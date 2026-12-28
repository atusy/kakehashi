//! Fences nested in Markdown containers, for the property tests of what is
//! written into a region: made from their parts, and read back as discovery
//! reads them.

use crate::language::injection::{InjectionResolver, ResolvedInjection};
use crate::language::{LanguageCoordinator, NodeTracker};
use proptest::prelude::*;

const QUERY: &str = r#"
    (fenced_code_block
      (info_string (language) @injection.language)
      (code_fence_content) @injection.content)
"#;

/// The first fence of `host`, as discovery resolves it.
pub(super) fn resolve(host: &str) -> Option<ResolvedInjection> {
    let language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language).expect("markdown grammar");
    let tree = parser.parse(host, None).expect("parse markdown");
    let query = tree_sitter::Query::new(&language, QUERY).expect("valid query");
    let mut resolved = InjectionResolver::resolve_all(
        &LanguageCoordinator::new(),
        &NodeTracker::new(),
        &url::Url::parse("file:///round_trip.md").expect("valid url"),
        &tree,
        host,
        &query,
        0,
    );
    (resolved.len() == 1).then(|| resolved.remove(0))
}

/// How a fence is nested: what stands above it, the prefix of its
/// lines of text, and the forms its blank lines take.
#[derive(Debug, Clone)]
pub(super) struct Container {
    pub(super) above: &'static str,
    pub(super) prefix: &'static str,
    pub(super) blank: &'static [&'static str],
}

/// Markdown reads a space or tab behind this prefix as the marker's.
pub(super) const BARE_MARKER: &str = ">";

pub(super) const CONTAINERS: &[Container] = &[
    Container {
        above: "",
        prefix: "> ",
        blank: &[">", "> ", ">\t", " >", ">  ", " >  ", ">\t\t"],
    },
    Container {
        above: "",
        prefix: BARE_MARKER,
        blank: &[">", "> ", ">\t", " >", ">  ", " >  ", ">\t\t"],
    },
    Container {
        above: "- item\n\n",
        prefix: "  ",
        blank: &["", "  ", " ", "\t", "   ", "\t\t", " \t"],
    },
    Container {
        above: "1.  item\n\n",
        prefix: "    ",
        blank: &["", "    ", "  ", "\t", "      ", "\t ", "  \t"],
    },
    Container {
        above: "10.   item\n\n",
        prefix: "      ",
        blank: &["", "      ", "\t", "\t ", "\t\t", "       "],
    },
    Container {
        above: "- outer\n  - inner\n\n",
        prefix: "    ",
        blank: &["", "    ", "  ", "     ", "\t\t"],
    },
    Container {
        above: "> - item\n>\n",
        prefix: ">   ",
        blank: &[">", ">   ", "> ", ">\t", " >", ">     ", ">\t\t", " >    "],
    },
];

/// A fence's lines as written: `Ok` a line of text, `Err` a blank
/// line in the container's n-th form.
pub(super) type Line = Result<&'static str, usize>;

/// A nested fence with at least one line. Behind a bare marker no line
/// of text is indented: it would have another prefix than the rest.
pub(super) fn document() -> impl Strategy<Value = (Container, Vec<Line>)> {
    let line = prop_oneof![
        3 => prop_oneof![
            Just("a"),
            Just("b = 1"),
            Just("  indented"),
            Just("\tx"),
            Just("if y then")
        ]
        .prop_map(Ok),
        2 => (0usize..20).prop_map(Err),
    ];
    (
        proptest::sample::select(CONTAINERS),
        proptest::collection::vec(line, 1..6),
    )
        .prop_map(|(container, mut lines)| {
            if container.prefix == BARE_MARKER {
                for line in lines.iter_mut().flatten() {
                    *line = line.trim_start();
                }
            }
            (container, lines)
        })
}

/// `text`, the lines of a fence that `host` has from `first_line` on, as
/// Markdown reads it back: a line written right behind a bare marker
/// loses the space or tab it opens with.
pub(super) fn read_behind_bare_markers(text: &str, host: &str, first_line: usize) -> String {
    let host_lines = crate::text::lsp_lines(host).skip(first_line);
    crate::text::lsp_lines(text)
        .zip(host_lines)
        .flat_map(|((line, line_break), (host_line, _))| {
            let loses_one =
                line.starts_with([' ', '\t']) && host_line.strip_prefix(BARE_MARKER) == Some(line);
            [&line[usize::from(loses_one)..], line_break]
        })
        .collect()
}

pub(super) fn host_of(container: &Container, lines: &[Line], line_break: &str) -> String {
    let mut host = format!("# T\n\n{}{}```lua\n", container.above, container.prefix);
    for line in lines {
        match line {
            Ok(content) => host.push_str(&format!("{}{content}\n", container.prefix)),
            Err(form) => {
                host.push_str(container.blank[form % container.blank.len()]);
                host.push('\n');
            }
        }
    }
    host.push_str(&format!("{}```\n\nafter\n", container.prefix));
    host.replace('\n', line_break)
}

/// `text` with nothing on its blank lines: whitespace a blank line
/// ends with may go when the line is joined to another.
pub(super) fn without_blanks(text: &str) -> String {
    crate::text::lsp_lines(text)
        .flat_map(|(line, line_break)| {
            let blank = line.trim_matches([' ', '\t']).is_empty();
            [if blank { "" } else { line }, line_break]
        })
        .collect()
}
