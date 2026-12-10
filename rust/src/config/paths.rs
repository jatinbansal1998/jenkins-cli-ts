//! Where the CLI keeps its files. Written by hand from `src/config-dir.ts`,
//! `src/user-home.ts` and `getJobCacheDir` in `src/jobs.ts`; the `dirs` crate
//! would move macOS config to `Library/Application Support` and lose users'
//! existing files.

use std::path::{Path, PathBuf};

use super::env::{EnvSnapshot, Platform};
use crate::util::js_trim;

pub const CONFIG_FILE_NAME: &str = "jenkins-cli-config.json";
const APP_DIR: &str = "jenkins-cli";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Config file, error and API logs, update state.
    pub config_dir: PathBuf,
    /// Job caches and per-controller state.
    pub cache_dir: PathBuf,
}

impl Paths {
    pub fn resolve(env: &EnvSnapshot, platform: Platform) -> Paths {
        let home = select_user_home(env, platform);
        Paths {
            config_dir: select_config_dir(env, &home, platform),
            cache_dir: select_cache_dir(env, &home, platform),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join(CONFIG_FILE_NAME)
    }
}

fn trimmed(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(js_trim).filter(|v| !v.is_empty())
}

/// `$HOME` wins, except on Windows when it is not a native path (an MSYS or
/// Cygwin `/c/Users/...`), which Windows file APIs cannot open.
fn select_user_home(env: &EnvSnapshot, platform: Platform) -> PathBuf {
    let native = env.native_home.clone().unwrap_or_default();
    let Some(home) = trimmed(&env.home) else {
        return native;
    };
    if platform == Platform::Windows && !is_native_windows_path(home) {
        return native;
    }
    PathBuf::from(home)
}

/// `C:\...`, `C:/...` or a UNC path `\\server\...`.
fn is_native_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let unc = bytes.len() >= 3 && bytes[0] == b'\\' && bytes[1] == b'\\' && bytes[2] != b'\\';
    drive || unc
}

fn select_config_dir(env: &EnvSnapshot, home: &Path, platform: Platform) -> PathBuf {
    if let Some(dir) = trimmed(&env.jenkins_cli_config_dir) {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = trimmed(&env.xdg_config_home) {
        return Path::new(xdg).join(APP_DIR);
    }
    if platform == Platform::Windows
        && let Some(appdata) = trimmed(&env.appdata)
    {
        return Path::new(appdata).join(APP_DIR);
    }
    home.join(".config").join(APP_DIR)
}

fn select_cache_dir(env: &EnvSnapshot, home: &Path, platform: Platform) -> PathBuf {
    match platform {
        Platform::MacOs => home.join("Library").join("Caches").join(APP_DIR),
        Platform::Windows => match trimmed(&env.localappdata) {
            Some(local) => Path::new(local).join(APP_DIR),
            None => home.join("AppData").join("Local").join(APP_DIR),
        },
        Platform::Linux => match trimmed(&env.xdg_cache_home) {
            Some(xdg) => Path::new(xdg).join(APP_DIR),
            None => home.join(".cache").join(APP_DIR),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(home: Option<&str>) -> EnvSnapshot {
        EnvSnapshot {
            home: home.map(str::to_string),
            native_home: Some(PathBuf::from("/native")),
            ..EnvSnapshot::default()
        }
    }

    #[test]
    fn config_dir_precedence() {
        let mut snapshot = env(Some("/h"));
        assert_eq!(
            Paths::resolve(&snapshot, Platform::Linux).config_dir,
            Path::new("/h/.config/jenkins-cli")
        );

        snapshot.appdata = Some("C:\\AppData".to_string());
        assert_eq!(
            Paths::resolve(&snapshot, Platform::Linux).config_dir,
            Path::new("/h/.config/jenkins-cli"),
            "APPDATA only counts on Windows"
        );
        assert_eq!(
            Paths::resolve(&snapshot, Platform::Windows).config_dir,
            Path::new("C:\\AppData").join("jenkins-cli")
        );

        snapshot.xdg_config_home = Some(" /xdg ".to_string());
        assert_eq!(
            Paths::resolve(&snapshot, Platform::Windows).config_dir,
            Path::new("/xdg").join("jenkins-cli"),
            "XDG_CONFIG_HOME beats APPDATA on every OS"
        );

        snapshot.jenkins_cli_config_dir = Some(" /override ".to_string());
        assert_eq!(
            Paths::resolve(&snapshot, Platform::MacOs).config_dir,
            Path::new("/override")
        );

        snapshot.jenkins_cli_config_dir = Some("   ".to_string());
        assert_eq!(
            Paths::resolve(&snapshot, Platform::MacOs).config_dir,
            Path::new("/xdg").join("jenkins-cli"),
            "a blank override is ignored"
        );
    }

    #[test]
    fn home_falls_back_to_native() {
        assert_eq!(
            Paths::resolve(&env(None), Platform::Linux).config_dir,
            Path::new("/native/.config/jenkins-cli")
        );
        assert_eq!(
            Paths::resolve(&env(Some("/c/Users/me")), Platform::Windows).config_dir,
            Path::new("/native").join(".config").join("jenkins-cli"),
            "an MSYS-style HOME is not usable on Windows"
        );
        assert_eq!(
            Paths::resolve(&env(Some("C:\\Users\\me")), Platform::Windows).config_dir,
            Path::new("C:\\Users\\me")
                .join(".config")
                .join("jenkins-cli")
        );
        assert_eq!(
            Paths::resolve(&env(Some("\\\\server\\me")), Platform::Windows).config_dir,
            Path::new("\\\\server\\me")
                .join(".config")
                .join("jenkins-cli")
        );
    }

    #[test]
    fn cache_dir_per_os() {
        let mut snapshot = env(Some("/h"));
        assert_eq!(
            Paths::resolve(&snapshot, Platform::MacOs).cache_dir,
            Path::new("/h/Library/Caches/jenkins-cli")
        );
        assert_eq!(
            Paths::resolve(&snapshot, Platform::Linux).cache_dir,
            Path::new("/h/.cache/jenkins-cli")
        );
        assert_eq!(
            Paths::resolve(&env(Some("C:\\U")), Platform::Windows).cache_dir,
            Path::new("C:\\U")
                .join("AppData")
                .join("Local")
                .join("jenkins-cli")
        );
        snapshot.xdg_cache_home = Some("/xc".to_string());
        snapshot.localappdata = Some("D:\\Local".to_string());
        assert_eq!(
            Paths::resolve(&snapshot, Platform::Linux).cache_dir,
            Path::new("/xc/jenkins-cli")
        );
        assert_eq!(
            Paths::resolve(&snapshot, Platform::MacOs).cache_dir,
            Path::new("/h/Library/Caches/jenkins-cli"),
            "XDG_CACHE_HOME is Linux-only"
        );
    }
}
