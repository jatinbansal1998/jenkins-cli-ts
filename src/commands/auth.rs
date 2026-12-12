//! The `auth` command group.

use serde::Serialize;

use crate::auth::diagnostics::{
    AuthDiagnostics, CredentialResolution, ProbeKind, UnexpectedReason, diagnose_authentication,
    resolve_auth_credentials,
};
use crate::auth::keychain::{Keychain, account_for};
use crate::auth::profiles::{ProfileStore, unknown_profile_error};
use crate::cli::args::GlobalArgs;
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
    let non_interactive = global.non_interactive || global.quiet;
    let store = ProfileStore {
        paths: ctx.paths.clone(),
        keychain: Keychain::from_env(&ctx.env),
    };
    match command {
        AuthCommand::Login(args) => login(ctx, args, non_interactive),
        AuthCommand::Status(_) => status(ctx, global).await,
        AuthCommand::List(_) => list(&store, global.json),
        AuthCommand::Use(args) => {
            let (name, changed) = store.select(&args.name)?;
            print_line(&if changed {
                format!("OK: Default profile set to \"{name}\".")
            } else {
                format!("OK: Profile \"{name}\" is already the default.")
            });
            Ok(())
        }
        AuthCommand::Current(_) => current(ctx, global),
        AuthCommand::Rename(args) => {
            let r = store.rename(&args.old, &args.new)?;
            if !r.changed {
                print_line(&format!("OK: Profile \"{}\" already has that name.", r.to));
                return Ok(());
            }
            print_line(&format!(
                "OK: Renamed profile \"{}\" to \"{}\".",
                r.from, r.to
            ));
            if r.is_default {
                print_line(&format!("OK: Default profile is \"{}\".", r.to));
            }
            Ok(())
        }
        AuthCommand::Logout(args) => {
            logout(&store, global.profile.as_deref(), args.all, non_interactive)
        }
    }
}

// --- status -----------------------------------------------------------------

