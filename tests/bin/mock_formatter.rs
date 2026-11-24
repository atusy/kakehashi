//! Minimal mock LSP formatter for E2E tests of the concatenated formatting
//! pipeline (`tests/e2e/e2e_concatenated_formatting.rs`).
//!
//! Speaks just enough LSP over stdio to participate in the bridge: it answers
//! `initialize` with formatting capabilities, tracks document text via
//! `didOpen`/`didChange`/`didClose`, and answers formatting requests with a
//! single whole-document replacement edit whose content is a deterministic
//! transformation of the tracked text. The transformation is selected by the
//! first CLI argument so a chain of two instances can prove serial pipeline
//! order end-to-end:
//!
//! - `upper` — advertises `documentFormattingProvider`; uppercases the text.
//!   (In the modes answering `textDocument/formatting` and
//!   `textDocument/rangeFormatting` with a whole-document edit, formatting a
//!   text holding `OVERLAP` is answered with two overlapping edits: an
//!   answer no document takes; so is on-type formatting in `echo-document`
//!   mode.)
//! - `append` — advertises `documentFormattingProvider`; appends a
//!   `-- mock-marker` line (lowercase, so a later `upper` step would be
//!   detectable).
//! - `fill-blank` — advertises `documentFormattingProvider`; answers one
//!   insertion of `    pass` at the first blank line of the text, or no edit
//!   when it has none. Used by `tests/e2e/e2e_prefixed_region_edits.rs` for
//!   the blank lines of a nested fence, whose host prefix is a shorter one.
//! - `range-upper` — advertises ONLY `documentRangeFormattingProvider`;
//!   uppercases the text. Exercises the pipeline's capability-based
//!   whole-region rangeFormatting fallback (concatenated-formatting-pipeline
//!   Decision point 3.2).
//! - `echo-document` — advertises `hoverProvider`, `completionProvider`,
//!   `inlayHintProvider`, `colorProvider`, `documentFormattingProvider`,
//!   `documentRangeFormattingProvider`, `renameProvider`, `linkedEditingRangeProvider`,
//!   `codeActionProvider` (with resolve),
//!   `diagnosticProvider`, and full sync with save; hover
//!   answers the full text this server holds for the document, ranged over
//!   the hovered line in its own coordinates; formatting, range and on-type
//!   (`;`) formatting uppercase, each `; ` breaking the line; rename replaces the first line
//!   (with `MOCK_RENAME_AFTER_RELEASE`, once the release file exists, as
//!   prepareRename answers the word at the position; a document holding
//!   `REFUSE` gets an edit past its end instead); linked
//!   editing ranges are every occurrence of the word at the position; code
//!   actions are `echo-fix` (the first line replaced) and the lazy
//!   `echo-wrap` (resolved: the document wrapped in `do`/`end`); a pull diagnostic
//!   spans the first line and carries the full text; completion inserts
//!   `int(x)\nprint(y)` at the caret and the line `-- c` above the
//!   document's first (and offers `echo-plain` with no edit), inlay hints
//!   answer as in the other modes, and color presentations add one over
//!   (0, 6)-(0, 7); a document holding `SNIPPETS` gets an incomplete list
//!   of snippets inserting a variable only instead, and one holding
//!   `SNIPPET_EDIT` snippets inserted at the caret. Proves what a prepared virtual
//!   document looks like downstream and how its coordinates map back. On a
//!   save of a text holding `SHOW` it asks the editor to show the document
//!   with its first line selected; holding `EDIT`, it asks to apply an edit
//!   there (pinned to the version it holds when the text holds `VERSIONED`;
//!   with `MOCK_APPLY_EDIT_AFTER_CHANGE`, once it has read the document's
//!   next change) and
//!   logs `echo-document applied: <bool>` with the answer.
//! - `echo-document-push` — advertises only `hoverProvider` and full sync
//!   with save: hover and the save hooks as `echo-document`, and instead of
//!   pull diagnostics it pushes the first-line diagnostic on every
//!   didOpen/didChange.
//! - `echo-document-push-changes` — as `echo-document-push`, but its
//!   diagnostic carries the first line only, and it publishes only when the
//!   set differs from the one it last published for the document: a server
//!   that stays silent after an edit its diagnostics do not change with.
//! - `prepare-peer` — advertises
//!   `experimental.kakehashi.virtualDocumentPrepare` and answers
//!   `kakehashi/virtualDocument/prepare`: content dedented by its common
//!   indentation, blank lines at the document's edges deleted, every gap
//!   replaced by `MOCK_PREPARE_PLACEHOLDER` (default `--`). A document whose
//!   content holds `FAIL` gets an error; one holding `SLOW` is answered
//!   after two seconds.
//! - `failing-prepare-peer` — advertises as `prepare-peer` does, and answers
//!   every `kakehashi/virtualDocument/prepare` with an error: a peer that
//!   fails whatever the content, beside a `prepare-peer` that prepares it.
//! - `slow-empty` — advertises formatting, range and on-type (`;`)
//!   formatting, and answers each with no edits after a second and a half:
//!   a slow host layer for a test to edit the host while it runs.
//! - `empty-on-release` — `slow-empty`, but each formatting answer waits
//!   for the file `MOCK_RELEASE_FILE` names to exist instead of a delay: a
//!   barrier a test lifts once it has edited the host while a request runs
//!   (or, unlifted, a minute later).
//!   (A `didChange` cannot be the barrier: the upstream forwards the host's
//!   edit to this server only after its in-flight request is answered.)
//! - `definition` — advertises `definitionProvider` + `hoverProvider`;
//!   answers definition with a fixed Location that **echoes the requested
//!   URI** (and hover with the URI in the contents), but only for documents
//!   it received via `didOpen`. Used by `tests/e2e/e2e_host_bridge.rs` to prove
//!   the host bridge forwards the real client URI and returns the response
//!   verbatim (host-document-bridge).
//! - `open-documents` — advertises `hoverProvider`; answers hover on a
//!   document it holds with a JSON string naming that document's text, every
//!   URI it holds open and how many `didOpen`s it got for any document
//!   (`{"text": .., "open": [..], "opens": n}`). Used by
//!   `tests/e2e/e2e_reminted_region_close.rs` to prove an edited region keeps its
//!   virtual document, and one an edit mints anew does not leave its old one open
//!   beside the new one, and by `tests/e2e/e2e_request_text.rs` and
//!   `tests/e2e/e2e_text_order.rs` to prove which text a hover was answered for.
//! - `options-echo` — advertises `documentFormattingProvider`; replaces the
//!   text with a line echoing the received `FormattingOptions` (`tabSize`,
//!   `insertSpaces`), so tests can assert the options a client sent actually
//!   reach the downstream server (e.g. `kakehashi format --tab-size`).
//! - `fail-request` — advertises `documentFormattingProvider`, handshakes
//!   normally, then answers every formatting request with a JSON-RPC error.
//!   Exercises the request-time failure path (vs. a server that never
//!   starts), which `kakehashi format` must report instead of exiting 0.
//! - `malformed` — advertises `documentFormattingProvider`, handshakes
//!   normally, then answers formatting with a JSON-RPC *success* whose
//!   `result` is not a `TextEdit[]`. Exercises the malformed-payload
//!   request-failure path.
//! - `code-action` — advertises `codeActionProvider`; returns one
//!   edit-carrying quickfix plus one bare Command action (#568).
//! - `code-lens` / `code-lens-replacement` / `code-lens-slow-resolve` — advertise `codeLensProvider`
//!   with `resolveProvider`; the slow variant pauses before resolving;
//! - `code-lens-no-resolve` / `code-lens-no-resolve-reserved-data` — advertise
//!   code lenses without resolve support;
//!   answers `textDocument/codeLens` with one UNRESOLVED lens (data only) and
//!   `codeLens/resolve` by materializing a command that echoes the lens data.
//!   Used by `tests/e2e/e2e_code_lens_resolve.rs` (#355).
//! - `completion-resolve` / `completion-no-resolve` / `completion-resolve-plain` —
//!   answer `textDocument/completion` with one item; the first two differ in
//!   `completionProvider.resolveProvider`. `completion-resolve` answers a
//!   resolve with `detail` and a `textEdit` on line 2 (the host verbatim
//!   path); `completion-resolve-plain` fills only `detail`, so the reply
//!   survives the virt edit guard inside a one-line region.
//! - `code-action-lazy-delayed-resolve` / `code-lens-delayed-resolve` /
//!   `document-link-delayed-resolve` / `completion-resolve-delayed` /
//!   `completion-resolve-additional-edit` (lazy `additionalTextEdits` on the
//!   second virtual line) /
//!   `completion-resolve-import` (an item rewriting its line up to the caret,
//!   with a lazy line inserted at the document's start; not delayed) /
//!   `completion-resolve-reopen-delayed` /
//!   `code-lens-reopen-delayed-resolve` / `document-link-reopen-delayed-resolve`
//!   — like their base modes, but park the resolve reply (after a
//!   `window/logMessage` `<kind>-resolve-started`) until the next
//!   `textDocument/didChange` (the `-delayed-resolve` ones) or the reopened
//!   lifetime's `textDocument/didOpen` (the `-reopen-delayed-` ones), so a
//!   test can edit or close and reopen the host while the resolve is in
//!   flight.
//! - `inlay-hint-resolve` / `inlay-hint-resolve-replacement` — advertise
//!   `inlayHintProvider.resolveProvider = true`; answer `textDocument/inlayHint`
//!   with one hint (label part with a location and a command, an accept edit,
//!   opaque `data`) for any document synced via `didOpen`, and
//!   `inlayHint/resolve` with the lazy fields filled plus a tooltip echoing what
//!   the request carried (position, edit range, location, command name). The
//!   replacement variant tags its tooltip so a test can tell which process
//!   answered.
//! - `inlay-hint-no-resolve` / `inlay-hint-no-resolve-reserved-data` — advertise
//!   `resolveProvider = false`; the reserved-data variant puts the bridge's own
//!   envelope key into the hint's `data`.
//! - `inlay-hint-delayed-resolve` / `inlay-hint-reopen-delayed-resolve` — like
//!   `inlay-hint-resolve`, but park the resolve reply (after a
//!   `window/logMessage` `inlay-hint-resolve-started`) until the next
//!   `textDocument/didChange`, respectively the next `textDocument/inlayHint`.
//! - `inlay-hint-slow-resolve` — records the resolve request and any
//!   `$/cancelRequest` under `MOCK_LSP_CANCEL_DIR`, logs
//!   `inlay-hint-resolve-started`, and never answers.
//! - `inlay-hint-marker-resolve` — records the resolve request under
//!   `MOCK_LSP_CANCEL_DIR` and answers `textDocument/hover` with the requested
//!   URI and position, so a test can observe the virtual document a region
//!   maps to.
//! - `inlay-hint-progress` — like `inlay-hint-resolve`, but an inlay hint
//!   request with a work-done token reports progress on it, without an End, or,
//!   for a document containing `slow`, is held (after a `window/logMessage`
//!   `inlay-hint-parked:<id>`) until the next request without a token. Logs
//!   `inlay-hint-cancelled:<id>` for each `$/cancelRequest`.
//! - `inlay-hint-escaping-resolve` — like `inlay-hint-resolve`, but the resolve
//!   reply's accept edit ends on line 5, past any one-line region.
//! - `document-link-no-resolve-plain-data` /
//!   `document-link-no-resolve-reserved-data` — advertise
//!   `documentLinkProvider` with `resolveProvider: false` and answer with a
//!   link carrying opaque `data`: an ordinary payload, and one that occupies
//!   the reserved `kakehashi` key.
//! - `call-hierarchy-prepare` — advertises `callHierarchyProvider`, returns one
//!   preparation item, and expands it through incoming calls while echoing the
//!   downstream item for coordinate and envelope assertions.
//! - `document-link` / `document-link-resolve` / `document-link-resolve-replacement` — advertise
//!   `textDocument/documentLink` with one link whose tooltip identifies the
//!   requested URI. The resolve mode initially returns data only and materializes
//!   target/tooltip on `documentLink/resolve`.
//! - `document-link-slow-host` / `document-link-slow-virt` — like
//!   `document-link`, but sleeps before answering and records request-start
//!   and downstream `$/cancelRequest` markers under `MOCK_LSP_CANCEL_DIR`.
//! - `document-color` — advertises `colorProvider`, returns one red color for
//!   every open document, and presents it as `#ff0000`.
//! - `diagnostics` — advertises `diagnosticProvider`; answers
//!   `textDocument/diagnostic` with a full report carrying one diagnostic
//!   that echoes the requested URI, but only for documents it received via
//!   `didOpen`. Used to prove cross-layer diagnostic aggregation merges the
//!   host layer in (cross-layer-aggregation).
//! - `diagnostics-held-text` — like `diagnostics`, but the diagnostic's message
//!   is the text the server holds for the document. Used by
//!   `tests/e2e/e2e_request_text.rs` to prove which text a pull was answered
//!   for. With a path as the next argument, it answers `initialize` only once
//!   that file exists.
//! - `diagnostics-malformed` — advertises `diagnosticProvider`; answers
//!   `textDocument/diagnostic` with a successful response whose `result` is a
//!   present, non-null but unparsable report (unknown `kind`). Exercises the
//!   present-but-malformed-payload path (#488): CLI mode must count it as a
//!   request failure (exit 2), not read it as "no diagnostics".
//! - `diagnostics-push` — spontaneously **pushes** `textDocument/publishDiagnostics`
//!   on `didOpen` (one diagnostic on virtual line 0, no pull) and an empty list on
//!   `didChange`. Used by `tests/e2e/e2e_push_diagnostics.rs` to prove a downstream's
//!   spontaneous push reaches the editor in host coordinates and that an empty push
//!   clears it (#427).
//! - `diagnostics-push-pullcap` — advertises `diagnosticProvider` (pull-driven)
//!   AND spontaneously pushes one diagnostic on `didOpen`. Used by
//!   `tests/e2e/e2e_push_diagnostics.rs` to prove `pullFallback = false` still
//!   publishes a pull-driven server's spontaneous push (#425).
//! - `diagnostics-push-crash` — pushes the same diagnostic on `didOpen`, then exits
//!   the process on the next `didChange` to simulate a downstream crash while the
//!   host stays open. Used to prove the bridge evicts the dead connection's slots
//!   and republishes the host cleared (#469).
//! - `diagnostics-push-crash-once` — pushes a diagnostic on `didOpen`; the FIRST
//!   process (per `MOCK_LSP_WIRE_LOG`, via its `.died` marker) exits ~300 ms after
//!   that push with no client input, and every later process tags its push
//!   `:replacement` and leaves a `.replacement` marker. Used to prove the bridge
//!   respawns a crashed server and its diagnostics come back without any editor
//!   action — and that it does not when nothing open needs the server (#977).
//! - `diagnostics-push-crash-folders` — the same spontaneous one-time crash,
//!   with workspace-folder support; each diagnostic reports the folders known
//!   when that document was opened, including on the replacement process.
//! - `diagnostics-push-crash-downgrade` — reports folders as above, but only
//!   the first process supports folder changes; replacements require per-root
//!   fallback, exposing quiet documents omitted by a shared-only re-open.
//! - `diagnostics-refresh` — sends a `workspace/diagnostic/refresh` server→client
//!   request on `didOpen`. The bridge forwards it upstream to the editor; used to
//!   prove that forward is capability-gated (#521).
//! - `diagnostics-refresh-settled` — advertises pull diagnostics, answers every
//!   pull with the SAME one-diagnostic set, and sends its refresh 300 ms after
//!   answering the FIRST pull (the didOpen host-event pull). The commit was
//!   never nudged and the editor never pulled, so the pull-view lag must keep
//!   the forwarded refresh alive.
//! - `diagnostics-refresh-settled-pulled` — same settled answers, but the
//!   refresh fires 300 ms after the SECOND pull (the test client's covering
//!   pull, which clears the lag): the prefetch then commits an identical pull
//!   layer and the editor nudge must be absorbed (the refresh↔pull loop
//!   breaker). The post-answer delay is a scheduling margin, not a proof.
//! - `diagnostics-refresh-burst` — advertises pull diagnostics, sends generation
//!   1's refresh on `didOpen`, then emits generations 2–10 after the first pull.
//!   The editor-facing test keeps the leading refresh unacknowledged during that
//!   pull, so all later refreshes exercise debounce plus refresh single-flight.
//! - `on-type` — advertises `documentOnTypeFormattingProvider` with `}` and
//!   `;` as triggers; answers `textDocument/onTypeFormatting` with the
//!   uppercasing whole-document edit for ANY typed character (bridge-side
//!   trigger filtering is what `tests/e2e/e2e_on_type_formatting.rs` proves).
//! - `will-save` — advertises `hoverProvider` + a `textDocumentSync` Options
//!   block with `willSave`, `willSaveWaitUntil`, and `save` true. Records every
//!   `textDocument/willSave` (count + last reason + last URI) and
//!   `textDocument/didSave` (count + last URI + optional payload text), and answers
//!   `textDocument/willSaveWaitUntil` with a save-time edit echoing the
//!   requested URI (only for documents synced via `didOpen`). `hover` returns
//!   the recorded state as JSON, including the save payload and synchronized
//!   document text,
//!   so a test can prove the notifications reached this server carrying the URI
//!   it knows — the host URI for a host server, the *virtual* URI for a virt
//!   server. Used by `tests/e2e/e2e_host_bridge.rs` to prove host- AND virt-bridge
//!   willSave/didSave forwarding (#357).
//! - `will-save-slow` — like `will-save`, but sleeps 8s before answering
//!   `willSaveWaitUntil`, past kakehashi's 5s save budget. Lets the test prove
//!   the bridge times out and returns null near 5s instead of hanging the save
//!   on the 30s request timeout (#357 Q3).
//! - `will-save-incapable` — like `will-save` (records + reports save state via
//!   hover) but advertises NEITHER `willSave` nor `save`, so the bridge's
//!   per-server capability gate must skip it and its counts stay zero (#357).
//! - `will-save-include-text` — records save state and requires didSave text;
//!   hover exposes the received payload so forwarding can be checked exactly.
//! - `notify` — right after answering `initialize`, emits a
//!   `window/showMessage` followed by a `window/logMessage` notification.
//!   Used by `tests/e2e/e2e_window_notifications.rs` to prove the bridge forwards
//!   both window/* notifications unconditionally (#378). showMessage is sent
//!   FIRST, and the bridge preserves order, so the test asserts showMessage
//!   arrives ahead of logMessage.
//! - `workspace-folders` — advertises `workspace.workspaceFolders.{supported,
//!   changeNotifications}` + `hoverProvider`; records the `initialize`-time
//!   workspace folders and every `workspace/didChangeWorkspaceFolders`
//!   addition, then answers `textDocument/hover` with the sorted list of folder
//!   URIs it currently knows plus its process id (`folders:<uris>;pid:<n>`) (not gated on `didOpen` — the folder set is the
//!   subject under test, populated by initialize + didChangeWorkspaceFolders).
//!   Used by
//!   `tests/e2e/e2e_shared_instance.rs` (#391) to prove the shared-instance opt-in
//!   grows one downstream process's folder set across roots.
//! - `workspace-folders-dynamic` — like `workspace-folders`, but declares only
//!   `workspaceFolders.supported` statically and registers
//!   `workspace/didChangeWorkspaceFolders` via `client/registerCapability` on
//!   `initialized` (Pyright-style, #968). The hover's process id lets a test
//!   tell a forwarded folder change from a restart.
//! - `workspace-folders-dynamic-late` — like `workspace-folders-dynamic`, but
//!   registers on the first `textDocument/hover` this process receives, so a
//!   test can let other roots divert before the capability appears.
//! - `workspace-folders-static-id` — like `workspace-folders`, but declares
//!   `changeNotifications` as the registration id `"workspace-folders"`
//!   instead of `true` (#1117).
//! - `workspace-folders-static-id-unregister` — like
//!   `workspace-folders-static-id`, then withdraws that id via
//!   `client/unregisterCapability` on `initialized` (#1117).
//! - `edit-until-synced` — advertises four commands. `mock.holds` answers
//!   whether an open document contains its argument, or `victim` without one.
//!   `mock.edit` replaces `victim` through versioned `workspace/applyEdit` requests computed from
//!   the text this server holds: with `stale`, one after another, until a
//!   `didChange` for the document arrives, then with `fresh` until that edit is
//!   applied. It covers the time between a host edit and its `didChange`
//!   without the test having to hit it (#1200). `mock.compute` prepares one
//!   such edit without sending it, and `mock.send-computed` sends it later and
//!   answers what became of it: a server that is slow to send its edit. With
//!   the argument `unversioned`, `mock.compute` prepares a `changes` map. With
//!   `after-next-change`, `mock.send-computed` first waits for a `didChange` and
//!   for a `mock.holds` behind it: a command that goes on with the text it
//!   started from, while the server answers others.
//!
//! `--stamp-resolve-process` tags completion/action data and resolved output with
//! the process ID; `--reject-old-resolve` rejects data from another process.
//! `--exit-after-resolve-once` exits right after the first `codeAction/resolve`
//! or `completionItem/resolve` that is answered at once with a resolved item, so
//! the next resolve needs a replacement. "Once" is per `MOCK_LSP_WIRE_LOG`: it
//! shares that log's crash marker with the other crash-once modes.
//!
//! Only built for E2E runs (`required-features = ["e2e"]` in Cargo.toml).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use serde_json::{Value, json};

