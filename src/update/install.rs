//! Finding this binary's release asset and replacing the installed binary,
//! ported from `src/update.ts`. New in Rust: the download must match the
//! release's `checksums.txt` before it replaces anything.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::github::{GitHub, Release};
use crate::error::{CliError, ErrorCode};

pub const UPDATE_COMMAND_SELF: &str = "jenkins-cli update";
pub const UPDATE_COMMAND_BREW: &str = "brew upgrade jenkins-cli";
const CHECKSUMS_ASSET: &str = "checksums.txt";

fn update_failed(message: impl Into<String>, hints: Vec<String>) -> CliError {
    CliError::new(ErrorCode::UpdateFailed, message, hints)
}

/// The release asset for an OS (`std::env::consts::OS`), architecture and
/// libc. These names are a contract: installed 1.x binaries look for exactly
/// them (`src/release-targets.ts`), so they must never change.
pub fn release_asset_name(os: &str, arch: &str, musl: bool) -> Option<&'static str> {
    match (os, arch, musl) {
        ("linux", "x86_64", false) => Some("jenkins-cli-linux-x64"),
        ("linux", "x86_64", true) => Some("jenkins-cli-linux-x64-musl"),
        ("linux", "aarch64", false) => Some("jenkins-cli-linux-arm64"),
        ("linux", "aarch64", true) => Some("jenkins-cli-linux-arm64-musl"),
        ("macos", "x86_64", _) => Some("jenkins-cli-darwin-x64"),
        ("macos", "aarch64", _) => Some("jenkins-cli-darwin-arm64"),
        ("windows", "x86_64", _) => Some("jenkins-cli-windows-x64.exe"),
        _ => None,
    }
}

/// This build's asset. libc is known at compile time, so there is no `ldd`
/// probing as in TS: a musl binary only runs where musl is the libc it needs.
pub fn current_asset_name() -> Result<&'static str, CliError> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    release_asset_name(os, arch, cfg!(target_env = "musl")).ok_or_else(|| {
        update_failed(
            format!("No release target found for platform {os} ({arch})."),
            vec![],
        )
    })
}

/// The running binary, with symlinks resolved so an update replaces the real
/// file rather than a link to it (Homebrew links `bin/` into the Cellar).
pub fn current_executable() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?;
    Some(fs::canonicalize(&path).unwrap_or(path))
}

pub fn is_homebrew_managed_path(path: &Path) -> bool {
    let sep = std::path::MAIN_SEPARATOR;
    path.to_string_lossy()
        .contains(&format!("{sep}Cellar{sep}jenkins-cli{sep}"))
}

/// `brew upgrade jenkins-cli` for Homebrew installs, else `jenkins-cli update`.
pub fn preferred_update_command() -> &'static str {
    match current_executable() {
        Some(path) if is_homebrew_managed_path(&path) => UPDATE_COMMAND_BREW,
        _ => UPDATE_COMMAND_SELF,
    }
}

/// The binary `update` would replace. A cargo build (`target/debug`,
/// `target/release`) is refused, as TS refused `bun run src/index.ts`:
/// replacing it with a release binary would only confuse the next build.
pub fn install_target() -> Result<PathBuf, CliError> {
    let path = current_executable()
        .ok_or_else(|| update_failed("Unable to determine the CLI path.", vec![]))?;
    if is_cargo_build_output(&path) {
        return Err(update_failed(
            "Update is not supported when running from source.",
            vec![format!(
                "Install the global CLI and re-run `{UPDATE_COMMAND_SELF}`."
            )],
        ));
    }
    Ok(path)
}

/// Cargo marks every target directory with a `CACHEDIR.TAG` file.
pub fn is_cargo_build_output(path: &Path) -> bool {
    path.ancestors()
        .any(|dir| dir.file_name() == Some("target".as_ref()) && dir.join("CACHEDIR.TAG").is_file())
}

