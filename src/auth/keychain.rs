//! OS secure storage for Jenkins API tokens, compatible with what released 1.x
//! binaries (cross-keychain) wrote.
//!
//! - macOS: every call runs `/usr/bin/security`. Items 1.x created trust that
//!   tool, so reading them through it never shows an access dialog; a Rust
//!   binary calling Security.framework itself would (plan R2).
//! - Linux: Secret Service through the `keyring` crate. Released 1.x Linux
//!   builds stored through the same crate (cross-keychain's native module);
//!   builds without it fell back to `secret-tool`, whose items carry no
//!   `target` attribute and which keyring's `{service, username}` search
//!   still finds.
//! - Windows: Credential Manager through `keyring`, target
//!   `jenkins-cli:<account>` as 1.x's PowerShell backend wrote it.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use crate::config::env::EnvSnapshot;
use crate::error::CliError;
use crate::util::{js_trim, normalize_url};

pub const SERVICE: &str = "jenkins-cli";

/// Why a keychain call failed. The text is shown to the user as a hint.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct KeychainError(pub String);

/// Stable, versioned account name for a profile's keychain entry:
/// `v1.` + base64url(sha256(JSON.stringify([profile, normalizedUrl]))).
/// The digest keeps names short and does not reveal the profile or host.
pub fn account_for(profile_name: &str, jenkins_url: &str) -> Result<String, CliError> {
    let trimmed = js_trim(profile_name);
    let name = if trimmed.is_empty() {
        "default"
    } else {
        trimmed
    };
    let url = normalize_url(jenkins_url)?;
    // serde_json escapes strings exactly as JSON.stringify for this input
    // (locked by the golden vectors in tests/keychain_accounts.rs).
    let payload = serde_json::to_string(&[name, url.as_str()]).unwrap_or_default();
    let digest = Sha256::digest(payload.as_bytes());
    Ok(format!("v1.{}", URL_SAFE_NO_PAD.encode(digest)))
}

/// The OS keychain, or nothing when `JENKINS_CLI_KEYRING_BACKEND=null`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keychain {
    enabled: bool,
    /// Linux only: a D-Bus session bus address is known, so connecting to
    /// Secret Service can be tried. Without one there is no session (SSH,
    /// containers) and asking would only fail slowly.
    session_bus_known: bool,
}

impl Keychain {
    pub fn from_env(env: &EnvSnapshot) -> Keychain {
        let runtime_bus = env
            .xdg_runtime_dir
            .as_deref()
            .is_some_and(|dir| std::path::Path::new(dir).join("bus").exists());
        Keychain {
            enabled: env.jenkins_cli_keyring_backend.as_deref() != Some("null"),
            session_bus_known: env.dbus_session_bus_address.is_some() || runtime_bus,
        }
    }

    #[cfg(test)]
    pub fn disabled() -> Keychain {
        Keychain {
            enabled: false,
            session_bus_known: false,
        }
    }

