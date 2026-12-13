//! The CLI's own state directory: session tokens and the machine identity, each one file,
//! written atomically with owner-only permissions. Never inside a `.grok` directory.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use grokclient::computer::{MachineRecord, MachineStore};
use grokclient::session::{Rng, StoreError, StoredSession, TokenStore};
use grokclient::time::Clock;

/// `$XDG_STATE_HOME/microstation-grokctl`, else `~/.local/state/microstation-grokctl`.
pub fn default_state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("microstation-grokctl")
}

pub struct StateDir {
    dir: PathBuf,
}

impl StateDir {
    pub fn open(dir: &Path) -> Result<Self, String> {
        // Other clients' state (`~/.grok`) is off limits, whatever the user passes.
        if dir.components().any(|c| c.as_os_str() == ".grok") {
            return Err(format!(
                "{} is inside a .grok directory; grokctl keeps its own state elsewhere",
                dir.display()
            ));
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        Ok(Self {
            dir: dir.to_owned(),
        })
    }

    fn read(&self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        match std::fs::read(self.dir.join(name)) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(StoreError),
        }
    }

    /// Temp file, fsync, rename, fsync of the directory.
    fn write(&self, name: &str, data: &[u8]) -> Result<(), StoreError> {
        let tmp = self.dir.join(format!(".{name}.tmp"));
        let result = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(data)?;
            file.sync_all()?;
            std::fs::rename(&tmp, self.dir.join(name))?;
            std::fs::File::open(&self.dir)?.sync_all()
        })();
        result.map_err(|_| StoreError)
    }
}

impl TokenStore for StateDir {
    async fn load(&self) -> Result<Option<StoredSession>, StoreError> {
        Ok(self
            .read("session.bin")?
            .and_then(|d| StoredSession::from_bytes(&d)))
    }

    async fn save(&self, session: &StoredSession) -> Result<(), StoreError> {
        self.write("session.bin", &session.to_bytes())
    }

    async fn clear(&self) -> Result<(), StoreError> {
        match std::fs::remove_file(self.dir.join("session.bin")) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(StoreError),
        }
    }
}

impl MachineStore for StateDir {
    async fn load(&self) -> Result<Option<MachineRecord>, StoreError> {
        Ok(self
            .read("machine.bin")?
            .and_then(|d| MachineRecord::from_bytes(&d)))
    }

    async fn save(&self, record: &MachineRecord) -> Result<(), StoreError> {
        self.write("machine.bin", &record.to_bytes())
    }
}

/// The host's clock, optionally wrong by a fixed number of seconds (to see what the server
/// makes of a device whose clock is off until the first `Date` header corrects it).
pub struct SystemClock {
    pub skew_secs: i64,
}

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> Option<u64> {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| (d.as_millis() as i64 + self.skew_secs * 1000).max(0) as u64)
    }
}

/// The kernel's random source.
pub struct OsRng;

impl Rng for OsRng {
    fn fill(&self, buf: &mut [u8]) {
        use std::io::Read as _;
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(buf))
            .expect("/dev/urandom is readable");
    }
}
