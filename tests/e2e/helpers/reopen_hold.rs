//! Holding the re-open of a respawned downstream until the test lets it go.

use std::path::Path;
use std::time::{Duration, Instant};

/// Keeps the server from opening any document in its re-open sweep, for as long
/// as the test needs rather than for a time a busy machine may outlast.
pub struct ReopenHold {
    dir: tempfile::TempDir,
}

impl ReopenHold {
    /// Name of the environment variable that takes [`Self::dir`].
    pub const ENV: &str = "KAKEHASHI_E2E_HOLD_REOPEN_DIR";

    pub fn new() -> Self {
        Self {
            dir: tempfile::TempDir::new().expect("create the directory of the hold"),
        }
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Wait until a replacement is up and its re-open is held.
    pub fn wait_until_held(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.dir().join("held").exists() {
            assert!(Instant::now() < deadline, "no re-open began");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Let the re-open go on, and wait until it has opened every document.
    pub fn release(&self) {
        std::fs::write(self.dir().join("release"), "").expect("release the re-open");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.dir().join("repaired").exists() {
            assert!(
                !self.dir().join("incomplete").exists(),
                "the re-open could not open every document"
            );
            assert!(Instant::now() < deadline, "the re-open never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