async fn status(ctx: &Context, global: &GlobalArgs) -> Result<(), CliError> {
    let result = diagnose_authentication(global, ctx).await;
    if global.json {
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

fn yes_no(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "Yes",
        Some(false) => "No",
        None => "Unknown",
    }
}

fn credential_lines(c: &CredentialResolution, token_presence: &str) -> [String; 5] {
    let label = if c.profile_label.is_empty() {
        "Unknown"
    } else {
        &c.profile_label
    };
    [
        labelled("Profile:", label),
        labelled("Controller:", c.controller.as_deref().unwrap_or("Unknown")),
        labelled("Username:", c.username.as_deref().unwrap_or("Unknown")),
        labelled(
            "Token storage:",
            c.token_storage.as_deref().unwrap_or("Unknown"),
        ),
        labelled("Token present:", token_presence),
    ]
}

fn format_auth_report(result: &AuthDiagnostics) -> String {
    let probe = result.probe.as_ref();
    let mut fields = credential_lines(
        &result.credentials,
        yes_no(result.credentials.token_present),
    )
    .to_vec();
    fields.extend([
        labelled(
            "Authenticated:",
            match probe.map(|p| p.kind) {
                Some(ProbeKind::Authenticated) => "Yes",
                Some(ProbeKind::Anonymous | ProbeKind::Unauthorized) => "No",
                _ => "Unknown",
            },
        ),
        labelled(
            "Jenkins user:",
            probe
                .and_then(|p| p.jenkins_user.as_deref())
                .unwrap_or("Unknown"),
        ),
        labelled(
            "Jenkins version:",
            probe
                .and_then(|p| p.jenkins_version.as_deref())
                .unwrap_or("Unknown"),
        ),
        labelled("Config file:", &result.config_file),
    ]);
    if let Some(loc) = probe.and_then(|p| p.redirect_location.as_deref()) {
        fields.push(labelled("Redirect:", loc));
    }
    fields.join("\n")
}

fn auth_failure(result: &AuthDiagnostics) -> CliError {
    let c = &result.credentials;
    if let Some(problem) = &c.problem {
        return problem.clone();
    }
    let probe_hint = result.probe.as_ref().and_then(|p| match p.kind {
        ProbeKind::Anonymous => {
            Some("The controller responded but treated the probe as anonymous.".to_string())
        }
        ProbeKind::Redirect => Some(match &p.redirect_location {
            Some(loc) => format!("The controller redirected the probe to {loc}."),
            None => "The controller redirected the anonymous probe.".to_string(),
        }),
        ProbeKind::Timeout | ProbeKind::NetworkError => {
            Some("The controller could not be reached during the anonymous probe.".to_string())
        }
        _ => None,
    });
    if c.keychain_read_error {
        let mut hints = vec![
            "Unlock the login keychain / keyring and try again.".to_string(),
            format!(
                "Run `jenkins-cli auth login --profile {}` to store the token again.",
                c.profile_label
            ),
        ];
        hints.extend(probe_hint);
        return CliError::new(
            ErrorCode::JenkinsAuthError,
            "The Jenkins API token secure store is inaccessible.",
            hints,
        );
    }
    if c.token_present == Some(false) {
        let mut hints = vec![if c.profile_label == "Environment" {
            "Set JENKINS_API_TOKEN or run `jenkins-cli auth login`.".to_string()
        } else {
            format!(
                "Run `jenkins-cli auth login --profile {}` to store a token.",
                c.profile_label
            )
        }];
        hints.extend(probe_hint);
        return CliError::new(
            ErrorCode::CredentialsMissing,
            "No Jenkins API token was found.",
            hints,
        );
    }

    let relogin = "Check the username and API token, then run `jenkins-cli auth login` again.";
    let check_ctrl = "Check the Jenkins controller, reverse proxy, and SSO configuration.";
    let unconfirmed = || {
        CliError::new(
            ErrorCode::JenkinsAuthError,
            "Authentication could not be confirmed.",
            "Check the Jenkins controller and run the command again.",
        )
    };
    let Some(probe) = &result.probe else {
        return unconfirmed();
    };
    match probe.kind {
        ProbeKind::Unauthorized => CliError::new(
            ErrorCode::JenkinsAuthError,
            "Jenkins rejected the supplied credentials (HTTP 401).",
            relogin,
        ),
        ProbeKind::Forbidden => CliError::new(
            ErrorCode::JenkinsAuthError,
            "Jenkins denied access to the identity endpoint (HTTP 403), so authentication could not be confirmed.",
            [
                "Check whether this Jenkins user may access /whoAmI/api/json.",
                "A 403 does not prove that the API token is invalid.",
            ],
        ),
        ProbeKind::Redirect => CliError::new(
            ErrorCode::JenkinsLoginRedirect,
            "The Jenkins API request was redirected by SSO or a reverse proxy.",
            match &probe.redirect_location {
                Some(loc) => format!("Check the proxy or SSO route at {loc}."),
                None => "Check the Jenkins reverse-proxy or SSO configuration.".to_string(),
            },
        ),
        ProbeKind::Anonymous => CliError::new(
            ErrorCode::JenkinsAuthError,
            "Jenkins treated the request as anonymous.",
            relogin,
        ),
        ProbeKind::Timeout => CliError::new(
            ErrorCode::JenkinsTimeout,
            "The Jenkins controller could not be reached before the request timed out.",
            "Check the controller URL, network, VPN, proxy, and firewall, then try again.",
        ),
        ProbeKind::NetworkError => CliError::new(
            ErrorCode::JenkinsUnreachable,
            "The Jenkins controller could not be reached because of a network, DNS, TLS, or connection error.",
            "Check the controller URL, network, VPN, TLS trust, proxy, and firewall, then try again.",
        ),
        ProbeKind::UnexpectedResponse => {
            let (msg, hint) = match probe.unexpected_reason {
                Some(UnexpectedReason::Html) => (
                    "The identity endpoint returned HTML instead of Jenkins JSON.".to_string(),
                    "Check whether a proxy or SSO login page intercepted the request.",
                ),
                Some(UnexpectedReason::MalformedJson) => (
                    "The identity endpoint returned malformed JSON.".to_string(),
                    check_ctrl,
                ),
                Some(UnexpectedReason::HttpStatus) => (
                    format!(
                        "The identity endpoint returned unexpected HTTP {}.",
                        probe
                            .http_status
                            .map_or("status".to_string(), |s| s.to_string())
                    ),
                    check_ctrl,
                ),
                _ => (
                    "The identity endpoint returned an incomplete or contradictory identity."
                        .to_string(),
                    check_ctrl,
                ),
            };
            CliError::new(ErrorCode::JenkinsInvalidResponse, msg, hint)
        }
        ProbeKind::Authenticated => unconfirmed(),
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
struct JsonAuthCurrent<'a> {
    source: &'a str,
    profile: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    controller: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_storage: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_present: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    keychain_read_error: bool,
}

/// Which credentials a run would use, resolved locally: never a network
/// request, never the token. `auth status` is the network-backed check.
fn current(ctx: &Context, global: &GlobalArgs) -> Result<(), CliError> {
    let c = resolve_auth_credentials(global, ctx);
    if let Some(problem) = c.problem {
        return Err(problem);
    }
    let source = if global.url.is_some() || global.user.is_some() || global.token.is_some() {
        "Command-line credentials"
    } else if global.profile.is_some() {
        "Explicit profile (--profile)"
    } else if c.token_storage.as_deref() == Some("Environment variables") {
        "Environment variables"
    } else {
        "Default profile"
    };
    if global.json {
        emit_json_success(
            "auth current",
            &JsonAuthCurrent {
                source,
                profile: &c.profile_label,
                controller: c.controller.as_deref(),
                username: c.username.as_deref(),
                token_storage: c.token_storage.as_deref(),
                token_present: c.token_present,
                keychain_read_error: c.keychain_read_error,
            },
        );
        return Ok(());
    }
    print_line(&labelled("Source:", source));
    let presence = if c.keychain_read_error {
        "Unavailable"
    } else {
        yes_no(c.token_present)
    };
    for line in credential_lines(&c, presence) {
        print_line(&line);
    }
    if c.keychain_read_error {
        print_hint(
            "The OS secure store could not be read. Unlock your login keychain / keyring, or run `jenkins-cli auth status` for a full check.",
        );
    }
    Ok(())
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
            "Pass --all to remove every profile, or --profile <name> for one.",
        ));
    }
    let listed = store.list()?;
    if all {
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

    let target = match profile {
        Some(raw) => {
            let target = normalize_profile_name(raw);
            if target.is_empty() {
                return Err(CliError::usage(
                    "Profile name is required.",
                    "Run `jenkins-cli auth logout --profile <name>`.",
                ));
            }
            if !listed.profiles.iter().any(|r| r.name == target) {
                let names: Vec<String> = listed.profiles.iter().map(|r| r.name.clone()).collect();
                return Err(unknown_profile_error(&target, &names));
            }
            target
        }
        None => listed.default_profile.ok_or_else(|| {
            CliError::new(
                ErrorCode::ProfileNotFound,
                "No active profile to log out.",
                [
                    "Run `jenkins-cli auth logout --profile <name>` to target a profile.",
                    "Run `jenkins-cli auth list` to see configured profiles.",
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

fn confirm_or_abort(non_interactive: bool, message: &str) -> Result<(), CliError> {
    if non_interactive || prompts::confirm(message, false)? == Some(true) {
        Ok(())
    } else {
        Err(operation_cancelled())
    }
}

// --- login --------------------------------------------------------------------

fn login(ctx: &Context, args: &LoginArgs, non_interactive: bool) -> Result<(), CliError> {
    if args.token_stdin && args.token.is_some() {
        return Err(CliError::usage(
            "--token and --token-stdin are mutually exclusive.",
            "Use --token-stdin to read the token from standard input without exposing it in process arguments.",
        ));
    }
    let non_interactive = non_interactive || args.token_stdin;
    let config_file = ctx.paths.config_file();
    let existing_config = read_config(&config_file)?.map(|loaded| loaded.config);
    let profile_name = match normalize_optional_string(args.profile.as_deref()) {
        Some(name) => name,
        None => {
            let fallback = existing_config
                .as_ref()
                .and_then(|c| c.default_profile.clone())
                .unwrap_or_else(|| DEFAULT_PROFILE_NAME.to_string());
            if non_interactive {
                fallback
            } else {
                // Normalized with `js_trim` so U+FEFF matches the saved lookup key.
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
        .and_then(|c| c.profiles.get(&profile_name))
        .cloned();
    let keychain = Keychain::from_env(&ctx.env);

    // Changing only an existing profile's protection is config-only: no keychain access.
    let updates_other_fields = args.url.is_some()
        || args.user.is_some()
        || args.token.is_some()
        || args.token_stdin
        || args.branch_param.is_some()
        || !args.keychain;
    if let (Some(protected), Some(_)) = (args.protected, &existing_profile)
        && !updates_other_fields
    {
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

    let existing_url = existing_profile
        .as_ref()
        .and_then(|p| normalize_optional_string(Some(&p.jenkins_url)));
    let url = resolve_login_field(
        args.url.as_deref(),
        existing_url.as_deref(),
        "url",
        non_interactive,
        || {
            let keep = existing_url.clone();
            prompt_text(Text {
                message: "Jenkins URL",
                placeholder: Some("https://jenkins.example.com"),
                default: existing_url.as_deref(),
                validate: Some(Box::new(move |v| validate_login_url(v, keep.as_deref()))),
            })
        },
    )?;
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
        .and_then(|p| normalize_optional_string(Some(&p.jenkins_user)));
    let user = resolve_login_field(
        args.user.as_deref(),
        existing_user.as_deref(),
        "user",
        non_interactive,
        || {
            prompt_text(Text {
                message: "Jenkins username",
                placeholder: Some("e.g. your-username"),
                default: existing_user.as_deref(),
                validate: Some(required(existing_user.clone())),
            })
        },
    )?;
    let security_url = format!(
        "{normalized_url}/user/{}/security/",
        encode_uri_component(js_trim(&user))
    );
    offer_to_open(
        non_interactive,
        &security_url,
        &format!("Open {security_url} in your browser? (useful for creating an API token)"),
    )?;

    let existing_token = existing_profile
        .as_ref()
        .and_then(|p| normalize_optional_string(Some(p.jenkins_api_token.expose())));
    let api_token = if args.token_stdin {
        read_token_from_stdin(ctx)?
    } else {
        resolve_login_field(
            args.token.as_ref().map(Secret::expose),
            existing_token.as_deref(),
            "token",
            non_interactive,
            || {
                let msg = if existing_token.is_some() {
                    "Jenkins API token (leave blank to keep current token)"
                } else {
                    "Jenkins API token"
                };
                prompts::password(msg, Some(required(existing_token.clone())))?
                    .ok_or_else(operation_cancelled)
            },
        )?
    };

    let profile_branch_param = existing_profile
        .as_ref()
        .and_then(|p| p.branch_param.as_deref());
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
    let make_default = if existing_config
        .as_ref()
        .is_none_or(|c| c.profiles.is_empty())
    {
        Some(true)
    } else if existing_profile.is_some() {
        None
    } else if non_interactive {
        Some(false)
    } else {
        let chosen = prompts::confirm(
            &format!("Set \"{profile_name}\" as the default profile?"),
            false,
        )?
        .ok_or_else(operation_cancelled)?;
        Some(
            chosen
                || existing_config
                    .as_ref()
                    .is_none_or(|c| c.default_profile.is_none()),
        )
    };
    let was_protected = existing_profile.as_ref().is_some_and(|p| p.protected);
    let protected = match args.protected {
        Some(p) => Some(p),
        None if non_interactive => None,
        None => Some(
            prompts::confirm(
                "Make this profile read-only? (blocks builds, cancels, reruns)",
                was_protected,
            )?
            .ok_or_else(operation_cancelled)?,
        ),
    };

    let plan = plan_token_persistence(
        ctx,
        &keychain,
        &profile_name,
        &normalized_url,
        &api_token,
        existing_profile.as_ref(),
        !args.keychain,
    )?;

    let written = write_login_profile(
        ctx,
        &profile_name,
        &normalized_url,
        &user,
        (branch_param != DEFAULT_BRANCH_PARAM).then_some(branch_param),
        protected,
        &plan,
        make_default,
    );
    if let Err(mut error) = written {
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
    if protected.unwrap_or(was_protected) != was_protected {
        print_ok(&if protected.unwrap_or(was_protected) {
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
    print_line(&if in_keychain {
        format!(
            "The CLI reads {config_path} directly and loads the API token from the {}.",
            keychain.label()
        )
    } else {
        format!("The CLI reads {config_path} directly; no environment variables need to be set.")
    });
    Ok(())
}

fn resolve_login_field(
    flag: Option<&str>,
    existing: Option<&str>,
    flag_name: &str,
    non_interactive: bool,
    prompt: impl FnOnce() -> Result<String, CliError>,
) -> Result<String, CliError> {
    if let Some(value) = normalize_optional_string(flag) {
        return Ok(value);
    }
    if non_interactive {
        return existing.map(str::to_string).ok_or_else(|| {
            CliError::usage(
                format!("Missing required --{flag_name}."),
                "Run `jenkins-cli auth login --url <url> --user <user> --token-stdin`.",
            )
        });
    }
    let answer = prompt()?;
    Ok(normalize_optional_string(Some(&answer))
        .or_else(|| existing.map(str::to_string))
        .unwrap_or_default())
}

fn read_token_from_stdin(ctx: &Context) -> Result<String, CliError> {
    if ctx.stdin_is_tty {
        return Err(CliError::usage(
            "Cannot read --token-stdin from an interactive terminal.",
            "Pipe or redirect the token into stdin (for example: `jenkins-cli auth login --url <url> --user <user> --token-stdin < token.txt`), or omit --token-stdin to enter it interactively.",
        ));
    }
    let raw = super::read_path_or_stdin("-").map_err(|error| {
        CliError::usage(
            "Cannot read Jenkins API token from standard input.",
            vec![error.to_string()],
        )
    })?;
    parse_stdin_token(&raw)
}

fn parse_stdin_token(raw: &str) -> Result<String, CliError> {
    let token = normalize_optional_string(Some(raw)).ok_or_else(|| {
        CliError::usage(
            "Standard input for --token-stdin was empty.",
            "Pipe a non-empty Jenkins API token to standard input.",
        )
    })?;
    if token.contains(['\n', '\r']) {
        return Err(CliError::usage(
            "Invalid Jenkins API token from standard input.",
            "Provide a single-line API token on standard input.",
        ));
    }
    Ok(token)
}

fn prompt_text(options: Text<'_>) -> Result<String, CliError> {
    prompts::text(options)?.ok_or_else(operation_cancelled)
}

fn required(keep: Option<String>) -> Validator {
    Box::new(move |value: &str| {
        if js_trim(value).is_empty() && keep.is_none() {
            Err("Value required.".to_string())
        } else {
            Ok(())
        }
    })
}

fn validate_login_url(value: &str, keep: Option<&str>) -> Result<(), String> {
    let value = js_trim(value);
    if value.is_empty() {
        return keep
            .map(|_| ())
            .ok_or_else(|| "Value required.".to_string());
    }
    normalize_url(value).map(|_| ()).map_err(|error| {
        std::iter::once(error.message.as_str())
            .chain(error.hints.first().map(String::as_str))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    })
}

fn offer_to_open(non_interactive: bool, url: &str, message: &str) -> Result<(), CliError> {
    if non_interactive || !prompts::confirm(message, false)?.ok_or_else(operation_cancelled)? {
        return Ok(());
    }
    if !crate::process::open_in_browser(url) {
        print_hint(&format!(
            "Could not open the browser automatically. Visit {url} manually."
        ));
    }
    Ok(())
}

/// Quotes a value for copy-paste into a POSIX shell.
pub fn shell_escape(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn branch_param_default(
    ctx: &Context,
    profile_branch_param: Option<&str>,
    config: Option<&JenkinsConfig>,
) -> String {
    normalize_optional_string(ctx.env.jenkins_branch_param.as_deref())
        .or_else(|| {
            profile_branch_param
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            let c = config?;
            let p = c.profiles.get(c.default_profile.as_ref()?)?;
            normalize_optional_string(p.branch_param.as_deref())
        })
        .unwrap_or_else(|| DEFAULT_BRANCH_PARAM.to_string())
}

/// How the token is saved, and what to undo or finish around the config write.
struct TokenPlan {
    token_storage: Option<TokenStorage>,
    token_for_config: String,
    secure_storage_opt_out: bool,
    delete_after_write: Option<String>,
    restore_on_failure: Option<(String, Option<String>)>,
    keychain_unrestored: bool,
}

impl TokenPlan {
    fn rollback(&self, keychain: &Keychain) -> bool {
        match &self.restore_on_failure {
            None => true,
            Some((account, prior)) => keychain.restore(account, prior.as_deref()),
        }
    }
}

/// Keychain when available and not refused, else plaintext with a hint.
fn plan_token_persistence(
    ctx: &Context,
    keychain: &Keychain,
    profile_name: &str,
    normalized_url: &str,
    api_token: &str,
    existing_profile: Option<&ProfileConfig>,
    no_keychain: bool,
) -> Result<TokenPlan, CliError> {
    let config_file = ctx.paths.config_file().display().to_string();
    let account = account_for(profile_name, normalized_url)?;
    let previous_account = match existing_profile {
        Some(p) if p.token_storage == Some(TokenStorage::Keychain) => {
            Some(account_for(profile_name, &p.jenkins_url)?)
        }
        _ => None,
    };
    let token_unchanged =
        existing_profile.is_some_and(|p| p.jenkins_api_token.expose() == api_token);
    let read_previous_token = |msg: &str, flag: &str| -> Result<String, CliError> {
        if token_unchanged && let Some(prev) = &previous_account {
            return keychain
                .get_token(prev)
                .ok()
                .flatten()
                .filter(|t| !t.is_empty())
                .ok_or_else(|| {
                    CliError::new(
                        ErrorCode::SecureStoreError,
                        msg,
                        format!("Re-run `jenkins-cli auth login --profile {profile_name}{flag} --token-stdin` with the token."),
                    )
                });
        }
        Ok(api_token.to_string())
    };
    let plaintext = |opt_out: bool| -> Result<TokenPlan, CliError> {
        Ok(TokenPlan {
            token_storage: None,
            token_for_config: read_previous_token(
                "Cannot move the existing keychain token to plaintext automatically.",
                " --no-keychain",
            )?,
            secure_storage_opt_out: opt_out,
            delete_after_write: previous_account.clone(),
            restore_on_failure: None,
            keychain_unrestored: false,
        })
    };

    if no_keychain {
        return plaintext(true);
    }
    if !keychain.is_available() {
        print_hint(&format!(
            "Secure token storage is unavailable on this system; the token is saved in plaintext at {config_file}."
        ));
        return plaintext(false);
    }
    if token_unchanged && previous_account.as_ref() == Some(&account) {
        return Ok(TokenPlan {
            token_storage: Some(TokenStorage::Keychain),
            token_for_config: KEYCHAIN_TOKEN_SENTINEL.to_string(),
            secure_storage_opt_out: false,
            delete_after_write: None,
            restore_on_failure: None,
            keychain_unrestored: false,
        });
    }

    let token_to_store = read_previous_token(
        "Cannot move the existing keychain token to the updated Jenkins host.",
        "",
    )?;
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
    let failure = match keychain.set_verified(&account, &token_to_store) {
        Ok(true) => None,
        Ok(false) => Some("the stored token could not be verified".to_string()),
        Err(error) => Some(error.to_string()),
    };
    let plan = TokenPlan {
        token_storage: Some(TokenStorage::Keychain),
        token_for_config: KEYCHAIN_TOKEN_SENTINEL.to_string(),
        secure_storage_opt_out: false,
        delete_after_write: previous_account.clone().filter(|p| *p != account),
        restore_on_failure: Some((account, prior)),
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
            plaintext(false).map(|p| TokenPlan {
                keychain_unrestored: !restored,
                ..p
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_login_profile(
    ctx: &Context,
    profile_name: &str,
    jenkins_url: &str,
    jenkins_user: &str,
    branch_param: Option<String>,
    protected: Option<bool>,
    plan: &TokenPlan,
    make_default: Option<bool>,
) -> Result<(), CliError> {
    let mut config = read_config(&ctx.paths.config_file())?
        .map(|loaded| loaded.config)
        .unwrap_or_else(JenkinsConfig::empty);
    let existing = config.profiles.get(profile_name);
    if plan.token_storage == Some(TokenStorage::Keychain)
        && plan.restore_on_failure.is_none()
        && existing.is_none_or(|p| {
            p.token_storage != Some(TokenStorage::Keychain)
                || account_for(profile_name, &p.jenkins_url).ok().as_deref()
                    != account_for(profile_name, jenkins_url).ok().as_deref()
        })
    {
        return Err(CliError::new(
            ErrorCode::SecureStoreError,
            format!("Profile \"{profile_name}\" changed while logging in."),
            format!("Re-run `jenkins-cli auth login --profile {profile_name}`."),
        ));
    }
    let next = ProfileConfig {
        jenkins_url: js_trim(jenkins_url).to_string(),
        jenkins_user: js_trim(jenkins_user).to_string(),
        jenkins_api_token: Secret::from(js_trim(&plan.token_for_config)),
        branch_param: branch_param.or_else(|| existing.and_then(|p| p.branch_param.clone())),
        token_storage: plan.token_storage,
        secure_storage_opt_out: plan.secure_storage_opt_out,
        protected: protected.unwrap_or_else(|| existing.is_some_and(|p| p.protected)),
        ..existing.cloned().unwrap_or_default()
    };
    config.profiles.insert(profile_name.to_string(), next);
    config.default_profile = match make_default {
        Some(true) => Some(profile_name.to_string()),
        _ => match &config.default_profile {
            Some(name) if config.profiles.contains_key(name) => Some(name.clone()),
            _ if make_default == Some(false) => config.profiles.keys().next().cloned(),
            _ => Some(profile_name.to_string()),
        },
    };
    write_config(&config, &ctx.paths.config_dir, &ctx.paths.config_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_escape_quotes_single_quotes() {
        assert_eq!(shell_escape("it's"), "'it'\\''s'");
        assert_eq!(shell_escape("plain"), "'plain'");
    }

    #[test]
    fn stdin_token_trims_newlines_and_rejects_empty_or_multiline() {
        assert_eq!(
            parse_stdin_token("  secret-token\r\n").unwrap(),
            "secret-token"
        );
        assert_eq!(parse_stdin_token("token\u{85}\n").unwrap(), "token\u{85}");
        assert_eq!(
            parse_stdin_token(" \n\t ").unwrap_err().message,
            "Standard input for --token-stdin was empty."
        );
        assert_eq!(
            parse_stdin_token("first\nsecond\n").unwrap_err().message,
            "Invalid Jenkins API token from standard input."
        );
        assert_eq!(
            parse_stdin_token("first\rsecond").unwrap_err().message,
            "Invalid Jenkins API token from standard input."
        );
    }
}
