use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, RwLock};

use crate::error::LockResultExt;
use regex::Regex;
use tree_sitter::{Query, QueryCapture, QueryMatch};

/// Cache for compiled regexes converted from Lua patterns.
/// Avoids recompiling the same pattern on every invocation during
/// semantic token highlighting of large files.
///
/// Stored as `Arc<Regex>` (not `Regex`) and shared by reference: a `Regex`
/// owns an internal pool of lazy-DFA caches, and `Regex::clone` would hand each
/// caller a *fresh, empty* pool — forcing the lazy DFA to rebuild its transition
/// table on the first match of every call. Sharing one `Arc<Regex>` keeps a
/// single pool alive across all predicate checks (the pool is internally
/// thread-safe, so the parallel injection workers reuse it too), which removes
/// the per-call `Cache::new`/`init_cache` that dominated the hot path.
///
/// A `RwLock` (not `Mutex`) because the cache is overwhelmingly read-only after
/// warmup: every predicate check on the hot path is a lookup, so a shared read
/// lock lets the parallel injection workers proceed concurrently; only the rare
/// first-compile of a pattern takes the write lock.
///
/// Unbounded by design: patterns originate from static `.scm` query files,
/// not user input, so the total number of unique entries is bounded by the
/// finite set of `#lua-match?` / `#not-lua-match?` patterns across all
/// loaded languages (typically well under 100).
static LUA_REGEX_CACHE: LazyLock<RwLock<HashMap<String, Option<Arc<Regex>>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Byte-oriented regexes for Lua `string.gsub`, whose matching unit is a byte.
static LUA_BYTES_REGEX_CACHE: LazyLock<RwLock<HashMap<String, Option<Arc<regex::bytes::Regex>>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Check if a capture passes all predicates returned by
/// [`Query::general_predicates`] for the capture's pattern.
///
/// This covers Neovim-specific predicates like `#lua-match?` that tree-sitter
/// does not handle as built-in text predicates. Built-in predicates (`#eq?`,
/// `#match?`, `#any-of?`, etc.) are auto-applied by `QueryCursor::matches()`
/// in tree-sitter 0.26+ and never appear in `general_predicates()`.
pub(crate) fn check_predicate(
    query: &Query,
    match_: &QueryMatch,
    capture: &QueryCapture,
    text: &str,
) -> bool {
    let general_predicates = query.general_predicates(match_.pattern_index);

    for predicate in general_predicates {
        // Skip predicates that don't target this capture
        let Some(tree_sitter::QueryPredicateArg::Capture(capture_id)) = predicate.args.first()
        else {
            continue;
        };
        if *capture_id != capture.index {
            continue;
        }

        let node = capture.node;
        let Some(node_text) = text.get(node.start_byte()..node.end_byte()) else {
            continue;
        };

        match predicate.operator.as_ref() {
            "lua-match?" => {
                if !check_lua_match(predicate.args.get(1), node_text) {
                    return false;
                }
            }
            "not-lua-match?" => {
                if check_lua_match(predicate.args.get(1), node_text) {
                    return false;
                }
            }
            "contains?" => {
                if !check_contains(&predicate.args[1..], node_text) {
                    return false;
                }
            }
            "has-parent?" => {
                if !check_has_parent(&predicate.args[1..], node) {
                    return false;
                }
            }
            "not-has-parent?" => {
                if check_has_parent(&predicate.args[1..], node) {
                    return false;
                }
            }
            "has-ancestor?" => {
                if !check_has_ancestor(&predicate.args[1..], node) {
                    return false;
                }
            }
            "not-has-ancestor?" => {
                if check_has_ancestor(&predicate.args[1..], node) {
                    return false;
                }
            }
            unknown => {
                log::debug!(
                    target: "kakehashi::query",
                    "Unrecognized general predicate: #{}",
                    unknown
                );
            }
        }
    }

    true
}