    /// The store's name in messages.
    pub fn label(&self) -> &'static str {
        if !self.enabled {
            return "OS secure store";
        }
        if cfg!(target_os = "macos") {
            "macOS Keychain"
        } else if cfg!(windows) {
            "Windows Credential Manager"
        } else if cfg!(target_os = "linux") {
            "Freedesktop Secret Service"
        } else {
            "OS secure store"
        }
    }

    /// True when the store answers. False means the token stays in the
    /// config file as plaintext, as in 1.x. True does not promise a write
    /// succeeds: on Linux a locked collection may still ask to be unlocked,
    /// so callers handle the `set_token` error.
    pub fn is_available(&self) -> bool {
        self.enabled && os::is_available(self.session_bus_known)
    }

    /// The stored token, or `None` when there is none.
    pub fn get_token(&self, account: &str) -> Result<Option<String>, KeychainError> {
        // cross-keychain's null backend answers "no such token", so callers
        // report a missing token rather than a read failure, as 1.x did.
        if !self.enabled {
            return Ok(None);
        }
        os::get(account)
            .map_err(|detail| KeychainError(format!("Failed to read the token: {detail}")))
    }

    pub fn set_token(&self, account: &str, token: &str) -> Result<(), KeychainError> {
        if !self.enabled {
            return Err(KeychainError(
                "The OS keychain is disabled (JENKINS_CLI_KEYRING_BACKEND=null).".to_string(),
            ));
        }
        os::set(account, token)
            .map_err(|detail| KeychainError(format!("Failed to store the token: {detail}")))
    }

    /// Best effort: true when an entry was removed.
    pub fn delete_token(&self, account: &str) -> bool {
        self.enabled && os::delete(account)
    }

    /// Writes `token` and reads it back. `Ok(true)` when the stored value
    /// matches, `Ok(false)` when verification failed, `Err` on store failure.
    pub fn set_verified(&self, account: &str, token: &str) -> Result<bool, KeychainError> {
        self.set_token(account, token)?;
        Ok(self.get_token(account)?.as_deref() == Some(token))
    }

    /// Deletes an entry and confirms it is gone.
    pub fn delete_verified(&self, account: &str) -> bool {
        if !self.enabled {
            return false;
        }
        self.delete_token(account);
        matches!(self.get_token(account), Ok(None))
    }

    /// Restores a prior entry (`None` means delete); false if rollback failed.
    pub fn restore(&self, account: &str, prior: Option<&str>) -> bool {
        match prior {
            Some(token) => self.set_token(account, token).is_ok(),
            None => self.delete_verified(account),
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::time::Duration;

    use super::bounded;
    use super::{SERVICE, js_trim};

    /// By absolute path: a `security` earlier on PATH must never see the token.
    const SECURITY: &str = "/usr/bin/security";
    /// `security` exits 44 (errSecItemNotFound) when there is no such item.
    const NOT_FOUND: i32 = 44;
    /// cross-keychain's limit in 1.x. A call waiting on an access dialog
    /// nobody answers then fails, and the caller can print recovery hints.
    const LIMIT: Duration = Duration::from_secs(10);
    /// `security -i` reads each command line into a 4096-byte buffer. A
    /// longer line is cut, and the cut quoted token still parses, so `-U`
    /// would replace the stored token with its prefix.
    const MAX_LINE_BYTES: usize = 4095;

    /// `show-keychain-info` answers at once, without a dialog, when the
    /// default keychain is locked and no GUI can unlock it. A write would
    /// otherwise wait out a timeout before failing.
    pub fn is_available(_session_bus_known: bool) -> bool {
        bounded::run(SECURITY, &["show-keychain-info"], None, LIMIT)
            .is_ok_and(|output| output.status.success())
    }

    /// 1.x trimmed what it read, so a token stored with surrounding spaces
    /// reads back as 1.x returned it.
    pub fn get(account: &str) -> Result<Option<String>, String> {
        Ok(read_exact(account)?.map(|token| js_trim(&token).to_string()))
    }

    /// The stored password without the newline `-w` appends.
    fn read_exact(account: &str) -> Result<Option<String>, String> {
        let output = bounded::run(
            SECURITY,
            &["find-generic-password", "-s", SERVICE, "-a", account, "-w"],
            None,
            LIMIT,
        )?;
        match output.status.code() {
            Some(0) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                Ok(Some(
                    stdout.strip_suffix('\n').unwrap_or(&stdout).to_string(),
                ))
            }
            Some(NOT_FOUND) => Ok(None),
            code => Err(format!(
                "Keychain operation failed with code {}",
                code.unwrap_or(-1)
            )),
        }
    }

    /// Sends the command on stdin through `security -i`, so the token never
    /// appears in argv where `ps` shows it (1.x passed it as `-w <token>`).
    /// `security -i` exits 0 even when a command fails, so the write is
    /// confirmed by reading it back exactly.
    pub fn set(account: &str, token: &str) -> Result<(), String> {
        // `-w` prints a password holding a control character as hex, so such
        // a token could be stored but never read back as written.
        if token.chars().any(char::is_control) {
            return Err("The token contains a control character or line break.".to_string());
        }
        let line = format!(
            "add-generic-password -U -s {} -a {} -w {}\n",
            quote(SERVICE),
            quote(account),
            quote(token)
        );
        if line.len() > MAX_LINE_BYTES {
            return Err("The token is too long for the macOS Keychain.".to_string());
        }
        let output = bounded::run(SECURITY, &["-i"], Some(&line), LIMIT)?;
        if read_exact(account)?.as_deref() == Some(token) {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            "The keychain did not keep the token.".to_string()
        } else {
            stderr
        })
    }

    pub fn delete(account: &str) -> bool {
        bounded::run(
            SECURITY,
            &["delete-generic-password", "-s", SERVICE, "-a", account],
            None,
            LIMIT,
        )
        .is_ok_and(|output| output.status.success())
    }

    /// `security -i` splits its input line like a shell: double quotes group
    /// a word, and a backslash escapes the next character inside them.
    fn quote(value: &str) -> String {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// A child process with a deadline. Used by the macOS backend; compiled for
/// tests on every Unix so Linux CI checks the deadline too.
#[cfg(any(target_os = "macos", all(test, unix)))]
mod bounded {
    use std::io::{Read, Write};
    use std::process::{Command, Output, Stdio};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    /// Runs `program`, feeding it `input`, and kills it once `limit` passes.
    pub fn run(
        program: &str,
        args: &[&str],
        input: Option<&str>,
        limit: Duration,
    ) -> Result<Output, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        // Drained on their own threads: a child blocked on a full pipe never exits.
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);
        let deadline = Instant::now() + limit;
        // Written on its own thread too: a child that never reads its input
        // blocks a write larger than the pipe buffer (which XNU can shrink to
        // 512 bytes under memory pressure), and the deadline must still fire.
        // Killing the child breaks the pipe, which ends the write. Dropping
        // stdin sends EOF.
        let writer = match (input, child.stdin.take()) {
            (Some(input), Some(mut stdin)) => {
                let input = input.to_owned();
                Some(thread::spawn(move || stdin.write_all(input.as_bytes())))
            }
            _ => None,
        };
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} did not answer within {} s; a keychain access dialog may be waiting.",
                    limit.as_secs()
                ));
            }
            thread::sleep(Duration::from_millis(10));
        };
        if let Some(writer) = writer {
            writer
                .join()
                .map_err(|_| "The input writer panicked.".to_string())?
                .map_err(|error| error.to_string())?;
        }
        Ok(Output {
            status,
            stdout: collect(stdout),
            stderr: collect(stderr),
        })
    }

    fn drain(mut pipe: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }

    fn collect(reader: Option<JoinHandle<Vec<u8>>>) -> Vec<u8> {
        reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn returns_the_output_of_a_child_that_finishes_in_time() {
            let output = run("cat", &[], Some("line\n"), Duration::from_secs(10)).unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, b"line\n");
        }

        #[test]
        fn kills_a_child_that_never_reads_its_input() {
            let input = "x".repeat(1 << 20);
            let error =
                run("sleep", &["30"], Some(&input), Duration::from_millis(200)).unwrap_err();
            assert!(error.contains("did not answer within"), "{error}");
        }

        #[test]
        fn kills_a_child_that_outlives_the_limit() {
            let error = run("sleep", &["30"], None, Duration::from_millis(200)).unwrap_err();
            assert!(error.contains("did not answer within"), "{error}");
        }
    }
}

