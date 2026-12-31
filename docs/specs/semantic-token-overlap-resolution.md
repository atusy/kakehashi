# Semantic Token Overlap Resolution

How overlapping captures become the tokens of a `textDocument/semanticTokens`
response. See the
[decision record](../architecture-decisions/semantic-token-overlap-resolution.md)
for the reasons.

The tokens of a response never overlap, and each lies within one line. This does not
depend on `overlappingTokenSupport` or `multilineTokenSupport`.

## Host tokens and injected regions

These rules apply to tokens of the host document and to regions that produced at
least one token. Other regions leave host tokens as they are.

| Host token | Result | Example |
|---|---|---|
| Covers exactly the region | Kept, and fills gaps between injected tokens | A comment that is also injected as documentation |
| Lies inside the region | Removed | The content of a code block |
| Overlaps a region within one line | Kept, and fills gaps | A heading around its inline content |
| Overlaps a region of several lines | Kept only outside the region | The `>` before a quoted code block |

A token that covers one region exactly is still subject to the other rules for any
other region.

Within injected code, a token is left out if it lies inside a further injected region
and is smaller than it. This applies as soon as the inner language can be
highlighted, even if it produces no tokens there.

## Which token wins

Where tokens still overlap, the first difference decides:

1. The higher priority. A pattern can set it with `#set! priority`, and the
   default is 100.
2. The deeper injection
3. The smaller node
4. The later pattern in the query

The other tokens are split around the winner. In `# foo **bar** baz`, the heading
token covers the text before and after the bold part.

Captures without a known token type do not take part, unless the user mapped them
to an unknown type. Those win as usual, but their text gets no token.

## Interpolated code

Two kinds of ranges are cut out of the tokens around them:

- `@none` captures
- code interpolated into a string

Text in such a range that has no token of its own gets none.

### Finding the code

Within a `@string` or `@string.*` capture, delimiters are the captures named
`@punctuation.special`. The names count, not the token types they are mapped to.

- If a query match has several delimiters, the code reaches from the first to the
  last of them.
- If it has only one, the code is the node that the delimiter opens. The delimiter
  counts as text, however, if
  - that node has text other than whitespace that belongs to none of its children,
    as after the `$` in CMake's `"$ORIGIN/lib"`, or
  - the next child begins with another delimiter of the same kind, as in CMake's
    `"$${name}"`. This does not hold if both open nested nodes of the same kind, as
    in `${${name}}` in properties files.

If several matches begin with the same delimiter, one with several delimiters is
preferred, and among those the shortest.

The code is cut out of the string and the tokens around it, but not out of tokens
inside the string. An example is the variable `${name}` in Perl, whose braces are
delimiters.

Strings and delimiters are related only within one language. A delimiter in an
injected language does not affect a string of its host.

### Known limits

Code stays part of the string if

- the query captures the delimiters differently, or the whole interpolation as a
  string;
- the query matches the delimiters one by one, and a part of the code has no node,
  as the default value in `${port:8080}` in properties files;
- the code directly begins with the same delimiter without opening a nested node of
  the same kind.

Text is taken for code if a literal delimiter starts a node that looks like an
interpolation, as the `$` in CMake's `"$\n"`.

A range is not cut out of a token that it reaches out of. This can happen if an
interpolation starts a line and its opening delimiter is a named node, as in C#.

Users can correct such cases with their own query. See
[Semantic Tokens](../README.md#semantic-tokens-syntax-highlighting).
