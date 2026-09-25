//! Virtual document URI for injection regions.
//!
//! This module provides the `VirtualDocumentUri` type for encoding host URI,
//! injection language, and region ID into a URI that downstream language
//! servers can use to identify virtual documents.
//!
//! For most URIs (file://, https://, etc.), the virtual URI preserves the
//! original scheme and directory. For "cannot-be-a-base" URIs (untitled:,
//! mailto:, data:) and hosts without a usable `url` form, a kakehashi://
//! scheme fallback is used.

use std::str::FromStr;

/// Prefix used for virtual document filenames.
///
/// This distinctive prefix identifies virtual URIs and prevents collisions with real files.
const VIRTUAL_URI_PREFIX: &str = "kakehashi-virtual-uri-";

/// Characters left literal in a virtual filename: RFC 3986 `pchar` minus
/// escapes, i.e. unreserved, sub-delims, `:` and `@`. Everything else,
/// including `%`, `/`, `?` and `#`, is percent-encoded, so the filename
/// stays one path segment that both `url::Url` and `ls_types::Uri` accept.
///
/// Keeping sub-delims literal matches what `PathSegmentsMut::push` produced
/// wherever that output was valid, so escaping only characters that used to
/// break a URI changes no string a downstream server may already hold or
/// normalize (e.g. lowercasing escape hex).
const FILENAME_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'!')
    .remove(b'$')
    .remove(b'&')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b',')
    .remove(b';')
    .remove(b'=')
    .remove(b':')
    .remove(b'@');

/// A virtual filename, `{prefix}{region_id}.{extension}`, displayed
/// percent-encoded as a single path segment. The prefix and the `.` are
/// unreserved, so encoding the two variable parts separately equals encoding
/// the whole name, without building it first.
struct EncodedFilename<'a> {
    region_id: &'a str,
    extension: &'a str,
}

impl EncodedFilename<'_> {
    fn unencoded_len(&self) -> usize {
        VIRTUAL_URI_PREFIX.len() + self.region_id.len() + 1 + self.extension.len()
    }
}

impl std::fmt::Display for EncodedFilename<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let encode = |part| percent_encoding::utf8_percent_encode(part, FILENAME_ENCODE_SET);
        write!(
            f,
            "{VIRTUAL_URI_PREFIX}{}.{}",
            encode(self.region_id),
            encode(self.extension)
        )
    }
}

/// A hierarchical host URI split around its filename: everything through the
/// directory (without the final `/`), and the query and fragment after it.
struct HostBase {
    directory: String,
    after_path: String,
}

impl HostBase {
    /// `None` for a host `url` cannot parse, that is cannot-be-a-base (an
    /// opaque path such as `untitled:x`), or whose
    /// `url` serialization `ls_types::Uri` rejects (`url` decodes some
    /// escapes, e.g. `%7B` in an authority). Deciding here keeps such hosts
    /// on the `kakehashi:` form once per host instead of failing validation
    /// on every render.
    fn parse(host: &str) -> Option<Self> {
        let url = url::Url::parse(host).ok()?;
        if url.cannot_be_a_base()
            || tower_lsp_server::ls_types::Uri::from_str(url.as_str()).is_err()
        {
            return None;
        }
        let serialized = url.as_str();
        let path_start = url[..url::Position::BeforePath].len();
        let path_end = url[..url::Position::AfterPath].len();
        // A non-empty path starts with `/`; an empty one (`foo://h`) keeps
        // the whole prefix, and the spliced `/` starts the path.
        let directory_end = serialized[path_start..path_end]
            .rfind('/')
            .map_or(path_start, |slash| path_start + slash);
        Some(Self {
            directory: serialized[..directory_end].to_string(),
            after_path: serialized[path_end..].to_string(),
        })
    }

    /// Splice the filename in, byte for byte what `Url::set_path` produces
    /// for an already-encoded segment, without re-parsing the path.
    fn render(&self, filename: &EncodedFilename<'_>) -> String {
        use std::fmt::Write;
        // Sized for the unencoded filename, which is exact for the usual
        // unreserved ids and extensions, so the common case allocates once.
        let mut rendered = String::with_capacity(
            self.directory.len() + 1 + filename.unencoded_len() + self.after_path.len(),
        );
        let _ = write!(rendered, "{}/{filename}{}", self.directory, self.after_path);
        rendered
    }
}

/// Pair a rendered virtual URI with its `ls_types::Uri`. Except on the
/// logged last resort (tier 3), the URI's string form is the rendered string,
/// so the key the document tracker uses and the URI sent downstream agree.
///
/// 1. The host-relative form, when the host has a usable [`HostBase`].
/// 2. Otherwise, or if tier 1 is rejected, the `kakehashi:` form. Its
///    components are all percent-encoded; it is the normal form for hosts
///    without a base.
/// 3. The host URI on the wire, keeping the tier-2 string as the identity.
///
/// A rejected tier-1 or tier-2 candidate means an encoding defect, which the
/// property tests have not produced. Tier 3 then presents the region to
/// downstream as its host document, hence the error log; returning an error
/// instead would make every request builder fallible for that case.
fn validated_rendering(
    hierarchical: Option<String>,
    fallback: impl FnOnce() -> String,
    host_uri: &tower_lsp_server::ls_types::Uri,
) -> (String, tower_lsp_server::ls_types::Uri) {
    use tower_lsp_server::ls_types::Uri;
    if let Some(candidate) = hierarchical {
        match Uri::from_str(&candidate) {
            Ok(uri) => return (candidate, uri),
            Err(e) => log::error!(
                target: "kakehashi::bridge",
                "BUG: virtual URI '{candidate}' is invalid ({e}); using the kakehashi: form"
            ),
        }
    }
    let candidate = fallback();
    match Uri::from_str(&candidate) {
        Ok(uri) => (candidate, uri),
        Err(e) => {
            log::error!(
                target: "kakehashi::bridge",
                "BUG: virtual URI '{candidate}' is invalid ({e}); sending the host URI"
            );
            (candidate, host_uri.clone())
        }
    }
}

/// Virtual document URI for injection regions.
///
/// Encodes host URI + injection language + region ID into a URI that
/// downstream language servers can use to identify virtual documents.
///
/// ## URI Format
///
/// `region_id` is dot-free, so the first `.` in the filename ends it; `{ext}`
/// may itself contain dots. On both forms the filename escapes every
/// character outside RFC 3986 `pchar` (see `FILENAME_ENCODE_SET`).
///
/// For normal URIs (file://, https://, etc.):
/// - Format: `{host_dir}/kakehashi-virtual-uri-{region_id}.{ext}{host_query_and_fragment}`,
///   where `{host_dir}` is the host URI (scheme and authority included) up
///   to, not including, the last `/` of its path
/// - Example: `file:///project/docs/kakehashi-virtual-uri-01ARZ3NDEKTSV4.lua`
///
/// For cannot-be-a-base URIs (untitled:, mailto:, data:) and hosts without a
/// usable `url` form (see `HostBase::parse`):
/// - Format: `kakehashi:///virtual/{encoded_host}/kakehashi-virtual-uri-{region_id}.{ext}`
/// - Example: `kakehashi:///virtual/untitled%3AUntitled%2D1/kakehashi-virtual-uri-REGION.lua`
#[derive(Debug, Clone)]
pub(crate) struct VirtualDocumentUri {
    host_uri: tower_lsp_server::ls_types::Uri,
    language: String,
    region_id: String,
    /// Memoized rendering (see [`to_uri_string`](Self::to_uri_string)) with
    /// its validated `ls_types::Uri`: the fields are immutable after
    /// construction, so the rendered form is fixed — and the document tracker
    /// keys several maps by it per forwarded message, which made re-rendering
    /// a measured tokio-side hotspot on fence-heavy documents. Excluded from
    /// `PartialEq` (identity is the three fields; the memo is derived).
    rendered: std::sync::OnceLock<(String, tower_lsp_server::ls_types::Uri)>,
}

