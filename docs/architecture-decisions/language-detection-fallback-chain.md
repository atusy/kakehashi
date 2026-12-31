# Language Detection Fallback Chain

Detect a document's language by trying the client's `languageId`, then the file
extension or name, then the first line, until one leads to an available parser.
Choose the language for bridging separately, without regard to installed parsers.

kakehashi used to map file extensions in its own configuration. That duplicated what
editors do better, could contradict them, and missed files without an extension. The
client knows the file and the user's preferences, so its answer comes first. A name
without a parser does not end the search, because another hint may lead to one.

Injected regions use the same kinds of hints, starting from their label instead of a
`languageId`. A configured `base` is tried with each hint rather than at the end, so
that users can map a name wherever it comes from.

**Bridging must not depend on parsers.** A region's language selects its servers and
is part of its virtual URI. Installing a parser would otherwise change both in the
middle of a session.

**A block labeled as plain text stays plain** unless the user configures a `base` for
it. Its content is never used to guess a language. For a whole document, however,
`plaintext` is often just what an editor sends when it does not know better, so
detection continues.

## Trade-offs

The parser for a file can differ between machines, depending on what is installed,
and parsing and bridging can settle on different languages for one block. Client
names that match no parser need a configured `base`. To change a file's language,
users should set it in the editor, which corrects it for other tools too.

The [specification](../specs/language-detection-fallback-chain.md) gives the exact
order of each chain.

## Related Decisions

- [base-language-inheritance](base-language-inheritance.md): what a `base` is
- [language-server-bridge](language-server-bridge.md): how a region's language selects
  servers
