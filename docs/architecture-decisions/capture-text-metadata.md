# Share capture text metadata across query consumers

Evaluate text directives such as `#gsub!` in one place and expose the result as
ordinary capture metadata. Consumers opt in to reading that text; it never
replaces source content.

`#gsub!` was introduced to resolve dynamic injection languages in HTML and Nix.
Keeping it private to injection would force every captures client to repeat the
transformation to get the text metadata that Neovim provides. Evaluation
therefore depends on the query match and capture, not on the query kind or
capture name, and `@injection.language` is just one reader of the result.

Injection parsing, virtual documents, predicates, bindings, and node access keep
using the source. Replacing it everywhere would need a general source map and
would change what is parsed.

When text cannot be resolved, a capture keeps its geometry and static metadata,
but an injection language stays unresolved. A missing label is harmless; a wrong
language sends content to the wrong server.

## Trade-offs

- Every requested capture pays for evaluation and a larger payload, and an edit
  can produce a delta that changes only metadata.
- Only a subset of Lua patterns is supported.
- Rust Tree-sitter hides the relative order of property settings and other
  directives. Combining `#set! @capture text` with `#gsub!` cannot follow
  Neovim's order, so it is unsupported.

[Language Features](../language-features.md) describes the metadata clients
receive.

## Related Decisions

- [captures-protocol](captures-protocol.md)
