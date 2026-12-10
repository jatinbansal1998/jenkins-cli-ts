//! The `auth` command group. Ported from `src/commands/login.ts`,
//! `auth-status.ts`, `auth-profile.ts` and `browser.ts`.

use std::process::{Command, Stdio};

use serde::Serialize;

use crate::auth::diagnostics::{
    AuthDiagnostics, AuthOptions, CredentialResolution, ProbeKind, UnexpectedReason,
    diagnose_authentication, resolve_auth_credentials,
};
use crate::auth::keychain::{Keychain, account_for};
use crate::auth::profiles::{ProfileStore, unknown_profile_error};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::{AuthCommand, LoginArgs};
use crate::config::file::{
    DEFAULT_PROFILE_NAME, JenkinsConfig, KEYCHAIN_TOKEN_SENTINEL, ProfileConfig, TokenStorage,
    normalize_profile_name, read_config, write_config,
};
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::jenkins::urls::encode_uri_component;
use crate::output::{emit_json_success, print_hint, print_line, print_ok};
use crate::prompts::{self, Text, Validator, operation_cancelled};
use crate::secret::Secret;
use crate::util::{js_trim, normalize_optional_string, normalize_url};

const DEFAULT_BRANCH_PARAM: &str = "BRANCH";
const LOGOUT_LOCAL_ONLY_HINT: &str = "Local credentials were removed. The Jenkins-side API token is not revoked; delete it from the Jenkins user configuration page if needed.";

pub async fn run(
    ctx: &Context,
    global: &GlobalArgs,
    command: &AuthCommand,
) -> Result<(), CliError> {
    // `--quiet` implies `--non-interactive`, as the yargs middleware did.
    let non_interactive = global.non_interactive || global.quiet;
    let options = AuthOptions {
        profile: global.profile.clone(),
        url: global.url.clone(),
        user: global.user.clone(),
        api_token: global
            .token
            .as_ref()
            .map(|token| token.expose().to_string()),
    };
    let store = ProfileStore {
        paths: ctx.paths.clone(),
        keychain: Keychain::from_env(&ctx.env),
    };
    match command {
        AuthCommand::Login(args) => login(ctx, args, non_interactive),
        AuthCommand::Status(_) => status(ctx, &options, global.json).await,
        AuthCommand::List(_) => list(&store, global.json),
        AuthCommand::Use(args) => {
            let (name, changed) = store.select(&args.name)?;
            if changed {
                print_line(&format!("OK: Default profile set to \"{name}\"."));
            } else {
                print_line(&format!("OK: Profile \"{name}\" is already the default."));
            }
            Ok(())
        }
        AuthCommand::Current(_) => current(ctx, &options, global.json),
        AuthCommand::Rename(args) => {
            let result = store.rename(&args.old, &args.new)?;
            if !result.changed {
                print_line(&format!(
                    "OK: Profile \"{}\" already has that name.",
                    result.to
                ));
                return Ok(());
            }
            print_line(&format!(
                "OK: Renamed profile \"{}\" to \"{}\".",
                result.from, result.to
            ));
            if result.is_default {
                print_line(&format!("OK: Default profile is \"{}\".", result.to));
            }
            Ok(())
        }
        AuthCommand::Logout(args) => logout(
            &store,
            global.profile.as_deref(),
            flag(args.all, args.no_all) == Some(true),
            non_interactive,
        ),
    }
}

// --- status -----------------------------------------------------------------

async fn status(ctx: &Context, options: &AuthOptions, json: bool) -> Result<(), CliError> {
    let result = diagnose_authentication(options, ctx).await;
    if json {
        if !result.success {
            return Err(auth_failure(&result));
        }
        emit_json_success("auth status", &result);
        return Ok(());
    }
    print_line(&format_auth_report(&result));
    print_line("");
    if result.success {
        print_line("OK: Authentication is working.");
        return Ok(());
    }
    Err(auth_failure(&result))
}

fn labelled(label: &str, value: &str) -> String {
    format!("{label:<18}{value}")
}

