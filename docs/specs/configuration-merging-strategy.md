# Configuration Merging Strategy

How settings from several sources and entries become one effective
configuration. The [user guide](../README.md#configuration) covers the settings
themselves, [paths and variables](../README.md#environment-variable-expansion),
[omitted and empty values](../README.md#omitted-empty-and-non-empty), and
[configuration files](../README.md#configuration-files). The reasons are in the
decision records on
[merging](../architecture-decisions/configuration-merging-strategy.md),
[base languages](../architecture-decisions/base-language-inheritance.md),
[wildcards](../architecture-decisions/wildcard-config-inheritance.md), and
[capture mappings](../architecture-decisions/semantic-token-capture-mapping-config.md).

## Order of resolution

1. Layers are merged from the lowest to the highest precedence: built-in defaults,
   user file, project file, client settings. Base files come right before the file
   that names them. Files given with `--config-file` replace the user and project
   files.
2. For each language, its base chain is merged.
3. `_` entries inside maps such as `bridge`, `aggregation`, and `languageServers`
   are applied when an entry is looked up.

The user file is `$XDG_CONFIG_HOME/kakehashi/kakehashi.toml`. If the variable is
unset, relative, or contains `..`, `~/.config` is used instead.

## Merging layers

| Setting | A higher layer |
|---|---|
| Single values, such as `parser` or `enabled` | replaces the value |
| Lists, such as `searchPaths`, `queries`, `cmd`, or `priorities` | replaces the whole list |
| `languages`, `bridge`, `aggregation`, `languageServers` | merges by key, and then field by field |
| `initializationOptions`, `settings` of a server | merges JSON objects recursively and replaces any other value, including arrays |
| `features` | merges field by field |
| `captureMappings` | merges by language and capture name |

For example:

```toml
# User file
[languages.python]
parser = "/usr/lib/python.so"
queries = [
  { path = "/usr/share/python/highlights.scm" },
  { path = "/usr/share/python/bindings.scm" },
]

# Project file, in /work/app
[languages.python]
queries = [{ path = "./queries/highlights.scm" }]

# Result
[languages.python]
parser = "/usr/lib/python.so"
queries = [{ path = "/work/app/queries/highlights.scm" }] # no bindings anymore
```

## Query kinds

An entry of `queries` has a `path` and an optional `kind`: `highlights`,
`bindings`, or `injections`. Without a `kind`, the file name decides, but only if
it is exactly `highlights.scm`, `bindings.scm`, or `injections.scm`. Any other
file, such as `python-highlights.scm`, is skipped unless it has a `kind`.

## Base languages

| `base` | Chain |
|---|---|
| Omitted, or `"_"` | continues with `_` |
| Another language | continues with that language, even if it has no entry |
| The language itself | ends here, without `_` |
| A language already in the chain | is cut here, without `_`, and a warning is logged |

A more specific language wins field by field, with the same rules as for layers.

A language that names another as its base uses the base's parser under its own
name, unless it sets a different `parser`. It uses the queries loaded for the base,
unless it has different `queries`. If the base names itself and sets no `parser`, it
only supplies settings. The parser and queries are then looked up under the name of
the derived language.

### Migrating from `aliases`

`aliases` is ignored, with a warning, and is removed in v2. Declare each alias as
a language instead. `aliases = ["rmd", "qmd"]` on `markdown` becomes:

```toml
[languages.rmd]
base = "markdown"

[languages.qmd]
base = "markdown"
```

If the alias already has an entry, add `base` to it instead of declaring it twice.
Drop an alias that is `_` or the language itself.

## Fields that do not inherit from `_`

- `bridge._self.enabled` has to be set on `_self` itself. The other fields of
  `_self` inherit as usual.
- `aggregation."kakehashi/bridge/routing"` does not inherit from `aggregation._`.
  It does inherit from the same method under `bridge._`. So far, this only decides
  the resolved value. Ordering routing providers by it is
  [proposed](bridge-routing-protocol.md), not implemented.

## `autoInstall`

The deprecated top-level `autoInstall` applies if the resolved language has
no value. `languages._.autoInstall` wins over the top-level setting across
layers, but only when the chain reaches `_` or the language has no entry.
A self-reference such as `languages.python.base = "python"` ends the chain
before `_`.

## Capture mappings

`features."textDocument/semanticTokens".captureMappings.<language>` maps capture
names to token types. For a capture, the entry of the language is used first, then
that of `_`, and then the built-in mapping. An empty string suppresses the token.

- An empty map for a language clears what lower layers set for it. The mappings of
  `_` still apply.
- An empty `captureMappings` clears all languages, including `_`.

Until v2, the former spelling `captureMappings.<language>.highlights` at the top
level is accepted as well. Within one layer, it is merged before the new spelling,
which therefore wins:

- `captureMappings = {}` clears the mappings of lower layers.
- `highlights = {}` clears those of one language.
- A language table without `highlights` changes nothing.

## Startup failures

See [why the frontend decides](../architecture-decisions/startup-configuration-validation.md).
A missing default file is normal; a missing explicitly named file is an error.
`format` and `diagnose` stop on unusable startup configuration. The language
server reports failures and skips unusable files. If the remaining settings
violate a constraint when merged, it discards the invalid merge and uses
programmed defaults. Repairing a skipped explicit file requires a restart.

## Deprecations

Configuration paths deprecated in v0 remain accepted through v1 and are due
for removal in v2. Later deprecations have individual deadlines. This does
not cover fallbacks that have not been deprecated. See the
[build-time check](../architecture-decisions/deprecation-removal-deadlines.md).
