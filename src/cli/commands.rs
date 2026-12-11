//! The full command tree. Variant and field order is 1.x's command and option
//! order, which the help output keeps.

use clap::{Args, Parser, Subcommand};

use super::args::{
    BuildArg, BuildUrlArg, ChangeFilterArgs, GlobalArgs, IntervalArg, JobArgs, JsonArg,
    QueueUrlArg, yargs_number,
};
use super::help::{BUILD_METADATA_HELP, REPLAY_HELP};
use crate::secret::Secret;

#[derive(Parser, Debug, Clone, PartialEq)]
#[command(
    name = "jenkins-cli",
    disable_help_flag = true,
    disable_version_flag = true,
    disable_help_subcommand = true,
    args_override_self = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// With no command the CLI runs `list`, so the root takes its options.
    #[command(flatten)]
    pub list: ListOptions,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum Command {
    /// The detached worker a stale job cache starts.
    #[command(name = "refresh-job-cache", hide = true)]
    RefreshJobCache,
    /// The detached worker that refreshes the minimum-version policy.
    #[command(name = "refresh-version-policy", hide = true)]
    RefreshVersionPolicy,
    #[command(
        about = "Authentication commands: login, status, list, use, current, rename, logout",
        subcommand_required = true
    )]
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    #[command(about = "List Jenkins jobs")]
    List(ListArgs),
    #[command(about = "Show parameter definitions for a Jenkins job")]
    Params(ParamsArgs),
    #[command(about = "Print a job or folder's raw config.xml, or replace it with --apply")]
    Config(ConfigArgs),
    #[command(about = "Create a Jenkins item from a config.xml file or by copying a job")]
    Create(CreateArgs),
    #[command(about = "Trigger a Jenkins build")]
    Build(BuildArgs),
    #[command(about = "Show last build status for a job", after_help = BUILD_METADATA_HELP)]
    Status(StatusArgs),
    #[command(about = "Show paginated build history for a job", after_help = BUILD_METADATA_HELP)]
    History(HistoryArgs),
    #[command(about = "Wait for a Jenkins build to finish", after_help = BUILD_METADATA_HELP)]
    Wait(WaitArgs),
    #[command(about = "Stream Jenkins build logs")]
    Logs(LogsArgs),
    #[command(about = "Inspect published test results for a build")]
    Tests(TestsArgs),
    #[command(about = "Show why a build ran and which commits it contains")]
    Changes(ChangesArgs),
    #[command(about = "List or download build artifacts")]
    Artifacts(ArtifactsArgs),
    #[command(about = "List running builds and open one in the browser")]
    Run(JsonArg),
    #[command(about = "Cancel a queued or running build")]
    Cancel(CancelArgs),
    #[command(about = "Show the Jenkins build queue")]
    Queue(QueueArgs),
    #[command(about = "Show Jenkins agents and executor usage")]
    Nodes(NodesArgs),
    #[command(about = "Rerun the last failed build for a job")]
    Rerun(BuildTargetArgs),
    #[command(about = "Run a Pipeline build again with an edited Jenkinsfile", after_help = REPLAY_HELP)]
    Replay(ReplayArgs),
    #[command(about = "Check a Declarative Jenkinsfile with Jenkins before you push it")]
    Lint(LintArgs),
    #[command(
        about = "Pending Pipeline input actions: list, approve, abort",
        subcommand_required = true
    )]
    Input {
        #[command(subcommand)]
        command: InputCommand,
    },
    #[command(about = "Update the jenkins-cli binary")]
    Update(UpdateArgs),
    #[command(
        about = "Show help (--full prints every command's options; --json prints the catalog)"
    )]
    Help(HelpArgs),
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum AuthCommand {
    #[command(about = "Save Jenkins credentials")]
    Login(LoginArgs),
    #[command(about = "Validate credentials against Jenkins")]
    Status(JsonArg),
    #[command(about = "List stored credential profiles")]
    List(JsonArg),
    #[command(about = "Set the default credential profile")]
    Use(UseArgs),
    #[command(about = "Show which credentials would be used")]
    Current(JsonArg),
    #[command(about = "Rename a stored credential profile")]
    Rename(RenameArgs),
    #[command(about = "Remove local credentials (one or --all)")]
    Logout(LogoutArgs),
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum InputCommand {
    #[command(about = "List pending input actions for one build")]
    List(BuildTargetArgs),
    #[command(about = "Approve a parameterless pending input action")]
    Approve(InputMutationArgs),
    #[command(about = "Abort a pending input action")]
    Abort(InputMutationArgs),
}

#[derive(Args, Debug, Clone, PartialEq)]
pub struct LoginArgs {
    #[arg(long, help = "Jenkins base URL")]
    pub url: Option<String>,
    #[arg(long, help = "Jenkins username")]
    pub user: Option<String>,
    #[arg(
        long,
        visible_alias = "api-token",
        alias = "apiToken",
        help = "Jenkins API token"
    )]
    pub token: Option<Secret>,
    #[arg(
        long,
        alias = "branchParam",
        help = "Branch parameter name (default from env/config)"
    )]
    pub branch_param: Option<String>,
    #[arg(long, help = "Profile name to create or update")]
    pub profile: Option<String>,
    #[arg(
        long,
        default_value_t = true,
        overrides_with = "no_keychain",
        help = "Store the token in the OS keychain when available (use --no-keychain to force plaintext)"
    )]
    pub keychain: bool,
    #[arg(long, hide = true, overrides_with = "keychain")]
    pub no_keychain: bool,
    #[arg(
        long,
        overrides_with = "no_protected",
        help = "Make the profile read-only: builds, cancels, and reruns then need --confirm-protected (use --no-protected to clear)"
    )]
    pub protected: bool,
    #[arg(long, hide = true, overrides_with = "protected")]
    pub no_protected: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct UseArgs {
    #[arg(value_name = "name", help = "Profile name")]
    pub name: String,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct RenameArgs {
    #[arg(value_name = "old", help = "Current profile name")]
    pub old: String,
    #[arg(value_name = "new", help = "New profile name")]
    pub new: String,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct LogoutArgs {
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_all",
        help = "Delete every stored profile"
    )]
    pub all: bool,
    #[arg(long, hide = true, overrides_with = "all")]
    pub no_all: bool,
}

