# kakehashi Documentation

kakehashi is a Language Server Protocol (LSP) server that uses Tree-sitter for fast, accurate parsing. It provides semantic highlighting and selection ranges for any language with a Tree-sitter grammar, and can bridge embedded regions to language-specific LSP servers for richer editor features.

See [behavior and protocols](specs/README.md) for details beyond this guide,
and [architecture decisions](architecture-decisions/) for the design rationale.

## Features

### Semantic Tokens (Syntax Highlighting)

Provides LSP semantic tokens based on Tree-sitter `highlights.scm` queries. Works with any editor that supports LSP semantic tokens.

- Supports language injection (e.g., SQL in JavaScript template strings, code blocks in Markdown)
- Uses nvim-treesitter query files for compatibility
- Supports Neovim's query modelines: `; inherits:` (e.g., TypeScript inherits from `ecma`) and `;; extends` overlays
- Keeps code interpolated into strings, such as `{ name }` in Python's `f"hello { name }"`, out of the `string` token

  Interpolated code is recognized by its delimiters: `@punctuation.special`
  captures inside a `@string` or `@string.*` capture, whatever the punctuation is
  mapped to.
  - Format placeholders whose delimiters are captured the same way lose the
    `string` token too, e.g. the `@` signs of Meson's `@0@`.
  - Interpolations whose delimiters the query captures differently stay `string`.
    So do some whose delimiters are captured by separate patterns, e.g. those with
    a default value in properties files, `${port:8080}`. To change that, capture
    both delimiters in one pattern as `@punctuation.special`, or the whole
    interpolation as `@none`, in your own query.

  `@none` captures are cut out of the tokens around them as well. In either case,
  text inside that gets no token from another capture has none, e.g. `:>10.2f` in
  Python's `f"{price:>10.2f}"`.

### Selection Range

Expand/shrink selection based on AST structure. Select increasingly larger syntax nodes with each invocation.

### LSP Bridge

Bridge embedded regions to language-specific servers. For example, get Python completions and hover documentation inside Markdown code blocks.