/// The SHA-256 that `checksums.txt` lists for `asset_name`. Each line is
/// `<hex>  <name>` (`sha256sum` output). Exactly one line must name the
/// asset: none means the release can't be verified, and two would let the
/// file disagree with itself.
pub fn expected_checksum(checksums: &str, asset_name: &str) -> Result<String, CliError> {
    let matches: Vec<&str> = checksums
        .lines()
        .filter_map(|line| {
            let (hash, name) = line.trim().split_once(char::is_whitespace)?;
            // sha256sum marks binary mode with `*` before the name.
            let name = name.trim_start();
            let name = name.strip_prefix('*').unwrap_or(name);
            (name == asset_name).then_some(hash)
        })
        .collect();
    let hints = vec![
        format!("The release's {CHECKSUMS_ASSET} must list {asset_name} exactly once."),
        "Download the binary manually from GitHub Releases.".to_string(),
    ];
    match matches.as_slice() {
        [] => Err(update_failed(
            format!("{CHECKSUMS_ASSET} has no checksum for {asset_name}."),
            hints,
        )),
        [hash] if hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) => {
            Ok(hash.to_ascii_lowercase())
        }
        [_] => Err(update_failed(
            format!("{CHECKSUMS_ASSET} has a malformed checksum for {asset_name}."),
            hints,
        )),
        _ => Err(update_failed(
            format!("{CHECKSUMS_ASSET} lists {asset_name} more than once."),
            hints,
        )),
    }
}

/// Downloads `asset_name` from `release`, checks it against the release's
/// `checksums.txt` and moves it over `target`. The download is staged in a
/// temp dir next to `target` (same filesystem, so the final rename is
/// atomic); any failure before the rename leaves `target` untouched.
pub async fn download_and_install(
    github: &GitHub<'_>,
    release: &Release,
    asset_name: &str,
    target: &Path,
) -> Result<(), CliError> {
    let asset = release.asset(asset_name).ok_or_else(|| {
        update_failed(
            format!(
                "Release asset \"{asset_name}\" not found for {}.",
                release.tag_name
            ),
            vec![
                "Ensure the GitHub release includes a platform-specific binary.".to_string(),
                format!("Expected asset name: {asset_name}"),
            ],
        )
    })?;
    let checksums_asset = release.asset(CHECKSUMS_ASSET).ok_or_else(|| {
        update_failed(
            format!("Release {} has no {CHECKSUMS_ASSET}.", release.tag_name),
            vec!["Download the binary manually from GitHub Releases.".to_string()],
        )
    })?;
    let checksums = github
        .download_asset(checksums_asset)
        .await?
        .text()
        .await
        .map_err(|error| {
            update_failed(format!("Failed to read {CHECKSUMS_ASSET}: {error}"), vec![])
        })?;
    let expected = expected_checksum(&checksums, asset_name)?;

    let io_failed = |error: std::io::Error| install_io_error(error, target);
    let parent = target
        .parent()
        .ok_or_else(|| update_failed("Unable to determine the CLI path.", vec![]))?;
    let staging = tempfile::Builder::new()
        .prefix(".jenkins-cli-update-")
        .tempdir_in(parent)
        .map_err(io_failed)?;
    let file_name = if cfg!(windows) {
        "jenkins-cli.exe"
    } else {
        "jenkins-cli"
    };
    let staged = staging.path().join(file_name);

    let mut response = github.download_asset(asset).await?;
    let mut file = fs::File::create(&staged).map_err(io_failed)?;
    // Hashing while streaming avoids holding a 100 MB binary in memory or
    // reading it back from disk.
    let mut hasher = Sha256::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| update_failed(format!("Download interrupted: {error}"), vec![]))?
    {
        hasher.update(&chunk);
        file.write_all(&chunk).map_err(io_failed)?;
    }
    file.sync_all().map_err(io_failed)?;
    drop(file);

    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        return Err(update_failed(
            format!("Checksum mismatch for {asset_name}; the installed binary was not changed."),
            vec![
                format!("Expected SHA-256 {expected}, got {actual}."),
                "The download was corrupted or altered. Try again later.".to_string(),
            ],
        ));
    }

    if cfg!(windows) {
        // A running .exe can't be replaced in place yet, so the verified
        // download is kept for the user to swap in (as TS does).
        let kept = staging.keep();
        return Err(update_failed(
            "In-place updates are not yet perfectly supported on Windows.",
            vec![
                format!(
                    "The update was downloaded to a temporary location: {}",
                    kept.join(file_name).display()
                ),
                format!(
                    "Please close the application and replace your executable ({}) manually.",
                    target.display()
                ),
            ],
        ));
    }

    make_executable(&staged).map_err(io_failed)?;
    fs::rename(&staged, target).map_err(io_failed)?;
    Ok(())
}

fn install_io_error(error: std::io::Error, target: &Path) -> CliError {
    if error.kind() == ErrorKind::PermissionDenied {
        return update_failed(
            "Permission denied while updating the CLI.",
            vec![
                format!("Check permissions for {}.", target.display()),
                "Try reinstalling with the install script.".to_string(),
            ],
        );
    }
    update_failed(format!("Unable to install the update: {error}"), vec![])
}

