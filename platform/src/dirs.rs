//! The user's directories (the `dirs` crate: Known Folders on Windows, XDG on Linux, `~/Library` on macOS).

use std::path::{Path, PathBuf};

/// The user's home directory.
pub fn home() -> Option<PathBuf> {
    ::dirs::home_dir()
}

/// Where the application `app` (its identifier) keeps its data: `~/Library/Application Support/<app>`,
/// `%APPDATA%\<app>`, `~/.local/share/<app>`.
pub fn data(app: &str) -> Option<PathBuf> {
    ::dirs::data_dir().map(|d| d.join(app))
}

/// The cache directory that goes with the data directory `data_dir`: `~/Library/Caches/<app>`,
/// `%LOCALAPPDATA%\<app>`, `~/.cache/<app>` when `data_dir` is the system's place for `<app>`'s data; elsewhere
/// (tests, a data directory moved by hand) `data_dir` itself.
pub fn cache_for(data_dir: &Path) -> PathBuf {
    cache_in(
        data_dir,
        ::dirs::data_dir().as_deref(),
        ::dirs::cache_dir().as_deref(),
    )
}

/// Directories of programs that the `PATH` of an app started from the desktop may lack: on macOS, where an app
/// started from the Dock gets a short `PATH`, the two places Homebrew installs to. None on other systems, where
/// an app gets the user's `PATH`.
pub fn extra_bin_dirs() -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        vec!["/opt/homebrew/bin".into(), "/usr/local/bin".into()]
    } else {
        Vec::new()
    }
}

/// Where the system's webview keeps the data of every app, on systems where that is outside the app's own
/// directories: `~/Library/WebKit` on macOS (one directory per identifier, or per binary name for an unbundled
/// app). None elsewhere: WebView2 and WebKitGTK keep it under the app's data directory.
pub fn webview_data() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        home().map(|home| home.join("Library").join("WebKit"))
    } else {
        None
    }
}

fn cache_in(data_dir: &Path, data_root: Option<&Path>, cache_root: Option<&Path>) -> PathBuf {
    match (data_dir.file_name(), data_dir.parent(), cache_root) {
        (Some(app), Some(parent), Some(cache)) if Some(parent) == data_root => cache.join(app),
        _ => data_dir.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_goes_with_the_systems_data_directory_only() {
        let (data, cache) = (Path::new("home/data"), Path::new("home/cache"));
        assert_eq!(
            cache_in(&data.join("com.x.app"), Some(data), Some(cache)),
            cache.join("com.x.app")
        );
        let elsewhere = Path::new("tmp/data");
        assert_eq!(cache_in(elsewhere, Some(data), Some(cache)), elsewhere);
        assert_eq!(cache_in(elsewhere, None, None), elsewhere);
    }
}
