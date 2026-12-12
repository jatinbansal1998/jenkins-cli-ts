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

macro_rules! env_snapshot {
    ($( $field:ident : $ty:ty => $var:literal ),* $(,)?) => {
        /// Every environment variable the CLI reads. `None` means unset; an empty
        /// value stays `Some("")` because some rules treat "set but empty" differently.
        #[derive(Debug, Clone, Default, PartialEq, Eq)]
        pub struct EnvSnapshot {
            $(pub $field: Option<$ty>,)*
            /// The OS account's home directory, independent of `$HOME`.
            pub native_home: Option<PathBuf>,
        }

        impl EnvSnapshot {
            pub fn from_process() -> EnvSnapshot {
                EnvSnapshot {
                    $($field: std::env::var($var).ok().map(Into::into),)*
                    native_home: std::env::home_dir(),
                }
            }
        }
    };
}

env_snapshot! {
    jenkins_url: String => "JENKINS_URL",
    jenkins_user: String => "JENKINS_USER",
    jenkins_api_token: Secret => "JENKINS_API_TOKEN",
    jenkins_branch_param: String => "JENKINS_BRANCH_PARAM",
    jenkins_use_crumb: String => "JENKINS_USE_CRUMB",
    jenkins_timeout_ms: String => "JENKINS_TIMEOUT_MS",
    jenkins_retries: String => "JENKINS_RETRIES",
    jenkins_debug: String => "JENKINS_DEBUG",
    jenkins_cli_config_dir: String => "JENKINS_CLI_CONFIG_DIR",
    home: String => "HOME",
    xdg_config_home: String => "XDG_CONFIG_HOME",
    xdg_cache_home: String => "XDG_CACHE_HOME",
    appdata: String => "APPDATA",
    localappdata: String => "LOCALAPPDATA",
    no_color: String => "NO_COLOR",
    force_color: String => "FORCE_COLOR",
    term: String => "TERM",
    jenkins_cli_keyring_backend: String => "JENKINS_CLI_KEYRING_BACKEND",
    dbus_session_bus_address: String => "DBUS_SESSION_BUS_ADDRESS",
    xdg_runtime_dir: String => "XDG_RUNTIME_DIR",
    ssl_cert_file: String => "SSL_CERT_FILE",
    node_extra_ca_certs: String => "NODE_EXTRA_CA_CERTS",
}

impl EnvSnapshot {
    /// 1.x's rules: `--no-color` wins, then
    /// `FORCE_COLOR` (`0`/`false` turn color off), then `NO_COLOR` or a dumb
    /// terminal, then whether stdout is a terminal.
    pub fn color_enabled(&self, no_color_flag: bool, stdout_is_tty: bool) -> bool {
        if no_color_flag {
            return false;
        }
        if let Some(force) = &self.force_color {
            return !matches!(force.as_str(), "0" | "false");
        }
        self.no_color.is_none() && self.term.as_deref() != Some("dumb") && stdout_is_tty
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