/// The `list` options without `--json`, which the root already has as a global.
#[derive(Args, Debug, Clone, PartialEq)]
pub struct ListOptions {
    #[arg(long, help = "Search jobs by name or description")]
    pub search: Option<String>,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_refresh",
        help = "Refresh the job cache from Jenkins"
    )]
    pub refresh: bool,
    #[arg(long, hide = true, overrides_with = "refresh")]
    pub no_refresh: bool,
    #[arg(
        long,
        alias = "activeOnly",
        default_value_t = false,
        overrides_with = "no_active_only",
        help = "Show built jobs not marked disabled by Jenkins"
    )]
    pub active_only: bool,
    #[arg(
        long,
        hide = true,
        alias = "no-activeOnly",
        overrides_with = "active_only"
    )]
    pub no_active_only: bool,
    #[arg(long, value_parser = yargs_number, help = "Print or return at most N jobs after filtering")]
    pub limit: Option<f64>,
}

#[derive(Args, Debug, Clone, PartialEq)]
pub struct ListArgs {
    #[command(flatten)]
    pub options: ListOptions,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ParamsArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ConfigArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[arg(long, help = "Path to a config.xml to replace the item's config with")]
    pub apply: Option<String>,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CreateArgs {
    #[arg(value_name = "name", help = "Name for the new item")]
    pub name: String,
    #[arg(
        long,
        help = "Path to a config.xml file for the new item (- for stdin)"
    )]
    pub config: Option<String>,
    #[arg(
        long,
        alias = "copyFrom",
        help = "Job name or URL to copy the new item from"
    )]
    pub copy_from: Option<String>,
    #[arg(
        long,
        alias = "folderUrl",
        help = "Folder URL to create the item in (default: root)"
    )]
    pub folder_url: Option<String>,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[arg(long, help = "Branch name to build")]
    pub branch: Option<String>,
    /// The default is shown in help; whether the flag was passed is read from
    /// the raw arguments.
    #[arg(
        long,
        alias = "branchParam",
        default_value = "BRANCH",
        help = "Parameter name for the branch"
    )]
    pub branch_param: String,
    #[arg(long, num_args = 1.., action = clap::ArgAction::Append, help = "Custom build parameter in KEY=VALUE format (repeatable)")]
    pub param: Vec<String>,
    #[arg(
        long,
        alias = "withoutParams",
        default_value_t = false,
        overrides_with = "no_without_params",
        help = "Trigger build without parameters (non-interactive only; ignored when prompts are shown)"
    )]
    pub without_params: bool,
    #[arg(
        long,
        hide = true,
        alias = "no-withoutParams",
        overrides_with = "without_params"
    )]
    pub no_without_params: bool,
    #[arg(long, hide = true, alias = "defaultBranch", default_value_t = false)]
    pub default_branch: bool,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_watch",
        help = "Watch build status until completion"
    )]
    pub watch: bool,
    #[arg(long, hide = true, overrides_with = "watch")]
    pub no_watch: bool,
    #[command(flatten)]
    pub interval: IntervalArg,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct StatusArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[command(flatten)]
    pub build: BuildArg,
    #[command(flatten)]
    pub build_url: BuildUrlArg,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_watch",
        help = "Watch selected build status until completion"
    )]
    pub watch: bool,
    #[arg(long, hide = true, overrides_with = "watch")]
    pub no_watch: bool,
    #[command(flatten)]
    pub interval: IntervalArg,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq)]
