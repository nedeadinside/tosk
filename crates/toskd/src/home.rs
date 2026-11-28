use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use tosk_protocol::paths::{self, LOCK, SOCKET};

pub struct Home {
    pub dir: PathBuf,
    pub socket: PathBuf,
    #[allow(dead_code)]
    lock: File,
}

#[derive(Debug, thiserror::Error)]
pub enum HomeError {
    #[error("cannot find TOSK_HOME: set TOSK_HOME or HOME")]
    NoHome,
    #[error("another toskd is already running")]
    AlreadyRunning,
    #[error("TOSK_HOME: {0}")]
    Io(#[from] io::Error),
}

impl Home {
    /// Resolves `TOSK_HOME`, prepares it and makes it the working directory.
    ///
    /// - returns: `Home` holding the lock, or `HomeError`.
    pub fn prepare() -> Result<Home, HomeError> {
        let dir = paths::home().ok_or(HomeError::NoHome)?;
        let home = Home::prepare_in(dir)?;
        std::env::set_current_dir(&home.dir)?;
        Ok(home)
    }

    /// Creates the home directory, takes the single-instance lock and removes a stale socket.
    ///
    /// - `dir`: absolute home directory.
    /// - returns: `Home` holding the lock, or `HomeError`.
    pub fn prepare_in(dir: PathBuf) -> Result<Home, HomeError> {
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK))?;
        lock.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => HomeError::AlreadyRunning,
            TryLockError::Error(e) => HomeError::Io(e),
        })?;
        let socket = dir.join(SOCKET);
        match fs::remove_file(&socket) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        Ok(Home { dir, socket, lock })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn mode(dir: &std::path::Path) -> u32 {
        fs::metadata(dir).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn creates_missing_dir_with_mode_0700() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a/b/home");
        let home = Home::prepare_in(dir.clone()).unwrap();
        assert!(dir.is_dir());
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(home.dir, dir);
        assert_eq!(home.socket, dir.join("toskd.sock"));
        assert!(dir.join("toskd.lock").is_file());
    }

    #[test]
    fn existing_dir_gets_mode_0700() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("home");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        Home::prepare_in(dir.clone()).unwrap();
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn second_instance_is_already_running() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("home");
        let first = Home::prepare_in(dir.clone()).unwrap();
        assert!(matches!(
            Home::prepare_in(dir.clone()),
            Err(HomeError::AlreadyRunning)
        ));
        drop(first);
        Home::prepare_in(dir).unwrap();
    }

    #[test]
    fn lock_contention_keeps_the_running_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("home");
        let first = Home::prepare_in(dir.clone()).unwrap();
        let _listener = UnixListener::bind(&first.socket).unwrap();
        assert!(Home::prepare_in(dir).is_err());
        assert!(first.socket.exists());
    }

    #[test]
    fn stale_socket_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("home");
        fs::create_dir(&dir).unwrap();
        let socket = dir.join("toskd.sock");
        drop(UnixListener::bind(&socket).unwrap());
        assert!(socket.exists());
        let home = Home::prepare_in(dir).unwrap();
        assert!(!socket.exists());
        UnixListener::bind(&home.socket).unwrap();
    }

    #[test]
    fn existing_lock_file_is_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("home");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("toskd.lock"), "keep").unwrap();
        Home::prepare_in(dir.clone()).unwrap();
        assert_eq!(fs::read_to_string(dir.join("toskd.lock")).unwrap(), "keep");
    }
}
