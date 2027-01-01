# Lexical Name Resolution

**Experimental.**

## Context and Problem Statement

Without a language server, where can definition, references and rename get
their answers? Syntax trees can fill part of that gap, but scoping rules differ
between languages, and an answer that ignores them is worse than none, because
it undermines trust in the correct ones.

## Decision

Knowledge of a language's scoping belongs in a query file, `bindings.scm`, and the
engine that resolves names knows no language. The query declares scopes,
definitions, references, and when names become visible. Adding or correcting a
language then needs no release. Rules per language in Rust could be more
accurate, but would make every language part of the engine.

The vocabulary is our own because nvim-treesitter's `locals.scm` cannot express
visibility, namespaces, or limits on inheritance. It also has its own file name.
Otherwise, old `locals.scm` files on search paths could silently disable the
feature.

The engine answers only what lexical scope can establish. An unresolved name gets
no native answer rather than a text match across the document. Member access,
types, overloads, imports, and other files belong to language servers, and the
vocabulary has no terms with which to approximate them. Each injection layer
resolves on its own; resolution across regions remains undecided, but should reuse
the bridge's model for joining regions.

## Consequences

Every language needs a handwritten query in this stricter vocabulary. A wrong
scope in it can still produce a wrong answer, and rename misses occurrences the
query does not capture.

## More Information

See [Experimental bindings queries](../specs/lexical-name-resolution.md).

### Related Decisions

- [cross-layer-aggregation](cross-layer-aggregation.md)
- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