/// Shared by Linux and Windows: entries are tried in order, so Windows can
/// read the 1.x target first and an older native target second.
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod store {
    use keyring::{Entry, Error};

    pub fn read_first(entries: &[Entry]) -> Result<Option<String>, String> {
        for entry in entries {
            match entry.get_password() {
                Ok(token) => return Ok(Some(token)),
                Err(Error::NoEntry) => continue,
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(None)
    }

    pub fn delete_all(entries: &[Entry]) -> bool {
        let mut deleted = false;
        for entry in entries {
            deleted |= entry.delete_credential().is_ok();
        }
        deleted
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use keyring::credential::CredentialBuilderApi;

        fn mock_entry(user: &str) -> Entry {
            let credential = keyring::mock::MockCredentialBuilder {}
                .build(None, super::super::SERVICE, user)
                .unwrap();
            Entry::new_with_credential(credential)
        }

        #[test]
        fn reads_the_first_entry_that_has_a_token() {
            let current = mock_entry("current");
            let older = mock_entry("older");
            assert_eq!(read_first(&[current, older]), Ok(None));

            let current = mock_entry("current");
            let older = mock_entry("older");
            older.set_password("from-older").unwrap();
            assert_eq!(
                read_first(&[current, older]).unwrap().as_deref(),
                Some("from-older")
            );

            let current = mock_entry("current");
            let older = mock_entry("older");
            current.set_password("from-current").unwrap();
            older.set_password("from-older").unwrap();
            assert_eq!(
                read_first(&[current, older]).unwrap().as_deref(),
                Some("from-current")
            );
        }

        #[test]
        fn store_failures_are_errors_not_missing_tokens() {
            let broken = mock_entry("broken");
            let mock: &keyring::mock::MockCredential =
                broken.get_credential().downcast_ref().unwrap();
            mock.set_error(Error::NoStorageAccess("locked".into()));
            assert!(read_first(&[broken]).is_err());
        }

        #[test]
        fn delete_reports_whether_anything_was_removed() {
            let present = mock_entry("present");
            present.set_password("t").unwrap();
            assert!(delete_all(&[present, mock_entry("absent")]));
            assert!(!delete_all(&[mock_entry("absent")]));
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod os {
    use keyring::Entry;
    #[cfg(target_os = "linux")]
    use keyring::Error;

    use super::SERVICE;
    use super::store::{delete_all, read_first};

    fn entries(account: &str) -> Result<Vec<Entry>, String> {
        #[cfg(target_os = "windows")]
        {
            // 1.x PowerShell target first, then keyring's default (`<account>.jenkins-cli`).
            let current = Entry::new_with_target(&format!("{SERVICE}:{account}"), SERVICE, account);
            let older = Entry::new(SERVICE, account);
            Ok(vec![
                current.map_err(|e| e.to_string())?,
                older.map_err(|e| e.to_string())?,
            ])
        }
        #[cfg(target_os = "linux")]
        Entry::new(SERVICE, account)
            .map(|e| vec![e])
            .map_err(|e| e.to_string())
    }

    pub fn is_available(session_bus_known: bool) -> bool {
        #[cfg(target_os = "windows")]
        {
            let _ = session_bus_known;
            true
        }
        #[cfg(target_os = "linux")]
        {
            // Lookup for a nonexistent entry reaches the daemon without unlocking.
            session_bus_known
                && matches!(
                    Entry::new(SERVICE, "availability-probe").and_then(|e| e.get_password()),
                    Ok(_) | Err(Error::NoEntry)
                )
        }
    }

    pub fn get(account: &str) -> Result<Option<String>, String> {
        let token = read_first(&entries(account)?)?;
        #[cfg(target_os = "linux")]
        // 1.x `secret-tool` kept its trailing newline and stripped it on read.
        let token = token.map(|t| {
            t.strip_suffix("\r\n")
                .or_else(|| t.strip_suffix('\n'))
                .unwrap_or(&t)
                .to_string()
        });
        Ok(token)
    }

    pub fn set(account: &str, token: &str) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        let entry = Entry::new_with_target(&format!("{SERVICE}:{account}"), SERVICE, account);
        #[cfg(target_os = "linux")]
        let entry = Entry::new(SERVICE, account);
        entry
            .and_then(|e| e.set_password(token))
            .map_err(|e| e.to_string())
    }

    pub fn delete(account: &str) -> bool {
        entries(account).is_ok_and(|e| delete_all(&e))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod os {
    pub fn is_available(_session_bus_known: bool) -> bool {
        false
    }

    pub fn get(_account: &str) -> Result<Option<String>, String> {
        Err("No OS keychain is supported on this platform.".to_string())
    }

    pub fn set(_account: &str, _token: &str) -> Result<(), String> {
        Err("No OS keychain is supported on this platform.".to_string())
    }

    pub fn delete(_account: &str) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_backend_disables_the_keychain() {
        let env = EnvSnapshot {
            jenkins_cli_keyring_backend: Some("null".to_string()),
            dbus_session_bus_address: Some("unix:path=/x".to_string()),
            ..EnvSnapshot::default()
        };
        let keychain = Keychain::from_env(&env);
        assert!(!keychain.is_available());
        assert_eq!(keychain.label(), "OS secure store");
        assert_eq!(keychain.get_token("v1.x"), Ok(None));
        assert!(!keychain.delete_token("v1.x"));
    }

    /// Without a bus address, `os::is_available` returns before it connects.
    #[test]
    fn no_session_bus_is_known_without_an_address_or_runtime_socket() {
        let runtime = tempfile::TempDir::new().unwrap();
        let env = EnvSnapshot {
            xdg_runtime_dir: Some(runtime.path().display().to_string()),
            ..EnvSnapshot::default()
        };
        assert!(!Keychain::from_env(&env).session_bus_known);
        std::fs::write(runtime.path().join("bus"), "").unwrap();
        assert!(Keychain::from_env(&env).session_bus_known);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_without_a_session_bus_is_unavailable() {
        assert!(!Keychain::from_env(&EnvSnapshot::default()).is_available());
    }
}