fn main() {
    let mode = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "upper".to_string());
    let stamp_resolve_process = std::env::args().any(|arg| arg == "--stamp-resolve-process");
    let reject_old_resolve = std::env::args().any(|arg| arg == "--reject-old-resolve");
    let exit_after_resolve_once = std::env::args().any(|arg| arg == "--exit-after-resolve-once");
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    let mut documents: HashMap<String, String> = HashMap::new();
    let mut opens = 0;
    // The version of each document as last opened or changed.
    let mut versions: HashMap<String, i64> = HashMap::new();
    // `edit-until-synced` mode: the edit `mock.compute` prepared.
    let mut computed_edit = Value::Null;
    // `echo-document-push-changes`: the diagnostics last published per
    // document.
    let mut last_pushed: HashMap<String, Value> = HashMap::new();
    // An applyEdit held for its document's next didChange (see
    // `MOCK_APPLY_EDIT_AFTER_CHANGE`).
    let mut pending_apply_edit: Option<(String, Value)> = None;
    // `workspace-folders` mode: every folder URI this server has been told
    // about, via `initialize` params and `workspace/didChangeWorkspaceFolders`.
    let mut workspace_folders: Vec<String> = Vec::new();
    // `workspace-folders-dynamic-late`: whether the one-shot registration on
    // the first hover has been sent.
    let mut registered_folder_changes = false;
    // `will-save` mode: counts + last-seen URI for the willSave/didSave
    // notifications, reported back via hover so the test can prove they arrived
    // and carried the right document URI (the virtual URI for a virt server,
    // the host URI for a host server) (#357).
    let mut will_save_count: usize = 0;
    let mut last_will_save_reason: i64 = 0;
    let mut last_will_save_uri: Option<String> = None;
    let mut did_save_count: usize = 0;
    let mut last_did_save_uri: Option<String> = None;
    let mut last_did_save_had_text = false;
    let mut last_did_save_text: Option<String> = None;
    let mut last_did_save_document_text: Option<String> = None;
    let mut diagnostic_generation: u64 = 0;
    // `diagnostics-push-crash-once`: a process started after the first one died
    // is the bridge's replacement; it tags its push so a test can tell the
    // re-published diagnostic from the original.
    let crash_once_replacement = matches!(
        mode.as_str(),
        "diagnostics-push-crash-once"
            | "diagnostics-push-crash-folders"
            | "diagnostics-push-crash-downgrade"
    ) && std::env::var("MOCK_LSP_WIRE_LOG")
        .is_ok_and(|path| Path::new(&format!("{path}.died")).exists());
    // ...and records that it started, so a test can tell no replacement came.
    if crash_once_replacement && let Ok(path) = std::env::var("MOCK_LSP_WIRE_LOG") {
        let _ = std::fs::write(format!("{path}.replacement"), b"");
    }
    // `diagnostics-refresh-prefetch-unchanged`: once ANY unchanged report was
    // answered, the baseline demonstrably exists — a later baseline-less full
    // request means a pull LOST it and is re-fetching.
    let mut unchanged_answered = false;
    // The delayed inlay resolvers park the reply here: `inlay-hint-delayed-
    // resolve` answers on the next `didChange`, `inlay-hint-reopen-delayed-
    // resolve` on the next `textDocument/inlayHint` — a deterministic
    // sent-state barrier for post-response freshness tests.
    let mut pending_inlay_resolve: Option<(Option<Value>, Value)> = None;
    // The other delayed resolvers park their reply here (one in flight per
    // test): `code-action-lazy-delayed-resolve` answers on the next
    // `didChange`; `completion-resolve-reopen-delayed`,
    // `code-lens-reopen-delayed-resolve` and
    // `document-link-reopen-delayed-resolve` on the next `didOpen` — the
    // reopened lifetime's, which the upstream forwards only after it has
    // processed the close and the reopen, so the reply lands after them.
    let mut pending_resolve: Option<(Option<Value>, Value)> = None;
    let mut pending_call_hierarchy_incoming: Option<(Option<Value>, Value)> = None;
    let mut pending_call_hierarchy_outgoing: Option<(Option<Value>, Value)> = None;
    let mut pending_type_hierarchy_supertypes: Option<(Option<Value>, Value)> = None;
    let mut pending_type_hierarchy_subtypes: Option<(Option<Value>, Value)> = None;
    // `peer-caller` mode: whether kakehashi's `initialize` advertised the
    // downstream peer API, reported back through `mock.peer` so a test can
    // prove feature detection works over the wire.
    let mut bridge_peer_advertised = false;

    while let Some(message) = read_message(&mut reader) {
        let method = message
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or_default();
        let id = message.get("id").cloned();
        append_wire_log(method, &message);
        track_version(&message, &mut versions);

        match method {
            "initialize" => {
                if let Some(gate) = std::env::args().nth(2)
                    && mode == "diagnostics-held-text"
                {
                    wait_for_file(Path::new(&gate));
                }
                bridge_peer_advertised = message
                    .pointer("/params/capabilities/experimental/kakehashi/bridgePeer")
                    == Some(&json!(true));
                let capabilities = match mode.as_str() {
                    // `peer-caller`: executing `mock.peer` makes this server
                    // discover its peers through kakehashi and proxy one
                    // request to the peer named by the command's first
                    // argument (bridge-peer-protocol); the second argument is
                    // the inner method (default `custom/ping`).
                    "peer-caller" => json!({
                        "executeCommandProvider": { "commands": ["mock.peer"] },
                        "textDocumentSync": 1
                    }),
                    "edit-until-synced" => json!({
                        "executeCommandProvider": { "commands": [
                            "mock.holds", "mock.edit", "mock.compute", "mock.send-computed"
                        ] },
                        "textDocumentSync": 1
                    }),
                    "range-upper" => json!({
                        "documentRangeFormattingProvider": true,
                        "textDocumentSync": 1
                    }),
                    // `cross-region`: a workspace-wide symbol index, like
                    // R's languageserver: definition and references search
                    // EVERY opened document, so a symbol defined in one
                    // injection region resolves from another.
                    // `cross-region-delayed` parks the definition reply until
                    // the next `didChange`, so an edit lands mid-flight.
                    "cross-region" | "cross-region-delayed" => json!({
                        "definitionProvider": true,
                        "typeDefinitionProvider": true,
                        "implementationProvider": true,
                        "declarationProvider": true,
                        "referencesProvider": true,
                        "textDocumentSync": 1
                    }),
                    "slow-empty" | "empty-on-release" => json!({
                        "documentFormattingProvider": true,
                        "documentRangeFormattingProvider": true,
                        "documentOnTypeFormattingProvider": { "firstTriggerCharacter": ";" },
                        "textDocumentSync": 1
                    }),
                    "definition" => json!({
                        "definitionProvider": true,
                        "hoverProvider": true,
                        "textDocumentSync": 1
                    }),
                    "open-documents" => json!({
                        "hoverProvider": true,
                        "textDocumentSync": 1
                    }),
                    "prepare-peer" | "failing-prepare-peer" => json!({
                        "textDocumentSync": { "openClose": true, "change": 1 },
                        "experimental": { "kakehashi": { "virtualDocumentPrepare": true } },
                    }),
                    "echo-document-push" | "echo-document-push-changes" => json!({
                        "hoverProvider": true,
                        "textDocumentSync": { "openClose": true, "change": 1, "save": true },
                    }),
                    "echo-document" => json!({
                        "hoverProvider": true,
                        "completionProvider": {},
                        "inlayHintProvider": true,
                        "colorProvider": true,
                        "documentFormattingProvider": true,
                        "documentRangeFormattingProvider": true,
                        "documentOnTypeFormattingProvider": { "firstTriggerCharacter": ";" },
                        "renameProvider": { "prepareProvider": true },
                        "linkedEditingRangeProvider": true,
                        "codeActionProvider": { "resolveProvider": true },
                        "textDocumentSync": { "openClose": true, "change": 1, "save": true },
                        "diagnosticProvider": {
                            "interFileDependencies": false,
                            "workspaceDiagnostics": false
                        },
                    }),
                    "call-hierarchy-prepare"
                    | "call-hierarchy-replacement"
                    | "call-hierarchy-marker-incoming"
                    | "call-hierarchy-slow-incoming"
                    | "call-hierarchy-delayed-incoming"
                    | "call-hierarchy-slow-outgoing"
                    | "call-hierarchy-delayed-outgoing" => json!({
                        "callHierarchyProvider": true,
                        "textDocumentSync": 1
                    }),
                    "type-hierarchy-prepare"
                    | "type-hierarchy-replacement"
                    | "type-hierarchy-marker-supertypes"
                    | "type-hierarchy-slow-supertypes"
                    | "type-hierarchy-delayed-supertypes"
                    | "type-hierarchy-marker-subtypes"
                    | "type-hierarchy-slow-subtypes"
                    | "type-hierarchy-delayed-subtypes" => json!({
                        "typeHierarchyProvider": true,
                        "textDocumentSync": 1
                    }),
                    "type-hierarchy-unsupported" => json!({
                        "textDocumentSync": 1
                    }),
                    "code-lens"
                    | "code-lens-replacement"
                    | "code-lens-slow-resolve"
                    | "code-lens-reopen-delayed-resolve"
                    | "code-lens-delayed-resolve" => json!({
                        "codeLensProvider": { "resolveProvider": true },
                        "textDocumentSync": 1
                    }),
                    "code-lens-no-resolve" | "code-lens-no-resolve-reserved-data" => json!({
                        "codeLensProvider": { "resolveProvider": false },
                        "textDocumentSync": 1
                    }),
                    "document-link-reopen-delayed-resolve"
                    | "document-link-delayed-resolve"
                    | "document-link-resolve"
                    | "document-link-resolve-replacement"
                    | "document-link-slow-resolve" => json!({
                        "documentLinkProvider": { "resolveProvider": true },
                        "textDocumentSync": 1
                    }),
                    "document-link" | "document-link-slow-host" | "document-link-slow-virt" => {
                        json!({
                            "documentLinkProvider": {},
                            "textDocumentSync": 1
                        })
                    }
                    "document-link-no-resolve-reserved-data"
                    | "document-link-no-resolve-plain-data" => json!({
                        "documentLinkProvider": { "resolveProvider": false },
                        "textDocumentSync": 1
                    }),
                    "document-color"
                    | "document-color-host"
                    | "document-color-virt"
                    | "document-color-empty-presentation"
                    | "document-color-slow-presentation" => json!({
                        "colorProvider": true,
                        "textDocumentSync": 1
                    }),
                    "inlay-hint-resolve"
                    | "inlay-hint-resolve-replacement"
                    | "inlay-hint-delayed-resolve"
                    | "inlay-hint-reopen-delayed-resolve"
                    | "inlay-hint-escaping-resolve"
                    | "inlay-hint-echo-resolve"
                    | "inlay-hint-slow-resolve"
                    | "inlay-hint-progress" => json!({
                        "inlayHintProvider": { "resolveProvider": true },
                        "executeCommandProvider": { "commands": ["mock.hint", "mock.resolved"] },
                        "textDocumentSync": 1
                    }),
                    "inlay-hint-marker-resolve" => json!({
                        "inlayHintProvider": { "resolveProvider": true },
                        "hoverProvider": true,
                        "textDocumentSync": 1
                    }),
                    "inlay-hint-no-resolve" | "inlay-hint-no-resolve-reserved-data" => json!({
                        "inlayHintProvider": { "resolveProvider": false },
                        "textDocumentSync": 1
                    }),
                    "code-action"
                    | "code-action-preferred"
                    | "code-action-reopen-order"
                    | "code-action-add-line" => json!({
                        "codeActionProvider": true,
                        "executeCommandProvider": { "commands": ["mock.run"] },
                        "textDocumentSync": 1
                    }),
                    // `code-action-lazy`: advertises resolveProvider and
                    // returns one LAZY action (data only, no edit) whose edit
                    // is materialized on codeAction/resolve — the
                    // rust-analyzer shape that motivates PR 4 (#568).
                    // `code-action-lazy-cmd` is like `code-action-lazy` but its
                    // resolve materializes a COMMAND (not an edit) — the bridge
                    // rewrites the command name to route executeCommand back to
                    // this server (#568 PR 6) and surfaces it executable.
                    // `code-action-lazy-retitle` is like `code-action-lazy` but
                    // its resolve returns a CHANGED title (LSP lets a server
                    // rewrite the title on resolve) — the bridge must surface
                    // the server's new title (re-suffixed), not the pre-resolve
                    // one.
                    // `code-action-lazy-multistep`: the first resolve returns NO
                    // edit but a CHANGED title (still lazy); the second resolve
                    // materializes the edit. Proves the bridge carries the
                    // server-changed title into the routing envelope so a
                    // match-by-title server sees the title it last advertised.
                    "code-action-lazy"
                    | "code-action-lazy-cmd"
                    | "code-action-lazy-retitle"
                    | "code-action-lazy-multistep"
                    | "code-action-lazy-fileop"
                    | "code-action-lazy-oob"
                    | "code-action-lazy-add-line"
                    | "code-action-lazy-delayed-resolve" => {
                        json!({
                            "codeActionProvider": { "resolveProvider": true },
                            "executeCommandProvider": { "commands": ["mock.run"] },
                            "textDocumentSync": 1
                        })
                    }
                    // `diagnostics-push-pullcap` is BOTH: it advertises
                    // `diagnosticProvider` (pull-driven) AND pushes on didOpen
                    // (below). Used to prove `pullFallback = false` still
                    // publishes a pull-driven server's spontaneous push (#425).
                    "diagnostics"
                    | "diagnostics-held-text"
                    | "diagnostics-save"
                    | "diagnostics-fail"
                    | "diagnostics-malformed"
                    | "diagnostics-refresh-prefetch"
                    | "diagnostics-refresh-prefetch-mixed"
                    | "diagnostics-refresh-prefetch-ack-order"
                    | "diagnostics-refresh-prefetch-disabled"
                    | "diagnostics-refresh-prefetch-fail"
                    | "diagnostics-refresh-prefetch-stale"
                    | "diagnostics-refresh-prefetch-unchanged"
                    | "diagnostics-refresh-settled"
                    | "diagnostics-refresh-settled-pulled"
                    | "diagnostics-refresh-burst"
                    | "diagnostics-push-pullcap" => json!({
                        "diagnosticProvider": {
                            "interFileDependencies": false,
                            "workspaceDiagnostics": false
                        },
                        "hoverProvider": matches!(mode.as_str(), "diagnostics-refresh-prefetch-mixed" | "diagnostics-refresh-prefetch-disabled"),
                        "textDocumentSync": 1
                    }),
                    // `completion-resolve`: advertises completion WITH
                    // resolveProvider and fills `detail` on
                    // completionItem/resolve — the shape that motivates #958
                    // (a host-layer item must still be resolvable).
                    // `completion-no-resolve` answers completion the same way
                    // but does NOT advertise resolveProvider, so the bridge
                    // must not weigh its items down with routing envelopes.
                    "completion-resolve"
                    | "completion-resolve-plain"
                    | "completion-resolve-echo-edit"
                    | "completion-resolve-text"
                    | "completion-resolve-reopen-delayed"
                    | "completion-resolve-delayed"
                    | "completion-resolve-additional-edit"
                    | "completion-resolve-additional-line"
                    | "completion-resolve-import" => json!({
                        "completionProvider": { "resolveProvider": true },
                        "textDocumentSync": 1
                    }),
                    "completion-no-resolve" | "completion-additional-line" => json!({
                        "completionProvider": {},
                        "textDocumentSync": 1
                    }),
                    "on-type" => json!({
                        "documentOnTypeFormattingProvider": {
                            "firstTriggerCharacter": "}",
                            "moreTriggerCharacter": [";"]
                        },
                        "textDocumentSync": 1
                    }),
                    "will-save" | "will-save-slow" => json!({
                        "hoverProvider": true,
                        "textDocumentSync": {
                            "openClose": true,
                            "change": 1,
                            "willSave": true,
                            "willSaveWaitUntil": true,
                            "save": { "includeText": false }
                        }
                    }),
                    // Records willSave/didSave like `will-save`, but advertises
                    // NEITHER save flag — so the bridge's per-server capability
                    // gate must skip it (its hover state stays at zero) (#357).
                    "will-save-incapable" => json!({
                        "hoverProvider": true,
                        "textDocumentSync": 1
                    }),
                    "will-save-include-text" => json!({
                        "hoverProvider": true,
                        "textDocumentSync": {
                            "openClose": true,
                            "change": 1,
                            "save": { "includeText": true }
                        }
                    }),
                    "workspace-folders"
                    | "diagnostics-push-crash-folders"
                    | "diagnostics-push-crash-downgrade"
                        if mode != "diagnostics-push-crash-downgrade"
                            || !crash_once_replacement =>
                    {
                        json!({
                            "hoverProvider": true,
                            "textDocumentSync": 1,
                            "workspace": {
                                "workspaceFolders": {
                                    "supported": true,
                                    "changeNotifications": true
                                }
                            }
                        })
                    }
                    // Declares folder-change support under a registration id,
                    // which LSP 3.18 lets the server unregister later (#1117).
                    "workspace-folders-static-id" | "workspace-folders-static-id-unregister" => {
                        json!({
                            "hoverProvider": true,
                            "textDocumentSync": 1,
                            "workspace": {
                                "workspaceFolders": {
                                    "supported": true,
                                    "changeNotifications": "workspace-folders"
                                }
                            }
                        })
                    }
                    // Declares `supported` but NOT `changeNotifications`:
                    // folder-change support arrives later, via a dynamic
                    // registration sent on `initialized` (#968).
                    "workspace-folders-dynamic" | "workspace-folders-dynamic-late" => json!({
                        "hoverProvider": true,
                        "textDocumentSync": 1,
                        "workspace": {
                            "workspaceFolders": { "supported": true }
                        }
                    }),
                    // Like `workspace-folders` but does NOT advertise the
                    // workspaceFolders capability, so a `preferSharedInstance`
                    // opt-in must fall back to per-root instances (#391).
                    "workspace-folders-incapable" => json!({
                        "hoverProvider": true,
                        "textDocumentSync": 1
                    }),
                    _ => json!({
                        "documentFormattingProvider": true,
                        "textDocumentSync": 1
                    }),
                };
                // Record the initialize-time workspace folders so the
                // `workspace-folders` mode can prove the first root is known
                // before any didChangeWorkspaceFolders arrives.
                if let Some(folders) = message
                    .pointer("/params/workspaceFolders")
                    .and_then(Value::as_array)
                {
                    for folder in folders {
                        if let Some(uri) = folder.get("uri").and_then(Value::as_str) {
                            workspace_folders.push(uri.to_string());
                        }
                    }
                }
                respond(&mut writer, id, json!({ "capabilities": capabilities }));
                if mode == "notify" {
                    notify(
                        &mut writer,
                        "window/showMessage",
                        json!({ "type": 2, "message": "mock show line" }),
                    );
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "mock log line" }),
                    );
                }
            }
            "initialized" if mode == "workspace-folders-dynamic" => {
                // Pyright-style: declare folder-change support only now,
                // through `client/registerCapability` (#968).
                request_with_params(
                    &mut writer,
                    json!("register-workspace-folders"),
                    "client/registerCapability",
                    json!({
                        "registrations": [{
                            "id": "workspace-folders",
                            "method": "workspace/didChangeWorkspaceFolders"
                        }]
                    }),
                );
            }
            "initialized" if mode == "workspace-folders-static-id-unregister" => {
                // Withdraw the folder-change support declared statically
                // under this id (#1117).
                request_with_params(
                    &mut writer,
                    json!("unregister-workspace-folders"),
                    "client/unregisterCapability",
                    json!({
                        "unregisterations": [{
                            "id": "workspace-folders",
                            "method": "workspace/didChangeWorkspaceFolders"
                        }]
                    }),
                );
            }
            // A response to one of this mock's own requests: nothing to
            // answer (the catch-all below would echo a bogus reply).
            "" if id == Some(json!(7001)) => {
                // The editor's answer to the `echo-document` applyEdit.
                let applied = message
                    .pointer("/result/applied")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                notify(
                    &mut writer,
                    "window/logMessage",
                    json!({ "type": 2, "message": format!("echo-document applied: {applied}") }),
                );
            }
            "" if id.is_some() => {}
            "shutdown" => respond(&mut writer, id, Value::Null),
            "exit" => break,
            "textDocument/didOpen" => {
                if let (Some(uri), Some(text)) = (
                    message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str),
                    message
                        .pointer("/params/textDocument/text")
                        .and_then(Value::as_str),
                ) {
                    documents.insert(uri.to_string(), text.to_string());
                    opens += 1;
                    if mode == "echo-document-push" {
                        notify(
                            &mut writer,
                            "textDocument/publishDiagnostics",
                            echo_document_diagnostics(uri, text),
                        );
                    }
                    if mode == "echo-document-push-changes" {
                        let first_line = text.lines().next().unwrap_or("");
                        let diagnostics = echo_document_diagnostics(uri, first_line);
                        if last_pushed.get(uri) != Some(&diagnostics) {
                            last_pushed.insert(uri.to_string(), diagnostics.clone());
                            notify(&mut writer, "textDocument/publishDiagnostics", diagnostics);
                        }
                    }
                    // The `-reopen-delayed-` resolvers answer their parked
                    // reply on the reopened lifetime's own `didOpen`: the
                    // upstream has processed the close and the reopen by the
                    // time it forwards this, so the reply is guaranteed to
                    // land after them (a trigger request could overtake both).
                    if matches!(
                        mode.as_str(),
                        "completion-resolve-reopen-delayed"
                            | "code-lens-reopen-delayed-resolve"
                            | "document-link-reopen-delayed-resolve"
                    ) && let Some((pending_id, pending_result)) = pending_resolve.take()
                    {
                        respond(&mut writer, pending_id, pending_result);
                    }
                    // `diagnostics-push` mode: spontaneously push one diagnostic on
                    // the virtual line 0 (no pull). The bridge translates it to host
                    // coordinates and publishes it to the editor (#427).
                    // `diagnostics-push-crash` pushes the same diagnostic, then exits
                    // the process on the next `didChange` to simulate a crash (#469).
                    if mode == "diagnostics-push"
                        || mode == "diagnostics-push-crash"
                        || mode == "diagnostics-push-pullcap"
                    {
                        notify(
                            &mut writer,
                            "textDocument/publishDiagnostics",
                            push_diagnostics(uri, true),
                        );
                    } else if matches!(
                        mode.as_str(),
                        "diagnostics-push-crash-once"
                            | "diagnostics-push-crash-folders"
                            | "diagnostics-push-crash-downgrade"
                    ) {
                        let message = if mode != "diagnostics-push-crash-once" {
                            json!({
                                "replacement": crash_once_replacement,
                                "foldersAtOpen": workspace_folders,
                            })
                            .to_string()
                        } else if crash_once_replacement {
                            format!("mock-push-diag:{uri}:replacement")
                        } else {
                            format!("mock-push-diag:{uri}")
                        };
                        notify(
                            &mut writer,
                            "textDocument/publishDiagnostics",
                            push_diagnostics_with_message(uri, message),
                        );
                        // Die on a timer, not on client input: a crash driven
                        // by an edit would let that edit's own reparse respawn
                        // the server, hiding whether anything recovers it
                        // proactively.
                        if !crash_once_replacement && crash_once() {
                            std::thread::spawn(|| {
                                std::thread::sleep(std::time::Duration::from_millis(300));
                                std::process::exit(0);
                            });
                        }
                    } else if mode == "diagnostics-push-burst" {
                        for generation in 1..=4 {
                            notify(
                                &mut writer,
                                "textDocument/publishDiagnostics",
                                push_diagnostics_with_message(
                                    uri,
                                    format!("mock-push-burst:{generation}"),
                                ),
                            );
                            let delay = if generation == 1 { 300 } else { 30 };
                            std::thread::sleep(std::time::Duration::from_millis(delay));
                        }
                    }
                    // `diagnostics-refresh`: ask the client (via the bridge) to
                    // re-pull diagnostics. The bridge forwards this upstream to the
                    // editor (#521). Fire-and-forget: the bridge's `null` ack comes
                    // back as a response with no `method`, which the read loop
                    // ignores. A fixed id is fine since nothing awaits the ack.
                    if mode == "diagnostics-refresh"
                        || matches!(
                            mode.as_str(),
                            "diagnostics-refresh-prefetch"
                                | "diagnostics-refresh-prefetch-disabled"
                                | "diagnostics-refresh-prefetch-unchanged"
                        )
                    {
                        request(&mut writer, json!(1000), "workspace/diagnostic/refresh");
                    } else if mode == "diagnostics-refresh-burst" {
                        diagnostic_generation = 1;
                        request(&mut writer, json!(1000), "workspace/diagnostic/refresh");
                    }
                }
            }
            "textDocument/didChange" => {
                // Full-sync only (textDocumentSync: 1): the last content
                // change carries the complete new text.
                if let (Some(uri), Some(text)) = (
                    message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str),
                    message
                        .pointer("/params/contentChanges")
                        .and_then(Value::as_array)
                        .and_then(|changes| changes.last())
                        .and_then(|change| change.get("text"))
                        .and_then(Value::as_str),
                ) {
                    documents.insert(uri.to_string(), text.to_string());
                    if pending_apply_edit
                        .as_ref()
                        .is_some_and(|(pending, _)| pending == uri)
                        && let Some((_, params)) = pending_apply_edit.take()
                    {
                        request_with_params(
                            &mut writer,
                            json!(7001),
                            "workspace/applyEdit",
                            params,
                        );
                    }
                    if mode == "echo-document-push" {
                        notify(
                            &mut writer,
                            "textDocument/publishDiagnostics",
                            echo_document_diagnostics(uri, text),
                        );
                    }
                    if mode == "echo-document-push-changes" {
                        let first_line = text.lines().next().unwrap_or("");
                        let diagnostics = echo_document_diagnostics(uri, first_line);
                        if last_pushed.get(uri) != Some(&diagnostics) {
                            last_pushed.insert(uri.to_string(), diagnostics.clone());
                            notify(&mut writer, "textDocument/publishDiagnostics", diagnostics);
                        }
                    }
                    // `diagnostics-push`: a follow-up push with an EMPTY list clears
                    // this source's contribution (#427).
                    if mode == "diagnostics-push" {
                        notify(
                            &mut writer,
                            "textDocument/publishDiagnostics",
                            push_diagnostics(uri, false),
                        );
                    }
                    // `diagnostics-push-crash`: exit the process now (the diagnostic
                    // pushed on didOpen is still live in the editor). The bridge's
                    // reader sees EOF, evicts this connection's slots, and republishes
                    // the host cleared (#469).
                    if mode == "diagnostics-push-crash" {
                        std::process::exit(0);
                    }
                    if mode == "inlay-hint-delayed-resolve"
                        && let Some((pending_id, pending_result)) = pending_inlay_resolve.take()
                    {
                        respond(&mut writer, pending_id, pending_result);
                    }
                    if matches!(
                        mode.as_str(),
                        "code-action-lazy-delayed-resolve"
                            | "code-lens-delayed-resolve"
                            | "document-link-delayed-resolve"
                            | "completion-resolve-delayed"
                            | "cross-region-delayed"
                    ) && let Some((pending_id, pending_result)) = pending_resolve.take()
                    {
                        respond(&mut writer, pending_id, pending_result);
                    }
                    if mode == "call-hierarchy-delayed-incoming"
                        && let Some((pending_id, pending_result)) =
                            pending_call_hierarchy_incoming.take()
                    {
                        respond(&mut writer, pending_id, pending_result);
                    }
                    if mode == "call-hierarchy-delayed-outgoing"
                        && let Some((pending_id, pending_result)) =
                            pending_call_hierarchy_outgoing.take()
                    {
                        respond(&mut writer, pending_id, pending_result);
                    }
                    if mode == "type-hierarchy-delayed-supertypes"
                        && let Some((pending_id, pending_result)) =
                            pending_type_hierarchy_supertypes.take()
                    {
                        respond(&mut writer, pending_id, pending_result);
                    }
                    if mode == "type-hierarchy-delayed-subtypes"
                        && let Some((pending_id, pending_result)) =
                            pending_type_hierarchy_subtypes.take()
                    {
                        respond(&mut writer, pending_id, pending_result);
                    }
                }
            }
            "textDocument/didClose" => {
                if let Some(uri) = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                {
                    documents.remove(uri);
                }
            }
            "textDocument/definition"
            | "textDocument/typeDefinition"
            | "textDocument/implementation"
            | "textDocument/declaration"
            | "textDocument/references"
                if mode == "cross-region" || mode == "cross-region-delayed" =>
            {
                let result = cross_region_locations(&documents, method, &message);
                if mode == "cross-region-delayed" && method == "textDocument/definition" {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "cross-region-definition-started" }),
                    );
                    pending_resolve = Some((id, result));
                    continue;
                }
                respond(&mut writer, id, result);
            }
            "textDocument/definition" => {
                // Echo the requested URI back in a fixed Location — but only
                // for documents this server actually received via didOpen,
                // so the test also proves the host document was synced.
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|uri| {
                        json!({
                            "uri": uri,
                            "range": {
                                "start": { "line": 1, "character": 0 },
                                "end": { "line": 1, "character": 4 }
                            }
                        })
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            "textDocument/willSave" => {
                // Notification (no id): record receipt + reason + URI so a later
                // hover can prove the bridge forwarded it carrying the document
                // URI this server knows (host or virtual) (#357).
                will_save_count += 1;
                if let Some(reason) = message.pointer("/params/reason").and_then(Value::as_i64) {
                    last_will_save_reason = reason;
                }
                last_will_save_uri = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            "textDocument/didSave" => {
                // Notification (no id): record receipt, URI, and the optional
                // payload text for the hover probe (#357).
                did_save_count += 1;
                last_did_save_text = message
                    .pointer("/params/text")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                last_did_save_had_text = last_did_save_text.is_some();
                last_did_save_uri = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                last_did_save_document_text = last_did_save_uri
                    .as_deref()
                    .and_then(|uri| documents.get(uri))
                    .cloned();
                if matches!(
                    mode.as_str(),
                    "echo-document" | "echo-document-push" | "echo-document-push-changes"
                ) {
                    // Announce the save with the text this server holds.
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({
                            "type": 2,
                            "message": format!(
                                "echo-document saved: {}",
                                last_did_save_document_text.clone().unwrap_or_default()
                            )
                        }),
                    );
                    let saved_uri = last_did_save_uri.clone().unwrap_or_default();
                    let held = last_did_save_document_text.clone().unwrap_or_default();
                    let first_line = json!({
                        "start": { "line": 0, "character": 0 },
                        "end": {
                            "line": 0,
                            "character": held.lines().next().map_or(0, |line| line.encode_utf16().count())
                        }
                    });
                    if held.contains("SHOW") {
                        request_with_params(
                            &mut writer,
                            json!(7000),
                            "window/showDocument",
                            json!({ "uri": saved_uri, "selection": first_line }),
                        );
                    }
                    if held.contains("EDIT") {
                        let edit = json!([{ "range": first_line, "newText": "edited" }]);
                        // Holding `VERSIONED`: pinned to the version this
                        // server holds.
                        let edit = if held.contains("VERSIONED") {
                            json!({ "documentChanges": [{
                                "textDocument": {
                                    "uri": saved_uri,
                                    "version": versions.get(&saved_uri).copied()
                                },
                                "edits": edit
                            }] })
                        } else {
                            json!({ "changes": { saved_uri.clone(): edit } })
                        };
                        // With `MOCK_APPLY_EDIT_AFTER_CHANGE` set, asked only
                        // once the document's next didChange is read: the
                        // edit is for the text saved, the server holding a
                        // newer one by then.
                        if std::env::var_os("MOCK_APPLY_EDIT_AFTER_CHANGE").is_some() {
                            pending_apply_edit = Some((saved_uri.clone(), json!({ "edit": edit })));
                        } else {
                            request_with_params(
                                &mut writer,
                                json!(7001),
                                "workspace/applyEdit",
                                json!({ "edit": edit }),
                            );
                        }
                    }
                }
            }
            "$/cancelRequest" => {
                record_mock_event(&mode, "cancel", &message);
                if mode == "inlay-hint-progress"
                    && let Some(cancelled) = message.pointer("/params/id")
                {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": format!("inlay-hint-cancelled:{cancelled}") }),
                    );
                }
            }
            "textDocument/willSaveWaitUntil" => {
                // `will-save-slow` stalls past kakehashi's 5s save budget so the
                // test can exercise the bridge's timeout-drop path: kakehashi
                // must return null near 5s (not wait the 30s request timeout).
                if mode == "will-save-slow" {
                    std::thread::sleep(std::time::Duration::from_secs(8));
                }
                // Answer with a save-time edit echoing the requested URI — but
                // only for documents synced via didOpen, so a successful edit
                // proves the host document was opened and the REAL URI was
                // forwarded verbatim (#357).
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|uri| {
                        json!([{
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 0 }
                            },
                            "newText": format!("willsave-edit:{uri}\n")
                        }])
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            "workspace/didChangeWorkspaceFolders" => {
                if mode == "diagnostics-push-crash-downgrade" && crash_once_replacement {
                    // This replacement cannot learn another root. Recording
                    // the notification anyway would let a broken bridge pass
                    // the fallback test by opening everything on one process.
                    continue;
                }
                // Notification (no id): record every added folder URI so a
                // later hover can prove the bridge announced the new root.
                if let Some(added) = message
                    .pointer("/params/event/added")
                    .and_then(Value::as_array)
                {
                    for folder in added {
                        if let Some(uri) = folder.get("uri").and_then(Value::as_str) {
                            workspace_folders.push(uri.to_string());
                        }
                    }
                }
            }
            "textDocument/hover" => {
                if mode == "workspace-folders-dynamic-late" && !registered_folder_changes {
                    // Register only once this process is first asked for
                    // something, so a test decides WHEN the capability appears.
                    // Sent before the hover answer: the bridge records it
                    // before routing that answer.
                    registered_folder_changes = true;
                    request_with_params(
                        &mut writer,
                        json!("register-workspace-folders"),
                        "client/registerCapability",
                        json!({
                            "registrations": [{
                                "id": "workspace-folders",
                                "method": "workspace/didChangeWorkspaceFolders"
                            }]
                        }),
                    );
                }
                let echoed = matches!(
                    mode.as_str(),
                    "echo-document" | "echo-document-push" | "echo-document-push-changes"
                )
                .then(|| {
                    message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(|uri| documents.get(uri))
                        .cloned()
                });
                let result = if let Some(text) = echoed {
                    // The text this server holds, and the hovered line's
                    // extent in ITS coordinates: a test can then prove both
                    // what reached the server and how its positions map back.
                    // A document it never received gets no hover.
                    let Some(text) = text else {
                        respond(&mut writer, id, Value::Null);
                        continue;
                    };
                    let line = message
                        .pointer("/params/position/line")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let width = text
                        .lines()
                        .nth(line as usize)
                        .map_or(0, |content| content.encode_utf16().count());
                    json!({
                        "contents": text,
                        "range": {
                            "start": { "line": line, "character": 0 },
                            "end": { "line": line, "character": width }
                        }
                    })
                } else if mode == "inlay-hint-marker-resolve" {
                    let observation = json!({
                        "uri": message.pointer("/params/textDocument/uri"),
                        "position": message.pointer("/params/position"),
                    });
                    json!({ "contents": observation.to_string() })
                } else if mode == "diagnostics-refresh-prefetch-disabled" {
                    json!({ "contents": format!("diagnostic-requests:{diagnostic_generation}") })
                } else if mode == "open-documents" {
                    // Everything this process holds open, beside the asked
                    // document's own text: a document the bridge forgot to
                    // close shows as a second URI.
                    message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(|uri| documents.get(uri))
                        .map(|text| {
                            let mut open: Vec<&String> = documents.keys().collect();
                            open.sort();
                            json!({
                                "contents": json!({ "text": text, "open": open, "opens": opens })
                                    .to_string()
                            })
                        })
                        .unwrap_or(Value::Null)
                } else if mode.starts_with("will-save") {
                    // Report the recorded willSave/didSave state as a JSON string
                    // so the test can prove the notifications reached this server
                    // and carried the document URI it knows (#357).
                    let document_text = message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(|uri| documents.get(uri));
                    let state = json!({
                        "will": will_save_count,
                        "reason": last_will_save_reason,
                        "willUri": last_will_save_uri,
                        "did": did_save_count,
                        "didUri": last_did_save_uri,
                        "didHadText": last_did_save_had_text,
                        "didText": last_did_save_text,
                        "didDocumentText": last_did_save_document_text,
                        "documentText": document_text,
                    });
                    json!({ "contents": state.to_string() })
                } else if mode.starts_with("workspace-folders") {
                    // Echo the sorted, de-duplicated set of folder URIs this
                    // single process currently knows. Not gated on didOpen: the
                    // folder set is the subject under test, and it is populated
                    // by initialize + didChangeWorkspaceFolders, not didOpen.
                    let mut folders = workspace_folders.clone();
                    folders.sort();
                    folders.dedup();
                    // `pid` lets a test tell one process that took a folder
                    // change apart from a replacement that was re-initialized
                    // with the same folders.
                    json!({
                        "contents": format!(
                            "folders:{};pid:{}",
                            folders.join(","),
                            std::process::id()
                        )
                    })
                } else {
                    message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .filter(|uri| documents.contains_key(*uri))
                        .map(|uri| json!({ "contents": format!("mock-hover:{uri}") }))
                        .unwrap_or(Value::Null)
                };
                respond(&mut writer, id, result);
                if mode == "diagnostics-refresh-prefetch-mixed" {
                    request(&mut writer, json!(1000), "workspace/diagnostic/refresh");
                }
            }
            "textDocument/codeLens" => {
                // One UNRESOLVED lens (data only, no command) on the first
                // line of the (virtual) document — the rust-analyzer shape
                // that motivates codeLens/resolve support (#355).
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|_| {
                        json!([{
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 5 }
                            },
                            "data": if mode == "code-lens-no-resolve-reserved-data" {
                                json!({ "kakehashi": {
                                    "origin": "forged",
                                    "host_uri": "file:///forged",
                                    "region_id": "",
                                    "injection_language": "",
                                    "offset": { "line": 0, "column": 0 },
                                    "inner": null,
                                    "host_layer": true
                                }})
                            } else {
                                json!({ "mock": "lens-1" })
                            }
                        }])
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            // A document holding `SNIPPETS` gets an incomplete list of
            // snippets only, each inserting a variable the client expands,
            // which a prepared document drops whole.
            "textDocument/completion"
                if mode == "echo-document"
                    && message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(|uri| documents.get(uri))
                        .is_some_and(|text| text.contains("SNIPPETS")) =>
            {
                respond(
                    &mut writer,
                    id,
                    json!({"isIncomplete": true, "items": [
                        {"label": "s", "insertTextFormat": 2, "insertText": "s$TM_SELECTED_TEXT"}
                    ]}),
                );
            }
            // A document holding `SNIPPET_EDIT` gets snippets inserted at
            // the caret: one on one line, one breaking lines.
            "textDocument/completion"
                if mode == "echo-document"
                    && message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(|uri| documents.get(uri))
                        .is_some_and(|text| text.contains("SNIPPET_EDIT")) =>
            {
                let position = message["params"]["position"].clone();
                let at = json!({ "start": position, "end": position });
                respond(
                    &mut writer,
                    id,
                    json!({"isIncomplete": false, "items": [
                        {"label": "call", "insertTextFormat": 2, "textEdit": {
                            "range": at, "newText": "f(${1:x})$0"
                        }},
                        {"label": "block", "insertTextFormat": 2, "textEdit": {
                            "range": at, "newText": "do\n\t${1:body}\n$0end"
                        }}
                    ]}),
                );
            }
            "textDocument/completion" if mode == "echo-document" => {
                // With `MOCK_COMPLETION_AFTER_RELEASE` set, once the file
                // `MOCK_RELEASE_FILE` names exists (or a minute later).
                wait_for_release("MOCK_COMPLETION_AFTER_RELEASE");
                let position = message["params"]["position"].clone();
                let result = json!({"isIncomplete": false, "items": [{ "label": "echo-plain" }, {
                    "label": "echo-edit",
                    "textEdit": {
                        "range": { "start": position, "end": position },
                        "newText": "int(x)\nprint(y)"
                    },
                    "additionalTextEdits": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 0 }
                        },
                        "newText": "-- c\n"
                    }]
                }]});
                respond(&mut writer, id, result);
            }
            // Answers only for documents this server received via `didOpen`,
            // so a non-null result proves the host document was synced and the
            // request carried the real URI. The item's `data` carries that URI
            // back, so `completionItem/resolve` can prove the downstream's own
            // data survived the round trip through the routing envelope (#958).
            "textDocument/completion" => {
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|uri| {
                        let mut result = json!({
                            "isIncomplete": false,
                            "items": [{
                                "label": "./test",
                                "kind": 19,
                                "data": { "mockPath": uri }
                            }]
                        });
                        if stamp_resolve_process {
                            result["items"][0]["data"]["mockPid"] = json!(std::process::id());
                        }
                        // `completion-additional-line`: the item brings a
                        // whole new line at the top of the document with it
                        // (the auto-import shape), so a test can see where a
                        // line-prefixed region puts that line.
                        // `completion-resolve-additional-line` brings the
                        // same line and also resolves.
                        if mode == "completion-additional-line"
                            || mode == "completion-resolve-additional-line"
                        {
                            result["items"][0]["additionalTextEdits"] = json!([{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 0 }
                                },
                                "newText": "-- import\n"
                            }]);
                        }
                        if mode == "completion-resolve-echo-edit" {
                            let position = &message["params"]["position"];
                            result["items"][0]["textEdit"] = json!({
                                "range": { "start": position, "end": position },
                                "newText": "x"
                            });
                        }
                        // The item rewrites its line up to the caret; what
                        // it needs above (an import) comes on resolve.
                        if mode == "completion-resolve-import" {
                            let position = &message["params"]["position"];
                            result["items"][0]["textEdit"] = json!({
                                "range": {
                                    "start": { "line": position["line"], "character": 0 },
                                    "end": position
                                },
                                "newText": "print"
                            });
                        }
                        result
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            // Fill in `detail` from the item's own `data` — absent in the
            // completion response, so a resolved item that carries it proves
            // the resolve actually reached this server.
            //
            // The materialized `textEdit` is what makes the e2e discriminate
            // the HOST routing branch: it sits on host line 2, which the VIRT
            // resolve path would reject as unsafe for the injection region
            // (a host envelope carries a zero offset and no region end, so
            // that path's guard fails closed) and serve the item unresolved.
            // Reaching the client intact proves the resolve took the verbatim
            // host path, not merely that some server answered.
            "completionItem/resolve" => {
                let mut item = message
                    .pointer("/params")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if reject_old_resolve && item["data"]["mockPid"] != json!(std::process::id()) {
                    respond_error(
                        &mut writer,
                        id,
                        -32603,
                        "data belongs to a previous process",
                    );
                    continue;
                }
                let path = item
                    .pointer("/data/mockPath")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string();
                item["detail"] = if stamp_resolve_process {
                    json!(format!(
                        "resolved-pid:{};data-pid:{}",
                        std::process::id(),
                        item["data"]["mockPid"]
                    ))
                } else if mode == "completion-resolve-text" {
                    json!(documents.get(&path))
                } else {
                    json!(format!("mock-resolved:{path}"))
                };
                // `completion-resolve-additional-line`: `detail` quotes the
                // edits received, so a test can see what the bridge sent back.
                // The first resolve brings another line, the second leaves the
                // edits out as unchanged, the later ones repeat them.
                if mode == "completion-resolve-additional-line" {
                    let received: String = item["additionalTextEdits"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|edit| edit["newText"].as_str())
                        .collect();
                    let resolves = item["data"]["resolves"].as_u64().unwrap_or(0);
                    if resolves == 0 {
                        item["additionalTextEdits"][0]["newText"] =
                            json!(format!("{received}-- resolved\n"));
                    } else if resolves == 1
                        && let Some(fields) = item.as_object_mut()
                    {
                        fields.remove("additionalTextEdits");
                    }
                    item["detail"] = json!(received);
                    item["data"]["resolves"] = json!(resolves + 1);
                    respond(&mut writer, id, item);
                    continue;
                }
                // `completion-resolve-plain`: fill only `detail`, so the reply
                // survives the bridge's edit guard inside a one-line region and
                // a test can tell a resolved item from an unresolved one.
                // `completion-resolve-additional-edit`: a lazy
                // `additionalTextEdits` on the SECOND virtual line, so a test
                // can assert the host range it is translated to depends on
                // the region's live per-line offsets.
                if mode == "completion-resolve-additional-edit" {
                    item["additionalTextEdits"] = json!([{
                        "range": {
                            "start": { "line": 1, "character": 0 },
                            "end": { "line": 1, "character": 0 }
                        },
                        // No newline: a prefixed (blockquote) region rejects
                        // inserted lines, which would carry no prefix.
                        "newText": "--[[resolved]] "
                    }]);
                }
                // `completion-resolve-import`: a lazy line at the document's
                // start, as an auto-import is added.
                if mode == "completion-resolve-import" {
                    item["additionalTextEdits"] = json!([{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 0 }
                        },
                        "newText": "local p = print\n"
                    }]);
                }
                if mode != "completion-resolve-plain"
                    && mode != "completion-resolve-import"
                    && mode != "completion-resolve-echo-edit"
                    && mode != "completion-resolve-text"
                    && mode != "completion-resolve-reopen-delayed"
                    && mode != "completion-resolve-delayed"
                    && mode != "completion-resolve-additional-edit"
                {
                    item["textEdit"] = json!({
                        "range": {
                            "start": { "line": 2, "character": 4 },
                            "end": { "line": 2, "character": 9 }
                        },
                        "newText": "resolved-edit"
                    });
                }
                // `completion-resolve-delayed` parks the reply until the next
                // `didChange`, so a test can move the region while the
                // resolve is in flight.
                if mode == "completion-resolve-reopen-delayed"
                    || mode == "completion-resolve-delayed"
                {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "completion-resolve-started" }),
                    );
                    pending_resolve = Some((id, item));
                } else {
                    respond(&mut writer, id, item);
                    if exit_after_resolve_once && crash_once() {
                        let _ = writer.flush();
                        std::process::exit(0);
                    }
                }
            }
            "textDocument/codeAction" if mode == "echo-document" => {
                // With `MOCK_CODE_ACTION_AFTER_RELEASE` set, answered only
                // once the file `MOCK_RELEASE_FILE` names exists (or a
                // minute later).
                wait_for_release("MOCK_CODE_ACTION_AFTER_RELEASE");
                // `echo-fix` replaces the first line; `echo-wrap` is lazy, its
                // resolve wrapping the document in `do`/`end`, the header and
                // the first line's indent as touching edits.
                let uri = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                // Holding `REFUSE`: one action whose edit reaches past the
                // document's end, which no map takes.
                if documents
                    .get(&uri)
                    .is_some_and(|text| text.contains("REFUSE"))
                {
                    respond(
                        &mut writer,
                        id,
                        json!([{
                            "title": "echo-refused",
                            "kind": "quickfix",
                            "edit": { "changes": { uri.clone(): [{
                                "range": {
                                    "start": { "line": 99, "character": 0 },
                                    "end": { "line": 99, "character": 0 }
                                },
                                "newText": "x"
                            }] } }
                        }]),
                    );
                    continue;
                }
                let width = documents
                    .get(&uri)
                    .and_then(|text| text.lines().next())
                    .map_or(0, |line| line.encode_utf16().count());
                respond(
                    &mut writer,
                    id,
                    json!([
                        {
                            "title": "echo-fix",
                            "kind": "quickfix",
                            "edit": { "changes": { uri.clone(): [{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": width }
                                },
                                "newText": "fixed"
                            }] } }
                        },
                        { "title": "echo-wrap", "kind": "refactor", "data": { "uri": uri } }
                    ]),
                );
            }
            "codeAction/resolve" if mode == "echo-document" => {
                let mut action = message.get("params").cloned().unwrap_or(Value::Null);
                let uri = action
                    .pointer("/data/uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let lines = documents.get(&uri).map_or(0, |text| text.lines().count());
                let at = |line: usize, text: &str| {
                    json!({
                        "range": {
                            "start": { "line": line, "character": 0 },
                            "end": { "line": line, "character": 0 }
                        },
                        "newText": text
                    })
                };
                let mut edits = vec![at(0, "do\n")];
                for line in 0..lines {
                    edits.push(at(line, "  "));
                }
                edits.push(at(lines, "end\n"));
                action["edit"] = json!({ "changes": { uri: edits } });
                respond(&mut writer, id, action);
            }
            "textDocument/codeAction" => {
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|_uri| {
                        if mode == "code-action-lazy"
                            || mode == "code-action-lazy-cmd"
                            || mode == "code-action-lazy-retitle"
                            || mode == "code-action-lazy-multistep"
                            || mode == "code-action-lazy-fileop"
                            || mode == "code-action-lazy-oob"
                            || mode == "code-action-lazy-add-line"
                            || mode == "code-action-lazy-delayed-resolve"
                        {
                            // One LAZY action: data only, no edit. The payload is
                            // materialized on codeAction/resolve (below).
                            let mut actions = json!([{
                                "title": "Lazy organize imports",
                                "kind": "source.organizeImports",
                                "data": { "mock": "lazy-1" }
                            }]);
                            if stamp_resolve_process {
                                actions[0]["data"]["mockPid"] = json!(std::process::id());
                            }
                            actions
                        } else if mode == "code-action-add-line" {
                            // One quickfix that adds a whole line above the
                            // document's first one, so a test can see where a
                            // line-prefixed region puts that line.
                            json!([{
                                "title": "Add a line",
                                "kind": "quickfix",
                                "edit": {
                                    "changes": {
                                        _uri: [{
                                            "range": {
                                                "start": { "line": 0, "character": 0 },
                                                "end": { "line": 0, "character": 0 }
                                            },
                                            "newText": "-- added\n"
                                        }]
                                    }
                                }
                            }])
                        } else if mode == "code-action-preferred" {
                            // One isPreferred quickfix — two of these servers let
                            // a test prove the cross-source isPreferred collapse
                            // runs even under cross-layer `preferred` (#568 PR 7).
                            json!([{
                                "title": "Preferred fix",
                                "kind": "quickfix",
                                "isPreferred": true,
                                "edit": {
                                    "changes": {
                                        _uri: [{
                                            "range": {
                                                "start": { "line": 0, "character": 0 },
                                                "end": { "line": 0, "character": 5 }
                                            },
                                            "newText": "fixed"
                                        }]
                                    }
                                }
                            }])
                        } else {
                            // `code-action` mode: one edit-carrying quickfix (an
                            // edit on the requested document at virtual line 0)
                            // plus one bare Command action, surfaced executable
                            // with a routed command name (#568 PR 6). Executing
                            // it drives executeCommand back to this server.
                            json!([
                                {
                                    "title": "Replace with fixed",
                                    "kind": "quickfix",
                                    "edit": {
                                        "changes": {
                                            _uri: [{
                                                "range": {
                                                    "start": { "line": 0, "character": 0 },
                                                    "end": { "line": 0, "character": 5 }
                                                },
                                                "newText": "fixed"
                                            }]
                                        }
                                    }
                                },
                                {
                                    "title": "Run mock command",
                                    "command": "mock.run"
                                }
                            ])
                        }
                    })
                    .unwrap_or(Value::Null);
                let surfaced_action = !result.is_null();
                respond(&mut writer, id, result);
                // `code-action-reopen-order`: die right after SURFACING the
                // action (a null result during the cold handshake must not
                // trigger this — the client has no routed command to fire yet),
                // so the command the client fires next lands on a RESPAWNED
                // connection whose document tracker was purged.
                // Never on the SECOND host, whose codeAction exists only to
                // open that host deterministically *before* the crash: its
                // response is what proves the didOpen reached this
                // incarnation, and dying there would destroy the predecessor
                // state the re-open test then attributes its evidence to.
                let second_host = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .is_some_and(|uri| uri.contains("second_host"));
                if mode == "code-action-reopen-order"
                    && surfaced_action
                    && !second_host
                    && crash_once()
                {
                    let _ = writer.flush();
                    std::process::exit(0);
                }
            }
            "codeAction/resolve" => {
                // Materialize the lazy action's edit, echoing the original
                // (unsuffixed) title and data back so the test can prove the
                // bridge restored the title and round-tripped the data. The
                // edit targets virtual line 0 of the region the action came
                // from — the bridge re-keys it to the host document.
                let title = message
                    .pointer("/params/title")
                    .and_then(Value::as_str)
                    .unwrap_or("Lazy organize imports")
                    .to_string();
                let data = message
                    .pointer("/params/data")
                    .cloned()
                    .unwrap_or(Value::Null);
                if reject_old_resolve && data["mockPid"] != json!(std::process::id()) {
                    respond_error(
                        &mut writer,
                        id,
                        -32603,
                        "data belongs to a previous process",
                    );
                    continue;
                }
                // Resolve against the virtual document the action came from —
                // the mock received its URI via didOpen (single-doc tests).
                let target_uri = documents.keys().next().cloned().unwrap_or_default();
                if mode == "code-action-lazy-cmd" {
                    // Resolve to a COMMAND instead of an edit: the bridge routes
                    // it (rewrites the name, strips data) and surfaces it
                    // executable (#568 PR 6).
                    respond(
                        &mut writer,
                        id,
                        json!({
                            "title": title,
                            "kind": "source.organizeImports",
                            "data": data,
                            "command": { "title": "Run it", "command": "mock.run" }
                        }),
                    );
                    continue;
                }
                if mode == "code-action-lazy-fileop" {
                    // Resolve to a CreateFile operation on the action's own
                    // VIRTUAL document URI. A virtual-URI file op cannot be
                    // represented in the host document, so the bridge must
                    // disable the action (with disabledSupport) rather than
                    // return an enabled action that applies nothing. ALSO change
                    // the title and attach a diagnostic (virtual line 0): the
                    // disabled outcome must carry the server's most accurate
                    // title (re-suffixed) and its host-translated diagnostics,
                    // not the pre-resolve action's.
                    respond(
                        &mut writer,
                        id,
                        json!({
                            "title": format!("{title} (fileop)"),
                            "kind": "source.organizeImports",
                            "data": data,
                            "diagnostics": [{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 5 }
                                },
                                "message": "fileop diag"
                            }],
                            "edit": {
                                "documentChanges": [
                                    { "kind": "create", "uri": target_uri }
                                ]
                            }
                        }),
                    );
                    continue;
                }
                if mode == "code-action-lazy-add-line" {
                    // Resolve to an edit that adds a whole line above the
                    // document's first one, so a test can see where a
                    // line-prefixed region puts that line when the edit
                    // arrives through resolve.
                    respond(
                        &mut writer,
                        id,
                        json!({
                            "title": title,
                            "kind": "source.organizeImports",
                            "data": data,
                            "edit": {
                                "changes": {
                                    target_uri: [{
                                        "range": {
                                            "start": { "line": 0, "character": 0 },
                                            "end": { "line": 0, "character": 0 }
                                        },
                                        "newText": "-- added\n"
                                    }]
                                }
                            }
                        }),
                    );
                    continue;
                }
                if mode == "code-action-lazy-oob" {
                    // Resolve to an edit whose range runs PAST the injected
                    // region (virtual line 5, while the lua fence has a single
                    // content line). Translating it by the region offset lands
                    // in host text after the fence — buffer corruption — so the
                    // bridge must reject it (disable), not forward it.
                    respond(
                        &mut writer,
                        id,
                        json!({
                            "title": title,
                            "kind": "source.organizeImports",
                            "data": data,
                            "edit": {
                                "changes": {
                                    target_uri: [{
                                        "range": {
                                            "start": { "line": 5, "character": 0 },
                                            "end": { "line": 5, "character": 3 }
                                        },
                                        "newText": "oops"
                                    }]
                                }
                            }
                        }),
                    );
                    continue;
                }
                if mode == "code-action-lazy-multistep" {
                    // Two-step resolve. The mock distinguishes the steps by
                    // whether the received title already carries the "(step2)"
                    // marker — which the bridge only forwards if it tracked the
                    // server-changed title into the routing envelope on step 1.
                    if !title.contains("(step2)") {
                        // Step 1: stay lazy (no edit), change the title, keep the
                        // data so the bridge re-envelopes for a second resolve.
                        respond(
                            &mut writer,
                            id,
                            json!({
                                "title": format!("{title} (step2)"),
                                "kind": "source.organizeImports",
                                "data": data
                            }),
                        );
                        continue;
                    }
                    // Step 2: the received title carries "(step2)", proving the
                    // bridge forwarded the tracked title — materialize the edit.
                    // If the bridge had dropped the tracked title, this branch is
                    // never reached and the action stays lazy forever.
                    respond(
                        &mut writer,
                        id,
                        json!({
                            "title": title,
                            "kind": "source.organizeImports",
                            "data": data,
                            "edit": {
                                "changes": {
                                    target_uri: [{
                                        "range": {
                                            "start": { "line": 0, "character": 0 },
                                            "end": { "line": 0, "character": 5 }
                                        },
                                        "newText": if stamp_resolve_process { format!("resolved-pid:{};data-pid:{}", std::process::id(), data["mockPid"]) } else { format!("organized:{title}") }
                                    }]
                                }
                            }
                        }),
                    );
                    continue;
                }
                // `code-action-lazy-retitle`: return a title DIFFERENT from the
                // one received. LSP lets a server rewrite the title on resolve;
                // the bridge must surface this new title (re-suffixed), not the
                // pre-resolve title it remembered. The discriminating test
                // asserts the client sees the changed title.
                let response_title = if mode == "code-action-lazy-retitle" {
                    format!("{title} (resolved)")
                } else {
                    title.clone()
                };
                // Embed the RECEIVED title in the edit's newText: the bridge
                // re-suffixes the response title (overwriting our echo), but it
                // never rewrites newText, so this is the only place the test can
                // observe which title actually reached the server. If the bridge
                // failed to restore the original (unsuffixed) title before
                // forwarding, the mock would see "... — mock-codeaction" here.
                let result = json!({
                    "title": response_title,
                    "kind": "source.organizeImports",
                    "data": data,
                    "edit": {
                        "changes": {
                            target_uri: [{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 5 }
                                },
                                "newText": if stamp_resolve_process { format!("resolved-pid:{};data-pid:{}", std::process::id(), data["mockPid"]) } else { format!("organized:{title}") }
                            }]
                        }
                    }
                });
                if mode == "code-action-lazy-delayed-resolve" {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "code-action-resolve-started" }),
                    );
                    pending_resolve = Some((id, result));
                } else {
                    respond(&mut writer, id, result);
                    if exit_after_resolve_once && crash_once() {
                        let _ = writer.flush();
                        std::process::exit(0);
                    }
                }
            }
            "workspace/executeCommand" => {
                // The bridge stripped its routing prefix, so we see our OWN
                // command name (`mock.run`). Prove execute → applyEdit → relay
                // composes with PR 5: ask the client to apply an edit on our
                // virtual document (the bridge translates it host-ward), then
                // answer the executeCommand with a verbatim-relayed result.
                let command = message
                    .pointer("/params/command")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if command == "mock.peer" {
                    // Ids 5000-5001 are this flow's server-initiated requests,
                    // a block apart from applyEdit's 4000 like every other flow.
                    let target_name = message
                        .pointer("/params/arguments/0")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let inner_method = message
                        .pointer("/params/arguments/1")
                        .and_then(Value::as_str)
                        .unwrap_or("custom/ping")
                        .to_string();
                    let inner_params = message
                        .pointer("/params/arguments/2")
                        .cloned()
                        .unwrap_or_else(|| json!({ "probe": true }));
                    request_with_params(
                        &mut writer,
                        json!(5000),
                        "kakehashi/bridge/peer",
                        json!({}),
                    );
                    let discovery = read_response(&mut reader, &mut writer, 5000);
                    let target = discovery["result"]
                        .as_array()
                        .and_then(|peers| peers.iter().find(|peer| peer["name"] == target_name))
                        .cloned();
                    let forwarded = {
                        let peer = target.unwrap_or_else(|| json!({ "id": "unknown-peer" }));
                        request_with_params(
                            &mut writer,
                            json!(5001),
                            "kakehashi/bridge/peer/request",
                            json!({
                                "id": peer["id"],
                                "method": inner_method,
                                "params": inner_params
                            }),
                        );
                        read_response(&mut reader, &mut writer, 5001)
                    };
                    respond(
                        &mut writer,
                        id,
                        json!({
                            "bridgePeer": bridge_peer_advertised,
                            "peers": discovery["result"],
                            "discovery": discovery,
                            "forwarded": forwarded,
                        }),
                    );
                    continue;
                }
                if command == "mock.holds" {
                    let word = message
                        .pointer("/params/arguments/0")
                        .and_then(Value::as_str)
                        .unwrap_or("victim");
                    let holds = documents.values().any(|text| text.contains(word));
                    respond(&mut writer, id, json!(holds));
                    continue;
                }
                if command == "mock.edit" {
                    let refusals =
                        edit_until_synced(&mut reader, &mut writer, &mut documents, &mut versions);
                    respond(&mut writer, id, json!({ "refusals": refusals }));
                    continue;
                }
                if command == "mock.compute" {
                    let uri = victim_document(&documents);
                    computed_edit =
                        victim_edit(&uri, &documents[&uri], versions[&uri], "computed earlier");
                    if message.pointer("/params/arguments/0") == Some(&json!("unversioned")) {
                        let edits = computed_edit["edit"]["documentChanges"][0]["edits"].take();
                        computed_edit = json!({ "edit": { "changes": { uri: edits } } });
                    }
                    respond(&mut writer, id, json!(null));
                    continue;
                }
                if command == "mock.send-computed" {
                    if message.pointer("/params/arguments/0") == Some(&json!("after-next-change")) {
                        let mut changed_text = false;
                        loop {
                            let next = read_message(&mut reader)
                                .expect("stdin stays open until the document changes");
                            append_wire_log(next["method"].as_str().unwrap_or_default(), &next);
                            track_version(&next, &mut versions);
                            if next["method"] == "textDocument/didChange" {
                                let changed = &next["params"]["textDocument"]["uri"];
                                let text = &next["params"]["contentChanges"][0]["text"];
                                if let (Some(uri), Some(text)) = (changed.as_str(), text.as_str()) {
                                    documents.insert(uri.to_string(), text.to_string());
                                }
                                changed_text = true;
                            } else if changed_text && next["params"]["command"] == "mock.holds" {
                                let holds = documents.values().any(|text| text.contains("victim"));
                                respond(&mut writer, next.get("id").cloned(), json!(holds));
                                break;
                            }
                        }
                    }
                    request_with_params(
                        &mut writer,
                        json!(6000),
                        "workspace/applyEdit",
                        computed_edit.clone(),
                    );
                    let answer = read_response(&mut reader, &mut writer, 6000);
                    respond(&mut writer, id, answer["result"].clone());
                    continue;
                }
                if command == "mock.run" {
                    let target_uri = documents.keys().next().cloned().unwrap_or_default();
                    request_with_params(
                        &mut writer,
                        json!(4000),
                        "workspace/applyEdit",
                        json!({
                            "edit": {
                                "changes": {
                                    target_uri: [{
                                        "range": {
                                            "start": { "line": 0, "character": 0 },
                                            "end": { "line": 0, "character": 5 }
                                        },
                                        "newText": "executed"
                                    }]
                                }
                            }
                        }),
                    );
                    // Wait for the client's applyEdit response (relayed by the
                    // bridge) before completing executeCommand — real servers
                    // sequence it this way, and it makes the applyEdit reach the
                    // client strictly before this command's response. During
                    // executeCommand handling the applyEdit response (id 4000) is
                    // the only message the bridge sends back, so read exactly one
                    // and FAIL FAST on anything else rather than silently
                    // swallowing an interleaved request/notification.
                    match read_message(&mut reader) {
                        Some(reply) if reply.get("id").and_then(Value::as_i64) == Some(4000) => {}
                        other => panic!(
                            "mock executeCommand: expected the applyEdit response (id 4000), \
                             got {other:?}"
                        ),
                    }
                }
                respond(&mut writer, id, json!({ "executed": command }));
            }
            "textDocument/diagnostic" if mode == "echo-document" => {
                // One diagnostic over the document's first line, carrying the
                // whole text this server holds.
                let text = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .and_then(|uri| documents.get(uri))
                    .cloned();
                let result = match text {
                    None => json!({ "kind": "full", "items": [] }),
                    Some(text) => {
                        let width = text
                            .lines()
                            .next()
                            .map_or(0, |line| line.encode_utf16().count());
                        json!({
                            "kind": "full",
                            "items": [{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": width }
                                },
                                "message": text,
                                "source": "echo-document"
                            }]
                        })
                    }
                };
                respond(&mut writer, id, result);
            }
            "textDocument/diagnostic" => {
                if mode == "diagnostics-save" {
                    diagnostic_generation += 1;
                }
                if matches!(
                    mode.as_str(),
                    "diagnostics-refresh-prefetch"
                        | "diagnostics-refresh-prefetch-mixed"
                        | "diagnostics-refresh-prefetch-disabled"
                ) {
                    diagnostic_generation += 1;
                    if mode != "diagnostics-refresh-prefetch-disabled" {
                        std::thread::sleep(std::time::Duration::from_millis(1000));
                    }
                }
                if mode == "diagnostics-fail" {
                    // Healthy handshake (advertises diagnosticProvider), broken
                    // request: exercises the request-time diagnostic failure
                    // path (vs. a server that never starts), which CLI mode
                    // must not read as "no diagnostics".
                    respond_error(&mut writer, id, -32603, "mock diagnostic request failure");
                    continue;
                }
                if mode == "diagnostics-refresh-prefetch-fail" {
                    diagnostic_generation += 1;
                    if diagnostic_generation == 1 {
                        respond(
                            &mut writer,
                            id,
                            json!({
                                "kind": "full",
                                "resultId": "refresh-prefetch-before-failure",
                                "items": [{
                                    "range": {
                                        "start": { "line": 0, "character": 0 },
                                        "end": { "line": 0, "character": 1 }
                                    },
                                    "severity": 2,
                                    "message": "mock-diagnostic-before-refresh-failure"
                                }]
                            }),
                        );
                        request(&mut writer, json!(1000), "workspace/diagnostic/refresh");
                    } else if diagnostic_generation == 2 {
                        respond_error(&mut writer, id, -32603, "mock refresh prefetch failure");
                    } else if message
                        .pointer("/params/previousResultId")
                        .and_then(Value::as_str)
                        == Some("refresh-prefetch-before-failure")
                    {
                        respond(
                            &mut writer,
                            id,
                            json!({
                                "kind": "unchanged",
                                "resultId": "refresh-prefetch-before-failure"
                            }),
                        );
                    } else {
                        respond(&mut writer, id, json!({ "kind": "full", "items": [] }));
                    }
                    continue;
                }
                if mode == "diagnostics-refresh-prefetch-ack-order" {
                    diagnostic_generation += 1;
                    if diagnostic_generation == 1 {
                        respond(&mut writer, id, json!({ "kind": "full", "items": [] }));
                        request(&mut writer, json!(1000), "workspace/diagnostic/refresh");
                        match read_message(&mut reader) {
                            Some(reply) if reply.get("id") == Some(&json!(1000)) => {}
                            other => panic!(
                                "refresh prefetch started before its downstream ACK: {other:?}"
                            ),
                        }
                    } else {
                        // The prefetch pull (generation 2) answers with a CHANGED
                        // set so the cycle keeps its editor-facing refresh — an
                        // unchanged covering prefetch is absorbed by the bridge,
                        // which would leave this test's completion signal unsent.
                        respond(
                            &mut writer,
                            id,
                            json!({
                                "kind": "full",
                                "items": [{
                                    "range": {
                                        "start": { "line": 0, "character": 0 },
                                        "end": { "line": 0, "character": 1 }
                                    },
                                    "severity": 2,
                                    "message": "mock-diagnostic-ack-order-changed"
                                }]
                            }),
                        );
                    }
                    continue;
                }
                if mode == "diagnostics-refresh-settled"
                    || mode == "diagnostics-refresh-settled-pulled"
                {
                    diagnostic_generation += 1;
                    // Every pull answers the SAME settled set, so the
                    // forwarded-refresh prefetch commits an identical pull
                    // layer. In the plain mode the refresh fires after the
                    // FIRST pull (the didOpen host-event pull) — the editor
                    // has never pulled, so the un-nudged commit's pull-view
                    // lag must keep the forward alive. In the `-pulled` mode
                    // it fires after the SECOND pull (the test client's own
                    // covering pull, which clears the lag) — the bridge must
                    // then absorb the nudge (the refresh↔pull loop breaker).
                    // The post-answer delay gives kakehashi's commit a large
                    // head start over the refresh's prefetch; it is a margin,
                    // not a proof — if load ever inverts it, the affected
                    // test fails red (never a false green).
                    respond(
                        &mut writer,
                        id,
                        json!({
                            "kind": "full",
                            "items": [{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 1 }
                                },
                                "severity": 2,
                                "message": "mock-diagnostic-refresh-settled"
                            }]
                        }),
                    );
                    let refresh_after = if mode == "diagnostics-refresh-settled" {
                        1
                    } else {
                        2
                    };
                    if diagnostic_generation == refresh_after {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        request(&mut writer, json!(1000), "workspace/diagnostic/refresh");
                    }
                    continue;
                }
                if mode == "diagnostics-refresh-prefetch-stale" {
                    diagnostic_generation += 1;
                    if diagnostic_generation == 2 {
                        std::thread::sleep(std::time::Duration::from_millis(1000));
                    }
                    let marker = match diagnostic_generation {
                        1 => "mock-diagnostic-before-stale-prefetch",
                        2 => "mock-diagnostic-from-stale-prefetch",
                        _ => "mock-diagnostic-after-stale-prefetch",
                    };
                    respond(
                        &mut writer,
                        id,
                        json!({
                            "kind": "full",
                            "items": [{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 1 }
                                },
                                "severity": 2,
                                "message": marker
                            }]
                        }),
                    );
                    if diagnostic_generation == 1 {
                        // Let the initial publish reach the editor before the
                        // refresh cycle emits its in-flight synchronization log.
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        request(&mut writer, json!(1000), "workspace/diagnostic/refresh");
                    }
                    continue;
                }
                if mode == "diagnostics-refresh-prefetch-unchanged" {
                    if message
                        .pointer("/params/previousResultId")
                        .and_then(Value::as_str)
                        == Some("refresh-prefetch-stable")
                    {
                        respond(
                            &mut writer,
                            id,
                            json!({ "kind": "unchanged", "resultId": "refresh-prefetch-stable" }),
                        );
                        // Barrier for the retention e2e: the bridge forwards
                        // downstream window/logMessage upstream, so the test
                        // can wait until an UNCHANGED report was actually
                        // answered (and thus resolved against the baseline)
                        // before asserting retention — the publish marker
                        // alone can come from the initial full answer.
                        unchanged_answered = true;
                        // type 2 (Warning): the bridge's workspace log
                        // threshold drops Info-level downstream logs by
                        // default, and the forward prefixes the server name —
                        // the test matches by substring for that reason.
                        notify(
                            &mut writer,
                            "window/logMessage",
                            json!({
                                "type": 2,
                                "message": "mock-unchanged-report-answered"
                            }),
                        );
                    } else {
                        // Baseline-less fulls are legitimate only BEFORE any
                        // unchanged report was answered (the didOpen pull and
                        // the prefetch may race before either stores the
                        // baseline). After one, the baseline demonstrably
                        // existed — a baseline-less request means a pull LOST
                        // it and is re-fetching, so answer with a
                        // distinguishable message: the retention assert must
                        // not pass off a repairing full as baseline reuse.
                        let full_message = if unchanged_answered {
                            "mock-diagnostic-unexpected-refetch"
                        } else {
                            "mock-diagnostic-refresh-unchanged"
                        };
                        respond(
                            &mut writer,
                            id,
                            json!({
                                "kind": "full",
                                "resultId": "refresh-prefetch-stable",
                                "items": [{
                                    "range": {
                                        "start": { "line": 0, "character": 0 },
                                        "end": { "line": 0, "character": 1 }
                                    },
                                    "severity": 2,
                                    "message": full_message
                                }]
                            }),
                        );
                    }
                    continue;
                }
                if mode == "diagnostics-malformed" {
                    // Healthy handshake, successful response, but a present,
                    // non-null `result` that is not a valid diagnostic report
                    // (unknown report `kind`). Exercises the present-but-
                    // malformed-payload path (#488): CLI mode must count it as a
                    // request failure (exit 2), NOT read it as "no diagnostics".
                    respond(&mut writer, id, json!({ "kind": "borked" }));
                    continue;
                }
                // One deterministic diagnostic echoing the requested URI —
                // but only for documents this server actually received via
                // didOpen, so the test also proves the host document was
                // synced before the pull.
                let diagnostic_message = if mode == "diagnostics-save" {
                    format!("mock-diagnostic-save:{diagnostic_generation}")
                } else if mode == "diagnostics-refresh-burst" {
                    format!("mock-diagnostic-generation:{diagnostic_generation}")
                } else if matches!(
                    mode.as_str(),
                    "diagnostics-refresh-prefetch"
                        | "diagnostics-refresh-prefetch-mixed"
                        | "diagnostics-refresh-prefetch-disabled"
                ) {
                    format!("mock-diagnostic-refresh-prefetched:{diagnostic_generation}")
                } else if mode == "diagnostics-held-text" {
                    message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(|uri| documents.get(uri))
                        .cloned()
                        .unwrap_or_default()
                } else {
                    message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .map(|uri| format!("mock-diagnostic:{uri}"))
                        .unwrap_or_default()
                };
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|_| {
                        json!({
                            "kind": "full",
                            "items": [{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 1 }
                                },
                                "severity": 2,
                                "message": diagnostic_message
                            }]
                        })
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
                if mode == "diagnostics-refresh-burst" && diagnostic_generation == 1 {
                    for id in 1001..1010 {
                        diagnostic_generation += 1;
                        request(&mut writer, json!(id), "workspace/diagnostic/refresh");
                    }
                    // Work-done progress shares the loss-intolerant upstream
                    // FIFO with refreshes but cannot schedule a diagnostic
                    // refresh itself. Its editor-facing create request is an
                    // observable, refresh-neutral admission barrier.
                    let token = json!("diagnostic-refresh-burst-admitted");
                    request_with_params(
                        &mut writer,
                        json!(2000),
                        "window/workDoneProgress/create",
                        json!({ "token": token }),
                    );
                    notify(
                        &mut writer,
                        "$/progress",
                        json!({
                            "token": token,
                            "value": { "kind": "begin", "title": "refresh burst barrier" }
                        }),
                    );
                    notify(
                        &mut writer,
                        "$/progress",
                        json!({ "token": token, "value": { "kind": "end" } }),
                    );
                }
            }
            "codeLens/resolve" => {
                if mode == "code-lens-slow-resolve" {
                    record_mock_event(&mode, "request", &message);
                    // Keep the request in flight while continuing the read
                    // loop so a queued $/cancelRequest is observed before any
                    // resolve response exists.
                    continue;
                }
                // Materialize the command, echoing the lens's own data back so
                // the test can prove the downstream data round-tripped through
                // the bridge envelope.
                let data = message
                    .pointer("/params/data")
                    .cloned()
                    .unwrap_or(Value::Null);
                let range = message
                    .pointer("/params/range")
                    .cloned()
                    .unwrap_or(Value::Null);
                let result = json!({
                    "range": range,
                    "command": {
                        "title": format!(
                            "{} resolved:{}",
                            if mode == "code-lens-replacement" { "replacement" } else { "mock" },
                            data["mock"].as_str().unwrap_or("?")
                        ),
                        "command": "mock.codelens",
                        "arguments": [documents.values().next()]
                    },
                    "data": data
                });
                if mode == "code-lens-reopen-delayed-resolve" || mode == "code-lens-delayed-resolve"
                {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "code-lens-resolve-started" }),
                    );
                    pending_resolve = Some((id, result));
                    continue;
                }
                respond(&mut writer, id, result);
            }
            "textDocument/documentLink" => {
                if matches!(
                    mode.as_str(),
                    "document-link-slow-host" | "document-link-slow-virt"
                ) {
                    record_mock_event(&mode, "request", &message);
                    std::thread::sleep(std::time::Duration::from_secs(3));
                }
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|uri| {
                        let mut link = json!({
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 1 }
                            },
                        });
                        if matches!(
                            mode.as_str(),
                            "document-link-resolve"
                                | "document-link-resolve-replacement"
                                | "document-link-slow-resolve"
                                | "document-link-reopen-delayed-resolve"
                                | "document-link-delayed-resolve"
                        ) {
                            link["data"] = json!({ "mock": "link-1", "uri": uri });
                        } else if mode == "document-link-no-resolve-reserved-data" {
                            link["data"] = json!({ "kakehashi": { "origin": "forged" } });
                        } else if mode == "document-link-no-resolve-plain-data" {
                            link["data"] = json!({ "mock": "link-1", "uri": uri });
                        } else {
                            link["tooltip"] = json!(format!("mock-link:{uri}"));
                            link["target"] = json!(uri);
                        }
                        json!([link])
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            "textDocument/documentColor" => {
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|_| {
                        json!([{
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 4 }
                            },
                            "color": {
                                "red": 1.0,
                                "green": 0.0,
                                "blue": 0.0,
                                "alpha": 1.0
                            }
                        }])
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            "textDocument/colorPresentation" => {
                if mode == "document-color-slow-presentation" {
                    record_mock_event(&mode, "request", &message);
                    std::thread::sleep(std::time::Duration::from_secs(3));
                }
                // With `MOCK_COLOR_AFTER_RELEASE` set, answered only once
                // the file `MOCK_RELEASE_FILE` names exists (or a minute
                // later): a barrier a test lifts after editing the host.
                wait_for_release("MOCK_COLOR_AFTER_RELEASE");
                let range = message.pointer("/params/range").cloned();
                let result = if mode == "document-color-empty-presentation" {
                    json!([])
                } else {
                    let (label, new_text) = if mode == "document-color-virt" {
                        ("virt-color", "#00ff00")
                    } else {
                        ("host-color", "#ff0000")
                    };
                    message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .filter(|uri| documents.contains_key(*uri))
                        .and(range)
                        .map(|range| {
                            let mut presentations = json!([{
                                "label": label,
                                "textEdit": { "range": range, "newText": new_text }
                            }]);
                            // One the server places itself: (0, 6)-(0, 7).
                            if mode == "echo-document" {
                                presentations.as_array_mut().unwrap().push(json!({
                                    "label": "echo-fixed",
                                    "textEdit": {
                                        "range": {
                                            "start": { "line": 0, "character": 6 },
                                            "end": { "line": 0, "character": 7 }
                                        },
                                        "newText": "#00ff00"
                                    }
                                }));
                            }
                            presentations
                        })
                        .unwrap_or(Value::Null)
                };
                respond(&mut writer, id, result);
            }
            "documentLink/resolve" => {
                if mode == "document-link-slow-resolve" {
                    record_mock_event(&mode, "request", &message);
                    // Give the bridge writer time to record sent-state, then
                    // send an editor-visible barrier. The cancellation E2E
                    // waits for this notification before cancelling, avoiding
                    // a filesystem-observation race with writer bookkeeping.
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 2, "message": "document-link-resolve-started" }),
                    );
                    continue;
                }
                let mut data = message
                    .pointer("/params/data")
                    .cloned()
                    .unwrap_or(Value::Null);
                let range = message
                    .pointer("/params/range")
                    .cloned()
                    .unwrap_or(Value::Null);
                data["receivedRange"] = range.clone();
                data["documentText"] = data["uri"]
                    .as_str()
                    .and_then(|uri| documents.get(uri))
                    .map_or(Value::Null, |text| json!(text));
                let result = json!({
                    "range": range,
                    "target": data["uri"],
                    "tooltip": format!(
                        "{} resolved:{}",
                        if mode == "document-link-resolve-replacement" {
                            "replacement"
                        } else {
                            "mock"
                        },
                        data["mock"].as_str().unwrap_or("?")
                    ),
                    "data": data
                });
                if mode == "document-link-reopen-delayed-resolve"
                    || mode == "document-link-delayed-resolve"
                {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "document-link-resolve-started" }),
                    );
                    pending_resolve = Some((id, result));
                } else {
                    respond(&mut writer, id, result);
                }
            }
            "textDocument/inlayHint" => {
                // `inlay-hint-reopen-delayed-resolve`: the parked resolve is
                // answered on the next `textDocument/inlayHint`. The test
                // sends that only after closing and reopening the host, so
                // the reply lands after the reopen was processed upstream.
                // `inlay-hint-progress`: a request carrying a work-done token
                // either reports progress on it (Begin, then Report, never an
                // End of its own) and answers, or, for a document containing
                // `slow`, is parked unanswered until the next request WITHOUT
                // a token releases it. Token-carrying requests never release
                // it: they are the parked request's own siblings, which can
                // arrive in either order.
                let progress_token = message.pointer("/params/workDoneToken").cloned();
                let releases = match mode.as_str() {
                    "inlay-hint-reopen-delayed-resolve" => true,
                    "inlay-hint-progress" => progress_token.is_none(),
                    _ => false,
                };
                if releases && let Some((pending_id, pending_result)) = pending_inlay_resolve.take()
                {
                    respond(&mut writer, pending_id, pending_result);
                }
                let parks = mode == "inlay-hint-progress"
                    && progress_token.is_some()
                    && message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(|uri| documents.get(uri))
                        .is_some_and(|text| text.contains("slow"));
                if mode == "inlay-hint-progress"
                    && !parks
                    && let Some(token) = &progress_token
                {
                    notify(
                        &mut writer,
                        "$/progress",
                        json!({
                            "token": token,
                            "value": { "kind": "begin", "title": "mock inlay hints" }
                        }),
                    );
                    notify(
                        &mut writer,
                        "$/progress",
                        json!({
                            "token": token,
                            "value": { "kind": "report", "message": "fast region working" }
                        }),
                    );
                }
                // With `MOCK_INLAY_AFTER_RELEASE` set, once the file
                // `MOCK_RELEASE_FILE` names exists (or a minute later).
                wait_for_release("MOCK_INLAY_AFTER_RELEASE");
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|uri| {
                        let data = if mode == "inlay-hint-no-resolve-reserved-data" {
                            json!({ "kakehashi": { "origin": "downstream" } })
                        } else {
                            json!({
                                "mock": "hint-1",
                                "uri": uri,
                                "receivedRange": message.pointer("/params/range"),
                                "receivedWorkDoneToken": message.pointer("/params/workDoneToken")
                            })
                        };
                        json!([{
                            "position": { "line": 0, "character": 1 },
                            "label": [{
                                "value": ": number",
                                "location": {
                                    "uri": uri,
                                    "range": {
                                        "start": { "line": 0, "character": 0 },
                                        "end": { "line": 0, "character": 1 }
                                    }
                                },
                                "command": { "title": "Hint", "command": "mock.hint" }
                            }],
                            "textEdits": [{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 0 }
                                },
                                // `inlay-hint-echo-resolve`: accepting the
                                // hint adds a whole line, so a test can see
                                // where a line-prefixed region puts it.
                                "newText": if mode == "inlay-hint-echo-resolve" {
                                    "-- hint\n"
                                } else {
                                    "existing "
                                }
                            }],
                            "data": data
                        }])
                    })
                    .unwrap_or(Value::Null);
                if parks {
                    let held = id.as_ref().map(ToString::to_string).unwrap_or_default();
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": format!("inlay-hint-parked:{held}") }),
                    );
                    pending_inlay_resolve = Some((id, result));
                } else {
                    respond(&mut writer, id, result);
                }
            }
            "textDocument/prepareCallHierarchy" => {
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|uri| {
                        let position = message.pointer("/params/position").map(|position| {
                            format!("{}:{}", position["line"], position["character"])
                        });
                        json!([{
                            "name": "mock-call",
                            "detail": position,
                            "kind": 12,
                            "uri": uri,
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 5 }
                            },
                            "selectionRange": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 4 }
                            },
                            "data": { "mock": "call-item" }
                        }])
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            "textDocument/prepareTypeHierarchy" => {
                let position = message
                    .pointer("/params/position")
                    .map(|position| format!("{}:{}", position["line"], position["character"]));
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|uri| {
                        json!([{
                            "name": "MockChild",
                            "detail": position,
                            "kind": 5,
                            "tags": [1],
                            "uri": uri,
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 9 }
                            },
                            "selectionRange": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 9 }
                            },
                            "data": { "mock": "type-item" }
                        }])
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            "typeHierarchy/supertypes" => {
                if mode == "type-hierarchy-marker-supertypes" {
                    record_mock_event(&mode, "request", &message);
                }
                if mode == "type-hierarchy-slow-supertypes" {
                    record_mock_event(&mode, "request", &message);
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "type-hierarchy-supertypes-started" }),
                    );
                    continue;
                }
                let item = &message["params"]["item"];
                let result = item["uri"]
                    .as_str()
                    .filter(|uri| documents.contains_key(*uri))
                    .filter(|_| {
                        matches!(
                            item.pointer("/data/mock").and_then(Value::as_str),
                            Some("type-item" | "parent-item")
                        ) && item["tags"] == json!([1])
                    })
                    .map(|uri| {
                        let (name, end, data) = if item["data"] == json!({ "mock": "parent-item" })
                        {
                            ("MockGrandparent", 15, "grandparent-item")
                        } else {
                            ("MockParent", 10, "parent-item")
                        };
                        json!([{
                            "name": name,
                            "kind": 5,
                            "tags": [1],
                            "uri": uri,
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": end }
                            },
                            "selectionRange": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": end }
                            },
                            "data": { "mock": data }
                        }])
                    })
                    .unwrap_or(Value::Null);
                if mode == "type-hierarchy-delayed-supertypes" {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "type-hierarchy-supertypes-started" }),
                    );
                    pending_type_hierarchy_supertypes = Some((id, result));
                } else {
                    respond(&mut writer, id, result);
                }
            }
            "typeHierarchy/subtypes" => {
                if mode == "type-hierarchy-marker-subtypes" {
                    record_mock_event(&mode, "request", &message);
                }
                if mode == "type-hierarchy-slow-subtypes" {
                    record_mock_event(&mode, "request", &message);
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "type-hierarchy-subtypes-started" }),
                    );
                    continue;
                }
                let item = &message["params"]["item"];
                let result = item["uri"]
                    .as_str()
                    .filter(|uri| documents.contains_key(*uri))
                    .filter(|_| item["tags"] == json!([1]))
                    .and_then(|uri| {
                        let (name, end, data) =
                            match item.pointer("/data/mock").and_then(Value::as_str) {
                                Some("parent-item") => ("MockChild", 9, "type-item"),
                                Some("type-item") => ("MockLeaf", 8, "leaf-item"),
                                _ => return None,
                            };
                        Some(json!([{
                            "name": name,
                            "kind": 5,
                            "tags": [1],
                            "uri": uri,
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": end }
                            },
                            "selectionRange": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": end }
                            },
                            "data": { "mock": data }
                        }]))
                    })
                    .unwrap_or(Value::Null);
                if mode == "type-hierarchy-delayed-subtypes" {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "type-hierarchy-subtypes-started" }),
                    );
                    pending_type_hierarchy_subtypes = Some((id, result));
                } else {
                    respond(&mut writer, id, result);
                }
            }
            "callHierarchy/incomingCalls" => {
                if mode == "call-hierarchy-marker-incoming" {
                    record_mock_event(&mode, "request", &message);
                }
                if mode == "call-hierarchy-slow-incoming" {
                    record_mock_event(&mode, "request", &message);
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "call-hierarchy-incoming-started" }),
                    );
                    continue;
                }
                let item = message.pointer("/params/item").cloned();
                let result = item
                    .as_ref()
                    .and_then(|item| item.get("uri").and_then(Value::as_str))
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|uri| {
                        let observation = json!({
                            "receivedUri": uri,
                            "receivedRange": item.as_ref().and_then(|item| item.get("range")),
                            "receivedSelectionRange": item
                                .as_ref()
                                .and_then(|item| item.get("selectionRange")),
                            "receivedData": item.as_ref().and_then(|item| item.get("data")),
                        });
                        json!([{
                            "from": {
                                "name": "mock-caller",
                                "detail": observation.to_string(),
                                "kind": 12,
                                "uri": uri,
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 5 }
                                },
                                "selectionRange": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 4 }
                                },
                                "data": { "mock": "incoming-caller" }
                            },
                            "fromRanges": [{
                                "start": { "line": 0, "character": 1 },
                                "end": { "line": 0, "character": 2 }
                            }]
                        }])
                    })
                    .unwrap_or(Value::Null);
                if mode == "call-hierarchy-delayed-incoming" {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "call-hierarchy-incoming-started" }),
                    );
                    pending_call_hierarchy_incoming = Some((id, result));
                } else {
                    respond(&mut writer, id, result);
                }
            }
            "callHierarchy/outgoingCalls" => {
                if mode == "call-hierarchy-slow-outgoing" {
                    record_mock_event(&mode, "request", &message);
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "call-hierarchy-outgoing-started" }),
                    );
                    continue;
                }
                let item = message.pointer("/params/item").cloned();
                let result = item
                    .as_ref()
                    .and_then(|item| item.get("uri").and_then(Value::as_str))
                    .filter(|uri| documents.contains_key(*uri))
                    .map(|uri| {
                        let observation = json!({
                            "receivedUri": uri,
                            "receivedRange": item.as_ref().and_then(|item| item.get("range")),
                            "receivedSelectionRange": item
                                .as_ref()
                                .and_then(|item| item.get("selectionRange")),
                            "receivedData": item.as_ref().and_then(|item| item.get("data")),
                        });
                        json!([
                            {
                                "to": {
                                    "name": "mock-callee",
                                    "detail": observation.to_string(),
                                    "kind": 12,
                                    "uri": uri,
                                    "range": {
                                        "start": { "line": 0, "character": 0 },
                                        "end": { "line": 0, "character": 5 }
                                    },
                                    "selectionRange": {
                                        "start": { "line": 0, "character": 0 },
                                        "end": { "line": 0, "character": 4 }
                                    },
                                    "data": { "mock": "outgoing-callee" }
                                },
                                "fromRanges": [{
                                    "start": { "line": 0, "character": 1 },
                                    "end": { "line": 0, "character": 2 }
                                }]
                            },
                            {
                                "to": {
                                    "name": "external-callee",
                                    "kind": 12,
                                    "uri": "file:///external.lua",
                                    "range": {
                                        "start": { "line": 8, "character": 0 },
                                        "end": { "line": 8, "character": 5 }
                                    },
                                    "selectionRange": {
                                        "start": { "line": 8, "character": 0 },
                                        "end": { "line": 8, "character": 4 }
                                    },
                                    "data": { "mock": "external-callee" }
                                },
                                "fromRanges": [{
                                    "start": { "line": 0, "character": 2 },
                                    "end": { "line": 0, "character": 3 }
                                }]
                            }
                        ])
                    })
                    .unwrap_or(Value::Null);
                if mode == "call-hierarchy-delayed-outgoing" {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "call-hierarchy-outgoing-started" }),
                    );
                    pending_call_hierarchy_outgoing = Some((id, result));
                } else {
                    respond(&mut writer, id, result);
                }
            }
            "inlayHint/resolve" => {
                if mode == "inlay-hint-echo-resolve" {
                    // Resolve by filling fields into the hint as it was sent,
                    // as many servers do: another accept edit and a tooltip
                    // that quotes the edits received, so a test can see what
                    // the bridge sent back. A hint that already has a tooltip
                    // is answered without its edits, as by a server that
                    // leaves out what it did not change.
                    let mut hint = message["params"].clone();
                    let received: String = hint["textEdits"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|edit| edit["newText"].as_str())
                        .collect();
                    if hint.get("tooltip").is_some() {
                        hint["textEdits"] = Value::Null;
                    } else if let Some(edits) = hint["textEdits"].as_array_mut() {
                        edits.push(json!({
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 0 }
                            },
                            "newText": "-- resolved\n"
                        }));
                    }
                    hint["tooltip"] = json!(received);
                    respond(&mut writer, id, hint);
                    continue;
                }
                if mode == "inlay-hint-marker-resolve" {
                    record_mock_event(&mode, "request", &message);
                }
                if mode == "inlay-hint-slow-resolve" {
                    record_mock_event(&mode, "request", &message);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 2, "message": "inlay-hint-resolve-started" }),
                    );
                    continue;
                }
                let data = message
                    .pointer("/params/data")
                    .cloned()
                    .unwrap_or(Value::Null);
                let observation = json!({
                    "receivedPosition": message.pointer("/params/position"),
                    "receivedTextEdit": message.pointer("/params/textEdits/0/range"),
                    "receivedLocation": message.pointer("/params/label/0/location"),
                    "receivedCommand": message.pointer("/params/label/0/command/command"),
                });
                let result = json!({
                    "position": { "line": 9, "character": 9 },
                    "label": [{
                        "value": ": number",
                        "tooltip": observation.to_string(),
                        "location": {
                            "uri": data["uri"],
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 1 }
                            }
                        },
                        "command": { "title": "Resolved hint", "command": "mock.resolved" }
                    }],
                    "tooltip": format!(
                        "{} resolved:{}",
                        if mode == "inlay-hint-resolve-replacement" {
                            "replacement"
                        } else {
                            "mock"
                        },
                        data["mock"].as_str().unwrap_or("?")
                    ),
                    "textEdits": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            // `inlay-hint-escaping-resolve`: the lazily
                            // materialized edit runs past the end of any
                            // one-line region, so the bridge must drop it.
                            "end": { "line": if mode == "inlay-hint-escaping-resolve" { 5 } else { 0 }, "character": 0 }
                        },
                        "newText": "resolved "
                    }],
                    "data": { "resolver": "must-not-replace-original-data" }
                });
                if mode == "inlay-hint-delayed-resolve"
                    || mode == "inlay-hint-reopen-delayed-resolve"
                {
                    notify(
                        &mut writer,
                        "window/logMessage",
                        json!({ "type": 3, "message": "inlay-hint-resolve-started" }),
                    );
                    pending_inlay_resolve = Some((id, result));
                } else {
                    respond(&mut writer, id, result);
                }
            }
            "textDocument/formatting"
            | "textDocument/rangeFormatting"
            | "textDocument/onTypeFormatting"
                if mode == "slow-empty" =>
            {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                respond(&mut writer, id, json!([]));
            }
            "textDocument/formatting"
            | "textDocument/rangeFormatting"
            | "textDocument/onTypeFormatting"
                if mode == "empty-on-release" =>
            {
                let release = std::env::var("MOCK_RELEASE_FILE").expect("MOCK_RELEASE_FILE");
                // Bounded: a test failing before it releases must not leave
                // this server spinning forever.
                let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
                while !std::path::Path::new(&release).exists() && std::time::Instant::now() < until
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                respond(&mut writer, id, json!([]));
            }
            "textDocument/onTypeFormatting" => {
                // Answer with the whole-document transformation REGARDLESS of
                // the typed character: the bridge is supposed to filter
                // undeclared triggers before the request ever reaches this
                // server, so a null upstream result for an undeclared char
                // proves bridge-side filtering, not mock refusal.
                let options = message.pointer("/params/options").cloned();
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .and_then(|uri| documents.get(uri))
                    .map(|text| {
                        // In `echo-document` mode, a text holding `OVERLAP`
                        // is answered with two overlapping edits, as
                        // formatting is: an answer no document takes.
                        if mode == "echo-document" && text.contains("OVERLAP") {
                            json!([
                                { "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 2 } }, "newText": "a" },
                                { "range": { "start": { "line": 0, "character": 1 }, "end": { "line": 0, "character": 3 } }, "newText": "b" }
                            ])
                        } else {
                            whole_document_edit(text, &mode, options.as_ref())
                        }
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            "textDocument/formatting" | "textDocument/rangeFormatting" => {
                if mode == "fail-request" {
                    // Healthy handshake, broken request: exercises the
                    // request-time failure path (vs. a server that never
                    // starts), which clients must not read as "no edits".
                    respond_error(&mut writer, id, -32603, "mock formatter request failure");
                    continue;
                }
                if mode == "malformed" {
                    // JSON-RPC success whose result is not TextEdit[]: a
                    // protocol-invalid formatter that must count as a request
                    // failure, not as "no edits".
                    respond(&mut writer, id, json!("not-a-textedit-array"));
                    continue;
                }
                if mode == "fill-blank" {
                    let blank_line = message
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .and_then(|uri| documents.get(uri))
                        .and_then(|text| text.lines().position(str::is_empty));
                    let edits = blank_line.map_or_else(
                        || json!([]),
                        |line| {
                            let at = json!({ "line": line, "character": 0 });
                            json!([{ "range": { "start": at, "end": at }, "newText": "    pass" }])
                        },
                    );
                    respond(&mut writer, id, edits);
                    continue;
                }
                let options = message.pointer("/params/options").cloned();
                let result = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .and_then(|uri| documents.get(uri))
                    .map(|text| {
                        // Two edits overlapping: an answer no document takes.
                        if text.contains("OVERLAP") {
                            json!([
                                { "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 2 } }, "newText": "a" },
                                { "range": { "start": { "line": 0, "character": 1 }, "end": { "line": 0, "character": 3 } }, "newText": "b" }
                            ])
                        } else {
                            whole_document_edit(text, &mode, options.as_ref())
                        }
                    })
                    .unwrap_or(Value::Null);
                respond(&mut writer, id, result);
            }
            // Echoes what arrived so a proxying test can prove the method
            // and params reached this server unchanged, including whether
            // `params` was present at all.
            "custom/echo" => respond(
                &mut writer,
                id,
                json!({
                    "method": method,
                    "hasParams": message.get("params").is_some(),
                    "params": message.get("params"),
                }),
            ),
            "textDocument/linkedEditingRange" if mode == "echo-document" => {
                // Every occurrence, as a word, of the word at the position,
                // in this server's own text and coordinates; with
                // `MOCK_LINKED_AFTER_RELEASE` set, once the file
                // `MOCK_RELEASE_FILE` names exists (or a minute later).
                wait_for_release("MOCK_LINKED_AFTER_RELEASE");
                let uri = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let line = message
                    .pointer("/params/position/line")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let character = message
                    .pointer("/params/position/character")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let text = documents.get(uri).cloned().unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                let is_word = |c: char| c.is_alphanumeric() || c == '_';
                let word = lines.get(line).and_then(|text| {
                    let chars: Vec<char> = text.chars().collect();
                    let start = (0..character.min(chars.len()))
                        .rev()
                        .take_while(|&at| is_word(chars[at]))
                        .last()
                        .unwrap_or(character);
                    let end = (character..chars.len())
                        .take_while(|&at| is_word(chars[at]))
                        .last()
                        .map_or(character, |at| at + 1);
                    (start < end).then(|| chars[start..end].iter().collect::<String>())
                });
                let result = word.map_or(Value::Null, |word| {
                    let mut ranges = Vec::new();
                    for (index, text) in lines.iter().enumerate() {
                        let chars: Vec<char> = text.chars().collect();
                        let width = word.chars().count();
                        for at in 0..chars.len() {
                            if chars[at..].iter().take(width).collect::<String>() == word
                                && (at == 0 || !is_word(chars[at - 1]))
                                && chars.get(at + width).is_none_or(|&next| !is_word(next))
                            {
                                ranges.push(json!({
                                    "start": { "line": index, "character": at },
                                    "end": { "line": index, "character": at + width }
                                }));
                            }
                        }
                    }
                    json!({ "ranges": ranges })
                });
                respond(&mut writer, id, result);
            }
            "textDocument/prepareRename" if mode == "echo-document" => {
                // The word at the position, in this server's own text and
                // coordinates; with `MOCK_RENAME_AFTER_RELEASE` set, once the
                // file `MOCK_RELEASE_FILE` names exists (or a minute later).
                wait_for_release("MOCK_RENAME_AFTER_RELEASE");
                let uri = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let line = message
                    .pointer("/params/position/line")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let character = message
                    .pointer("/params/position/character")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let text = documents.get(uri).cloned().unwrap_or_default();
                let chars: Vec<char> = text.lines().nth(line).unwrap_or_default().chars().collect();
                let is_word = |c: char| c.is_alphanumeric() || c == '_';
                let start = (0..character.min(chars.len()))
                    .rev()
                    .take_while(|&at| is_word(chars[at]))
                    .last()
                    .unwrap_or(character);
                let end = (character..chars.len())
                    .take_while(|&at| is_word(chars[at]))
                    .last()
                    .map_or(character, |at| at + 1);
                let result = if start < end {
                    json!({
                        "start": { "line": line, "character": start },
                        "end": { "line": line, "character": end }
                    })
                } else {
                    Value::Null
                };
                respond(&mut writer, id, result);
            }
            "textDocument/rename" if mode == "echo-document" => {
                // With `MOCK_RENAME_AFTER_RELEASE` set, answered only once
                // the file `MOCK_RELEASE_FILE` names exists (or a minute
                // later): a barrier a test lifts after editing the host.
                wait_for_release("MOCK_RENAME_AFTER_RELEASE");
                // Renames the document's first line.
                let uri = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                // A document holding `REFUSE` gets an edit past its end,
                // which a prepared map refuses.
                if documents
                    .get(&uri)
                    .is_some_and(|text| text.contains("REFUSE"))
                {
                    respond(
                        &mut writer,
                        id,
                        json!({ "changes": { uri: [{
                            "range": {
                                "start": { "line": 99, "character": 0 },
                                "end": { "line": 99, "character": 0 }
                            },
                            "newText": "x"
                        }] } }),
                    );
                    continue;
                }
                let width = documents
                    .get(&uri)
                    .and_then(|text| text.lines().next())
                    .map_or(0, |line| line.encode_utf16().count());
                respond(
                    &mut writer,
                    id,
                    json!({ "changes": { uri: [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": width }
                        },
                        "newText": "renamed"
                    }] } }),
                );
            }
            "kakehashi/virtualDocument/prepare" if mode == "failing-prepare-peer" => {
                respond_error(&mut writer, id, -32603, "refusing to prepare");
            }
            "kakehashi/virtualDocument/prepare" if mode == "prepare-peer" => {
                let segments = message
                    .pointer("/params/segments")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let content = |segment: &Value| {
                    segment
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                if segments
                    .iter()
                    .any(|segment| content(segment).contains("FAIL"))
                {
                    respond_error(&mut writer, id, -32603, "refusing to prepare");
                    continue;
                }
                if segments
                    .iter()
                    .any(|segment| content(segment).contains("SLOW"))
                {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
                let placeholder =
                    std::env::var("MOCK_PREPARE_PLACEHOLDER").unwrap_or_else(|_| "--".to_string());
                respond(&mut writer, id, prepare_segments(&segments, &placeholder));
            }
            _ => {
                // Unknown REQUESTS get a null result so the client never
                // hangs; notifications are ignored.
                if id.is_some() {
                    respond(&mut writer, id, Value::Null);
                }
            }
        }
    }
}

/// `cross-region` mode: answer the goto family and references from every
/// opened document. The goto family finds `function <word>`; references find every
/// whole-word occurrence. The word `far` instead answers line 99 of every
/// OTHER document — past the end of any region — so a test can prove an
/// out-of-region target is dropped rather than mapped onto host text; `mixed`
/// answers that line plus the start of each other document, so the test can
/// also prove only the out-of-region target goes.
fn cross_region_locations(
    documents: &HashMap<String, String>,
    method: &str,
    message: &Value,
) -> Value {
    let Some(uri) = message
        .pointer("/params/textDocument/uri")
        .and_then(Value::as_str)
    else {
        return Value::Null;
    };
    let line = message
        .pointer("/params/position/line")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let character = message
        .pointer("/params/position/character")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let Some(word) = documents
        .get(uri)
        .and_then(|text| text.lines().nth(line))
        .map(|text| {
            let chars: Vec<char> = text.chars().collect();
            let mut start = character.min(chars.len());
            while start > 0 && is_word(chars[start - 1]) {
                start -= 1;
            }
            let mut end = character.min(chars.len());
            while end < chars.len() && is_word(chars[end]) {
                end += 1;
            }
            chars[start..end].iter().collect::<String>()
        })
        .filter(|word| !word.is_empty())
    else {
        return Value::Null;
    };
    let location = |uri: &str, line: usize, start: usize| {
        json!({
            "uri": uri,
            "range": {
                "start": { "line": line, "character": start },
                "end": { "line": line, "character": start + word.len() }
            }
        })
    };
    if word == "far" {
        let far: Vec<Value> = documents
            .keys()
            .filter(|other| other.as_str() != uri)
            .map(|other| location(other, 99, 0))
            .collect();
        return json!(far);
    }
    if word == "mixed" {
        let mixed: Vec<Value> = documents
            .keys()
            .filter(|other| other.as_str() != uri)
            .flat_map(|other| [location(other, 99, 0), location(other, 0, 0)])
            .collect();
        return json!(mixed);
    }
    let mut locations = Vec::new();
    for (doc_uri, text) in documents {
        for (line_no, line_text) in text.lines().enumerate() {
            let mut from = 0;
            while let Some(found) = line_text[from..].find(word.as_str()) {
                let start = from + found;
                let end = start + word.len();
                from = end;
                let bounded = !line_text[..start].ends_with(is_word)
                    && !line_text[end..].starts_with(is_word);
                if !bounded {
                    continue;
                }
                let is_definition = line_text[..start].trim_end().ends_with("function");
                if method == "textDocument/references" || is_definition {
                    locations.push(location(doc_uri, line_no, start));
                }
            }
        }
    }
    json!(locations)
}

/// Apply the mode's transformation and wrap it in a single whole-document
/// `TextEdit[]`. The end position stays within the document's real line
/// count (the bridge drops edits past the virtual EOF).
/// With `flag` set, block until the file `MOCK_RELEASE_FILE` names exists,
/// or a minute has passed: a barrier a test lifts after editing the host.
fn wait_for_release(flag: &str) {
    if std::env::var_os(flag).is_some()
        && let Ok(release) = std::env::var("MOCK_RELEASE_FILE")
    {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !std::path::Path::new(&release).exists() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

fn whole_document_edit(text: &str, mode: &str, options: Option<&Value>) -> Value {
    let new_text = match mode {
        "append" => {
            // Keep the trailing newline shape so the host document's closing
            // fence stays on its own line when the edit is applied.
            match text.strip_suffix('\n') {
                Some(stripped) => format!("{stripped}\n-- mock-marker\n"),
                None => format!("{text}\n-- mock-marker"),
            }
        }
        "options-echo" => {
            let tab_size = options
                .and_then(|o| o.get("tabSize"))
                .map(Value::to_string)
                .unwrap_or_else(|| "missing".to_string());
            let insert_spaces = options
                .and_then(|o| o.get("insertSpaces"))
                .map(Value::to_string)
                .unwrap_or_else(|| "missing".to_string());
            format!("-- tabSize={tab_size} insertSpaces={insert_spaces}\n")
        }
        // Uppercased, each `; ` breaking the line (statements one per line).
        "echo-document" => text.to_uppercase().replace("; ", "\n"),
        // "upper" and "range-upper"
        _ => text.to_uppercase(),
    };

    let end_line = text.matches('\n').count();
    let last_line_start = text.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let end_character = text[last_line_start..].encode_utf16().count();

    json!([{
        "range": {
            "start": { "line": 0, "character": 0 },
            "end": { "line": end_line, "character": end_character }
        },
        "newText": new_text
    }])
}

/// Read one Content-Length-framed JSON-RPC message; `None` on EOF or framing
/// errors (the main loop then exits).
fn read_message<R: BufRead>(reader: &mut R) -> Option<Value> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length:") {
            content_length = value.trim().parse().ok();
        }
    }
    let mut body = vec![0u8; content_length?];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// Block until the response to this server's own request `expected_id`
/// arrives, skipping notifications and answering any interleaved client
/// request with `null` so the bridge never waits on us.
fn read_response<R: BufRead, W: Write>(reader: &mut R, writer: &mut W, expected_id: i64) -> Value {
    loop {
        let message = read_message(reader)
            .unwrap_or_else(|| panic!("stdin closed before the response to {expected_id}"));
        let is_request = message.get("method").is_some();
        match message.get("id") {
            Some(id) if !is_request && id.as_i64() == Some(expected_id) => return message,
            Some(id) if is_request => respond(writer, Some(id.clone()), Value::Null),
            _ => {}
        }
    }
}

/// Remember the version a `didOpen`/`didChange` carries.
fn track_version(message: &Value, versions: &mut HashMap<String, i64>) {
    if let (Some(uri), Some(version)) = (
        message
            .pointer("/params/textDocument/uri")
            .and_then(Value::as_str),
        message
            .pointer("/params/textDocument/version")
            .and_then(Value::as_i64),
    ) {
        versions.insert(uri.to_string(), version);
    }
}

/// The held document that contains the word `victim`.
fn victim_document(documents: &HashMap<String, String>) -> String {
    documents
        .iter()
        .find(|(_, text)| text.contains("victim"))
        .map(|(uri, _)| uri.clone())
        .expect("a held document contains `victim`")
}

/// `workspace/applyEdit` params that replace the word `victim` in `text`.
fn victim_edit(uri: &str, text: &str, version: i64, new_text: &str) -> Value {
    let (line, character) = text
        .lines()
        .enumerate()
        .find_map(|(line, text)| Some((line, text.find("victim")?)))
        .expect("the document keeps `victim`");
    json!({ "edit": { "documentChanges": [{
        "textDocument": { "uri": uri, "version": version },
        "edits": [{
            "range": {
                "start": { "line": line, "character": character },
                "end": { "line": line, "character": character + "victim".len() }
            },
            "newText": new_text
        }]
    }] } })
}

/// `edit-until-synced`'s `mock.edit`; see the module docs. Returns the
/// distinct reasons given for refused edits, in order of first appearance.
fn edit_until_synced<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    documents: &mut HashMap<String, String>,
    versions: &mut HashMap<String, i64>,
) -> Vec<String> {
    let uri = victim_document(documents);
    let first_version = versions[&uri];
    let mut refusals: Vec<String> = Vec::new();
    for request_id in 6000.. {
        let version = versions[&uri];
        let new_text = if version == first_version {
            "stale"
        } else {
            "fresh"
        };
        request_with_params(
            writer,
            json!(request_id),
            "workspace/applyEdit",
            victim_edit(&uri, &documents[&uri], version, new_text),
        );
        // Unlike `read_response`, keep the documents current: the didChange
        // this loop waits for arrives between the answers.
        let answer = loop {
            let message = read_message(reader).expect("stdin stays open during `mock.edit`");
            track_version(&message, versions);
            match message.get("method").and_then(Value::as_str) {
                Some("textDocument/didChange") => {
                    let changed = message["params"]["textDocument"]["uri"].as_str();
                    let text = message["params"]["contentChanges"][0]["text"].as_str();
                    if let (Some(changed), Some(text)) = (changed, text) {
                        documents.insert(changed.to_string(), text.to_string());
                    }
                }
                Some(_) if message.get("id").is_some() => {
                    respond(writer, message.get("id").cloned(), Value::Null);
                }
                Some(_) => {}
                None if message["id"] == json!(request_id) => break message,
                None => {}
            }
        };
        if answer["result"]["applied"] == json!(true) {
            if new_text == "fresh" {
                break;
            }
        } else if let Some(reason) = answer["result"]["failureReason"].as_str()
            && !refusals.iter().any(|seen| seen == reason)
        {
            refusals.push(reason.to_string());
        }
    }
    refusals
}

/// One diagnostic over the first line of `text`, carrying the whole text
/// (`echo-document-push`).
fn echo_document_diagnostics(uri: &str, text: &str) -> Value {
    let width = text
        .lines()
        .next()
        .map_or(0, |line| line.encode_utf16().count());
    json!({
        "uri": uri,
        "diagnostics": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": width }
            },
            "message": text,
            "source": "echo-document"
        }]
    })
}

