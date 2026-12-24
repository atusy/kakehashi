//! Async connection to downstream language server processes via stdio.
//!
//! Reader and writer are separated so the reader can move to a dedicated
//! Reader Task (ls-bridge-message-ordering) for non-blocking response routing.

use std::io;
use std::process::Stdio;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

/// Writer handle for sending LSP messages to downstream language server.
///
/// Wraps `ChildStdin` to provide LSP message framing (Content-Length header).
pub(crate) struct BridgeWriter {
    stdin: ChildStdin,
}

impl BridgeWriter {
    /// Write a JSON-RPC message to the downstream language server.
    ///
    /// Formats with the LSP `Content-Length: <length>\r\n\r\n<json>` framing.
    pub(crate) async fn write_message(
        &mut self,
        message: &impl serde::Serialize,
    ) -> io::Result<()> {
        let body = serde_json::to_string(message)?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());

        self.stdin.write_all(header.as_bytes()).await?;
        self.stdin.write_all(body.as_bytes()).await?;
        self.stdin.flush().await?;

        Ok(())
    }
}

/// Longest stray line quoted back in a framing error.
const STRAY_LINE_MAX_QUOTE_BYTES: usize = 300;

/// tokio's `BufReader` default capacity, and so the point above which reading a
/// body remainder directly beats staging it through that buffer.
const BUF_READER_CAPACITY: usize = 8 * 1024;

/// Longest single header line accepted from a downstream server.
///
/// LSP headers are `Content-Length: <digits>` and `Content-Type: <mime>`, so
/// anything past a few dozen bytes is already slack; kilobytes is pure margin.
/// The bound exists because the line buffer is the one place a peer can grow
/// memory without ever completing a frame — it is charged as bytes arrive, not
/// once a newline finally does.
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;

/// Longest header block (all lines of one frame together) accepted from a
/// downstream server.
///
/// What this bounds is progress, not memory: a completed line is taken out of
/// the buffer, so unboundedly many well-formed short lines cost nothing to
/// hold — they simply never end the block, and the read loop spins forever
/// without ever yielding a message. The liveness timer cannot rescue it,
/// since that only runs while requests are pending, so an idle connection
/// would hang indefinitely.
///
/// The client-facing reader trips its own header scan at 64 KiB
/// (`wire_repair::MAX_HEADER_BYTES`, checked after a read that appends up to
/// a 64 KiB chunk, so its effective ceiling is about twice that). Downstream
/// traffic is kakehashi's own protocol surface rather than an arbitrary
/// editor's, so it can afford to be stricter.
const MAX_HEADER_BLOCK_BYTES: usize = 32 * 1024;

/// Largest `Content-Length` accepted from a downstream server.
///
/// This refuses an absurd declaration early and cheaply, before anything
/// tries to satisfy it; a declaration that merely turns out to be too large
/// for the heap is the allocation's problem, and it reserves fallibly. So the
/// value is set far above anything a working
/// server sends rather than at a defensible working-set size: real payloads
/// (whole-document semantic tokens, a workspace diagnostics burst, a large
/// completion list) reach into the megabytes, so this leaves roughly two
/// orders of magnitude of headroom and trips only on a peer that is already
/// malfunctioning. Deliberately not tuned to observed traffic — tightening
/// it toward real payload sizes would turn a runaway-peer guard into a
/// working-set limit that a legitimately large workspace could meet. A
/// configuration knob can follow if one ever does.
const MAX_CONTENT_LENGTH_BYTES: usize = 256 * 1024 * 1024;

/// A body remainder large enough to read straight from the source.
struct LargeBodyRead<'a> {
    /// Bytes this frame still owes — the cap that keeps the read inside it.
    remaining: u64,
    buf: &'a mut Vec<u8>,
}

/// How far into the current frame the parser has got.
///
/// This lives in `BridgeReader` rather than in `read_message_bytes`'s locals so
/// that a *cancelled* read resumes where it stopped. The reader task awaits
/// `read_message` as one branch of a `tokio::select!` (see
/// `actor/reader.rs`), so every other branch that completes first — a liveness
/// tick, a pending-count wake-up — drops the read future mid-frame. Keeping the
/// progress here is what makes that drop harmless.
#[derive(Default)]
struct FrameParseState {
    /// Header line accumulated so far, still waiting for its newline.
    line: Vec<u8>,
    /// Every header byte of this frame, across lines. `line` is emptied as each
    /// line completes, so it cannot carry the block's running total itself.
    header_bytes: usize,
    content_length: Option<usize>,
    /// First non-`Content-Length` header line, quoted as evidence if the block
    /// turns out to have no `Content-Length` at all — when a downstream prints
    /// an error to STDOUT (observed: basedpyright), the frame that trips over it
    /// is the only place that crash reason is still readable.
    stray_line: Option<String>,
    /// Any byte of this frame consumed, so EOF now means a truncated frame
    /// rather than an idle downstream closing cleanly between messages.
    started: bool,
    /// Body bytes accumulated once the header block ended.
    body: Option<Vec<u8>>,
}

/// Reader handle for receiving LSP messages from downstream language server.
///
/// Wraps `BufReader<ChildStdout>` to provide LSP message parsing. Used by the
/// Reader Task (ls-bridge-message-ordering) for non-blocking response routing via ResponseRouter.
///
/// The source is generic only so tests can drive the framing state machine over
/// an in-memory pipe: cancellation points are then exact instead of racing a
/// child process's spawn latency. Production always uses the default.
pub(crate) struct BridgeReader<R = ChildStdout> {
    stdout: BufReader<R>,
    frame: FrameParseState,
}

impl<R: AsyncRead + Unpin> BridgeReader<R> {
    /// Create a new BridgeReader from a byte source (a `ChildStdout` in production).
    pub(crate) fn new(stdout: R) -> Self {
        Self {
            stdout: BufReader::new(stdout),
            frame: FrameParseState::default(),
        }
    }
}

impl FrameParseState {
    /// Take as much of `available` as this frame can use, returning how many
    /// bytes were consumed. Never consumes bytes belonging to the next frame.
    ///
    /// The count is returned even when parsing fails, so the caller can consume
    /// the offending bytes before propagating: a parser that errors *and* leaves
    /// its input in the buffer can never advance past a bad line.
    fn absorb(&mut self, available: &[u8]) -> (usize, io::Result<()>) {
        self.started = true;

        // Body phase: take only what this frame still owes.
        if let Some(body) = self.body.as_mut() {
            // `body` is opened only once Content-Length is known, so this cannot
            // fail. Reading the length via the same `if let` would silently fall
            // through to the header phase and parse body bytes as headers.
            let length = self
                .content_length
                .expect("a body is only opened once Content-Length is known");
            let take = (length - body.len()).min(available.len());
            body.extend_from_slice(&available[..take]);
            return (take, Ok(()));
        }

        // Header phase: a line is only complete once its newline arrives, so a
        // separator cut short at EOF stays incomplete and is reported as a
        // truncated frame instead of a header block without Content-Length.
        match available.iter().position(|&byte| byte == b'\n') {
            Some(newline) => {
                let chunk = &available[..=newline];
                if let Err(error) = self.charge_header_bytes(chunk) {
                    return (chunk.len(), Err(error));
                }
                self.line.extend_from_slice(chunk);
                let line = std::mem::take(&mut self.line);
                (newline + 1, self.finish_header_line(&line))
            }
            None => {
                if let Err(error) = self.charge_header_bytes(available) {
                    return (available.len(), Err(error));
                }
                self.line.extend_from_slice(available);
                (available.len(), Ok(()))
            }
        }
    }