pub struct HistoryArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[arg(long, value_parser = yargs_number, default_value = "0", help = "Skip the first N builds before showing a page")]
    pub offset: f64,
    #[arg(long, value_parser = yargs_number, default_value = "5", help = "Show N builds per page (one document with --json)")]
    pub limit: f64,
    #[command(flatten)]
    pub json: JsonArg,
    /// Registered positively, so `--no-changes` is the user-facing spelling.
    #[arg(
        long,
        default_value_t = true,
        overrides_with = "no_changes",
        help = "With --json, list each build's commits, up to 20 (--no-changes to skip)"
    )]
    pub changes: bool,
    #[arg(long, hide = true, overrides_with = "changes")]
    pub no_changes: bool,
    #[arg(
        long,
        default_value_t = true,
        overrides_with = "no_stages",
        help = "Fetch Pipeline stages and the failed step, one request per build (--no-stages to skip)"
    )]
    pub stages: bool,
    #[arg(long, hide = true, overrides_with = "stages")]
    pub no_stages: bool,
    #[command(flatten)]
    pub filter: ChangeFilterArgs,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct WaitArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[command(flatten)]
    pub build: BuildArg,
    #[command(flatten)]
    pub build_url: BuildUrlArg,
    #[command(flatten)]
    pub queue_url: QueueUrlArg,
    #[command(flatten)]
    pub interval: IntervalArg,
    /// The overall wait deadline. The request timeout then comes only from
    /// JENKINS_TIMEOUT_MS or the profile.
    #[arg(
        long,
        help = "Overall wait deadline (e.g. 30m, 2h); the request timeout comes from JENKINS_TIMEOUT_MS or the profile"
    )]
    pub timeout: Option<String>,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq)]
pub struct LogsArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[command(flatten)]
    pub build: BuildArg,
    #[command(flatten)]
    pub build_url: BuildUrlArg,
    #[command(flatten)]
    pub queue_url: QueueUrlArg,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_jsonl",
        help = "Stream one compact JSON event per line (implies non-interactive)"
    )]
    pub jsonl: bool,
    #[arg(long, hide = true, overrides_with = "jsonl")]
    pub no_jsonl: bool,
    /// Defaults to whether stdout is a terminal, decided by the command.
    #[arg(
        long,
        overrides_with = "no_follow",
        help = "Keep streaming logs until build completes"
    )]
    pub follow: bool,
    #[arg(long, hide = true, overrides_with = "follow")]
    pub no_follow: bool,
    #[arg(long, help = "Polling interval when following (e.g. 1s)")]
    pub poll: Option<String>,
    #[arg(long, value_parser = yargs_number, help = "Show only the last N existing lines")]
    pub tail: Option<f64>,
    #[arg(long, help = "Show logs after a duration or ISO-8601 timestamp")]
    pub since: Option<String>,
    #[arg(long, conflicts_with_all = ["stage_id", "failed"], help = "Show logs for a uniquely named Pipeline stage")]
    pub stage: Option<String>,
    #[arg(
        long,
        alias = "stageId",
        conflicts_with = "failed",
        help = "Show logs for a Pipeline stage or node id"
    )]
    pub stage_id: Option<String>,
    #[arg(
        long,
        overrides_with = "no_failed",
        help = "Show the failed Pipeline stage and relevant error log"
    )]
    pub failed: bool,
    #[arg(long, hide = true, overrides_with = "failed")]
    pub no_failed: bool,
    #[arg(
        long,
        overrides_with = "no_plain",
        help = "Strip ANSI, Jenkins metadata, and Pipeline framing"
    )]
    pub plain: bool,
    #[arg(long, hide = true, overrides_with = "plain")]
    pub no_plain: bool,
    /// Registered positively, so `--no-timestamps` is the user-facing spelling.
    #[arg(
        long,
        default_value_t = true,
        overrides_with = "no_timestamps",
        help = "Keep leading bracketed timestamps (--no-timestamps to strip)"
    )]
    pub timestamps: bool,
    #[arg(long, hide = true, overrides_with = "timestamps")]
    pub no_timestamps: bool,
    #[arg(long, help = "Show lines matching a JavaScript regular expression")]
    pub grep: Option<String>,
    #[arg(long, value_parser = yargs_number, help = "Show N lines around each --grep match")]
    pub context: Option<f64>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct TestsArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[command(flatten)]
    pub build: BuildArg,
    #[command(flatten)]
    pub build_url: BuildUrlArg,
    #[command(flatten)]
    pub json: JsonArg,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_failed",
        help = "Show failing test cases, messages, and stack traces"
    )]
    pub failed: bool,
    #[arg(long, hide = true, overrides_with = "failed")]
    pub no_failed: bool,
}