impl PartialEq for VirtualDocumentUri {
    fn eq(&self, other: &Self) -> bool {
        self.host_uri == other.host_uri
            && self.language == other.language
            && self.region_id == other.region_id
    }
}

impl Eq for VirtualDocumentUri {}

impl VirtualDocumentUri {
    /// Whether `language` and `region_id` satisfy [`Self::new`]'s invariants.
    /// Identities that round-trip through the client (resolve envelopes) are
    /// untrusted and must be checked before being turned into a URI.
    pub(crate) fn is_valid_identity(language: &str, region_id: &str) -> bool {
        !language.is_empty() && !region_id.is_empty() && !region_id.contains('.')
    }

    /// Build a virtual document URI for an injection region.
    ///
    /// `language` and `region_id` must be non-empty, and `region_id` must be
    /// dot-free (a ULID in production, optionally with a scratch suffix).
    /// Debug builds assert these invariants; release builds skip those assertions.
    /// Unknown languages use their name as the extension, including any dots.
    pub(crate) fn new(
        host_uri: &tower_lsp_server::ls_types::Uri,
        language: &str,
        region_id: &str,
    ) -> Self {
        debug_assert!(!language.is_empty(), "language must not be empty");
        debug_assert!(!region_id.is_empty(), "region_id must not be empty");
        debug_assert!(!region_id.contains('.'), "region_id must be dot-free");

        Self {
            host_uri: host_uri.clone(),
            rendered: std::sync::OnceLock::new(),
            language: language.to_string(),
            region_id: region_id.to_string(),
        }
    }

    /// Get the region_id.
    pub(crate) fn region_id(&self) -> &str {
        &self.region_id
    }

    /// Get the language.
    pub(crate) fn language(&self) -> &str {
        &self.language
    }

    /// Convert to `ls_types::Uri`. Its string form equals
    /// [`to_uri_string`](Self::to_uri_string), except on
    /// [`validated_rendering`]'s logged last resort, which sends the host URI.
    pub(crate) fn to_lsp_uri(&self) -> tower_lsp_server::ls_types::Uri {
        self.rendering().1.clone()
    }

    /// Check if a URI string represents a virtual document.
    ///
    /// Matches the filename (not the path) against `kakehashi-virtual-uri-{region_id}.{ext}`;
    /// the distinctive prefix plus a non-empty extension avoids false positives with real
    /// files. Uses URL parsing rather than string splitting so query strings containing
    /// slashes (e.g. `?path=/foo/bar`) don't confuse filename extraction.
    pub(crate) fn is_virtual_uri(uri: &str) -> bool {
        // The filename check below compares the raw (undecoded) segment, so
        // a URI lacking the raw prefix anywhere can never match: rejecting it
        // here spares real-file locations in a large answer a full parse.
        if !uri.contains(VIRTUAL_URI_PREFIX) {
            return false;
        }
        // Parse URI using the url crate for proper RFC 3986 handling
        let Ok(url) = url::Url::parse(uri) else {
            return false;
        };

        // Extract the last path segment (filename)
        let Some(filename) = url.path_segments().and_then(|mut s| s.next_back()) else {
            return false;
        };

        // Check for {VIRTUAL_URI_PREFIX}{region_id}.{ext} pattern. Both the
        // region_id and the extension must be non-empty — a real virtual URI
        // always has both (`new` asserts a non-empty region_id), so requiring
        // them rejects degenerate shapes like `kakehashi-virtual-uri-.lua`.
        filename.starts_with(VIRTUAL_URI_PREFIX)
            && filename
                .get(VIRTUAL_URI_PREFIX.len()..)
                .and_then(|s| s.split_once('.'))
                .is_some_and(|(region_id, ext)| !region_id.is_empty() && !ext.is_empty())
    }

    /// Extract the `region_id` from a virtual-document URI string, or `None` if
    /// it isn't one. Parses the same `{prefix}{region_id}.{ext}` filename shape
    /// as [`Self::is_virtual_uri`]; `region_id`s are dot-free (a ULID in
    /// production, also scratch/test ids), so the first `.` separates the id from
    /// the extension, which may itself contain dots. Used as a cheap pre-filter
    /// when scanning open virtual documents (`DocumentTracker::resolve_virtual_uri`).
    pub(crate) fn region_id_of(uri: &str) -> Option<String> {
        let url = url::Url::parse(uri).ok()?;
        let filename = url.path_segments().and_then(|mut s| s.next_back())?;
        let (region_id, ext) = filename.strip_prefix(VIRTUAL_URI_PREFIX)?.split_once('.')?;
        // A real virtual URI always has a non-empty region_id and extension; an
        // empty region_id (`kakehashi-virtual-uri-.lua`) matches no open document.
        if region_id.is_empty() || ext.is_empty() {
            return None;
        }
        Some(region_id.to_string())
    }

    /// Marker embedded in the `region_id` of throwaway scratch documents the
    /// concatenated formatting pipeline opens per step
    /// (concatenated-formatting-pipeline Decision point 7). Shared here so the
    /// id construction (`scratch_region_id` in the formatting handler) and the
    /// notification filtering ([`Self::is_scratch_uri`]) can never drift apart.
    pub(crate) const SCRATCH_ID_MARKER: &str = "-kakehashi-scratch-";

    /// Check if a URI string identifies a pipeline *scratch* virtual document
    /// — a virtual URI whose region id carries [`Self::SCRATCH_ID_MARKER`].
    ///
    /// Scratch documents hold speculative pipeline state the editor never
    /// sees; server-initiated notifications targeting them (notably
    /// `textDocument/publishDiagnostics`) must be discarded rather than
    /// forwarded (Decision point 7).
    pub(crate) fn is_scratch_uri(uri: &str) -> bool {
        // Substring check first: it cheaply rejects nearly every non-scratch
        // URI before `region_id_of`'s URL parse. Only the region id decides:
        // the extension and host directory may carry the marker too.
        uri.contains(Self::SCRATCH_ID_MARKER)
            && Self::region_id_of(uri).is_some_and(|id| id.contains(Self::SCRATCH_ID_MARKER))
    }