    /// Account for header bytes about to be buffered, refusing the frame once
    /// either ceiling is passed.
    ///
    /// Charged *before* the bytes land: the line buffer is the one place a
    /// peer can grow kakehashi's memory without ever completing a frame, and a
    /// caller that let it grow first and checked afterwards would have already
    /// paid whatever arrived in one chunk.
    ///
    /// Both errors quote the offending input for the same reason
    /// `missing_length` does — a downstream that writes a crash to stdout
    /// makes the frame that trips over it the only place that reason is still
    /// readable, and this error tears the connection down.
    ///
    /// `saturating_add` rather than `checked_add`: saturation lands on
    /// `usize::MAX`, which trips the very comparison below it, so there is no
    /// third outcome for a checked variant to handle.
    fn charge_header_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let len = bytes.len();
        if self.line.len().saturating_add(len) > MAX_HEADER_LINE_BYTES {
            return Err(self.oversized(
                format!("header line exceeds {MAX_HEADER_LINE_BYTES} bytes"),
                bytes,
            ));
        }
        self.header_bytes = self.header_bytes.saturating_add(len);
        if self.header_bytes > MAX_HEADER_BLOCK_BYTES {
            return Err(self.oversized(
                format!("header block exceeds {MAX_HEADER_BLOCK_BYTES} bytes"),
                &[],
            ));
        }
        Ok(())
    }

    /// A ceiling violation, quoting whatever of the peer's header block is
    /// still readable.
    ///
    /// A rejected line gets priority over the remembered stray line: the
    /// rejected bytes are the most useful evidence for a line ceiling. The
    /// remembered stray line remains the fallback for a block ceiling, while
    /// an unterminated line falls back to the bytes already in `line`.
    fn oversized(&self, reason: String, rejected: &[u8]) -> io::Error {
        let quote = if !rejected.is_empty() {
            let total = self.line.len().saturating_add(rejected.len());
            let mut evidence = Vec::with_capacity(total.min(STRAY_LINE_MAX_QUOTE_BYTES));
            let line_take = self.line.len().min(STRAY_LINE_MAX_QUOTE_BYTES);
            evidence.extend_from_slice(&self.line[..line_take]);
            if evidence.len() < STRAY_LINE_MAX_QUOTE_BYTES {
                let rejected_take =
                    (STRAY_LINE_MAX_QUOTE_BYTES - evidence.len()).min(rejected.len());
                evidence.extend_from_slice(&rejected[..rejected_take]);
            }
            render_capped_line(&evidence, total > STRAY_LINE_MAX_QUOTE_BYTES)
        } else {
            self.stray_line.clone().unwrap_or_else(|| {
                let head = &self.line[..self.line.len().min(STRAY_LINE_MAX_QUOTE_BYTES)];
                render_capped_line(head, self.line.len() > STRAY_LINE_MAX_QUOTE_BYTES)
            })
        };
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{reason} (stray stdout line: {quote:?})"),
        )
    }

    /// Handle one complete header line (newline included). An empty line ends
    /// the block and opens the body.
    fn finish_header_line(&mut self, line: &[u8]) -> io::Result<()> {
        let mut trimmed = line;
        while let Some(rest) = trimmed
            .strip_suffix(b"\n")
            .or_else(|| trimmed.strip_suffix(b"\r"))
        {
            trimmed = rest;
        }

        if trimmed.is_empty() {
            let length = self.content_length.ok_or_else(|| self.missing_length())?;
            // `try_reserve`, not `with_capacity`: an infallible allocation of a
            // peer-chosen size aborts the whole process when it fails, and no
            // ceiling can prevent that — even an accepted length is a single
            // contiguous request that a loaded or fragmented heap can refuse.
            // Reserving fallibly turns that into one failed connection.
            //
            // The exact-fit capacity still matters: the large-body read path
            // appends through `BufMut`, which grows a full `Vec` in 64-byte
            // steps, so under-reserving would shred that read into syscalls.
            let mut body = Vec::new();
            body.try_reserve(length).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    format!("cannot allocate a {length}-byte message body"),
                )
            })?;
            self.body = Some(body);
            return Ok(());
        }

        if let Some(value) = trimmed.strip_prefix(b"Content-Length: ") {
            let value = std::str::from_utf8(value).ok().map(str::trim);
            let length: usize = value.and_then(|v| v.parse().ok()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length value")
            })?;
            // Refuse the declaration here rather than at the empty line below
            // that acts on it: a number no honest peer would send should cost
            // nothing to reject, and the frame is already unusable.
            if length > MAX_CONTENT_LENGTH_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Content-Length {length} exceeds {MAX_CONTENT_LENGTH_BYTES} bytes"),
                ));
            }
            self.content_length = Some(length);
        } else if self.stray_line.is_none() {
            // Remember the first non-Content-Length line for the framing
            // error's quote. Legitimate blocks always carry Content-Length, so
            // this is only ever REPORTED for a failed block — where any such
            // line (including ones that merely look header-shaped, like a JSON
            // fragment after a length mismatch or "Error: …") IS the evidence.
            // Real spare headers (Content-Type) on healthy frames are ignored.
            let overflowed = trimmed.len() > STRAY_LINE_MAX_QUOTE_BYTES;
            let head = &trimmed[..trimmed.len().min(STRAY_LINE_MAX_QUOTE_BYTES)];
            self.stray_line = Some(render_capped_line(head, overflowed));
        }
        Ok(())
    }

    fn missing_length(&self) -> io::Error {
        match &self.stray_line {
            Some(stray) => io::Error::new(
                io::ErrorKind::InvalidData,
                format!("missing Content-Length header (stray stdout line: {stray:?})"),
            ),
            None => io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header"),
        }
    }

    /// The body buffer and how much it still owes, when the remainder is big
    /// enough to be worth reading straight from the source instead of staging
    /// through the `BufReader`.
    ///
    /// `buffer_drained` must be the caller's `BufReader` state: bypassing it
    /// while it still holds bytes would read past them and reorder the stream.
    fn large_body_remainder(&mut self, buffer_drained: bool) -> Option<LargeBodyRead<'_>> {
        if !buffer_drained {
            return None;
        }
        let length = self.content_length?;
        let body = self.body.as_mut()?;
        let remaining = length - body.len();
        // Below one BufReader-full, staging is the cheaper path: it batches the
        // syscall with whatever else is in flight instead of issuing its own.
        (remaining >= BUF_READER_CAPACITY).then_some(LargeBodyRead {
            remaining: remaining as u64,
            buf: body,
        })
    }

    /// The finished body, if the frame is complete. Resets for the next frame.
    fn take_completed_frame(&mut self) -> Option<Vec<u8>> {
        let length = self.content_length?;
        if self.body.as_ref()?.len() < length {
            return None;
        }
        let body = self.body.take();
        *self = Self::default();
        body
    }

    /// Classify a downstream EOF by how far into the frame we were. Name a
    /// mid-frame EOF distinctly: the uniform crash triage reading these errors
    /// depends on telling a truncated frame from a clean close and from a
    /// genuine framing desync.
    fn eof_error(&self) -> io::Error {
        let reason = if self.body.is_some() {
            "downstream closed stdout mid-body (truncated frame)"
        } else if self.started {
            "downstream closed stdout mid-headers (truncated frame)"
        } else {
            "downstream closed stdout (EOF)"
        };
        io::Error::new(io::ErrorKind::UnexpectedEof, reason)
    }
}