/// Evaluate a match's general predicates the way Neovim's `iter_matches`
/// does (`Query:_match_predicates` in runtime/lua/vim/treesitter/query.lua):
/// each predicate is computed once over **all nodes of its capture**, a
/// `not-` prefix negates that aggregate once, and one false predicate
/// rejects the whole match.
///
/// Aggregation per operator mirrors Neovim's handlers:
/// - `lua-match?`: ALL nodes of the capture must satisfy;
/// - `contains?`: ANY node of the capture must satisfy;
/// - `has-parent?` / `has-ancestor?`: ANY node suffices;
/// - a capture with no nodes is vacuously true;
/// - unknown operators (including the unimplemented `any-*` family) are
///   skipped permissively, as everywhere else in kakehashi.
///
/// This is deliberately distinct from [`check_predicate`]'s per-capture
/// model used by highlighting: per-node negation (`!m(a) && !m(b)`) is NOT
/// `!(m(a) && m(b))`, and per-node ALL for has-parent? is NOT Neovim's ANY —
/// both diverge exactly when a capture matches multiple nodes.
pub(crate) fn check_match_predicates(query: &Query, match_: &QueryMatch, text: &str) -> bool {
    for predicate in query.general_predicates(match_.pattern_index) {
        let (operator, should_match) = match predicate.operator.as_ref().strip_prefix("not-") {
            Some(base) => (base, false),
            None => (predicate.operator.as_ref(), true),
        };

        // A first argument that isn't a capture (e.g. a typo-quoted
        // "capture") selects no nodes — Neovim indexes match[predicate[2]]
        // with the raw argument and gets none. The handler then answers
        // vacuous true, which `not-` inverts into a rejection: a malformed
        // negated predicate fails closed instead of leaking matches.
        let capture_id = match predicate.args.first() {
            Some(tree_sitter::QueryPredicateArg::Capture(id)) => Some(*id),
            _ => None,
        };
        let nodes = || {
            match_
                .captures()
                .iter()
                .filter(|c| Some(c.index) == capture_id)
                .map(|c| c.node)
        };
        // A node whose span doesn't slice as UTF-8 cannot satisfy positive
        // ANY predicates like #contains?: otherwise one stale capture would
        // make the whole match pass.
        let node_text = |node: tree_sitter::Node| text.get(node.start_byte()..node.end_byte());
        let predicate_tail = predicate.args.get(1..).unwrap_or(&[]);

        let aggregate = match operator {
            "lua-match?" => nodes()
                .all(|n| node_text(n).is_none_or(|t| check_lua_match(predicate.args.get(1), t))),
            "contains?" => any_or_vacuously_true(nodes(), |n| {
                node_text(n).is_some_and(|t| check_contains(predicate_tail, t))
            }),
            // Neovim: vacuously true with no nodes, otherwise ANY node hit.
            "has-parent?" => {
                any_or_vacuously_true(nodes(), |n| check_has_parent(predicate_tail, n))
            }
            "has-ancestor?" => {
                any_or_vacuously_true(nodes(), |n| check_has_ancestor(predicate_tail, n))
            }
            unknown => {
                log::debug!(
                    target: "kakehashi::query",
                    "Unrecognized general predicate: #{}",
                    unknown
                );
                continue;
            }
        };

        if aggregate != should_match {
            return false;
        }
    }

    true
}

/// Neovim's any-node aggregation for `has-parent?`/`has-ancestor?`:
/// vacuously true when the capture selected no nodes, otherwise true
/// when ANY node passes. Single pass over the nodes.
fn any_or_vacuously_true<N>(
    mut nodes: impl Iterator<Item = N>,
    mut check: impl FnMut(N) -> bool,
) -> bool {
    match nodes.next() {
        None => true,
        Some(first) => check(first) || nodes.any(check),
    }
}

/// Check lua-match? predicate - returns true if pattern matches or on error (permissive)
fn check_lua_match(arg: Option<&tree_sitter::QueryPredicateArg>, node_text: &str) -> bool {
    let Some(tree_sitter::QueryPredicateArg::String(pattern_str)) = arg else {
        return true; // No pattern arg, pass through
    };

    let re = get_or_compile_lua_regex(pattern_str);
    match re {
        Some(re) => re.is_match(node_text),
        None => true, // Compilation failed, pass through (permissive)
    }
}

