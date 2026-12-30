//! Copy-on-Write (CoW) file cloning for single-file `.redb` databases.
//!
//! Uses platform reflink syscalls (`clonefile` on macOS APFS, `FICLONE` ioctl
//! on Linux XFS/Btrfs) with an optional regular-copy fallback when the
//! underlying filesystem does not support reflinks (e.g. ext4 or cross-device).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Error;

/// Mechanism used to materialize a cloned database file.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CloneMode {
    /// Filesystem Copy-on-Write reflink (`clonefile` on macOS, `FICLONE` on Linux).
    Reflink,
    /// Full file copy fallback when the filesystem does not support reflinks.
    Copy,
}

/// Outcome of cloning one database file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CloneReport {
    pub mode: CloneMode,
    pub bytes: u64,
}

struct TempPathGuard {
    path: PathBuf,
    armed: bool,
}

impl TempPathGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Clone `source` to a new `target` file atomically, preferring a zero-copy
/// filesystem reflink when supported.
///
/// The caller must ensure no active writer holds an exclusive lock on `source`
/// (for example, close any open `redb::Database` handle first).
///
/// Returns `E_ALREADY_EXISTS` if `target` already exists, `E_NOT_FOUND` if
/// `source` does not exist, and `E_COW_UNSUPPORTED` when `allow_copy_fallback`
/// is `false` and the filesystem does not support reflinks.
pub fn clone_file(
    source: &Path,
    target: &Path,
    allow_copy_fallback: bool,
) -> Result<CloneReport, Error> {
    let metadata = match fs::metadata(source) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Error::new(
                "E_NOT_FOUND",
                format!("source database '{}' does not exist", source.display()),
            ));
        }
        Err(error) => {
            return Err(Error::new(
                "E_IO",
                format!("inspect source database '{}': {error}", source.display()),
            ));
        }
    };
    if !metadata.is_file() {
        return Err(Error::new(
            "E_CONFIG",
            format!("source '{}' is not a regular file", source.display()),
        ));
    }
    if target.exists() {
        return Err(Error::new(
            "E_ALREADY_EXISTS",
            format!("target database '{}' already exists", target.display()),
        ));
    }
    let target_parent = target.parent().unwrap_or_else(|| Path::new("."));
    if !target_parent.as_os_str().is_empty() && !target_parent.exists() {
        return Err(Error::new(
            "E_NOT_FOUND",
            format!(
                "target parent directory '{}' does not exist",
                target_parent.display()
            ),
        ));
    }

    let tmp_path = unique_temp_path(target)?;
    let mut guard = TempPathGuard::new(tmp_path.clone());

    let mode = match try_reflink(source, &tmp_path) {
        Ok(()) => CloneMode::Reflink,
        Err(ReflinkError::Unsupported(reason)) => {
            let _ = fs::remove_file(&tmp_path);
            if !allow_copy_fallback {
                return Err(Error::new(
                    "E_COW_UNSUPPORTED",
                    format!(
                        "copy-on-write reflink is not supported for '{}' -> '{}': {reason}",
                        source.display(),
                        target.display()
                    ),
                ));
            }
            fs::copy(source, &tmp_path).map_err(|error| {
                Error::new(
                    "E_IO",
                    format!(
                        "copy '{}' to '{}': {error}",
                        source.display(),
                        target.display()
                    ),
                )
            })?;
            CloneMode::Copy
        }
        Err(ReflinkError::Io(error)) => {
            return Err(Error::new(
                "E_IO",
                format!(
                    "clone '{}' to '{}': {error}",
                    source.display(),
                    target.display()
                ),
            ));
        }
    };

    let bytes = fs::metadata(&tmp_path)
        .map(|meta| meta.len())
        .unwrap_or_else(|_| metadata.len());

    publish_exclusive(&tmp_path, target)?;
    guard.disarm();

    Ok(CloneReport { mode, bytes })
}

fn unique_temp_path(target: &Path) -> Result<PathBuf, Error> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unionid.redb");
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)
        .map_err(|error| Error::new("E_INTERNAL", format!("generate clone temp nonce: {error}")))?;
    let hex: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let pid = std::process::id();
    Ok(parent.join(format!(".{file_name}.unionid-clone-{pid}-{hex}.tmp")))
}