    /// Recover the canonical virtual URI whose region a formatting scratch
    /// URI belongs to. The scratch suffix is `{marker}{run}-{step}` immediately
    /// before the language extension.
    pub(crate) fn canonical_uri_for_scratch(uri: &str) -> Option<String> {
        if !Self::is_scratch_uri(uri) {
            return None;
        }
        let url = url::Url::parse(uri).ok()?;
        let path = url.path();
        let filename_start = path.rfind('/').map_or(0, |slash| slash + 1);
        let filename = &path[filename_start..];
        let virtual_name = filename.strip_prefix(VIRTUAL_URI_PREFIX)?;
        let (region_id, extension) = virtual_name.split_once('.')?;
        let marker = region_id.rfind(Self::SCRATCH_ID_MARKER)?;
        let (run, step) = region_id[marker + Self::SCRATCH_ID_MARKER.len()..].split_once('-')?;
        let run_number = run.parse::<usize>().ok()?;
        let step_number = step.parse::<usize>().ok()?;
        if run_number.to_string() != run || step_number.to_string() != step {
            return None;
        }
        let canonical_path = format!(
            "{}{}{}.{}",
            &path[..filename_start],
            VIRTUAL_URI_PREFIX,
            &region_id[..marker],
            extension
        );
        Some(format!(
            "{}{}{}",
            &url[..url::Position::BeforePath],
            canonical_path,
            &url[url::Position::AfterPath..]
        ))
    }

    /// Format: `{scheme}:///{host_dir}/kakehashi-virtual-uri-{region_id}.{ext}`,
    /// preserving the host URI's scheme (file://, https://, …) and directory so
    /// downstream servers can resolve relative imports and discover project
    /// configs (pyproject.toml, tsconfig.json, …). Cannot-be-a-base host schemes
    /// (untitled:, mailto:, data:) and hosts without a usable `url` form fall
    /// back to `kakehashi:///virtual/{encoded_host}/…`.
    /// The distinctive prefix avoids real-file collisions; the ULID `region_id`
    /// gives global uniqueness and the language-derived extension lets servers
    /// like lua-language-server recognize the file type. On both paths the
    /// whole filename is percent-encoded as one segment ([`EncodedFilename`]),
    /// since unknown languages pass through as document-controlled extensions.
    pub(crate) fn to_uri_string(&self) -> String {
        self.rendering().0.clone()
    }

    /// Per-instance memo behind [`to_uri_string`](Self::to_uri_string) and
    /// [`to_lsp_uri`](Self::to_lsp_uri).
    fn rendering(&self) -> &(String, tower_lsp_server::ls_types::Uri) {
        self.rendered.get_or_init(|| {
            let filename = EncodedFilename {
                region_id: &self.region_id,
                extension: Self::language_to_extension(&self.language),
            };
            validated_rendering(
                self.render_hierarchical(&filename),
                || self.render_fallback(&filename),
                &self.host_uri,
            )
        })
    }

    /// The host-relative form, or `None` for a host without a [`HostBase`].
    fn render_hierarchical(&self, filename: &EncodedFilename<'_>) -> Option<String> {
        // The host part is identical for every region of a host document, but
        // this function runs once per `VirtualDocumentUri`, and callers such as
        // didChange build one per region per message — for a fence-heavy
        // document the repeated full URL parse was a measured tokio-side
        // hotspot (thousands of parses on the runtime). Cache it per host URI
        // (tiny map — one entry per open host document — and never stale: the
        // value is a pure function of the key). Hosts without a base
        // (untitled:, mailto:, data:, see `HostBase::parse`) cache `None`.
        static HOST_BASES: std::sync::OnceLock<dashmap::DashMap<String, Option<HostBase>>> =
            std::sync::OnceLock::new();
        // Values are pure functions of the key, so eviction never risks
        // staleness — the cap only bounds memory in sessions that touch many
        // distinct host URIs (generated/untitled churn). Clearing wholesale
        // is fine: the map refills at one parse per open host document.
        const HOST_BASES_CAP: usize = 1024;
        let bases = HOST_BASES.get_or_init(dashmap::DashMap::new);
        if let Some(hit) = bases.get(self.host_uri.as_str()) {
            return hit.as_ref().map(|base| base.render(filename));
        }
        if bases.len() >= HOST_BASES_CAP {
            bases.clear();
        }
        let computed = HostBase::parse(self.host_uri.as_str());
        let rendered = computed.as_ref().map(|base| base.render(filename));
        bases
            .entry(self.host_uri.as_str().to_string())
            .or_insert(computed);
        rendered
    }

    /// The `kakehashi:` form, for hosts without a [`HostBase`] or a rejected
    /// host-relative form: every component is percent-encoded, keeping the
    /// host URI for traceability.
    fn render_fallback(&self, filename: &EncodedFilename<'_>) -> String {
        let encoded_host = percent_encoding::utf8_percent_encode(
            self.host_uri.as_str(),
            percent_encoding::NON_ALPHANUMERIC,
        );
        format!("kakehashi:///virtual/{encoded_host}/{filename}")
    }

    /// Map language name to file extension (downstream servers like
    /// lua-language-server key off the extension to enable language features).
    ///
    /// Unknown languages fall back to the language name itself, which works where
    /// name matches extension (e.g. "zig" → ".zig", "nix" → ".nix").
    fn language_to_extension(language: &str) -> &str {
        match language {
            "python" => "py",
            "rust" => "rs",
            "javascript" => "js",
            "typescript" => "ts",
            "ruby" => "rb",
            "kotlin" => "kt",
            "haskell" => "hs",
            "ocaml" => "ml",
            "elixir" => "ex",
            "erlang" => "erl",
            "clojure" => "clj",
            "julia" => "jl",
            "markdown" => "md",
            "powershell" => "ps1",
            _ => language, // Use language name as extension
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use tower_lsp_server::ls_types::Uri;
    use url::Url;

    // Helper function to convert url::Url to tower_lsp_server::ls_types::Uri for tests
    fn url_to_uri(url: &Url) -> Uri {
        crate::lsp::lsp_impl::url_to_uri(url).expect("test URL should convert to URI")
    }

    // ==========================================================================
    // is_scratch_uri tests (concatenated-formatting-pipeline Decision point 7)
    // ==========================================================================

    #[test]
    fn is_scratch_uri_detects_pipeline_scratch_documents() {
        // The shape `scratch_region_id` produces: canonical region id plus the
        // scratch marker and run/step counters, flowed through the virtual URI.
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let scratch_id = format!("01ARZ3NDEKTSV4{}7-0", VirtualDocumentUri::SCRATCH_ID_MARKER);
        let uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", &scratch_id).to_uri_string();
        assert!(
            VirtualDocumentUri::is_scratch_uri(&uri),
            "scratch virtual URI must be detected: {uri}"
        );
    }

    #[test]
    fn canonical_uri_for_scratch_removes_only_numeric_run_step_suffix() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let canonical = VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "01ARZ3NDEKTSV4");
        let scratch_id = format!("01ARZ3NDEKTSV4{}7-2", VirtualDocumentUri::SCRATCH_ID_MARKER);
        let scratch =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", &scratch_id).to_uri_string();

        assert_eq!(
            VirtualDocumentUri::canonical_uri_for_scratch(&scratch),
            Some(canonical.to_uri_string())
        );
        assert!(
            VirtualDocumentUri::canonical_uri_for_scratch(
                "file:///project/kakehashi-virtual-uri-region-kakehashi-scratch-run-step.py"
            )
            .is_none()
        );
        assert!(
            VirtualDocumentUri::canonical_uri_for_scratch(
                "file:///project/kakehashi-virtual-uri-region-kakehashi-scratch-01-2.py"
            )
            .is_none()
        );

        let mut scratch_with_suffix = Url::parse(&scratch).unwrap();
        scratch_with_suffix.set_query(Some("version=1.2-kakehashi-scratch-note"));
        scratch_with_suffix.set_fragment(Some("part.3"));
        let mut canonical_with_suffix = Url::parse(&canonical.to_uri_string()).unwrap();
        canonical_with_suffix.set_query(scratch_with_suffix.query());
        canonical_with_suffix.set_fragment(scratch_with_suffix.fragment());
        assert_eq!(
            VirtualDocumentUri::canonical_uri_for_scratch(scratch_with_suffix.as_str()),
            Some(canonical_with_suffix.to_string())
        );

        for language in ["foo.bar", "foo bar", "foo-kakehashi-scratch-bar"] {
            for host_uri in [
                url_to_uri(&Url::parse("file:///project/doc.md").unwrap()),
                "untitled:test".parse().unwrap(),
            ] {
                let canonical = VirtualDocumentUri::new(&host_uri, language, "region");
                let scratch = VirtualDocumentUri::new(
                    &host_uri,
                    language,
                    &format!("region{}3-4", VirtualDocumentUri::SCRATCH_ID_MARKER),
                );
                let mut scratch_url = Url::parse(&scratch.to_uri_string()).unwrap();
                scratch_url.set_query(Some("version=1.2"));
                scratch_url.set_fragment(Some("part.3"));
                let mut canonical_url = Url::parse(&canonical.to_uri_string()).unwrap();
                canonical_url.set_query(scratch_url.query());
                canonical_url.set_fragment(scratch_url.fragment());
                assert_eq!(
                    VirtualDocumentUri::canonical_uri_for_scratch(scratch_url.as_str()),
                    Some(canonical_url.to_string())
                );
            }
        }
    }