/// The `prepare-peer` answer for `segments`: content dedented by its common
/// indentation and its edge blank lines deleted, every gap replaced by
/// `placeholder`.
fn prepare_segments(segments: &[Value], placeholder: &str) -> Value {
    let kind = |index: usize| segments[index].get("type").and_then(Value::as_str);
    let text = |index: usize| {
        segments[index]
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let lines = |index: usize| text(index).split('\n').collect::<Vec<_>>();
    // Whether the virtual document stands at a line start where each
    // segment ends, spelled from the segments as the protocol tells a peer
    // to: content as it is; a gap as its line breaks, with spaces for the
    // text before the first only where it continues a line of content — so
    // one without a line break that opens a line stands as nothing, and
    // the content after it starts that line.
    let mut line_start_after = Vec::with_capacity(segments.len());
    for index in 0..segments.len() {
        let opens_line = index == 0 || line_start_after[index - 1];
        line_start_after.push(if text(index).contains('\n') {
            kind(index) == Some("gap") || text(index).ends_with('\n')
        } else {
            opens_line && (kind(index) == Some("gap") || text(index).is_empty())
        });
    }
    // A segment's first line starts a line when the document starts there
    // or what stands before it ended one.
    let starts_line = |index: usize| index == 0 || line_start_after[index - 1];
    let blank = |line: &str| line.trim().is_empty();
    // Lines whose leading whitespace counts: every non-blank line that
    // starts a line.
    let line_starts = |index: usize| {
        lines(index)
            .into_iter()
            .enumerate()
            .filter(|(line, content)| (*line > 0 || starts_line(index)) && !blank(content))
            .map(|(line, content)| (line, content.len() - content.trim_start().len()))
            .collect::<Vec<_>>()
    };
    let indent = (0..segments.len())
        .filter(|&index| kind(index) == Some("content"))
        .flat_map(|index| line_starts(index).into_iter().map(|(_, indent)| indent))
        .min()
        .unwrap_or(0);
    let whole = |from: usize, to: usize| {
        json!({
            "range": {
                "start": { "line": from, "character": 0 },
                "end": { "line": to, "character": 0 }
            },
            "newText": ""
        })
    };
    // Whole blank lines at the document's edges: from the first segment's
    // start, and before the last segment's end. A segment of blank lines
    // only, beside a gap starting or ending a line, keeps them (they sit
    // beside that gap), unless it is the only segment.
    let edge_lines = |index: usize| {
        let lines = lines(index);
        let last = lines.len() - 1;
        let beside_gap = if index == 0 {
            text(index).ends_with('\n')
        } else {
            starts_line(index)
        };
        if segments.len() > 1 && beside_gap && lines.iter().all(|line| blank(line)) {
            return Vec::new();
        }
        let mut leading = 0;
        while index == 0 && leading < last && blank(lines[leading]) {
            leading += 1;
        }
        let mut trailing = last;
        while index == segments.len() - 1
            && blank(lines[last])
            && trailing > leading
            && blank(lines[trailing - 1])
        {
            trailing -= 1;
        }
        let mut changes = Vec::new();
        if leading > 0 {
            changes.push(whole(0, leading));
        }
        if trailing < last {
            changes.push(whole(trailing, last));
            if !lines[last].is_empty() {
                // The closing line's indentation goes with the closing lines.
                changes.push(json!({
                    "range": {
                        "start": { "line": last, "character": 0 },
                        "end": { "line": last, "character": lines[last].len() }
                    },
                    "newText": ""
                }));
            }
        }
        changes
    };
    json!({
        "segments": (0..segments.len()).map(|index| {
            if kind(index) == Some("gap") {
                return json!({ "type": "gap", "content": placeholder });
            }
            let mut changes = edge_lines(index);
            if indent > 0 {
                changes.extend(line_starts(index).into_iter().map(|(line, _)| json!({
                    "range": {
                        "start": { "line": line, "character": 0 },
                        "end": { "line": line, "character": indent }
                    },
                    "newText": ""
                })));
            }
            json!({ "type": "content", "changes": changes })
        }).collect::<Vec<_>>()
    })
}

/// Send a JSON-RPC notification (server-initiated, no `id`).
fn notify<W: Write>(writer: &mut W, method: &str, params: Value) {
    let body = json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string();
    let _ = write!(writer, "Content-Length: {}\r\n\r\n{body}", body.len());
    let _ = writer.flush();
}

/// Build `textDocument/publishDiagnostics` params for `uri` (`diagnostics-push`
/// mode, #427): one diagnostic on virtual line 0 when `present`, or an empty list
/// (clearing this source's contribution) otherwise. The bridge translates the
/// virtual range to host coordinates before publishing to the editor.
fn push_diagnostics(uri: &str, present: bool) -> Value {
    let diagnostics = if present {
        json!([{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 7 }
            },
            "severity": 1,
            "source": "mock-push",
            "message": format!("mock-push-diag:{uri}")
        }])
    } else {
        json!([])
    };
    json!({ "uri": uri, "diagnostics": diagnostics })
}