impl<R: AsyncRead + Unpin> BridgeReader<R> {
    /// Read the raw bytes of an LSP message body from stdout.
    ///
    /// Parses headers until empty line, extracts Content-Length, and returns the body bytes.
    /// Handles multiple headers and different header orders per LSP spec.
    ///
    /// Cancel-safe. The only awaits are `fill_buf` and, on the large-body fast
    /// path, `read_buf`; tokio documents both as consuming nothing when dropped.
    /// Every byte they do take is recorded in `self.frame` before the next
    /// await, so cancelling this future loses no input and the next call
    /// resumes mid-frame.
    ///
    /// That matters because the reader task awaits this as a `tokio::select!`
    /// branch: `read_line`/`read_exact` would discard a partly-read frame on
    /// every competing wake-up, and the next read would resync onto a message
    /// body and report a framing error against a perfectly well-framed stream.
    ///
    /// A *framing* error consumes the bytes that produced it and clears the
    /// frame state, so a caller that keeps reading advances past the bad line
    /// rather than re-parsing it forever. (An I/O error from the source leaves
    /// the frame untouched — there is nothing to skip, and the source itself is
    /// what failed.) The reader task treats any error as terminal anyway
    /// (`actor/reader.rs`), but the parser does not depend on that.
    async fn read_message_bytes(&mut self) -> io::Result<Vec<u8>> {
        // Split the borrow so the buffer and the parse state can be held at once.
        let Self { stdout, frame } = self;
        loop {
            if let Some(body) = frame.large_body_remainder(stdout.buffer().is_empty()) {
                // Staging a multi-megabyte body through the 8 KiB BufReader costs
                // an extra copy of every byte and ~8x the read() syscalls, because
                // poll_fill_buf (unlike poll_read) has no large-read bypass. Read
                // straight into the frame buffer instead.
                //
                // Still cancel-safe: read_buf is a single poll_read that appends
                // nothing when it returns Pending, and body.len() remains the
                // resume marker.
                //
                // `take` bounds the read to this frame. `Vec::with_capacity`
                // happens to return an exact fit today, but the contract only
                // promises *at least* the requested capacity, so a pooled or
                // rounded-up buffer would let read_buf pull the next frame's
                // header into this body — the exact desync this module exists to
                // prevent. `a_large_body_with_spare_capacity_still_stops_at_the_frame_end`
                // seeds that surplus capacity and fails if this cap is removed.
                let read = (&mut *stdout.get_mut())
                    .take(body.remaining)
                    .read_buf(body.buf)
                    .await?;
                if read == 0 {
                    return Err(frame.eof_error());
                }
                if let Some(done) = frame.take_completed_frame() {
                    return Ok(done);
                }
                continue;
            }

            let (consumed, outcome) = {
                let available = stdout.fill_buf().await?;
                if available.is_empty() {
                    return Err(frame.eof_error());
                }
                frame.absorb(available)
            };
            // Consume before propagating: the bytes are already reflected in
            // `frame`, so leaving them buffered would make a retry re-parse them
            // into the same error forever, against half-advanced state.
            stdout.consume(consumed);
            if let Err(error) = outcome {
                *frame = FrameParseState::default();
                return Err(error);
            }

            if let Some(body) = frame.take_completed_frame() {
                return Ok(body);
            }
        }
    }

    /// Read and parse a JSON-RPC message from the downstream language server.
    ///
    /// Parses the Content-Length header and reads the JSON body.
    pub(crate) async fn read_message(&mut self) -> io::Result<serde_json::Value> {
        let body = self.read_message_bytes().await?;
        serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

/// Async connection to a downstream language server process.
///
/// `split()` separates the writer (stays for serialized request sending) from
/// the reader (moves to a dedicated Reader Task for non-blocking response
/// routing) after initialization (ls-bridge-message-ordering).
pub(crate) struct AsyncBridgeConnection {
    child: Option<Child>,         // Option to support taking for split()
    writer: Option<BridgeWriter>, // Option to support taking for split()
    reader: Option<BridgeReader>, // Option to support taking for Reader Task
    stderr: Option<ChildStderr>,  // Option to support taking for the drain task
}

/// Writer half of a split connection.
///
/// Owns the child process and writer. Dropping this kills the child process.
pub(crate) struct SplitConnectionWriter {
    child: Child,
    writer: BridgeWriter,
}

impl SplitConnectionWriter {
    /// Child process id, exposed so tests can assert the process really dies.
    #[cfg(test)]
    pub(crate) fn child_id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Wait until the child process has exited, so tests can rely on writes
    /// to it failing: an exited process has closed its end of the stdin pipe.
    #[cfg(test)]
    pub(crate) async fn wait_for_exit(&mut self) -> io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    /// Write a JSON-RPC message to the child process stdin.
    pub(crate) async fn write_message(
        &mut self,
        message: &impl serde::Serialize,
    ) -> io::Result<()> {
        self.writer.write_message(message).await
    }

    /// Force-kill the child process with platform-appropriate escalation.
    ///
    /// Unix escalates SIGTERM→SIGKILL with a 2s grace period; Windows has no
    /// SIGTERM equivalent so it terminates immediately via `start_kill()` and
    /// relies on the LSP shutdown/exit handshake for cleanup (ls-bridge-graceful-shutdown).
    pub(crate) async fn force_kill_with_escalation(&mut self) {
        #[cfg(unix)]
        {
            self.force_kill_with_escalation_unix().await;
        }

        #[cfg(not(unix))]
        {
            self.force_kill_with_escalation_general().await;
        }
    }

    /// Unix-specific force-kill with SIGTERM→SIGKILL escalation and a 2s grace period.
    #[cfg(unix)]
    async fn force_kill_with_escalation_unix(&mut self) {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        use std::time::Duration;

        const SIGTERM_WAIT: Duration = Duration::from_secs(2);

        let Some(pid) = self.child.id() else {
            log::debug!(
                target: "kakehashi::bridge",
                "force_kill_with_escalation: child process already exited"
            );
            return;
        };

        let nix_pid = Pid::from_raw(pid as i32);

        // Step 1: Send SIGTERM
        log::debug!(
            target: "kakehashi::bridge",
            "Sending SIGTERM to process {}",
            pid
        );

        if let Err(e) = kill(nix_pid, Signal::SIGTERM) {
            log::warn!(
                target: "kakehashi::bridge",
                "Failed to send SIGTERM to process {}: {}",
                pid, e
            );
            // If SIGTERM fails, try SIGKILL directly via start_kill()
            if let Err(kill_err) = self.child.start_kill() {
                log::error!(
                    target: "kakehashi::bridge",
                    "Failed to send SIGTERM to process {}, and fallback SIGKILL also failed: {}",
                    pid, kill_err
                );
            } else {
                // Wait for process to be reaped after fallback SIGKILL
                match self.child.wait().await {
                    Ok(status) => {
                        log::debug!(
                            target: "kakehashi::bridge",
                            "Process {} terminated after fallback SIGKILL with status: {}",
                            pid, status
                        );
                    }
                    Err(e) => {
                        log::warn!(
                            target: "kakehashi::bridge",
                            "Error waiting for process {} after fallback SIGKILL: {}",
                            pid, e
                        );
                    }
                }
            }
            return;
        }

        // Step 2: Wait for process to exit with timeout
        let wait_result = tokio::time::timeout(SIGTERM_WAIT, self.child.wait()).await;

        match wait_result {
            Ok(Ok(status)) => {
                log::debug!(
                    target: "kakehashi::bridge",
                    "Process {} terminated after SIGTERM with status: {}",
                    pid, status
                );
                return;
            }
            Ok(Err(e)) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "Error waiting for process {} after SIGTERM: {}",
                    pid, e
                );
            }
            Err(_) => {
                log::debug!(
                    target: "kakehashi::bridge",
                    "Process {} did not respond to SIGTERM within {:?}, escalating to SIGKILL",
                    pid, SIGTERM_WAIT
                );
            }
        }

        // Step 3: Send SIGKILL
        log::debug!(
            target: "kakehashi::bridge",
            "Sending SIGKILL to process {}",
            pid
        );

        if let Err(e) = kill(nix_pid, Signal::SIGKILL) {
            log::warn!(
                target: "kakehashi::bridge",
                "Failed to send SIGKILL to process {}: {}",
                pid, e
            );
        }

        // Wait for process to be reaped after SIGKILL
        match self.child.wait().await {
            Ok(status) => {
                log::debug!(
                    target: "kakehashi::bridge",
                    "Process {} terminated after SIGKILL with status: {}",
                    pid, status
                );
            }
            Err(e) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "Error waiting for process {} after SIGKILL: {}",
                    pid, e
                );
            }
        }
    }

    /// General (non-Unix) force-kill via direct process termination.
    ///
    /// No graceful period: these platforms lack a SIGTERM equivalent.
    #[cfg(not(unix))]
    async fn force_kill_with_escalation_general(&mut self) {
        let Some(pid) = self.child.id() else {
            log::debug!(
                target: "kakehashi::bridge",
                "force_kill_with_escalation: child process already exited"
            );
            return;
        };

        log::debug!(
            target: "kakehashi::bridge",
            "Terminating process {} (direct termination, no grace period)",
            pid
        );

        if let Err(e) = self.child.start_kill() {
            log::error!(
                target: "kakehashi::bridge",
                "Failed to terminate process {}: {}",
                pid, e
            );
            return;
        }

        // Wait for process to be reaped
        match self.child.wait().await {
            Ok(status) => {
                log::debug!(
                    target: "kakehashi::bridge",
                    "Process {} terminated with status: {}",
                    pid, status
                );
            }
            Err(e) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "Error waiting for process {} after termination: {}",
                    pid, e
                );
            }
        }
    }
}

