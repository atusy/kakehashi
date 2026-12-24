# Any-Language Server Wildcard

**Related Decisions**:
- [language-server-bridge](language-server-bridge.md) — The `languageServers.<name>.languages` field this decision extends
- [wildcard-config-inheritance](wildcard-config-inheritance.md) — The `_` key inheritance that occupies the empty/absent spelling
- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md) — The sigil discipline (`_` for keys, `"*"` for list elements) this decision follows
- [host-document-bridge](host-document-bridge.md) — The second axis that selects servers through the same `languages` list
- [bridge-routing-protocol](bridge-routing-protocol.md) — The routing projection matches through the same `"*"` element; explicit-empty `languages` anchors its policy-server pattern

## Implementation Status

Implemented. `LANGUAGES_WILDCARD` and the `BridgeServerConfig::handles_language`
predicate live in `src/config/settings.rs`; the two selection sites that consume
it — `get_all_configs_for_language` (injections) and
`get_host_configs_for_language` (host documents) — are in
`src/lsp/bridge/coordinator.rs`.

## Context

`languageServers.<name>.languages` is an enumeration of the languages a
downstream server answers for. Selection is plain membership: a server is a
bridge candidate for an injected region when its `languages` contains that
region's language.

Enumeration fits servers that *are* a language's server — `rust-analyzer` for
rust, `pyright` for python. It does not fit the cross-cutting ones, which
language-server-bridge already anticipated as a motivating case: grammar and
spell checkers (`harper-ls`), typo linters (`typos-lsp`), AI completion. These
have no finite language list. Enumerating "every language I might ever open" is
both unwritable in advance and wrong the moment a new injection language
appears in a document.

The obvious spellings for "any" are already taken:

- **`languages` omitted** — resolves to the same server's entry in a lower
  config layer, or failing that to the `_` entry
  (wildcard-config-inheritance). (`null` is a synonym for omission: the field is
  `Option`, so an explicit JSON `null` from `initializationOptions`
  deserializes to `None`. TOML has no `null`.)
- **`languages = []`** — states that the server handles nothing, and defers to
  no one.

Neither can *widen*: omitting accepts whatever was inherited, and an empty list
narrows to nothing. A concrete server has no way to widen past an inherited
narrow list. That is precisely the gap a language-agnostic server needs to fill.

