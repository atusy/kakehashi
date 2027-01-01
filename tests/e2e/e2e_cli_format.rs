//! E2E tests for the `kakehashi format` CLI subcommand.
//!
//! Spawns the real `kakehashi` binary with a workspace-local `kakehashi.toml`
//! that bridges lua injections to the `mock-lsp-formatter` test binary
//! (`upper` mode: uppercases the region), then asserts on exit codes and
//! on-disk effects for the plain, `--check`, `--fail-on-change`, stdin, and
//! gitignore-walk behaviors.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Shared persistent data dir with markdown/lua parsers preinstalled (same
/// one the LSP e2e suite uses; see `tests/e2e/helpers/lsp_client.rs`). Treated as
/// read-only after install so concurrent test processes can share it.
fn data_dir() -> &'static Path {
    kakehashi::install::test_support::installed_test_data_dir()
}

/// Workspace config bridging lua injections to the uppercasing mock server.
fn config_toml() -> String {
    format!(
        r#"autoInstall = false

[languageServers.mock-upper]
cmd = ['{}', 'upper']
languages = ["lua"]
"#,
        env!("CARGO_BIN_EXE_mock-lsp-formatter")
    )
}

const MARKDOWN: &str = "# Test\n\n```lua\nlocal x = 1\n```\n";

/// Create a workspace tempdir holding `kakehashi.toml` plus `files`.
fn workspace_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create workspace tempdir");
    std::fs::write(dir.path().join("kakehashi.toml"), config_toml()).expect("write config");
    for (name, content) in files {
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(path, content).expect("write workspace file");
    }
    dir
}

/// Run `kakehashi format <args>` with the workspace as cwd. The workspace
/// `kakehashi.toml` is passed via `--config-file` so the developer's own
/// `~/.config/kakehashi/kakehashi.toml` can never leak into the test (it
/// would e.g. add host-layer servers like marksman to the formatting race).
fn run_format(workspace: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .args(args)
        .current_dir(workspace)
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("RUST_LOG", "kakehashi=debug")
        .output()
        .expect("spawn kakehashi format")
}

fn read(workspace: &Path, name: &str) -> String {
    std::fs::read_to_string(workspace.join(name)).expect("read workspace file")
}