fn publish_exclusive(tmp_path: &Path, target: &Path) -> Result<(), Error> {
    match fs::hard_link(tmp_path, target) {
        Ok(()) => {
            let _ = fs::remove_file(tmp_path);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(Error::new(
            "E_ALREADY_EXISTS",
            format!("target database '{}' already exists", target.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            if target.exists() {
                return Err(Error::new(
                    "E_ALREADY_EXISTS",
                    format!("target database '{}' already exists", target.display()),
                ));
            }
            fs::rename(tmp_path, target).map_err(|rename_err| {
                Error::new(
                    "E_IO",
                    format!(
                        "publish cloned database '{}': {rename_err}",
                        target.display()
                    ),
                )
            })
        }
        Err(error) => Err(Error::new(
            "E_IO",
            format!("publish cloned database '{}': {error}", target.display()),
        )),
    }
}

enum ReflinkError {
    Unsupported(String),
    Io(io::Error),
}

#[cfg(target_os = "macos")]
fn try_reflink(source: &Path, tmp_target: &Path) -> Result<(), ReflinkError> {
    use std::ffi::{CString, c_char, c_int};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> c_int;
    }

    let src_c = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| ReflinkError::Unsupported("source path contains interior NUL".into()))?;
    let dst_c = CString::new(tmp_target.as_os_str().as_bytes())
        .map_err(|_| ReflinkError::Unsupported("target path contains interior NUL".into()))?;

    // SAFETY: `src_c` and `dst_c` are valid NUL-terminated C strings.
    let rc = unsafe { clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // ENOTSUP (45), EXDEV (18), EINVAL (22), ENOTTY (25), EPERM (1)
        Some(45 | 18 | 22 | 25 | 1) => Err(ReflinkError::Unsupported(error.to_string())),
        _ => Err(ReflinkError::Io(error)),
    }
}

#[cfg(target_os = "linux")]
fn try_reflink(source: &Path, tmp_target: &Path) -> Result<(), ReflinkError> {
    use std::ffi::c_int;
    use std::fs::{File, OpenOptions};
    use std::os::unix::io::AsRawFd;

    #[cfg(target_env = "musl")]
    type IoctlReq = c_int;
    #[cfg(not(target_env = "musl"))]
    type IoctlReq = std::ffi::c_ulong;

    // Linux `_IOW(0x94, 9, int)` = 0x4004_9409 (FICLONE)
    const FICLONE: IoctlReq = 0x4004_9409 as IoctlReq;

    unsafe extern "C" {
        fn ioctl(fd: c_int, request: IoctlReq, ...) -> c_int;
    }

    let src_file = File::open(source).map_err(ReflinkError::Io)?;
    let dst_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp_target)
        .map_err(ReflinkError::Io)?;

    // SAFETY: Both file descriptors are valid open files for the duration of the ioctl.
    let rc = unsafe { ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // EOPNOTSUPP (95), EXDEV (18), EINVAL (22), ENOTTY (25), EPERM (1), ETXTBSY (26), EBADF (9)
        Some(95 | 18 | 22 | 25 | 1 | 26 | 9) => Err(ReflinkError::Unsupported(error.to_string())),
        _ => Err(ReflinkError::Io(error)),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn try_reflink(_source: &Path, _tmp_target: &Path) -> Result<(), ReflinkError> {
    Err(ReflinkError::Unsupported(
        "reflink is not implemented on this platform".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;

    #[test]
    fn clone_file_preserves_data_and_isolates_mutations() {
        let dir = std::env::temp_dir().join(format!(
            "unionid-cow-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.redb");
        let dst = dir.join("dst.redb");

        {
            let mut engine = Engine::open_redb(&src).unwrap();
            let resp = engine.execute(
                "type Item =\n  id int\n  name text\ntable items Item\n  key id\ninsert items { id: 1, name: \"origin\" }",
            );
            assert!(resp.ok, "{}", resp.message);
        }

        let report = clone_file(&src, &dst, true).unwrap();
        assert!(report.bytes > 0);
        #[cfg(target_os = "macos")]
        assert_eq!(report.mode, CloneMode::Reflink);

        // Mutate the clone and verify the source database is completely unaffected.
        {
            let mut forked = Engine::open_redb(&dst).unwrap();
            let resp = forked.execute("insert items { id: 2, name: \"branch\" }");
            assert!(resp.ok, "{}", resp.message);
            let check = forked.execute("from items | sort id");
            assert!(check.ok, "{}", check.message);
            assert_eq!(check.rows.len(), 2);
        }
        {
            let mut origin = Engine::open_redb_read_only(&src).unwrap();
            let rows = origin.execute("from items | sort id");
            assert!(rows.ok);
            assert_eq!(rows.rows.len(), 1);
        }

        // Cloning onto an existing target must fail with E_ALREADY_EXISTS.
        let err = clone_file(&src, &dst, true).unwrap_err();
        assert_eq!(err.code, "E_ALREADY_EXISTS");

        // Cloning from a missing source must fail with E_NOT_FOUND.
        let missing = dir.join("missing.redb");
        let err = clone_file(&missing, &dir.join("out.redb"), true).unwrap_err();
        assert_eq!(err.code, "E_NOT_FOUND");

        let _ = fs::remove_dir_all(&dir);
    }
}