    #[test]
    fn is_scratch_uri_rejects_canonical_virtual_documents() {
        // The canonical region virtual document (hover/diagnostics keep it
        // open) is NOT scratch — its notifications follow the normal rules.
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "01ARZ3NDEKTSV4")
            .to_uri_string();
        assert!(!VirtualDocumentUri::is_scratch_uri(&uri));
    }

    #[test]
    fn is_scratch_uri_rejects_real_files_even_with_marker_in_path() {
        // A real file that merely contains the marker somewhere in its name is
        // not a virtual document at all, let alone a scratch one.
        assert!(!VirtualDocumentUri::is_scratch_uri(
            "file:///project/notes-kakehashi-scratch-1.md"
        ));
        assert!(!VirtualDocumentUri::is_scratch_uri(
            "file:///project/src/main.rs"
        ));
    }

    #[test]
    fn is_scratch_uri_reads_the_marker_only_from_the_region_id() {
        // The language extension and host directory are document- or
        // user-controlled; a marker there must not hide a canonical document's
        // diagnostics.
        for (host, language) in [
            ("file:///project/doc.md", "x-kakehashi-scratch-1-2"),
            ("file:///p-kakehashi-scratch-1-2/doc.md", "lua"),
            ("untitled:Untitled-1", "x-kakehashi-scratch-1-2"),
        ] {
            let host_uri: Uri = host.parse().unwrap();
            let canonical = VirtualDocumentUri::new(&host_uri, language, "01ARZ3NDEKTSV4");
            assert!(
                !VirtualDocumentUri::is_scratch_uri(&canonical.to_uri_string()),
                "{}",
                canonical.to_uri_string()
            );
        }
    }

    // ==========================================================================
    // to_uri_string tests
    // ==========================================================================

    #[test]
    fn to_uri_string_uses_host_directory() {
        let host_uri = Url::parse("file:///project/docs/README.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "01ARZ3NDEKTSV4");

        let uri_string = virtual_uri.to_uri_string();

        // Should be in same directory as host, with kakehashi-virtual-uri- prefix
        assert!(
            uri_string.starts_with("file:///project/docs/kakehashi-virtual-uri-"),
            "URI should be in host directory with kakehashi-virtual-uri- prefix: {}",
            uri_string
        );
        assert!(
            uri_string.ends_with(".lua"),
            "URI should have .lua extension: {}",
            uri_string
        );
        // Verify full format
        assert_eq!(
            uri_string, "file:///project/docs/kakehashi-virtual-uri-01ARZ3NDEKTSV4.lua",
            "URI should follow format: file:///<host_dir>/kakehashi-virtual-uri-<region_id>.<ext>"
        );
    }

    #[test]
    fn to_uri_string_root_level_host() {
        let host_uri = Url::parse("file:///README.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "REGION123");

        let uri_string = virtual_uri.to_uri_string();

        assert_eq!(
            uri_string, "file:///kakehashi-virtual-uri-REGION123.py",
            "Root-level host should produce root-level virtual URI"
        );
    }

    #[test]
    fn to_uri_string_preserves_https_scheme() {
        // https:// URIs should preserve scheme and path structure
        let host_uri = Url::parse("https://example.com/path/to/file.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "REGION1");

        let uri_string = virtual_uri.to_uri_string();

        assert!(
            uri_string.starts_with("https://example.com/path/to/kakehashi-virtual-uri-"),
            "https:// URI should preserve scheme and host: {}",
            uri_string
        );
        assert!(
            uri_string.ends_with(".lua"),
            "https:// URI should have language extension: {}",
            uri_string
        );
    }

    #[test]
    fn to_uri_string_preserves_custom_scheme_with_authority() {
        // Custom schemes with authority (special:///) should work like file://
        let host_uri: Uri = "special:///path/to/file.md".parse().unwrap();
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "python", "REGION2");

        let uri_string = virtual_uri.to_uri_string();

        assert!(
            uri_string.starts_with("special:///path/to/kakehashi-virtual-uri-"),
            "Custom scheme with authority should preserve scheme: {}",
            uri_string
        );
        assert!(
            uri_string.ends_with(".py"),
            "Custom scheme URI should have language extension: {}",
            uri_string
        );
    }

    #[test]
    fn to_uri_string_preserves_vscode_notebook_cell_scheme() {
        // vscode-notebook-cell:// is used by VSCode for notebook cells
        let host_uri: Uri = "vscode-notebook-cell://authority/path/to/notebook.ipynb#cell-id"
            .parse()
            .unwrap();
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "python", "REGION3");

        let uri_string = virtual_uri.to_uri_string();

        assert!(
            uri_string
                .starts_with("vscode-notebook-cell://authority/path/to/kakehashi-virtual-uri-"),
            "vscode-notebook-cell:// should preserve scheme and authority: {}",
            uri_string
        );
        // The host fragment follows the filename, so the URI ends with ".py#cell-id"
        assert!(
            uri_string.contains(".py"),
            "vscode-notebook-cell:// URI should have language extension: {}",
            uri_string
        );
        // Verify the fragment is preserved (HostBase keeps what follows the path)
        assert!(
            uri_string.ends_with("#cell-id"),
            "Fragment should be preserved: {}",
            uri_string
        );
    }

    #[test]
    fn to_uri_string_preserves_percent_encoding_in_path() {
        let host_uri = Url::parse("file:///my%20project/docs/file.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "REGION1");

        let uri_string = virtual_uri.to_uri_string();

        assert!(
            uri_string.starts_with("file:///my%20project/docs/kakehashi-virtual-uri-"),
            "URI should preserve percent-encoding in path: {}",
            uri_string
        );
    }

    #[test]
    fn includes_language_extension() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "region-0");

        let uri_string = virtual_uri.to_uri_string();
        assert!(
            uri_string.ends_with(".lua"),
            "URI should have .lua extension: {}",
            uri_string
        );
    }

    #[test]
    fn region_id_accessor_returns_stored_value() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "01ARZ3NDEKTSV4RRFFQ69G5FAV");

        assert_eq!(virtual_uri.region_id(), "01ARZ3NDEKTSV4RRFFQ69G5FAV");
    }

    #[test]
    fn language_accessor_returns_stored_value() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "region-0");

        assert_eq!(virtual_uri.language(), "python");
    }

    #[test]
    fn percent_encodes_special_characters_in_region_id() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        // Test with characters that need encoding: slash, question mark
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "region/0?test");

        let uri_string = virtual_uri.to_uri_string();
        // "/" should be encoded as %2F, "?" should be encoded as %3F
        assert!(
            uri_string.contains("region%2F0%3Ftest"),
            "Special characters should be percent-encoded: {}",
            uri_string
        );
    }

    #[test]
    fn preserves_alphanumeric_and_safe_chars_in_region_id() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        // Unreserved characters except the dot, which separates the extension.
        let virtual_uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "ABC-xyz_123-test~v2");

        let uri_string = virtual_uri.to_uri_string();
        assert!(
            uri_string.contains("ABC-xyz_123-test~v2.lua"),
            "Unreserved characters should not be encoded: {}",
            uri_string
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "region_id must be dot-free")]
    fn panics_on_dotted_region_id_in_debug() {
        let host: Uri = "file:///project/doc.md".parse().unwrap();
        VirtualDocumentUri::new(&host, "lua", "region.part");
    }

    #[test]
    fn same_inputs_produce_same_output() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let uri1 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "region-0");
        let uri2 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "region-0");

        assert_eq!(
            uri1.to_uri_string(),
            uri2.to_uri_string(),
            "Same inputs should produce deterministic output"
        );
    }

    #[test]
    fn different_region_ids_produce_different_uris() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let uri1 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "region-0");
        let uri2 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "region-1");

        assert_ne!(
            uri1.to_uri_string(),
            uri2.to_uri_string(),
            "Different region_ids should produce different URIs"
        );
    }

    #[test]
    fn different_languages_produce_different_extensions() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let lua_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "region-0");
        let python_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "region-0");

        assert!(lua_uri.to_uri_string().ends_with(".lua"));
        assert!(python_uri.to_uri_string().ends_with(".py"));
    }

    #[test]
    fn language_to_extension_maps_common_languages() {
        // Test a representative sample of the supported languages
        let test_cases = [
            ("lua", "lua"),
            ("python", "py"),
            ("rust", "rs"),
            ("javascript", "js"),
            ("typescript", "ts"),
            ("go", "go"),
            ("c", "c"),
            ("cpp", "cpp"),
            ("java", "java"),
            ("ruby", "rb"),
            ("bash", "bash"),
            ("sh", "sh"),
        ];

        let host_uri = Url::parse("file:///project/doc.md").unwrap();

        for (language, expected_ext) in test_cases {
            let uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), language, "region-0");
            let uri_string = uri.to_uri_string();
            assert!(
                uri_string.ends_with(&format!(".{}", expected_ext)),
                "Language '{}' should produce extension '{}', got: {}",
                language,
                expected_ext,
                uri_string
            );
        }
    }

    #[test]
    fn language_to_extension_uses_language_name_for_unknown() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();

        // Unknown languages should use the language name as extension
        let unknown_cases = ["zig", "nix", "foobar"];

        for language in unknown_cases {
            let uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), language, "region-0");
            let uri_string = uri.to_uri_string();
            assert!(
                uri_string.ends_with(&format!(".{}", language)),
                "Unknown language '{}' should use itself as extension, got: {}",
                language,
                uri_string
            );
        }
    }

    #[test]
    fn same_region_id_in_same_directory_produces_identical_uri() {
        // VirtualDocumentUri uses only the directory from host_uri, not the filename.
        // This test verifies URI generation is deterministic: identical (directory,
        // language, region_id) inputs produce identical output, regardless of which
        // host document they came from.
        //
        // Note: In practice, region_ids are ULIDs unique per (host_uri, position_key),
        // so two different hosts would never share a region_id. This tests the
        // struct's deterministic behavior in isolation.
        let host1 = Url::parse("file:///project/doc1.md").unwrap();
        let host2 = Url::parse("file:///project/doc2.md").unwrap();
        let uri1 = VirtualDocumentUri::new(&url_to_uri(&host1), "lua", "region-0");
        let uri2 = VirtualDocumentUri::new(&url_to_uri(&host2), "lua", "region-0");

        assert_eq!(
            uri1.to_uri_string(),
            uri2.to_uri_string(),
            "Same (directory, language, region_id) should produce identical URI"
        );
    }

    #[test]
    fn different_directories_produce_different_virtual_uris() {
        let host1 = Url::parse("file:///project/dir1/doc.md").unwrap();
        let host2 = Url::parse("file:///project/dir2/doc.md").unwrap();
        let uri1 = VirtualDocumentUri::new(&url_to_uri(&host1), "lua", "region-0");
        let uri2 = VirtualDocumentUri::new(&url_to_uri(&host2), "lua", "region-0");

        assert_ne!(
            uri1.to_uri_string(),
            uri2.to_uri_string(),
            "Different host directories should produce different virtual URIs"
        );
    }

    #[test]
    fn equality_checks_all_fields() {
        let host1 = Url::parse("file:///project/doc1.md").unwrap();
        let host2 = Url::parse("file:///project/doc2.md").unwrap();

        let uri1 = VirtualDocumentUri::new(&url_to_uri(&host1), "lua", "region-0");
        let uri2 = VirtualDocumentUri::new(&url_to_uri(&host1), "lua", "region-0");
        let uri3 = VirtualDocumentUri::new(&url_to_uri(&host2), "lua", "region-0");
        let uri4 = VirtualDocumentUri::new(&url_to_uri(&host1), "python", "region-0");
        let uri5 = VirtualDocumentUri::new(&url_to_uri(&host1), "lua", "region-1");

        assert_eq!(uri1, uri2, "Same fields should be equal");
        assert_ne!(uri1, uri3, "Different host_uri should not be equal");
        assert_ne!(uri1, uri4, "Different language should not be equal");
        assert_ne!(uri1, uri5, "Different region_id should not be equal");
    }

    #[test]
    #[should_panic(expected = "language must not be empty")]
    #[cfg(debug_assertions)]
    fn panics_on_empty_language_in_debug() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let _ = VirtualDocumentUri::new(&url_to_uri(&host_uri), "", "region-0");
    }

    #[test]
    #[should_panic(expected = "region_id must not be empty")]
    #[cfg(debug_assertions)]
    fn panics_on_empty_region_id_in_debug() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let _ = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "");
    }

    #[test]
    fn to_uri_string_contains_region_id_in_filename() {
        // Verify that the region_id appears in the URI
        // Format: kakehashi-virtual-uri-{region_id}.{ext}
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let region_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", region_id);

        let uri_string = virtual_uri.to_uri_string();

        // Extract filename from the URI path
        let filename = uri_string.rsplit('/').next().unwrap();
        // Filename format: kakehashi-virtual-uri-{region_id}.{ext}
        // Remove kakehashi-virtual-uri- prefix and .ext suffix
        let without_prefix = filename.strip_prefix("kakehashi-virtual-uri-").unwrap();
        let extracted_id = without_prefix
            .rsplit_once('.')
            .map(|(name, _)| name)
            .unwrap();

        assert_eq!(
            extracted_id, region_id,
            "Region ID should be extractable from URI"
        );
    }

    #[test]
    fn to_uri_string_produces_valid_uri() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "region-0");

        let uri_string = virtual_uri.to_uri_string();

        // Verify the output is a valid URL
        let parsed = Url::parse(&uri_string);
        assert!(
            parsed.is_ok(),
            "to_uri_string() should produce a valid URL: {}",
            uri_string
        );

        let parsed = parsed.unwrap();
        assert_eq!(parsed.scheme(), "file");
        // Path should be in host directory with kakehashi-virtual-uri- prefix filename
        let filename = parsed.path().rsplit('/').next().unwrap();
        assert!(
            filename.starts_with("kakehashi-virtual-uri-"),
            "Filename should start with kakehashi-virtual-uri-: {}",
            filename
        );
    }

    // ==========================================================================
    // is_virtual_uri tests
    // ==========================================================================

    #[rstest]
    // Detects valid virtual URIs
    #[case::new_format_lua("file:///project/kakehashi-virtual-uri-01ARZ3NDEK.lua", true)]
    #[case::new_format_py("file:///project/docs/kakehashi-virtual-uri-REGION123.py", true)]
    #[case::new_format_root("file:///kakehashi-virtual-uri-01JPMQ8ZYYQA.txt", true)]
    #[case::percent_encoded_region("file:///project/kakehashi-virtual-uri-region%2F0.lua", true)]
    #[case::with_query_string("file:///project/kakehashi-virtual-uri-REGION.lua?query=value", true)]
    #[case::with_fragment("file:///project/kakehashi-virtual-uri-REGION.lua#section", true)]
    #[case::with_query_and_fragment(
        "file:///project/kakehashi-virtual-uri-REGION.lua?query=value#section",
        true
    )]
    #[case::query_with_slash(
        "file:///project/kakehashi-virtual-uri-REGION.lua?path=/foo/bar",
        true
    )]
    #[case::percent_encoded_slash_in_filename(
        "file:///project/kakehashi-virtual-uri-region%2Fsubregion.lua",
        true
    )]
    // Region ids are dot-free, so the first dot starts the extension
    #[case::dotted_extension_ending_in_dot("file:///project/kakehashi-virtual-uri-R.foo.", true)]
    #[case::empty_region_before_dotted_extension(
        "file:///project/kakehashi-virtual-uri-.foo.bar",
        false
    )]
    // Rejects real URIs and malformed input
    #[case::real_lua_file("file:///home/user/project/main.lua", false)]
    #[case::real_py_file("file:///C:/Users/dev/code.py", false)]
    #[case::untitled_scheme("untitled:Untitled-1", false)]
    #[case::kakehashi_in_dir("file:///home/.kakehashi/config.lua", false)]
    #[case::kakehashi_prefix_no_virtual("file:///project/kakehashi.config.lua", false)]
    #[case::no_extension("file:///project/kakehashi-virtual-uri-lua", false)]
    #[case::empty_extension("file:///project/kakehashi-virtual-uri-R.", false)]
    #[case::empty_region_id("file:///project/kakehashi-virtual-uri-.lua", false)]
    #[case::not_a_url("not a url", false)]
    #[case::empty_string("", false)]
    #[case::missing_scheme("://missing-scheme", false)]
    fn is_virtual_uri(#[case] uri: &str, #[case] expected: bool) {
        assert_eq!(VirtualDocumentUri::is_virtual_uri(uri), expected);
        // `is_scratch_uri` recognizes through `region_id_of`, so both parsers
        // must accept exactly the same shapes.
        assert_eq!(VirtualDocumentUri::region_id_of(uri).is_some(), expected);
    }

    // ==========================================================================
    // cannot-be-a-base URI fallback tests
    // ==========================================================================

    #[test]
    fn to_uri_string_falls_back_to_kakehashi_scheme_for_cannot_be_a_base_uri() {
        // "untitled:Untitled-1" is a cannot-be-a-base URI (no authority, opaque path)
        // These are used by VSCode for unsaved files
        let host_uri: Uri = "untitled:Untitled-1".parse().unwrap();
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "lua", "REGION123");

        let uri_string = virtual_uri.to_uri_string();

        // The host is encoded with NON_ALPHANUMERIC, so its `-` is escaped too.
        assert_eq!(
            uri_string,
            "kakehashi:///virtual/untitled%3AUntitled%2D1/kakehashi-virtual-uri-REGION123.lua"
        );
        // Should use kakehashi:// scheme as fallback
        assert!(
            uri_string.starts_with("kakehashi:///virtual/"),
            "Cannot-be-a-base URI should fall back to kakehashi:// scheme: {}",
            uri_string
        );
        // Should contain encoded host URI for traceability
        assert!(
            uri_string.contains("untitled"),
            "Fallback URI should contain encoded host URI: {}",
            uri_string
        );
        // Should end with proper extension
        assert!(
            uri_string.ends_with(".lua"),
            "Fallback URI should have language extension: {}",
            uri_string
        );
        // Should contain the virtual filename with region_id
        assert!(
            uri_string.contains("kakehashi-virtual-uri-REGION123"),
            "Fallback URI should contain virtual filename: {}",
            uri_string
        );
    }

    #[test]
    fn to_uri_string_fallback_produces_valid_uri() {
        let host_uri: Uri = "untitled:Untitled-1".parse().unwrap();
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "python", "REGION456");

        let uri_string = virtual_uri.to_uri_string();

        // Verify the output is a valid URL that can be parsed
        let parsed = Url::parse(&uri_string);
        assert!(
            parsed.is_ok(),
            "Fallback URI should be a valid URL: {}",
            uri_string
        );

        let parsed = parsed.unwrap();
        assert_eq!(parsed.scheme(), "kakehashi");
    }

    #[test]
    fn to_uri_string_fallback_is_detected_as_virtual_uri() {
        let host_uri: Uri = "untitled:Untitled-1".parse().unwrap();
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "lua", "REGION789");

        let uri_string = virtual_uri.to_uri_string();

        // The fallback URI should still be detected by is_virtual_uri
        assert!(
            VirtualDocumentUri::is_virtual_uri(&uri_string),
            "Fallback URI should be detected as virtual: {}",
            uri_string
        );
    }

    #[test]
    fn fallback_encodes_filename_as_one_path_segment() {
        for host in [
            "untitled:Untitled-1",
            "mailto:test@example.com",
            "data:text/plain,test",
        ] {
            let host_uri: Uri = host.parse().unwrap();
            for language in ["../../evil", "foo.bar", "x/y?z#p%é \\end\n"] {
                for region in ["region", "region-kakehashi-scratch-7-0"] {
                    let virtual_uri = VirtualDocumentUri::new(&host_uri, language, region);
                    let rendered = virtual_uri.to_uri_string();
                    let parsed = Url::parse(&rendered).unwrap();
                    let segments: Vec<_> = parsed.path_segments().unwrap().collect();
                    assert_eq!(segments.len(), 3, "{rendered}");
                    assert_eq!(
                        percent_encoding::percent_decode_str(segments[2])
                            .decode_utf8()
                            .unwrap(),
                        format!("{VIRTUAL_URI_PREFIX}{region}.{language}")
                    );
                    assert!(parsed.query().is_none(), "{rendered}");
                    assert!(parsed.fragment().is_none(), "{rendered}");
                    assert!(VirtualDocumentUri::is_virtual_uri(&rendered));
                    assert_eq!(
                        VirtualDocumentUri::region_id_of(&rendered).as_deref(),
                        Some(region)
                    );
                    assert_eq!(virtual_uri.to_lsp_uri().as_str(), rendered);
                    assert_eq!(
                        VirtualDocumentUri::is_scratch_uri(&rendered),
                        region != "region"
                    );
                    if region != "region" {
                        assert_eq!(
                            VirtualDocumentUri::canonical_uri_for_scratch(&rendered),
                            Some(
                                VirtualDocumentUri::new(&host_uri, language, "region")
                                    .to_uri_string()
                            )
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn normal_path_encodes_characters_ls_types_rejects() {
        // `PathSegmentsMut::push` left these literal, so `to_lsp_uri` fell back
        // to the host URI and the region aliased its host document downstream;
        // it also dropped tabs and newlines, which could empty the extension.
        // Full strings: the kakehashi: form would also end with the filename.
        for (host, language, expected) in [
            (
                "file:///p/doc.md",
                "a|b",
                "file:///p/kakehashi-virtual-uri-R.a%7Cb",
            ),
            (
                "file:///p/doc.md",
                "a[b]^",
                "file:///p/kakehashi-virtual-uri-R.a%5Bb%5D%5E",
            ),
            (
                "git:/p/doc.md",
                "a\\b",
                "git:/p/kakehashi-virtual-uri-R.a%5Cb",
            ),
            (
                "file:///doc.md",
                "\t",
                "file:///kakehashi-virtual-uri-R.%09",
            ),
        ] {
            let host_uri: Uri = host.parse().unwrap();
            let virtual_uri = VirtualDocumentUri::new(&host_uri, language, "R");
            let rendered = virtual_uri.to_uri_string();
            assert_eq!(rendered, expected);
            assert_eq!(virtual_uri.to_lsp_uri().as_str(), rendered);
        }
    }

    #[test]
    fn host_base_rejects_hosts_url_reserializes_invalidly() {
        // `url` decodes `%7B` in the authority to `{`, which `ls_types::Uri`
        // rejects: such a host has no usable host-relative form.
        let host: Uri = "file://h%7B/p/doc.md".parse().unwrap();
        assert!(url::Url::parse(host.as_str()).is_ok());
        assert!(HostBase::parse(host.as_str()).is_none());

        let rendered = VirtualDocumentUri::new(&host, "lua", "R").to_uri_string();
        assert!(rendered.starts_with("kakehashi:///virtual/"), "{rendered}");
    }

    #[test]
    fn validated_rendering_prefers_the_kakehashi_form_over_an_invalid_candidate() {
        let host: Uri = "file:///p/doc.md".parse().unwrap();
        // Any valid URI stands in for the closure's output.
        let fallback = "kakehashi:///virtual/host/kakehashi-virtual-uri-R.lua";

        let (rendered, uri) =
            validated_rendering(Some("file:///p/a|b".to_string()), || fallback.into(), &host);

        assert_eq!(rendered, fallback);
        assert_eq!(uri.as_str(), fallback);
    }

    #[test]
    fn validated_rendering_keeps_a_unique_identity_when_no_tier_parses() {
        let host: Uri = "file:///p/doc.md".parse().unwrap();

        let (rendered, uri) = validated_rendering(
            Some("file:///p/a|b".to_string()),
            || "kakehashi:///virtual/a|b".into(),
            &host,
        );

        assert_eq!(rendered, "kakehashi:///virtual/a|b");
        assert_eq!(uri, host);
    }

    #[test]
    fn region_id_of_round_trips_to_uri_string() {
        // Standard (file://) form and the cannot-be-a-base fallback form both
        // recover the region_id.
        for host in ["file:///project/doc.md", "untitled:Untitled-1"] {
            let host_uri: Uri = host.parse().unwrap();
            let uri = VirtualDocumentUri::new(&host_uri, "lua", "01ARZ3NDEKTSV4RRFFQ69G5FAV");
            assert_eq!(
                VirtualDocumentUri::region_id_of(&uri.to_uri_string()).as_deref(),
                Some("01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                "round-trip region_id for host {host}"
            );
        }

        // Non-virtual URIs yield None.
        assert_eq!(
            VirtualDocumentUri::region_id_of("file:///project/main.rs"),
            None
        );

        // A virtual-shaped filename with an empty region_id is rejected (a real
        // virtual URI always has a non-empty region_id).
        assert_eq!(
            VirtualDocumentUri::region_id_of("file:///project/kakehashi-virtual-uri-.lua"),
            None
        );
    }
}

#[cfg(test)]
mod properties {
    use super::*;
    use proptest::prelude::*;
    use tower_lsp_server::ls_types::Uri;

    /// Host shapes covering the render paths and the host parts `Url` may
    /// re-serialize: root, drive letter, empty and escaped segments,
    /// userinfo/port/query, IPv6, empty path, fragment, escaped authority,
    /// non-special, cannot-be-a-base, re-serialized invalidly, and rejected
    /// by `url`.
    const HOSTS: &[&str] = &[
        "file:///doc.md",
        "file:///project/docs/doc.md",
        "file:///C:/x/doc.md",
        "file:///a//doc.md",
        "file:///a%2Fb/doc.md",
        "file://h%7B/p/doc.md",
        "https://h:99999/p/doc.md",
        "https://u:p@h:8080/p/doc.md?q=1",
        "http://[::1]/p/doc.md",
        "git:/x/doc.md",
        "foo://h",
        "vscode-notebook-cell://a/p.ipynb#W1",
        "vscode-remote://ssh-remote%2Bh/p/doc.md",
        "vscode-vfs://github/o/r/doc.md",
        "untitled:Untitled-1",
        "mailto:test@example.com",
        "data:text/plain,test",
    ];

    fn host() -> impl Strategy<Value = Uri> {
        proptest::sample::select(HOSTS).prop_map(|host| host.parse().unwrap())
    }

    /// Document-controlled language names: arbitrary Unicode (controls
    /// included), printable ASCII, and only URI delimiters and controls.
    fn language() -> impl Strategy<Value = String> {
        prop_oneof![
            any::<String>(),
            "[ -~\t\n]{1,12}",
            "[\\\\|^\\[\\]%?#/.:@!$&'()*+,;= \t\n]{1,12}",
        ]
        .prop_filter("language must be non-empty", |language| {
            !language.is_empty()
        })
    }

    /// Dot-free region ids, as `VirtualDocumentUri::new` requires.
    fn region_id() -> impl Strategy<Value = String> {
        "[A-Za-z0-9_~-]{1,26}"
    }

    fn rendered_segment(rendered: &str) -> String {
        let url = url::Url::parse(rendered).unwrap();
        url.path_segments()
            .unwrap()
            .next_back()
            .unwrap()
            .to_string()
    }

    fn last_segment(rendered: &str) -> String {
        let url = url::Url::parse(rendered).unwrap();
        let segment = url.path_segments().unwrap().next_back().unwrap();
        percent_encoding::percent_decode_str(segment)
            .decode_utf8()
            .unwrap()
            .into_owned()
    }

    proptest! {
        #[test]
        fn rendered_uri_is_a_valid_virtual_identity(
            host in host(),
            language in language(),
            region in region_id(),
        ) {
            let virtual_uri = VirtualDocumentUri::new(&host, &language, &region);
            let rendered = virtual_uri.to_uri_string();

            let lsp_uri = virtual_uri.to_lsp_uri();
            prop_assert_eq!(lsp_uri.as_str(), rendered.as_str());
            prop_assert_ne!(rendered.as_str(), host.as_str());
            prop_assert!(VirtualDocumentUri::is_virtual_uri(&rendered));
            prop_assert_eq!(
                VirtualDocumentUri::region_id_of(&rendered),
                Some(region.clone())
            );
            let extension = VirtualDocumentUri::language_to_extension(&language);
            prop_assert_eq!(
                last_segment(&rendered),
                format!("{VIRTUAL_URI_PREFIX}{region}.{extension}")
            );
            // Characters a path segment may carry literally (RFC 3986 `pchar`)
            // stay literal, so every escape stands for some other byte.
            let raw_segment = rendered_segment(&rendered);
            for escape in raw_segment.split('%').skip(1) {
                let byte = u8::from_str_radix(&escape[..2], 16).unwrap();
                prop_assert!(
                    !(byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&byte)),
                    "{} encodes pchar {:?}",
                    raw_segment,
                    byte as char
                );
            }

            let rendered_url = url::Url::parse(&rendered).unwrap();
            let host_url = url::Url::parse(host.as_str())
                .ok()
                .filter(|url| !url.cannot_be_a_base())
                .filter(|url| Uri::from_str(url.as_str()).is_ok());
            match &host_url {
                // Same scheme, authority and directory, byte for byte.
                Some(host_url) => {
                    prop_assert_eq!(
                        &rendered_url[..url::Position::BeforePath],
                        &host_url[..url::Position::BeforePath]
                    );
                    let directory = |path: &str| {
                        path.rfind('/').map_or(String::new(), |slash| path[..slash].to_string())
                    };
                    prop_assert_eq!(
                        directory(rendered_url.path()),
                        directory(host_url.path())
                    );
                }
                None => prop_assert!(rendered.starts_with("kakehashi:///virtual/")),
            }
            prop_assert_eq!(
                rendered_url.query(),
                host_url.as_ref().and_then(url::Url::query)
            );
            prop_assert_eq!(
                rendered_url.fragment(),
                host_url.as_ref().and_then(url::Url::fragment)
            );
        }

        #[test]
        fn output_matches_origin_main_wherever_main_was_valid(
            host in host(),
            language in language(),
            region in region_id(),
        ) {
            // The previous renderer: `PathSegmentsMut::push` of the raw
            // filename. It dropped tabs and newlines, so skip those inputs.
            prop_assume!(!language.contains(['\t', '\n', '\r']));
            let Some(mut url) = url::Url::parse(host.as_str())
                .ok()
                .filter(|url| !url.cannot_be_a_base())
            else {
                return Ok(());
            };
            let extension = VirtualDocumentUri::language_to_extension(&language);
            url.path_segments_mut()
                .unwrap()
                .pop()
                .push(&format!("{VIRTUAL_URI_PREFIX}{region}.{extension}"));
            let previous = url.to_string();
            // Only where the previous string was a valid LSP URI: servers may
            // hold it, and any re-encoding would change what they compare.
            prop_assume!(Uri::from_str(&previous).is_ok());
            prop_assert_eq!(
                VirtualDocumentUri::new(&host, &language, &region).to_uri_string(),
                previous
            );
        }

        #[test]
        fn host_base_splice_equals_url_set_path(
            host in host(),
            language in language(),
            region in region_id(),
        ) {
            let Some(base) = HostBase::parse(host.as_str()) else {
                return Ok(());
            };
            let filename = EncodedFilename {
                region_id: &region,
                extension: VirtualDocumentUri::language_to_extension(&language),
            };
            let mut url = url::Url::parse(host.as_str()).unwrap();
            let directory = url.path().rfind('/').map_or("", |slash| &url.path()[..slash]);
            let path = format!("{directory}/{filename}");
            url.set_path(&path);
            prop_assert_eq!(base.render(&filename), url.to_string());
        }

        #[test]
        fn scratch_uri_maps_back_to_its_canonical_uri(
            host in host(),
            language in language(),
            region in region_id(),
            run in 0usize..100,
            step in 0usize..100,
        ) {
            let scratch_region =
                format!("{region}{}{run}-{step}", VirtualDocumentUri::SCRATCH_ID_MARKER);
            let scratch = VirtualDocumentUri::new(&host, &language, &scratch_region);
            let canonical = VirtualDocumentUri::new(&host, &language, &region);

            prop_assert!(VirtualDocumentUri::is_scratch_uri(&scratch.to_uri_string()));
            prop_assert!(!VirtualDocumentUri::is_scratch_uri(&canonical.to_uri_string()));
            prop_assert_eq!(
                VirtualDocumentUri::canonical_uri_for_scratch(&scratch.to_uri_string()),
                Some(canonical.to_uri_string())
            );
        }

        #[test]
        fn distinct_extensions_render_distinct_uris(
            host in host(),
            first in language(),
            second in language(),
            region in region_id(),
        ) {
            prop_assume!(
                VirtualDocumentUri::language_to_extension(&first)
                    != VirtualDocumentUri::language_to_extension(&second)
            );
            prop_assert_ne!(
                VirtualDocumentUri::new(&host, &first, &region).to_uri_string(),
                VirtualDocumentUri::new(&host, &second, &region).to_uri_string()
            );
        }
    }
}