Current bridge-backed requests include:
- Completion
- Signature Help
- Go to Definition / Type Definition / Implementation / Declaration
- Hover
- Find References
- Rename / Prepare Rename
- Document Highlight / Document Symbol / Document Link (incl. `documentLink/resolve` routed back to the producing host or injection server; an injection link fails soft when its region moved, was invalidated or has other text than when the link was produced)
- Moniker / Inlay Hint (hints of every injection region the requested range overlaps; incl. `inlayHint/resolve` routed back to the exact producing host or injection server; lazy text edits and label locations are translated, while content-stale or non-contiguous injection hints fail soft)
- Code Lens (incl. `codeLens/resolve` routed back to the origin server for both injection- and host-layer lenses; host-layer payloads and coordinates pass through verbatim, while injection resolution fails soft when the region moved, was invalidated or has other text than when the lens was produced)
- Code Action (incl. `codeAction/resolve` routed back to the origin server, host-layer actions via `bridge._self`, and a merged menu across every injection region a multi-fence range overlaps; advertised only to clients with `codeActionLiteralSupport`)
- `workspace/executeCommand` (commands surfaced through code actions and inlay-hint label parts route to their producing connection; available even without `codeActionLiteralSupport`). When the client supports dynamic registration, both raw and connection-encoded names from each downstream's initialize result are registered. Clients that require registered ids need this dynamic registration and a downstream that advertises the command; downstream commands omitted from that initial list, including later dynamic registrations, are not registered upstream. The raw-name palette registry is session-global and carries no workspace context: when several live connections advertise the same raw name, kakehashi refuses the invocation and reports a `window/logMessage` warning. Use the connection-encoded entry to select a producer, or narrow `workspaceMarkers`, enable `preferSharedInstance`, or disable one of the servers.
- `workspace/applyEdit` from downstream servers (virtual-document edits are translated to the host document and relayed to the editor; untranslatable edits, and edits from a server that has not been sent the block's current text yet, or that may have computed them for an older text, answer `applied: false`)
- Pull Diagnostics
- On Type Formatting (config-driven; see `onTypeFormattingTriggers`)

**Limitations:**
- **Cross-region results**: goto (definition / typeDefinition / implementation / declaration) and references map a result addressed to a *different* region's virtual URI — in the same file or another open one — onto that region's host document, so a server that indexes every opened document (R's languageserver, for example) can jump between code chunks. Such a result is dropped instead when its region no longer resolves, when the region lives in the requesting file and that file was edited after the request resolved its region, when the region's text changed around the request (the server may have answered against older text), or when the location does not lie within the region's content. Rename edits and call/type hierarchy items addressed to a different region are still filtered out (document-link targets pass through untouched). A code action touching another region keeps a visible-but-disabled entry for `disabledSupport` clients (payload stripped); without that capability it is dropped from the initial response, or reports `RequestFailed` on `codeAction/resolve`. Results in real files — an external definition, a cross-file rename edit — pass through unchanged; for navigation/references, host-URI results are not containment-checked (rename, injection-layer code actions, and applyEdit requests that also touch a virtual document, constrain host-URI edits to the region).
- **Requests while you type**: an edit counts from the moment it arrives, and a request right before it can feel that:
  - Formatting, rename, prepare-rename, code actions and some other requests wait until a save before them is handled. If an edit follows right behind such a request, it is answered for the text with that edit.
  - In a very large document, a hover or another bridged request can come back empty if the next key comes too soon. Seen with 13,000 code blocks (400 KB) and a key every 50 to 80 ms. The next request after a pause is answered.
  - A language server for a code block may not hear of a save if you type on right away. This happens if the next key comes before kakehashi has parsed the saved text, or, for a block that you changed, before it has started to send that text to the server. That usually takes a few milliseconds, but can take 100 ms or more in a very large document or on a busy machine. A later key can still have this effect, but rarely does. The server gets the next save that is not followed so quickly.

See [Bridge Configuration](#bridge-configuration) for setup instructions.

## Prerequisites

kakehashi automatically compiles Tree-sitter parsers from source, which requires these external tools:

### Required Dependencies

| Dependency | Purpose | Installation |
|------------|---------|--------------|
| **C Compiler** | Compiles parser grammars into shared libraries | See platform-specific instructions |

### Optional Dependencies

| Dependency | Purpose | Installation |
|------------|---------|--------------|
| **Git** | Fallback for non-GitHub parser repositories | Usually pre-installed |

Parser source code is downloaded via HTTP from GitHub archives. Git is only needed as a fallback for parsers hosted outside GitHub.

### C Compiler Installation

| Platform | Command |
|----------|---------|
| **macOS** | `xcode-select --install` |
| **Debian/Ubuntu** | `sudo apt install build-essential` |
| **Fedora/RHEL** | `sudo dnf install gcc` |
| **Arch Linux** | `sudo pacman -S base-devel` |
| **Windows** | Install [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) |

### Verifying Installation

```bash
# Check C compiler
cc --version  # or gcc --version / clang --version
```

If any command fails, install the missing dependency before using kakehashi.

## Zero-Configuration Usage

kakehashi works out of the box with no configuration required:

1. Start the LSP server
2. Open any file with a supported language
3. The parser and queries are automatically downloaded and installed

### Default Data Directories

| Platform | Path |
|----------|------|
| Linux | `~/.local/share/kakehashi/` |
| macOS | `~/Library/Application Support/kakehashi/` |
| Windows | `%APPDATA%/kakehashi/` |

You can override the data directory by setting the `KAKEHASHI_DATA_DIR` environment variable or using the `--data-dir` global CLI flag. The precedence order is:

1. `--data-dir` global CLI flag (highest — sets `KAKEHASHI_DATA_DIR` in-process)
2. `KAKEHASHI_DATA_DIR` environment variable
3. Platform-specific default (lowest)

**Note:** Tilde (`~`) in `KAKEHASHI_DATA_DIR` is **not** expanded — use absolute paths.

Parsers are stored in `{data_dir}/parser/` and queries in `{data_dir}/queries/`.

## Configuration

Configuration can be provided through TOML entry files or LSP
`initializationOptions`. All workspace-setting fields are optional.

This section is a practical reference. `kakehashi config schema` emits the
canonical TOML entry-file field list and types; it additionally includes
file-loader metadata such as `baseConfigFiles`, which is not accepted as a
live LSP setting.

### Configuration Options

Workspace-wide client-facing policies live under top-level `features`, keyed by
the LSP method they govern. Publish scheduling is global policy with independent
state per host URI; diagnostic refresh uses one scheduler shared by all downstream
servers in the workspace:

```toml
[features."textDocument/publishDiagnostics"]
debounceMs = 100
maxWaitMs = 1000

[features."window/logMessage"]
logLevel = "info"

[features."workspace/diagnostic/refresh"]
debounceMs = 100
maxWaitMs = 1000
```

Both schedulers send the first activity after idle immediately. Later activity is
released after `debounceMs` of quiet, with `maxWaitMs` bounding when a continuous
burst must attempt a flush. If the cache changes while a publish set is being
assembled, Kakehashi discards that stale attempt and retries at a bounded rate so
it never sends an internally superseded set; therefore `maxWaitMs` bounds the
attempt, not completion under uninterrupted concurrent mutation.
Publish diagnostics keep only the latest merged set per URI, and different URIs
never delay one another. Pull diagnostics are unaffected. The values
apply to cycles admitted after a live configuration update; an active cycle keeps
the timing snapshot it started with. `debounceMs` may be zero; `maxWaitMs` must be
positive and at least `debounceMs`. Both values are limited to 86,400,000 ms
(24 hours).

`features."window/logMessage".logLevel` is one workspace-wide threshold for
both messages forwarded from downstream servers and messages emitted by
kakehashi itself. Values are `error`, `warning`, `info`, `log`, and `off`; the
default `info` forwards Error, Warning, and Info while suppressing LSP `Log` and
`Debug`. The `log` threshold passes through Log, LSP 3.18 Debug, and future
`MessageType` values. Live updates affect subsequent messages.
`window/showMessage` is never filtered by this policy.

```json
{
  "searchPaths": ["$HOME/.local/share/kakehashi", "/another/path"],
  "languages": {
    "_": {
      "autoInstall": true
    },
    "typescript": {
      "base": "ecma",
      "queries": [
        {"path": "~/queries/highlights.scm", "kind": "highlights"},
        {"path": "/path/to/custom.scm", "kind": "highlights"}
      ]
    },
    "markdown": {
      "bridge": {
        "python": {
          "aggregation": {
            "textDocument/completion": { "priorities": ["pyright"], "maxFanOut": 1 }
          }
        }
      }
    }
  },
  "languageServers": {
    "pyright": {
      "cmd": ["pyright-langserver", "--stdio"],
      "languages": ["python"],
      "initializationOptions": {
        "python": { "analysis": { "typeCheckingMode": "basic" } }
      }
    }
  },
  "features": {
    "textDocument/semanticTokens": {
      "captureMappings": {
        "_": {
          "variable.builtin": "variable.defaultLibrary"
        }
      }
    }
  }
}
```

### Live configuration updates

When pushing configuration with `workspace/didChangeConfiguration`, put
kakehashi's settings below `settings.kakehashi`:

```json
{
  "settings": {
    "kakehashi": {
      "searchPaths": ["/path/to/kakehashi-data"]
    }
  }
}
```

Clients that declare `workspace.configuration` support are also asked for the
`kakehashi` section with `workspace/configuration`:

- once the handshake completes (`initialized`);
- whenever `workspace/didChangeConfiguration` carries empty `settings` —
  `null`, as vscode-languageclient sends, `{}` or `[]` — the notification is
  then a trigger and the answer is the content;
- after `workspace/didChangeWorkspaceFolders` moves the workspace root (see
  below).

The request's `scopeUri` is the workspace root (see below), as the client named
it (`rootPath` is converted to a `file:` URI) and with a slash at the end of its
path, because kakehashi keeps one effective configuration for the
whole session and resolves it for that root. When that root is not a `file:`
location the client named — kakehashi fell back to its launch directory, or a
folder change left the session without a root — the request carries no
`scopeUri` and asks for the client's global configuration. Configuration an
editor keeps for other workspace folders is not read.

The answer is the client's configuration, one layer above the configuration
files — but unlike pushes, which accumulate, each answer **replaces the
previous answer**: a key the client stopped setting falls back to what the
layers below say. The newest answer sits above every push that arrived before
it. An answer holding nothing for kakehashi (`null`, `{}`, or only keys such as
`trace.server`) withdraws the previous answer; `initializationOptions` and
pushes stay. An error response, or no answer within 10 seconds, leaves the
settings in effect unchanged, and so does an answer that arrives after the
workspace root has moved away from the root it was asked for — the root change
asks again. An answer that arrives before the root moves is applied as usual.
Until the root change's answer arrives, the previous answer stays in effect,
unless the new project's files are not valid together with it. Unlike a push,
an answer containing keys kakehashi does not know (editors keep settings such
as `trace.server` in the same section) is not rejected: those keys are ignored
and the rest applies.

An answer that does not make valid settings is reported and discarded, so the
previous answer stays, also when that one was given for another project.

Neovim writes an empty Lua table as `[]`. For the whole section that means the
same as `{}`; for a map below it, such as `languageServers`, write
`vim.empty_dict()`.

A field answered with an empty container (`{}` or `[]`) means what the same
spelling means in a config file — for most settings, it clears the value below
it (see [Omitted, empty, and non-empty](#omitted-empty-and-non-empty) for the
exceptions). Editor integrations should therefore register their setting
defaults as absent rather than empty.

### Environment Variable Expansion

Path fields support environment variable expansion and tilde (`~`) expansion, making configurations portable across machines.

**Supported syntax:**
- `$VAR` or `${VAR}` — expands to the value of environment variable `VAR`
- `~` — expands to the user's home directory
- `$$` — produces a literal `$` (escape mechanism)

**Supported settings-path fields:**
- `searchPaths[*]`
- `languages[*].parser`
- `languages[*].queries[*].path`

`baseConfigFiles[*]` in a TOML entry accepts the same expansion syntax, but it
uses a separate file-loader pipeline: kakehashi expands the value first, then
anchors the expanded result to the entry file's directory if it is relative.
It leaves `.` and `..` for the operating system to resolve when the file is
opened, rather than folding them lexically as setting paths do. Named-home
syntax such as `~alice/base.toml` is not supported; use `~` for the current
user or give an absolute path.

**Relative paths** resolve against the configuration source that supplied them, rather than against the directory the server process was launched from:

| Source | Base directory |
| --- | --- |
| A TOML config file (user, project, or `--config-file`) | that file's own directory |
| `initializationOptions` | the workspace root |
| `workspace/didChangeConfiguration` | the workspace root |
| a `workspace/configuration` answer | the workspace root |

Each `--config-file` layer uses its own directory, so two files that both say `./queries` mean two different directories.

The **workspace root** is the first `workspaceFolders` entry, or the deprecated `rootUri`, or — if the client sends neither, or sends a non-`file:` URI — the server's working directory as a last resort. In that last case a client-supplied relative path is launch-directory-dependent after all; send a workspace folder to avoid it.

The root is re-selected the same way whenever the client sends `workspace/didChangeWorkspaceFolders`, and the project `kakehashi.toml` is re-read at the new root. One rung differs there: a folder change never falls back to the working directory. Removing the last folder falls back to `rootUri`, then the deprecated `rootPath`, and otherwise leaves the session with no project layer — closing a folder must not silently adopt the configuration of whichever directory the server happens to have been launched from. A `--config-file` session keeps its config-file stack regardless, since those files are read exactly once.

Resolution for these setting paths is two steps: a relative value is rebased
onto its source directory, and then **every** value — rebased or not — goes
through the variable and tilde expansion described above.

A value beginning with `/`, `~`, or `$` skips the *rebasing* step only; it already says where it lives, and it is still expanded afterwards. On Windows a rooted path is likewise not rebased, whether it names a drive (`C:\parsers`) or not (`\parsers`, which means the current drive). This covers three cases worth calling out:

- a variable that expands to a *relative* value: `$SHARED/queries` is expanded but never rebased, so it stays relative to the process working directory;
- `~user`, which expansion passes through unchanged, and which rebasing would turn into a directory literally named `~user` under the base;
- `$$queries`, the escape for a literal `$`: expansion turns it into the relative `$queries`, and rebasing would have to parse the expansion syntax to tell it apart from a variable.

To place any of these underneath the configuration source, lead with `./`, as in `./$LANG/highlights.scm`. Only the built-in defaults have no base at all; their values are left as written.

`..` is supported (`../shared/parsers`) but is folded **lexically**, without consulting the filesystem — so if the configuration file's own directory is a symlink, `..` means the parent of the link, not of its target. A value containing both a variable and `..` is left unfolded for the operating system to resolve.

Two related fields are deliberately **not** covered, because neither is expanded either: `languageServers[*].cmd[0]` keeps `PATH` lookup semantics (so a bare `rust-analyzer` still works), and `languageServers[*].settings` / `initializationOptions` are passed through to the downstream server untouched.

`kakehashi/internal/effectiveConfiguration` reports settings after anchoring but before variable expansion, so relative values appear there already resolved while `$VAR` and `~` appear as written.

**Behavior on undefined variables:** An expansion failure in a startup
configuration file — discovered user/project or explicit `--config-file` —
makes `format` and `diagnose` exit with status 2. The LSP server instead shows
the failure as an error message and starts without that file. A runtime `workspace/didChangeConfiguration` update is
discarded while the previous settings remain active. Client
`initializationOptions` remain nonfatal: if their merged result fails expansion,
programmed defaults are used. The exception is `KAKEHASHI_DATA_DIR`, which
falls back to the platform-specific default when unset (see
[Default Data Directories](#default-data-directories)).

### Option Reference

#### `searchPaths`

Array of base directories to search for parsers and queries. If not specified, uses platform-specific defaults:
- Linux: `~/.local/share/kakehashi`
- macOS: `~/Library/Application Support/kakehashi`
- Windows: `%APPDATA%/kakehashi`

**Important:** Specify base directories, not subdirectories. The resolver automatically appends `parser/` and `queries/` subdirectories.

Parsers are searched as `{searchPath}/parser/{language}.{so,dylib,dll}`.
Queries are searched as `{searchPath}/queries/{language}/{query_type}.scm`;
see [Query modelines](#query-modelines) for how several hits combine.
For implicit lookup, `{language}` must be one normal path component: values
containing a path separator or a `.`/`..` component do not resolve, and on
Windows neither do drive (`C:\…`) or UNC (`\\server\share\…`) prefixes. This
keeps a language name taken from document text — an injected code fence, say —
from reaching outside `parser/` and `queries/`. It is a check on the name only;
a component that is a symlink still leads wherever it points.

For an asset that cannot follow this layout, give the language an explicit
parser — either [`languages[*].parser`](#languages) as a path, or
[`languages[*].base`](#languagesbase) to reuse another language's parser. One of
the two is needed, not optional: no queries are loaded for a language whose
parser fails to load, so `queries` alone will not rescue a name the implicit
lookup rejects.

Then list each kind you need under `languages[*].queries[*].path`. Supplying
`queries` at all disables the implicit lookup for the kinds you leave out, and
only `highlights`, `injections`, and `bindings` can be given an explicit path.

Modelines are resolved only for implicitly located queries. A query file
given an explicit path is loaded as-is, so an `; inherits:` or `;; extends`
line in it is inert — tree-sitter reads it as a comment, and the parent's
patterns are silently absent. Inherit only from queries that follow the
implicit layout, whose parent is itself resolved by language name and so must
follow it too. Explicit paths of one kind are concatenated in the order
listed, which is the explicit-path way to layer an overlay.

#### Query modelines

kakehashi reads the comment modelines Neovim documents under
`:h treesitter-query-modeline`, with Neovim's grammar: any run of `;`, any
spacing, the colon after `inherits` optional, and directives may repeat. The
modeline block is the run of `;` lines at the top of the file; the first line
that does not start with `;` — a blank line included — ends it. The list
after `inherits` is one run of comma-separated names with no whitespace in
it, each name `[a-z0-9_]+` (Neovim's own class has no digits; kakehashi adds
them for languages such as `m68k`). A `;` line that says anything else after
the keyword — `; inherits the ecma queries` — is a comment, as in Neovim, not
a parent that fails to load; within a list, an entry that is no name (a stray
trailing comma, an unmatched parenthesis) is skipped and the names beside it
still count.

```query
;; inherits: ecma,jsx
;; extends
```

`inherits: {lang},...` prepends the named languages' query of the same kind,
each resolved through this same lookup (so a parent brings its own parents and
overlays). A parenthesized name, `(cpp)`, is inherited only when the file is
loaded for its own language: a file reached as someone else's parent skips
its parenthesized parents, as in Neovim, so a chain stops there. Along the
edges actually followed, a cycle between languages is an error; a file naming
its own language is read as `extends`, as Neovim's `get_files` reads it, and
so marks the file an overlay.

`extends` marks the file as an overlay to merge onto the language's query
instead of replacing it. Across `searchPaths`, in order, the first file
*without* `extends` is the base query and any later plain file is shadowed
(logged at debug level); every file *with* `extends` is appended after the
base, in search-path order. The combined query is therefore
`inherited parents, base, overlays`. A language whose only files are overlays
loads them alone, as Neovim does.

So to add patterns to a language without copying its query, put an overlay in
a search path of your own. `searchPaths` replaces the default list, so keep
the data directory in it:

```toml
searchPaths = ["~/.config/kakehashi", "${KAKEHASHI_DATA_DIR}"]
```

```query
;; ~/.config/kakehashi/queries/markdown/highlights.scm
;; extends
((inline) @markup.raw (#match? @markup.raw "^TODO"))
```

An overlay follows the base wherever it sits in `searchPaths`; position
decides only which plain file is the base (the first) and the order among
overlays. Diagnostics for a skipped pattern in a combined query quote line
numbers of the combined text, not of any one file.

Two things stay strict when files combine. Every hit must be readable: a
dangling symlink or an unreadable file in any search path fails the language's
query, as it would as the only hit, rather than loading without it. And every
parent actually followed must exist as the same kind of file:
`child/context.scm` inheriting `foo` needs a `foo/context.scm` on some search
path. During an auto-install attempt, kakehashi also follows parents named by
`highlights.scm` and `injections.scm` in the configured `searchPaths`, including
external overlays and overlays of inherited languages. These paths are trusted
sources of dependency names: their modelines can trigger downloads from the
existing nvim-treesitter query source. Downloads go into the data directory;
files on the other search paths are not modified. Automatic repair targets the
requested language's managed parser; `languages.<name>.base` aliases do not
redirect installation to their base. Install or repair that base separately.

The installer continues to collect dependencies per language across those two
query kinds, which can fetch more than a particular query needs. Parents are
downloaded even when another search path also has them. A parent upstream does
not publish (a language of your own) is instead used from a search path outside
the data directory that has a base (not `;; extends`) `highlights.scm` for it;
the parents it names still count. An overlay alone does not count. When the data
directory has no `highlights.scm` for a parent at all, such a highlights base
also counts as installed for repair purposes, even if the parent's other kinds
are missing; a leftover managed file (even an empty one) must be removed or
repaired instead.
A parent named by `bindings.scm` or a captures kind must still be put on
a search path by hand. Inline queries and explicit query-path lists do not
participate in this dependency discovery. This does not add file watching or
trigger installation when an already-loaded language's overlay is edited.
External edits are not covered by install locks: changed dependencies are
checked before publication, but an edit racing the final check can still
require another install attempt.

#### `languages`

Per-language configuration. Usually not needed as kakehashi auto-detects languages.

| Field | Description |
|-------|-------------|
| `base` | Inherit parser, queries, bridge, and `autoInstall` configuration from another language |
| `parser` | Explicit path to the parser library (`.so`, `.dylib`, `.dll`) |
| `queries` | Array of query configurations with `path` and `kind` (highlights, bindings, injections) |
| `bridge` | Per-injection-language bridge filter and aggregation settings |
| `autoInstall` | Whether missing parsers/queries for this language may be auto-installed |

##### `languages[*].autoInstall`

Whether kakehashi may download and install a missing parser/queries for this
language when a file is opened.

Resolved most-specific-wins: the language's own value, then each entry in its
`base` chain, then the `"_"` wildcard's, defaulting to `true`. Unset is the
default at every documented level, so a language inherits through `base` and
`"_"` exactly like the other fields — for example
`[languages.rmd] base = "markdown"` picks up markdown's `autoInstall` before
`"_"` is consulted.

**Which name to use.** The key names the language kakehashi would *install*, not
the token in your document. A host document uses the `languageId` your editor
sends — except `plaintext`, where the language is inferred from the path and
content instead, so a `.rs` file opened as `plaintext` is governed by
`languages.rust.autoInstall`. An injected region uses its resolved language, so a
```` ```py ```` fence is governed by `languages.python.autoInstall`, and an `rmd`
region whose own parser is absent by whatever its `base` resolves to. Set the key
on the resolved name.

Enable everywhere except one language:

```toml
[languages._]
autoInstall = true

[languages.python]
autoInstall = false   # never auto-install the python parser
```

Or the reverse — off by default, with opt-in exceptions:

```toml
[languages._]
autoInstall = false

[languages.lua]
autoInstall = true
```

When auto-install is off for a language and its parser is missing, kakehashi
says so in the log alongside the manual `kakehashi language install` hint, and
points at the config that decided it. For a language with no entry of its own it
names the exact key (`` `languages._.autoInstall` is false ``); for one that
does have an entry it names the overriding key and the places the value may have
come from, since `base`-chain and `_` inheritance are folded together by then.

##### `languages[*].base`

Use `base` when one language should reuse another language's parser, queries, and bridge settings while still allowing language-specific overrides.

```json
{
  "languages": {
    "rmd": {
      "base": "markdown",
      "bridge": {
        "r": {
          "aggregation": {
            "textDocument/completion": { "priorities": ["languageserver"] }
          }
        }
      }
    },
    "qmd": {
      "base": "markdown",
      "bridge": {
        "julia": { "enabled": false }
      }
    }
  }
}
```

### Omitted, empty, and non-empty

Every map- or list-**valued** setting reads the same three ways, whichever layer
it comes from:

| | omitted | empty (`{}` / `[]`) | non-empty |
|---|---|---|---|
| map | inherit the layer below | **clear** it | merge per key |
| list | inherit the layer below | **clear** it | replace wholesale |

So `queries = []`, `bridge = {}`, `languageServers = {}`, `cmd = []`, and
`features.textDocument/semanticTokens.captureMappings = {}` all mean "none",
while leaving the key out means "I have nothing to say about this — keep what
the layer below decided". Removing a key never removes a value: to override
one, write the value you want (see the `workspace/didChangeConfiguration`
notes above).

A semantic-token language entry is itself a map, so an empty
`[features."textDocument/semanticTokens".captureMappings.rust]` table clears
the Rust-specific entry inherited from lower configuration layers; omit the
`rust` entry to inherit it. The `_` wildcard mappings still apply afterward,
so this is not a per-language opt-out. By contrast, `[languageServers.foo]`
with no fields sets no field and therefore inherits.

Two settings stand outside this: the top-level `languages` map still ignores
`{}` (it has no clear spelling yet), and semantic-token `captureMappings` is
additive per capture name rather than per language — see below.

For `rmd`, kakehashi will try `rmd`-specific parser/query settings first and fall back through `markdown` and then `_`. Fields set on the derived language override inherited fields. Omitted fields inherit from the base chain; `queries: []` and `bridge: {}` explicitly clear inherited query and bridge settings.

Set `base` to the same language name to make a self-contained language that does not inherit from `_`:

```json
{
  "languages": {
    "my_custom_lang": {
      "base": "my_custom_lang",
      "parser": "/path/to/my_custom_lang.so"
    }
  }
}
```

#### `features.textDocument/semanticTokens.captureMappings`

Remap Tree-sitter capture names to LSP semantic token types. Use `_` as a wildcard for all languages.

```json
{
  "features": {
    "textDocument/semanticTokens": {
      "captureMappings": {
        "_": {
          "variable.builtin": "variable.defaultLibrary",
          "function.builtin": "function.defaultLibrary"
        },
        "python": {
          "type.builtin": "type.defaultLibrary"
        }
      }
    }
  }
}
```

### Bridge Configuration

#### `languageServers`

Configure language servers for bridging LSP requests in injection regions.

```json
{
  "languageServers": {
    "pyright": {
      "cmd": ["pyright-langserver", "--stdio"],
      "languages": ["python"]
    },
    "lua-language-server": {
      "cmd": ["lua-language-server"],
      "languages": ["lua"]
    }
  },
  "languages": {
    "markdown": {
      "bridge": {
        "python": {
          "aggregation": {
            "textDocument/completion": { "priorities": ["pyright"], "maxFanOut": 1 }
          }
        },
        "lua": {
          "aggregation": {
            "_": { "priorities": ["lua-language-server"] }
          }
        }
      }
    },
    "quarto": {
      "bridge": {
        "r": { "enabled": false }
      }
    }
  }
}
```

**Server Configuration:**

| Field | Description |
|-------|-------------|
| `cmd` | Command and arguments to start the language server |
| `languages` | Languages this server handles. The element `"*"` means **any language**, for servers that are not tied to one (spell/grammar/typo checkers, AI completion) — see below. |
| `initializationOptions` | Optional initialization options forwarded during the downstream server's `initialize` request |
| `workspaceMarkers` | Marker files/directories locating the workspace root the server is initialized with, following Neovim's `vim.fs.root` `(string\|string[])[]` shape. Entries are tried **in list order** (earlier = higher priority): each entry is searched up the triggering document's ancestors nearest-first before the next entry is tried, so a higher-priority marker in a far ancestor outranks a lower-priority one sitting next to the document. A **nested array** is one equal-priority group where the nearest ancestor containing any of its names wins — e.g. `[["stylua.toml", ".luarc.json"], ".git"]` means "nearest of stylua.toml/.luarc.json, otherwise .git". The first matching entry's directory becomes the server's `rootUri` and sole workspace folder. Default: `[".git"]`. No marker hit falls back to the client-supplied root; an explicit `[]` disables the search. The connection pool is keyed by `(server, resolved root)`, so in a multi-root monorepo documents under different marker roots get their own downstream process, each rooted correctly; documents sharing a root (or the no-marker fallback) share one process. Trade-off: process count grows with the number of distinct roots opened, and there is currently no idle-eviction — a long session touching many roots keeps one process per root alive until shutdown. Servers that operate purely on `workspaceFolders` can opt out of this growth with `preferSharedInstance` (below). |
| `onTypeFormattingTriggers` | Trigger characters for bridged `textDocument/onTypeFormatting` (e.g. `["}", ";"]`). kakehashi advertises the sorted union across all servers at initialize and forwards a request to a downstream server only when that server's own capabilities declare the typed character. Unset everywhere (default) → the capability is not advertised. |
| `forceStart` | Start this server as soon as configuration is applied, instead of waiting for a document that routes to it. Default `false`. With no triggering document there is no marker root to walk, so the connection is keyed the way any document-less acquire is — the shared connection for a `preferSharedInstance` server, the client-root fallback otherwise. That is also the honest scope of the warm-up: documents under marker roots resolve *marker* keys and will not reuse it, so setting this on an ordinary per-root server pre-spawns a process most documents bypass. It earns its keep for `preferSharedInstance` servers, marker-less workspaces, and a server that no document would ever start (`languages = []`). Within a session the flag is one-way: a reload that flips it to `false` never stops an already-running server, and deleting the entry is what stops one. It also starts a server rather than supervising it — a warm-up that crashes stays down until configuration is applied again, since a server no document routes to has no request that would notice. |
| `preferSharedInstance` | Prefer reusing **one** downstream process across every workspace root for this server instead of the default one-process-per-marker-root (above). Default `false`. It is a *preference*, honored only when the downstream server advertises `workspace.workspaceFolders.{supported, changeNotifications}` or registers `workspace/didChangeWorkspaceFolders` dynamically via `client/registerCapability` (as Pyright-style servers do after `initialized`): when it does, kakehashi routes all roots to a single connection and announces each new root with `workspace/didChangeWorkspaceFolders`; when it does not, kakehashi logs once and silently falls back to the per-root-instance model for marker-rooted documents (marker-less documents — e.g. non-file URIs like an editor's `untitled:` scratch buffers — stay on the shared connection: they bring no marker root, so the missing capability never blocks them; on capable servers the client workspace is announced on their behalf). Because that fallback is universal, a blanket `languageServers._.preferSharedInstance = true` is safe across a mixed set of servers. Use it to bound process count and get cross-root navigation for servers that key purely off `workspaceFolders`; leave it `false` for servers needing per-root isolation (per-root virtualenv, conflicting tool/package versions) or that key behavior off the immutable `rootUri`. For a dynamically registering server, roots opened before its registration arrives are served by per-root processes until it arrives; the registration retires those processes, and re-opens their documents on the shared instance. Note: removal/idle-eviction of folders is not modeled yet — the set only grows. |

A `languageServers._` wildcard entry supplies defaults that every server
inherits field-by-field (wildcard-config-inheritance) — e.g. set
`workspaceMarkers` or `preferSharedInstance` once for all servers. A concrete
server's explicit value overrides the wildcard, so `_.preferSharedInstance =
true` can still be opted out of per server with `preferSharedInstance =
false`. A wildcard-only entry is never spawned itself, and a concrete server
whose merged `cmd` is still empty is skipped.

A bridged server that crashes is restarted automatically while an open host
document (`bridge._self`) or injected region still routes to it: they are re-opened on
the new process, so the diagnostics that vanished with it come back without
an edit. Restarts back off (2 s, doubling) and stop after five in a row,
starting over only when a crash ends a run of at least five minutes; a server that
keeps dying is left down until the next edit or request needs it. A server
that configuration no longer starts is never restarted. Host documents are
synchronized before the re-open barrier completes, independently of edit
debouncing. Shared instances recover using a current document to reconstruct
their workspace; the re-open announces other documents' workspace roots before
sending them. Explicit rootless routing (`workspaceFolders: []`) stays rootless.
If the replacement cannot accept additional roots, those documents recover on
per-root instances instead, using the same bounded retry policy on failure.

**Servers for any language (`languages = ["*"]`)**

Some servers are not tied to a language at all — grammar and spell checkers,
typo linters, AI completion. Give them the single element `"*"` instead of an
enumeration:

```toml
[languageServers.harper-ls]
cmd = ["harper-ls", "--stdio"]
languages = ["*"]
```

`"*"` is a list element for the same reason `priorities` uses one: `_` keys
carry field-level inheritance, list elements do not. Note that neither spelling
of "nothing" means "any": an **omitted** `languages` falls through to the same
server's entry in a lower config layer and, only if no layer specified one, to
the `_` entry (wildcard-config-inheritance), while an **empty** one says the
server handles nothing and defers to no one. Widening therefore needs its own
marker. Keeping it in the list also leaves room for future set algebra such as
an `"!markdown"` exclusion.

**Budget it against regions, not languages.** A `"*"` server is one process per
workspace root by default — the connection pool has no language dimension, and
`preferSharedInstance` can collapse the roots too — but it gets a
virtual `didOpen` for every injection *region* it matches, and joins every
region's fan-out. That number is larger than it looks in markdown: the shipped
injection query emits a `markdown_inline` region per inline node and per table
cell, so a prose file yields regions in the hundreds. Nothing bounds it
(`maxFanOut` caps servers per region, not regions). Use the per-host bridge
filter to exclude what the server should not see:

```toml
# harper-ls checks the prose; it does not need the inline sub-regions too.
[languages.markdown.bridge.markdown_inline]
enabled = false
```

Also note that diagnostics and code actions are concatenated without span
dedup, so a `"*"` server can report the same finding once per matching region —
and, with `bridge._self.enabled = true`, once more from the host document.

Two things `"*"` does **not** do:

- It does not enable bridging for a language the host blocks. `"*"` widens
  *which servers may answer*, not *which injections a host bridges at all* —
  a `languages.markdown.bridge.rust.enabled = false` filter still applies.
- It does not opt the server into the host-document bridge. A `"*"` server
  becomes a host candidate for every language, but the host path remains
  gated on the explicit `bridge._self.enabled = true` opt-in.

Because `languages` is inheritable, `languageServers._.languages = ["*"]`
attaches **every** server that omits `languages` to **every** language. That
is occasionally what you want, but it is rarely what you mean — prefer
declaring `"*"` on the concrete servers that need it. Note the reach crosses
config *files*: layers collapse before the `_` entry is resolved, so a `_`
wildcard in your user config widens servers declared in any project's config
too — servers you never saw when you wrote it.

Opting a single server back out is `enabled = false` or an empty `languages`:
`[]` says the server handles nothing, and — unlike omitting the key, which
inherits the next source's list and ultimately the `_` wildcard's `["*"]` — it
does not fall back. A concrete server's own non-empty `languages` overrides the
wildcard, so listing real languages narrows it as expected.

> **Changed:** `[]` used to mean "not specified here" and inherited. Configs
> written against that rule still parse, so kakehashi names the affected
> servers in a warning when it loads them.

**Bridge Language Configuration:**

Each entry in the `bridge` map configures bridging for one injection language:

| Field | Description |
|-------|-------------|
| `enabled` | Whether bridging is enabled (`true`/`false`). Omit to inherit from the `_` wildcard (defaults to `true`). |
| `aggregation` | Per-method aggregation config. Key = LSP method name (e.g., `textDocument/completion`) or `_` for default. One key is exempt from `_`: see the note under the aggregation fields below. |

**Host bridging (`bridge._self`):**

The reserved `_self` key makes the host language its own bridge target: with
it enabled, requests on the host document are forwarded to servers whose
`languages` matches the **host** language (including a `"*"` server), with the real URI and no
coordinate translation. All bridged request methods are wired except semantic
tokens; by default the host layer is
tried after
`virt` (see `layers` above), so for `preferred` methods injections keep
winning inside code fences while the host server answers everywhere else —
diagnostics/code actions (`concatenated` default) and the formatting
pipeline combine BOTH layers instead. For formatting, combine
fence formatters with a whole-document formatter via
`layers.aggregation."textDocument/formatting".strategy = "concatenated"`.

```toml
[languages.markdown.bridge._self]
enabled = true                       # opt-in: REQUIRED, never inherited from `_`

[languageServers.marksman]
cmd = ["marksman", "server"]
languages = ["markdown"]             # host candidate for markdown documents
```

Unlike injection entries, `_self.enabled` does **not** inherit from the `_`
wildcard — a server listing the host language is a *capability*, not consent
to use it. `_self.aggregation` (priorities/strategy/maxFanOut) inherits from
`_` as usual.

**Aggregation Configuration:**

When multiple language servers can handle the same injection language, `aggregation` controls which server's response is preferred. Each entry contains:

| Field | Description |
|-------|-------------|
| `priorities` | Ordered **allowlist** of server names: listed servers are queried in this order, and servers absent from the list do not run. A `"*"` element stands for every configured-but-unlisted server (first-win among themselves), so `["pyright", "*"]` means "prefer pyright, fall back to the rest" and `["*", "pylsp"]` demotes pylsp below everyone else. Omitted = `["*"]` (all servers, first-win). An explicit `[]` disables the method for this bridge entry. Note: the sequential `concatenated` formatting pipeline requires explicit names and ignores `"*"`. |
| `strategy` | `"preferred"` or `"concatenated"`. Default depends on the LSP method: `"concatenated"` for the diagnostics methods (`textDocument/diagnostic`, `textDocument/publishDiagnostics`) and `textDocument/codeAction` (every server's actions appear in one menu), `"preferred"` for everything else. `"preferred"` uses the first non-empty response; `"concatenated"` collects and merges responses from all servers. Note: only the diagnostics methods, `textDocument/codeAction`, and full `textDocument/formatting` (sequential pipeline) consume `"concatenated"` — every other method dispatches `"preferred"` regardless of this field. |
| `maxFanOut` | Maximum number of servers to query. `null` or omitted = no configured limit (default). `0` = disable fan-out entirely. Positive integer = cap at N servers. Priority servers are selected first when limiting. Negative values are treated as no configured limit. The sequential `concatenated` formatting pipeline additionally has an internal 64-step safety ceiling. |

> **Migration note**: `priorities` used to be a preference order only — unlisted
> servers still participated as fallback. It is now an allowlist: `["pyright"]`
> runs *only* pyright. Append `"*"` (`["pyright", "*"]`) to keep the old
> fallback behavior.

> **One key does not inherit from `_`**: `kakehashi/bridge/routing`, the
> method key that will order routing providers. Every `aggregation._` entry
> written so far is an allowlist of *language servers*, and inheriting one
> would exclude every dedicated routing provider — so that key reads its own
> entry or nothing. The cost is symmetric and worth knowing: a deliberate
> global restriction at `aggregation._` does not reach routing either. To
> control routing, write the key itself, at any language level.

Example with per-method priorities, strategy, and maxFanOut:

```json
{
  "bridge": {
    "python": {
      "aggregation": {
        "textDocument/completion": { "priorities": ["pyright", "pylsp"], "maxFanOut": 1 },
        "textDocument/diagnostic": { "strategy": "preferred", "priorities": ["pyright", "*"] },
        "_": { "priorities": ["pylsp", "*"] }
      }
    }
  }
}
```

**Cross-Layer Aggregation (`layers`):**

A request to kakehashi can be answered by up to three *result layers*:
`virt` (the injection bridges above), `host` (a host-document language
server — opt-in via `bridge._self` above), and `native` (kakehashi's
own features). `layers.aggregation` prioritizes which layer contributions are
selected and staged per LSP method, mirroring the
`bridge.<lang>.aggregation` nesting. Methods with a deterministic wire-order
contract, such as diagnostics, normalize those staged contributions before
returning the response:

```json
{
  "languages": {
    "markdown": {
      "layers": {
        "aggregation": {
          "textDocument/hover": { "priorities": ["virt", "native"] },
          "_": { "priorities": ["virt", "host", "native"] }
        }
      }
    }
  }
}
```

| Field | Description |
|-------|-------------|
| `priorities` | Ordered allowlist of layers, highest priority first (same allowlist rule as the server-name `priorities` above, but over the closed set `virt`/`host`/`native` — no `"*"`). Layers omitted from the list do not participate; `[]` disables the method entirely. Default: `["virt", "host", "native"]`. Omitting `"virt"` turns off injection bridging for that method. |
| `strategy` | Cross-layer combine strategy: `"preferred"` (first non-empty layer wins) or `"concatenated"`. Consumed by `textDocument/formatting` (default `"concatenated"`: a sequential pipeline — injection regions format first (`virt`), then the host formatter (`host`, see `bridge._self`) formats the resulting text, collapsing into one whole-document edit), by the diagnostics methods (default `"concatenated"`: the `virt` regions' diagnostics and the host servers' diagnostics for the real document merge into one report/publish; `"preferred"` returns the first non-empty layer instead), by `textDocument/codeAction` (default `"concatenated"`: the injection region's actions and the host servers' actions appear in one menu, with at most one `isPreferred` action kept), by list-shaped whole-document methods such as `textDocument/documentColor`, `textDocument/documentLink`, `textDocument/foldingRange`, and `textDocument/codeLens`, and by `textDocument/colorPresentation` when explicitly configured. Every other method combines with `"preferred"` regardless of this field. |

Details:

- **Key**: under `aggregation`, the LSP method name or `_` for the method
  wildcard (same convention as `bridge.<lang>.aggregation`).
- **Formatting**: `textDocument/rangeFormatting` shares the
  `textDocument/formatting` key.
- **Diagnostics**: two keys, mirroring their aggregation keying — pull
  diagnostics under `textDocument/diagnostic`, push diagnostics under
  `textDocument/publishDiagnostics`. Each layer is gated independently by
  `priorities` membership (host additionally by `bridge._self.enabled`);
  omit both layers (or use `_` with `priorities = []`) to fully turn
  bridge-driven diagnostics off. With host bridging opted in, host servers
  are pulled with the real document URI and their diagnostics merge with
  the injection regions' per the layer `strategy`. Caveat: SPONTANEOUS
  pushes a downstream server sends on its own bypass the strategy
  machinery when proactively republished — cached and concatenated across
  servers, admitting only the servers the target's
  `textDocument/publishDiagnostics` server-level `priorities` allowlist
  names (`maxFanOut` is not applied), except that push slots from pull-capable
  servers are suppressed in favor of pull results while the pull layer is
  active (in mixed configurations this can suppress a push whose server was
  not itself pulled; host `_self` pushes keep their real host URIs and
  ranges as-is). When cached pushes later answer a client pull
  (`pushFallback`), only push-driven servers' slots fold in (pull-capable
  servers excluded), admitting only the servers the
  `textDocument/diagnostic` server-level `priorities` allowlist names, under
  the CROSS-LAYER priorities/strategy — the server-level order and
  `maxFanOut` are not reapplied. To keep a push-driven server (e.g. a
  `languages = ["*"]` spell checker) out of one injection language on both
  surfaces, omit it from both keys' `priorities` — or from the `_` method
  wildcard's.
- **Current effect**: the `virt` layer answers inside injection regions, and
  the `host` layer answers on the host document itself for the bridged
  request methods — including pull/push diagnostics, with the `bridge._self`
  exceptions noted above — when host bridging is opted in. The `native`
  layer additionally computes definition/references/document highlight/
  rename from Tree-sitter bindings under `KAKEHASHI_EXPERIMENTAL=true` (for
  languages shipping a `bindings.scm`; runtime-range-adjusted (`#offset!` /
  `#trim!`) regions declined).
  Semantic tokens stay native-only for now.

> **Migration note**: the layer list was renamed `order` →
> `priorities` (and, one change earlier, the method map moved under
> `aggregation`: `layers.<method>` → `layers.aggregation.<method>`). Old
> keys are silently ignored — rewrite `layers.aggregation.<method>.order`
> (or the older `layers.<method>.order`) as
> `layers.aggregation.<method>.priorities`. The default `strategy` for
> `textDocument/formatting` also changed from `"preferred"` to
> `"concatenated"`; set it back explicitly if you relied on
> first-non-empty-layer-wins formatting with host bridging enabled.

**Bridge Filter Semantics:**

The `bridge` map in language configuration controls which injection languages are bridged:

| Value | Meaning |
|-------|---------|
| `{ "_": { "enabled": false }, "python": { "enabled": true } }` | Bridge only Python injections |
| `{ "r": { "enabled": false } }` | Bridge every configured injection language except R |
| `{}` | Disable bridging entirely for this host language |
| `null` or omitted | Bridge all configured languages (default) |

**Preparing Virtual Documents (experimental):**

Embedded code is not always valid as written: a Nix indented string's
content is indented by the host, and its `${…}` interpolations leave holes.
A language server can rewrite each virtual document before the downstream
servers see it, via `kakehashi/virtualDocument/prepare`
(see [the prepare protocol specification](specs/virtual-document-prepare-protocol.md)), when it advertises
`experimental.kakehashi.virtualDocumentPrepare`. The feature requires
`KAKEHASHI_EXPERIMENTAL=true`.

The server is chosen like those of any other method, by the method's
aggregation `priorities` among the servers bridged for the language (so the
server must list the languages it prepares, or `"*"`). The strategy is
always `preferred`: the first server in priority order that advertises the
request prepares the document; when none does, the document is sent as is.
The default `priorities = ["*"]` uses any server that offers it; `[]` opts
a language out. Like any method, it inherits the `aggregation._` entry's
`priorities` when it has no entry of its own: an allowlist of language
servers written there must name the peer too, or nothing prepares.

A server that advertises the request is asked wherever it is bridged, and
answering `null` still makes a document prepared, so a peer meant for some
hosts only is best enabled for those alone:

```toml
# Prepare nothing by default…
[languages._.bridge._.aggregation."kakehashi/virtualDocument/prepare"]
priorities = []

# …except injections in Nix, with tsudoi
[languages.nix.bridge._.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["tsudoi"]

[languageServers.tsudoi]
cmd = ["deno", "run", "-A", "npm:@atusy/tsudoi-language-server@0.1.0-alpha.2/cli", "--config", "/path/to/tsudoi.config.ts"]
languages = ["*"]       # the languages it prepares
```

Being bridged for those languages, the server also receives their
documents and takes part in their other methods; a method's `priorities`
that name the servers it should use keep it out.

The request presents the document as ordered segments: `content` (the
injected text) and `gap` (host text between `injection.combined` captures,
such as an interpolation). The answer may delete leading whitespace from
content lines, delete whole blank lines at the document's edges (the line
break after a Nix `''`, say, so a shebang is the first line), and replace
any gap with text of any length. Every such host text is a gap, a line
prefix between captures (a doc comment's `///`) as much as an
interpolation, so a peer decides by the gap's text and leaves alone what
needs no placeholder:

```ts
// tsudoi.config.ts
export default async () => ({
  methods: {
    initialize: async (context: any) => ({
      ...context.preparedResult,
      capabilities: {
        ...context.preparedResult.capabilities,
        experimental: { kakehashi: { virtualDocumentPrepare: true } },
      },
    }),
  },
  customMethods: {
    "kakehashi/virtualDocument/prepare": (_context: any, params: any) =>
      Promise.resolve({
        result: {
          segments: params.segments.map((segment: any) =>
            segment.type !== "gap"
              ? { type: "content" }
              : segment.content.startsWith("${")
                ? { type: "gap", content: "null" }
                : { type: "gap" }
          ),
        },
      }),
  },
});
```

kakehashi translates every position and range between the prepared and the
original document: hovers, definitions, diagnostics, folding ranges and the
like work as on any document. The edits of completion items, inlay hints,
color presentations, formatting (including range and on-type
formatting, and `kakehashi format`), renames, code actions (resolved or
not) and a server's own `workspace/applyEdit` are mapped back too: lines they add
regain the indentation the prepare server removed, and edits that would reach
into host text the prepared document does not show are dropped (completion
snippets are offered only on one line, without a tab, and in the forms
every editor expands alike — tabstops and placeholders written plainly,
no choices or variables — since editors re-indent, retab and parse
snippets differently whatever the item asks; a formatting result
that cannot be placed counts as its server failing, and
`kakehashi format` exits 2 when no other server formats the region; an
on-type result that cannot be placed is no result, logged at debug). If the
document is edited while a request is in flight, its answer brings no
edits: the editor's next request answers for the edited text (a
formatting request, rename, rename range, code action, color presentation
or linked-editing request overtaken so is answered as `ContentModified`,
which an editor showing the error lets the user retry; completion offers
no items and inlay hints keep only their labels; a server's
`workspace/applyEdit` is answered `applied: false` when it is versioned or
seen to be stale). Nothing waits for such an answer to become usable: it
is judged at once by whether the document is still the text the request
read. Linked
editing ranges and a rename's range are offered only where they cover in
the host exactly the text the server saw. On a region the prepare server
dedented unevenly (a line left at its own indentation), a rename, code
action or server's `workspace/applyEdit` that adds, removes or rewrites
lines is refused. None of the
edit-producing methods is available on a prepared document whose
injection is combined from separate pieces. Items listed from a prepared
document other than code actions are not resolved further:
`*/resolve`, and call and type hierarchy follow-ups (incoming and outgoing
calls, supertypes and subtypes), return nothing more — but a completion
item, whose resolve brings its documentation and detail, and the edits its
server adds then (an auto-import) as long as nothing was typed since the
list came: an editor that resolves the item it highlights gets them, one
that resolves only after inserting the accepted item (Neovim's built-in
completion) does not. A document the server fails to prepare is not sent downstream at
all; answer `null` to keep a document unchanged.
A document left unchanged is still asked about and waited for, but its
completion items come as from a document never prepared, snippets included.

### Configuration Files

kakehashi loads configuration from `~/.config/kakehashi/kakehashi.toml` (user config) and `./kakehashi.toml` (project config). Both use the same TOML format:

```toml
[features."textDocument/semanticTokens".captureMappings._]
"variable.builtin" = "variable.defaultLibrary"

[languages.custom_lang]
queries = [
    { path = "./queries/highlights.scm", kind = "highlights" }
]
```

Configuration files are merged with LSP initialization options (which take highest precedence).

The project file is loaded automatically. Like user configuration, it can
select programs to launch through `languageServers.<server>.cmd` and native
parser libraries to load through `languages.<language>.parser` or
`searchPaths`. Settings imported through `baseConfigFiles` have the same
capabilities; kakehashi does not prompt before using these settings.

A relative path such as `./queries/highlights.scm` above resolves against the directory of the file that contains it — see [Environment Variable Expansion](#environment-variable-expansion) for the full rule.

You can override the default locations with `--config-file`:

```bash
# Use a single custom config file (skips default user and project configs)
kakehashi --config-file /path/to/custom.toml

# Use multiple config files (merged in order; later files override earlier)
kakehashi --config-file /path/to/base.toml --config-file /path/to/overrides.toml

# Use an empty file for test isolation (only programmed defaults apply)
kakehashi --config-file /path/to/empty.toml
```

Each file selected directly — the discovered user file, the discovered project
file, and every `--config-file` argument — is a configuration **entry**. An
entry can prepend lower-precedence files with `baseConfigFiles`:

```toml
# kakehashi.toml
baseConfigFiles = [
  "$HOME/.config/kakehashi/languages.toml",
  "$HOME/.config/kakehashi/servers.toml",
]

# Settings in this file override both base files.
diagnosticsDebounceMs = 250
```

This entry is merged as if the base files had appeared immediately before it:

```bash
kakehashi \
  --config-file "$HOME/.config/kakehashi/languages.toml" \
  --config-file "$HOME/.config/kakehashi/servers.toml" \
  --config-file ./kakehashi.toml
```

The comparison describes the local layer order. Implicit discovery still
loads both ordinary entries, so the complete order is programmed defaults →
user base files → user file → project base files → project file → client
settings. `baseConfigFiles` values use the same expansion syntax described
above, including `$$` for a literal dollar sign; a relative value resolves
against the entry file's directory. Each base file's own relative setting
paths resolve against that base file's directory.

Composition is intentionally one level deep: a base file cannot contain
`baseConfigFiles`, and an entry can name at most 64 base files. At startup a
nested base or an entry over the limit is an unusable configuration, whether
discovered or explicitly selected; see
[Unusable startup configuration](#unusable-startup-configuration) for what
that means for the CLI and for the LSP server. A missing base file is skipped
with a visible warning. Explicit stacks
are retained for the session; implicit user/project entries and their bases are
reloaded after a workspace-root change. These later reloads retain tolerant
loading: invalid bases are warned about and skipped, and overflow loads only
the first 64.

When `--config-file` is specified:
- Default user config (`~/.config/kakehashi/kakehashi.toml`) is **skipped**
- Default project config (`./kakehashi.toml`) is **skipped**
- A file that is **absent** or **present but unusable** — unreadable, malformed
  TOML, larger than 8 MiB, carrying a path that cannot be expanded, or sitting
  somewhere whose own directory cannot be resolved — is handled as described in
  [Unusable startup configuration](#unusable-startup-configuration). Nothing is
  re-read while the session runs, so correcting the file means restarting the
  server (`:LspRestart`, or reloading the window).
- A path that expands badly is judged **per file**, so a later layer cannot mask
  an earlier layer's undefined variable — the merged result would never mention
  the mistake, because a later layer replaces path fields wholesale.
- Relative paths resolve against the process working directory, which for an
  editor-spawned server is the editor's rather than the workspace root.
- A path whose metadata cannot be read at all — an ancestor directory denying
  traversal, say — counts as unusable, not absent. So does a symlink whose
  target is gone: the path you named exists, it just does not lead to a config.
  A path *beneath* a broken symlink is a different case — nothing is there at
  all, so it is treated as absent, like any other missing directory.
- A key kakehashi does not recognise is **reported but not fatal**, so a file
  can carry a key a newer version understands without the older one refusing to
  start. Serde would otherwise drop `autoInstal = false` silently and leave you
  wondering why the default applied. Nested `features` keys follow the same
  warning policy, and recognized sibling settings remain effective. One
  caveat: in `format`/`diagnose` the warning has nowhere to go, since CLI mode
  surfaces only hard errors. (`workspace/didChangeConfiguration` is stricter
  still and rejects the whole pushed update — that one is a live edit, not a
  file you may share across versions.)
- Cross-field invariants (e.g. `debounceMs` ≤ `maxWaitMs`) are judged on the
  merged configuration, so splitting the two halves across two files is fine —
  but a combination that is invalid only once merged still fails: the CLI exits
  with status 2, and the LSP server shows an error and discards the merged file
  configuration in favour of programmed defaults.
- `initializationOptions` from the LSP client still apply on top, and keep their
  ordinary non-fatal behavior — but "non-fatal" covers two different outcomes.
  An override that fails to *parse* is warned about and dropped, leaving the
  config files in effect. An override that parses and then makes the merged
  configuration invalid — an unexpandable path, a violated invariant — discards
  the *whole* merge in favour of programmed defaults, so the config files do not
  survive it either. Only the abort is avoided, not the loss.

Implicitly discovered user and project files may be absent. If present, they
are validated like explicitly selected files.

#### Unusable startup configuration

What happens to a configuration file that cannot be used depends on who is
running kakehashi, not on how the file was selected:

- **`format` and `diagnose` stop.** A missing `--config-file` entry, a present
  but unusable file (explicit or discovered, including a base file it names),
  or a broken symbolic link on the way to a discovered file prints the path and
  reason to stderr and exits with status 2 before producing any output. These
  commands run unattended in CI, where a clean result computed on programmed
  defaults would be believed.
- **The LSP server keeps running.** It shows each such failure as an error
  message (`window/showMessage`) naming the path and starts with what did load.
  An unusable entry file is skipped; an unusable base file is skipped on its
  own, so the entry that names it still applies (an entry over the 64-base
  limit loads its first 64). An editor
  is better served by a server running on part of its configuration than by
  none at all; fix the file and restart the server.

## CLI Commands

The CLI uses a hierarchical subcommand structure: `kakehashi <resource> <action>`.

### Language Management

```bash
# Install a language (parser + queries)
kakehashi language install lua

# Install with verbose output
kakehashi language install lua --verbose

# Force reinstall
kakehashi language install python --force

# Custom data directory (--data-dir is a global flag, works at any position)
kakehashi --data-dir /custom/path language install go

# Bypass metadata cache
kakehashi language install ruby --no-cache

# List supported languages
kakehashi language list

# Show installed languages and their status
kakehashi language status

# Show status with file paths
kakehashi language status --verbose

# Show status for custom data directory
kakehashi --data-dir /custom/path language status

# Uninstall a language (parser + queries)
kakehashi language uninstall lua

# Uninstall without confirmation prompt
kakehashi language uninstall lua --force

# Uninstall all installed languages
kakehashi language uninstall --all --force
```

Installing a language is all-or-nothing. The parser, the language's query
files, and every query file it pulls in through `; inherits:` are prepared
first, and only made visible once all of them are ready. A failed install — no
network, an unsupported language, a compile error, or a base language that
cannot be downloaded — does not leave the language you asked for
half-installed: its parser and its queries are published together or not at
all. (If undoing a publish itself fails — a permission error, a file held open
— the command says so instead, and names what is left where.)

Two things a failed install can still leave behind. Queries for a *base*
language it had to fetch stay installed: they are shared with every language
that inherits them, and a base language nothing uses is inert. And bookkeeping —
the parser metadata cache, the `parser/` and `queries/` directories, the
per-language lock files, and the clearing of the language's uninstall
tombstone — is written either way.

Re-running the command is safe: whatever is already installed is left alone,
and the missing halves — including the queries of a base language it inherits —
are fetched without `--force`. Use `--force` to *replace* the requested
language's parser and queries, such as a parser that fails to load; base
languages are never replaced, so install one by name to refresh it.

One gap `--force` is the only fix for: a `--force` reinstall that is killed
between publishing the new queries and publishing the new parser leaves new
queries against the old parser. Both halves look installed, so a plain re-run
accepts them — reinstall with `--force` to line them up again. A kill that
leaves the parser itself missing needs no `--force`: a plain re-run sees the
missing half and fetches it.

Four more limits worth knowing, all of them about a language being *loaded*
while it is being installed, or about files upstream does not provide:

- Publication is atomic per file, not to readers. A running server that loads a
  language *while* a `--force` reinstall is publishing can see the new queries
  against the parser still being replaced, and keep that pairing until it
  reloads. Worse, a server that loads a language whose base language is being
  removed at that moment registers it with the query error as a warning and
  caches that verdict, so later opens do not retry the install. Fixing that
  takes both steps: install the missing language, then restart or reload the
  server, since the install repairs the disk and the reload clears the cached
  verdict. Installing while nothing is using the language avoids the whole
  situation.
- `injections.scm` is optional, for the language itself and for its base
  languages, but only a 404 means that upstream does not ship it. Any other
  download failure (another HTTP error, a timeout, a broken connection) fails
  the install and leaves what was installed before as it was, also with
  `--force`. Run the command again once the download works.
- Base languages are tracked by name, not by which query kind needed them. A
  base language is fetched with whatever kinds upstream publishes for it: if
  upstream does not ship the base language's `injections.scm`, a language whose
  own `injections.scm` inherits it installs successfully and fails to load its
  injections. If upstream adds the file later, or if an older kakehashi
  installed the base language although that download had failed, a plain re-run
  still skips the base language as complete —
  `kakehashi language install <base> --force` is what re-fetches it, followed by
  a server reload if it has already cached the failure.
- Staging files left behind by a process that was killed are collected by
  `kakehashi language status` on Linux and macOS. On Windows there is no
  portable way to tell whether the owning process is still running, so they are
  left alone. They are inert, and safe to delete by hand once no kakehashi
  server or install is running — while one is, a staging file may be the one it
  is compiling into.

### Configuration Management

```bash
# Print a default configuration template to stdout
kakehashi config init

# Write a template to a file
kakehashi config init --output ./kakehashi.toml

# Overwrite an existing file
kakehashi config init --output ./kakehashi.toml --force
```

`--force` only applies to file output. When writing to stdout (the default or
`--output -`), it emits a warning to stderr and still prints the generated
configuration or schema successfully.

Without `--force`, an entry already at the output path is never touched: the
file is created exclusively, so *anything* there — a regular file, a
directory, or a symlink, including a dangling one — makes the command report
an error and exit non-zero rather than write. With `--force`, a symlink is
followed rather than replaced, so the write lands on its target when that
target can be opened as a file.

### Formatting

`kakehashi format` formats files through the same downstream language servers
the LSP bridge uses: each injection region (e.g. a fenced code block in
Markdown) is sent to the servers configured for its language, and the edits
are applied back to the host file. Configuration comes from the usual config
files (`./kakehashi.toml` etc.) or `--config-file`.

A region's edges belong to the host, and formatting keeps them. They are the
line break after an opening delimiter on the same line (a Nix `''`), and the
final line break with the indentation after it (before a closing `''`, or the
closing fence). A formatter can still remove a leading blank line from a
fence, whose content opens at a line start. It can also trim blank lines
next to those edges. It cannot add a final line break to a region that ends
without one, or add blank lines before its final line break or after an
opening delimiter's line break. A region holding only whitespace, such as an
empty Nix `''` string, is left as it is. This applies to full and range formatting,
in the editor as well as here. On-type formatting is left as the server
answers: it reformats the line being typed, which at the end of an unclosed
fence is the region's last line.

Host text that a custom injection query leaves out of a region, such as the
`// ` before JSON extracted from a Rust comment, is not always repeated on lines
a formatter adds, and then has to be restored by hand. See
[Host text on lines a formatter adds](language-features.md#host-text-on-lines-a-formatter-adds)
for when this happens.

```bash
# Format files in place
kakehashi format README.md docs/

# Directories are walked recursively, respecting .gitignore;
# explicitly listed files are formatted even when gitignored
kakehashi format .

# Exclude paths (gitignore-style pattern, repeatable)
kakehashi format . --excludes vendor/ --excludes "*.gen.md"

# CI: don't write, exit 1 if anything would change
kakehashi format . --check

# Write changes but exit 1 if anything changed
kakehashi format . --fail-on-change

# Format stdin (result goes to stdout); the filename drives language detection
cat README.md | kakehashi format --stdin-filename README.md

# Indentation hints forwarded as LSP FormattingOptions (servers may ignore
# them in favor of their own config; defaults: --tab-size 4 --insert-spaces true)
kakehashi format . --tab-size 2 --insert-spaces false
```

Exit codes: `0` nothing to change (or changes written without
`--fail-on-change`), `1` changes detected under `--check`/`--fail-on-change`,
`2` usage error, I/O error, a refused write (see below), a configuration
file given with `--config-file` that could not be loaded, or downstream
formatter failure (a configured server failed to start, errored on the
request, timed out, or returned a protocol-invalid response). Only
*request-time* failures are strategy-aware: under `preferred` — the
bridge-level default for formatting, where several servers of one target
produce competing whole-document edits — the winner is authoritative, so a
non-winning server's failed request does not count, while `concatenated`
counts every server's. A server that fails to **start** always counts,
whichever strategy is in force and even if a fallback then formatted the
document.

In-place writes go through a temporary file and an atomic rename, so a crash
mid-write cannot leave a truncated source file behind. Two consequences: a
symlinked path stays a symlink (the file it resolves to is rewritten), and a
target reachable under more than one **hard link** is *refused* rather than
written — the rename moves only the named entry onto the new content, so the
other names would silently keep the old. Such a file is reported per file
and counted as a write error (exit `2`); the rest of the run continues.

That refusal is a best-effort guard, not a guarantee. It rests on the
link count the filesystem reports, so a mount that under-reports (some
FUSE backends, `cifs` without UNIX extensions) still splits the file
silently, as does Windows, where the count is not read at all. The count
is also checked immediately before the rename rather than atomically with
it, so a link created in that window is still split. `--check` is
unaffected either way: it answers whether the content would change, not
whether the write would succeed.

A configuration failure exits `2` before anything is written, so stdout stays
empty in `--stdin-filename` mode. A *downstream* failure does not: the content
is written first and the exit code reports the failure afterwards, so a caller
that pipes stdin through `format` must check the status rather than assume
empty output means failure.

### Diagnostics

`kakehashi diagnose` pulls diagnostics for files through the same bridge the
LSP server uses (injection regions via `virt`, the host document via
`bridge._self`, aggregated per `layers.aggregation`) and prints them in a
machine-readable format. File selection matches `format` (directories walked
respecting `.gitignore`, explicit paths win, `--excludes` filters every path
under the current directory — including explicitly listed ones).

Only **pull** diagnostics (`textDocument/diagnostic`) are reported. **Push**
diagnostics (`textDocument/publishDiagnostics`) are not collected, so a
downstream server that only publishes diagnostics — and does not answer a pull
request — contributes nothing to `kakehashi diagnose`.

```bash
# Report diagnostics (default format: file:line:col: severity: message [source])
kakehashi diagnose README.md docs/

# Output formats: default (the above) or jsonl (one JSON object per line)
kakehashi diagnose . --output-format jsonl

# CI gate: errors always exit 1; --fail-on-warning makes warnings fail too.
# To never fail on diagnostics, append `|| true`.
kakehashi diagnose . --fail-on-warning

# Diagnose stdin; the filename drives language detection and config resolution
cat README.md | kakehashi diagnose --stdin-filename README.md
```

The default format is presentation-oriented and intentionally lossy. The file
field preserves ordinary characters but renders terminal/bidirectional controls
as visible Rust-style escapes (for example, `\u{1b}`). In message and source
fields, leading and trailing whitespace is removed and internal runs become
single spaces before remaining controls are escaped. Use
`--output-format jsonl` when consumers need the original field values. JSON
escapes controls on the wire, but parsing each JSONL record recovers the exact
emitted Unicode field values. In path mode, `file` is cwd-relative when it is
under the current directory and absolute otherwise. It uses Rust's display
representation, which can be lossy for a non-UTF-8 filename.

Diagnostics go to stdout; the one-line summary, any errors, and `RUST_LOG`
output go to stderr — so stdout stays a clean data channel for `| jq` / `| head`
(redirect or ignore stderr in CI if the summary is unwanted).

Line and column are 1-based; a diagnostic with no severity is treated as an
error (so it can never silently slip past the gate). Exit codes: `0` no failing
diagnostic; `1` a failing diagnostic — any error always, plus warnings with
`--fail-on-warning` (info/hint never fail); `2` an operational error (a file
could not be read, a path could not be opened or fully enumerated, a
configuration file given with `--config-file` could not be loaded, or a
configured downstream server failed — including one that answered the
`textDocument/diagnostic` pull with an error response or a
present-but-malformed payload, matching `kakehashi format`'s strictness) —
independent of the diagnostics, so it surfaces a broken run rather than
looking clean to CI.

> Under the non-default `preferred` aggregation strategy, the winning server's
> result is authoritative, so a *non-winning* server's request-time failure is
> deliberately **not** counted toward exit `2` — a failure surfaces only when
> no server won (no non-empty result) *and* a contender actually failed. The
> default `concatenated` strategy counts every server's failure.

Diagnostics stream to stdout as each file is processed. Every file is always
scanned so the exit code reflects the whole set; if stdout is closed before the
scan finishes (e.g. `kakehashi diagnose . | head`), further writes are
suppressed but the scan still completes.

## Editor Integration

### Neovim

Using Neovim's built-in LSP client (0.11+):

```lua
vim.lsp.config.kakehashi = {
  cmd = { "kakehashi" },
  init_options = {
    -- LSP Bridge configuration (optional)
    languageServers = {
      pyright = {
        cmd = { "pyright-langserver", "--stdio" },
        languages = { "python" },
      },
      ["lua-language-server"] = {
        cmd = { "lua-language-server" },
        languages = { "lua" },
      },
    },
    languages = {
      _ = { autoInstall = true },
      markdown = {
        bridge = {
          python = {
            aggregation = {
              ["textDocument/completion"] = { priorities = { "pyright" }, maxFanOut = 1 },
            },
          },
          lua = {
            aggregation = {
              _ = { priorities = { "lua-language-server" } },
            },
          },
        },
      },
    },
  },
}
vim.lsp.enable("kakehashi")

-- Disable built-in treesitter highlighting to avoid conflicts
vim.api.nvim_create_autocmd("FileType", {
  callback = function()
    vim.treesitter.stop()
  end,
})
```

With nvim-lspconfig:

```lua
require("lspconfig").kakehashi.setup({
  init_options = {
    languages = { _ = { autoInstall = true } },
  },
})
```

### VS Code

kakehashi does not currently ship a first-party VS Code extension. If you use VS Code, register `kakehashi` through a generic LSP client extension and pass the same `initializationOptions` shown above.

### Other Editors

Any editor supporting LSP can use kakehashi. Configure it as a language server with the `kakehashi` command.

## Supported Languages

kakehashi supports any language with a Tree-sitter grammar available in nvim-treesitter. Common languages include:

- Lua, Python, Rust, Go, C, C++
- JavaScript, TypeScript, TSX, JSX
- HTML, CSS, JSON, YAML, TOML
- Markdown, LaTeX
- Bash, Fish, Zsh
- SQL, GraphQL
- And many more...

Run `kakehashi language list` for the complete list.

## Query Inheritance

Some languages inherit queries from base languages (see
[Query modelines](#query-modelines) for how the loader reads the directive):

| Language | Inherits From |
|----------|---------------|
| TypeScript | ecma |
| JavaScript | ecma, jsx |
| TSX | typescript, jsx |

When you install a language with inheritance, the base queries its
`highlights.scm` and `injections.scm` name are downloaded with it. Those are
the only kinds the installer fetches. LSP auto-install also discovers their
parents in configured runtime files, including overlays. The standalone
`language install` command uses the data directory only. Parents needed by
`bindings.scm` or a captures kind must be placed on a search path by hand
(see [Query modelines](#query-modelines)).

## Logging

kakehashi uses Rust's standard logging with `env_logger`. Configure logging via the `RUST_LOG` environment variable.

### Log Targets

| Target | Level | Description |
|--------|-------|-------------|
| `kakehashi::lock_recovery` | warn | Thread synchronization recovery events |
| `kakehashi::crash_recovery` | error | Panics escaping compute-pool work units |
| `kakehashi::query` | info | Query syntax/validation issues |

### Examples

```bash
# Enable all kakehashi logs at debug level
RUST_LOG=kakehashi=debug kakehashi

# Only show crash events (most severe)
RUST_LOG=kakehashi::crash_recovery=error kakehashi

# Show query issues (helpful for query authors)
RUST_LOG=kakehashi::query=info kakehashi

# Show lock recovery events (for debugging thread issues)
RUST_LOG=kakehashi::lock_recovery=warn kakehashi
```

**Note:** Logs are written to stderr. Stdout is reserved for LSP JSON-RPC protocol messages.

## Troubleshooting

### Parser fails to load

1. Check if the parser exists: `ls ~/.local/share/kakehashi/parser/`
2. Reinstall: `kakehashi language install <language> --force`
3. Check for ABI compatibility with your Tree-sitter version

### No syntax highlighting

1. Verify queries exist: `ls ~/.local/share/kakehashi/queries/<language>/`
2. Check LSP logs for errors
3. Ensure your editor has semantic tokens enabled

### Queries not working for TypeScript/JavaScript

These languages use query inheritance. Re-run the install to fetch any base
queries that are missing; if a base language cannot be downloaded the install
fails rather than leaving a dangling `; inherits:`:

```bash
kakehashi language install typescript
# This also installs the 'ecma' queries typescript inherits from
```