fn format_auth_report(result: &AuthDiagnostics) -> String {
    let credentials = &result.credentials;
    let probe = result.probe.as_ref();
    let mut fields = vec![
        labelled("Profile:", non_empty_or_unknown(&credentials.profile_label)),
        labelled("Controller:", unknown(credentials.controller.as_deref())),
        labelled("Username:", unknown(credentials.username.as_deref())),
        labelled(
            "Token storage:",
            unknown(credentials.token_storage.as_deref()),
        ),
        labelled("Token present:", yes_no(credentials.token_present)),
        labelled(
            "Authenticated:",
            match probe.map(|probe| probe.kind) {
                Some(ProbeKind::Authenticated) => "Yes",
                Some(ProbeKind::Anonymous | ProbeKind::Unauthorized) => "No",
                _ => "Unknown",
            },
        ),
        labelled(
            "Jenkins user:",
            unknown(probe.and_then(|probe| probe.jenkins_user.as_deref())),
        ),
        labelled(
            "Jenkins version:",
            unknown(probe.and_then(|probe| probe.jenkins_version.as_deref())),
        ),
        labelled("Config file:", &result.config_file),
    ];
    if let Some(location) = probe.and_then(|probe| probe.redirect_location.as_deref()) {
        fields.push(labelled("Redirect:", location));
    }
    fields.join("\n")
}

fn unknown(value: Option<&str>) -> &str {
    value.unwrap_or("Unknown")
}

fn non_empty_or_unknown(value: &str) -> &str {
    if value.is_empty() { "Unknown" } else { value }
}

fn yes_no(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "Yes",
        Some(false) => "No",
        None => "Unknown",
    }
}

fn auth_failure(result: &AuthDiagnostics) -> CliError {
    let credentials = &result.credentials;
    let probe = result.probe.as_ref();
    if let Some(problem) = &credentials.problem {
        return problem.to_error();
    }
    let probe_hints = probe_context_hints(result);
    if credentials.keychain_read_error {
        let mut hints = vec![
            "Unlock the login keychain / keyring and try again.".to_string(),
            format!(
                "Run `jenkins-cli auth login --profile {}` to store the token again.",
                credentials.profile_label
            ),
        ];
        hints.extend(probe_hints);
        return CliError::new(
            ErrorCode::JenkinsAuthError,
            "The Jenkins API token secure store is inaccessible.",
            hints,
        );
    }
    if credentials.token_present == Some(false) {
        let mut hints = vec![if credentials.profile_label == "Environment" {
            "Set JENKINS_API_TOKEN or run `jenkins-cli auth login`.".to_string()
        } else {
            format!(
                "Run `jenkins-cli auth login --profile {}` to store a token.",
                credentials.profile_label
            )
        }];
        hints.extend(probe_hints);
        return CliError::new(
            ErrorCode::CredentialsMissing,
            "No Jenkins API token was found.",
            hints,
        );
    }
    let relogin = "Check the username and API token, then run `jenkins-cli auth login` again.";
    let check_controller = "Check the Jenkins controller, reverse proxy, and SSO configuration.";
    let failure = |code: ErrorCode, message: String, hint: &str| {
        CliError::new(code, message, vec![hint.to_string()])
    };
    let Some(probe) = probe else {
        return failure(
            ErrorCode::JenkinsAuthError,
            "Authentication could not be confirmed.".to_string(),
            "Check the Jenkins controller and run the command again.",
        );
    };
    match probe.kind {
        ProbeKind::Unauthorized => failure(
            ErrorCode::JenkinsAuthError,
            "Jenkins rejected the supplied credentials (HTTP 401).".to_string(),
            relogin,
        ),
        ProbeKind::Forbidden => CliError::new(
            ErrorCode::JenkinsAuthError,
            "Jenkins denied access to the identity endpoint (HTTP 403), so authentication could not be confirmed.",
            vec![
                "Check whether this Jenkins user may access /whoAmI/api/json.".to_string(),
                "A 403 does not prove that the API token is invalid.".to_string(),
            ],
        ),
        ProbeKind::Redirect => failure(
            ErrorCode::JenkinsLoginRedirect,
            "The Jenkins API request was redirected by SSO or a reverse proxy.".to_string(),
            &match &probe.redirect_location {
                Some(location) => format!("Check the proxy or SSO route at {location}."),
                None => "Check the Jenkins reverse-proxy or SSO configuration.".to_string(),
            },
        ),
        ProbeKind::Anonymous => failure(
            ErrorCode::JenkinsAuthError,
            "Jenkins treated the request as anonymous.".to_string(),
            relogin,
        ),
        ProbeKind::Timeout => failure(
            ErrorCode::JenkinsTimeout,
            "The Jenkins controller could not be reached before the request timed out."
                .to_string(),
            "Check the controller URL, network, VPN, proxy, and firewall, then try again.",
        ),
        ProbeKind::NetworkError => failure(
            ErrorCode::JenkinsUnreachable,
            "The Jenkins controller could not be reached because of a network, DNS, TLS, or connection error.".to_string(),
            "Check the controller URL, network, VPN, TLS trust, proxy, and firewall, then try again.",
        ),
        ProbeKind::UnexpectedResponse => match probe.unexpected_reason {
            Some(UnexpectedReason::Html) => failure(
                ErrorCode::JenkinsInvalidResponse,
                "The identity endpoint returned HTML instead of Jenkins JSON.".to_string(),
                "Check whether a proxy or SSO login page intercepted the request.",
            ),
            Some(UnexpectedReason::MalformedJson) => failure(
                ErrorCode::JenkinsInvalidResponse,
                "The identity endpoint returned malformed JSON.".to_string(),
                check_controller,
            ),
            Some(UnexpectedReason::HttpStatus) => failure(
                ErrorCode::JenkinsInvalidResponse,
                format!(
                    "The identity endpoint returned unexpected HTTP {}.",
                    probe
                        .http_status
                        .map_or("status".to_string(), |status| status.to_string())
                ),
                check_controller,
            ),
            _ => failure(
                ErrorCode::JenkinsInvalidResponse,
                "The identity endpoint returned an incomplete or contradictory identity."
                    .to_string(),
                check_controller,
            ),
        },
        ProbeKind::Authenticated => failure(
            ErrorCode::JenkinsAuthError,
            "Authentication could not be confirmed.".to_string(),
            "Check the Jenkins controller and run the command again.",
        ),
    }
}

