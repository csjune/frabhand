//! Commands and option conflicts are independent of session and credential I/O.
use super::mcp_cli;
use clap::{Parser, Subcommand};
use frabhand::config::{Auth, Provider};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version = env!("FRABHAND_BUILD_VERSION"), about = "frabhand · Native Rust agent harness")]
pub(super) struct Args {
    /// Print license notices for the bundled syntax definitions and exit.
    #[arg(long)]
    pub(super) syntax_licenses: bool,
    /// Use an isolated settings, credential and session directory under FRABHAND_HOME/profiles.
    #[arg(long, global = true, value_name = "NAME")]
    pub(super) profile: Option<String>,
    /// Require a full-screen terminal.
    #[arg(long, conflicts_with_all = ["headless", "line"])]
    pub(super) tui: bool,
    /// Use the line prompt instead of the full-screen terminal.
    #[arg(long, conflicts_with = "headless")]
    pub(super) line: bool,
    /// Run one task without the interactive prompt; '-' reads stdin.
    #[arg(
        short = 'p',
        long,
        value_name = "TASK",
        allow_hyphen_values = true,
        group = "headless"
    )]
    pub(super) print: Option<String>,
    /// Emit one JSON event per line on stdout (headless only).
    #[arg(long, requires = "headless")]
    pub(super) json: bool,
    /// Continue the most recent Rust session in this directory.
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    pub(super) latest: bool,
    /// Open a session by ID or prefix; without an ID, pick one (or use the latest with -p).
    #[arg(long, value_name = "ID", num_args=0..=1, default_missing_value = "")]
    pub(super) resume: Option<String>,
    // Transfer terminal lifecycle ownership only, never a command or a draft.
    #[arg(long, hide = true, requires_all = ["tui", "resume"])]
    pub(super) tui_handoff: Option<bool>,
    // Lets a reloaded Windows TUI hand the next restart back to the root process instead of stacking.
    #[cfg(windows)]
    #[arg(long, hide = true, requires_all = ["tui", "resume", "tui_handoff"])]
    pub(super) tui_handoff_file: Option<PathBuf>,
    #[arg(long, visible_alias = "fork-session")]
    pub(super) fork: bool,
    /// Explicitly move a resumed conversation and its history to the supplied connection.
    #[arg(long)]
    pub(super) switch_connection: bool,
    /// Retry the unfinished turn without appending a new prompt.
    #[arg(long, group = "headless")]
    pub(super) resume_pending: bool,
    #[arg(long, value_enum)]
    pub(super) provider: Option<Provider>,
    #[arg(long)]
    pub(super) api_base: Option<String>,
    #[arg(long)]
    pub(super) api_key_env: Option<String>,
    #[arg(long, value_enum)]
    pub(super) auth: Option<Auth>,
    #[arg(long)]
    pub(super) model: Option<String>,
    #[arg(long, value_parser = ["none", "low", "medium", "high", "xhigh", "max", "persistent"])]
    pub(super) effort: Option<String>,
    /// Request Fast priority processing on supported ChatGPT models. May increase usage.
    #[arg(long)]
    pub(super) fast: bool,
    /// Include project AGENTS.md or configured fallback files in model context. Shell commands are not sandboxed.
    #[arg(long)]
    pub(super) trust_project: bool,
    #[arg(long)]
    pub(super) no_auto_resume: bool,
    #[arg(long)]
    pub(super) no_stream: bool,
    /// Enable WebSocket steering in the terminal for OpenAI Responses.
    #[arg(long)]
    pub(super) steer: bool,
    /// Attach an image to the first message; can be repeated.
    #[arg(long, value_name = "FILE")]
    pub(super) image: Vec<PathBuf>,
    #[arg(value_name = "MESSAGE", conflicts_with = "headless")]
    pub(super) initial: Option<String>,
    #[command(subcommand)]
    pub(super) command: Option<Action>,
}