fn push_diagnostics_with_message(uri: &str, message: String) -> Value {
    json!({
        "uri": uri,
        "diagnostics": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 7 }
            },
            "severity": 1,
            "source": "mock-push",
            "message": message
        }]
    })
}

/// Send a server→client **request** (a message carrying both `id` and `method`,
/// no params) to the bridge — e.g. an unsolicited `workspace/diagnostic/refresh`.
fn request<W: Write>(writer: &mut W, id: Value, method: &str) {
    let body = json!({ "jsonrpc": "2.0", "id": id, "method": method }).to_string();
    let _ = write!(writer, "Content-Length: {}\r\n\r\n{body}", body.len());
    let _ = writer.flush();
}

/// Send a server→client **request** carrying `params` — e.g. a
/// `workspace/applyEdit` issued while handling an `executeCommand`.
fn request_with_params<W: Write>(writer: &mut W, id: Value, method: &str, params: Value) {
    let body =
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
    let _ = write!(writer, "Content-Length: {}\r\n\r\n{body}", body.len());
    let _ = writer.flush();
}

/// Append `method` (plus the document URI when there is one) to an ordered wire
/// log shared by EVERY incarnation of this mock, so a test can assert the order
/// in which a downstream received messages ACROSS a respawn
/// (execute-command-routing-token). `record_mock_event` cannot express order —
/// it writes one file per `{mode}.{event}` and overwrites. This appends, keyed
/// only by the env var, so the replacement process kakehashi spawns after a
/// crash keeps writing to the same log.
fn append_wire_log(method: &str, message: &Value) {
    let Ok(path) = std::env::var("MOCK_LSP_WIRE_LOG") else {
        return;
    };
    let uri = message
        .pointer("/params/textDocument/uri")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    // One write per line: `writeln!` on the bare file issues several, which
    // two servers sharing the log would interleave.
    let _ = file.write_all(format!("{method}\t{uri}\n").as_bytes());
}

