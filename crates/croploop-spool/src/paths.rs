//! Spool location: the app cache folder, never `/tmp` (tmpfs on
//! many Linux distributions, flushed at boot — plan §7).
//!
//! - Linux: `$XDG_CACHE_HOME/CropLoop/` (fallback `~/.cache/CropLoop/`)
//! - macOS: `~/Library/Caches/CropLoop/`
//! - Windows: `%LOCALAPPDATA%\CropLoop\Cache\`

use std::path::PathBuf;

/// Which OS's convention to apply. Split out from `cfg!` so the
/// mapping is unit-testable on any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    Linux,
    MacOs,
    Windows,
}

impl HostOs {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            HostOs::Windows
        } else if cfg!(target_os = "macos") {
            HostOs::MacOs
        } else {
            HostOs::Linux
        }
    }
}

/// Cache directory for `os`, reading environment through `getenv`
/// (injected for tests). `None` when the needed variable is unset
/// and no fallback exists.
pub fn cache_dir_for(os: HostOs, getenv: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    match os {
        HostOs::Linux => {
            if let Some(xdg) = getenv("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
                Some(PathBuf::from(xdg).join("CropLoop"))
            } else {
                getenv("HOME").map(|home| PathBuf::from(home).join(".cache").join("CropLoop"))
            }
        }
        HostOs::MacOs => getenv("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Caches")
                .join("CropLoop")
        }),
        HostOs::Windows => {
            getenv("LOCALAPPDATA").map(|base| PathBuf::from(base).join("CropLoop").join("Cache"))
        }
    }
}

/// Cache directory on this host, from the real environment.
pub fn cache_dir() -> Option<PathBuf> {
    cache_dir_for(HostOs::current(), &|name| std::env::var(name).ok())
}

/// Create the cache directory (and parents) with private
/// permissions on Unix (0700). Existing directories are left as-is.
pub fn ensure_cache_dir() -> std::io::Result<PathBuf> {
    let dir = cache_dir().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "cannot determine app cache directory",
        )
    })?;
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| {
            owned
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn cache_paths_per_os() {
        let linux = env(&[("XDG_CACHE_HOME", "/home/a/.cache"), ("HOME", "/home/a")]);
        assert_eq!(
            cache_dir_for(HostOs::Linux, &linux),
            Some(PathBuf::from("/home/a/.cache/CropLoop"))
        );
        let linux_fallback = env(&[("HOME", "/home/a")]);
        assert_eq!(
            cache_dir_for(HostOs::Linux, &linux_fallback),
            Some(PathBuf::from("/home/a/.cache/CropLoop"))
        );
        let mac = env(&[("HOME", "/Users/a")]);
        assert_eq!(
            cache_dir_for(HostOs::MacOs, &mac),
            Some(PathBuf::from("/Users/a/Library/Caches/CropLoop"))
        );
        let win = env(&[("LOCALAPPDATA", "C:\\Users\\a\\AppData\\Local")]);
        assert_eq!(
            cache_dir_for(HostOs::Windows, &win),
            Some(
                PathBuf::from("C:\\Users\\a\\AppData\\Local")
                    .join("CropLoop")
                    .join("Cache")
            )
        );
        assert_eq!(cache_dir_for(HostOs::Windows, &env(&[])), None);
    }
}
