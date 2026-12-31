# Language Server Bridge Request Strategies

Each LSP method is bridged according to what a wrong answer costs. Read-only results
are translated to the host document, edits are applied only if they are proven safe,
and diagnostics are collected in the background.

A server sees an injected region as a document of its own. It does not know about host
text such as the `> ` of a blockquote, and its answers can point to other regions. A
misplaced hover is a nuisance; a misplaced edit damages the document.

- **Read-only requests** keep locations in real files. Locations in another region are
  mapped to its host, or dropped if they may describe other text than it has now.
- **Edits** must stay inside the region and leave host text intact. Unsafe ones are
  refused as a whole, because applying only the safe part could lose or duplicate
  text. The exception is a rename, which leaves out its edits to other regions. A
  completion whose import is unsafe is still offered, without the import. Edits to
  other real files are allowed, so that project-wide renames work.
- **Line prefixes** are added to new lines only if every line of text shares the same
  one, made of quote markers and indentation. Other repeated text may be content, so
  edits that would need a guess are refused.
- **Several servers** answer as `preferred` by default. Results are concatenated where
  servers complement each other, as for diagnostics and code actions.

The [specification](../specs/language-server-bridge-request-strategies.md) covers
position mapping and refused edits; [Language Features](../language-features.md)
describes each method for users.

## Not implemented

- Semantic tokens should appear at once from Tree-sitter and later be refined with
  those of servers, in editors that support refreshing them.
- Merging the results of several servers for completion, hover, or references is a
  possible extension.

## Trade-offs

Some valid edits are refused, and automatic imports can be missing. Every method that
returns edits bears the cost of checking them. Navigation between regions works only
with servers that index all open documents.

## Related Decisions

- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md)
- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md)
