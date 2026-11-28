use std::ffi::OsString;
use std::path::PathBuf;

pub const SOCKET: &str = "toskd.sock";
pub const LOCK: &str = "toskd.lock";
pub const LOG: &str = "toskd.log";

/// Returns the tosk home directory from `TOSK_HOME` or `~/.tosk`.
///
/// - returns: absolute home directory, or `None` if it cannot be determined.
pub fn home() -> Option<PathBuf> {
    resolve(std::env::var_os("TOSK_HOME"), std::env::home_dir())
}

/// Picks the tosk home directory from the given `TOSK_HOME` value and user home.
///
/// - `tosk_home`: value of `TOSK_HOME`, if set.
/// - `home_dir`: user home directory, if known.
/// - returns: absolute home directory, or `None` if it cannot be determined.
fn resolve(tosk_home: Option<OsString>, home_dir: Option<PathBuf>) -> Option<PathBuf> {
    match tosk_home.filter(|value| !value.is_empty()) {
        Some(value) => std::path::absolute(value).ok(),
        None => home_dir.map(|dir| dir.join(".tosk")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert_eq!(SOCKET, "toskd.sock");
        assert_eq!(LOCK, "toskd.lock");
        assert_eq!(LOG, "toskd.log");
    }

    #[test]
    fn tosk_home_wins_over_home_dir() {
        assert_eq!(
            resolve(Some("/srv/tosk".into()), Some("/home/user".into())),
            Some(PathBuf::from("/srv/tosk"))
        );
    }

    #[test]
    fn empty_tosk_home_falls_back_to_home_dir() {
        assert_eq!(
            resolve(Some("".into()), Some("/home/user".into())),
            Some(PathBuf::from("/home/user/.tosk"))
        );
    }

    #[test]
    fn relative_tosk_home_is_made_absolute() {
        let expected = std::env::current_dir().unwrap().join("rel/tosk");
        assert_eq!(
            resolve(Some("rel/tosk".into()), Some("/home/user".into())),
            Some(expected)
        );
    }

    #[test]
    fn unset_tosk_home_uses_home_dir() {
        assert_eq!(
            resolve(None, Some("/home/user".into())),
            Some(PathBuf::from("/home/user/.tosk"))
        );
    }

    #[test]
    fn unknown_home_dir_gives_none() {
        assert_eq!(resolve(None, None), None);
        assert_eq!(resolve(Some("".into()), None), None);
    }

    #[test]
    fn tosk_home_works_without_home_dir() {
        assert_eq!(
            resolve(Some("/srv/tosk".into()), None),
            Some(PathBuf::from("/srv/tosk"))
        );
    }
}