#[derive(Args, Debug, Clone, PartialEq)]
pub struct ChangesArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[command(flatten)]
    pub build: BuildArg,
    #[command(flatten)]
    pub build_url: BuildUrlArg,
    #[command(flatten)]
    pub json: JsonArg,
    #[arg(long, value_parser = yargs_number, default_value = "20", help = "Show at most N changes")]
    pub limit: f64,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_paths",
        help = "Include each change's affected file paths"
    )]
    pub paths: bool,
    #[arg(long, hide = true, overrides_with = "paths")]
    pub no_paths: bool,
    #[command(flatten)]
    pub filter: ChangeFilterArgs,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ArtifactsArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[command(flatten)]
    pub build: BuildArg,
    #[command(flatten)]
    pub build_url: BuildUrlArg,
    #[command(flatten)]
    pub json: JsonArg,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_download",
        help = "Download artifacts instead of only listing them"
    )]
    pub download: bool,
    #[arg(long, hide = true, overrides_with = "download")]
    pub no_download: bool,
    #[arg(long, help = "Destination directory for downloads (default: cwd)")]
    pub dest: Option<String>,
    #[arg(long, num_args = 1.., action = clap::ArgAction::Append, help = "Restrict downloads to a relativePath (repeatable). Implies --download")]
    pub artifact: Vec<String>,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_force",
        help = "Overwrite existing files when downloading"
    )]
    pub force: bool,
    #[arg(long, hide = true, overrides_with = "force")]
    pub no_force: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CancelArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[command(flatten)]
    pub build: BuildArg,
    #[command(flatten)]
    pub build_url: BuildUrlArg,
    #[command(flatten)]
    pub queue_url: QueueUrlArg,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct QueueArgs {
    #[arg(long, help = "Filter queued items to a job name")]
    pub job: Option<String>,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct NodesArgs {
    #[arg(
        long,
        alias = "offlineOnly",
        default_value_t = false,
        overrides_with = "no_offline_only",
        help = "Show only offline nodes"
    )]
    pub offline_only: bool,
    #[arg(
        long,
        hide = true,
        alias = "no-offlineOnly",
        overrides_with = "offline_only"
    )]
    pub no_offline_only: bool,
    #[command(flatten)]
    pub json: JsonArg,
}