impl Drop for SplitConnectionWriter {
    fn drop(&mut self) {
        // Kill the child process to prevent orphans.
        if let Err(e) = self.child.start_kill() {
            log::warn!(
                target: "kakehashi::bridge",
                "Failed to kill child process: {}",
                e
            );
        } else {
            log::debug!(
                target: "kakehashi::bridge",
                "Killed child process {:?}",
                self.child.id()
            );
        }
    }
}

impl AsyncBridgeConnection {
    /// Spawn a new language server process with stdio pipes connected.
    pub(crate) async fn spawn(cmd: Vec<String>) -> io::Result<Self> {
        let (program, args) = cmd.split_first().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "command must not be empty")
        })?;

        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Piped (not null) so a crashing downstream's dying words are
            // observable: the pool spawns [`drain_downstream_stderr`] on it.
            // The drain never stops reading (it only stops LOGGING past its
            // cap), so a chatty child cannot block on a full stderr pipe.
            .stderr(Stdio::piped())
            .spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("bridge: failed to capture stdin"))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("bridge: failed to capture stdout"))?;

        let stderr = child.stderr.take();

        Ok(Self {
            child: Some(child),
            writer: Some(BridgeWriter { stdin }),
            reader: Some(BridgeReader::new(stdout)),
            stderr,
        })
    }

    /// Take the child's stderr for the drain task (None after the first take,
    /// or if capture failed at spawn).
    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.stderr.take()
    }

    /// Split into a `SplitConnectionWriter` (holds the child process) and a
    /// `BridgeReader` (goes to the Reader Task).
    ///
    /// Panics if called more than once (components already taken).
    pub(crate) fn split(&mut self) -> (SplitConnectionWriter, BridgeReader) {
        let reader = self
            .reader
            .take()
            .expect("split() called after reader was already taken");

        let child = self
            .child
            .take()
            .expect("split() called after child was already taken");

        let writer_inner = self
            .writer
            .take()
            .expect("split() called after writer was already taken");

        let writer = SplitConnectionWriter {
            child,
            writer: writer_inner,
        };

        (writer, reader)
    }

    /// Write a JSON-RPC message to the child process stdin.
    ///
    /// Delegates to internal `BridgeWriter`.
    /// Returns error if the writer has been taken (via split()).
    #[cfg(test)]
    pub(crate) async fn write_message(&mut self, message: &serde_json::Value) -> io::Result<()> {
        match &mut self.writer {
            Some(writer) => writer.write_message(message).await,
            None => Err(io::Error::other("bridge: writer has been taken")),
        }
    }

    /// Read and parse a JSON-RPC message from the child process stdout.
    ///
    /// Delegates to internal `BridgeReader`.
    /// Returns an error if the reader has been taken (via split()).
    #[cfg(test)]
    pub(crate) async fn read_message(&mut self) -> io::Result<serde_json::Value> {
        match &mut self.reader {
            Some(reader) => reader.read_message().await,
            None => Err(io::Error::other("bridge: reader has been taken")),
        }
    }
}

impl Drop for AsyncBridgeConnection {
    fn drop(&mut self) {
        // Kill the child process to prevent orphans (None if split() was called).
        if let Some(ref mut child) = self.child {
            if let Err(e) = child.start_kill() {
                log::warn!(
                    target: "kakehashi::bridge",
                    "Failed to kill child process: {}",
                    e
                );
            } else {
                log::debug!(
                    target: "kakehashi::bridge",
                    "Killed child process {:?}",
                    child.id()
                );
            }
        }
    }
}

/// Cap on stderr lines LOGGED per connection; the drain keeps reading past it
/// (a full pipe would otherwise block the child) but stops the log noise.
const STDERR_LOG_MAX_LINES: usize = 500;
/// Cap on a single logged stderr line's bytes (truncated at a char boundary).
const STDERR_LOG_MAX_LINE_BYTES: usize = 2000;

/// Forward a downstream process's stderr into kakehashi's log, bounded (see
/// the constants above). This is the crash-triage channel: a downstream that
/// dies (e.g. a node heap OOM) writes its reason here, which `Stdio::null()`
/// used to discard while the reader could only report the resulting EOF.
pub(crate) async fn drain_downstream_stderr(stderr: ChildStderr, server_name: String) {
    let (logged, total) = drain_stderr_lines(stderr, |line| {
        log::warn!(target: "kakehashi::bridge::stderr", "[{server_name}] {line}");
    })
    .await;
    if total > logged {
        log::warn!(
            target: "kakehashi::bridge::stderr",
            "[{server_name}] (suppressed {} further stderr lines)",
            total - logged
        );
    }
}

/// The testable core of [`drain_downstream_stderr`]: read fixed-size byte
/// chunks until EOF, emit at most [`STDERR_LOG_MAX_LINES`] lines (each capped
/// at [`STDERR_LOG_MAX_LINE_BYTES`] buffered bytes, decoded loss-tolerantly),
/// keep DRAINING past both caps, and return `(emitted, total)` line counts.
///
/// Deliberately NOT `BufReader::lines()`: that buffers a complete line before
/// any cap applies (a newline-free stream allocates without bound) and errors
/// out on invalid UTF-8 — and a drain that stops reading lets the child's
/// stderr pipe fill up and block it. Stderr is arbitrary bytes, not UTF-8.
async fn drain_stderr_lines<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    mut emit: impl FnMut(String),
) -> (usize, usize) {
    use tokio::io::AsyncReadExt;

    let mut chunk = [0u8; 4096];
    // Bytes of the current line, capped: anything past the per-line cap is
    // discarded as it streams by, never buffered.
    let mut line: Vec<u8> = Vec::new();
    let mut overflowed = false;
    let mut total = 0usize;
    let mut emitted = 0usize;

    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => n,
            // A read error on the pipe means the child is gone; the drain's
            // job is over.
            Err(_) => break,
        };
        for &byte in &chunk[..n] {
            if byte == b'\n' {
                total += 1;
                if emitted < STDERR_LOG_MAX_LINES {
                    emit(render_capped_line(&line, overflowed));
                    emitted += 1;
                }
                line.clear();
                overflowed = false;
            } else if line.len() < STDERR_LOG_MAX_LINE_BYTES {
                line.push(byte);
            } else {
                overflowed = true;
            }
        }
    }
    // Trailing bytes without a final newline still form a (partial) line.
    if !line.is_empty() || overflowed {
        total += 1;
        if emitted < STDERR_LOG_MAX_LINES {
            emit(render_capped_line(&line, overflowed));
            emitted += 1;
        }
    }
    (emitted, total)
}

/// Render one captured line of downstream output for a log or error message:
/// strip a trailing `'\r'` (CRLF), decode loss-tolerantly, and mark a
/// byte-capped line with `'…'` (after dropping a trailing UTF-8 sequence the
/// cap cut in half, so the truncation reads as one marker instead of U+FFFD
/// noise).
fn render_capped_line(bytes: &[u8], overflowed: bool) -> String {
    let mut bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    if overflowed {
        bytes = trim_partial_utf8_tail(bytes);
    }
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    if overflowed {
        text.push('…');
    }
    text
}