#[derive(Subcommand)]
pub(super) enum Action {
    /// Copy compatible sessions into this profile without changing the source.
    Import {
        #[command(subcommand)]
        source: crate::import::Source,
    },
    /// List local profiles and show the active data directory.
    Profiles,
    /// Set the language of the TUI (English by default).
    Language {
        #[arg(value_parser = ["en", "ko"])]
        code: String,
    },
    /// Copy old Rust session data into a new, unused frabhand home. Stop the old client first.
    Migrate {
        #[arg(long, value_name = "LEGACY_HOME")]
        from: PathBuf,
        /// Include the old config.json; only do this if you trust its hooks and connection settings.
        #[arg(long)]
        include_settings: bool,
        /// Also copy auth.json. Prefer signing in separately to avoid conflicts during token rotation.
        #[arg(long)]
        include_auth: bool,
    },
    /// Use earned Codex reset credits automatically in the last five minutes before expiry.
    AutoReset {
        #[arg(default_value = "status", value_parser = ["status", "on", "off", "watch-once"])]
        action: String,
    },
    /// Sign in with ChatGPT, save an API key, or configure Google Vertex AI.
    Login {
        #[arg(value_name = "SERVICE", default_value = "chatgpt")]
        service: String,
        #[arg(long)]
        key_env: Option<String>,
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        resource: Option<String>,
        #[arg(long)]
        deployment: Option<String>,
        /// Google Cloud project ID for vertex or vertex-claude.
        #[arg(long)]
        project: Option<String>,
        /// Vertex AI location (default: global).
        #[arg(long, requires = "project")]
        location: Option<String>,
        #[arg(long, default_value_t = 1455)]
        port: u16,
        #[arg(long)]
        no_browser: bool,
        #[arg(long)]
        new_account: bool,
        /// Permit the Copilot SDK to save the sign-in in its local credential file.
        #[arg(long)]
        allow_plaintext: bool,
        /// Make this connection the default for new sessions.
        #[arg(long)]
        default: bool,
    },
    /// Remove a saved API key, or revoke and clear the active ChatGPT sign-in.
    Logout {
        #[arg(value_name = "SERVICE", default_value = "chatgpt")]
        service: String,
        #[arg(long)]
        key_env: Option<String>,
    },
    /// Serve an Agent Client Protocol v1 endpoint on stdio.
    Acp,
    /// List installed skills, including project skills when trusted.
    Skills,
    /// Configure or use Model Context Protocol servers.
    Mcp {
        #[command(subcommand)]
        action: Option<mcp_cli::Action>,
    },
    /// Show which credentials are available without printing them.
    Status,
    /// List models from the configured provider.
    Models {
        #[arg(long)]
        api_base: Option<String>,
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long, value_enum)]
        provider: Option<Provider>,
        #[arg(long)]
        sync: bool,
        #[arg(long, requires = "sync")]
        catalog_url: Option<String>,
    },
    /// Check the local Rust environment without making a network request.
    Doctor,
    /// Verify a connection through a small model and shell round trip.
    Check {
        service: Option<String>,
        #[arg(long, value_enum)]
        provider: Option<Provider>,
        #[arg(long)]
        api_base: Option<String>,
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "low", value_parser = ["low", "medium", "high"])]
        effort: String,
    },
    /// Report logical file sizes by category for the selected home, in bytes.
    Storage,
    /// Print portable preferences without accounts, endpoints, hook commands or credentials.
    ExportSettings,
    /// Reclaim space from expired Rust trash, old tool output and orphaned data.
    Gc {
        #[arg(long, default_value_t = 30.0, conflicts_with = "older_than")]
        days: f64,
        /// Equivalent to --days N (for example, 30d).
        #[arg(long, value_name = "Nd")]
        older_than: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Rebuild and install the Rust CLI from this checkout.
    Update {
        #[arg(long)]
        manifest_path: Option<PathBuf>,
    },
    /// List, export or delete Rust sessions.
    Sessions {
        #[arg(long, global = true)]
        all: bool,
        #[arg(long, global = true, default_value_t = 30)]
        limit: usize,
        #[command(subcommand)]
        action: Option<Sessions>,
    },
    /// Inspect or explicitly trim a session's model context.
    Context {
        #[arg(long)]
        session: Option<String>,
        #[command(subcommand)]
        action: ContextAction,
    },
    /// Print or verify the model request/response trace of a Rust session.
    Trace {
        id: Option<String>,
        #[arg(long, conflicts_with = "verify")]
        request: Option<usize>,
        #[arg(long)]
        verify: bool,
        #[arg(short, long, requires = "request")]
        output: Option<PathBuf>,
    },
    /// Sum locally recorded token counts.
    Stats {
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 7.0)]
        days: f64,
        #[arg(long)]
        by_model: bool,
    },
}

#[derive(Subcommand)]
pub(super) enum ContextAction {
    Info,
    Trim {
        #[arg(long)]
        keep_turns: usize,
    },
    Restore {
        archive: String,
    },
}

#[derive(Subcommand)]
pub(super) enum Sessions {
    List,
    /// Search titles and conversation history; print IDs, never message contents.
    Search {
        query: String,
        /// Also scan saved command output, which can be large.
        #[arg(long)]
        outputs: bool,
    },
    /// Export a transcript as Markdown, HTML, or raw JSON.
    Export {
        id: String,
        #[arg(long, conflicts_with = "html")]
        json: bool,
        #[arg(long)]
        html: bool,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Move the session to the Rust trash directory.
    #[command(visible_alias = "rm")]
    Delete {
        id: String,
        #[arg(short, long)]
        yes: bool,
    },
    Rename {
        id: String,
        title: String,
    },
    Fork {
        id: String,
    },
    Trash,
    Restore {
        id: String,
    },
}