/// A job plus an exact build: `rerun` and `input list`.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildTargetArgs {
    #[command(flatten)]
    pub job: JobArgs,
    #[command(flatten)]
    pub build: BuildArg,
    #[command(flatten)]
    pub build_url: BuildUrlArg,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ReplayArgs {
    #[command(flatten)]
    pub target: BuildTargetArgs,
    #[arg(long, help = "Edited main script to run (a file path, or - for stdin)")]
    pub script: Option<String>,
    #[arg(long, num_args = 1.., action = clap::ArgAction::Append, help = "Replace a script the build loaded with `load`, as NAME=file (repeatable)")]
    pub loaded: Vec<String>,
    #[arg(
        long,
        alias = "printScript",
        default_value_t = false,
        overrides_with = "no_print_script",
        help = "Print the build's main script to stdout and exit"
    )]
    pub print_script: bool,
    #[arg(
        long,
        hide = true,
        alias = "no-printScript",
        overrides_with = "print_script"
    )]
    pub no_print_script: bool,
    #[arg(
        long,
        alias = "printLoaded",
        help = "Print one loaded script, such as Script1, to stdout and exit"
    )]
    pub print_loaded: Option<String>,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_follow",
        help = "Stream the new build's logs and exit with its result"
    )]
    pub follow: bool,
    #[arg(long, hide = true, overrides_with = "follow")]
    pub no_follow: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct LintArgs {
    #[arg(
        value_name = "file",
        default_value = "Jenkinsfile",
        help = "Jenkinsfile to check (default: ./Jenkinsfile; - for stdin)"
    )]
    pub file: String,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct InputMutationArgs {
    #[command(flatten)]
    pub target: BuildTargetArgs,
    #[arg(
        long,
        help = "Pending input action id (required when several are pending)"
    )]
    pub id: Option<String>,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_yes",
        help = "Skip the confirmation prompt; required with --non-interactive or --json"
    )]
    pub yes: bool,
    #[arg(long, hide = true, overrides_with = "yes")]
    pub no_yes: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct UpdateArgs {
    #[arg(
        value_name = "tag",
        help = "Install a specific version tag (e.g. v0.2.4)"
    )]
    pub tag: Option<String>,
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_check",
        help = "Check for updates without installing"
    )]
    pub check: bool,
    #[arg(long, hide = true, overrides_with = "check")]
    pub no_check: bool,
    #[arg(long, help = "Set update channel: stable or prerelease")]
    pub channel: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct HelpArgs {
    #[arg(
        long,
        default_value_t = false,
        overrides_with = "no_full",
        help = "Print the complete option reference for every command in one output"
    )]
    pub full: bool,
    #[arg(long, hide = true, overrides_with = "full")]
    pub no_full: bool,
}

impl Command {
    /// The command path as 1.x named it, e.g. `["auth", "login"]`.
    pub fn path(&self) -> Vec<&'static str> {
        match self {
            Command::RefreshJobCache => vec!["refresh-job-cache"],
            Command::RefreshVersionPolicy => vec!["refresh-version-policy"],
            Command::Auth { command } => vec![
                "auth",
                match command {
                    AuthCommand::Login(_) => "login",
                    AuthCommand::Status(_) => "status",
                    AuthCommand::List(_) => "list",
                    AuthCommand::Use(_) => "use",
                    AuthCommand::Current(_) => "current",
                    AuthCommand::Rename(_) => "rename",
                    AuthCommand::Logout(_) => "logout",
                },
            ],
            Command::List(_) => vec!["list"],
            Command::Params(_) => vec!["params"],
            Command::Config(_) => vec!["config"],
            Command::Create(_) => vec!["create"],
            Command::Build(_) => vec!["build"],
            Command::Status(_) => vec!["status"],
            Command::History(_) => vec!["history"],
            Command::Wait(_) => vec!["wait"],
            Command::Logs(_) => vec!["logs"],
            Command::Tests(_) => vec!["tests"],
            Command::Changes(_) => vec!["changes"],
            Command::Artifacts(_) => vec!["artifacts"],
            Command::Run(_) => vec!["run"],
            Command::Cancel(_) => vec!["cancel"],
            Command::Queue(_) => vec!["queue"],
            Command::Nodes(_) => vec!["nodes"],
            Command::Rerun(_) => vec!["rerun"],
            Command::Replay(_) => vec!["replay"],
            Command::Lint(_) => vec!["lint"],
            Command::Input { command } => vec![
                "input",
                match command {
                    InputCommand::List(_) => "list",
                    InputCommand::Approve(_) => "approve",
                    InputCommand::Abort(_) => "abort",
                },
            ],
            Command::Update(_) => vec!["update"],
            Command::Help(_) => vec!["help"],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::JSON_HELP;
    use clap::CommandFactory;

    #[test]
    fn command_tree_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn local_json_help_is_the_shared_text() {
        let cmd = Cli::command();
        let status = cmd.find_subcommand("status").unwrap();
        let json = status
            .get_arguments()
            .find(|arg| arg.get_id() == "json")
            .unwrap();
        assert_eq!(json.get_help().unwrap().to_string(), JSON_HELP);
    }
}