/// Get a cached compiled regex for a Lua pattern, or compile and cache it.
/// Returns `None` if the pattern cannot be compiled (parse/convert/compile error).
///
/// Returns an `Arc<Regex>` (a refcount bump) so the shared regex's lazy-DFA
/// cache pool is reused across calls — see [`LUA_REGEX_CACHE`].
fn get_or_compile_lua_regex(pattern_str: &str) -> Option<Arc<Regex>> {
    // Fast path: a shared read lock, so parallel injection workers look up
    // concurrently (this is the hot path — one lookup per predicate check).
    {
        let cache = LUA_REGEX_CACHE
            .read()
            .recover_poison("query_predicates::get_or_compile_lua_regex (read)");
        if let Some(cached) = cache.get(pattern_str) {
            return cached.clone();
        }
    }

    // Miss (only the first time a pattern is seen): compile *outside* the lock so
    // the CPU-bound Regex::new doesn't block other workers, then insert under a
    // brief write lock. A concurrent miss on the same pattern just recompiles;
    // `or_insert` keeps whichever landed first — the same regex either way.
    let result = compile_lua_regex(pattern_str).map(Arc::new);
    LUA_REGEX_CACHE
        .write()
        .recover_poison("query_predicates::get_or_compile_lua_regex (write)")
        .entry(pattern_str.to_string())
        .or_insert(result)
        .clone()
}

fn get_or_compile_lua_bytes_regex(pattern_str: &str) -> Option<Arc<regex::bytes::Regex>> {
    {
        let cache = LUA_BYTES_REGEX_CACHE
            .read()
            .recover_poison("query_predicates::get_or_compile_lua_bytes_regex (read)");
        if let Some(cached) = cache.get(pattern_str) {
            return cached.clone();
        }
    }

    let result = compile_lua_bytes_regex(pattern_str).map(Arc::new);
    LUA_BYTES_REGEX_CACHE
        .write()
        .recover_poison("query_predicates::get_or_compile_lua_bytes_regex (write)")
        .entry(pattern_str.to_string())
        .or_insert(result)
        .clone()
}

/// Apply Lua's byte-oriented string `gsub` replacement notation.
#[cfg(test)]
fn lua_gsub(pattern: &str, replacement: &str, text: &str) -> Option<String> {
    String::from_utf8(lua_gsub_bytes(pattern, replacement, text.as_bytes())?).ok()
}

/// Apply Lua `gsub` without requiring intermediate byte strings to be UTF-8.
pub(crate) fn lua_gsub_bytes(pattern: &str, replacement: &str, text: &[u8]) -> Option<Vec<u8>> {
    if has_lua_position_capture(pattern) {
        return None;
    }
    let regex = get_or_compile_lua_bytes_regex(pattern)?;
    let replacement = lua_replacement_to_regex(replacement, regex.captures_len())?;
    let mut result = Vec::with_capacity(text.len());
    let mut copied_until = 0;
    let mut search_from = 0;
    while search_from <= text.len() {
        let Some(captures) = regex.captures_at(text, search_from) else {
            break;
        };
        let matched = captures.get(0)?;
        result.extend_from_slice(&text[copied_until..matched.start()]);
        captures.expand(replacement.as_bytes(), &mut result);
        copied_until = matched.end();
        if matched.is_empty() {
            if matched.start() == text.len() {
                break;
            }
            search_from = matched.start() + 1;
        } else {
            // Unlike Regex::captures_iter, Lua permits one empty match at the
            // end of a preceding nonempty match (e.g. `("a"):gsub("a*",
            // "x") == "xx"`). Search from that exact boundary.
            search_from = matched.end();
        }
    }
    result.extend_from_slice(&text[copied_until..]);
    Some(result)
}

fn has_lua_position_capture(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut index = 0;
    let mut in_class = false;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => index = (index + 2).min(bytes.len()),
            b'[' if !in_class => {
                in_class = true;
                index += 1;
                if bytes.get(index) == Some(&b'^') {
                    index += 1;
                }
                if bytes.get(index) == Some(&b']') {
                    index += 1;
                }
            }
            b']' if in_class => {
                in_class = false;
                index += 1;
            }
            b'(' if !in_class && bytes.get(index + 1) == Some(&b')') => return true,
            _ => index += 1,
        }
    }
    false
}

