//! Cross-process advisory lock that serializes plugin install, update,
//! uninstall, rollback and startup cleanup on one state directory.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

pub const LOCK_FILE: &str = "install.lock";
pub const CONFIG_LOCK_FILE: &str = "config.lock";

/// An exclusive lock on `<state>/install.lock`, explicitly unlocked and
/// released when dropped (or when the process dies, whichever comes first).
#[derive(Debug)]
pub struct InstallLock {
    _file: File,
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        // Explicitly unlock the open file description instead of waiting for
        // close so a concurrent fork-before-exec duplicate of the O_CLOEXEC
        // descriptor cannot keep `try_acquire` failing briefly after drop.
        let _ = self._file.unlock();
    }
}

impl InstallLock {
    /// Takes the lock without waiting; `None` means another operation holds it.
    pub fn try_acquire(state: &Path) -> io::Result<Option<Self>> {
        let file = open_lock_file(&state.join(LOCK_FILE))?;
        if try_lock(&file)? {
            Ok(Some(Self { _file: file }))
        } else {
            Ok(None)
        }
    }
}

/// Cross-process blocking exclusive lock on `<state>/config.lock` that
/// serializes `plugins.toml` writes with lockfile publication across hosts
/// sharing the same state directory.
///
/// Lock ordering: always acquire `InstallLock` before `ConfigLock` when both
/// are needed; settings writers take only `ConfigLock`.
#[derive(Debug)]
pub struct ConfigLock {
    _file: File,
}

impl ConfigLock {
    /// Blocks until the exclusive config/publication lock is acquired.
    pub fn acquire(state: &Path) -> io::Result<Self> {
        let file = open_lock_file(&state.join(CONFIG_LOCK_FILE))?;
        file.lock()?;
        Ok(Self { _file: file })
    }
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(path)
}

#[cfg(unix)]
fn try_lock(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    loop {
        // The descriptor stays open for the lifetime of `file`.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EWOULDBLOCK) => return Ok(false),
            Some(libc::EINTR) => continue,
            _ => return Err(error),
        }
    }
}

#[cfg(windows)]
fn try_lock(file: &File) -> io::Result<bool> {
    use std::mem::zeroed;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    // The handle stays open for the lifetime of `file`.
    let mut overlapped: OVERLAPPED = unsafe { zeroed() };
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Ok(false)
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_refused_until_the_first_lets_go() {
        let state = tempfile::tempdir().unwrap();
        let first = InstallLock::try_acquire(state.path()).unwrap().unwrap();
        assert!(InstallLock::try_acquire(state.path()).unwrap().is_none());
        drop(first);
        assert!(InstallLock::try_acquire(state.path()).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn dropping_install_lock_unlocks_even_with_duplicated_descriptor() {
        let state = tempfile::tempdir().unwrap();
        let first = InstallLock::try_acquire(state.path()).unwrap().unwrap();
        let duplicate = first._file.try_clone().unwrap();
        drop(first);
        assert!(InstallLock::try_acquire(state.path()).unwrap().is_some());
        drop(duplicate);
    }
}