/// Return once `path` exists, or after 30 s, so that a failed test leaves no
/// process behind.
fn wait_for_file(path: &Path) {
    for _ in 0..1500 {
        if path.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// True exactly once per test run, across process incarnations: the first
/// caller atomically creates a marker beside the wire log and gets `true`;
/// every later incarnation sees the marker and gets `false` — the replacement
/// must SURVIVE to receive the re-open and the command.
fn crash_once() -> bool {
    let Ok(path) = std::env::var("MOCK_LSP_WIRE_LOG") else {
        return false;
    };
    // `create_new` is the atomic test-and-set: it fails if the marker exists.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(format!("{path}.died"))
        .is_ok()
}

fn record_mock_event(mode: &str, event: &str, message: &Value) {
    let Ok(dir) = std::env::var("MOCK_LSP_CANCEL_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let payload = json!({
        "mode": mode,
        "event": event,
        "id": message.get("id").cloned().unwrap_or(Value::Null),
        "params": message.get("params").cloned().unwrap_or(Value::Null)
    });
    // Write-then-rename: a test polls for the file and parses it as soon as
    // it exists, and `fs::write` creates it before its content lands.
    let path = dir.join(format!("{mode}.{event}.json"));
    let staging = dir.join(format!("{mode}.{event}.json.tmp"));
    if std::fs::write(&staging, serde_json::to_vec(&payload).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&staging, &path);
    }
}

/// Send a JSON-RPC success response for `id` (no-op for notifications).
fn respond<W: Write>(writer: &mut W, id: Option<Value>, result: Value) {
    let Some(id) = id else {
        return;
    };
    let body = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
    let _ = write!(writer, "Content-Length: {}\r\n\r\n{body}", body.len());
    let _ = writer.flush();
}

/// Send a JSON-RPC error response (`fail-request` mode).
fn respond_error<W: Write>(writer: &mut W, id: Option<Value>, code: i64, message: &str) {
    let Some(id) = id else {
        return;
    };
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
    .to_string();
    let _ = write!(writer, "Content-Length: {}\r\n\r\n{body}", body.len());
    let _ = writer.flush();
}
