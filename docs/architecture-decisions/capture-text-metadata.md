# Share capture text metadata across query consumers

## Context and Problem Statement

A dynamic injection language is often written in a form that must be transformed
before it names a language, as in HTML and Nix. If injection parsing owns that
`#gsub!` transformation, every client that reads captures has to implement it
again, and the two results can disagree about the same query.

## Decision

Evaluate text directives in one place, below all query consumers. Evaluation
knows only the query match and the capture, not the query kind or what the
capture name means. Its result travels as capture metadata, and injection
language resolution is one reader among others.

The metadata stays separate from the source. Parsing, virtual documents,
predicates, bindings, and node access continue to read the document, so a
transformed label can never change what is parsed or where an edit lands.
Substituting the text everywhere would make every consumer agree automatically,
but every position would then need a general source map.

Each reader decides what an unresolved text means for it. A captures client can
do without a label, but injection must leave the language unresolved, because a
wrong guess sends content to the wrong server.

## Consequences

The cost is that every requested capture pays for evaluation and a larger
payload, whether or not its reader uses the text.

## More Information

See [Language Features](../language-features.md).

### Related Decisions

- [captures-protocol](captures-protocol.md)