/// Drop an incomplete trailing multibyte UTF-8 sequence (a leading byte whose
/// continuation bytes are missing). Interior invalid bytes are left for the
/// lossy decode — only a tail the byte cap visibly cut off is trimmed.
fn trim_partial_utf8_tail(bytes: &[u8]) -> &[u8] {
    let len = bytes.len();
    for i in (len.saturating_sub(3)..len).rev() {
        let byte = bytes[i];
        if byte < 0x80 {
            break; // ASCII tail: nothing to trim
        }
        if byte >= 0xC0 {
            // Leading byte of a multibyte char at `i`.
            let width = if byte >= 0xF0 {
                4
            } else if byte >= 0xE0 {
                3
            } else {
                2
            };
            if i + width > len {
                return &bytes[..i];
            }
            break; // Complete sequence: keep it
        }
        // Continuation byte: keep scanning backwards for its leading byte.
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    #[tokio::test]
    async fn drain_emits_lines_truncated_at_char_boundaries() {
        let (mut tx, rx) = tokio::io::duplex(64 * 1024);
        let long = format!("{}あ", "x".repeat(STDERR_LOG_MAX_LINE_BYTES - 1));
        let payload = format!("first\n{long}\nlast\n");
        tokio::io::AsyncWriteExt::write_all(&mut tx, payload.as_bytes())
            .await
            .unwrap();
        drop(tx);

        let mut seen = Vec::new();
        let (emitted, total) = drain_stderr_lines(rx, |line| seen.push(line)).await;
        assert_eq!((emitted, total), (3, 3));
        assert_eq!(seen[0], "first");
        assert!(seen[1].ends_with('…'), "over-long line is truncated");
        assert!(
            seen[1].len() <= STDERR_LOG_MAX_LINE_BYTES + '…'.len_utf8(),
            "truncation respects the byte cap"
        );
        assert_eq!(seen[2], "last");
    }

    /// Invalid UTF-8 on stderr must not stop the drain: the drain is what
    /// keeps the child's stderr pipe from filling up and blocking it, so it
    /// must survive arbitrary bytes (a node crash dump, binary garbage) and
    /// keep consuming to EOF. Bytes are decoded loss-tolerantly for the log.
    #[tokio::test]
    async fn drain_survives_invalid_utf8_and_keeps_draining() {
        let (mut tx, rx) = tokio::io::duplex(64 * 1024);
        tokio::io::AsyncWriteExt::write_all(&mut tx, b"good\r\n\xFF\xFEgarbage\nafter\n")
            .await
            .unwrap();
        drop(tx);

        let mut seen = Vec::new();
        let (emitted, total) = drain_stderr_lines(rx, |line| seen.push(line)).await;
        assert_eq!((emitted, total), (3, 3), "all three lines are consumed");
        assert_eq!(seen[0], "good", "CRLF line endings are stripped");
        assert!(
            seen[1].contains("garbage"),
            "the invalid-UTF-8 line is decoded loss-tolerantly: {:?}",
            seen[1]
        );
        assert_eq!(seen[2], "after", "draining continues past invalid UTF-8");
    }

    /// A newline-free stderr stream must not buffer beyond the per-line cap:
    /// the drain reads fixed-size chunks and discards bytes past
    /// [`STDERR_LOG_MAX_LINE_BYTES`] as they stream by, so a downstream that
    /// spews an endless unterminated line costs bounded memory.
    #[tokio::test]
    async fn drain_caps_a_newline_free_line_without_buffering_it() {
        let (mut tx, rx) = tokio::io::duplex(64 * 1024);
        let writer = tokio::spawn(async move {
            let chunk = [b'x'; 4096];
            for _ in 0..64 {
                tokio::io::AsyncWriteExt::write_all(&mut tx, &chunk)
                    .await
                    .unwrap();
            }
        });

        let mut seen = Vec::new();
        let (emitted, total) = drain_stderr_lines(rx, |line| seen.push(line)).await;
        writer.await.unwrap();
        assert_eq!((emitted, total), (1, 1), "one (unterminated) line");
        assert!(
            seen[0].ends_with('…'),
            "the capped line is marked truncated"
        );
        assert!(
            seen[0].len() <= STDERR_LOG_MAX_LINE_BYTES + '…'.len_utf8(),
            "buffered bytes stay within the per-line cap: {}",
            seen[0].len()
        );
    }

    #[tokio::test]
    async fn drain_keeps_reading_past_the_log_cap() {
        let (mut tx, rx) = tokio::io::duplex(64 * 1024);
        let writer = tokio::spawn(async move {
            for i in 0..(STDERR_LOG_MAX_LINES + 50) {
                tokio::io::AsyncWriteExt::write_all(&mut tx, format!("line{i}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });

        let (emitted, total) = drain_stderr_lines(rx, |_| {}).await;
        writer.await.unwrap();
        assert_eq!(emitted, STDERR_LOG_MAX_LINES);
        assert_eq!(
            total,
            STDERR_LOG_MAX_LINES + 50,
            "draining continues past the cap"
        );
    }

    #[tokio::test]
    async fn spawn_creates_child_process_with_stdio() {
        // Use `cat` as a simple test process that echoes stdin to stdout
        let cmd = vec!["cat".to_string()];
        let _conn = AsyncBridgeConnection::spawn(cmd)
            .await
            .expect("spawn should succeed");

        // If spawn succeeded, we have a valid connection
    }

    #[tokio::test]
    async fn read_message_parses_content_length_and_body() {
        use serde_json::json;

        // Use `cat` to echo what we write back to us
        let cmd = vec!["cat".to_string()];
        let mut conn = AsyncBridgeConnection::spawn(cmd)
            .await
            .expect("spawn should succeed");

        // Write a JSON-RPC response message
        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "capabilities": {} }
        });

        conn.write_message(&response)
            .await
            .expect("write should succeed");

        // Read it back using the reader task's parsing logic
        let parsed = conn.read_message().await.expect("read should succeed");

        // Verify the parsed message matches what we sent
        assert_eq!(parsed["jsonrpc"], "2.0");
        assert_eq!(parsed["id"], 1);
        assert!(parsed["result"].is_object());
    }

    /// A downstream that exits cleanly closes stdout; the reader must report
    /// that as EOF, not as a framing error. The old message ("missing
    /// Content-Length header") sent crash triage down the wrong path: it read
    /// as protocol desync when the process had simply died (observed with a
    /// basedpyright crash under load — and every clean shutdown logged the
    /// same misleading warning).
    #[tokio::test]
    async fn read_message_reports_eof_when_downstream_closes_stdout() {
        // `true` writes nothing and exits: a clean close before any message.
        let cmd = vec!["true".to_string()];
        let mut conn = AsyncBridgeConnection::spawn(cmd)
            .await
            .expect("spawn should succeed");

        let err = conn
            .read_message()
            .await
            .expect_err("EOF must surface as an error");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(
            err.to_string().contains("closed stdout"),
            "EOF must not masquerade as a framing error: {err}"
        );
    }

    /// EOF in the middle of a header block is a truncated frame (the process
    /// died mid-write) — still EOF, but named as truncation.
    #[tokio::test]
    async fn read_message_reports_truncated_frame_on_eof_mid_headers() {
        let cmd = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf 'Content-Length: 10\\r\\n'".to_string(),
        ];
        let mut conn = AsyncBridgeConnection::spawn(cmd)
            .await
            .expect("spawn should succeed");

        let err = conn
            .read_message()
            .await
            .expect_err("a truncated header block must surface as an error");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(
            err.to_string().contains("mid-headers"),
            "mid-frame EOF should be named as truncation: {err}"
        );
    }

    /// A dying gasp of a lone `\r` (a separator cut before its `\n`) must not
    /// read as a complete empty line: that resurrects the phantom
    /// "missing Content-Length header" on a 1-byte window of a crashing
    /// process. Only a newline-terminated empty line ends the header block.
    #[tokio::test]
    async fn read_message_reports_eof_on_a_truncated_separator() {
        let cmd = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf 'Content-Length: 10\\r\\n\\r'".to_string(),
        ];
        let mut conn = AsyncBridgeConnection::spawn(cmd)
            .await
            .expect("spawn should succeed");

        let err = conn
            .read_message()
            .await
            .expect_err("a truncated separator must surface as an error");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(
            err.to_string().contains("mid-headers"),
            "a separator cut before its newline is a truncated frame, \
             not a framing error: {err}"
        );
    }

    /// A process dying mid-body keeps the UnexpectedEof kind but previously
    /// surfaced tokio's generic "early eof" — name it like the header-side
    /// classifications so crash triage reads uniformly.
    #[tokio::test]
    async fn read_message_names_the_closed_stdout_on_a_truncated_body() {
        let cmd = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf 'Content-Length: 100\\r\\n\\r\\nshort'".to_string(),
        ];
        let mut conn = AsyncBridgeConnection::spawn(cmd)
            .await
            .expect("spawn should succeed");

        let err = conn
            .read_message()
            .await
            .expect_err("a truncated body must surface as an error");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(
            err.to_string().contains("mid-body"),
            "mid-body EOF should carry the classification naming: {err}"
        );
    }

    /// A COMPLETE header block (terminated by its empty line) that lacks
    /// Content-Length is the one genuine framing error — the message is kept
    /// for exactly this case.
    #[tokio::test]
    async fn read_message_keeps_framing_error_for_headers_without_content_length() {
        let cmd = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf 'X-Whatever: 1\\r\\n\\r\\n'".to_string(),
        ];
        let mut conn = AsyncBridgeConnection::spawn(cmd)
            .await
            .expect("spawn should succeed");

        let err = conn
            .read_message()
            .await
            .expect_err("a header block without Content-Length must fail");
        assert!(
            err.to_string().contains("missing Content-Length header"),
            "genuine framing errors keep the framing message: {err}"
        );
    }

    /// The genuine framing error must QUOTE the stray stdout line that broke
    /// the frame: when a downstream prints an error to STDOUT (observed:
    /// basedpyright emitting unframed output under load), that text IS the
    /// crash reason, and the frame that trips over it is the only place the
    /// evidence is still readable.
    #[tokio::test]
    async fn read_message_quotes_the_stray_line_in_the_framing_error() {
        let cmd = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf 'Error: downstream exploded\\r\\n\\r\\n'".to_string(),
        ];
        let mut conn = AsyncBridgeConnection::spawn(cmd)
            .await
            .expect("spawn should succeed");

        let err = conn
            .read_message()
            .await
            .expect_err("a header block without Content-Length must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("missing Content-Length header"),
            "the framing classification must be kept: {msg}"
        );
        assert!(
            msg.contains("Error: downstream exploded"),
            "the stray stdout line is the crash evidence and must be quoted: {msg}"
        );
    }

    /// Integration test: Initialize lua-language-server and verify response
    #[tokio::test]
    async fn initialize_lua_language_server() {
        use serde_json::json;

        // Skip test if lua-language-server is not available
        if std::process::Command::new("lua-language-server")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("Skipping test: lua-language-server not found");
            return;
        }

        let cmd = vec!["lua-language-server".to_string()];
        let mut conn = AsyncBridgeConnection::spawn(cmd)
            .await
            .expect("should spawn lua-language-server");

        // Send initialize request
        let init_request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": std::process::id(),
                "rootUri": null,
                "capabilities": {}
            }
        });

        conn.write_message(&init_request)
            .await
            .expect("should write initialize request");

        // Read initialize response (may need to skip notifications)
        let response = loop {
            let msg = conn.read_message().await.expect("should read message");
            if msg.get("id").is_some() {
                break msg;
            }
            // Skip notifications
        };

        // Verify the response indicates successful initialization
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert!(response["result"].is_object(), "should have result object");
        assert!(
            response["result"]["capabilities"].is_object(),
            "should have capabilities"
        );

        // Send initialized notification
        let initialized = json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        });
        conn.write_message(&initialized)
            .await
            .expect("should write initialized notification");
    }

    const PROGRESS: &[u8] = br#"{"jsonrpc":"2.0","method":"$/progress"}"#;

    /// A reader fed by an in-memory pipe.
    ///
    /// The cancellation tests below need to cancel at an exact byte offset. A
    /// spawned producer cannot offer that: its spawn latency (measured median
    /// 19ms) is the same order as any cancel deadline you could pick, so the
    /// cancel lands before the header is even written and the test passes
    /// against a broken parser. In-memory, the cancellation point is exact and
    /// no clock is involved at all.
    fn duplex_reader() -> (DuplexStream, BridgeReader<DuplexStream>) {
        let (tx, rx) = tokio::io::duplex(64 * 1024);
        (tx, BridgeReader::new(rx))
    }

    fn header_for(body: &[u8]) -> Vec<u8> {
        format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes()
    }

    /// Poll the read exactly once and drop it — what `select!` does to a losing
    /// branch. The frame is always incomplete here, so a read that *completes*
    /// means the test set up the wrong cancellation point and would be proving
    /// nothing; fail loudly instead.
    async fn cancel_a_read<R: AsyncRead + Unpin>(reader: &mut BridgeReader<R>) {
        tokio::select! {
            biased;
            _ = reader.read_message_bytes() => {
                panic!("the frame is incomplete, so the read cannot have finished")
            }
            _ = std::future::ready(()) => {}
        }
    }

    /// The reader task awaits `read_message` as one branch of a `tokio::select!`
    /// (actor/reader.rs), so any other branch completing first drops the read
    /// future. Dropping it between the header and its body must not lose the
    /// header: a parser that kept progress in the future's locals resynced onto
    /// the body and reported a framing error against a well-framed stream.
    #[tokio::test]
    async fn read_resumes_after_cancellation_between_header_and_body() {
        let (mut tx, mut reader) = duplex_reader();
        tx.write_all(&header_for(PROGRESS)).await.unwrap();
        cancel_a_read(&mut reader).await;

        tx.write_all(PROGRESS).await.unwrap();
        drop(tx);
        assert_eq!(reader.read_message_bytes().await.unwrap(), PROGRESS);
    }

    /// Cancelling in the middle of a header LINE must not lose the partial
    /// line: the next read continues accumulating instead of restarting on
    /// `gth: 39` and reporting a framing error.
    #[tokio::test]
    async fn read_resumes_after_cancellation_mid_header_line() {
        let (mut tx, mut reader) = duplex_reader();
        let header = header_for(PROGRESS);
        let (head, tail) = header.split_at(11); // "Content-Len"

        tx.write_all(head).await.unwrap();
        cancel_a_read(&mut reader).await;

        tx.write_all(tail).await.unwrap();
        cancel_a_read(&mut reader).await;

        tx.write_all(PROGRESS).await.unwrap();
        drop(tx);
        assert_eq!(reader.read_message_bytes().await.unwrap(), PROGRESS);
    }

    /// Cancelling PART WAY THROUGH the body: the only case that exercises the
    /// body phase's `length - body.len()` accounting and `take_completed_frame`'s
    /// short-body guard.
    #[tokio::test]
    async fn read_resumes_after_cancellation_mid_body() {
        let (mut tx, mut reader) = duplex_reader();
        let (head, tail) = PROGRESS.split_at(10);

        tx.write_all(&header_for(PROGRESS)).await.unwrap();
        tx.write_all(head).await.unwrap();
        cancel_a_read(&mut reader).await;

        tx.write_all(tail).await.unwrap();
        drop(tx);
        assert_eq!(reader.read_message_bytes().await.unwrap(), PROGRESS);
    }

    /// A chunk carrying two whole frames must yield them one at a time: the
    /// parser must never take bytes belonging to the next frame.
    #[tokio::test]
    async fn two_frames_in_one_chunk_are_read_separately() {
        let (mut tx, mut reader) = duplex_reader();
        let first = br#"{"id":1}"#;
        let second = br#"{"id":2}"#;

        let mut chunk = header_for(first);
        chunk.extend_from_slice(first);
        chunk.extend_from_slice(&header_for(second));
        chunk.extend_from_slice(second);
        tx.write_all(&chunk).await.unwrap();
        drop(tx);

        assert_eq!(reader.read_message_bytes().await.unwrap(), first);
        assert_eq!(reader.read_message_bytes().await.unwrap(), second);
    }

    /// `Content-Length: 0` must complete on the iteration that closes the
    /// header block. Waiting for one more read would park the empty frame until
    /// the NEXT message arrived — on an idle link, forever. Framed at the byte
    /// layer because `read_message`'s JSON parse rejects an empty body, so the
    /// framing contract is only observable here.
    #[tokio::test]
    async fn zero_length_body_completes_without_waiting_for_more_input() {
        let (mut tx, mut reader) = duplex_reader();
        tx.write_all(b"Content-Length: 0\r\n\r\n").await.unwrap();
        // Deliberately no further writes and no EOF.
        assert_eq!(reader.read_message_bytes().await.unwrap(), b"");
    }

    /// A body past the BufReader capacity is read straight from the source,
    /// bypassing that buffer. The bypass must stop exactly at the frame's last
    /// byte: `Vec::with_capacity` only promises *at least* the requested
    /// capacity, so an unbounded read into the spare capacity would swallow the
    /// next frame's header and desync the stream.
    #[tokio::test]
    async fn a_large_body_does_not_swallow_the_next_frame() {
        let big = vec![b'x'; 100 * 1024];
        let small = br#"{"id":2}"#;

        let (mut tx, mut reader) = duplex_reader();
        let mut stream = header_for(&big);
        stream.extend_from_slice(&big);
        stream.extend_from_slice(&header_for(small));
        stream.extend_from_slice(small);
        // The duplex buffer is smaller than this stream, so the writer has to
        // stay live and be drained by the reads below.
        tokio::spawn(async move {
            tx.write_all(&stream).await.unwrap();
        });

        assert_eq!(reader.read_message_bytes().await.unwrap(), big);
        assert_eq!(reader.read_message_bytes().await.unwrap(), small);
    }

    /// The same guarantee when the body buffer has spare capacity beyond the
    /// frame's length.
    ///
    /// `Vec::with_capacity` happens to return an exact fit today, so the test
    /// above passes even with the read's `take` cap removed. Seeding a body
    /// with surplus capacity — what a pooled or rounded-up buffer would give —
    /// makes the cap the only thing standing between the direct read and the
    /// next frame's header, so this test fails if it is ever dropped.
    #[tokio::test]
    async fn a_large_body_with_spare_capacity_still_stops_at_the_frame_end() {
        let big = vec![b'x'; 100 * 1024];
        let small = br#"{"id":2}"#;

        let (mut tx, mut reader) = duplex_reader();
        // Resume as if the header had just been parsed, but hand the body a
        // buffer four times larger than the frame.
        reader.frame = FrameParseState {
            content_length: Some(big.len()),
            body: Some(Vec::with_capacity(big.len() * 4)),
            started: true,
            ..FrameParseState::default()
        };

        let mut stream = big.clone();
        stream.extend_from_slice(&header_for(small));
        stream.extend_from_slice(small);
        tokio::spawn(async move {
            tx.write_all(&stream).await.unwrap();
        });

        assert_eq!(reader.read_message_bytes().await.unwrap(), big);
        assert_eq!(reader.read_message_bytes().await.unwrap(), small);
    }

    /// Which read path runs is otherwise invisible from the outside — the two
    /// produce identical bytes, so a test that only checks the decoded frame
    /// passes even if the direct path is never entered. Pin the predicate
    /// itself so the large-body tests are known to exercise it.
    #[test]
    fn the_direct_read_path_is_chosen_only_when_it_is_safe_and_worth_it() {
        let mut frame = FrameParseState {
            content_length: Some(100 * 1024),
            body: Some(Vec::new()),
            started: true,
            ..FrameParseState::default()
        };

        assert!(
            frame.large_body_remainder(false).is_none(),
            "bypassing a BufReader that still holds bytes would reorder the stream"
        );

        let remainder = frame
            .large_body_remainder(true)
            .expect("a fresh 100 KiB body is worth reading directly");
        assert_eq!(remainder.remaining, 100 * 1024);

        // Exactly one BufReader-full left: still direct, since reading it
        // straight in costs the same one source read without the extra copy.
        frame
            .body
            .as_mut()
            .unwrap()
            .resize(100 * 1024 - BUF_READER_CAPACITY, 0);
        assert_eq!(
            frame.large_body_remainder(true).map(|r| r.remaining),
            Some(BUF_READER_CAPACITY as u64),
            "the boundary itself is inclusive"
        );

        // One byte below it: staging now batches the syscall instead of
        // issuing its own.
        frame.body.as_mut().unwrap().push(0);
        assert!(
            frame.large_body_remainder(true).is_none(),
            "a remainder below the BufReader capacity belongs on the staged path"
        );

        // A small frame never takes the direct path at all.
        let mut small = FrameParseState {
            content_length: Some(64),
            body: Some(Vec::new()),
            started: true,
            ..FrameParseState::default()
        };
        assert!(small.large_body_remainder(true).is_none());
    }

    /// The large-body bypass is a second await point, so it needs the same
    /// cancel-safety as the staged path: bytes already read stay in the frame
    /// and the read resumes at the right offset.
    ///
    /// `the_direct_read_path_is_chosen_only_when_it_is_safe_and_worth_it` is
    /// what establishes that a 100 KiB body actually goes down that path; this
    /// test then cancels inside it.
    #[tokio::test]
    async fn read_resumes_after_cancellation_inside_a_large_body() {
        let big = vec![b'y'; 100 * 1024];
        let (mut tx, mut reader) = duplex_reader();

        tx.write_all(&header_for(&big)).await.unwrap();
        tx.write_all(&big[..32 * 1024]).await.unwrap();
        cancel_a_read(&mut reader).await;

        tokio::spawn(async move {
            tx.write_all(&big[32 * 1024..]).await.unwrap();
        });
        assert_eq!(
            reader.read_message_bytes().await.unwrap(),
            vec![b'y'; 100 * 1024]
        );
    }

    /// A framing error must leave the reader able to move on: the bytes that
    /// caused it are consumed and the frame state is cleared. Otherwise the
    /// offending line stays in the buffer and every subsequent read re-parses
    /// it into the same error — the old parser advanced past it, so losing that
    /// would be a regression that only shows up in a caller that retries.
    #[tokio::test]
    async fn a_framing_error_still_advances_past_the_offending_line() {
        let (mut tx, mut reader) = duplex_reader();
        tx.write_all(b"X-Not-A-Length: 1\r\n\r\n").await.unwrap();
        tx.write_all(&header_for(PROGRESS)).await.unwrap();
        tx.write_all(PROGRESS).await.unwrap();
        drop(tx);

        let error = reader
            .read_message_bytes()
            .await
            .expect_err("a header block without Content-Length must fail");
        assert!(error.to_string().contains("missing Content-Length header"));

        assert_eq!(reader.read_message_bytes().await.unwrap(), PROGRESS);
    }

    /// A declared body size beyond the ceiling must be refused while it is
    /// still just a number in a header, and must leave `content_length` unset
    /// — the empty line that follows acts on that field, so a check that
    /// failed anywhere downstream of it would already have committed the
    /// frame to a size no peer should be able to name.
    #[test]
    fn a_content_length_beyond_the_ceiling_never_reaches_the_allocation() {
        let mut frame = FrameParseState::default();

        // The ceiling itself plus one, not an absurd number: an absurd one
        // fails at `parse::<usize>()` on a narrow target and would pass this
        // test for the wrong reason.
        let error = frame
            .finish_header_line(
                format!("Content-Length: {}\r\n", MAX_CONTENT_LENGTH_BYTES + 1).as_bytes(),
            )
            .expect_err("a body size past the ceiling must be refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("Content-Length"),
            "the error must name what tripped: {error}"
        );
        assert!(
            frame.content_length.is_none(),
            "an accepted length would be allocated at the end of the header block"
        );

        // The boundary itself is legitimate traffic.
        let mut frame = FrameParseState::default();
        frame
            .finish_header_line(
                format!("Content-Length: {MAX_CONTENT_LENGTH_BYTES}\r\n").as_bytes(),
            )
            .expect("the ceiling is inclusive");
        assert_eq!(frame.content_length, Some(MAX_CONTENT_LENGTH_BYTES));
    }

    /// The header line is the one buffer a peer can grow without ever sending a
    /// newline, so its bound is checked as the bytes accumulate rather than
    /// once the line completes — by which point the buffer has already grown.
    #[test]
    fn a_header_line_past_the_ceiling_fails_as_its_bytes_accumulate() {
        let mut frame = FrameParseState::default();
        let mut oversized = vec![b'Z'];
        oversized.extend(std::iter::repeat_n(b'x', MAX_HEADER_LINE_BYTES));

        let (consumed, outcome) = frame.absorb(&oversized);
        assert_eq!(
            consumed,
            oversized.len(),
            "the offending bytes are consumed, as for every other framing error"
        );
        let error = outcome.expect_err("a newline-less line past the ceiling must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("header line"),
            "the error must name what tripped: {error}"
        );
        assert!(
            error.to_string().contains('Z'),
            "and quote the rejected peer bytes, which this error is the last chance to \
             read: {error}"
        );

        // The ceiling itself is legal. Without this, tightening `>` to `>=`
        // would pass every other assertion here.
        let mut frame = FrameParseState::default();
        frame
            .absorb(&vec![b'x'; MAX_HEADER_LINE_BYTES])
            .1
            .expect("a line exactly at the ceiling is not past it");
    }

    #[test]
    fn an_oversized_line_quotes_it_over_an_earlier_stray_header() {
        let mut frame = FrameParseState::default();
        frame
            .absorb(b"Content-Type: earlier-marker\r\n")
            .1
            .expect("the preceding header is individually valid");

        let oversized = vec![b'O'; MAX_HEADER_LINE_BYTES + 1];
        let error = frame
            .absorb(&oversized)
            .1
            .expect_err("the newline-free line must exceed the ceiling");
        let rendered = error.to_string();
        assert!(
            rendered.contains('O'),
            "the line-ceiling error must quote the rejected line: {rendered}"
        );
        assert!(
            !rendered.contains("earlier-marker"),
            "the earlier stray header must not hide the rejected line: {rendered}"
        );
    }

    #[test]
    fn an_oversized_split_line_quotes_its_accumulated_prefix() {
        let mut frame = FrameParseState::default();
        frame
            .absorb(b"Content-Type: earlier-marker\r\n")
            .1
            .expect("the preceding header is individually valid");

        let marker = b"split-oversized-marker";
        let first_len = MAX_HEADER_LINE_BYTES / 2;
        let mut first = marker.to_vec();
        first.extend(std::iter::repeat_n(b'x', first_len - first.len()));
        frame
            .absorb(&first)
            .1
            .expect("the first fragment is under the ceiling");

        let second = vec![b'x'; MAX_HEADER_LINE_BYTES - first.len() + 1];
        let error = frame
            .absorb(&second)
            .1
            .expect_err("the second fragment must cross the line ceiling");
        let rendered = error.to_string();
        assert!(
            rendered.contains("split-oversized-marker"),
            "the error must retain the accumulated line prefix: {rendered}"
        );
        assert!(
            !rendered.contains("earlier-marker"),
            "the earlier stray header must not hide the rejected line: {rendered}"
        );
    }

    /// Bounding each line is not enough: a peer can send unboundedly many
    /// well-formed short lines and never terminate the block. The running
    /// total is charged across lines, and reset with the frame.
    #[test]
    fn header_lines_summing_past_the_block_ceiling_fail_the_frame() {
        let line = format!("X-Padding: {}\r\n", "p".repeat(1000));
        assert!(
            line.len() < MAX_HEADER_LINE_BYTES,
            "each line must be individually legal, or this would test the line bound"
        );

        let mut frame = FrameParseState::default();
        let mut error = None;
        for _ in 0..(MAX_HEADER_BLOCK_BYTES / line.len() + 2) {
            let (consumed, outcome) = frame.absorb(line.as_bytes());
            assert_eq!(consumed, line.len());
            if let Err(e) = outcome {
                error = Some(e);
                break;
            }
        }

        let error = error.expect("an unterminated header block must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("header block"),
            "the error must name what tripped: {error}"
        );

        // The ceiling itself is legal, so a `>` tightened to `>=` fails here
        // rather than passing everything above.
        let mut frame = FrameParseState::default();
        let filler = format!("X-Padding: {}\r\n", "p".repeat(1000));
        let mut charged = 0;
        while charged + filler.len() <= MAX_HEADER_BLOCK_BYTES {
            frame.absorb(filler.as_bytes()).1.unwrap();
            charged += filler.len();
        }
        let exact = vec![b'p'; MAX_HEADER_BLOCK_BYTES - charged];
        frame
            .absorb(&exact)
            .1
            .expect("a block summing exactly to the ceiling is not past it");

        // A completed frame starts the next one's budget from zero, so a busy
        // connection cannot accumulate its way into a false positive.
        let mut frame = FrameParseState::default();
        for _ in 0..3 {
            frame.absorb(line.as_bytes()).1.unwrap();
        }
        frame.absorb(b"Content-Length: 0\r\n").1.unwrap();
        frame.absorb(b"\r\n").1.unwrap();
        assert_eq!(frame.take_completed_frame(), Some(Vec::new()));
        assert_eq!(frame.header_bytes, 0);
    }

    /// End to end: the ceiling reaches the reader, and the connection fails
    /// rather than draining a body the peer never has to send.
    #[tokio::test]
    async fn an_oversized_declared_body_fails_the_read() {
        let (mut tx, mut reader) = duplex_reader();
        tx.write_all(
            format!("Content-Length: {}\r\n\r\n", MAX_CONTENT_LENGTH_BYTES + 1).as_bytes(),
        )
        .await
        .unwrap();
        drop(tx);

        let error = reader
            .read_message_bytes()
            .await
            .expect_err("a hostile Content-Length must fail the frame");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    /// Repeated cancellation must not desync the stream: the reader loop
    /// re-enters `select!` on every iteration, so a busy connection is
    /// cancelled over and over and the parse state must reset cleanly between
    /// frames.
    #[tokio::test(start_paused = true)]
    async fn repeated_cancellation_never_desyncs_the_stream() {
        let (mut tx, mut reader) = duplex_reader();
        let (head, tail) = PROGRESS.split_at(10);

        for _ in 0..5 {
            tx.write_all(&header_for(PROGRESS)).await.unwrap();
            cancel_a_read(&mut reader).await;
            tx.write_all(head).await.unwrap();
            cancel_a_read(&mut reader).await;
            tx.write_all(tail).await.unwrap();
            // A desync parks the read forever with no EOF to end it. The paused
            // clock auto-advances as soon as nothing else can run, so this bound
            // costs no wall time and turns that hang into a failure.
            let frame = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                reader.read_message_bytes(),
            )
            .await
            .expect("a well-framed stream must not park the reader")
            .unwrap();
            assert_eq!(frame, PROGRESS);
        }
    }
}