fn probe_context_hints(result: &AuthDiagnostics) -> Vec<String> {
    let Some(probe) = &result.probe else {
        return vec![];
    };
    match probe.kind {
        ProbeKind::Anonymous => {
            vec!["The controller responded but treated the probe as anonymous.".to_string()]
        }
        ProbeKind::Redirect => vec![match &probe.redirect_location {
            Some(location) => format!("The controller redirected the probe to {location}."),
            None => "The controller redirected the anonymous probe.".to_string(),
        }],
        ProbeKind::Timeout | ProbeKind::NetworkError => {
            vec!["The controller could not be reached during the anonymous probe.".to_string()]
        }
        _ => vec![],
    }
}

// --- list and current ---------------------------------------------------------

fn list(store: &ProfileStore, json: bool) -> Result<(), CliError> {
    let result = store.list()?;
    if json {
        emit_json_success("auth list", &result);
        return Ok(());
    }
    if result.profiles.is_empty() {
        print_line("OK: No profiles configured.");
        return Ok(());
    }
    for row in &result.profiles {
        let marker = if row.is_default { " (default)" } else { "" };
        print_line(&format!(
            "{}{marker}  {}  {}  {}",
            row.name, row.jenkins_url, row.jenkins_user, row.token_storage
        ));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonAuthCurrent {
    source: String,
    profile: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    controller: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_storage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_present: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    keychain_read_error: bool,
}

/// Which credentials a run would use, resolved locally: never a network
/// request, never the token. `auth status` is the network-backed check.
fn current(ctx: &Context, options: &AuthOptions, json: bool) -> Result<(), CliError> {
    let credentials = resolve_auth_credentials(options, ctx);
    if let Some(problem) = &credentials.problem {
        return Err(problem.to_error());
    }
    let source = credential_source(options, &credentials);
    if json {
        emit_json_success(
            "auth current",
            &JsonAuthCurrent {
                source,
                profile: credentials.profile_label.clone(),
                controller: credentials.controller.clone(),
                username: credentials.username.clone(),
                token_storage: credentials.token_storage.clone(),
                token_present: credentials.token_present,
                keychain_read_error: credentials.keychain_read_error,
            },
        );
        return Ok(());
    }
    let token_presence = if credentials.keychain_read_error {
        "Unavailable"
    } else {
        yes_no(credentials.token_present)
    };
    for line in [
        labelled("Source:", &source),
        labelled("Profile:", non_empty_or_unknown(&credentials.profile_label)),
        labelled("Controller:", unknown(credentials.controller.as_deref())),
        labelled("Username:", unknown(credentials.username.as_deref())),
        labelled(
            "Token storage:",
            unknown(credentials.token_storage.as_deref()),
        ),
        labelled("Token present:", token_presence),
    ] {
        print_line(&line);
    }
    if credentials.keychain_read_error {
        print_hint(
            "The OS secure store could not be read. Unlock your login keychain / keyring, or run `jenkins-cli auth status` for a full check.",
        );
    }
    Ok(())
}

fn credential_source(options: &AuthOptions, credentials: &CredentialResolution) -> String {
    if options.url.is_some() || options.user.is_some() || options.api_token.is_some() {
        "Command-line credentials"
    } else if options.profile.is_some() {
        "Explicit profile (--profile)"
    } else if credentials.token_storage.as_deref() == Some("Environment variables") {
        "Environment variables"
    } else {
        "Default profile"
    }
    .to_string()
}

// --- logout -------------------------------------------------------------------

fn logout(
    store: &ProfileStore,
    profile: Option<&str>,
    all: bool,
    non_interactive: bool,
) -> Result<(), CliError> {
    if all && profile.is_some() {
        return Err(CliError::usage(
            "--all and --profile are mutually exclusive.",
            vec!["Pass --all to remove every profile, or --profile <name> for one.".to_string()],
        ));
    }
    if all {
        let listed = store.list()?;
        if listed.profiles.is_empty() {
            print_line("OK: No profiles configured.");
            return Ok(());
        }
        confirm_or_abort(
            non_interactive,
            &format!(
                "Log out all {} profile(s)? This deletes every stored credential.",
                listed.profiles.len()
            ),
        )?;
        let result = store.delete_all()?;
        print_line(&format!(
            "OK: Logged out {} profile(s).",
            result.deleted.len()
        ));
        print_hint(LOGOUT_LOCAL_ONLY_HINT);
        return Ok(());
    }

    let listed = store.list()?;
    let target = match profile {
        Some(raw) => {
            let target = normalize_profile_name(raw);
            if target.is_empty() {
                return Err(CliError::usage(
                    "Profile name is required.",
                    vec!["Run `jenkins-cli auth logout --profile <name>`.".to_string()],
                ));
            }
            if !listed.profiles.iter().any(|row| row.name == target) {
                let names: Vec<String> =
                    listed.profiles.iter().map(|row| row.name.clone()).collect();
                return Err(unknown_profile_error(&target, &names));
            }
            target
        }
        None => listed.default_profile.clone().ok_or_else(|| {
            CliError::new(
                ErrorCode::ProfileNotFound,
                "No active profile to log out.",
                vec![
                    "Run `jenkins-cli auth logout --profile <name>` to target a profile."
                        .to_string(),
                    "Run `jenkins-cli auth list` to see configured profiles.".to_string(),
                ],
            )
        })?,
    };
    confirm_or_abort(
        non_interactive,
        &format!("Log out profile \"{target}\"? This deletes its stored credentials."),
    )?;
    let result = store.delete_strict(std::slice::from_ref(&target))?;
    print_line(&format!("OK: Logged out profile \"{target}\"."));
    if let Some(next) = result.next_default {
        print_line(&format!("OK: Default profile is \"{next}\"."));
    }
    print_hint(LOGOUT_LOCAL_ONLY_HINT);
    Ok(())
}

/// Logout asks before deleting unless `--non-interactive`; anything but Yes
/// aborts.
fn confirm_or_abort(non_interactive: bool, message: &str) -> Result<(), CliError> {
    if non_interactive || prompts::confirm(message, false)? == Some(true) {
        Ok(())
    } else {
        Err(operation_cancelled())
    }
}

// --- login --------------------------------------------------------------------

fn login(ctx: &Context, args: &LoginArgs, non_interactive: bool) -> Result<(), CliError> {
    let config_file = ctx.paths.config_file();
    let existing_config = read_config(&config_file)?.map(|loaded| loaded.config);
    let profile_name = match normalize_optional_string(args.profile.as_deref()) {
        Some(name) => name,
        None => {
            let fallback = existing_config
                .as_ref()
                .and_then(|config| config.default_profile.clone())
                .unwrap_or_else(|| DEFAULT_PROFILE_NAME.to_string());
            if non_interactive {
                fallback
            } else {
                // Normalized before the lookup the way the save normalizes it
                // (JS trim, so U+FEFF goes too); a miss would overwrite the
                // stored profile.
                normalize_profile_name(&prompt_text(Text {
                    message: "Profile name",
                    placeholder: Some(&fallback),
                    default: Some(&fallback),
                    validate: Some(required(None)),
                })?)
            }
        }
    };
    let existing_profile = existing_config
        .as_ref()
        .and_then(|config| config.profiles.get(&profile_name))
        .cloned();
    let keychain = Keychain::from_env(&ctx.env);
    let protected = flag(args.protected, args.no_protected);

    // Changing an existing profile's protection is config-only: no
    // credential write, no keychain access.
    if let (Some(protected), Some(_)) = (protected, &existing_profile) {
        let store = ProfileStore {
            paths: ctx.paths.clone(),
            keychain,
        };
        let changed = store.set_protection(&profile_name, protected)?;
        print_ok(&match (changed, protected) {
            (true, true) => format!("Profile \"{profile_name}\" is now read-only."),
            (true, false) => format!("Profile \"{profile_name}\" is no longer read-only."),
            (false, true) => format!("Profile \"{profile_name}\" is already read-only."),
            (false, false) => format!("Profile \"{profile_name}\" is already writable."),
        });
        return Ok(());
    }

    let missing = |flag: &str| {
        CliError::usage(
            format!("Missing required --{flag}."),
            vec![
                "Run `jenkins-cli auth login --url <url> --user <user> --token <token>`."
                    .to_string(),
            ],
        )
    };
    // A blank answer keeps the stored value, so the prompts accept one only
    // when there is something to keep.
    let existing_url = existing_profile
        .as_ref()
        .and_then(|profile| normalize_optional_string(Some(&profile.jenkins_url)));
    let url = match normalize_optional_string(args.url.as_deref()) {
        Some(url) => url,
        None if non_interactive => existing_url.clone().ok_or_else(|| missing("url"))?,
        None => {
            let keep = existing_url.clone();
            let answer = prompt_text(Text {
                message: "Jenkins URL",
                placeholder: Some("https://jenkins.example.com"),
                default: existing_url.as_deref(),
                validate: Some(Box::new(move |value: &str| {
                    validate_login_url(value, keep.as_deref())
                })),
            })?;
            normalize_optional_string(Some(&answer))
                .or_else(|| existing_url.clone())
                .unwrap_or_default()
        }
    };
    // Checked before the remaining prompts so a bad URL is reported at once.
    let normalized_url = normalize_url(&url)?;
    offer_to_open(
        non_interactive,
        &normalized_url,
        &format!(
            "Open {normalized_url} in your browser? (useful for finding your Jenkins username)"
        ),
    )?;
    let existing_user = existing_profile
        .as_ref()
        .and_then(|profile| normalize_optional_string(Some(&profile.jenkins_user)));
    let user = match normalize_optional_string(args.user.as_deref()) {
        Some(user) => user,
        None if non_interactive => existing_user.clone().ok_or_else(|| missing("user"))?,
        None => {
            let answer = prompt_text(Text {
                message: "Jenkins username",
                placeholder: Some("e.g. your-username"),
                default: existing_user.as_deref(),
                validate: Some(required(existing_user.clone())),
            })?;
            normalize_optional_string(Some(&answer))
                .or_else(|| existing_user.clone())
                .unwrap_or_default()
        }
    };
    let security_url = format!(
        "{normalized_url}/user/{}/security/",
        encode_uri_component(user.trim())
    );
    offer_to_open(
        non_interactive,
        &security_url,
        &format!("Open {security_url} in your browser? (useful for creating an API token)"),
    )?;
    let existing_token = existing_profile
        .as_ref()
        .and_then(|profile| normalize_optional_string(Some(profile.jenkins_api_token.expose())));
    let api_token = match normalize_optional_string(args.token.as_ref().map(Secret::expose)) {
        Some(token) => token,
        None if non_interactive => existing_token.clone().ok_or_else(|| missing("token"))?,
        None => {
            let message = if existing_token.is_some() {
                "Jenkins API token (leave blank to keep current token)"
            } else {
                "Jenkins API token"
            };
            let answer = prompts::password(message, Some(required(existing_token.clone())))?
                .ok_or_else(operation_cancelled)?;
            normalize_optional_string(Some(&answer))
                .or_else(|| existing_token.clone())
                .unwrap_or_default()
        }
    };
    let profile_branch_param = existing_profile
        .as_ref()
        .and_then(|profile| profile.branch_param.as_deref());
    let branch_param = match normalize_optional_string(args.branch_param.as_deref()) {
        Some(param) => param,
        None => {
            let default_param =
                branch_param_default(ctx, profile_branch_param, existing_config.as_ref());
            if non_interactive {
                default_param
            } else {
                let answer = prompt_text(Text {
                    message: &format!("Branch parameter name (default: {default_param})"),
                    placeholder: Some(DEFAULT_BRANCH_PARAM),
                    default: profile_branch_param,
                    validate: None,
                })?;
                normalize_optional_string(Some(&answer)).unwrap_or(default_param)
            }
        }
    };
    let profile_count = existing_config
        .as_ref()
        .map_or(0, |config| config.profiles.len());
    let make_default = if profile_count == 0 {
        Some(true)
    } else if existing_profile.is_some() {
        None
    } else if non_interactive {
        Some(false)
    } else {
        let message = format!("Set \"{profile_name}\" as the default profile?");
        let chosen = prompts::confirm(&message, false)?.ok_or_else(operation_cancelled)?;
        // Declining still makes it the default when no default is set.
        Some(
            chosen
                || existing_config
                    .as_ref()
                    .is_none_or(|config| config.default_profile.is_none()),
        )
    };
    let was_protected = existing_profile
        .as_ref()
        .is_some_and(|profile| profile.protected);
    let protected = match protected {
        Some(protected) => Some(protected),
        None if non_interactive => None,
        None => Some(
            prompts::confirm(
                "Make this profile read-only? (blocks builds, cancels, reruns)",
                was_protected,
            )?
            .ok_or_else(operation_cancelled)?,
        ),
    };

    // `--keychain` defaults to true, and `overrides_with` resets it to that
    // default when `--no-keychain` follows, so only the negative flag says.
    let no_keychain = args.no_keychain;
    let plan = plan_token_persistence(
        ctx,
        &keychain,
        &TokenInput {
            profile_name: profile_name.clone(),
            normalized_url: normalized_url.clone(),
            api_token,
            existing_profile: existing_profile.clone(),
            no_keychain,
        },
    )?;

    let written = write_login_profile(
        ctx,
        &LoginProfile {
            profile_name: profile_name.clone(),
            jenkins_url: normalized_url,
            jenkins_user: user,
            jenkins_api_token: plan.token_for_config.clone(),
            branch_param: (branch_param != DEFAULT_BRANCH_PARAM).then_some(branch_param),
            make_default,
            token_storage: plan.token_storage,
            secure_storage_opt_out: plan.secure_storage_opt_out,
            protected,
        },
    );
    if let Err(mut error) = written {
        // TS dropped a failed restore silently; the owner chose to report it,
        // since the keychain then holds a token the config does not match.
        if !plan.rollback(&keychain) || plan.keychain_unrestored {
            error.hints.push(format!(
                "Restoring the previous {} entry also failed; run `jenkins-cli auth login --profile {profile_name}` again to store a matching token.",
                keychain.label()
            ));
        }
        return Err(error);
    }
    if let Some(account) = &plan.delete_after_write {
        keychain.delete_token(account);
    }

    let config_path = config_file.display().to_string();
    print_ok(&format!(
        "Saved profile \"{profile_name}\" to {config_path}."
    ));
    let in_keychain = plan.token_storage == Some(TokenStorage::Keychain);
    if in_keychain {
        print_ok(&format!(
            "API token stored securely in the {}.",
            keychain.label()
        ));
    }
    if make_default == Some(true) {
        print_ok(&format!("Default profile set to \"{profile_name}\"."));
    }
    // Only a change is reported, so a plain re-login stays quiet.
    let is_protected = protected.unwrap_or(was_protected);
    if is_protected != was_protected {
        print_ok(&if is_protected {
            format!("Profile \"{profile_name}\" is now read-only.")
        } else {
            format!("Profile \"{profile_name}\" is no longer read-only.")
        });
    }
    print_line("");
    print_line(&format!(
        "Credentials are ready. Use --profile {} to target this profile.",
        shell_escape(&profile_name)
    ));
    if in_keychain {
        print_line(&format!(
            "The CLI reads {config_path} directly and loads the API token from the {}.",
            keychain.label()
        ));
    } else {
        print_line(&format!(
            "The CLI reads {config_path} directly; no environment variables need to be set."
        ));
    }
    Ok(())
}

/// A text answer; Esc aborts the login.
fn prompt_text(options: Text<'_>) -> Result<String, CliError> {
    prompts::text(options)?.ok_or_else(operation_cancelled)
}

/// "Value required." unless the answer or the value it would keep is set.
fn required(keep: Option<String>) -> Validator {
    Box::new(move |value: &str| {
        if js_trim(value).is_empty() && keep.is_none() {
            Err("Value required.".to_string())
        } else {
            Ok(())
        }
    })
}

/// The URL error and its first hint, inline under the prompt.
fn validate_login_url(value: &str, keep: Option<&str>) -> Result<(), String> {
    let value = js_trim(value);
    if value.is_empty() {
        return match keep {
            Some(_) => Ok(()),
            None => Err("Value required.".to_string()),
        };
    }
    normalize_url(value).map(|_| ()).map_err(|error| {
        std::iter::once(error.message.clone())
            .chain(error.hints.first().cloned())
            .filter(|part| !part.is_empty())
            .collect::<Vec<String>>()
            .join(" ")
    })
}

/// Asks to open `url` in the browser; a failed launch is only a hint.
fn offer_to_open(non_interactive: bool, url: &str, message: &str) -> Result<(), CliError> {
    if non_interactive || !prompts::confirm(message, false)?.ok_or_else(operation_cancelled)? {
        return Ok(());
    }
    if !open_in_browser(url) {
        print_hint(&format!(
            "Could not open the browser automatically. Visit {url} manually."
        ));
    }
    Ok(())
}

fn open_in_browser(url: &str) -> bool {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("cmd", vec!["/c", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    };
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Quotes a value for copy-paste into a POSIX shell.
pub fn shell_escape(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// `JENKINS_BRANCH_PARAM`, then this profile's, then the default profile's,
/// then `BRANCH`.
fn branch_param_default(
    ctx: &Context,
    profile_branch_param: Option<&str>,
    config: Option<&JenkinsConfig>,
) -> String {
    if let Some(value) = normalize_optional_string(ctx.env.jenkins_branch_param.as_deref()) {
        return value;
    }
    if let Some(value) = profile_branch_param.filter(|value| !value.is_empty()) {
        return value.to_string();
    }
    config
        .and_then(|config| {
            let name = config.default_profile.as_ref()?;
            let profile = config.profiles.get(name)?;
            normalize_optional_string(profile.branch_param.as_deref())
        })
        .unwrap_or_else(|| DEFAULT_BRANCH_PARAM.to_string())
}

struct TokenInput {
    profile_name: String,
    normalized_url: String,
    api_token: String,
    existing_profile: Option<ProfileConfig>,
    no_keychain: bool,
}

/// How the token is saved, and what to undo or finish around the config write.
struct TokenPlan {
    token_storage: Option<TokenStorage>,
    token_for_config: String,
    /// Only an explicit `--no-keychain` opts out; an automatic fallback stays
    /// eligible for migration once a keychain appears.
    secure_storage_opt_out: bool,
    /// A stale entry for the old host, removed once the config is written.
    delete_after_write: Option<String>,
    /// The new entry's account and what it held before (`None`: nothing),
    /// restored if the config write fails.
    restore_on_failure: Option<(String, Option<String>)>,
    /// A keychain update that failed verification could not be undone before
    /// falling back to plaintext, so the keychain may hold the unverified token.
    keychain_unrestored: bool,
}

impl TokenPlan {
    /// `false` when the keychain could not be put back as it was.
    fn rollback(&self, keychain: &Keychain) -> bool {
        match &self.restore_on_failure {
            None => true,
            Some((account, None)) => keychain.delete_token(account),
            Some((account, Some(token))) => keychain.set_token(account, token).is_ok(),
        }
    }
}

/// Keychain when available and not refused, else plaintext with a hint.
fn plan_token_persistence(
    ctx: &Context,
    keychain: &Keychain,
    input: &TokenInput,
) -> Result<TokenPlan, CliError> {
    let config_file = ctx.paths.config_file().display().to_string();
    let account = account_for(&input.profile_name, &input.normalized_url)?;
    let existing_in_keychain = input
        .existing_profile
        .as_ref()
        .is_some_and(|profile| profile.token_storage == Some(TokenStorage::Keychain));
    let previous_account = match (&input.existing_profile, existing_in_keychain) {
        (Some(profile), true) => Some(account_for(&input.profile_name, &profile.jenkins_url)?),
        _ => None,
    };
    // Re-running login for a keychain profile without a new token echoes the
    // sentinel, not a real secret.
    let token_unchanged = input
        .existing_profile
        .as_ref()
        .is_some_and(|profile| profile.jenkins_api_token.expose() == input.api_token);

    let plaintext = |opt_out: bool| -> Result<TokenPlan, CliError> {
        let mut token = input.api_token.clone();
        if token_unchanged && let Some(previous) = &previous_account {
            let stored = keychain.get_token(previous).ok().flatten();
            let Some(stored) = stored.filter(|stored| !stored.is_empty()) else {
                return Err(CliError::new(
                    ErrorCode::SecureStoreError,
                    "Cannot move the existing keychain token to plaintext automatically.",
                    vec![format!(
                        "Re-run `jenkins-cli auth login --profile {} --no-keychain --token <token>` with the token.",
                        input.profile_name
                    )],
                ));
            };
            token = stored;
        }
        Ok(TokenPlan {
            token_storage: None,
            token_for_config: token,
            secure_storage_opt_out: opt_out,
            delete_after_write: previous_account.clone(),
            restore_on_failure: None,
            keychain_unrestored: false,
        })
    };

    if input.no_keychain {
        return plaintext(true);
    }
    if !keychain.is_available() {
        print_hint(&format!(
            "Secure token storage is unavailable on this system; the token is saved in plaintext at {config_file}."
        ));
        return plaintext(false);
    }
    if token_unchanged && previous_account.as_ref() == Some(&account) {
        // Nothing changed: keep the entry and rewrite the sentinel.
        return Ok(TokenPlan {
            token_storage: Some(TokenStorage::Keychain),
            token_for_config: KEYCHAIN_TOKEN_SENTINEL.to_string(),
            secure_storage_opt_out: false,
            delete_after_write: None,
            restore_on_failure: None,
            keychain_unrestored: false,
        });
    }

    let mut token_to_store = input.api_token.clone();
    if token_unchanged && let Some(previous) = &previous_account {
        let previous_token = keychain.get_token(previous).ok().flatten();
        let Some(previous_token) = previous_token.filter(|token| !token.is_empty()) else {
            return Err(CliError::new(
                ErrorCode::SecureStoreError,
                "Cannot move the existing keychain token to the updated Jenkins host.",
                vec![format!(
                    "Re-run `jenkins-cli auth login --profile {} --token <token>` with the token.",
                    input.profile_name
                )],
            ));
        };
        token_to_store = previous_token;
    }

    let prior = match keychain.get_token(&account) {
        Ok(prior) => prior,
        Err(error) => {
            print_hint(&format!(
                "Could not prepare the {} for a verified token update ({error}); falling back to plaintext in {config_file}.",
                keychain.label()
            ));
            return plaintext(false);
        }
    };
    let stored = keychain
        .set_token(&account, &token_to_store)
        .and_then(|()| keychain.get_token(&account));
    let failure = match stored {
        Ok(Some(stored)) if stored == token_to_store => None,
        Ok(_) => Some("the stored token could not be verified".to_string()),
        Err(error) => Some(error.to_string()),
    };
    let plan = TokenPlan {
        token_storage: Some(TokenStorage::Keychain),
        token_for_config: KEYCHAIN_TOKEN_SENTINEL.to_string(),
        secure_storage_opt_out: false,
        delete_after_write: previous_account
            .clone()
            .filter(|previous| *previous != account),
        restore_on_failure: Some((account.clone(), prior)),
        keychain_unrestored: false,
    };
    match failure {
        None => Ok(plan),
        Some(detail) => {
            let restored = plan.rollback(keychain);
            print_hint(&format!(
                "Could not store the token in the {} ({detail}); falling back to plaintext in {config_file}.",
                keychain.label()
            ));
            plaintext(false).map(|plan| TokenPlan {
                keychain_unrestored: !restored,
                ..plan
            })
        }
    }
}

struct LoginProfile {
    profile_name: String,
    jenkins_url: String,
    jenkins_user: String,
    jenkins_api_token: String,
    branch_param: Option<String>,
    make_default: Option<bool>,
    token_storage: Option<TokenStorage>,
    secure_storage_opt_out: bool,
    protected: Option<bool>,
}

/// Saves one profile, keeping the settings login has no flags for.
/// Ported from `writeConfigFile` in `src/config.ts`.
fn write_login_profile(ctx: &Context, input: &LoginProfile) -> Result<(), CliError> {
    let current = read_config(&ctx.paths.config_file())?
        .map(|loaded| loaded.config)
        .unwrap_or_else(JenkinsConfig::empty);
    let existing = current.profiles.get(&input.profile_name);
    let next = ProfileConfig {
        jenkins_url: input.jenkins_url.trim().to_string(),
        jenkins_user: input.jenkins_user.trim().to_string(),
        jenkins_api_token: Secret::from(input.jenkins_api_token.trim()),
        branch_param: input
            .branch_param
            .clone()
            .or_else(|| existing.and_then(|profile| profile.branch_param.clone())),
        use_crumb: existing.and_then(|profile| profile.use_crumb),
        folder_depth: existing.and_then(|profile| profile.folder_depth),
        timeout_ms: existing.and_then(|profile| profile.timeout_ms),
        retries: existing.and_then(|profile| profile.retries),
        token_storage: input.token_storage,
        secure_storage_opt_out: input.secure_storage_opt_out,
        // Only an explicit choice clears protection; credential updates keep it.
        protected: input
            .protected
            .unwrap_or_else(|| existing.is_some_and(|profile| profile.protected)),
    };
    let mut profiles = current.profiles.clone();
    profiles.insert(input.profile_name.clone(), next);
    let default_profile = match input.make_default {
        Some(true) => Some(input.profile_name.clone()),
        _ => match &current.default_profile {
            Some(name) if profiles.contains_key(name) => Some(name.clone()),
            _ if input.make_default == Some(false) => profiles.keys().next().cloned(),
            _ => Some(input.profile_name.clone()),
        },
    };
    let payload = JenkinsConfig {
        profiles,
        default_profile,
        debug: current.debug,
        ..JenkinsConfig::empty()
    };
    write_config(&payload, &ctx.paths.config_dir, &ctx.paths.config_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_escape_quotes_single_quotes() {
        assert_eq!(shell_escape("it's"), "'it'\\''s'");
        assert_eq!(shell_escape("plain"), "'plain'");
    }
}