> Originally both spellings meant *defer*, because the field was a bare `Vec`
> that could not distinguish them. Splitting them (#949) did not change this
> decision — it removed one of the two candidate spellings for "any" rather
> than freeing it.

## Decision Drivers

- **Widening must be expressible.** The empty/absent spellings can only defer;
  something must be able to say "more than what I inherited".
- **Sigil discipline** (aggregation-priorities-wildcard): `_` is for wildcard
  *keys* carrying field-level inheritance. A list *element* meaning
  "everything" carries no inheritance and must not reuse that sigil.
- **Open set.** Injected languages are discovered from documents at runtime;
  "every language" cannot be enumerated statically at config-merge time.
- **Room to grow.** Whatever shape is chosen should not foreclose refinement
  ("any *except* markdown").

## Decision Outcome

**Chosen approach**: a `"*"` element in `languages` matches every language.

```toml
[languageServers.harper-ls]
cmd = ["harper-ls", "--stdio"]
languages = ["*"]
```

### Resolution Rules

| Configured value | Meaning |
|---|---|
| `["rust"]` | matches rust only |
| `["*"]` | matches every language |
| `["rust", "*"]` | matches every language — membership has no ordering, so the named entry is redundant, not restrictive |
| omitted | **not specified at this layer** (unchanged) — see below |
| `[]` | **handles nothing** — states it, does not defer |

An *omitted* `languages` is more precisely "absent at this layer" than
"inherit from `_`". Config layers (defaults < user < project <
`initializationOptions`) collapse *before* the `_` entry is resolved, and the
same rule drives both steps — so a `checker` entry that omits `languages` in a
project config first takes the user config's `checker.languages`, and only
falls through to `languageServers._` when no layer specified it. A lower
layer's concrete list therefore beats a higher layer's `_` wildcard.

An *empty* one is absent at no layer: `checker.languages = []` in the project
config states that the server handles nothing, and neither the user config nor
`_` is consulted.

- Resolved at **match time** (`handles_language`), not expanded during config
  merging. "Every language" is an open set with no static enumeration.
- Resolution order is unchanged: wildcard *inheritance* (`_`) is applied first,
  then the resolved `languages` list is tested. `languageServers._.languages =
  ["*"]` is therefore legal and inheritable.
- `"*"` is safe as a marker in practice — no real tree-sitter language is named
  `*` — but that is an observation, not an enforced invariant. Injection
  language ids are taken verbatim from `#set! injection.language` properties and
  from `@injection.language` capture *text*, and canonicalization falls through
  to the raw identifier, so a hand-authored query or a `` ```* `` fence can
  produce the literal id `*`. Reserving the element is therefore not quite a
  no-op for existing configs: a server that declared `languages = ["*"]` to
  serve *only* such a pseudo-language now serves every language instead. No
  real configuration is believed to do this — it needs a hand-authored query
  emitting `*` — but the reservation is a semantic change, not purely additive.

### Scope: `priorities` Still Excludes an Unlisted Server

A third limit, easy to miss because it lives on a different axis:
`aggregation.<method>.priorities` is an ordered **allowlist over server names**
(aggregation-priorities-wildcard), and its `"*"` element means "the configured
servers not named elsewhere in this list" — a different thing from a `"*"`
*language*. A `"*"` server passes `handles_language` and reaches the candidate
set, but is still dropped from any target whose `priorities` enumerates server
names without a `"*"` element.

```toml
# harper-ls.languages = ["*"] answers in every fence EXCEPT python,
# because this list names servers explicitly and omits it.
[languages.markdown.bridge.python.aggregation."_"]
priorities = ["pyright", "ruff"]
```

The default (absent `priorities` ≡ `["*"]`) includes it everywhere, so this
only bites configs that have already opted into explicit priority lists.

**The exclusion also covers what an excluded server pushes (#916).** A server
excluded by `priorities` is still a *candidate* — `handles_language` put it in
the set — so the eager open still opens the region on it and the recorder
still caches what it publishes. Its pushes are dropped where each diagnostic
surface merges the cache instead, against current settings: the proactive
`publishDiagnostics` admits only the servers the
`textDocument/publishDiagnostics` `priorities` names, the client-pull fold only
those `textDocument/diagnostic` names. The two surfaces keep separate keys, so
excluding a push-driven server from a language on both takes both keys (or the
`"_"` method wildcard):

```toml
[languages.markdown.bridge.python.aggregation."_"]
priorities = ["pyright"]   # harper-ls ("*") neither dispatches nor pushes here
```

The server still receives the region and may spend work on it; skipping the
eager open would have to prove the server excluded for *every* method it could
serve, which per-method `priorities` cannot answer cheaply.

### Turning a Language Off at Runtime Retracts It

Disabling a bridged language while a document is open
(`languages.<host>.bridge.<lang>.enabled = false` via
`workspace/didChangeConfiguration`) closes the regions already open
downstream as well as stopping future selections. This matters more with
`"*"`, since there is always a server holding the region.

Neither pre-existing reconciliation covers it: `close_replaced_docs` closes a
virtual document when its region changes language, and a host-filter edit
touches no server's launch config, so `same_launch_config` never recycles the
connection. Instead every injection pass that could look at the host's
injections, even one that finds none, checks each open virtual document for
whether current settings still select its server for its injection language,
and sends `didClose` for the ones they do not (#917). The answer is derived from settings rather than remembered, so it does
not matter which change flipped it. A settings publication reaches open
documents without an edit, through the reparse it already schedules, and the
same pass's eager open reopens a language that is turned back on; the respawn
re-open sweep reads settings again right before each document's open for the
same reason. The deselected
server's pushed diagnostics for those regions are evicted — a sibling server
on the same region keeps its own — and pull-mode clients are asked to re-pull.

Three limits remain. A request-path open that resolved its server under the
old settings can still land after the retraction (the resurrection class of
#1055), as can a respawn re-open whose own routing awaits straddle the
change; the next pass closes it again. The auto-install reload does not
reparse open documents, so a settings change arriving only through it is
reconciled at the document's next pass. And the host-document layer
(`bridge._self`) is not retracted: turning it off only filters its
diagnostics out of the next publish, while the host document stays open on
its server.

### Scope: What `"*"` Does Not Widen

Both bridge axes select servers through this one list, so `"*"` reaches both.
Two limits keep that from becoming a blanket opt-in:

1. **It does not enable a blocked language.** `"*"` widens *which servers may
   answer*, not *which injections a host bridges at all*. The host's
   `languages.<host>.bridge.<lang>.enabled` filter is evaluated before server
   selection and still applies.
2. **It does not opt into the host-document bridge.** A `"*"` server becomes a
   host candidate for every host language, but candidacy is not consent: the
   host path stays gated on the explicit `bridge._self.enabled = true` opt-in
   (host-document-bridge).

Restricting `"*"` to the injection axis only was considered and rejected: both
axes ask the same question ("does this server handle language L?") through the
same field, and a marker that silently means "any" on one axis and "none" on
the other is harder to document than the `_self` gate that already exists.

## Consequences

### Positive

- **Cross-cutting servers become configurable** without enumerating a language
  set that cannot be known in advance.
- **Widening becomes expressible** at all, closing the defer-only gap left by
  the inheritance semantics of the empty list.
- **Language-matching semantics are unchanged for existing configs**: `"*"` is
  opt-in, and it previously named a language that only a hand-authored
  injection query could produce (see the reservation caveat above). This is a
  narrower claim than "no behavior change" — the eager-open fan-out below *is*
  observable for any config with several servers on one language, wildcard or
  not.

### Negative

- **`languageServers._.languages = ["*"]` is a footgun**: it attaches every
  server that omits `languages` to every language, silently and totally. It is
  the same hazard any `_.languages` value carries, but the blast radius is
  maximal — and it crosses config *files*, since layers collapse before `_` is
  resolved at match time, so a `_` wildcard in the user config also widens
  servers declared in a project's config. Documented with a recommendation to
  declare `"*"` on concrete servers instead.
- **Opting a single server back out is `enabled = false` or `languages = []`.**
  Both say "nothing"; the first also stops the server from being spawned at all,
  and the selection sites check it first via `is_spawnable`. Omitting
  `languages` is the one spelling that does *not* opt out — it lands on the same
  server's list from a lower config layer, or on the `_` wildcard when no layer
  supplied one. Narrowing to a real language list works too: a concrete
  non-empty `languages` overrides the wildcard.
- **Cost scales with injection *regions*, not with languages — and that is a
  much bigger number than it sounds.** The process count does not grow at all:
  the connection pool is keyed by `(server, resolved root)` with no language
  component, so one `"*"` server is one process per root — fewer still under
  `preferSharedInstance`, which collapses the roots as well. What grows is
  per-region work — a virtual `didOpen` per region, a task and a downstream
  request per region on whole-document methods, a context per region per
  diagnostics cycle.

  The worst case is the wildcard's own headline use case. The shipped markdown
  injection query emits a `markdown_inline` region for *every* inline node and
  every table cell, so a prose document produces regions on the order of
  hundreds. Before this change nothing matched `markdown_inline` and every
  consumer dropped those regions at an `is_empty()` check; a `"*"` grammar
  checker matches all of them. Nothing bounds this: `maxFanOut` caps servers
  per region, not regions, and the capability prefilter cannot help for methods
  the server *does* advertise (diagnostics, hover, codeAction — exactly the
  ones such a server exists to answer). The prefilter also only acts once the
  server is `Ready`, so the first request in any language still pays the spawn
  and initialize.

  The mitigation is the per-host bridge filter, which is evaluated before
  server selection: disable the injection languages the wildcard server should
  not see, e.g. `languages.markdown.bridge.markdown_inline.enabled = false`.
- **Results can duplicate rather than merely multiply.** Diagnostics and
  codeAction default to `concatenated` and neither path dedups by span. Two
  shapes follow: same-span alternate-language regions each contribute
  (a `"*"` server is a candidate for every alternate), and — when combined with
  `bridge._self.enabled = true` — one process holds both the host document and
  its virtual regions, so a finding inside an injected region is reported once
  by the host answer and once by the region answer, at the same host
  coordinates.
- **A `"*"` server joins first-win races it would previously have sat out.**
  Under the default `priorities = ["*"]` every matching server lands in one
  `Rest` group, and the default `preferred` strategy decides that group by
  arrival time. For methods where the `"*"` server returns a non-empty result
  (hover, definition, completion), it can beat the language-specific server
  nondeterministically. Users who care about the ordering must name servers
  explicitly in `priorities` — which, per the `priorities` scope note above,
  then also excludes the `"*"` server unless `"*"` is in that list too.
- **The eager open had to stop picking one server per language.** It resolved a
  single server and gave it the virtual `didOpen`, which was survivable while
  overlapping servers were a deliberate config. A `"*"` server overlaps
  *everything*, and the starved case is not merely a slower warm start: a
  **push-only** server — one that publishes diagnostics instead of answering
  pulls — issues no request, so nothing opens the document lazily and the pull
  path returns on its capability check before it would open the document. Missing
  the eager open meant never seeing the region at all, for exactly the
  grammar/spell-checker shape this wildcard exists to support. The eager open
  now fans out to every matching server, like every other selection site, and
  the single-pick resolver is gone.

  This is a behavior change for existing non-wildcard configs too: two servers
  on one language now both spawn and open at `didOpen` where one did before.
  Note it does *not* multiply the region worst case above — nothing but the
  `"*"` server matches `markdown_inline`, so the multiplication lands only on
  languages that already have a real server, where the server count is small.

### Neutral

- `"*"` here means "everything" whereas the `priorities` `"*"` means "the
  unlisted rest, at this position". On an unordered membership predicate the
  two collapse to the same thing ("anything not named"), so the sigil stays
  consistent even though the surrounding list semantics differ.

## Alternatives Considered

### A. `languages = []` means "any"

**Rejected because**: a multi-line list whose entries are all commented out
collapses to `[]`, so "any" would be unrecoverable from the text — the reading
most likely to be reached by accident would be the widest one. `[]` has since
been given the opposite meaning ("handles nothing", #949), which settles it.

### B. `languages` omitted means "any"

**Rejected because**: `#[serde(default)]` maps omission onto the same empty vec
as A, inheriting A's problem exactly.

`null` is not a separable variant of this: TOML has no `null` literal, and an
explicit JSON `null` from `initializationOptions` is a deserialization *error*
for a bare `Vec<String>` — `serde(default)` covers a missing field, not a null
one. So it could only mean "any" by first adding null handling that does not
exist, which is strictly more work than A for the same outcome.

### C. A separate boolean, e.g. `anyLanguage = true`

**Rejected because**: it creates a second knob whose interaction with
`languages` must then be defined (what does `anyLanguage = true` alongside
`languages = ["rust"]` mean?), and it cannot grow into exclusions without a
third. Keeping the statement inside the list keeps one field authoritative.

### D. `languages = "*"` as a scalar (untagged string-or-array)

**Rejected because**: two wire shapes for one field, and the scalar form is a
dead end — `"any except markdown"` has no scalar spelling, so exclusions would
force a return to the list anyway.

### E. `languages = ["_"]`

**Rejected because**: `_` is reserved for wildcard *keys* carrying field-level
inheritance (aggregation-priorities-wildcard, alternative C). Reusing it as a
list element would suggest inheritance where none exists.

### F. Invert the axis — declare it as `languages._.bridge.<server>.enabled = true`

Express "this server applies everywhere" from the language side, reusing the
`languages._` wildcard that already exists.

**Rejected because**: it does not actually work without a code change. The
`bridge` map gates *whether a language is bridged*; the server must still pass
the `languages` membership filter to be selected at all, so an inverted opt-in
would need the same predicate change plus a second mechanism to reconcile. Given
a code change either way, the server-side marker is the smaller one and keeps
"which languages does this server handle" answerable from the server's own
entry.

### G. Full glob matching (`languages = ["ts*"]`)

**Rejected as premature**: a strict superset of `["*"]` with no current
requirement behind it. `["*"]` is forward-compatible with adding globs later,
so nothing is foreclosed.
