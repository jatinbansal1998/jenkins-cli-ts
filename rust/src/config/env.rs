//! The process environment, read once at startup. Everything downstream takes
//! this snapshot instead of calling `std::env::var`, so tests build one by hand
//! and never mutate the real environment (`set_var` is unsafe in edition 2024).

use std::path::PathBuf;

use crate::secret::Secret;

/// The operating systems the CLI ships for. Path rules differ per OS, and
/// tests exercise every OS's rules on any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
    Windows,
}

impl Platform {
    pub fn current() -> Platform {
        if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(windows) {
            Platform::Windows
        } else {
            Platform::Linux
        }
    }
}

/// Every environment variable the CLI reads. `None` means unset; an empty
/// value stays `Some("")` because some rules treat "set but empty" differently.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvSnapshot {
    pub jenkins_url: Option<String>,
    pub jenkins_user: Option<String>,
    pub jenkins_api_token: Option<Secret>,
    pub jenkins_branch_param: Option<String>,
    pub jenkins_use_crumb: Option<String>,
    pub jenkins_timeout_ms: Option<String>,
    pub jenkins_retries: Option<String>,
    pub jenkins_debug: Option<String>,
    pub jenkins_cli_config_dir: Option<String>,
    pub home: Option<String>,
    pub xdg_config_home: Option<String>,
    pub xdg_cache_home: Option<String>,
    pub appdata: Option<String>,
    pub localappdata: Option<String>,
    pub no_color: Option<String>,
    pub force_color: Option<String>,
    pub term: Option<String>,
    /// `null` disables the OS keychain (the integration suites set it).
    pub ts_keyring_backend: Option<String>,
    pub dbus_session_bus_address: Option<String>,
    pub xdg_runtime_dir: Option<String>,
    /// Extra CA bundles trusted on top of the OS store (plan R4).
    pub ssl_cert_file: Option<String>,
    pub node_extra_ca_certs: Option<String>,
    /// The OS account's home directory, independent of `$HOME`.
    pub native_home: Option<PathBuf>,
}

impl EnvSnapshot {
    pub fn from_process() -> EnvSnapshot {
        let var = |name: &str| std::env::var(name).ok();
        EnvSnapshot {
            jenkins_url: var("JENKINS_URL"),
            jenkins_user: var("JENKINS_USER"),
            jenkins_api_token: var("JENKINS_API_TOKEN").map(Secret::from),
            jenkins_branch_param: var("JENKINS_BRANCH_PARAM"),
            jenkins_use_crumb: var("JENKINS_USE_CRUMB"),
            jenkins_timeout_ms: var("JENKINS_TIMEOUT_MS"),
            jenkins_retries: var("JENKINS_RETRIES"),
            jenkins_debug: var("JENKINS_DEBUG"),
            jenkins_cli_config_dir: var("JENKINS_CLI_CONFIG_DIR"),
            home: var("HOME"),
            xdg_config_home: var("XDG_CONFIG_HOME"),
            xdg_cache_home: var("XDG_CACHE_HOME"),
            appdata: var("APPDATA"),
            localappdata: var("LOCALAPPDATA"),
            no_color: var("NO_COLOR"),
            force_color: var("FORCE_COLOR"),
            term: var("TERM"),
            ts_keyring_backend: var("TS_KEYRING_BACKEND"),
            dbus_session_bus_address: var("DBUS_SESSION_BUS_ADDRESS"),
            xdg_runtime_dir: var("XDG_RUNTIME_DIR"),
            ssl_cert_file: var("SSL_CERT_FILE"),
            node_extra_ca_certs: var("NODE_EXTRA_CA_CERTS"),
            native_home: std::env::home_dir(),
        }
    }

    /// Node's rules, which the TS CLI inherits: `--no-color` wins, then
    /// `FORCE_COLOR` (`0`/`false` turn color off), then `NO_COLOR` or a dumb
    /// terminal, then whether stdout is a terminal.
    pub fn color_enabled(&self, no_color_flag: bool, stdout_is_tty: bool) -> bool {
        if no_color_flag {
            return false;
        }
        if let Some(force) = &self.force_color {
            return !matches!(force.as_str(), "0" | "false");
        }
        if self.no_color.is_some() || self.term.as_deref() == Some("dumb") {
            return false;
        }
        stdout_is_tty
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_follows_node_precedence() {
        let plain = EnvSnapshot::default();
        assert!(plain.color_enabled(false, true));
        assert!(!plain.color_enabled(false, false));
        assert!(!plain.color_enabled(true, true));

        let no_color = EnvSnapshot {
            no_color: Some("1".to_string()),
            ..EnvSnapshot::default()
        };
        assert!(!no_color.color_enabled(false, true));

        let forced = EnvSnapshot {
            force_color: Some("1".to_string()),
            no_color: Some("1".to_string()),
            ..EnvSnapshot::default()
        };
        assert!(forced.color_enabled(false, false));
        assert!(!forced.color_enabled(true, false));

        let forced_off = EnvSnapshot {
            force_color: Some("0".to_string()),
            ..EnvSnapshot::default()
        };
        assert!(!forced_off.color_enabled(false, true));
    }
}