fn lua_replacement_to_regex(replacement: &str, captures_len: usize) -> Option<String> {
    let mut converted = String::with_capacity(replacement.len());
    let mut chars = replacement.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '%' => match chars.next()? {
                '%' => converted.push('%'),
                digit @ '0'..='9' => {
                    let mut capture = digit.to_digit(10)? as usize;
                    if capture == 1 && captures_len == 1 {
                        capture = 0;
                    } else if capture >= captures_len {
                        return None;
                    }
                    converted.push_str("${");
                    converted.push_str(&capture.to_string());
                    converted.push('}');
                }
                _ => return None,
            },
            '$' => converted.push_str("$$"),
            _ => converted.push(ch),
        }
    }
    Some(converted)
}

/// Compile a Lua pattern string into a Regex. Returns None on any error.
fn compile_lua_regex(pattern_str: &str) -> Option<Regex> {
    let regex_str = lua_regex_source(pattern_str)?;
    match Regex::new(&regex_str) {
        Ok(re) => Some(re),
        Err(err) => {
            log::info!(
                target: "kakehashi::query",
                "Failed to compile regex from lua-pattern: {} ({err:?})",
                regex_str
            );
            None
        }
    }
}

fn compile_lua_bytes_regex(pattern_str: &str) -> Option<regex::bytes::Regex> {
    let regex_str = lua_regex_source(pattern_str)?;
    match regex::bytes::RegexBuilder::new(&regex_str)
        .unicode(false)
        .dot_matches_new_line(true)
        .build()
    {
        Ok(re) => Some(re),
        Err(err) => {
            log::info!(
                target: "kakehashi::query",
                "Failed to compile byte regex from lua-pattern: {} ({err:?})",
                regex_str
            );
            None
        }
    }
}

fn lua_regex_source(pattern_str: &str) -> Option<String> {
    let parsed_pattern = match lua_pattern::parse(pattern_str) {
        Ok(p) => p,
        Err(_) => {
            log::info!(
                target: "kakehashi::query",
                "Invalid lua-pattern: {}",
                pattern_str
            );
            return None;
        }
    };

    let regex_str = match lua_pattern::try_to_regex(&parsed_pattern, false, false) {
        Ok(s) => s,
        Err(err) => {
            log::info!(
                target: "kakehashi::query",
                "Failed to convert lua-pattern to regex: {} ({err:?})",
                pattern_str
            );
            return None;
        }
    };

    Some(regex_str)
}

/// Check contains? predicate - returns true if ANY string arg is a substring of node_text.
///
/// Non-string args (captures) are skipped permissively — they don't affect the result.
/// Zero string args yields true, matching the previous permissive behavior for malformed queries.
fn check_contains(args: &[tree_sitter::QueryPredicateArg], node_text: &str) -> bool {
    let mut string_args = args.iter().filter_map(|arg| match arg {
        tree_sitter::QueryPredicateArg::String(s) => Some(s.as_ref()),
        _ => None,
    });
    match string_args.next() {
        None => true,
        Some(first) => node_text.contains(first) || string_args.any(|s| node_text.contains(s)),
    }
}

/// Check has-parent? predicate - returns true if direct parent's kind matches ANY string arg
fn check_has_parent(args: &[tree_sitter::QueryPredicateArg], node: tree_sitter::Node) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    let parent_kind = parent.kind();
    args.iter().any(|arg| {
        let tree_sitter::QueryPredicateArg::String(s) = arg else {
            return false;
        };
        parent_kind == s.as_ref()
    })
}

/// Check has-ancestor? predicate - walks parent chain, true if any ancestor's kind matches any arg
fn check_has_ancestor(args: &[tree_sitter::QueryPredicateArg], node: tree_sitter::Node) -> bool {
    let kind_args: HashSet<&str> = args
        .iter()
        .filter_map(|arg| match arg {
            tree_sitter::QueryPredicateArg::String(s) => Some(s.as_ref()),
            _ => None,
        })
        .collect();

    let mut current = node.parent();
    while let Some(ancestor) = current {
        if kind_args.contains(ancestor.kind()) {
            return true;
        }
        current = ancestor.parent();
    }
    false
}

