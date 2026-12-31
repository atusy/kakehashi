# Language Detection Fallback Chain

How kakehashi determines the language of documents and of injected regions. See
the [decision record](../architecture-decisions/language-detection-fallback-chain.md)
for the reasons.

Two operations are common to all chains:

- **Normalizing** turns a known token into a language name, for example `py`
  into `python` or `Makefile` into `make`. It uses the syntax definitions of
  [syntect](https://github.com/trishume/syntect).
- **Trying the base** uses the configured `base` of a name. This does not apply to
  a language that sets a different `parser` than its base.

## Documents

The first name with an available parser is used. For each name, the name itself
is tried first, and then its base.

1. The `languageId` from the client, unless it is `plaintext`
2. The file extension, or the file name if there is no extension. It is normalized
   if it is known and used as it is otherwise. With
   `[languages.foo] base = "javascript"`, a file `x.foo` can thus use the
   JavaScript parser.
3. The language recognized from the first line, such as `#!/usr/bin/env python3` or
   `# -*- mode: ruby -*-`

If none has a parser, the document has no language for Tree-sitter features yet.
Auto-install can still provide the parser afterwards.

## Injected languages: parser

The identifier comes from the injection query, for example the label of a code
block. The first name whose parser can be loaded is used. As above, each name is
tried before its base.

1. The identifier as written
2. The normalized identifier
3. The language recognized from the first line of the region

If none can be loaded, the region gets no Tree-sitter features, but it can still
be bridged.

For the identifier `plaintext`, only a configured base is used.

## Injected languages: bridge

The name that selects language servers does not depend on parsers. The first match
is used:

1. The base of the identifier
2. `plaintext`, if that is the identifier
3. The base of the normalized identifier, or the normalized identifier
4. The base of the language recognized from the first line, or that language
5. The identifier as written

A block labeled `py` is therefore bridged as `python`, whether or not a parser is
installed. Bridge settings have to use that name.