/// A `--config-file` that exists but cannot be parsed aborts the run before
/// anything is written, so stdout stays empty. This is specific to a
/// configuration failure: a *downstream* formatter failure writes its content
/// first and reports the failure through the exit code afterwards, so empty
/// stdout is not a general property of exit 2.
#[test]
fn e2e_format_invalid_explicit_config_exits_error() {
    let ws = tempfile::tempdir().expect("create workspace tempdir");
    std::fs::write(ws.path().join("doc.md"), MARKDOWN).expect("write document");
    std::fs::write(ws.path().join("kakehashi.toml"), "searchPaths = [\"/x\"\n")
        .expect("write malformed config");

    let output = run_format(ws.path(), &["doc.md"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stdout.is_empty(),
        "a failed run must not emit content: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("error: failed to initialize").count(),
        1,
        "stderr should report the initialization failure exactly once: {stderr}"
    );
    assert!(
        stderr.contains("Failed to parse"),
        "stderr should name the failure: {stderr}"
    );
}

/// A discovered file the CLI cannot use aborts the run like a named one, so an
/// unattended run never formats on defaults.
#[test]
fn e2e_format_invalid_discovered_config_exits_error() {
    let ws = tempfile::tempdir().expect("create workspace tempdir");
    let xdg = tempfile::tempdir().expect("create XDG_CONFIG_HOME");
    std::fs::write(ws.path().join("doc.md"), MARKDOWN).expect("write document");
    std::fs::write(ws.path().join("kakehashi.toml"), "autoInstall = \n")
        .expect("write malformed config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .args(["format", "--check", "doc.md"])
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .expect("spawn kakehashi format");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(output.stdout.is_empty());
    assert!(stderr.contains("Failed to parse"), "{stderr}");
    assert_eq!(read(ws.path(), "doc.md"), MARKDOWN);
}

/// An explicitly selected missing file must fail before producing output.
#[test]
fn e2e_format_missing_explicit_config_fails() {
    let ws = tempfile::tempdir().expect("create workspace tempdir");
    std::fs::write(ws.path().join("doc.md"), MARKDOWN).expect("write document");

    let output = run_format(ws.path(), &["doc.md"]);

    assert_eq!(
        output.status.code(),
        Some(2),
        "a missing explicit config must fail; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("kakehashi.toml"));
}

#[test]
fn e2e_format_rewrites_file_in_place_and_is_idempotent() {
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);

    let output = run_format(ws.path(), &["doc.md"]);
    assert!(
        output.status.success(),
        "format should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let formatted = read(ws.path(), "doc.md");
    assert!(
        formatted.contains("LOCAL X = 1"),
        "lua region should be uppercased by the mock formatter; got: {formatted:?}; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        formatted.contains("```lua"),
        "host markdown around the region must be preserved; got: {formatted:?}"
    );

    // Second run: the mock's output is a fixpoint, so nothing changes and
    // even --fail-on-change passes.
    let output = run_format(ws.path(), &["doc.md", "--fail-on-change"]);
    assert!(
        output.status.success(),
        "second run should be a no-op; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(ws.path(), "doc.md"), formatted);
}

#[test]
fn e2e_check_reports_without_writing() {
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);

    let output = run_format(ws.path(), &["doc.md", "--check"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "--check must exit 1 for an unformatted file; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        MARKDOWN,
        "--check must not modify the file"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Would reformat"),
        "--check should name the file; stderr: {stderr}"
    );

    // Format for real, then --check passes.
    let output = run_format(ws.path(), &["doc.md"]);
    assert!(output.status.success());
    let output = run_format(ws.path(), &["doc.md", "--check"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "--check must exit 0 once formatted; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn e2e_fail_on_change_writes_and_exits_nonzero() {
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);

    let output = run_format(ws.path(), &["doc.md", "--fail-on-change"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "--fail-on-change must exit 1 when a file changed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        read(ws.path(), "doc.md").contains("LOCAL X = 1"),
        "--fail-on-change still writes the change"
    );
}

/// Run `kakehashi format --stdin-filename doc.md <extra args>` feeding
/// `MARKDOWN` on stdin.
fn run_format_stdin(workspace: &Path, extra_args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .args([
            "format",
            "--config-file",
            "kakehashi.toml",
            "--stdin-filename",
            "doc.md",
        ])
        .args(extra_args)
        .current_dir(workspace)
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kakehashi format (stdin mode)");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(MARKDOWN.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for kakehashi")
}

#[test]
fn e2e_stdin_mode_prints_formatted_content() {
    let ws = workspace_with(&[]);

    let output = run_format_stdin(ws.path(), &[]);

    assert!(
        output.status.success(),
        "stdin mode should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("LOCAL X = 1"),
        "formatted content goes to stdout; got: {stdout:?}"
    );
}

#[test]
fn e2e_stdin_check_keeps_stdout_clean_and_exits_nonzero() {
    let ws = workspace_with(&[]);

    let output = run_format_stdin(ws.path(), &["--check"]);

    assert_eq!(
        output.status.code(),
        Some(1),
        "--check on unformatted stdin must exit 1; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "--check must not write content to stdout; got: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Would reformat"),
        "--check should name the stdin file on stderr; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn e2e_stdin_fail_on_change_prints_content_and_exits_nonzero() {
    let ws = workspace_with(&[]);

    let output = run_format_stdin(ws.path(), &["--fail-on-change"]);

    assert_eq!(
        output.status.code(),
        Some(1),
        "--fail-on-change on changed stdin must exit 1; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("LOCAL X = 1"),
        "--fail-on-change still prints the formatted content to stdout"
    );
}

#[test]
fn e2e_directory_walk_respects_gitignore_but_explicit_path_wins() {
    let ws = workspace_with(&[
        ("kept.md", MARKDOWN),
        ("ignored.md", MARKDOWN),
        (".gitignore", "ignored.md\n"),
    ]);

    let output = run_format(ws.path(), &["."]);
    assert!(
        output.status.success(),
        "directory format should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        read(ws.path(), "kept.md").contains("LOCAL X = 1"),
        "non-ignored file is formatted"
    );
    assert_eq!(
        read(ws.path(), "ignored.md"),
        MARKDOWN,
        "gitignored file is skipped by the walk"
    );

    // Explicitly naming the gitignored file formats it anyway.
    let output = run_format(ws.path(), &["ignored.md"]);
    assert!(
        output.status.success(),
        "explicit gitignored path should format; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        read(ws.path(), "ignored.md").contains("LOCAL X = 1"),
        "explicitly named path wins over gitignore"
    );
}

#[test]
fn e2e_directory_walk_formats_extensionless_shebang_file() {
    let prefix = "#!/usr/bin/env python ";
    let padding = " ".repeat(8191 - prefix.len());
    // The hard 8 KiB probe boundary cuts through this multibyte character.
    // Discovery must validate the complete prefix and still detect the
    // shebang language without treating the split code point as binary.
    let source = format!("{prefix}{padding}é\nvalue = 1\n");
    let late_mode_line = format!("{}-*- C++ -*-\nvalue = 2\n", " ".repeat(12 * 1024));
    let ws = workspace_with(&[("tool", &source), ("modeline", &late_mode_line)]);
    let unknown = "x".repeat(9 * 1024);
    std::fs::write(ws.path().join("unknown"), &unknown).expect("write unknown text file");
    let sparse_path = ws.path().join("binary");
    let sparse = std::fs::File::create(&sparse_path).expect("create extensionless sparse binary");
    sparse.set_len(16 * 1024).expect("size sparse binary");
    drop(sparse);
    use std::io::{Seek as _, Write as _};
    let mut sparse = std::fs::OpenOptions::new()
        .write(true)
        .open(&sparse_path)
        .expect("open sparse binary");
    sparse
        .seek(std::io::SeekFrom::Start(0))
        .expect("seek sparse binary");
    sparse.write_all(&[0xff]).expect("mark sparse as binary");
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            "{}\n[languages.cpp]\nbase = \"lua\"\n\n[languages.cpp.bridge._self]\nenabled = true\n",
            config_toml().replace(
                "languages = [\"lua\"]",
                "languages = [\"python\", \"lua\", \"cpp\"]"
            )
        ),
    )
    .expect("write Python formatter config");

    let output = run_format(ws.path(), &["."]);

    assert!(
        output.status.success(),
        "directory format should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let formatted = read(ws.path(), "tool");
    assert!(
        formatted.starts_with("#!/USR/BIN/ENV PYTHON"),
        "directory walk should use shebang detection; content: {:?}; stderr: {}",
        formatted,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(ws.path(), "modeline"), late_mode_line);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("0 unchanged"),
        "directory discovery should skip markers beyond its bounded prefix; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(ws.path(), "unknown"), unknown);

    let explicit = run_format(ws.path(), &["modeline"]);
    assert!(explicit.status.success());
    assert!(
        read(ws.path(), "modeline").contains("-*- C++ -*-\nVALUE = 2"),
        "an explicit path must use full first-line detection and formatting; stderr: {}",
        String::from_utf8_lossy(&explicit.stderr)
    );
}

#[test]
fn e2e_tab_size_and_insert_spaces_reach_the_downstream_server() {
    // Workspace whose mock server echoes the FormattingOptions it received.
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languageServers.mock-echo]
cmd = ['{}', 'options-echo']
languages = ["lua"]
"#,
            env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write options-echo config");

    // Defaults: tabSize=4, insertSpaces=true.
    let output = run_format(ws.path(), &["doc.md"]);
    assert!(
        output.status.success(),
        "format should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let formatted = read(ws.path(), "doc.md");
    assert!(
        formatted.contains("tabSize=4 insertSpaces=true"),
        "defaults should reach the downstream server; got: {formatted:?}; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Explicit flags override the defaults.
    std::fs::write(ws.path().join("doc.md"), MARKDOWN).expect("reset doc.md");
    let output = run_format(
        ws.path(),
        &["doc.md", "--tab-size", "2", "--insert-spaces", "false"],
    );
    assert!(
        output.status.success(),
        "format with options should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let formatted = read(ws.path(), "doc.md");
    assert!(
        formatted.contains("tabSize=2 insertSpaces=false"),
        "--tab-size/--insert-spaces should reach the downstream server; got: {formatted:?}"
    );
}

#[test]
fn e2e_broken_downstream_server_exits_with_error() {
    // A configured-but-unstartable formatter must surface as exit 2, not as
    // a silent "0 file(s) reformatted" success (docs: I/O errors exit 2).
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        r#"autoInstall = false

[languageServers.broken]
cmd = ["/nonexistent/kakehashi-test-formatter"]
languages = ["lua"]
"#,
    )
    .expect("write broken-server config");

    let output = run_format(ws.path(), &["doc.md"]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a broken configured server must exit 2; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("failed to start"),
        "stderr should name the broken server; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        MARKDOWN,
        "the file must be left untouched"
    );
}

#[test]
fn e2e_request_time_server_failure_exits_with_error() {
    // The server handshakes fine but errors on the formatting request —
    // distinct from never starting; must also exit 2, not "unchanged"/0.
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languageServers.mock-fail]
cmd = ['{}', 'fail-request']
languages = ["lua"]
"#,
            env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write fail-request config");

    let output = run_format(ws.path(), &["doc.md"]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a request-time downstream failure must exit 2; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("operation(s) failed"),
        "stderr should report the failed request; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        MARKDOWN,
        "the file must be left untouched"
    );
}

#[test]
fn e2e_format_counts_a_region_its_prepare_peer_failed_as_a_failure() {
    // With experimental features on, a prepare peer that answers with an
    // error leaves its region unsent, so unformatted: something the run
    // could not do, which exits 2 like any failed request.
    let markdown = "# Test\n\n```lua\nprint('FAIL')\n```\n";
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge.lua.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languages.markdown.bridge.lua.aggregation._]
priorities = ["mock-upper"]

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["lua"]

[languageServers.mock-upper]
cmd = ['{bin}', 'upper']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("KAKEHASHI_EXPERIMENTAL", "true")
        .output()
        .expect("spawn kakehashi format");
    assert_eq!(
        output.status.code(),
        Some(2),
        "a region its prepare peer failed must exit 2; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("doc.md: 1 downstream formatting operation(s) failed"),
        "stderr should report the failed region; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        markdown,
        "the file must be left untouched"
    );
}

#[test]
fn e2e_format_does_not_count_a_failed_prepare_peer_where_formatting_is_disabled() {
    // The same failing peer, on a region with formatting disabled
    // (`priorities = []`): no formatting request would have been sent, so
    // none failed, and the run exits 0.
    let markdown = "# Test\n\n```lua\nprint('FAIL')\n```\n";
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge.lua.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languages.markdown.bridge.lua.aggregation."textDocument/formatting"]
priorities = []

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("KAKEHASHI_EXPERIMENTAL", "true")
        .output()
        .expect("spawn kakehashi format");
    assert_eq!(
        output.status.code(),
        Some(0),
        "a region with formatting disabled must exit 0 whatever its peer \
         answers; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(ws.path(), "doc.md"), markdown);
}

#[test]
fn e2e_format_does_not_count_a_failed_prepare_peer_of_a_same_range_alternative_left_out() {
    // Two alternatives inject the same span: lua, found first, formats it;
    // `peerlang`, whose peer fails, comes after. The later one sends no
    // formatting request, as its span is already taken, so none failed:
    // the run formats the span and exits 0.
    let markdown = "# Test\n\n```lua\nprint('FAIL')\n```\n";
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("injections.scm"),
        r#"
(fenced_code_block
  (info_string (language) @injection.language)
  (code_fence_content) @injection.content)

(fenced_code_block
  (code_fence_content) @injection.content
  (#set! injection.language "peerlang"))
"#,
    )
    .expect("write injection query");
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown]
queries = [{{ path = "injections.scm", kind = "injections" }}]

[languages.markdown.bridge.peerlang.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["peerlang"]

[languageServers.mock-upper]
cmd = ['{bin}', 'upper']
languages = ["lua", "peerlang"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("KAKEHASHI_EXPERIMENTAL", "true")
        .output()
        .expect("spawn kakehashi format");
    assert_eq!(
        output.status.code(),
        Some(0),
        "an alternative left out for a span already taken must not count \
         its peer's failure; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        "# Test\n\n```lua\nPRINT('FAIL')\n```\n",
        "the first alternative must format the span"
    );
}

#[test]
fn e2e_format_does_not_count_a_failed_prepare_peer_whose_span_a_later_alternative_formats() {
    // The same two alternatives, the other way round: `peerlang`, found
    // first, has a failing peer, so it takes no span; lua, after it,
    // formats the span. Nothing is left unformatted, so nothing failed:
    // the run exits 0.
    let markdown = "# Test\n\n```lua\nprint('FAIL')\n```\n";
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("injections.scm"),
        r#"
(fenced_code_block
  (code_fence_content) @injection.content
  (#set! injection.language "peerlang"))

(fenced_code_block
  (info_string (language) @injection.language)
  (code_fence_content) @injection.content)
"#,
    )
    .expect("write injection query");
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown]
queries = [{{ path = "injections.scm", kind = "injections" }}]

[languages.markdown.bridge.peerlang.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["peerlang"]

[languageServers.mock-upper]
cmd = ['{bin}', 'upper']
languages = ["lua", "peerlang"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("KAKEHASHI_EXPERIMENTAL", "true")
        .output()
        .expect("spawn kakehashi format");
    assert_eq!(
        output.status.code(),
        Some(0),
        "a failed prepare peer whose span a later alternative formats must \
         not count; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        "# Test\n\n```lua\nPRINT('FAIL')\n```\n",
        "the later alternative must format the span"
    );
}

/// `peerlang`, found first, has a failing peer, so it takes no span; lua,
/// after it, is served as `lua_config` (TOML) says. Runs `kakehashi format`
/// on the workspace and returns its output with the workspace.
fn format_after_a_failed_prepare_alternative(
    markdown: &str,
    lua_config: &str,
) -> (std::process::Output, tempfile::TempDir) {
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("injections.scm"),
        r#"
(fenced_code_block
  (code_fence_content) @injection.content
  (#set! injection.language "peerlang"))

(fenced_code_block
  (info_string (language) @injection.language)
  (code_fence_content) @injection.content)
"#,
    )
    .expect("write injection query");
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown]
queries = [{{ path = "injections.scm", kind = "injections" }}]

[languages.markdown.bridge.peerlang.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["peerlang"]

[languageServers.mock-peerlang]
cmd = ['{bin}', 'upper']
languages = ["peerlang"]

{lua_config}
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter"),
            lua_config = lua_config.replace("{bin}", env!("CARGO_BIN_EXE_mock-lsp-formatter")),
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("KAKEHASHI_EXPERIMENTAL", "true")
        .output()
        .expect("spawn kakehashi format");
    (output, ws)
}

#[test]
fn e2e_format_counts_a_failed_prepare_peer_whose_span_a_later_alternative_takes_but_never_formats()
{
    // lua takes the span, but its only server formats nothing (it
    // advertises no formatting): no alternative answered for the span the
    // failing peer left, so it is left unformatted, and the run exits 2.
    let markdown = "# Test\n\n```lua\nprint('FAIL')\n```\n";
    let (output, ws) = format_after_a_failed_prepare_alternative(
        markdown,
        r#"[languageServers.mock-definition]
cmd = ['{bin}', 'definition']
languages = ["lua"]
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(2),
        "a span no alternative answered for must count its peer's failure; \
         stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(ws.path(), "doc.md"), markdown);
}

#[test]
fn e2e_format_counts_a_failed_prepare_peer_whose_span_a_later_pipeline_takes_but_never_formats() {
    // The same under the concatenated pipeline: its only step advertises
    // no formatting, so no step answers, and the run exits 2.
    let markdown = "# Test\n\n```lua\nprint('FAIL')\n```\n";
    let (output, ws) = format_after_a_failed_prepare_alternative(
        markdown,
        r#"[languages.markdown.bridge.lua.aggregation."textDocument/formatting"]
strategy = "concatenated"
priorities = ["mock-definition"]

[languageServers.mock-definition]
cmd = ['{bin}', 'definition']
languages = ["lua"]
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(2),
        "a span no pipeline step answered for must count its peer's \
         failure; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(ws.path(), "doc.md"), markdown);
}

#[test]
fn e2e_format_counts_a_failed_prepare_peer_whose_span_a_later_pipeline_answers_unplaceably() {
    // The step answers, but adds a line to a fence whose lines of text
    // stand behind different markers (`> ` and `>`): the added line's
    // prefix is not known, so the answer is dropped. The span is left
    // without an answer, so its peer's failure counts, and the run exits 2.
    let markdown = "> ```lua\n> print('FAIL')\n>b\n>\n> ```\n";
    let (output, ws) = format_after_a_failed_prepare_alternative(
        markdown,
        r#"[languages.markdown.bridge.lua.aggregation."textDocument/formatting"]
strategy = "concatenated"
priorities = ["mock-append"]

[languageServers.mock-append]
cmd = ['{bin}', 'append']
languages = ["lua"]
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(2),
        "a span whose pipeline answer cannot be placed must count its \
         peer's failure; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(ws.path(), "doc.md"), markdown);
}

#[test]
fn e2e_format_does_not_count_a_failed_prepare_peer_whose_span_a_later_pipeline_finds_formatted() {
    // The pipeline's step answers, but the span is already formatted, so
    // it changes nothing: an answer all the same, and the run exits 0.
    let markdown = "# Test\n\n```lua\nPRINT('FAIL')\n```\n";
    let (output, ws) = format_after_a_failed_prepare_alternative(
        markdown,
        r#"[languages.markdown.bridge.lua.aggregation."textDocument/formatting"]
strategy = "concatenated"
priorities = ["mock-upper"]

[languageServers.mock-upper]
cmd = ['{bin}', 'upper']
languages = ["lua"]
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "an already formatted span is answered; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(ws.path(), "doc.md"), markdown);
}

#[test]
fn e2e_format_counts_a_failed_prepare_peer_whose_span_a_later_pipeline_answers_unmappably() {
    // `peerlang`, found first, has a peer that fails, so it takes no span;
    // lua, after it, is prepared by its own peer and formatted by the
    // concatenated pipeline. The step answers, but the list item's prefix
    // keeps the answer from mapping back (see
    // `e2e_format_fails_a_prefixed_prepared_region_through_the_pipeline`):
    // the span is left without an answer and its taker failed too, so both
    // operations count.
    let markdown = "- a\n\n  ```lua\n\n\n  local x = 1; local y = 2\n  ```\n";
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("injections.scm"),
        r#"
(fenced_code_block
  (code_fence_content) @injection.content
  (#set! injection.language "peerlang"))

(fenced_code_block
  (info_string (language) @injection.language)
  (code_fence_content) @injection.content)
"#,
    )
    .expect("write injection query");
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown]
queries = [{{ path = "injections.scm", kind = "injections" }}]

[languages.markdown.bridge.peerlang.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["failing-peer"]

[languages.markdown.bridge.lua.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languages.markdown.bridge.lua.aggregation."textDocument/formatting"]
strategy = "concatenated"
priorities = ["mock-echo"]

[languageServers.failing-peer]
cmd = ['{bin}', 'failing-prepare-peer']
languages = ["peerlang"]

[languageServers.mock-peerlang]
cmd = ['{bin}', 'upper']
languages = ["peerlang"]

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["lua"]

[languageServers.mock-echo]
cmd = ['{bin}', 'echo-document']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("KAKEHASHI_EXPERIMENTAL", "true")
        .output()
        .expect("spawn kakehashi format");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("doc.md: 2 downstream formatting operation(s) failed"),
        "the peer's failure and the unmappable answer must both count; \
         stderr: {stderr}"
    );
    assert_eq!(read(ws.path(), "doc.md"), markdown);
}

#[test]
fn e2e_format_formats_a_region_its_prepare_peer_prepared() {
    // The same region, prepared by its peer (dedented), is formatted: the
    // formatter's answer maps back with the indentation restored, on the
    // line it breaks off too (unprepared, that line would lose it).
    let markdown = "# Test\n\n```lua\n  local x = 1; local y = 2\n```\n";
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge.lua.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languages.markdown.bridge.lua.aggregation._]
priorities = ["mock-upper"]

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["lua"]

[languageServers.mock-upper]
cmd = ['{bin}', 'echo-document']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("KAKEHASHI_EXPERIMENTAL", "true")
        .output()
        .expect("spawn kakehashi format");
    assert_eq!(
        output.status.code(),
        Some(0),
        "a region its prepare peer prepared must exit 0; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        "# Test\n\n```lua\n  LOCAL X = 1\n  LOCAL Y = 2\n```\n"
    );
}

#[test]
fn e2e_format_fails_on_a_prepared_answer_the_host_cannot_take() {
    // The formatter answers the prepared text with edits no document takes
    // (overlapping): the map refuses them, the run exits 2 and writes
    // nothing.
    let markdown = "# Test\n\n```lua\n  print('OVERLAP')\n```\n";
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge.lua.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languages.markdown.bridge.lua.aggregation._]
priorities = ["mock-upper"]

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["lua"]

[languageServers.mock-upper]
cmd = ['{bin}', 'upper']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("KAKEHASHI_EXPERIMENTAL", "true")
        .env("RUST_LOG", "kakehashi=warn")
        .output()
        .expect("spawn kakehashi format");
    assert_eq!(
        output.status.code(),
        Some(2),
        "a refused prepared answer must exit 2; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // At warn, the refusal is logged once, naming the region it came from.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("refused").count(),
        1,
        "the refusal must be reported once; stderr: {stderr}"
    );
    assert!(
        stderr.contains("formatting response for") && stderr.contains("doc.md"),
        "the refusal must name the region; stderr: {stderr}"
    );
    assert_eq!(read(ws.path(), "doc.md"), markdown);
}

#[test]
fn e2e_format_fails_a_prefixed_prepared_region_through_the_pipeline() {
    // A list item's fence, its leading blank lines deleted by the peer:
    // only the content line carries the item's "  " prefix, past the
    // prepared text's line count. The concatenated pipeline re-applies no
    // prefix to a prepared document, so the region fails closed: exit 2,
    // the file untouched (counting prefixes over the prepared text would
    // miss that line's and write code out of the list item).
    let markdown = "- a\n\n  ```lua\n\n\n  local x = 1; local y = 2\n  ```\n";
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge.lua.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languages.markdown.bridge.lua.aggregation._]
priorities = ["mock-echo"]

[languages.markdown.bridge.lua.aggregation."textDocument/formatting"]
strategy = "concatenated"
priorities = ["mock-echo"]

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["lua"]

[languageServers.mock-echo]
cmd = ['{bin}', 'echo-document']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env("KAKEHASHI_EXPERIMENTAL", "true")
        .output()
        .expect("spawn kakehashi format");
    assert_eq!(
        output.status.code(),
        Some(2),
        "a prefixed prepared region must fail the pipeline; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(ws.path(), "doc.md"), markdown);
}

#[test]
fn e2e_format_without_experimental_features_formats_as_unprepared() {
    // A prepare peer configured, experimental features off: the region is
    // formatted as with preparation off, the formatter's text as it wrote
    // it (the line
    // it breaks off regains no indent).
    let markdown = "# Test\n\n```lua\n  local x = 1; local y = 2\n```\n";
    let ws = workspace_with(&[("doc.md", markdown)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge.lua.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["peer"]

[languages.markdown.bridge.lua.aggregation._]
priorities = ["mock-echo"]

[languageServers.peer]
cmd = ['{bin}', 'prepare-peer']
languages = ["lua"]

[languageServers.mock-echo]
cmd = ['{bin}', 'echo-document']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write prepare config");

    let output = Command::new(env!("CARGO_BIN_EXE_kakehashi"))
        .arg("format")
        .arg("--config-file")
        .arg("kakehashi.toml")
        .arg("doc.md")
        .current_dir(ws.path())
        .env("KAKEHASHI_DATA_DIR", data_dir())
        .env_remove("KAKEHASHI_EXPERIMENTAL")
        .output()
        .expect("spawn kakehashi format");
    assert_eq!(
        output.status.code(),
        Some(0),
        "flag-off formatting must exit 0; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        "# Test\n\n```lua\n  LOCAL X = 1\nLOCAL Y = 2\n```\n"
    );
}

#[test]
fn e2e_format_preferred_non_winning_failure_is_not_counted() {
    // Preferred fan-out (the bridge-level default for formatting): the
    // higher-priority server errors, the fallback formats and WINS. Under
    // `preferred` the winning formatter is authoritative, so a non-winning
    // server's request failure must NOT surface as exit 2 (#503, mirroring the
    // diagnose fix #487). Counting losers in-task is also racy — the preferred
    // fan-in aborts losers without joining them. The run must exit 0
    // deterministically; the fallback's output is still written.
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge.lua.aggregation."textDocument/formatting"]
priorities = ["mock-fail", "mock-upper"]

[languageServers.mock-fail]
cmd = ['{bin}', 'fail-request']
languages = ["lua"]

[languageServers.mock-upper]
cmd = ['{bin}', 'upper']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write fail+fallback config");

    let output = run_format(ws.path(), &["doc.md"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "preferred winner is authoritative; a non-winning formatter's failure must \
         not exit 2; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        read(ws.path(), "doc.md").contains("LOCAL X = 1"),
        "the fallback formatter's output is still written"
    );
}

#[test]
fn e2e_format_preferred_malformed_non_winner_is_not_counted() {
    // A protocol-invalid success (result is not TextEdit[]) is a request
    // failure, but as a non-winning candidate under `preferred` it is treated
    // the same as any other loser failure: the fallback wins and is
    // authoritative, so the run exits 0, not 2 (#503). The fallback still
    // formats the file.
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge.lua.aggregation."textDocument/formatting"]
priorities = ["mock-malformed", "mock-upper"]

[languageServers.mock-malformed]
cmd = ['{bin}', 'malformed']
languages = ["lua"]

[languageServers.mock-upper]
cmd = ['{bin}', 'upper']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write malformed+fallback config");

    let output = run_format(ws.path(), &["doc.md"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "a malformed non-winning formatter must not exit 2 when a fallback wins; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        read(ws.path(), "doc.md").contains("LOCAL X = 1"),
        "the fallback formatter's output is still written"
    );
}

#[test]
fn e2e_format_preferred_all_servers_fail_exits_two() {
    // No formatter wins under `preferred` (both error) → the fan-in drains to
    // `NoResult` and the failure count is decisive, so the run exits 2. Guards
    // that #503's "don't count non-winning failures" does not suppress the
    // genuine all-failed case.
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge.lua.aggregation."textDocument/formatting"]
priorities = ["mock-fail-a", "mock-fail-b"]

[languageServers.mock-fail-a]
cmd = ['{bin}', 'fail-request']
languages = ["lua"]

[languageServers.mock-fail-b]
cmd = ['{bin}', 'fail-request']
languages = ["lua"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write all-fail config");

    let output = run_format(ws.path(), &["doc.md"]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "all preferred formatters failing (no winner) must exit 2; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("operation(s) failed"),
        "stderr should report the failed requests; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        MARKDOWN,
        "no winner means no edit — the file must be left untouched"
    );
}

#[test]
fn e2e_host_layer_request_failure_exits_with_error() {
    // Same request-time failure, but through the HOST layer
    // (bridge._self.enabled): the host fan-in must also count the error
    // response so the CLI exits 2.
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge._self]
enabled = true

[languageServers.mock-fail-host]
cmd = ['{}', 'fail-request']
languages = ["markdown"]
"#,
            env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write host fail-request config");

    let output = run_format(ws.path(), &["doc.md"]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a host-layer request failure must exit 2; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        MARKDOWN,
        "the file must be left untouched"
    );
}

#[test]
fn e2e_host_layer_preferred_non_winning_failure_is_not_counted() {
    // The HOST-layer analogue of `e2e_format_preferred_non_winning_failure_
    // is_not_counted`: two `bridge._self` host formatters race under
    // `preferred`; the higher-priority one errors, the fallback uppercases the
    // document and WINS. The winning host formatter is authoritative, so the
    // loser's failure must NOT exit 2 (#503) — pinning the non-counting change
    // in `host_format_edits`, which the single-server host failure test (no
    // winner → exit 2) cannot exercise.
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    std::fs::write(
        ws.path().join("kakehashi.toml"),
        format!(
            r#"autoInstall = false

[languages.markdown.bridge._self]
enabled = true

[languages.markdown.bridge._self.aggregation."textDocument/formatting"]
priorities = ["mock-fail-host", "mock-upper-host"]

[languageServers.mock-fail-host]
cmd = ['{bin}', 'fail-request']
languages = ["markdown"]

[languageServers.mock-upper-host]
cmd = ['{bin}', 'upper']
languages = ["markdown"]
"#,
            bin = env!("CARGO_BIN_EXE_mock-lsp-formatter")
        ),
    )
    .expect("write host fail+fallback config");

    let output = run_format(ws.path(), &["doc.md"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "a winning host formatter is authoritative; the loser's failure must not \
         exit 2; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        read(ws.path(), "doc.md").contains("LOCAL X = 1"),
        "the winning host formatter's uppercased output is still written"
    );
}

#[cfg(unix)]
#[test]
fn e2e_format_preserves_file_permissions() {
    use std::os::unix::fs::PermissionsExt as _;

    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    let path = ws.path().join("doc.md");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o754))
        .expect("set permissions");

    let output = run_format(ws.path(), &["doc.md"]);
    assert!(
        output.status.success(),
        "format should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(read(ws.path(), "doc.md").contains("LOCAL X = 1"));
    let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o754,
        "atomic write must carry the original permissions over"
    );
}

/// A refused write must be reported and counted like any other write error,
/// not swallowed — and the summary must not claim the file was reformatted.
/// This is the cheapest deterministic way to reach that branch at all.
#[cfg(unix)]
#[test]
fn e2e_hard_linked_file_is_refused_and_counted_as_an_error() {
    use std::os::unix::fs::MetadataExt as _;

    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    let target = ws.path().join("doc.md");
    let alias = ws.path().join("alias.md");
    std::fs::hard_link(&target, &alias).expect("hard link the document");
    let inode = std::fs::metadata(&target).expect("stat target").ino();

    let output = run_format(ws.path(), &["doc.md"]);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a refused write exits 2; stderr: {stderr}"
    );
    assert!(
        stderr.contains("cannot write") && stderr.contains("hard link"),
        "the refusal must name its cause; stderr: {stderr}"
    );
    assert!(
        stderr.contains("0 file(s) reformatted"),
        "a refused write must not be summarised as reformatted; stderr: {stderr}"
    );
    assert_eq!(
        read(ws.path(), "doc.md"),
        MARKDOWN,
        "the target must be untouched"
    );
    assert_eq!(
        read(ws.path(), "alias.md"),
        MARKDOWN,
        "the alias must not be left on stale content"
    );
    // Equal bytes are not equal files: the split this guards against produces
    // two inodes that happen to agree until the next edit. Pin the identity.
    assert_eq!(
        std::fs::metadata(&target).expect("stat target").ino(),
        inode,
        "the target must keep its inode"
    );
    assert_eq!(
        std::fs::metadata(&alias).expect("stat alias").ino(),
        inode,
        "both names must still resolve to the one inode"
    );
}

/// A symlink alias names the same file as its target, so the file is
/// formatted once, and when the symlink is named first the write goes
/// through it: the target gains the formatted text and the link survives.
#[cfg(unix)]
#[test]
fn e2e_symlink_alias_is_formatted_once_through_the_link() {
    let ws = workspace_with(&[("doc.md", MARKDOWN)]);
    std::os::unix::fs::symlink("doc.md", ws.path().join("alias.md")).expect("create symlink");

    let output = run_format(ws.path(), &["alias.md", "doc.md", "--check"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("Would reformat").count(),
        1,
        "the aliased file must be checked once; stderr: {stderr}"
    );
    assert!(
        stderr.contains("Would reformat: alias.md"),
        "the first-named spelling is reported; stderr: {stderr}"
    );

    let output = run_format(ws.path(), &["alias.md", "doc.md"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "format should succeed; stderr: {stderr}"
    );
    assert!(
        stderr.contains("1 file(s) reformatted, 0 unchanged"),
        "the aliased file must be formatted once; stderr: {stderr}"
    );
    assert!(
        read(ws.path(), "doc.md").contains("LOCAL X = 1"),
        "the target must receive the formatted text"
    );
    assert!(
        std::fs::symlink_metadata(ws.path().join("alias.md"))
            .expect("stat alias")
            .file_type()
            .is_symlink(),
        "writing through the alias must not replace the link"
    );
}

#[test]
fn e2e_excludes_filters_directory_walk() {
    let ws = workspace_with(&[("kept.md", MARKDOWN), ("vendor/dep.md", MARKDOWN)]);

    let output = run_format(ws.path(), &[".", "--excludes", "vendor/"]);
    assert!(
        output.status.success(),
        "directory format should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        read(ws.path(), "kept.md").contains("LOCAL X = 1"),
        "non-excluded file is formatted"
    );
    assert_eq!(
        read(ws.path(), "vendor/dep.md"),
        MARKDOWN,
        "--excludes pattern skips matching paths"
    );
}