/// Yield the captures of `match_` that pass all general predicates, lazily.
///
/// Returns an iterator rather than a `Vec` so the hot token-collection loop
/// (one call per query match on every semantic-tokens request) avoids a
/// per-match heap allocation. `QueryCapture` is `Copy`, so yielding owned
/// values is free.
pub(crate) fn filter_captures<'a, 'tree: 'a>(
    query: &'a Query,
    match_: &'a QueryMatch<'a, 'tree>,
    text: &'a str,
) -> impl Iterator<Item = QueryCapture<'tree>> + 'a {
    match_
        .captures()
        .iter()
        .filter(move |capture| check_predicate(query, match_, capture, text))
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use streaming_iterator::StreamingIterator;
    use tree_sitter::{Parser, QueryCursor};

    /// Helper to collect capture texts from a query using filter_captures
    fn collect_filtered_captures(source_code: &str, query_str: &str) -> Vec<String> {
        let mut parser = Parser::new();
        let language = tree_sitter_rust::LANGUAGE.into();
        parser.set_language(&language).unwrap();

        let tree = parser.parse(source_code, None).unwrap();
        let root_node = tree.root_node();

        let query = Query::new(&language, query_str).unwrap();
        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(&query, root_node, source_code.as_bytes());

        let mut results = Vec::new();
        while let Some(match_) = matches.next() {
            let filtered = filter_captures(&query, match_, source_code);
            for capture in filtered {
                let text = &source_code[capture.node.start_byte()..capture.node.end_byte()];
                results.push(text.to_string());
            }
        }
        results
    }

    #[test]
    fn lua_gsub_converts_lua_replacement_escapes() {
        assert_eq!(
            lua_gsub(".", "x", "あ").as_deref(),
            Some("xxx"),
            "Lua patterns operate on bytes rather than Unicode scalars"
        );
        assert_eq!(lua_gsub(".", "x", "a\nb").as_deref(), Some("xxx"));
        assert_eq!(lua_gsub("a*", "x", "a").as_deref(), Some("xx"));
        assert_eq!(lua_gsub(".*", "x", "abc").as_deref(), Some("xx"));
        assert_eq!(lua_gsub("a*", "x", "ba").as_deref(), Some("xbxx"));
        assert_eq!(lua_gsub("^.*$", "x", "abc").as_deref(), Some("x"));
        assert_eq!(lua_gsub("[]()]", "x", "]()").as_deref(), Some("xxx"));
        let intermediate = lua_gsub_bytes("^.", "", "é".as_bytes()).unwrap();
        assert!(std::str::from_utf8(&intermediate).is_err());
        let final_text = lua_gsub_bytes(".", "x", &intermediate).unwrap();
        assert_eq!(String::from_utf8(final_text).unwrap(), "x");
        assert_eq!(
            lua_gsub("%w+", "[%0] %% $", "abc").as_deref(),
            Some("[abc] % $")
        );
        assert_eq!(
            lua_gsub("(%a+)", "%10", "abc").as_deref(),
            Some("abc0"),
            "Lua %10 means capture 1 followed by a literal zero"
        );
        assert_eq!(
            lua_gsub("(%a+)", "%1_lang", "abc").as_deref(),
            Some("abc_lang")
        );
        assert_eq!(
            lua_gsub("%a+", "%1", "abc").as_deref(),
            Some("abc"),
            "Lua aliases %1 to the whole match when the pattern has no captures"
        );
        assert_eq!(
            lua_gsub("(%a+)", "%2", "abc"),
            None,
            "out-of-range Lua capture references are invalid"
        );
        assert_eq!(
            lua_gsub("()a", "%1", "abc"),
            None,
            "Lua position captures must not be misread as empty text captures"
        );
    }

    #[test]
    fn lua_match_predicates() {
        let source_code = r#"
            fn main() {
                let number = 123;
                let CONSTANT = 456;
                let mixed_Case = 789;
                let snake_case = 0;
            }
        "#;

        let found_numbers = collect_filtered_captures(
            source_code,
            r#"((integer_literal) @number (#lua-match? @number "^%d+$"))"#,
        );
        assert!(found_numbers.contains(&"123".to_string()));
        assert!(found_numbers.contains(&"456".to_string()));
        assert!(found_numbers.contains(&"789".to_string()));

        let found_constants = collect_filtered_captures(
            source_code,
            r#"((identifier) @constant (#lua-match? @constant "^[A-Z][A-Z_0-9]*$"))"#,
        );
        assert!(found_constants.contains(&"CONSTANT".to_string()));
        assert!(!found_constants.contains(&"mixed_Case".to_string()));
        assert!(!found_constants.contains(&"snake_case".to_string()));

        let found_words = collect_filtered_captures(
            source_code,
            r#"((identifier) @word (#lua-match? @word "^[%w_]+$"))"#,
        );
        assert!(found_words.contains(&"main".to_string()));
        assert!(found_words.contains(&"number".to_string()));
        assert!(found_words.contains(&"CONSTANT".to_string()));
        assert!(found_words.contains(&"mixed_Case".to_string()));
        assert!(found_words.contains(&"snake_case".to_string()));
    }

    #[test]
    fn lua_match_with_anchors() {
        let source_code = r#"
            fn test_function() {
                let x = 1;
            }
        "#;

        let found_funcs = collect_filtered_captures(
            source_code,
            r#"((identifier) @func (#lua-match? @func "^test"))"#,
        );
        assert!(found_funcs.contains(&"test_function".to_string()));
        assert!(!found_funcs.contains(&"x".to_string()));

        let found_suffix = collect_filtered_captures(
            source_code,
            r#"((identifier) @func_suffix (#lua-match? @func_suffix "function$"))"#,
        );
        assert!(found_suffix.contains(&"test_function".to_string()));
    }

    #[test]
    fn lua_match_quantifiers() {
        let source_code = r#"
            fn main() {
                let a = 1;
                let ab = 2;
                let abc = 3;
                let abcd = 4;
            }
        "#;

        let found = collect_filtered_captures(
            source_code,
            r#"((identifier) @multi (#lua-match? @multi "^a%l+$"))"#,
        );
        assert!(!found.contains(&"a".to_string()));
        assert!(found.contains(&"ab".to_string()));
        assert!(found.contains(&"abc".to_string()));
        assert!(found.contains(&"abcd".to_string()));

        let found_any = collect_filtered_captures(
            source_code,
            r#"((identifier) @any (#lua-match? @any "^a%l*$"))"#,
        );
        assert!(found_any.contains(&"a".to_string()));
        assert!(found_any.contains(&"ab".to_string()));
        assert!(found_any.contains(&"abc".to_string()));
        assert!(found_any.contains(&"abcd".to_string()));
    }

    #[test]
    fn not_lua_match_predicate() {
        let source_code = r#"
            fn test_fn() {}
            fn main() {}
        "#;

        let query_str = r#"((identifier) @name (#not-lua-match? @name "^test"))"#;
        let results = collect_filtered_captures(source_code, query_str);

        assert!(results.contains(&"main".to_string()));
        assert!(!results.contains(&"test_fn".to_string()));
    }

    #[test]
    fn contains_predicate() {
        let source_code = r#"
            fn foobar() {}
            fn foo() {}
            fn bar() {}
        "#;

        let query_str = r#"((identifier) @name (#contains? @name "oo"))"#;
        let results = collect_filtered_captures(source_code, query_str);

        assert!(results.contains(&"foobar".to_string()));
        assert!(results.contains(&"foo".to_string()));
        assert!(!results.contains(&"bar".to_string()));
    }

    #[test]
    fn contains_predicate_multiple_args() {
        let source_code = r#"
            fn foobar() {}
            fn foo() {}
            fn bar() {}
        "#;

        let query_str = r#"((identifier) @name (#contains? @name "foo" "bar"))"#;
        let results = collect_filtered_captures(source_code, query_str);

        assert!(results.contains(&"foobar".to_string()));
        assert!(results.contains(&"foo".to_string()));
        assert!(results.contains(&"bar".to_string()));
    }

    #[test]
    fn contains_match_predicate_accepts_any_quantified_capture_node() {
        let source_code = "fn target(foo: i32, baz: i32) {}";
        let mut parser = Parser::new();
        let language = tree_sitter_rust::LANGUAGE.into();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(source_code, None).unwrap();
        let root_node = tree.root_node();

        let query = Query::new(
            &language,
            r#"
            ((function_item
                parameters: (parameters
                  (parameter pattern: (identifier) @param)+))
             (#contains? @param "foo"))
            "#,
        )
        .unwrap();
        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(&query, root_node, source_code.as_bytes());
        let mut accepted = 0;
        while let Some(match_) = matches.next() {
            if check_match_predicates(&query, match_, source_code) {
                accepted += 1;
            }
        }

        assert_eq!(
            accepted, 1,
            "#contains? should accept when any node of a quantified capture contains an argument"
        );
    }

    #[test]
    fn contains_match_predicate_rejects_unreadable_capture_node() {
        let source_code = "fn target(foo: i32) {}";
        let mut parser = Parser::new();
        let language = tree_sitter_rust::LANGUAGE.into();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(source_code, None).unwrap();
        let root_node = tree.root_node();

        let query = Query::new(
            &language,
            r#"
            ((function_item
                name: (identifier) @name)
             (#contains? @name "target"))
            "#,
        )
        .unwrap();
        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(&query, root_node, source_code.as_bytes());
        let match_ = matches.next().expect("query should match the parsed tree");

        assert!(
            !check_match_predicates(&query, match_, "x"),
            "a stale capture whose byte span is unreadable must not satisfy #contains?"
        );
    }

    #[test]
    fn contains_match_predicate_zero_args_does_not_panic() {
        let source_code = "fn target() {}";
        let results =
            collect_filtered_captures(source_code, r#"((identifier) @name (#contains?))"#);

        assert!(results.contains(&"target".to_string()));
    }

    #[test]
    fn contains_predicate_no_args() {
        let source_code = r#"
            fn foobar() {}
        "#;

        let query_str = r#"((identifier) @name (#contains? @name))"#;
        let results = collect_filtered_captures(source_code, query_str);

        assert!(results.contains(&"foobar".to_string()));
    }

    #[test]
    fn has_parent_predicate() {
        let source_code = r#"
            fn main() {
                let x = 1;
            }
        "#;

        let query_str = r#"((identifier) @name (#has-parent? @name "let_declaration"))"#;
        let results = collect_filtered_captures(source_code, query_str);

        assert!(results.contains(&"x".to_string()));
        assert!(!results.contains(&"main".to_string()));
    }

    #[test]
    fn not_has_parent_predicate() {
        let source_code = r#"
            fn main() {
                let x = 1;
            }
        "#;

        let query_str = r#"((identifier) @name (#not-has-parent? @name "let_declaration"))"#;
        let results = collect_filtered_captures(source_code, query_str);

        assert!(!results.contains(&"x".to_string()));
        assert!(results.contains(&"main".to_string()));
    }

    #[test]
    fn has_ancestor_predicate() {
        let source_code = r#"
            fn main() {
                let x = 1;
            }
        "#;

        let query_str = r#"((identifier) @name (#has-ancestor? @name "function_item"))"#;
        let results = collect_filtered_captures(source_code, query_str);

        assert!(results.contains(&"main".to_string()));
        assert!(results.contains(&"x".to_string()));

        let query_str = r#"((identifier) @name (#has-ancestor? @name "let_declaration"))"#;
        let results = collect_filtered_captures(source_code, query_str);

        assert!(results.contains(&"x".to_string()));
        assert!(!results.contains(&"main".to_string()));
    }

    #[test]
    fn not_has_ancestor_predicate() {
        let source_code = r#"
            fn main() {
                let x = 1;
            }
        "#;

        let query_str = r#"((identifier) @name (#not-has-ancestor? @name "let_declaration"))"#;
        let results = collect_filtered_captures(source_code, query_str);

        assert!(!results.contains(&"x".to_string()));
        assert!(results.contains(&"main".to_string()));
    }
}
