# Lexical Name Resolution

Answer definition, references, and rename within a document from the syntax tree,
using a query kind of our own, `bindings.scm`, and an engine that knows no
language. The feature is experimental, and its queries are not bundled in the
binary.

Languages without a configured server otherwise get none of these features. The
query declares scopes, definitions, references, and redirected names, including
when a name becomes visible and what a scope inherits. Rules such as Python's
class scopes thus stay in query files, and adding or correcting a language needs
no release.

A wrong answer is worse than none, because it undermines trust in correct ones:

- An unresolved name gets no native answer. There is no fallback to matching text
  across the document, which is also why pairs as in `tags.scm` were rejected.
- Each injection layer resolves on its own. Resolving across regions is deferred
  and should reuse the bridge's model for joining regions.
- Member access, types, overloads, imports, and other files belong to language
  servers. The vocabulary has no terms for them, so query authors are not tempted
  to approximate them.

## Alternatives

- **nvim-treesitter's `locals.scm`** cannot express visibility, namespaces, or
  limits on inheritance, and nvim-treesitter itself no longer uses it. Tree-sitter's
  own version limits inheritance, but lacks the other two. Support for these files
  is removed. Reusing their name for the new vocabulary would let old files on
  search paths silently disable the feature.
- **Rules per language in Rust** could be the most accurate, but would make every
  language part of the engine.

## Trade-offs

Every language needs a handwritten query in a stricter vocabulary, and a wrong
scope can still produce a wrong answer. Rename misses occurrences the query does
not capture.

One intended behavior is missing: references to a redirected name, such as after
Python's `global x`, should resolve directly at the redirect's target, but can
still stop at a binding in between.

The [bindings query specification](../specs/lexical-name-resolution.md) defines the
vocabulary, the algorithm, and how to enable the feature.

## Related Decisions

- [cross-layer-aggregation](cross-layer-aggregation.md)
- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
