//! The full command tree. Declaration order matches 1.x help order.

use clap::{ArgAction, Args, Parser, Subcommand};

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
    #[command(flatten)]
    pub list: ListOptions,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum Command {
    #[command(name = "refresh-job-cache", hide = true)]
    RefreshJobCache,
    #[command(name = "refresh-version-policy", hide = true)]
    RefreshVersionPolicy,
    /// Authentication commands: login, status, list, use, current, rename, logout
    #[command(subcommand_required = true)]
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// List Jenkins jobs
    List(ListArgs),
    /// Show parameter definitions for a Jenkins job
    Params(ParamsArgs),
    /// Print a job or folder's raw config.xml, or replace it with --apply
    Config(ConfigArgs),
    /// Create a Jenkins item from a config.xml file or by copying a job
    Create(CreateArgs),
    /// Trigger a Jenkins build
    Build(BuildArgs),
    /// Show last build status for a job
    #[command(after_help = BUILD_METADATA_HELP)]
    Status(StatusArgs),
    /// Show paginated build history for a job
    #[command(after_help = BUILD_METADATA_HELP)]
    History(HistoryArgs),
    /// Wait for a Jenkins build to finish
    #[command(after_help = BUILD_METADATA_HELP)]
    Wait(WaitArgs),
    /// Stream Jenkins build logs
    Logs(LogsArgs),
    /// Inspect published test results for a build
    Tests(TestsArgs),
    /// Show why a build ran and which commits it contains
    Changes(ChangesArgs),
    /// List or download build artifacts
    Artifacts(ArtifactsArgs),
    /// List running builds and open one in the browser
    Run(JsonArg),
    /// Cancel a queued or running build
    Cancel(CancelArgs),
    /// Show the Jenkins build queue
    Queue(QueueArgs),
    /// Show Jenkins agents and executor usage
    Nodes(NodesArgs),
    /// Rerun the last failed build for a job
    Rerun(BuildTargetArgs),
    /// Run a Pipeline build again with an edited Jenkinsfile
    #[command(after_help = REPLAY_HELP)]
    Replay(ReplayArgs),
    /// Check a Declarative Jenkinsfile with Jenkins before you push it
    Lint(LintArgs),
    /// Pending Pipeline input actions: list, approve, abort
    #[command(subcommand_required = true)]
    Input {
        #[command(subcommand)]
        command: InputCommand,
    },
    /// Update the jenkins-cli binary
    Update(UpdateArgs),
    /// Show help (--full prints every command's options; --json prints the catalog)
    Help(HelpArgs),
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum AuthCommand {
    /// Save Jenkins credentials
    Login(LoginArgs),
    /// Validate credentials against Jenkins
    Status(JsonArg),
    /// List stored credential profiles
    List(JsonArg),
    /// Set the default credential profile
    Use(UseArgs),
    /// Show which credentials would be used
    Current(JsonArg),
    /// Rename a stored credential profile
    Rename(RenameArgs),
    /// Remove local credentials (one or --all)
    Logout(LogoutArgs),
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum InputCommand {
    /// List pending input actions for one build
    List(BuildTargetArgs),
    /// Approve a parameterless pending input action
    Approve(InputMutationArgs),
    /// Abort a pending input action
    Abort(InputMutationArgs),
}

#[derive(Args, Debug, Clone, PartialEq)]
pub struct LoginArgs {
    /// Jenkins base URL
    #[arg(long)]
    pub url: Option<String>,
    /// Jenkins username
    #[arg(long)]
    pub user: Option<String>,
    /// Jenkins API token
    #[arg(long, visible_alias = "api-token")]
    pub token: Option<Secret>,
    /// Read the Jenkins API token from standard input (keeps it out of process arguments)
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub token_stdin: bool,
    /// Branch parameter name (default from env/config)
    #[arg(long)]
    pub branch_param: Option<String>,
    /// Profile name to create or update
    #[arg(long)]
    pub profile: Option<String>,
    /// Store the token in the OS keychain when available (use --no-keychain to force plaintext)
    #[arg(long, action = ArgAction::Set, default_value_t = true)]
    pub keychain: bool,
    /// Make the profile read-only: builds, cancels, and reruns then need --confirm-protected (use --no-protected to clear)
    #[arg(long)]
    pub protected: Option<bool>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct UseArgs {
    /// Profile name
    #[arg(value_name = "name")]
    pub name: String,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct RenameArgs {
    /// Current profile name
    #[arg(value_name = "old")]
    pub old: String,
    /// New profile name
    #[arg(value_name = "new")]
    pub new: String,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct LogoutArgs {
    /// Delete every stored profile
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub all: bool,
}

#[derive(Args, Debug, Clone, PartialEq)]
pub struct ListOptions {
    /// Search jobs by name or description
    #[arg(long)]
    pub search: Option<String>,
    /// Refresh the job cache from Jenkins
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub refresh: bool,
    /// Show built jobs not marked disabled by Jenkins
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub active_only: bool,
    /// Print or return at most N jobs after filtering
    #[arg(long, value_parser = yargs_number)]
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
    /// Path to a config.xml to replace the item's config with
    #[arg(long)]
    pub apply: Option<String>,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CreateArgs {
    /// Name for the new item
    #[arg(value_name = "name")]
    pub name: String,
    /// Path to a config.xml file for the new item (- for stdin)
    #[arg(long)]
    pub config: Option<String>,
    /// Job name or URL to copy the new item from
    #[arg(long)]
    pub copy_from: Option<String>,
    /// Folder URL to create the item in (default: root)
    #[arg(long)]
    pub folder_url: Option<String>,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildArgs {
    #[command(flatten)]
    pub job: JobArgs,
    /// Branch name to build
    #[arg(long)]
    pub branch: Option<String>,
    /// Parameter name for the branch
    #[arg(long, default_value = "BRANCH")]
    pub branch_param: String,
    /// Custom build parameter in KEY=VALUE format (repeatable)
    #[arg(long, num_args = 1.., action = ArgAction::Append)]
    pub param: Vec<String>,
    /// Trigger build without parameters (non-interactive only; ignored when prompts are shown)
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub without_params: bool,
    #[arg(long, hide = true, action = ArgAction::Set, default_value_t = false)]
    pub default_branch: bool,
    /// Watch build status until completion
    #[arg(long)]
    pub watch: Option<bool>,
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
    /// Watch selected build status until completion
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub watch: bool,
    #[command(flatten)]
    pub interval: IntervalArg,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq)]
pub struct HistoryArgs {
    #[command(flatten)]
    pub job: JobArgs,
    /// Skip the first N builds before showing a page
    #[arg(long, value_parser = yargs_number, default_value = "0")]
    pub offset: f64,
    /// Show N builds per page (one document with --json)
    #[arg(long, value_parser = yargs_number, default_value = "5")]
    pub limit: f64,
    #[command(flatten)]
    pub json: JsonArg,
    /// With --json, list each build's commits, up to 20 (--no-changes to skip)
    #[arg(long, action = ArgAction::Set, default_value_t = true)]
    pub changes: bool,
    /// Fetch Pipeline stages and the failed step, one request per build (--no-stages to skip)
    #[arg(long, action = ArgAction::Set, default_value_t = true)]
    pub stages: bool,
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
    /// Overall wait deadline (e.g. 30m, 2h); the request timeout comes from JENKINS_TIMEOUT_MS or the profile
    #[arg(long)]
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
    /// Stream one compact JSON event per line (implies non-interactive)
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub jsonl: bool,
    /// Keep streaming logs until build completes
    #[arg(long)]
    pub follow: Option<bool>,
    /// Polling interval when following (e.g. 1s)
    #[arg(long)]
    pub poll: Option<String>,
    /// Show only the last N existing lines
    #[arg(long, value_parser = yargs_number)]
    pub tail: Option<f64>,
    /// Show logs after a duration or ISO-8601 timestamp
    #[arg(long)]
    pub since: Option<String>,
    /// Show logs for a uniquely named Pipeline stage
    #[arg(long, conflicts_with_all = ["stage_id", "failed"])]
    pub stage: Option<String>,
    /// Show logs for a Pipeline stage or node id
    #[arg(long, conflicts_with = "failed")]
    pub stage_id: Option<String>,
    /// Show the failed Pipeline stage and relevant error log
    #[arg(long)]
    pub failed: Option<bool>,
    /// Strip ANSI, Jenkins metadata, and Pipeline framing
    #[arg(long)]
    pub plain: Option<bool>,
    /// Keep leading bracketed timestamps (--no-timestamps to strip)
    #[arg(long, action = ArgAction::Set, default_value_t = true)]
    pub timestamps: bool,
    /// Show lines matching a JavaScript regular expression
    #[arg(long)]
    pub grep: Option<String>,
    /// Show N lines around each --grep match
    #[arg(long, value_parser = yargs_number)]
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
    /// Show failing test cases, messages, and stack traces
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub failed: bool,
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
    /// Show at most N changes
    #[arg(long, value_parser = yargs_number, default_value = "20")]
    pub limit: f64,
    /// Include each change's affected file paths
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub paths: bool,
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
    /// Download artifacts instead of only listing them
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub download: bool,
    /// Destination directory for downloads (default: cwd)
    #[arg(long)]
    pub dest: Option<String>,
    /// Restrict downloads to a relativePath (repeatable). Implies --download
    #[arg(long, num_args = 1.., action = ArgAction::Append)]
    pub artifact: Vec<String>,
    /// Overwrite existing files when downloading
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub force: bool,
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
    /// Filter queued items to a job name
    #[arg(long)]
    pub job: Option<String>,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct NodesArgs {
    /// Show only offline nodes
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub offline_only: bool,
    #[command(flatten)]
    pub json: JsonArg,
}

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
    /// Edited main script to run (a file path, or - for stdin)
    #[arg(long)]
    pub script: Option<String>,
    /// Replace a script the build loaded with `load`, as NAME=file (repeatable)
    #[arg(long, num_args = 1.., action = ArgAction::Append)]
    pub loaded: Vec<String>,
    /// Print the build's main script to stdout and exit
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub print_script: bool,
    /// Print one loaded script, such as Script1, to stdout and exit
    #[arg(long)]
    pub print_loaded: Option<String>,
    /// Stream the new build's logs and exit with its result
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub follow: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct LintArgs {
    /// Jenkinsfile to check (default: ./Jenkinsfile; - for stdin)
    #[arg(value_name = "file", default_value = "Jenkinsfile")]
    pub file: String,
    #[command(flatten)]
    pub json: JsonArg,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct InputMutationArgs {
    #[command(flatten)]
    pub target: BuildTargetArgs,
    /// Pending input action id (required when several are pending)
    #[arg(long)]
    pub id: Option<String>,
    /// Skip the confirmation prompt; required with --non-interactive or --json
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub yes: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct UpdateArgs {
    /// Install a specific version tag (e.g. v0.2.4)
    #[arg(value_name = "tag")]
    pub tag: Option<String>,
    /// Check for updates without installing
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub check: bool,
    /// Set update channel: stable or prerelease
    #[arg(long)]
    pub channel: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct HelpArgs {
    /// Print the complete option reference for every command in one output
    #[arg(long, action = ArgAction::Set, default_value_t = false)]
    pub full: bool,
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