#[cfg(unix)]
fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The first non-empty line of `<binary> --version`, or `None` if it fails
/// or takes over 5 s. Shown after an update so the user sees what landed.
pub async fn describe_installed_binary(path: &Path) -> Option<String> {
    let run = tokio::process::Command::new(path)
        .arg("--version")
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every row of `NATIVE_RELEASE_TARGETS` in `src/release-targets.ts`.
    #[test]
    fn asset_names_match_the_ts_release_targets() {
        let cases = [
            ("linux", "x86_64", false, "jenkins-cli-linux-x64"),
            ("linux", "x86_64", true, "jenkins-cli-linux-x64-musl"),
            ("linux", "aarch64", false, "jenkins-cli-linux-arm64"),
            ("linux", "aarch64", true, "jenkins-cli-linux-arm64-musl"),
            ("macos", "x86_64", false, "jenkins-cli-darwin-x64"),
            ("macos", "aarch64", false, "jenkins-cli-darwin-arm64"),
            ("windows", "x86_64", false, "jenkins-cli-windows-x64.exe"),
        ];
        for (os, arch, musl, name) in cases {
            assert_eq!(release_asset_name(os, arch, musl), Some(name));
        }
        assert_eq!(release_asset_name("windows", "aarch64", false), None);
        assert_eq!(release_asset_name("freebsd", "x86_64", false), None);
    }

    #[test]
    fn this_build_has_an_asset() {
        let name = current_asset_name().unwrap();
        assert_eq!(cfg!(target_env = "musl"), name.ends_with("-musl"), "{name}");
    }

    #[test]
    fn homebrew_paths_are_recognised() {
        let sep = std::path::MAIN_SEPARATOR;
        let cellar = format!(
            "{sep}opt{sep}homebrew{sep}Cellar{sep}jenkins-cli{sep}1.1.1{sep}bin{sep}jenkins-cli"
        );
        assert!(is_homebrew_managed_path(Path::new(&cellar)));
        let local = format!("{sep}home{sep}me{sep}.local{sep}bin{sep}jenkins-cli");
        assert!(!is_homebrew_managed_path(Path::new(&local)));
    }

    #[test]
    fn cargo_build_output_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir_all(target.join("release")).unwrap();
        let binary = target.join("release").join("jenkins-cli");
        assert!(!is_cargo_build_output(&binary), "no CACHEDIR.TAG yet");
        fs::write(
            target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        assert!(is_cargo_build_output(&binary));
        assert!(!is_cargo_build_output(
            &dir.path().join("bin").join("jenkins-cli")
        ));
        // This test binary itself lives under cargo's target dir.
        assert!(is_cargo_build_output(&std::env::current_exe().unwrap()));
    }

    const HASH_A: &str = "fda599c2a2ccba00a2d772a62bf1edcfdeb3ec81d1b14f121af27c0f596669de";
    const HASH_B: &str = "e75105ec817b8f957e5b279538df6c8922306d7e231535f88d2049d5e54c9985";

    #[test]
    fn checksum_line_must_name_the_asset_exactly_once() {
        let file =
            format!("{HASH_A}  jenkins-cli-linux-x64\n{HASH_B}  jenkins-cli-linux-x64-musl\n");
        assert_eq!(
            expected_checksum(&file, "jenkins-cli-linux-x64").unwrap(),
            HASH_A
        );
        assert_eq!(
            expected_checksum(&file, "jenkins-cli-linux-x64-musl").unwrap(),
            HASH_B
        );
        let binary_mode = format!("{}  *jenkins-cli-linux-x64\r\n", HASH_A.to_uppercase());
        assert_eq!(
            expected_checksum(&binary_mode, "jenkins-cli-linux-x64").unwrap(),
            HASH_A
        );

        let missing = expected_checksum(&file, "jenkins-cli-linux-arm64").unwrap_err();
        assert!(
            missing.message.contains("has no checksum"),
            "{}",
            missing.message
        );
        let twice = format!("{file}{HASH_B}  jenkins-cli-linux-x64\n");
        let duplicate = expected_checksum(&twice, "jenkins-cli-linux-x64").unwrap_err();
        assert!(
            duplicate.message.contains("more than once"),
            "{}",
            duplicate.message
        );
        let malformed =
            expected_checksum("xyz  jenkins-cli-linux-x64\n", "jenkins-cli-linux-x64").unwrap_err();
        assert!(
            malformed.message.contains("malformed"),
            "{}",
            malformed.message
        );
        assert_eq!(malformed.code, ErrorCode::UpdateFailed);
    }
}
