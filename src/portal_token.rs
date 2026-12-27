//! Local store for the opt-in XDG RemoteDesktop portal restore token.
//!
//! The token is a bearer credential for the user's KDE portal grant, so it is
//! written atomically with mode 0600 in a private state directory. Reading
//! refuses symlinks, files not owned by the current user, or files with any
//! group/other permission bit set. No token value is ever logged or returned
//! in tool metrics.
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TOKEN_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredToken {
    pub version: u32,
    pub token: String,
    pub updated_at_unix: u64,
}

pub fn default_token_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/state"))
        })
        .or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("wayland-mcp").join("portal-restore-token")
}

pub fn token_path_configured(configured: Option<&Path>) -> PathBuf {
    configured.map(Path::to_path_buf).unwrap_or_else(default_token_path)
}

pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 { return false; }
    for (i, c) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => if *c != b'-' { return false; },
            _ => if !c.is_ascii_hexdigit() { return false; },
        }
    }
    true
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else { return Ok(()); };
    if parent.as_os_str().is_empty() || parent.exists() { return Ok(()); }
    let mut b = DirBuilder::new();
    b.recursive(true).mode(0o700);
    b.create(parent).map_err(|e| format!("create portal token directory {}: {e}", parent.display()))
}

fn lock_path(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "portal-token".into());
    path.with_file_name(format!(".{name}.lock"))
}

/// Advisory cross-process lock serializing token read/restore/update. Held while
/// the portal consent/restore request is in flight so concurrent MCP workers do
/// not consume the single-use restore token at the same time.
pub struct TokenLock { file: File }

impl TokenLock {
    pub fn acquire(path: &Path, timeout: Duration) -> Result<Self, String> {
        use std::os::fd::AsRawFd;
        ensure_parent(path)?;
        let lp = lock_path(path);
        let file = OpenOptions::new().read(true).write(true).create(true).mode(0o600)
            .open(&lp).map_err(|e| format!("open portal token lock {}: {e}", lp.display()))?;
        let started = std::time::Instant::now();
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 { return Ok(Self { file }); }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::WouldBlock && err.raw_os_error() != Some(libc::EWOULDBLOCK) && err.raw_os_error() != Some(libc::EAGAIN) {
                return Err(format!("lock portal token {}: {err}", lp.display()));
            }
            if started.elapsed() >= timeout {
                return Err(format!("timed out after {} ms waiting for portal token lock {} (another worker may be waiting on the user consent dialog)", timeout.as_millis(), lp.display()));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for TokenLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN); }
    }
}

pub fn read_token(path: &Path) -> Result<Option<StoredToken>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("inspect portal token file {}: {e}", path.display())),
    };
    if meta.file_type().is_symlink() {
        return Err(format!("portal token file {} is a symlink; refusing to read it", path.display()));
    }
    if !meta.is_file() {
        return Err(format!("portal token path {} is not a regular file", path.display()));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!("portal token file {} has insecure permissions {:04o}; expected 0600", path.display(), mode));
    }
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        return Err(format!("portal token file {} is owned by uid {}, not current uid {}", path.display(), meta.uid(), uid));
    }
    let mut text = String::new();
    File::open(path).map_err(|e| format!("open portal token file {}: {e}", path.display()))?
        .read_to_string(&mut text).map_err(|e| format!("read portal token file {}: {e}", path.display()))?;
    let rec: StoredToken = serde_json::from_str(&text)
        .map_err(|e| format!("portal token file {} is not valid JSON token state: {e}", path.display()))?;
    if rec.version != TOKEN_VERSION {
        return Err(format!("portal token file {} has unsupported version {}", path.display(), rec.version));
    }
    if !is_uuid(&rec.token) {
        return Err(format!("portal token file {} contains a malformed restore token (expected UUID)", path.display()));
    }
    Ok(Some(rec))
}

pub fn save_token(path: &Path, token: &str) -> Result<StoredToken, String> {
    if !is_uuid(token) {
        return Err("portal returned a malformed restore token (expected UUID); refusing to store it".into());
    }
    ensure_parent(path)?;
    let rec = StoredToken {
        version: TOKEN_VERSION,
        token: token.to_string(),
        updated_at_unix: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
    };
    let body = serde_json::to_vec(&rec).map_err(|e| format!("serialize portal token: {e}"))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "portal-token".into());
    let tmp = parent.join(format!(".{stem}.tmp.{}.{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)));
    let write = (|| -> Result<(), String> {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600)
            .open(&tmp).map_err(|e| format!("create temp portal token {}: {e}", tmp.display()))?;
        f.write_all(&body).map_err(|e| format!("write portal token: {e}"))?;
        f.sync_all().map_err(|e| format!("sync portal token: {e}"))?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod portal token: {e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("replace portal token {}: {e}", path.display()))?;
        if let Ok(dir) = File::open(parent) { let _ = dir.sync_all(); }
        Ok(())
    })();
    if write.is_err() { let _ = fs::remove_file(&tmp); }
    write.map(|_| rec)
}

pub fn clear_token(path: &Path) -> Result<bool, String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("remove portal token file {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);
    fn tmpdir() -> PathBuf {
        let p = std::env::temp_dir().join(format!("wayland-mcp-token-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        fs::create_dir_all(&p).unwrap();
        p
    }
    const T1: &str = "64e32ba0-42a7-43e2-b8c6-568d961e4c63";
    const T2: &str = "11111111-2222-3333-4444-555555555555";

    #[test]
    fn uuid_validation() {
        assert!(is_uuid(T1));
        assert!(!is_uuid("not-a-token"));
        assert!(!is_uuid("64e32ba0-42a7-43e2-b8c6-568d961e4c6"));
        assert!(!is_uuid("64e32ba0-42a7-43e2-b8c6-568d961e4c6z"));
    }

    #[test]
    fn save_read_update_clear_roundtrip_with_0600() {
        let dir = tmpdir();
        let path = dir.join("state/wayland-mcp/token");
        assert_eq!(read_token(&path).unwrap(), None);
        let rec = save_token(&path, T1).unwrap();
        assert_eq!(rec.token, T1);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let got = read_token(&path).unwrap().unwrap();
        assert_eq!(got.token, T1);
        save_token(&path, T2).unwrap();
        assert_eq!(read_token(&path).unwrap().unwrap().token, T2);
        assert!(clear_token(&path).unwrap());
        assert!(!clear_token(&path).unwrap());
        assert_eq!(read_token(&path).unwrap(), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn insecure_permissions_and_malformed_token_rejected() {
        let dir = tmpdir();
        let path = dir.join("token");
        save_token(&path, T1).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_token(&path).unwrap_err().contains("insecure permissions"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, b"{\"version\":1,\"token\":\"bad\",\"updated_at_unix\":0}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_token(&path).unwrap_err().contains("malformed"));
        fs::write(&path, b"not json").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_token(&path).unwrap_err().contains("not valid JSON"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn symlink_rejected() {
        let dir = tmpdir();
        let real = dir.join("real");
        fs::write(&real, b"{}").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_token(&link).unwrap_err().contains("symlink"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn lock_blocks_second_holder_until_release() {
        let dir = tmpdir();
        let path = dir.join("token");
        let l1 = TokenLock::acquire(&path, Duration::from_millis(100)).unwrap();
        assert!(TokenLock::acquire(&path, Duration::from_millis(80)).is_err());
        drop(l1);
        let _l2 = TokenLock::acquire(&path, Duration::from_millis(200)).unwrap();
        let _ = fs::remove_dir_all(dir);
    }
}
