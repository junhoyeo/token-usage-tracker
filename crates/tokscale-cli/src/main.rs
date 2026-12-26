mod amp;
mod antigravity;
mod auth;
mod capy;
mod client_diagnostics;
mod commands;
mod cursor;
mod device;
mod devin_cloud;
mod factory_auth;
mod factory_cloud;
mod hindsight;
mod paths;
mod process_liveness;
mod submission_warnings;
mod trae;
mod tui;
mod ui_glyphs;
mod warp;

use crate::tui::client_ui;
use crate::ui_glyphs::Glyphs;
use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tui::Tab;

#[derive(Parser)]
#[command(name = "tokscale")]
#[command(author, version, about = "AI token usage analytics")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[arg(short, long)]
    theme: Option<String>,

    #[arg(
        long,
        global = true,
        help = "Use local data and cached pricing without network requests"
    )]
    offline: bool,

    #[arg(short, long, default_value = "0")]
    refresh: u64,

    #[arg(long)]
    debug: bool,

    #[arg(long)]
    test_data: bool,

    #[arg(long, help = "Output as JSON")]
    json: bool,

    #[arg(long, help = "Use legacy CLI table output")]
    light: bool,

    #[arg(
        long = "write-cache",
        requires = "light",
        conflicts_with = "no_write_cache",
        help = "After --light renders, atomically overwrite the TUI cache with this report's data so the next `tokscale tui` starts from fresh data. Persists across invocations via settings.json `light.writeCache`."
    )]
    write_cache: bool,

    #[arg(
        long = "no-write-cache",
        requires = "light",
        conflicts_with = "write_cache",
        help = "Skip cache write even if settings.json `light.writeCache` is true. Only valid with --light."
    )]
    no_write_cache: bool,

    #[arg(
        long = "hide-zero",
        help = "Hide entries whose token counts, cost, and duration are all zero. Report totals still include them. Implies the static report view instead of the interactive TUI."
    )]
    hide_zero: bool,

    #[command(flatten)]
    clients: ClientFlags,

    #[command(flatten)]
    date: DateRangeFlags,

    #[arg(
        long,
        value_name = "PATH",
        global = true,
        help = "Read local session data from this home directory for local report commands"
    )]
    home: Option<String>,

    #[arg(long, help = "Show processing time")]
    benchmark: bool,

    #[arg(
        long,
        value_name = "STRATEGY",
        default_value = "client,model",
        help = "Grouping strategy for --light and --json output: model, client,model, client,provider,model, workspace,model, session,model, client,session,model, machine,model"
    )]
    group_by: String,

    #[arg(
        long = "merge-worktrees",
        help = "With --group-by workspace,model: fold git worktrees into their parent repository so each repo is one row"
    )]
    merge_worktrees: bool,

    #[arg(
        long,
        global = true,
        help = "Disable spinner (for AI agents and scripts)"
    )]
    no_spinner: bool,
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = "Show model usage report")]
    Models {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        light: bool,
        #[command(flatten)]
        clients: ClientFlags,
        #[command(flatten)]
        date: DateRangeFlags,
        #[arg(long, help = "Show processing time")]
        benchmark: bool,
        #[arg(
            long,
            value_name = "STRATEGY",
            default_value = "client,model",
            help = "Grouping strategy for --light and --json output: model, client,model, client,provider,model, workspace,model, session,model, client,session,model, machine,model"
        )]
        group_by: String,
        #[arg(
            long = "merge-worktrees",
            help = "With --group-by workspace,model: fold git worktrees into their parent repository so each repo is one row"
        )]
        merge_worktrees: bool,
        #[arg(
            long = "write-cache",
            requires = "light",
            conflicts_with = "no_write_cache",
            help = "After --light renders, atomically overwrite the TUI cache with this report's data so the next `tokscale tui` starts from fresh data. Persists across invocations via settings.json `light.writeCache`."
        )]
        write_cache: bool,
        #[arg(
            long = "no-write-cache",
            requires = "light",
            conflicts_with = "write_cache",
            help = "Skip cache write even if settings.json `light.writeCache` is true. Only valid with --light."
        )]
        no_write_cache: bool,
        #[arg(
            long = "hide-zero",
            help = "Hide entries whose token counts, cost, and duration are all zero. Report totals still include them. Implies the static report view instead of the interactive TUI."
        )]
        hide_zero: bool,
        #[arg(long, help = "Disable spinner")]
        no_spinner: bool,
    },
    #[command(about = "Show monthly usage report")]
    Monthly {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        light: bool,
        #[command(flatten)]
        clients: ClientFlags,
        #[command(flatten)]
        date: DateRangeFlags,
        #[arg(long, help = "Show processing time")]
        benchmark: bool,
        #[arg(
            long = "hide-zero",
            help = "Hide entries whose token counts and cost are all zero. Report totals still include them. Implies the static report view instead of the interactive TUI."
        )]
        hide_zero: bool,
        #[arg(long, help = "Disable spinner")]
        no_spinner: bool,
    },
    #[command(about = "Show hourly usage report")]
    Hourly {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        light: bool,
        #[command(flatten)]
        clients: ClientFlags,
        #[command(flatten)]
        date: DateRangeFlags,
        #[arg(long, help = "Show processing time")]
        benchmark: bool,
        #[arg(
            long = "hide-zero",
            help = "Hide entries whose token counts and cost are all zero. Report totals still include them. Implies the static report view instead of the interactive TUI."
        )]
        hide_zero: bool,
        #[arg(long, help = "Disable spinner")]
        no_spinner: bool,
    },
    #[command(about = "Show pricing for a model")]
    Pricing {
        #[arg(
            help = "Model ID, `refresh` (download catalogs), `list-overrides`, `validate-overrides`, or `explain` (local per-message pricing report)"
        )]
        model_id: String,
        #[arg(long, help = "Output as JSON")]
        json: bool,
        #[arg(
            long,
            help = "Force specific pricing source (custom, litellm, openrouter, or models.dev)"
        )]
        provider: Option<String>,
        #[arg(
            long,
            conflicts_with = "provider",
            help = "Pricing source (custom, litellm, openrouter, models.dev)"
        )]
        source: Option<String>,
        #[arg(
            long,
            help = "Exact log-declared billing channel; trim and ASCII case-insensitive"
        )]
        billing_provider: Option<String>,
        #[arg(
            long,
            help = "Fail validate-overrides on configuration errors (validation is always offline)"
        )]
        strict: bool,
        #[arg(long, help = "Disable spinner")]
        no_spinner: bool,
    },
    #[command(about = "Show local scan locations and session counts")]
    Clients {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Login to Tokscale (opens browser for GitHub auth)")]
    Login {
        #[arg(
            long,
            help = "Save an existing Tokscale API token without browser auth"
        )]
        token: Option<String>,
    },
    #[command(about = "Logout from Tokscale")]
    Logout,
    #[command(about = "Show current logged in user")]
    Whoami,
    #[command(about = "Display saved API token as QR code")]
    Qr {
        #[arg(long, help = "Skip the on-screen warning + confirmation prompt")]
        yes: bool,
    },
    #[command(about = "Export contribution graph data as JSON")]
    Graph {
        #[arg(long, help = "Write to file instead of stdout")]
        output: Option<String>,
        #[command(flatten)]
        clients: ClientFlags,
        #[command(flatten)]
        date: DateRangeFlags,
        #[arg(long, help = "Show processing time")]
        benchmark: bool,
        #[arg(long, help = "Disable spinner")]
        no_spinner: bool,
    },
    #[command(about = "Share the graph report with a paired device on a private network")]
    #[command(args_conflicts_with_subcommands = true)]
    Serve {
        #[command(subcommand)]
        command: Option<commands::serve_background::ServeCommand>,
        #[command(flatten)]
        args: commands::serve::ServeArgs,
    },
    #[command(
        about = "Import historical usage from an aggregate export (clawdboard, ccusage) into tokscale JSON"
    )]
    Import {
        #[arg(help = "Path to the export file to import")]
        file: String,
        #[arg(
            long,
            default_value = "clawdboard",
            help = "Export format: 'clawdboard' or 'ccusage' (ccusage daily --json output)"
        )]
        format: String,
        #[arg(
            long,
            help = "Write normalized tokscale JSON to this file instead of stdout"
        )]
        output: Option<String>,
        #[arg(long, help = "Parse and summarize only; do not emit normalized JSON")]
        dry_run: bool,
        #[arg(
            long,
            help = "Upload the imported history to the leaderboard, labelled as backfill (requires login)"
        )]
        submit: bool,
        #[arg(
            long,
            requires = "submit",
            help = "Label naming where the imported data came from (default: the --format value)"
        )]
        importer: Option<String>,
    },
    #[command(about = "Launch interactive TUI with optional filters")]
    Tui {
        #[command(flatten)]
        clients: ClientFlags,
        #[command(flatten)]
        date: DateRangeFlags,
    },
    #[command(
        about = "Submit usage data to the Tokscale social platform",
        after_help = "Devin Cloud and Factory Cloud require explicit --client selection. For personal Devin Cloud usage, first run `tokscale devin-cloud login --user <email>`."
    )]
    Submit {
        #[command(flatten)]
        clients: ClientFlags,
        #[command(flatten)]
        date: DateRangeFlags,
        #[arg(
            long,
            help = "Show what would be submitted without actually submitting"
        )]
        dry_run: bool,
        #[arg(
            long,
            alias = "cursor-timeout",
            value_name = "SECONDS",
            value_parser = clap::value_parser!(u64).range(1..=cursor::CURSOR_MAX_SYNC_TIMEOUT_SECS),
            help = "Cursor sync timeout in seconds, 1-86400 (overrides cursor.syncTimeoutSeconds in settings.json)"
        )]
        timeout: Option<u64>,
    },
    #[command(about = "Manage periodic usage submission")]
    Autosubmit {
        #[command(subcommand)]
        subcommand: commands::autosubmit::AutosubmitSubcommand,
    },
    #[command(about = "Capture subprocess output for token usage tracking")]
    Headless {
        #[arg(help = "Source CLI ('codex' or 'mcode')")]
        source: String,
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            help = "Arguments passed to the source CLI; put -- before a leading flag both Tokscale and the source accept"
        )]
        args: Vec<String>,
        #[arg(long, help = "Override output format (json or jsonl)")]
        format: Option<String>,
        #[arg(long, help = "Write captured output to file")]
        output: Option<String>,
        #[arg(long, help = "Do not auto-add JSON output flags")]
        no_auto_flags: bool,
    },
    #[command(about = "Generate year-in-review wrapped image")]
    Wrapped {
        #[arg(long, help = "Output file path (default: tokscale-{year}-wrapped.png)")]
        output: Option<String>,
        #[arg(long, help = "Year to generate (default: current year)")]
        year: Option<String>,
        #[command(flatten)]
        client_flags: ClientFlags,
        #[arg(
            long,
            help = "Display total tokens in abbreviated format (e.g., 7.14B)"
        )]
        short: bool,
        #[arg(long, help = "Show Top OpenCode Agents (default)")]
        agents: bool,
        #[arg(
            long = "clients",
            help = "Show Top Clients instead of Top OpenCode Agents"
        )]
        show_clients: bool,
        #[arg(long, help = "Disable loading spinner (for scripting)")]
        no_spinner: bool,
    },
    #[command(about = "Show subscription usage and quota for AI providers")]
    Usage {
        #[arg(long, help = "Output as JSON")]
        json: bool,
        #[arg(long, help = "Light terminal output (no TUI)")]
        light: bool,
    },
    #[command(about = "Codex account integration commands")]
    Codex {
        #[command(subcommand)]
        subcommand: CodexSubcommand,
    },
    #[command(about = "Amp thread sync commands (exports threads via the amp CLI)")]
    Amp {
        #[command(subcommand)]
        subcommand: AmpSubcommand,
    },
    #[command(about = "Cursor API cache integration commands")]
    Cursor {
        #[command(subcommand)]
        subcommand: CursorSubcommand,
    },
    #[command(about = "Antigravity integration commands")]
    Antigravity {
        #[command(subcommand)]
        subcommand: AntigravitySubcommand,
    },
    #[command(about = "Trae IDE integration commands")]
    Trae {
        #[command(subcommand)]
        subcommand: TraeSubcommand,
    },
    #[command(about = "Warp/Oz aggregate usage integration commands")]
    Warp {
        #[command(subcommand)]
        subcommand: WarpSubcommand,
    },
    #[command(about = "Capy (capy.ai) usage integration commands")]
    Capy {
        #[command(subcommand)]
        subcommand: CapySubcommand,
    },
    #[command(about = "Devin Cloud usage integration commands")]
    DevinCloud {
        #[command(subcommand)]
        subcommand: DevinCloudSubcommand,
    },
    #[command(about = "Factory Cloud usage integration commands")]
    FactoryCloud {
        #[command(subcommand)]
        subcommand: FactoryCloudSubcommand,
    },
    #[command(about = "Hindsight memory backend integration commands")]
    Hindsight {
        #[command(subcommand)]
        subcommand: HindsightSubcommand,
    },
    #[command(about = "Delete all submitted usage data from the server")]
    DeleteSubmittedData,
    #[command(
        about = "Show session time metrics (usage time, longest continuous, max concurrent)"
    )]
    TimeMetrics {
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        clients: ClientFlags,
        #[command(flatten)]
        date: DateRangeFlags,
        #[arg(long, help = "Disable spinner")]
        no_spinner: bool,
    },
    #[command(about = "List sessions with project, models, tokens, cost and activity window")]
    Sessions {
        #[arg(long, help = "Output as JSON")]
        json: bool,
        #[command(flatten)]
        clients: ClientFlags,
        #[command(flatten)]
        date: DateRangeFlags,
        #[arg(
            long,
            help = "Accepted for compatibility; this command never shows a spinner"
        )]
        no_spinner: bool,
    },
    #[command(about = "Warm TUI cache in background (internal)", hide = true)]
    WarmTuiCache,
    #[command(about = "Read and write persistent tokscale settings")]
    Config {
        #[command(subcommand)]
        subcommand: ConfigSubcommand,
    },
    #[command(about = "Task-attributed usage report")]
    Report {
        #[arg(long, help = "Output as JSON")]
        json: bool,
        #[arg(long, help = "Filter by workspace path")]
        workspace: Option<String>,
        #[arg(long, help = "Filter by client (opencode, claude, codex, etc.)")]
        client: Option<String>,
        #[command(flatten)]
        date: DateRangeFlags,
        #[arg(long, help = "Skip LLM summarization (show raw data only)")]
        no_summarize: bool,
        #[arg(
            long,
            default_value = "apple-fm",
            help = "Summarizer backend: apple-fm, claude, codex, gemini, kiro, minimax"
        )]
        summarizer: String,
        #[arg(long, help = "Reset all summaries and re-summarize from scratch")]
        rebuild: bool,
        #[arg(long, help = "Show all sessions without truncation")]
        full: bool,
    },
}

#[derive(Subcommand)]
enum ConfigSubcommand {
    #[command(about = "Show all settings tokscale config can change")]
    List,
    #[command(about = "Print one setting's value")]
    Get {
        #[arg(help = "Setting name (timezone)")]
        key: String,
    },
    #[command(
        about = "Change one setting",
        long_about = "Change one setting.\n\n\
                      timezone: the IANA zone this device buckets usage days into, e.g. \
                      Asia/Seoul. Pinned automatically on first run. A valid established pin \
                      cannot be changed; pass `auto` only to set up or recover an invalid pin."
    )]
    Set {
        #[arg(help = "Setting name (timezone)")]
        key: String,
        #[arg(help = "New value; `auto` re-detects for timezone")]
        value: String,
    },
    #[command(
        about = "Clear one setting",
        long_about = "Clear one setting.\n\n\
                      A valid established timezone cannot be cleared. Clearing an unset or \
                      invalid value leaves the next scan to auto-pin this machine's timezone."
    )]
    Unset {
        #[arg(help = "Setting name (timezone)")]
        key: String,
    },
}

#[derive(Subcommand)]
enum AmpSubcommand {
    #[command(about = "Export Amp threads into the local cache via the amp CLI")]
    Sync {
        #[arg(long, help = "Output as JSON")]
        json: bool,
        #[arg(long, help = "Total sync timeout in seconds (default: 60)")]
        timeout: Option<u64>,
    },
}

#[derive(Subcommand)]
enum CursorSubcommand {
    #[command(about = "Login to Cursor (auto-detect desktop session, or paste browser token)")]
    Login {
        #[arg(long, help = "Label for this Cursor account (e.g., work, personal)")]
        name: Option<String>,
    },
    #[command(about = "Logout from a Cursor account")]
    Logout {
        #[arg(long, help = "Account label or id")]
        name: Option<String>,
        #[arg(long, help = "Logout from all Cursor accounts")]
        all: bool,
        #[arg(long, help = "Also delete cached Cursor usage")]
        purge_cache: bool,
    },
    #[command(about = "Check Cursor authentication status")]
    Status {
        #[arg(long, help = "Account label or id")]
        name: Option<String>,
    },
    #[command(about = "List saved Cursor accounts")]
    Accounts {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Sync Cursor API usage into cursor-cache/usage*.json")]
    Sync {
        #[arg(long, help = "Output as JSON")]
        json: bool,
        #[arg(
            long,
            value_name = "SECONDS",
            value_parser = clap::value_parser!(u64).range(1..=cursor::CURSOR_MAX_SYNC_TIMEOUT_SECS),
            help = "Overall sync timeout in seconds, 1-86400 (overrides cursor.syncTimeoutSeconds in settings.json and the default dynamic budget)"
        )]
        timeout: Option<u64>,
        #[arg(
            long = "billing-since",
            value_name = "YYYY-MM-DD",
            help = "Start or backfill Cursor Billing V2 from this UTC date; coverage is tracked separately from the incremental watermark"
        )]
        billing_since: Option<String>,
    },
    #[command(about = "Switch active Cursor account")]
    Switch {
        #[arg(help = "Account label or id")]
        name: String,
    },
}

#[derive(Subcommand)]
enum CodexSubcommand {
    #[command(about = "Import the current Codex OAuth credentials as a saved account")]
    Import {
        #[arg(long, help = "Label for this Codex account (e.g., work, personal)")]
        name: Option<String>,
    },
    #[command(about = "List saved Codex accounts")]
    Accounts {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Switch active Codex account and write Codex auth.json")]
    Switch {
        #[arg(help = "Account label or id")]
        name: String,
    },
    #[command(about = "Remove a saved Codex account")]
    Remove {
        #[arg(help = "Account label or id")]
        name: String,
    },
    #[command(about = "Check Codex subscription usage for an account")]
    Status {
        #[arg(long, help = "Account label or id")]
        name: Option<String>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Show an opt-in Codex account-activity snapshot")]
    Activity {
        #[arg(
            long,
            value_name = "UUID",
            help = "Look up token usage for one Codex thread in the active workspace"
        )]
        thread: Option<uuid::Uuid>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

#[derive(Subcommand)]
enum AntigravitySubcommand {
    #[command(about = "Sync usage from running Antigravity language servers")]
    Sync,
    #[command(about = "Show Antigravity sync status")]
    Status {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Delete cached Antigravity usage artifacts")]
    PurgeCache,
}

#[derive(Subcommand)]
enum TraeSubcommand {
    #[command(about = "Authenticate Trae — auto-detect from desktop client or paste JWT")]
    Login {
        #[arg(long, help = "Paste access token directly (for manual fallback)")]
        manual: bool,
        #[arg(long, help = "Target Trae variant (solo, ide)")]
        variant: Option<String>,
    },
    #[command(about = "Remove cached Trae credentials")]
    Logout {
        #[arg(long, help = "Target Trae variant (solo, ide)")]
        variant: Option<String>,
    },
    #[command(about = "Show Trae authentication status")]
    Status {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Sync Trae usage data into local cache")]
    Sync {
        #[arg(long, help = "Number of days to sync (default: 30)")]
        since: Option<i64>,
        #[arg(long, help = "Include auxiliary usage types (not just main chat)")]
        include_aux: bool,
    },
}

#[derive(Subcommand)]
enum WarpSubcommand {
    #[command(about = "Save Warp GraphQL authentication for aggregate usage sync")]
    Login {
        #[arg(long, help = "Warp bearer token or cookie header value")]
        token: Option<String>,
        #[arg(
            long,
            help = "Treat token as a Cookie header instead of a bearer token"
        )]
        cookie: bool,
    },
    #[command(about = "Remove cached Warp credentials")]
    Logout {
        #[arg(long, help = "Also delete cached Warp aggregate usage")]
        purge_cache: bool,
    },
    #[command(about = "Show Warp aggregate sync status")]
    Status {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Sync Warp aggregate usage into local cache")]
    Sync {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

#[derive(Subcommand)]
enum CapySubcommand {
    #[command(about = "Save a Capy API key for usage sync (Settings → API in Capy)")]
    Login {
        #[arg(long, help = "Capy API key (defaults to CAPY_API_KEY, else prompts)")]
        key: Option<String>,
        #[arg(
            long = "user",
            help = "Only count this member's usage (Capy user id or email); repeatable"
        )]
        users: Vec<String>,
    },
    #[command(about = "Remove the saved Capy API key")]
    Logout {
        #[arg(long, help = "Also delete cached Capy usage")]
        purge_cache: bool,
    },
    #[command(about = "Show Capy sync status")]
    Status {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Sync Capy model usage into the local cache")]
    Sync {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DevinCloudSubcommand {
    #[command(about = "Save a Devin service-user API key from DEVIN_API_KEY or a hidden prompt")]
    Login {
        #[arg(
            long = "user",
            help = "Only count this member's usage (Devin user id or email); repeatable"
        )]
        users: Vec<String>,
    },
    #[command(about = "Remove the saved Devin Cloud API key")]
    Logout {
        #[arg(long, help = "Also delete cached Devin Cloud usage")]
        purge_cache: bool,
    },
    #[command(about = "Show Devin Cloud sync status")]
    Status {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Sync Devin Cloud usage into the local cache")]
    Sync {
        #[arg(long, help = "Output as JSON")]
        json: bool,
        #[arg(
            long,
            help = "Refetch the full available history instead of the rolling refresh window"
        )]
        full: bool,
    },
}

#[derive(Subcommand)]
enum FactoryCloudSubcommand {
    #[command(about = "Save a Factory API key for BYOK Analytics usage sync")]
    Login {},
    #[command(about = "Remove the saved Factory Cloud API key")]
    Logout {
        #[arg(long, help = "Also delete cached Factory Cloud usage")]
        purge_cache: bool,
    },
    #[command(about = "Show Factory Cloud sync status")]
    Status {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Sync Factory Cloud usage into the local cache")]
    Sync {
        #[arg(long, help = "Output as JSON")]
        json: bool,
        #[arg(
            long,
            help = "Refetch the full available history instead of the rolling refresh window"
        )]
        full: bool,
    },
}

#[derive(Subcommand)]
enum HindsightSubcommand {
    #[command(about = "Sync Hindsight LLM request logs into local ledger cache")]
    Sync {
        #[arg(
            long,
            default_value = "http://127.0.0.1:8888",
            help = "Hindsight API base URL"
        )]
        api: String,
        #[arg(long, default_value = "default", help = "Tenant identifier")]
        tenant: String,
        #[arg(
            long,
            help = "Bearer authentication token (or set HINDSIGHT_API_API_TOKEN)"
        )]
        token: Option<String>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

// A deny-by-default command boundary prevents auth, submission and helper
// processes from becoming accidental network side effects of --offline.
fn validate_offline_command(command: Option<&Commands>) -> Result<()> {
    match command {
        None | Some(Commands::Models { .. } | Commands::Monthly { .. }
            | Commands::Hourly { .. } | Commands::Clients { .. } | Commands::Graph { .. }
            | Commands::Serve { command: None, .. }
            | Commands::Tui { .. } | Commands::TimeMetrics { .. } | Commands::Sessions { .. }
            | Commands::WarmTuiCache
            | Commands::Wrapped { .. } | Commands::Config { .. }) => Ok(()),
        Some(Commands::Pricing { model_id, .. }) if !model_id.eq_ignore_ascii_case("refresh") => Ok(()),
        Some(Commands::Import { submit: false, .. }) => Ok(()),
        Some(Commands::Report { no_summarize: true, .. }) => Ok(()),
        Some(Commands::Report { .. }) => anyhow::bail!("--offline report requires --no-summarize; summarizers may launch network-capable helpers"),
        _ => anyhow::bail!("This command requires online mode; omit --offline. Offline mode supports local reports, TUI, cached pricing and local imports"),
    }
}

impl Cli {
    fn validate_filter_placement(&self) -> Result<()> {
        // Only the bare command reads the root filters. Subcommands parse their own.
        if self.command.is_none() {
            return Ok(());
        }

        let misplaced: Vec<_> = [
            (!self.clients.clients.is_empty(), "-c/--client"),
            (self.date.today, "--today"),
            (self.date.yesterday, "--yesterday"),
            (self.date.week, "--week"),
            (self.date.month, "--month"),
            (self.date.since.is_some(), "--since"),
            (self.date.until.is_some(), "--until"),
            (self.date.year.is_some(), "--year"),
        ]
        .into_iter()
        .filter_map(|(set, flag)| set.then_some(flag))
        .collect();
        anyhow::ensure!(
            misplaced.is_empty(),
            "Move {} after the subcommand or remove unsupported filters. Filters before a subcommand would be ignored.",
            misplaced.join(", ")
        );
        Ok(())
    }
}

fn main() -> Result<()> {
    use std::io::IsTerminal;

    let cli = Cli::parse();
    cli.validate_filter_placement()?;
    if cli.debug {
        tokscale_core::enable_codex_usage_debug();
    }
    if cli.offline {
        validate_offline_command(cli.command.as_ref())?;
        tokscale_core::network::go_offline();
    }
    // Install user-configured model aliases once, before any report/graph/TUI
    // path runs, so model-name variants fold consistently across every command.
    // Honors the global `--home` override exactly like scanner settings; an
    // empty or absent config is a strict no-op.
    // Record this device's bucketing timezone before anything reads scanner
    // settings. Day keys used to be re-derived from `chrono::Local` on every
    // scan, so the same history re-split across days whenever the machine's
    // zone changed; the server's monotonic per-day guard then kept the stale
    // value on one day and the new one on its neighbour, inflating the total
    // for good. Pinning on first run is what stops that from recurring — see
    // `pin_bucket_timezone_if_unset` for what it deliberately does not do.
    // Config mutations must see the saved value exactly as the user left it:
    // an invalid value is recoverable only if startup does not overwrite it
    // before `config set`/`unset` gets a chance to act.
    let config_mutates_timezone = matches!(
        &cli.command,
        Some(Commands::Config {
            subcommand: ConfigSubcommand::Set { .. } | ConfigSubcommand::Unset { .. }
        })
    );
    if !config_mutates_timezone {
        tui::settings::pin_bucket_timezone_if_unset(&cli.home);
    }
    tokscale_core::model_alias::set_global(&tui::settings::load_model_aliases_for_home(&cli.home));
    let opencode_model_names = tokscale_core::opencode_model_name::load_for_home(
        cli.home.as_deref().map(std::path::Path::new),
    );
    tokscale_core::opencode_model_name::set_global(opencode_model_names);
    let can_use_tui = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();

    if cli.test_data {
        return tui::test_data_loading();
    }

    match cli.command {
        Some(Commands::Models {
            json,
            light,
            clients,
            date,
            benchmark,
            group_by,
            merge_worktrees,
            write_cache,
            no_write_cache,
            hide_zero,
            no_spinner,
        }) => {
            use tokscale_core::GroupBy;

            let group_by: GroupBy = group_by.parse().unwrap_or_else(|e| {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            });
            let clients = build_client_filter(clients, &cli.home);
            if json || light || hide_zero || !can_use_tui {
                run_models_report(
                    json,
                    cli.home.clone(),
                    clients,
                    &date,
                    benchmark,
                    no_spinner || !can_use_tui,
                    group_by,
                    worktree_rollup_from_flag(merge_worktrees),
                    write_cache,
                    no_write_cache,
                    hide_zero,
                )
            } else {
                let (since, until) = build_date_filter(&date, &cli.home);
                let year = normalize_year_filter(&date);
                ensure_home_supported_for_tui(&cli.home)?;
                auto_sync_cursor_before_tui(&cli.home, &clients)?;
                tui::run(
                    cli.theme.as_deref().unwrap_or(""),
                    cli.refresh,
                    cli.debug,
                    clients,
                    since,
                    until,
                    year,
                    Some(Tab::Models),
                    // Carry the flag in as the initial rollup rather than dropping
                    // it; `w` toggles from there.
                    worktree_rollup_from_flag(merge_worktrees),
                )
            }
        }
        Some(Commands::Monthly {
            json,
            light,
            clients,
            date,
            benchmark,
            hide_zero,
            no_spinner,
        }) => {
            let clients = build_client_filter(clients, &cli.home);
            if json || light || hide_zero || !can_use_tui {
                run_monthly_report(
                    json,
                    cli.home.clone(),
                    clients,
                    &date,
                    benchmark,
                    no_spinner || !can_use_tui,
                    hide_zero,
                )
            } else {
                let (since, until) = build_date_filter(&date, &cli.home);
                let year = normalize_year_filter(&date);
                ensure_home_supported_for_tui(&cli.home)?;
                auto_sync_cursor_before_tui(&cli.home, &clients)?;
                tui::run(
                    cli.theme.as_deref().unwrap_or(""),
                    cli.refresh,
                    cli.debug,
                    clients,
                    since,
                    until,
                    year,
                    Some(Tab::Monthly),
                    tokscale_core::WorktreeRollup::default(),
                )
            }
        }
        Some(Commands::Hourly {
            json,
            light,
            clients,
            date,
            benchmark,
            hide_zero,
            no_spinner,
        }) => {
            let clients = build_client_filter(clients, &cli.home);
            if json || light || hide_zero || !can_use_tui {
                run_hourly_report(
                    json,
                    cli.home.clone(),
                    clients,
                    &date,
                    benchmark,
                    no_spinner || !can_use_tui,
                    hide_zero,
                )
            } else {
                let (since, until) = build_date_filter(&date, &cli.home);
                let year = normalize_year_filter(&date);
                ensure_home_supported_for_tui(&cli.home)?;
                auto_sync_cursor_before_tui(&cli.home, &clients)?;
                tui::run(
                    cli.theme.as_deref().unwrap_or(""),
                    cli.refresh,
                    cli.debug,
                    clients,
                    since,
                    until,
                    year,
                    Some(Tab::Hourly),
                    tokscale_core::WorktreeRollup::default(),
                )
            }
        }
        Some(Commands::Pricing {
            model_id,
            json,
            provider,
            source,
            billing_provider,
            strict,
            no_spinner,
        }) => {
            reject_unsupported_home_override(&cli.home, "pricing")?;
            run_pricing_lookup(
                &model_id,
                json,
                source.as_deref().or(provider.as_deref()),
                billing_provider.as_deref(),
                strict,
                no_spinner,
            )
        }
        Some(Commands::Clients { json }) => run_clients_command(json, cli.home.clone()),
        Some(Commands::Login { token }) => {
            reject_unsupported_home_override(&cli.home, "login")?;
            run_login_command(token)
        }
        Some(Commands::Logout) => {
            reject_unsupported_home_override(&cli.home, "logout")?;
            run_logout_command()
        }
        Some(Commands::Whoami) => {
            reject_unsupported_home_override(&cli.home, "whoami")?;
            run_whoami_command()
        }
        Some(Commands::Qr { yes }) => {
            reject_unsupported_home_override(&cli.home, "qr")?;
            run_qr_command(yes)
        }
        Some(Commands::Graph {
            output,
            clients,
            date,
            benchmark,
            no_spinner,
        }) => {
            let clients = build_client_filter(clients, &cli.home);
            run_graph_command(
                output,
                cli.home.clone(),
                clients,
                &date,
                benchmark,
                no_spinner,
            )
        }
        Some(Commands::Serve { command, args }) => run_serve_command(command, args, cli.home),
        Some(Commands::Import {
            file,
            format,
            output,
            dry_run,
            submit,
            importer,
        }) => {
            reject_unsupported_home_override(&cli.home, "import")?;
            run_import_command(file, format, output, dry_run, submit, importer, cli.debug)
        }
        Some(Commands::Tui { clients, date }) => {
            // Argument validation first: an unsupported `--home` is actionable
            // regardless of where the command runs.
            ensure_home_supported_for_tui(&cli.home)?;
            // The TUI owns the raw-mode terminal and the alternate screen, so a
            // pipe or a redirect cannot host it. Report that as a usage error
            // instead of letting `enable_raw_mode` surface a bare OS errno.
            // Checked before the cursor auto-sync so a piped run does no work.
            if !can_use_tui {
                anyhow::bail!(
                    "The TUI needs an interactive terminal on stdin and stdout. \
                     Run it from a terminal, or use --light or --json for scripted output."
                );
            }
            let (since, until) = build_date_filter(&date, &cli.home);
            let year = normalize_year_filter(&date);
            let clients = build_client_filter(clients, &cli.home);
            auto_sync_cursor_before_tui(&cli.home, &clients)?;
            tui::run(
                cli.theme.as_deref().unwrap_or(""),
                cli.refresh,
                cli.debug,
                clients,
                since,
                until,
                year,
                None,
                tokscale_core::WorktreeRollup::default(),
            )
        }
        Some(Commands::Submit {
            clients,
            date,
            dry_run,
            timeout,
        }) => {
            reject_unsupported_home_override(&cli.home, "submit")?;
            let (since, until) = build_date_filter(&date, &cli.home);
            let year = normalize_year_filter(&date);
            let clients = build_submit_client_filter(clients);
            let cursor_timeout = timeout.map(std::time::Duration::from_secs);
            run_submit_command(
                clients,
                since,
                until,
                year,
                cursor_timeout,
                SubmitRunOptions {
                    dry_run,
                    mode: SubmitMode::Interactive,
                    debug: cli.debug,
                },
            )
        }
        Some(Commands::Autosubmit { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "autosubmit")?;
            run_autosubmit_command(subcommand, cli.debug)
        }
        Some(Commands::Headless {
            source,
            args,
            format,
            output,
            no_auto_flags,
        }) => {
            reject_unsupported_home_override(&cli.home, "headless")?;
            run_headless_command(&source, args, format, output, no_auto_flags)
        }
        Some(Commands::Wrapped {
            output,
            year,
            client_flags,
            short,
            agents,
            show_clients,
            no_spinner: _,
        }) => {
            reject_unsupported_home_override(&cli.home, "wrapped")?;
            let client_filter = build_client_filter(client_flags, &cli.home);
            run_wrapped_command(output, year, client_filter, short, agents, show_clients)
        }
        Some(Commands::Amp { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "amp")?;
            match subcommand {
                AmpSubcommand::Sync { json, timeout } => amp::run_amp_sync(json, timeout),
            }
        }
        Some(Commands::Cursor { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "cursor")?;
            run_cursor_command(subcommand)
        }
        Some(Commands::Antigravity { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "antigravity")?;
            run_antigravity_command(subcommand)
        }
        Some(Commands::Usage { json, light }) => {
            reject_unsupported_home_override(&cli.home, "usage")?;
            commands::usage::run(json, light, cli.debug)
        }
        Some(Commands::Codex { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "codex")?;
            run_codex_command(subcommand)
        }
        Some(Commands::Trae { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "trae")?;
            run_trae_command(subcommand)
        }
        Some(Commands::Warp { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "warp")?;
            run_warp_command(subcommand)
        }
        Some(Commands::Capy { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "capy")?;
            run_capy_command(subcommand)
        }
        Some(Commands::DevinCloud { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "devin-cloud")?;
            run_devin_cloud_command(subcommand)
        }
        Some(Commands::FactoryCloud { subcommand }) => {
            reject_unsupported_home_override(&cli.home, "factory-cloud")?;
            run_factory_cloud_command(subcommand)
        }
        Some(Commands::Hindsight { subcommand }) => {
            run_hindsight_command(subcommand, cli.home.as_deref())
        }
        Some(Commands::DeleteSubmittedData) => {
            reject_unsupported_home_override(&cli.home, "delete-submitted-data")?;
            run_delete_data_command()
        }
        Some(Commands::TimeMetrics {
            json,
            clients,
            date,
            no_spinner,
        }) => {
            let clients = build_client_filter(clients, &cli.home);
            run_time_metrics_report(json, cli.home.clone(), clients, &date, no_spinner)
        }
        Some(Commands::Sessions {
            json,
            clients,
            date,
            no_spinner: _,
        }) => {
            // DataLoader resolves the scan root from this machine's home, so a
            // --home override would silently report the wrong profile.
            reject_unsupported_home_override(&cli.home, "sessions")?;
            let clients = build_client_filter(clients, &cli.home);
            run_sessions_report(json, clients, &date, &cli.home)
        }
        Some(Commands::WarmTuiCache) => run_warm_tui_cache(),
        Some(Commands::Config { subcommand }) => {
            // Writes to this machine's config path, which `--home` does not
            // move; honoring the flag here would read one file and write
            // another.
            reject_unsupported_home_override(&cli.home, "config")?;
            match subcommand {
                ConfigSubcommand::List => commands::config::run_list(),
                ConfigSubcommand::Get { key } => commands::config::run_get(&key),
                ConfigSubcommand::Set { key, value } => commands::config::run_set(&key, &value),
                ConfigSubcommand::Unset { key } => commands::config::run_unset(&key),
            }
        }
        Some(Commands::Report {
            json,
            workspace,
            client,
            date,
            no_summarize,
            summarizer,
            rebuild,
            full,
        }) => {
            let today = date.today;
            let week = date.week;
            let month = date.month;
            // Resolve this once for both date boundaries and scanning. `--home`
            // selects another profile's pinned day keys.
            let scanner_settings = tui::settings::load_scanner_settings_for_home(&cli.home);
            let bucket_timezone =
                tokscale_core::BucketTimezone::from_scanner_settings(&scanner_settings);
            let (since, until) = build_date_filter_for_date(&date, bucket_timezone.today());
            commands::report::run_report(commands::report::ReportOptions {
                json,
                since,
                until,
                workspace,
                client,
                no_summarize,
                summarizer,
                rebuild,
                home_dir: cli.home.clone(),
                scanner_settings,
                today,
                week,
                month,
                full,
            })
        }
        None => {
            let clients = build_client_filter(cli.clients, &cli.home);
            let group_by: tokscale_core::GroupBy = cli.group_by.parse().unwrap_or_else(|e| {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            });

            let worktree_rollup = worktree_rollup_from_flag(cli.merge_worktrees);

            if cli.json {
                run_models_report(
                    cli.json,
                    cli.home.clone(),
                    clients,
                    &cli.date,
                    cli.benchmark,
                    cli.no_spinner || cli.json,
                    group_by,
                    worktree_rollup,
                    cli.write_cache,
                    cli.no_write_cache,
                    cli.hide_zero,
                )
            } else if cli.light || cli.hide_zero || !can_use_tui {
                run_models_report(
                    false,
                    cli.home.clone(),
                    clients,
                    &cli.date,
                    cli.benchmark,
                    cli.no_spinner || !can_use_tui,
                    group_by,
                    worktree_rollup,
                    cli.write_cache,
                    cli.no_write_cache,
                    cli.hide_zero,
                )
            } else {
                let (since, until) = build_date_filter(&cli.date, &cli.home);
                let year = normalize_year_filter(&cli.date);
                ensure_home_supported_for_tui(&cli.home)?;
                auto_sync_cursor_before_tui(&cli.home, &clients)?;
                tui::run(
                    cli.theme.as_deref().unwrap_or(""),
                    cli.refresh,
                    cli.debug,
                    clients,
                    since,
                    until,
                    year,
                    None,
                    worktree_rollup,
                )
            }
        }
    }
}

/// Client identifiers exposed via `--client`.
///
/// Mirrors `tokscale_core::ClientId` plus the `Synthetic` meta-client. We
/// duplicate the variant set on the CLI side so `tokscale-core` stays free of
/// CLI-parsing dependencies and so `Synthetic` (which has no scan path of its
/// own) can be treated as a first-class filter value without changing core
/// invariants.
///
/// Variant order intentionally mirrors `ClientId::ALL` declaration order so
/// the TUI source picker, `--help`'s `[possible values: ...]` listing, and
/// any future iteration over `ClientFilter::value_variants()` agree on a
/// single chronological ordering. `Synthetic` is appended at the end since
/// it has no `ClientId` counterpart.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[value(rename_all = "lowercase")]
pub enum ClientFilter {
    Opencode,
    Claude,
    Codex,
    Cursor,
    Gemini,
    Amp,
    Droid,
    Openclaw,
    Pi,
    Kimi,
    Qwen,
    Roocode,
    Kilocode,
    Mux,
    Kilo,
    Crush,
    Hermes,
    Copilot,
    Goose,
    Codebuff,
    Antigravity,
    Zed,
    Kiro,
    #[value(name = "trae")]
    Trae,
    Warp,
    Cline,
    #[value(name = "9router")]
    NineRouter,
    Gjc,
    Grok,
    Jcode,
    Commandcode,
    Micode,
    #[value(name = "antigravity-cli")]
    AntigravityCli,
    Junie,
    Zcode,
    Opencodereview,
    Codebuddy,
    Workbuddy,
    #[value(name = "devin-cli")]
    DevinCli,
    #[value(name = "devin-desktop")]
    DevinDesktop,
    Senpi,
    #[value(alias = "auggie")]
    Augment,
    Kimchi,
    Reasonix,
    #[value(name = "prime-agent")]
    PrimeAgent,
    Freebuff,
    CherryStudio,
    Dsh,
    Mcode,
    Fx,
    Omp,
    LmStudio,
    Unsloth,
    Hindsight,
    #[value(name = "micode-desktop")]
    MicodeDesktop,
    Muse,
    #[value(name = "antigravity-extension")]
    AntigravityExtension,
    Aside,
    Vibe,
    Proma,
    Bb,
    Qoder,
    Capy,
    Raven,
    Empryo,
    #[value(name = "devin-cloud")]
    DevinCloud,
    #[value(name = "factory-cloud")]
    FactoryCloud,
    Sable,
    Synthetic,
}

impl ClientFilter {
    /// Returns the canonical lowercase identifier consumed by
    /// `tokscale_core` filter lists. Must match `ClientId::as_str` for every
    /// variant that has a corresponding `ClientId`.
    pub fn as_filter_str(&self) -> &'static str {
        match self {
            Self::Opencode => "opencode",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Gemini => "gemini",
            Self::Amp => "amp",
            Self::Droid => "droid",
            Self::Openclaw => "openclaw",
            Self::Pi => "pi",
            Self::Kimi => "kimi",
            Self::Qwen => "qwen",
            Self::Roocode => "roocode",
            Self::Kilocode => "kilocode",
            Self::Mux => "mux",
            Self::Kilo => "kilo",
            Self::Crush => "crush",
            Self::Hermes => "hermes",
            Self::Copilot => "copilot",
            Self::Goose => "goose",
            Self::Codebuff => "codebuff",
            Self::Antigravity => "antigravity",
            Self::Zed => "zed",
            Self::Kiro => "kiro",
            Self::Trae => "trae",
            Self::Warp => "warp",
            Self::Cline => "cline",
            Self::Gjc => "gjc",
            Self::NineRouter => "9router",
            Self::Grok => "grok",
            Self::Jcode => "jcode",
            Self::Commandcode => "commandcode",
            Self::Micode => "micode",
            Self::AntigravityCli => "antigravity-cli",
            Self::AntigravityExtension => "antigravity-extension",
            Self::Junie => "junie",
            Self::Zcode => "zcode",
            Self::Opencodereview => "opencodereview",
            Self::Codebuddy => "codebuddy",
            Self::Workbuddy => "workbuddy",
            Self::DevinCli => "devin-cli",
            Self::DevinDesktop => "devin-desktop",
            Self::Senpi => "senpi",
            Self::Augment => "augment",
            Self::Kimchi => "kimchi",
            Self::Reasonix => "reasonix",
            Self::PrimeAgent => "prime-agent",
            Self::Freebuff => "freebuff",
            Self::CherryStudio => "cherrystudio",
            Self::Dsh => "dsh",
            Self::Mcode => "mcode",
            Self::Fx => "fx",
            Self::Omp => "omp",
            Self::LmStudio => "lmstudio",
            Self::Unsloth => "unsloth",
            Self::Hindsight => "hindsight",
            Self::MicodeDesktop => "micode-desktop",
            Self::Muse => "muse",
            Self::Aside => "aside",
            Self::Vibe => "vibe",
            Self::Proma => "proma",
            Self::Bb => "bb",
            Self::Qoder => "qoder",
            Self::Capy => "capy",
            Self::Raven => "raven",
            Self::Empryo => "empryo",
            Self::DevinCloud => "devin-cloud",
            Self::FactoryCloud => "factory-cloud",
            Self::Sable => "sable",
            Self::Synthetic => "synthetic",
        }
    }

    /// Convert to the corresponding `ClientId`, or `None` for the
    /// `Synthetic` meta-client which has no scan path of its own.
    ///
    /// Used at boundaries where TUI state (`HashSet<ClientFilter>`) needs
    /// to feed core APIs that still consume `Vec<ClientId>`.
    pub fn to_client_id(self) -> Option<tokscale_core::ClientId> {
        use tokscale_core::ClientId;
        match self {
            Self::Opencode => Some(ClientId::OpenCode),
            Self::Claude => Some(ClientId::Claude),
            Self::Codex => Some(ClientId::Codex),
            Self::Cursor => Some(ClientId::Cursor),
            Self::Gemini => Some(ClientId::Gemini),
            Self::Amp => Some(ClientId::Amp),
            Self::Droid => Some(ClientId::Droid),
            Self::Openclaw => Some(ClientId::OpenClaw),
            Self::Pi => Some(ClientId::Pi),
            Self::Kimi => Some(ClientId::Kimi),
            Self::Qwen => Some(ClientId::Qwen),
            Self::Roocode => Some(ClientId::RooCode),
            Self::Kilocode => Some(ClientId::KiloCode),
            Self::Mux => Some(ClientId::Mux),
            Self::Kilo => Some(ClientId::Kilo),
            Self::Crush => Some(ClientId::Crush),
            Self::Hermes => Some(ClientId::Hermes),
            Self::Copilot => Some(ClientId::Copilot),
            Self::Goose => Some(ClientId::Goose),
            Self::Codebuff => Some(ClientId::Codebuff),
            Self::Antigravity => Some(ClientId::Antigravity),
            Self::Zed => Some(ClientId::Zed),
            Self::Kiro => Some(ClientId::Kiro),
            Self::Trae => Some(ClientId::Trae),
            Self::Warp => Some(ClientId::Warp),
            Self::Cline => Some(ClientId::Cline),
            Self::Gjc => Some(ClientId::Gjc),
            Self::NineRouter => Some(ClientId::Gjc),
            Self::Grok => Some(ClientId::Grok),
            Self::Jcode => Some(ClientId::Jcode),
            Self::Commandcode => Some(ClientId::CommandCode),
            Self::Micode => Some(ClientId::MiMoCode),
            Self::AntigravityCli => Some(ClientId::AntigravityCli),
            Self::AntigravityExtension => Some(ClientId::AntigravityExtension),
            Self::Junie => Some(ClientId::Junie),
            Self::Zcode => Some(ClientId::Zcode),
            Self::Opencodereview => Some(ClientId::OpenCodeReview),
            Self::Codebuddy => Some(ClientId::CodeBuddy),
            Self::Workbuddy => Some(ClientId::WorkBuddy),
            Self::DevinCli => Some(ClientId::DevinCli),
            Self::DevinDesktop => Some(ClientId::DevinDesktop),
            Self::Senpi => Some(ClientId::Senpi),
            Self::Augment => Some(ClientId::Augment),
            Self::Kimchi => Some(ClientId::Kimchi),
            Self::Reasonix => Some(ClientId::Reasonix),
            Self::PrimeAgent => Some(ClientId::PrimeAgent),
            Self::Freebuff => Some(ClientId::Freebuff),
            Self::CherryStudio => Some(ClientId::CherryStudio),
            Self::Dsh => Some(ClientId::Dsh),
            Self::Mcode => Some(ClientId::Mcode),
            Self::Fx => Some(ClientId::Fx),
            Self::Omp => Some(ClientId::Omp),
            Self::LmStudio => Some(ClientId::LmStudio),
            Self::Unsloth => Some(ClientId::Unsloth),
            Self::Hindsight => Some(ClientId::Hindsight),
            Self::MicodeDesktop => Some(ClientId::MiMoDesktop),
            Self::Muse => Some(ClientId::Muse),
            Self::Aside => Some(ClientId::Aside),
            Self::Vibe => Some(ClientId::Vibe),
            Self::Proma => Some(ClientId::Proma),
            Self::Bb => Some(ClientId::Bb),
            Self::Qoder => Some(ClientId::Qoder),
            Self::Capy => Some(ClientId::Capy),
            Self::Raven => Some(ClientId::Raven),
            Self::Empryo => Some(ClientId::Empryo),
            Self::DevinCloud => Some(ClientId::DevinCloud),
            Self::FactoryCloud => Some(ClientId::FactoryCloud),
            Self::Sable => Some(ClientId::Sable),
            Self::Synthetic => None,
        }
    }

    /// Lift a `ClientId` back into a `ClientFilter`. Total inverse of
    /// `to_client_id` for non-`Synthetic` variants.
    pub fn from_client_id(client: tokscale_core::ClientId) -> Self {
        use tokscale_core::ClientId;
        match client {
            ClientId::OpenCode => Self::Opencode,
            ClientId::Claude => Self::Claude,
            ClientId::Codex => Self::Codex,
            ClientId::Cursor => Self::Cursor,
            ClientId::Gemini => Self::Gemini,
            ClientId::Amp => Self::Amp,
            ClientId::Droid => Self::Droid,
            ClientId::OpenClaw => Self::Openclaw,
            ClientId::Pi => Self::Pi,
            ClientId::Kimi => Self::Kimi,
            ClientId::Qwen => Self::Qwen,
            ClientId::RooCode => Self::Roocode,
            ClientId::KiloCode => Self::Kilocode,
            ClientId::Mux => Self::Mux,
            ClientId::Kilo => Self::Kilo,
            ClientId::Crush => Self::Crush,
            ClientId::Hermes => Self::Hermes,
            ClientId::Copilot => Self::Copilot,
            ClientId::Goose => Self::Goose,
            ClientId::Codebuff => Self::Codebuff,
            ClientId::Antigravity => Self::Antigravity,
            ClientId::Zed => Self::Zed,
            ClientId::Kiro => Self::Kiro,
            ClientId::Trae => Self::Trae,
            ClientId::Warp => Self::Warp,
            ClientId::Cline => Self::Cline,
            ClientId::Gjc => Self::Gjc,
            ClientId::Grok => Self::Grok,
            ClientId::Jcode => Self::Jcode,
            ClientId::CommandCode => Self::Commandcode,
            ClientId::MiMoCode => Self::Micode,
            ClientId::AntigravityCli => Self::AntigravityCli,
            ClientId::AntigravityExtension => Self::AntigravityExtension,
            ClientId::Junie => Self::Junie,
            ClientId::Zcode => Self::Zcode,
            ClientId::OpenCodeReview => Self::Opencodereview,
            ClientId::CodeBuddy => Self::Codebuddy,
            ClientId::WorkBuddy => Self::Workbuddy,
            ClientId::DevinCli => Self::DevinCli,
            ClientId::DevinDesktop => Self::DevinDesktop,
            ClientId::Senpi => Self::Senpi,
            ClientId::Augment => Self::Augment,
            ClientId::Kimchi => Self::Kimchi,
            ClientId::Reasonix => Self::Reasonix,
            ClientId::PrimeAgent => Self::PrimeAgent,
            ClientId::Freebuff => Self::Freebuff,
            ClientId::CherryStudio => Self::CherryStudio,
            ClientId::Dsh => Self::Dsh,
            ClientId::Mcode => Self::Mcode,
            ClientId::Fx => Self::Fx,
            ClientId::Omp => Self::Omp,
            ClientId::LmStudio => Self::LmStudio,
            ClientId::Unsloth => Self::Unsloth,
            ClientId::Hindsight => Self::Hindsight,
            ClientId::MiMoDesktop => Self::MicodeDesktop,
            ClientId::Muse => Self::Muse,
            ClientId::Aside => Self::Aside,
            ClientId::Vibe => Self::Vibe,
            ClientId::Proma => Self::Proma,
            ClientId::Bb => Self::Bb,
            ClientId::Qoder => Self::Qoder,
            ClientId::Capy => Self::Capy,
            ClientId::Raven => Self::Raven,
            ClientId::Empryo => Self::Empryo,
            ClientId::DevinCloud => Self::DevinCloud,
            ClientId::FactoryCloud => Self::FactoryCloud,
            ClientId::Sable => Self::Sable,
        }
    }

    /// Parse a canonical lowercase identifier (the same form
    /// `as_filter_str` returns) into a `ClientFilter`. Returns `None` for
    /// any unknown id so callers can drop unrecognized settings entries
    /// without erroring.
    pub fn from_filter_str(s: &str) -> Option<Self> {
        // Canonical ids match as_filter_str. A few product aliases map onto
        // the same ClientFilter (e.g. "auggie" -> Augment).
        if s == "auggie" {
            return Some(Self::Augment);
        }
        Self::value_variants()
            .iter()
            .copied()
            .find(|f| f.as_filter_str() == s)
    }

    /// The "no filter" default set: every real client, with `Synthetic`
    /// **excluded**. Matches the pre-refactor behavior where a missing
    /// filter scanned every `ClientId` but did NOT post-process synthetic
    /// (synthetic detection has always been opt-in because it
    /// re-attributes messages from other clients to a different bucket).
    ///
    /// Single source of truth: every code path that needs a default
    /// filter (TUI launch, `submit` warm cache, etc.) must consult this
    /// so the cache key, the in-app state, and the loader filter all
    /// agree. Drift between them produces stale-cache misses on every
    /// launch.
    pub fn default_set() -> std::collections::HashSet<Self> {
        Self::value_variants()
            .iter()
            .copied()
            .filter(|f| !matches!(f, Self::Synthetic | Self::NineRouter))
            .collect()
    }
}

#[derive(Args, Clone, Debug, Default)]
pub struct ClientFlags {
    /// Canonical client filter. Repeatable or comma-separated.
    /// Example: `--client opencode,claude` or `-c opencode -c claude`.
    #[arg(
        id = "client_filter",
        long = "client",
        short = 'c',
        value_name = "CLIENTS",
        value_enum,
        value_delimiter = ',',
        action = clap::ArgAction::Append,
        ignore_case = true,
        help = "Filter by client(s). Repeatable or comma-separated (e.g. -c opencode,claude)."
    )]
    pub clients: Vec<ClientFilter>,
}

#[derive(Args, Clone, Debug, Default)]
pub struct DateRangeFlags {
    #[arg(
        long,
        help = "Show only today's usage",
        conflicts_with_all = ["yesterday", "week", "month", "since", "until", "year"]
    )]
    pub today: bool,
    #[arg(
        long,
        help = "Show only yesterday's usage",
        conflicts_with_all = ["week", "month", "since", "until", "year"]
    )]
    pub yesterday: bool,
    #[arg(
        long,
        help = "Show last 7 days",
        conflicts_with_all = ["month", "since", "until", "year"]
    )]
    pub week: bool,
    #[arg(
        long,
        help = "Show current month",
        conflicts_with_all = ["since", "until", "year"]
    )]
    pub month: bool,
    #[arg(long, help = "Start date (YYYY-MM-DD)")]
    pub since: Option<String>,
    #[arg(long, help = "End date (YYYY-MM-DD)")]
    pub until: Option<String>,
    #[arg(long, help = "Filter by year (YYYY)")]
    pub year: Option<String>,
}

/// Builds the client filter list passed to `tokscale_core`.
///
/// Resolution order:
/// 1. Collect canonical `--client/-c` values (preserves user order).
/// 2. If step 1 produced nothing, fall back to user-configured
///    `defaultClients` from `~/.config/tokscale/settings.json` when present.
/// 3. Deduplicate while preserving first-seen order.
///
/// Returns `None` when no filters are active *and* no defaults configured
/// so the caller can scan all clients.
fn build_client_filter(flags: ClientFlags, home_dir: &Option<String>) -> Option<Vec<String>> {
    let defaults = tui::settings::load_default_clients_for_home(home_dir);
    build_client_filter_with_defaults(flags, &defaults)
}

/// Pure variant of [`build_client_filter`] for unit-testable resolution.
/// `defaults` is the (already-validated) list of canonical filter ids that
/// should apply when no CLI flag is present.
fn build_client_filter_with_defaults(
    flags: ClientFlags,
    defaults: &[String],
) -> Option<Vec<String>> {
    let mut ordered: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for client in &flags.clients {
        let id = client.as_filter_str().to_string();
        if seen.insert(id.clone()) {
            ordered.push(id);
        }
    }

    // Defaults only apply when the user passed no canonical `--client` flags.
    // CLI flags always win — predictable semantics over "merge". Unknown /
    // typo'd ids are dropped silently so a stale settings.json entry never
    // breaks tokscale.
    if ordered.is_empty() {
        for raw in defaults {
            if let Some(client) = ClientFilter::from_filter_str(raw) {
                let id = client.as_filter_str().to_string();
                if seen.insert(id.clone()) {
                    ordered.push(id);
                }
            }
        }
    }

    if ordered.is_empty() {
        None
    } else {
        Some(ordered)
    }
}

fn client_filter_includes_cursor(clients: &Option<Vec<String>>) -> bool {
    clients
        .as_ref()
        .is_none_or(|sources| sources.iter().any(|source| source == "cursor"))
}

fn client_filter_includes_amp(clients: &Option<Vec<String>>) -> bool {
    clients
        .as_ref()
        .is_none_or(|sources| sources.iter().any(|source| source == "amp"))
}

fn client_filter_explicitly_requests_cursor(clients: &Option<Vec<String>>) -> bool {
    clients
        .as_ref()
        .is_some_and(|sources| sources.iter().any(|source| source == "cursor"))
}

fn client_filter_explicitly_requests_warp(clients: &Option<Vec<String>>) -> bool {
    clients
        .as_ref()
        .is_some_and(|sources| sources.iter().any(|source| source == "warp"))
}

fn client_filter_explicitly_requests_hindsight(clients: &Option<Vec<String>>) -> bool {
    clients
        .as_ref()
        .is_some_and(|sources| sources.iter().any(|source| source == "hindsight"))
}

#[derive(Debug)]
struct CursorSetupState {
    has_credentials: bool,
    has_cache: bool,
    cache_glob: String,
    home_override: bool,
}

fn cursor_setup_state(home_dir: &Option<String>) -> Option<CursorSetupState> {
    let (home_path, home_override) = match home_dir {
        Some(home) => (PathBuf::from(home), true),
        None => (crate::paths::home_dir()?, false),
    };
    let has_credentials = if home_override {
        cursor::has_active_credentials_in_home(&home_path)
    } else {
        cursor::is_cursor_logged_in()
    };
    let has_cache = cursor::has_cursor_usage_cache_in_home(&home_path, !home_override);
    let cache_glob = cursor::usage_cache_glob(&home_path, !home_override);

    Some(CursorSetupState {
        has_credentials,
        has_cache,
        cache_glob,
        home_override,
    })
}

fn has_cursor_usage_cache_for_report(home_dir: &Option<String>) -> bool {
    cursor_setup_state(home_dir).is_some_and(|state| state.has_cache)
}

fn cursor_setup_warnings_for_report(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> Vec<String> {
    if !client_filter_explicitly_requests_cursor(clients) {
        return Vec::new();
    }

    let Some(state) = cursor_setup_state(home_dir) else {
        return vec![
            "Cursor usage requires Tokscale's Cursor API cache, but the home directory could not be resolved. Run `tokscale cursor login` (auto-detects Cursor desktop when signed in) and `tokscale cursor sync --json`. Tokscale does not parse local `~/.cursor` session data.".to_string(),
        ];
    };
    if state.has_cache {
        return Vec::new();
    }

    let action = if state.home_override {
        "run `tokscale cursor login` (auto-detects Cursor desktop when signed in) and `tokscale cursor sync --json`, or populate that cache before running a report with --home"
    } else if state.has_credentials {
        "run `tokscale cursor sync --json`"
    } else {
        "run `tokscale cursor login` (auto-detects Cursor desktop when signed in) and `tokscale cursor sync --json`"
    };

    vec![format!(
        "Cursor usage requires Tokscale's Cursor API cache at `{}`; {}. Tokscale does not parse local `~/.cursor` session data.",
        state.cache_glob, action
    )]
}

fn emit_cursor_setup_warnings(warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }

    use colored::Colorize;
    for warning in warnings {
        eprintln!("{}", format!("  Warning: {}", warning).yellow());
    }
}

fn warp_setup_warnings_for_report(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> Vec<String> {
    if !client_filter_explicitly_requests_warp(clients) {
        return Vec::new();
    }

    let (home_path, home_override) = match home_dir {
        Some(home) => (PathBuf::from(home), true),
        None => match crate::paths::home_dir() {
            Some(home) => (home, false),
            None => {
                return vec![
                    "Warp usage requires Tokscale's Warp aggregate cache, but the home directory could not be resolved. Tokscale does not parse local Warp transcripts.".to_string(),
                ];
            }
        },
    };
    let has_cache = if home_override {
        warp::has_usage_cache_in_home(&home_path)
    } else {
        warp::load_usage_cache().is_some()
    };
    if has_cache {
        return Vec::new();
    }

    let cache_glob = if home_override {
        home_path
            .join(".config/tokscale/warp-cache/usage*.json")
            .to_string_lossy()
            .to_string()
    } else {
        "~/.config/tokscale/warp-cache/usage*.json".to_string()
    };
    let action = if home_override {
        "run `tokscale warp sync` for the default profile or populate that cache before running a report with --home"
    } else if warp::has_credentials() {
        "run `tokscale warp sync`"
    } else {
        "run `tokscale warp login` and `tokscale warp sync`"
    };

    vec![format!(
        "Warp usage requires Tokscale's aggregate API cache at `{}`; {}. Tokscale does not parse local Warp/Oz session transcripts and does not infer tokens from request counts.",
        cache_glob, action
    )]
}

fn hindsight_setup_warnings_for_report(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> Vec<String> {
    if !client_filter_explicitly_requests_hindsight(clients) {
        return Vec::new();
    }

    let (home_path, home_override) = match home_dir {
        Some(home) => (Some(PathBuf::from(home)), true),
        None => (crate::paths::home_dir(), false),
    };

    let Some(home_ref) = home_path.as_deref() else {
        return vec![
            "Hindsight usage requires Tokscale's Hindsight API cache, but the home directory could not be resolved. Run `tokscale hindsight sync`. Tokscale does not parse the local Hindsight database.".to_string(),
        ];
    };

    let has_cache = hindsight::has_hindsight_usage_cache_in_home(if home_override {
        Some(home_ref)
    } else {
        None
    });

    if has_cache {
        return Vec::new();
    }

    let cache_glob = if home_override {
        home_ref
            .join(".hindsight/usage/*.jsonl")
            .to_string_lossy()
            .to_string()
    } else if let Ok(val) = std::env::var("HINDSIGHT_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            format!("{}/usage/*.jsonl", trimmed)
        } else {
            "~/.hindsight/usage/*.jsonl".to_string()
        }
    } else {
        "~/.hindsight/usage/*.jsonl".to_string()
    };

    let action = if home_override {
        "run `tokscale hindsight sync` or populate that cache before running a report with --home"
    } else {
        "run `tokscale hindsight sync`"
    };

    vec![format!(
        "Hindsight usage requires Tokscale's Hindsight ledger cache at `{}`; {}. Tokscale does not parse the local Hindsight database.",
        cache_glob, action
    )]
}

fn setup_warnings_for_report(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> Vec<String> {
    let mut warnings = cursor_setup_warnings_for_report(home_dir, clients);
    warnings.extend(warp_setup_warnings_for_report(home_dir, clients));
    warnings.extend(hindsight_setup_warnings_for_report(home_dir, clients));
    warnings
}

fn should_auto_sync_cursor_for_local_report(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> bool {
    !tokscale_core::network::is_offline()
        && home_dir.is_none()
        && client_filter_includes_cursor(clients)
}

fn auto_sync_amp_for_local_report(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> Option<amp::AutoSyncAmpResult> {
    if home_dir.is_some() || !client_filter_includes_amp(clients) {
        return None;
    }
    Some(amp::auto_sync_status())
}

fn emit_amp_sync_warning(warning: Option<&str>) {
    if let Some(warning) = warning {
        use colored::Colorize;
        eprintln!("{}", warning.yellow());
    }
}

fn auto_sync_cursor_for_local_report(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> Option<cursor::SyncCursorResult> {
    if !should_auto_sync_cursor_for_local_report(home_dir, clients)
        || !cursor::ensure_cursor_session_for_sync()
    {
        return None;
    }

    // Skip the implicit refresh when each expected Cursor account cache is
    // recent enough — running `tokscale models` 30× in a script must not
    // produce 30 Cursor API calls. The manual `tokscale cursor sync` command
    // bypasses this gate.
    if cursor::cursor_usage_cache_is_fresh(cursor::CURSOR_AUTO_SYNC_FRESHNESS) {
        return None;
    }

    Some(run_best_effort_cursor_sync_with_runtime_factory(
        tokio::runtime::Runtime::new,
    ))
}

fn run_best_effort_cursor_sync_with_runtime_factory<F>(build_runtime: F) -> cursor::SyncCursorResult
where
    F: FnOnce() -> std::io::Result<tokio::runtime::Runtime>,
{
    match build_runtime() {
        Ok(rt) => rt.block_on(async { cursor::sync_cursor_cache(false).await }),
        Err(error) => cursor::SyncCursorResult {
            synced: false,
            rows: 0,
            error: Some(format!(
                "Failed to initialize Cursor sync runtime: {}",
                error
            )),
        },
    }
}

fn client_filter_includes_source(clients: &Option<Vec<String>>, client: &str) -> bool {
    clients
        .as_ref()
        .is_none_or(|sources| sources.iter().any(|source| source == client))
}

fn client_filter_includes_capy(clients: &Option<Vec<String>>) -> bool {
    client_filter_includes_source(clients, "capy")
}

/// Refreshes the Capy usage cache before a local report when a key is saved.
/// Capy keeps no local token record, so a stale cache silently undercounts.
fn auto_sync_capy_for_local_report(home_dir: &Option<String>, clients: &Option<Vec<String>>) {
    if home_dir.is_some() || !client_filter_includes_capy(clients) {
        return;
    }
    if let Some(warning) = capy::auto_sync_for_local_report() {
        use colored::Colorize;
        eprintln!("{}", warning.yellow());
    }
}

fn auto_sync_devin_cloud_for_local_report(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) {
    if home_dir.is_some() || !client_filter_includes_source(clients, "devin-cloud") {
        return;
    }
    if let Some(warning) = devin_cloud::auto_sync_for_local_report() {
        use colored::Colorize;
        eprintln!("{}", warning.yellow());
    }
}

fn auto_sync_factory_cloud_for_local_report(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> Option<String> {
    if home_dir.is_some() || !client_filter_includes_source(clients, "factory-cloud") {
        return None;
    }
    let preflight = factory_cloud::auto_sync_for_local_report();
    if let Some(warning) = preflight.warning {
        use colored::Colorize;
        eprintln!("{}", warning.yellow());
    }
    preflight.subscription_identity
}

fn auto_sync_cursor_before_tui(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> Result<()> {
    auto_sync_capy_for_local_report(home_dir, clients);
    auto_sync_devin_cloud_for_local_report(home_dir, clients);
    let _ = auto_sync_factory_cloud_for_local_report(home_dir, clients);
    let had_cursor_cache = has_cursor_usage_cache_for_report(home_dir);
    let explicit_cursor_filter = client_filter_explicitly_requests_cursor(clients);
    let cursor_sync_result = auto_sync_cursor_for_local_report(home_dir, clients);
    emit_cursor_sync_warning(
        cursor_sync_result.as_ref(),
        had_cursor_cache,
        explicit_cursor_filter,
    );
    let cursor_setup_warnings = setup_warnings_for_report(home_dir, clients);
    emit_cursor_setup_warnings(&cursor_setup_warnings);
    Ok(())
}

fn emit_cursor_sync_warning(
    sync: Option<&cursor::SyncCursorResult>,
    had_cursor_cache: bool,
    explicit_cursor_filter: bool,
) {
    let Some(sync) = sync else {
        return;
    };
    let Some(error) = sync.error.as_ref() else {
        return;
    };
    if sync.synced || had_cursor_cache || explicit_cursor_filter {
        use colored::Colorize;
        let prefix = if sync.synced {
            "Cursor sync warning"
        } else if had_cursor_cache {
            "Cursor sync failed; using cached data"
        } else {
            "Cursor sync failed"
        };
        eprintln!("{}", format!("  {}: {}", prefix, error).yellow());
    }
}

fn build_submit_client_filter(flags: ClientFlags) -> Option<Vec<String>> {
    // `defaultClients` controls local views, not which clients may be uploaded.
    build_client_filter_with_defaults(flags, &[])
}

fn default_submit_clients() -> Vec<String> {
    let mut clients: Vec<String> = tokscale_core::ClientId::iter()
        .filter(|client| client.submit_default())
        .map(|client| client.as_str().to_string())
        .collect();
    clients.push("synthetic".to_string());
    clients
}

fn effective_submit_clients(clients: Option<Vec<String>>) -> Vec<String> {
    clients.unwrap_or_else(default_submit_clients)
}

fn reject_unsupported_home_override(home_dir: &Option<String>, command: &str) -> Result<()> {
    if home_dir.is_some() {
        return Err(anyhow::anyhow!(
            "--home is currently supported only for local report commands. It is not supported for `{}`.",
            command
        ));
    }

    Ok(())
}

fn use_env_roots(home_dir: &Option<String>) -> bool {
    home_dir.is_none()
}

fn resolve_effective_home_dir(home_dir: &Option<String>) -> Option<PathBuf> {
    home_dir
        .as_ref()
        .map(PathBuf::from)
        .or_else(crate::paths::home_dir)
}

fn model_usage_includes_client(entry: &tokscale_core::ModelUsage, client: &str) -> bool {
    if entry.client == client {
        return true;
    }

    entry
        .merged_clients
        .as_deref()
        .is_some_and(|clients| clients.split(", ").any(|id| id == client))
}

fn emit_client_diagnostics(diagnostics: &[client_diagnostics::ClientDiagnostic]) {
    if diagnostics.is_empty() {
        return;
    }

    use colored::Colorize;
    for diagnostic in diagnostics {
        eprintln!(
            "{}",
            format!("  {}: {}", diagnostic.severity, diagnostic.message)
                .color(client_diagnostics::severity_color(diagnostic.severity))
        );
        eprintln!("{}", format!("  {}", diagnostic.help).bright_black());
    }
}

fn ensure_home_supported_for_tui(home_dir: &Option<String>) -> Result<()> {
    if home_dir.is_some() {
        return Err(anyhow::anyhow!(
            "--home is currently supported for local report commands only. Use `--json`, `--light`, `models`, `monthly`, or `graph` instead of TUI mode."
        ));
    }

    Ok(())
}

fn build_date_filter(
    date: &DateRangeFlags,
    home_dir: &Option<String>,
) -> (Option<String>, Option<String>) {
    build_date_filter_for_date(date, current_bucket_date(home_dir))
}

/// Today, as the day keys this scan produces define it.
///
/// `--today` and friends compare against `date` strings, and once a bucketing
/// timezone is pinned those strings stop tracking the host. Resolving "today"
/// anywhere else would select the wrong day out of the right buckets.
///
/// Takes the same `--home` override the scan does. Every date-filtered command
/// builds its scanner settings with `load_scanner_settings_for_home`, so the
/// buckets are keyed in the *target* profile's pinned zone; reading this
/// machine's settings instead would filter another device's Seoul-keyed days
/// against the host's calendar and hand back a partial day — the exact
/// inconsistency pinning exists to remove, reintroduced at the filter.
///
/// Identical to `chrono::Local::now().date_naive()` when nothing is pinned,
/// which is every device that has not upgraded yet.
fn current_bucket_date(home_dir: &Option<String>) -> chrono::NaiveDate {
    tokscale_core::BucketTimezone::from_scanner_settings(
        &tui::settings::load_scanner_settings_for_home(home_dir),
    )
    .today()
}

pub(crate) fn build_date_filter_for_date(
    date: &DateRangeFlags,
    current_date: chrono::NaiveDate,
) -> (Option<String>, Option<String>) {
    use chrono::{Datelike, Duration};

    if date.today {
        let day = current_date.format("%Y-%m-%d").to_string();
        return (Some(day.clone()), Some(day));
    }

    if date.yesterday {
        let day = (current_date - Duration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        return (Some(day.clone()), Some(day));
    }

    if date.week {
        let start = current_date - Duration::days(6);
        return (
            Some(start.format("%Y-%m-%d").to_string()),
            Some(current_date.format("%Y-%m-%d").to_string()),
        );
    }

    if date.month {
        let start = current_date.with_day(1).unwrap_or(current_date);
        return (
            Some(start.format("%Y-%m-%d").to_string()),
            Some(current_date.format("%Y-%m-%d").to_string()),
        );
    }

    (date.since.clone(), date.until.clone())
}

pub(crate) fn normalize_year_filter(date: &DateRangeFlags) -> Option<String> {
    if date.today || date.yesterday || date.week || date.month {
        None
    } else {
        date.year.clone()
    }
}

fn get_date_range_label_for_date(
    date: &DateRangeFlags,
    current_date: chrono::NaiveDate,
) -> Option<String> {
    if date.today {
        return Some("Today".to_string());
    }
    if date.yesterday {
        return Some("Yesterday".to_string());
    }
    if date.week {
        return Some("Last 7 days".to_string());
    }
    if date.month {
        return Some(current_date.format("%B %Y").to_string());
    }
    if let Some(y) = &date.year {
        return Some(y.clone());
    }
    let mut parts = Vec::new();
    if let Some(s) = &date.since {
        parts.push(format!("from {}", s));
    }
    if let Some(u) = &date.until {
        parts.push(format!("to {}", u));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

struct LightSpinner {
    running: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

const TABLE_PRESET: &str = "││──├─┼┤│─┼├┤┬┴┌┐└┘";

impl LightSpinner {
    const WIDTH: usize = 8;
    const HOLD_START: usize = 30;
    const HOLD_END: usize = 9;
    const TRAIL_LENGTH: usize = 4;
    const TRAIL_COLORS: [u8; 6] = [51, 44, 37, 30, 23, 17];
    const INACTIVE_COLOR: u8 = 240;
    const FRAME_MS: u64 = 40;

    fn start(message: &'static str) -> Self {
        Self::start_with_ready(message, None)
    }

    fn start_with_ready(message: &'static str, ready: Option<std::sync::mpsc::Sender<()>>) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let running_thread = Arc::clone(&running);
        let message = message.to_string();

        let handle = thread::spawn(move || {
            let mut frame = 0usize;
            let mut ready = ready;
            {
                let mut stderr = io::stderr().lock();
                let _ = write!(stderr, "\x1b[?25l");
                let _ = stderr.flush();
            }

            while running_thread.load(Ordering::Relaxed) {
                let spinner = Self::frame(frame);
                {
                    let mut stderr = io::stderr().lock();
                    let _ = write!(stderr, "\r\x1b[K  {} {}", spinner, message);
                    let _ = stderr.flush();
                }
                if let Some(ready) = ready.take() {
                    let _ = ready.send(());
                }
                frame = frame.wrapping_add(1);
                thread::sleep(Duration::from_millis(Self::FRAME_MS));
            }

            let mut stderr = io::stderr().lock();
            let _ = write!(stderr, "\r\x1b[K\x1b[?25h");
            let _ = stderr.flush();
        });

        Self {
            running,
            handle: Some(handle),
        }
    }

    fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn frame(frame: usize) -> String {
        let (position, forward) = Self::scanner_state(frame);
        let mut out = String::new();

        for i in 0..Self::WIDTH {
            let distance = if forward {
                if position >= i {
                    position - i
                } else {
                    usize::MAX
                }
            } else if i >= position {
                i - position
            } else {
                usize::MAX
            };

            if distance < Self::TRAIL_LENGTH {
                let color = Self::TRAIL_COLORS[distance.min(Self::TRAIL_COLORS.len() - 1)];
                out.push_str(&format!(
                    "\x1b[38;5;{}m{}\x1b[0m",
                    color,
                    Glyphs::ascii_safe().scanner_active
                ));
            } else {
                out.push_str(&format!(
                    "\x1b[38;5;{}m{}\x1b[0m",
                    Self::INACTIVE_COLOR,
                    Glyphs::ascii_safe().scanner_inactive
                ));
            }
        }

        out
    }

    fn scanner_state(frame: usize) -> (usize, bool) {
        let forward_frames = Self::WIDTH;
        let backward_frames = Self::WIDTH - 1;
        let total_cycle = forward_frames + Self::HOLD_END + backward_frames + Self::HOLD_START;
        let normalized = frame % total_cycle;

        if normalized < forward_frames {
            (normalized, true)
        } else if normalized < forward_frames + Self::HOLD_END {
            (Self::WIDTH - 1, true)
        } else if normalized < forward_frames + Self::HOLD_END + backward_frames {
            (
                Self::WIDTH - 2 - (normalized - forward_frames - Self::HOLD_END),
                false,
            )
        } else {
            (0, false)
        }
    }
}

impl Drop for LightSpinner {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Date bounds and scanner settings resolved from one pinned bucket date.
///
/// Loading scanner settings once is deliberate: the same settings choose both
/// the date keys and the scanner's bucket timezone. Report options clone the
/// settings instead of reading the profile again, so filtering and scanning
/// cannot disagree after a settings change.
struct ResolvedReportDate {
    since: Option<String>,
    until: Option<String>,
    year: Option<String>,
    // Text report renderers use this label; graph and time-metrics intentionally
    // share the context without rendering a date-range title.
    date_range: Option<String>,
    scanner_settings: tokscale_core::ScannerSettings,
}

impl ResolvedReportDate {
    fn new(date: &DateRangeFlags, home_dir: &Option<String>) -> Self {
        let scanner_settings = tui::settings::load_scanner_settings_for_home(home_dir);
        let current_date =
            tokscale_core::BucketTimezone::from_scanner_settings(&scanner_settings).today();
        Self::from_current_date(date, scanner_settings, current_date)
    }

    fn from_current_date(
        date: &DateRangeFlags,
        scanner_settings: tokscale_core::ScannerSettings,
        current_date: chrono::NaiveDate,
    ) -> Self {
        let (since, until) = build_date_filter_for_date(date, current_date);
        let year = normalize_year_filter(date);
        let date_range = get_date_range_label_for_date(date, current_date);

        Self {
            since,
            until,
            year,
            date_range,
            scanner_settings,
        }
    }
}

/// Shared setup for local report commands.
///
/// The cursor cache snapshot is intentionally taken before the best-effort
/// sync. A failed sync must still be reported as "using cached data" when a
/// cache existed before the sync attempt.
struct LocalReportContext {
    home_dir: Option<String>,
    clients: Option<Vec<String>>,
    since: Option<String>,
    until: Option<String>,
    year: Option<String>,
    date_range: Option<String>,
    scanner_settings: tokscale_core::ScannerSettings,
    had_cursor_cache: bool,
    explicit_cursor_filter: bool,
    spinner: Option<LightSpinner>,
    cursor_sync_result: Option<cursor::SyncCursorResult>,
    cursor_setup_warnings: Vec<String>,
    factory_subscription_identity: Option<String>,
    use_env_roots: bool,
    start: std::time::Instant,
}

impl LocalReportContext {
    fn new(
        home_dir: Option<String>,
        clients: Option<Vec<String>>,
        date: &DateRangeFlags,
        spinner_message: Option<&'static str>,
    ) -> Self {
        let resolved_date = ResolvedReportDate::new(date, &home_dir);
        let had_cursor_cache = has_cursor_usage_cache_for_report(&home_dir);
        let explicit_cursor_filter = client_filter_explicitly_requests_cursor(&clients);
        let spinner = spinner_message.map(LightSpinner::start);
        let cursor_sync_result = auto_sync_cursor_for_local_report(&home_dir, &clients);
        auto_sync_capy_for_local_report(&home_dir, &clients);
        auto_sync_devin_cloud_for_local_report(&home_dir, &clients);
        let factory_subscription_identity =
            auto_sync_factory_cloud_for_local_report(&home_dir, &clients);
        let cursor_setup_warnings = setup_warnings_for_report(&home_dir, &clients);
        let use_env_roots = use_env_roots(&home_dir);

        Self {
            home_dir,
            clients,
            since: resolved_date.since,
            until: resolved_date.until,
            year: resolved_date.year,
            date_range: resolved_date.date_range,
            scanner_settings: resolved_date.scanner_settings,
            had_cursor_cache,
            explicit_cursor_filter,
            spinner,
            cursor_sync_result,
            cursor_setup_warnings,
            factory_subscription_identity,
            use_env_roots,
            start: std::time::Instant::now(),
        }
    }

    /// Graph emits progress before scanning, so restart its benchmark clock
    /// after the progress prelude while retaining the constructor's complete
    /// environment setup.
    fn restart_timing(&mut self) {
        self.start = std::time::Instant::now();
    }

    fn effective_home_dir(&self) -> Option<PathBuf> {
        resolve_effective_home_dir(&self.home_dir)
    }

    fn stop_spinner(&mut self) {
        if let Some(spinner) = self.spinner.take() {
            spinner.stop();
        }
    }

    fn report(&self) -> tokscale_core::ScopedLocalReport<'_> {
        self.model_grouped_report(Default::default(), Default::default())
    }

    fn model_grouped_report(
        &self,
        group_by: tokscale_core::GroupBy,
        worktree_rollup: tokscale_core::WorktreeRollup,
    ) -> tokscale_core::ScopedLocalReport<'_> {
        tokscale_core::ScopedLocalReport::new(
            tokscale_core::ReportOptions {
                home_dir: self.home_dir.clone(),
                use_env_roots: self.use_env_roots,
                clients: self.clients.clone(),
                since: self.since.clone(),
                until: self.until.clone(),
                year: self.year.clone(),
                group_by,
                worktree_rollup,
                scanner_settings: self.scanner_settings.clone(),
            },
            self.factory_subscription_identity.as_deref(),
        )
    }
}

fn worktree_rollup_from_flag(merge_worktrees: bool) -> tokscale_core::WorktreeRollup {
    if merge_worktrees {
        tokscale_core::WorktreeRollup::MergeIntoRepo
    } else {
        tokscale_core::WorktreeRollup::Separate
    }
}

#[allow(clippy::too_many_arguments)]
fn run_models_report(
    json: bool,
    home_dir: Option<String>,
    clients: Option<Vec<String>>,
    date: &DateRangeFlags,
    benchmark: bool,
    no_spinner: bool,
    group_by: tokscale_core::GroupBy,
    worktree_rollup: tokscale_core::WorktreeRollup,
    cli_write_cache: bool,
    cli_no_write_cache: bool,
    hide_zero: bool,
) -> Result<()> {
    use tokio::runtime::Runtime;
    use tokscale_core::GroupBy;

    let mut context = LocalReportContext::new(
        home_dir,
        clients,
        date,
        (!no_spinner).then_some("Scanning session data..."),
    );
    let rt = Runtime::new()?;
    let report = rt
        .block_on(
            context
                .model_grouped_report(group_by.clone(), worktree_rollup)
                .models(),
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    let tokscale_core::ModelReportV2 {
        mut report,
        undated_tokens,
        claude_desktop_cache,
    } = report;
    if hide_zero {
        // Display-only filter: totals were computed in core over the full
        // entry set and intentionally still include the hidden rows.
        report.entries.retain(|e| {
            e.input != 0
                || e.output != 0
                || e.cache_read != 0
                || e.cache_write != 0
                || e.reasoning != 0
                || e.cost != 0.0
                || e.performance.total_duration_ms != 0
        });
    }
    let report = report;

    context.stop_spinner();
    emit_cursor_sync_warning(
        context.cursor_sync_result.as_ref(),
        context.had_cursor_cache,
        context.explicit_cursor_filter,
    );
    let processing_time_ms = context.start.elapsed().as_millis();
    let claude_message_count = report
        .entries
        .iter()
        .filter(|entry| model_usage_includes_client(entry, "claude"))
        .map(|entry| entry.message_count)
        .sum();
    let diagnostics = context
        .effective_home_dir()
        .as_deref()
        .map(|home| {
            client_diagnostics::diagnostics_for_empty_explicit_report(
                home,
                context.use_env_roots,
                &context.clients,
                claude_message_count,
            )
        })
        .unwrap_or_default();

    let desktop_cache = claude_desktop_cache;

    if json {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct ModelUsageJson {
            client: String,
            merged_clients: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            workspace_key: Option<serde_json::Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            workspace_label: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            session_id: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            machine: Option<String>,
            model: String,
            provider: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            codex_ollama_tokens: Option<i64>,
            input: i64,
            output: i64,
            cache_read: i64,
            cache_write: i64,
            reasoning: i64,
            message_count: i32,
            cost: f64,
            performance: tokscale_core::ModelPerformance,
        }

        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct ModelReportJson {
            group_by: String,
            entries: Vec<ModelUsageJson>,
            total_input: i64,
            total_output: i64,
            total_cache_read: i64,
            total_cache_write: i64,
            total_messages: i32,
            total_cost: f64,
            processing_time_ms: u32,
            undated_tokens: ModelTokenBreakdownJson,
            #[serde(skip_serializing_if = "Option::is_none")]
            claude_desktop_cache: Option<tokscale_core::claude_desktop::Coverage>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            warnings: Vec<String>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            diagnostics: Vec<client_diagnostics::ClientDiagnostic>,
        }

        let output = ModelReportJson {
            group_by: group_by.to_string(),
            entries: report
                .entries
                .into_iter()
                .map(|e| ModelUsageJson {
                    workspace_key: if group_by == GroupBy::WorkspaceModel {
                        Some(
                            e.workspace_key
                                .map(serde_json::Value::String)
                                .unwrap_or(serde_json::Value::Null),
                        )
                    } else {
                        None
                    },
                    workspace_label: if group_by == GroupBy::WorkspaceModel {
                        e.workspace_label
                    } else {
                        None
                    },
                    session_id: if matches!(group_by, GroupBy::Session | GroupBy::ClientSession) {
                        e.session_id
                    } else {
                        None
                    },
                    machine: if group_by == GroupBy::MachineModel {
                        e.machine
                    } else {
                        None
                    },
                    client: e.client,
                    merged_clients: e.merged_clients,
                    model: e.model,
                    provider: e.provider,
                    codex_ollama_tokens: e.codex_ollama_tokens,
                    input: e.input,
                    output: e.output,
                    cache_read: e.cache_read,
                    cache_write: e.cache_write,
                    reasoning: e.reasoning,
                    message_count: e.message_count,
                    cost: e.cost,
                    performance: e.performance,
                })
                .collect(),
            total_input: report.total_input,
            total_output: report.total_output,
            total_cache_read: report.total_cache_read,
            total_cache_write: report.total_cache_write,
            total_messages: report.total_messages,
            total_cost: report.total_cost,
            processing_time_ms: report.processing_time_ms,
            undated_tokens: undated_tokens.into(),
            claude_desktop_cache: desktop_cache,
            warnings: context.cursor_setup_warnings,
            diagnostics,
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        use comfy_table::{Attribute, Cell, CellAlignment, Color, ContentArrangement, Table};
        emit_client_diagnostics(&diagnostics);

        if undated_tokens.total() > 0 {
            eprintln!("  Claude Desktop: {} tokens included in all-time totals have no known usage date. They are excluded from dated reports and submissions.", undated_tokens.total());
        }
        if let Some(coverage) = desktop_cache {
            if coverage.decode_errors > 0 {
                eprintln!(
                    "  Claude Desktop: {} cache read/decode errors; cached totals are incomplete.",
                    coverage.decode_errors
                );
            }
        }

        emit_cursor_setup_warnings(&context.cursor_setup_warnings);
        let (total_all, total_performance) = aggregate_model_report(&report.entries);
        let term_width = crossterm::terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(120);
        let compact = term_width < 100;

        let mut table = Table::new();
        table.load_preset(TABLE_PRESET);
        let arrangement = if std::io::stdout().is_terminal() {
            ContentArrangement::DynamicFullWidth
        } else {
            ContentArrangement::Dynamic
        };
        table.set_content_arrangement(arrangement);
        table.enforce_styling();

        let workspace_name = |label: Option<&str>| label.unwrap_or("Unknown workspace").to_string();
        // `workspace,model` and `machine,model` share one layout; only the
        // first column differs.
        let label_header = if group_by == GroupBy::MachineModel {
            "Machine"
        } else {
            "Workspace"
        };
        let row_label = |entry: &tokscale_core::ModelUsage| {
            if group_by == GroupBy::MachineModel {
                entry.machine.clone().unwrap_or_else(|| {
                    tokscale_core::machine_label::DEFAULT_LOCAL_MACHINE_LABEL.to_string()
                })
            } else {
                workspace_name(entry.workspace_label.as_deref())
            }
        };

        if compact {
            match group_by {
                GroupBy::Model => {
                    table.set_header(vec![
                        Cell::new("Clients").fg(Color::Cyan),
                        Cell::new("Providers").fg(Color::Cyan),
                        Cell::new("Model").fg(Color::Cyan),
                        Cell::new("Input").fg(Color::Cyan),
                        Cell::new("Output").fg(Color::Cyan),
                        Cell::new("ms/1K").fg(Color::Cyan),
                        Cell::new("Cost").fg(Color::Cyan),
                        Cell::new("Cost/1M").fg(Color::Cyan),
                    ]);

                    for entry in &report.entries {
                        let clients_str = entry.merged_clients.as_deref().unwrap_or(&entry.client);
                        let capitalized_clients = clients_str
                            .split(", ")
                            .map(capitalize_client)
                            .collect::<Vec<_>>()
                            .join(", ");
                        let total_tokens = model_entry_total_tokens(entry);
                        table.add_row(vec![
                            Cell::new(capitalized_clients),
                            Cell::new(crate::tui::ui::widgets::get_provider_display_name(
                                &entry.provider,
                            ))
                            .add_attribute(Attribute::Dim),
                            Cell::new(&entry.model),
                            Cell::new(format_tokens_with_commas(entry.input))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.output))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_ms_per_1k(entry.performance.ms_per_1k_tokens))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_currency(entry.cost))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_cost_per_million(entry.cost, total_tokens))
                                .set_alignment(CellAlignment::Right),
                        ]);
                    }

                    table.add_row(vec![
                        Cell::new("Total")
                            .fg(Color::Yellow)
                            .add_attribute(Attribute::Bold),
                        Cell::new(""),
                        Cell::new(""),
                        Cell::new(format_tokens_with_commas(report.total_input))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_output))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_ms_per_1k(total_performance.ms_per_1k_tokens))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_currency(report.total_cost))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_cost_per_million(report.total_cost, total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    ]);
                }
                GroupBy::ClientModel | GroupBy::ClientProviderModel => {
                    table.set_header(vec![
                        Cell::new("Client").fg(Color::Cyan),
                        Cell::new("Provider").fg(Color::Cyan),
                        Cell::new("Model").fg(Color::Cyan),
                        Cell::new("Input").fg(Color::Cyan),
                        Cell::new("Output").fg(Color::Cyan),
                        Cell::new("ms/1K").fg(Color::Cyan),
                        Cell::new("Cost").fg(Color::Cyan),
                        Cell::new("Cost/1M").fg(Color::Cyan),
                    ]);

                    for entry in &report.entries {
                        let total_tokens = model_entry_total_tokens(entry);
                        table.add_row(vec![
                            Cell::new(capitalize_client(&entry.client)),
                            Cell::new(crate::tui::ui::widgets::get_provider_display_name(
                                &entry.provider,
                            ))
                            .add_attribute(Attribute::Dim),
                            Cell::new(&entry.model),
                            Cell::new(format_tokens_with_commas(entry.input))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.output))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_ms_per_1k(entry.performance.ms_per_1k_tokens))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_currency(entry.cost))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_cost_per_million(entry.cost, total_tokens))
                                .set_alignment(CellAlignment::Right),
                        ]);
                    }

                    table.add_row(vec![
                        Cell::new("Total")
                            .fg(Color::Yellow)
                            .add_attribute(Attribute::Bold),
                        Cell::new(""),
                        Cell::new(""),
                        Cell::new(format_tokens_with_commas(report.total_input))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_output))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_ms_per_1k(total_performance.ms_per_1k_tokens))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_currency(report.total_cost))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_cost_per_million(report.total_cost, total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    ]);
                }
                GroupBy::Session | GroupBy::ClientSession => {
                    let show_client = group_by == GroupBy::ClientSession;
                    let mut header = Vec::with_capacity(6);
                    if show_client {
                        header.push(Cell::new("Client").fg(Color::Cyan));
                    }
                    header.extend([
                        Cell::new("Session").fg(Color::Cyan),
                        Cell::new("Model").fg(Color::Cyan),
                        Cell::new("Total").fg(Color::Cyan),
                        Cell::new("Cost").fg(Color::Cyan),
                    ]);
                    table.set_header(header);

                    for entry in &report.entries {
                        let total_tokens = model_entry_total_tokens(entry);
                        let session_label = entry
                            .session_id
                            .clone()
                            .unwrap_or_else(|| "(unknown)".to_string());
                        let mut row = Vec::with_capacity(6);
                        if show_client {
                            row.push(Cell::new(capitalize_client(&entry.client)));
                        }
                        row.extend([
                            Cell::new(session_label),
                            Cell::new(&entry.model),
                            Cell::new(format_tokens_with_commas(total_tokens))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_currency(entry.cost))
                                .set_alignment(CellAlignment::Right),
                        ]);
                        table.add_row(row);
                    }

                    let mut total_row = Vec::with_capacity(6);
                    if show_client {
                        total_row.push(
                            Cell::new("Total")
                                .fg(Color::Yellow)
                                .add_attribute(Attribute::Bold),
                        );
                        total_row.push(Cell::new(""));
                    } else {
                        total_row.push(
                            Cell::new("Total")
                                .fg(Color::Yellow)
                                .add_attribute(Attribute::Bold),
                        );
                    }
                    total_row.push(Cell::new(""));
                    total_row.push(
                        Cell::new(format_tokens_with_commas(total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    );
                    total_row.push(
                        Cell::new(format_currency(report.total_cost))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    );
                    table.add_row(total_row);
                }
                GroupBy::WorkspaceModel | GroupBy::MachineModel => {
                    table.set_header(vec![
                        Cell::new(label_header).fg(Color::Cyan),
                        Cell::new("Model").fg(Color::Cyan),
                        Cell::new("ms/1K").fg(Color::Cyan),
                        Cell::new("Cost").fg(Color::Cyan),
                    ]);

                    for entry in &report.entries {
                        table.add_row(vec![
                            Cell::new(row_label(entry)),
                            Cell::new(&entry.model),
                            Cell::new(format_ms_per_1k(entry.performance.ms_per_1k_tokens))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_currency(entry.cost))
                                .set_alignment(CellAlignment::Right),
                        ]);
                    }

                    table.add_row(vec![
                        Cell::new("Total")
                            .fg(Color::Yellow)
                            .add_attribute(Attribute::Bold),
                        Cell::new(""),
                        Cell::new(format_ms_per_1k(total_performance.ms_per_1k_tokens))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_currency(report.total_cost))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    ]);
                }
            }
        } else {
            match group_by {
                GroupBy::Model => {
                    table.set_header(vec![
                        Cell::new("Clients").fg(Color::Cyan),
                        Cell::new("Providers").fg(Color::Cyan),
                        Cell::new("Model").fg(Color::Cyan),
                        Cell::new("Input").fg(Color::Cyan),
                        Cell::new("Output").fg(Color::Cyan),
                        Cell::new("Cache Write").fg(Color::Cyan),
                        Cell::new("Cache Read").fg(Color::Cyan),
                        Cell::new("Total").fg(Color::Cyan),
                        Cell::new("ms/1K").fg(Color::Cyan),
                        Cell::new("Cost").fg(Color::Cyan),
                        Cell::new("Cost/1M").fg(Color::Cyan),
                    ]);

                    for entry in &report.entries {
                        let total = model_entry_total_tokens(entry);

                        let clients_str = entry.merged_clients.as_deref().unwrap_or(&entry.client);
                        let capitalized_clients = clients_str
                            .split(", ")
                            .map(capitalize_client)
                            .collect::<Vec<_>>()
                            .join(", ");
                        table.add_row(vec![
                            Cell::new(capitalized_clients),
                            Cell::new(crate::tui::ui::widgets::get_provider_display_name(
                                &entry.provider,
                            ))
                            .add_attribute(Attribute::Dim),
                            Cell::new(&entry.model),
                            Cell::new(format_tokens_with_commas(entry.input))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.output))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.cache_write))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.cache_read))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(total))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_ms_per_1k(entry.performance.ms_per_1k_tokens))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_currency(entry.cost))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_cost_per_million(entry.cost, total))
                                .set_alignment(CellAlignment::Right),
                        ]);
                    }

                    table.add_row(vec![
                        Cell::new("Total")
                            .fg(Color::Yellow)
                            .add_attribute(Attribute::Bold),
                        Cell::new(""),
                        Cell::new(""),
                        Cell::new(format_tokens_with_commas(report.total_input))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_output))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_cache_write))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_cache_read))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_ms_per_1k(total_performance.ms_per_1k_tokens))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_currency(report.total_cost))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_cost_per_million(report.total_cost, total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    ]);
                }
                GroupBy::Session | GroupBy::ClientSession => {
                    let show_client = group_by == GroupBy::ClientSession;
                    let mut header = Vec::with_capacity(9);
                    if show_client {
                        header.push(Cell::new("Client").fg(Color::Cyan));
                    }
                    header.extend([
                        Cell::new("Session").fg(Color::Cyan),
                        Cell::new("Provider").fg(Color::Cyan),
                        Cell::new("Model").fg(Color::Cyan),
                        Cell::new("Input").fg(Color::Cyan),
                        Cell::new("Output").fg(Color::Cyan),
                        Cell::new("Total").fg(Color::Cyan),
                        Cell::new("Cost").fg(Color::Cyan),
                        Cell::new("Cost/1M").fg(Color::Cyan),
                    ]);
                    table.set_header(header);

                    for entry in &report.entries {
                        let total = model_entry_total_tokens(entry);
                        let session_label = entry
                            .session_id
                            .clone()
                            .unwrap_or_else(|| "(unknown)".to_string());
                        let mut row = Vec::with_capacity(9);
                        if show_client {
                            row.push(Cell::new(capitalize_client(&entry.client)));
                        }
                        row.extend([
                            Cell::new(session_label),
                            Cell::new(crate::tui::ui::widgets::get_provider_display_name(
                                &entry.provider,
                            ))
                            .add_attribute(Attribute::Dim),
                            Cell::new(&entry.model),
                            Cell::new(format_tokens_with_commas(entry.input))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.output))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(total))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_currency(entry.cost))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_cost_per_million(entry.cost, total))
                                .set_alignment(CellAlignment::Right),
                        ]);
                        table.add_row(row);
                    }

                    let mut total_row: Vec<Cell> = Vec::with_capacity(9);
                    total_row.push(
                        Cell::new("Total")
                            .fg(Color::Yellow)
                            .add_attribute(Attribute::Bold),
                    );
                    let blanks = if show_client { 3 } else { 2 };
                    for _ in 0..blanks {
                        total_row.push(Cell::new(""));
                    }
                    total_row.push(
                        Cell::new(format_tokens_with_commas(report.total_input))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    );
                    total_row.push(
                        Cell::new(format_tokens_with_commas(report.total_output))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    );
                    total_row.push(
                        Cell::new(format_tokens_with_commas(total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    );
                    total_row.push(
                        Cell::new(format_currency(report.total_cost))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    );
                    total_row.push(
                        Cell::new(format_cost_per_million(report.total_cost, total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    );
                    table.add_row(total_row);
                }
                GroupBy::ClientModel | GroupBy::ClientProviderModel => {
                    table.set_header(vec![
                        Cell::new("Client").fg(Color::Cyan),
                        Cell::new("Provider").fg(Color::Cyan),
                        Cell::new("Model").fg(Color::Cyan),
                        Cell::new("Resolved").fg(Color::Cyan),
                        Cell::new("Input").fg(Color::Cyan),
                        Cell::new("Output").fg(Color::Cyan),
                        Cell::new("Cache Write").fg(Color::Cyan),
                        Cell::new("Cache Read").fg(Color::Cyan),
                        Cell::new("Total").fg(Color::Cyan),
                        Cell::new("ms/1K").fg(Color::Cyan),
                        Cell::new("Cost").fg(Color::Cyan),
                        Cell::new("Cost/1M").fg(Color::Cyan),
                    ]);

                    for entry in &report.entries {
                        let total = model_entry_total_tokens(entry);

                        table.add_row(vec![
                            Cell::new(capitalize_client(&entry.client)),
                            Cell::new(crate::tui::ui::widgets::get_provider_display_name(
                                &entry.provider,
                            ))
                            .add_attribute(Attribute::Dim),
                            Cell::new(&entry.model),
                            Cell::new(format_model_name(&entry.model)),
                            Cell::new(format_tokens_with_commas(entry.input))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.output))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.cache_write))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.cache_read))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(total))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_ms_per_1k(entry.performance.ms_per_1k_tokens))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_currency(entry.cost))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_cost_per_million(entry.cost, total))
                                .set_alignment(CellAlignment::Right),
                        ]);
                    }

                    table.add_row(vec![
                        Cell::new("Total")
                            .fg(Color::Yellow)
                            .add_attribute(Attribute::Bold),
                        Cell::new(""),
                        Cell::new(""),
                        Cell::new(""),
                        Cell::new(format_tokens_with_commas(report.total_input))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_output))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_cache_write))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_cache_read))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_ms_per_1k(total_performance.ms_per_1k_tokens))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_currency(report.total_cost))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_cost_per_million(report.total_cost, total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    ]);
                }
                GroupBy::WorkspaceModel | GroupBy::MachineModel => {
                    table.set_header(vec![
                        Cell::new(label_header).fg(Color::Cyan),
                        Cell::new("Providers").fg(Color::Cyan),
                        Cell::new("Sources").fg(Color::Cyan),
                        Cell::new("Model").fg(Color::Cyan),
                        Cell::new("Input").fg(Color::Cyan),
                        Cell::new("Output").fg(Color::Cyan),
                        Cell::new("Cache Write").fg(Color::Cyan),
                        Cell::new("Cache Read").fg(Color::Cyan),
                        Cell::new("Total").fg(Color::Cyan),
                        Cell::new("ms/1K").fg(Color::Cyan),
                        Cell::new("Cost").fg(Color::Cyan),
                    ]);

                    for entry in &report.entries {
                        let total = model_entry_total_tokens(entry);
                        let clients_str = entry.merged_clients.as_deref().unwrap_or(&entry.client);
                        let capitalized_clients = clients_str
                            .split(", ")
                            .map(capitalize_client)
                            .collect::<Vec<_>>()
                            .join(", ");

                        table.add_row(vec![
                            Cell::new(row_label(entry)),
                            Cell::new(crate::tui::ui::widgets::get_provider_display_name(
                                &entry.provider,
                            ))
                            .add_attribute(Attribute::Dim),
                            Cell::new(capitalized_clients),
                            Cell::new(&entry.model),
                            Cell::new(format_tokens_with_commas(entry.input))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.output))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.cache_write))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(entry.cache_read))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_tokens_with_commas(total))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_ms_per_1k(entry.performance.ms_per_1k_tokens))
                                .set_alignment(CellAlignment::Right),
                            Cell::new(format_currency(entry.cost))
                                .set_alignment(CellAlignment::Right),
                        ]);
                    }

                    table.add_row(vec![
                        Cell::new("Total")
                            .fg(Color::Yellow)
                            .add_attribute(Attribute::Bold),
                        Cell::new(""),
                        Cell::new(""),
                        Cell::new(""),
                        Cell::new(format_tokens_with_commas(report.total_input))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_output))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_cache_write))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(report.total_cache_read))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_tokens_with_commas(total_all))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_ms_per_1k(total_performance.ms_per_1k_tokens))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                        Cell::new(format_currency(report.total_cost))
                            .fg(Color::Yellow)
                            .set_alignment(CellAlignment::Right),
                    ]);
                }
            }
        }

        let title = match &context.date_range {
            Some(range) => format!("Token Usage Report by Model ({})", range),
            None => "Token Usage Report by Model".to_string(),
        };
        append_report_message_counts(
            &mut table,
            report.entries.iter().map(|e| e.message_count),
            i64::from(report.total_messages),
        );
        println!("\n  \x1b[36m{}\x1b[0m\n", title);
        println!("{}", dim_borders(&table.to_string()));

        println!(
            "\x1b[90m\n  Total: {} messages, {} tokens, \x1b[32m{}\x1b[90m\x1b[0m",
            format_tokens_with_commas(report.total_messages as i64),
            format_tokens_with_commas(total_all),
            format_currency(report.total_cost)
        );

        if benchmark {
            use colored::Colorize;
            println!(
                "{}",
                format!("  Processing time: {}ms (Rust native)", processing_time_ms).bright_black()
            );
        }

        io::stdout().flush()?;

        let settings = tui::settings::Settings::load();
        if resolve_should_write_cache(cli_write_cache, cli_no_write_cache, &settings) {
            write_light_cache(
                &context.home_dir,
                &context.clients,
                &context.since,
                &context.until,
                &context.year,
                &group_by,
            );
        }
    }

    Ok(())
}

fn run_monthly_report(
    json: bool,
    home_dir: Option<String>,
    clients: Option<Vec<String>>,
    date: &DateRangeFlags,
    benchmark: bool,
    no_spinner: bool,
    hide_zero: bool,
) -> Result<()> {
    use tokio::runtime::Runtime;

    let mut context = LocalReportContext::new(
        home_dir,
        clients,
        date,
        (!no_spinner).then_some("Scanning session data..."),
    );
    let rt = Runtime::new()?;
    let report = rt
        .block_on(context.report().monthly())
        .map_err(|e| anyhow::anyhow!(e))?;
    let mut report = report;
    let total_messages: i64 = report
        .entries
        .iter()
        .map(|entry| i64::from(entry.message_count))
        .sum();
    if hide_zero {
        // Display-only filter: totals still include the hidden rows.
        report.entries.retain(|e| {
            e.input != 0
                || e.output != 0
                || e.cache_read != 0
                || e.cache_write != 0
                || e.reasoning != 0
                || e.cost != 0.0
        });
    }
    let report = report;

    context.stop_spinner();
    emit_cursor_sync_warning(
        context.cursor_sync_result.as_ref(),
        context.had_cursor_cache,
        context.explicit_cursor_filter,
    );

    let processing_time_ms = context.start.elapsed().as_millis();

    if json {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct MonthlyUsageJson {
            month: String,
            models: Vec<String>,
            input: i64,
            output: i64,
            cache_read: i64,
            cache_write: i64,
            reasoning: i64,
            message_count: i32,
            cost: f64,
        }

        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct MonthlyReportJson {
            entries: Vec<MonthlyUsageJson>,
            total_cost: f64,
            processing_time_ms: u32,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            warnings: Vec<String>,
        }

        let output = MonthlyReportJson {
            entries: report
                .entries
                .into_iter()
                .map(|e| MonthlyUsageJson {
                    month: e.month,
                    models: e.models,
                    input: e.input,
                    output: e.output,
                    cache_read: e.cache_read,
                    cache_write: e.cache_write,
                    reasoning: e.reasoning,
                    message_count: e.message_count,
                    cost: e.cost,
                })
                .collect(),
            total_cost: report.total_cost,
            processing_time_ms: report.processing_time_ms,
            warnings: context.cursor_setup_warnings,
        };

        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        use comfy_table::{Attribute, Cell, CellAlignment, Color, ContentArrangement, Table};

        emit_cursor_setup_warnings(&context.cursor_setup_warnings);
        let term_width = crossterm::terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(120);
        let compact = term_width < 100;

        let mut table = Table::new();
        table.load_preset(TABLE_PRESET);
        let arrangement = if std::io::stdout().is_terminal() {
            ContentArrangement::DynamicFullWidth
        } else {
            ContentArrangement::Dynamic
        };
        table.set_content_arrangement(arrangement);
        table.enforce_styling();
        if compact {
            table.set_header(vec![
                Cell::new("Month").fg(Color::Cyan),
                Cell::new("Models").fg(Color::Cyan),
                Cell::new("Input").fg(Color::Cyan),
                Cell::new("Output").fg(Color::Cyan),
                Cell::new("Cost").fg(Color::Cyan),
                Cell::new("Cost/1M").fg(Color::Cyan),
            ]);

            for entry in &report.entries {
                let models_col = if entry.models.is_empty() {
                    "-".to_string()
                } else {
                    let mut unique_models: Vec<String> = entry
                        .models
                        .iter()
                        .map(|model| format_model_name(model))
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    unique_models.sort();
                    unique_models
                        .iter()
                        .map(|m| format!("- {}", m))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let total_tokens = saturating_token_total(
                    entry.input,
                    entry.output,
                    entry.cache_read,
                    entry.cache_write,
                )
                .saturating_add(entry.reasoning);

                table.add_row(vec![
                    Cell::new(entry.month.clone()),
                    Cell::new(models_col),
                    Cell::new(format_tokens_with_commas(entry.input))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.output))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_currency(entry.cost)).set_alignment(CellAlignment::Right),
                    Cell::new(format_cost_per_million(entry.cost, total_tokens))
                        .set_alignment(CellAlignment::Right),
                ]);
            }

            let (total_input, total_output, total_cache_read, total_cache_write, total_reasoning) =
                monthly_token_field_totals(&report.entries);
            let total_tokens = saturating_token_total(
                total_input,
                total_output,
                total_cache_read,
                total_cache_write,
            )
            .saturating_add(total_reasoning);
            table.add_row(vec![
                Cell::new("Total")
                    .fg(Color::Yellow)
                    .add_attribute(Attribute::Bold),
                Cell::new(""),
                Cell::new(format_tokens_with_commas(total_input))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_tokens_with_commas(total_output))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_currency(report.total_cost))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_cost_per_million(report.total_cost, total_tokens))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
            ]);
        } else {
            table.set_header(vec![
                Cell::new("Month").fg(Color::Cyan),
                Cell::new("Models").fg(Color::Cyan),
                Cell::new("Input").fg(Color::Cyan),
                Cell::new("Output").fg(Color::Cyan),
                Cell::new("Cache Write").fg(Color::Cyan),
                Cell::new("Cache Read").fg(Color::Cyan),
                Cell::new("Reasoning").fg(Color::Cyan),
                Cell::new("Total").fg(Color::Cyan),
                Cell::new("Cost").fg(Color::Cyan),
                Cell::new("Cost/1M").fg(Color::Cyan),
            ]);

            for entry in &report.entries {
                let models_col = if entry.models.is_empty() {
                    "-".to_string()
                } else {
                    let mut unique_models: Vec<String> = entry
                        .models
                        .iter()
                        .map(|model| format_model_name(model))
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    unique_models.sort();
                    unique_models
                        .iter()
                        .map(|m| format!("- {}", m))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let total = saturating_token_total(
                    entry.input,
                    entry.output,
                    entry.cache_read,
                    entry.cache_write,
                )
                .saturating_add(entry.reasoning);

                table.add_row(vec![
                    Cell::new(entry.month.clone()),
                    Cell::new(models_col),
                    Cell::new(format_tokens_with_commas(entry.input))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.output))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.cache_write))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.cache_read))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.reasoning))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(total)).set_alignment(CellAlignment::Right),
                    Cell::new(format_currency(entry.cost)).set_alignment(CellAlignment::Right),
                    Cell::new(format_cost_per_million(entry.cost, total))
                        .set_alignment(CellAlignment::Right),
                ]);
            }

            let (total_input, total_output, total_cache_read, total_cache_write, total_reasoning) =
                monthly_token_field_totals(&report.entries);
            let total_all = saturating_token_total(
                total_input,
                total_output,
                total_cache_read,
                total_cache_write,
            )
            .saturating_add(total_reasoning);

            table.add_row(vec![
                Cell::new("Total")
                    .fg(Color::Yellow)
                    .add_attribute(Attribute::Bold),
                Cell::new(""),
                Cell::new(format_tokens_with_commas(total_input))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_tokens_with_commas(total_output))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_tokens_with_commas(total_cache_write))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_tokens_with_commas(total_cache_read))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_tokens_with_commas(total_reasoning))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_tokens_with_commas(total_all))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_currency(report.total_cost))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
                Cell::new(format_cost_per_million(report.total_cost, total_all))
                    .fg(Color::Yellow)
                    .set_alignment(CellAlignment::Right),
            ]);
        }

        let title = match &context.date_range {
            Some(range) => format!("Monthly Token Usage Report ({})", range),
            None => "Monthly Token Usage Report".to_string(),
        };
        append_report_message_counts(
            &mut table,
            report.entries.iter().map(|e| e.message_count),
            total_messages,
        );
        println!("\n  \x1b[36m{}\x1b[0m\n", title);
        println!("{}", dim_borders(&table.to_string()));

        println!(
            "\x1b[90m\n  Total Cost: \x1b[32m{}\x1b[90m\x1b[0m",
            format_currency(report.total_cost)
        );

        if benchmark {
            use colored::Colorize;
            println!(
                "{}",
                format!("  Processing time: {}ms (Rust native)", processing_time_ms).bright_black()
            );
        }
    }

    Ok(())
}

fn append_report_message_counts(
    table: &mut comfy_table::Table,
    counts: impl Iterator<Item = i32>,
    total: i64,
) {
    use comfy_table::{Cell, CellAlignment, Color};

    let Some(mut header) = table.header().cloned() else {
        return;
    };
    header.add_cell(Cell::new("Msgs").fg(Color::Cyan));
    table.set_header(header);

    // Both tables render one row per entry, followed by the total row.
    let mut rows = table.row_iter_mut();
    let Some(total_row) = rows.next_back() else {
        return;
    };
    for (row, count) in rows.zip(counts) {
        row.add_cell(Cell::new(count).set_alignment(CellAlignment::Right));
    }
    total_row.add_cell(
        Cell::new(total)
            .fg(Color::Yellow)
            .set_alignment(CellAlignment::Right),
    );
}

fn run_hourly_report(
    json: bool,
    home_dir: Option<String>,
    clients: Option<Vec<String>>,
    date: &DateRangeFlags,
    benchmark: bool,
    no_spinner: bool,
    hide_zero: bool,
) -> Result<()> {
    use tokio::runtime::Runtime;

    let mut context = LocalReportContext::new(
        home_dir,
        clients,
        date,
        (!no_spinner).then_some("Scanning session data..."),
    );
    let rt = Runtime::new()?;
    let report = rt
        .block_on(context.report().hourly())
        .map_err(|e| anyhow::anyhow!(e))?;
    let mut report = report;
    if hide_zero {
        // Display-only filter: totals still include the hidden rows.
        report.entries.retain(|e| {
            e.input != 0
                || e.output != 0
                || e.cache_read != 0
                || e.cache_write != 0
                || e.reasoning != 0
                || e.cost != 0.0
        });
    }
    let report = report;

    context.stop_spinner();
    emit_cursor_sync_warning(
        context.cursor_sync_result.as_ref(),
        context.had_cursor_cache,
        context.explicit_cursor_filter,
    );

    let processing_time_ms = context.start.elapsed().as_millis();

    if json {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct HourlyUsageJson {
            hour: String,
            clients: Vec<String>,
            models: Vec<String>,
            input: i64,
            output: i64,
            cache_read: i64,
            cache_write: i64,
            reasoning: i64,
            message_count: i32,
            turn_count: i32,
            cost: f64,
        }

        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct HourlyReportJson {
            entries: Vec<HourlyUsageJson>,
            total_cost: f64,
            processing_time_ms: u32,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            warnings: Vec<String>,
        }

        let output = HourlyReportJson {
            entries: report
                .entries
                .into_iter()
                .map(|e| HourlyUsageJson {
                    hour: e.hour,
                    clients: e.clients,
                    models: e.models,
                    input: e.input,
                    output: e.output,
                    cache_read: e.cache_read,
                    cache_write: e.cache_write,
                    reasoning: e.reasoning,
                    message_count: e.message_count,
                    turn_count: e.turn_count,
                    cost: e.cost,
                })
                .collect(),
            total_cost: report.total_cost,
            processing_time_ms: report.processing_time_ms,
            warnings: context.cursor_setup_warnings,
        };

        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        use comfy_table::{Cell, CellAlignment, Color, ContentArrangement, Table};

        emit_cursor_setup_warnings(&context.cursor_setup_warnings);
        let term_width = crossterm::terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(120);
        let compact = term_width < 100;

        let mut table = Table::new();
        table.load_preset(TABLE_PRESET);
        let arrangement = if std::io::stdout().is_terminal() {
            ContentArrangement::DynamicFullWidth
        } else {
            ContentArrangement::Dynamic
        };
        table.set_content_arrangement(arrangement);
        table.enforce_styling();

        let cost_per_million = |entry: &tokscale_core::HourlyUsage| {
            let total = saturating_token_total(
                entry.input,
                entry.output,
                entry.cache_read,
                entry.cache_write,
            )
            .saturating_add(entry.reasoning);
            format_cost_per_million(entry.cost, total)
        };

        if compact {
            table.set_header(vec![
                Cell::new("Hour").fg(Color::Cyan),
                Cell::new("Source").fg(Color::Cyan),
                Cell::new("Turn").fg(Color::Cyan),
                Cell::new("Msgs").fg(Color::Cyan),
                Cell::new("Input").fg(Color::Cyan),
                Cell::new("Output").fg(Color::Cyan),
                Cell::new("Cost").fg(Color::Cyan),
                Cell::new("Cost/1M").fg(Color::Cyan),
            ]);

            for entry in &report.entries {
                let clients_col = {
                    let mut c: Vec<String> =
                        entry.clients.iter().map(|s| capitalize_client(s)).collect();
                    c.sort();
                    c.join(", ")
                };
                let turn_display = if entry.turn_count > 0 {
                    entry.turn_count.to_string()
                } else {
                    "—".to_string()
                };
                table.add_row(vec![
                    Cell::new(&entry.hour).fg(Color::White),
                    Cell::new(&clients_col),
                    Cell::new(&turn_display).set_alignment(CellAlignment::Right),
                    Cell::new(entry.message_count).set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.input))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.output))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_currency(entry.cost))
                        .fg(Color::Green)
                        .set_alignment(CellAlignment::Right),
                    Cell::new(cost_per_million(entry)).set_alignment(CellAlignment::Right),
                ]);
            }
        } else {
            table.set_header(vec![
                Cell::new("Hour").fg(Color::Cyan),
                Cell::new("Source").fg(Color::Cyan),
                Cell::new("Models").fg(Color::Cyan),
                Cell::new("Turn").fg(Color::Cyan),
                Cell::new("Msgs").fg(Color::Cyan),
                Cell::new("Input").fg(Color::Cyan),
                Cell::new("Output").fg(Color::Cyan),
                Cell::new("Cache R").fg(Color::Cyan),
                Cell::new("Cache W").fg(Color::Cyan),
                Cell::new("Reasoning").fg(Color::Cyan),
                Cell::new("Cache×").fg(Color::Cyan),
                Cell::new("Cost").fg(Color::Cyan),
                Cell::new("Cost/1M").fg(Color::Cyan),
            ]);

            for entry in &report.entries {
                let clients_col = {
                    let mut c: Vec<String> =
                        entry.clients.iter().map(|s| capitalize_client(s)).collect();
                    c.sort();
                    c.join(", ")
                };
                let models_col = if entry.models.is_empty() {
                    "-".to_string()
                } else {
                    let mut unique: Vec<String> = entry
                        .models
                        .iter()
                        .map(|m| format_model_name(m))
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    unique.sort();
                    unique.join(", ")
                };

                let cache_hit = {
                    let paid = (entry.input as u64).saturating_add(entry.cache_write as u64);
                    if paid == 0 {
                        if entry.cache_read > 0 {
                            "∞".to_string()
                        } else {
                            "—".to_string()
                        }
                    } else {
                        format!("{:.1}x", entry.cache_read as f64 / paid as f64)
                    }
                };

                let turn_display = if entry.turn_count > 0 {
                    entry.turn_count.to_string()
                } else {
                    "—".to_string()
                };

                table.add_row(vec![
                    Cell::new(&entry.hour).fg(Color::White),
                    Cell::new(&clients_col),
                    Cell::new(&models_col),
                    Cell::new(&turn_display).set_alignment(CellAlignment::Right),
                    Cell::new(entry.message_count).set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.input))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.output))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.cache_read))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.cache_write))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_tokens_with_commas(entry.reasoning))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(&cache_hit)
                        .fg(Color::Cyan)
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format_currency(entry.cost))
                        .fg(Color::Green)
                        .set_alignment(CellAlignment::Right),
                    Cell::new(cost_per_million(entry)).set_alignment(CellAlignment::Right),
                ]);
            }
        }

        // Title
        use colored::Colorize;
        let title = if let Some(ref range) = context.date_range {
            format!("Hourly Usage ({})", range)
        } else {
            "Hourly Usage".to_string()
        };
        println!("\n  {}\n", title.bold());

        // Table
        let table_str = table.to_string();
        println!("{}", dim_borders(&table_str));

        // Footer with total
        println!(
            "\n  {}  {}",
            "Total:".bold(),
            format_currency(report.total_cost).green().bold()
        );

        if benchmark {
            println!(
                "{}",
                format!("  Processing time: {}ms (Rust native)", processing_time_ms).bright_black()
            );
        }
    }

    Ok(())
}

fn run_wrapped_command(
    output: Option<String>,
    year: Option<String>,
    client_filter: Option<Vec<String>>,
    short: bool,
    agents: bool,
    show_clients: bool,
) -> Result<()> {
    use colored::Colorize;

    println!("{}", "\n  Tokscale - Generate Wrapped Image\n".cyan());

    println!("{}", "  Generating wrapped image...".bright_black());
    println!();

    let include_agents = !show_clients || agents;
    let wrapped_options = commands::wrapped::WrappedOptions {
        output,
        year,
        clients: client_filter,
        short,
        include_agents,
    };

    match commands::wrapped::run(wrapped_options) {
        Ok(output_path) => {
            println!(
                "{}",
                format!("\n  ✓ Generated wrapped image: {}\n", output_path).green()
            );
        }
        Err(err) => {
            eprintln!("{}", "\nError generating wrapped image:".red());
            eprintln!("  {}\n", err);
            std::process::exit(1);
        }
    }

    Ok(())
}

fn run_pricing_lookup(
    model_id: &str,
    json: bool,
    provider: Option<&str>,
    billing_provider: Option<&str>,
    strict: bool,
    no_spinner: bool,
) -> Result<()> {
    use colored::Colorize;
    use indicatif::ProgressBar;
    use indicatif::ProgressStyle;
    use tokio::runtime::Runtime;
    use tokscale_core::pricing::PricingService;

    if model_id.eq_ignore_ascii_case("refresh") {
        if provider.is_some() || billing_provider.is_some() || strict {
            anyhow::bail!(
                "pricing refresh does not accept model query or override-validation options"
            );
        }
        let report = Runtime::new()?
            .block_on(PricingService::refresh())
            .map_err(anyhow::Error::msg)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            for source in &report.sources {
                if let Some(error) = &source.error {
                    eprintln!("{}: {}", source.source, error);
                } else {
                    println!("{}: cached {} models", source.source, source.models);
                }
            }
        }
        if !report.succeeded() {
            anyhow::bail!(
                "Some pricing catalogs could not be refreshed; previous caches were retained"
            );
        }
        return Ok(());
    }

    // An explicitly supplied invalid channel must not become "no filter".
    // Validate before loading configuration or enumerating local usage rows.
    let billing_provider = billing_provider
        .map(|raw| {
            tokscale_core::sessions::normalize_billing_provider(raw).ok_or_else(|| {
                anyhow::anyhow!("--billing-provider must be nonempty and cannot be \"unknown\"")
            })
        })
        .transpose()?;
    let billing_provider = billing_provider.as_deref();

    if model_id.eq_ignore_ascii_case("list-overrides") {
        return run_pricing_list_overrides(json);
    }

    if model_id.eq_ignore_ascii_case("validate-overrides") {
        let overrides = tokscale_core::pricing::custom::CustomPricing::load_from_default_path();
        let valid = overrides.diagnostics().is_empty();
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"valid": valid, "count": overrides.len(), "diagnostics": overrides.diagnostics()})
                )?
            );
        } else {
            println!(
                "Custom pricing: {} ({} usable rules)",
                if valid { "valid" } else { "invalid" },
                overrides.len()
            );
        }
        if strict && !valid {
            std::process::exit(1);
        }
        return Ok(());
    }

    if model_id.eq_ignore_ascii_case("explain") {
        if provider.is_some() {
            anyhow::bail!("--source/--provider applies to model queries; explain reports the active local pricing configuration");
        }
        let svc = PricingService::load_cached_any_age().unwrap_or_else(|| {
            PricingService::new_with_custom(
                tokscale_core::pricing::custom::CustomPricing::load_from_default_path(),
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
            )
        });
        let messages = Runtime::new()?
            .block_on(
                tokscale_core::parse_local_unified_messages_for_pricing_diagnostics(
                    tokscale_core::LocalParseOptions {
                        use_env_roots: true,
                        ..Default::default()
                    },
                    Some(&svc),
                ),
            )
            .map_err(anyhow::Error::msg)?;
        let explanations: Vec<_> = messages
            .iter()
            .filter(|message| {
                billing_provider.is_none_or(|id| message.billing_identity.id() == Some(id))
            })
            .map(|message| svc.explain_message(message))
            .collect();
        if json {
            println!("{}", serde_json::to_string_pretty(&explanations)?);
        } else {
            for row in explanations {
                print!("{} / {} billing={} {:?}: ${:.8} source={} scope={} matched={} normalized={} base ×{} coverage={}", row.client, row.raw_model_id, row.billing_provider_id.as_deref().unwrap_or("unknown"), row.estimate_status, row.final_estimate, row.price_source.as_deref().unwrap_or("unpriced"), row.scope, row.matched_model_id.as_deref().unwrap_or("none"), row.normalized, row.effective_multiplier, row.coverage);
                if !row.coverage && !row.uncovered_buckets.is_empty() {
                    print!(" uncovered={}", row.uncovered_buckets.join(","));
                }
                if let Some(gap) = row.submission_safety_gap {
                    print!(" submission_safety_gap={}", gap.as_str());
                }
                println!();
            }
        }
        return Ok(());
    }

    let provider_normalized = provider.map(|p| p.to_lowercase());
    if let Some(ref p) = provider_normalized {
        if p != "custom" && p != "litellm" && p != "openrouter" && p != "models.dev" {
            println!(
                "\n  {}",
                format!("Invalid provider: {}", provider.unwrap_or("")).red()
            );
            println!(
                "{}\n",
                "  Valid providers: custom, litellm, openrouter, models.dev".bright_black()
            );
            std::process::exit(1);
        }
    }

    let spinner = if no_spinner {
        None
    } else {
        let provider_label = provider.map(|p| format!(" from {}", p)).unwrap_or_default();
        let pb = ProgressBar::new_spinner();
        pb.set_style(ProgressStyle::default_spinner());
        pb.set_message(format!("Fetching pricing data{}...", provider_label));
        pb.enable_steady_tick(std::time::Duration::from_millis(100));
        Some(pb)
    };

    let rt = Runtime::new()?;
    let result = match rt.block_on(async {
        // A billing label selects custom rules, not a public catalog namespace.
        let context = tokscale_core::pricing::PricingContext {
            upstream_hint: None,
            ..tokscale_core::pricing::PricingContext::explicit(model_id, billing_provider)
        };
        // A private custom-only query must not contact public catalogs.
        let local = PricingService::new_with_custom(
            tokscale_core::pricing::custom::CustomPricing::load_from_default_path(),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        );
        if provider_normalized.as_deref() == Some("custom") {
            return Ok::<_, String>(local.lookup_context(&context, Some("custom")));
        }
        if provider_normalized.is_none() {
            if let Some(result) = local.lookup_context(&context, Some("custom")) {
                return Ok(Some(result));
            }
        }
        let svc = PricingService::get_or_init().await?;
        Ok::<_, String>(svc.lookup_context(&context, provider_normalized.as_deref()))
    }) {
        Ok(result) => result,
        Err(err) => {
            if let Some(pb) = spinner {
                pb.finish_and_clear();
            }
            if json {
                #[derive(serde::Serialize)]
                #[serde(rename_all = "camelCase")]
                struct ErrorOutput {
                    error: String,
                    model_id: String,
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&ErrorOutput {
                        error: err,
                        model_id: model_id.to_string(),
                    })?
                );
                std::process::exit(1);
            }
            return Err(anyhow::anyhow!(err));
        }
    };

    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }

    if json {
        match result {
            Some(pricing) => {
                #[derive(serde::Serialize)]
                #[serde(rename_all = "camelCase")]
                struct PricingValues {
                    input_cost_per_token: f64,
                    output_cost_per_token: f64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cache_read_input_token_cost: Option<f64>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cache_creation_input_token_cost: Option<f64>,
                }

                #[derive(serde::Serialize)]
                #[serde(rename_all = "camelCase")]
                struct PricingOutput {
                    model_id: String,
                    matched_key: String,
                    source: String,
                    billing_provider_id: Option<String>,
                    scope: &'static str,
                    matched_provider_id: Option<String>,
                    rate_basis: &'static str,
                    missing_rates: Vec<&'static str>,
                    all_rates: tokscale_core::pricing::ModelPricing,
                    resolution: ResolutionOutput,
                    pricing: PricingValues,
                }

                #[derive(serde::Serialize)]
                #[serde(rename_all = "camelCase")]
                struct ResolutionOutput {
                    kind: &'static str,
                    candidate_count: usize,
                    price_consensus: bool,
                    exact_model_identity: bool,
                    alias_applied: bool,
                    normalized: bool,
                    stripped: bool,
                    submission_safe: bool,
                }

                let output = PricingOutput {
                    model_id: model_id.to_string(),
                    billing_provider_id: billing_provider
                        .and_then(tokscale_core::sessions::normalize_billing_provider),
                    scope: if pricing.source == "Custom" {
                        if pricing.matched_provider_id.is_some() {
                            "provider"
                        } else {
                            "global"
                        }
                    } else {
                        "upstream"
                    },
                    matched_provider_id: pricing.matched_provider_id,
                    rate_basis: "base",
                    missing_rates: {
                        let mut missing = Vec::new();
                        if pricing.pricing.input_cost_per_token.is_none() {
                            missing.push("input");
                        }
                        if pricing.pricing.output_cost_per_token.is_none() {
                            missing.push("output");
                        }
                        if pricing.pricing.cache_read_input_token_cost.is_some()
                            && pricing.pricing.cache_creation_input_token_cost.is_none()
                        {
                            missing.push("cache_creation");
                        }
                        missing
                    },
                    all_rates: pricing.pricing.clone(),
                    matched_key: pricing.matched_key,
                    source: pricing.source,
                    resolution: ResolutionOutput {
                        kind: pricing.evidence.kind.as_str(),
                        candidate_count: pricing.evidence.candidate_count,
                        price_consensus: pricing.evidence.price_consensus,
                        exact_model_identity: pricing.evidence.exact_model_identity,
                        alias_applied: pricing.evidence.alias_applied,
                        normalized: pricing.evidence.normalized,
                        stripped: pricing.evidence.stripped,
                        submission_safe: pricing.evidence.is_submission_safe(),
                    },
                    pricing: PricingValues {
                        input_cost_per_token: pricing.pricing.input_cost_per_token.unwrap_or(0.0),
                        output_cost_per_token: pricing.pricing.output_cost_per_token.unwrap_or(0.0),
                        cache_read_input_token_cost: pricing.pricing.cache_read_input_token_cost,
                        cache_creation_input_token_cost: pricing
                            .pricing
                            .cache_creation_input_token_cost,
                    },
                };

                println!("{}", serde_json::to_string_pretty(&output)?);
            }
            None => {
                #[derive(serde::Serialize)]
                #[serde(rename_all = "camelCase")]
                struct ErrorOutput {
                    error: String,
                    model_id: String,
                }

                let output = ErrorOutput {
                    error: "Model not found".to_string(),
                    model_id: model_id.to_string(),
                };

                println!("{}", serde_json::to_string_pretty(&output)?);
                std::process::exit(1);
            }
        }
    } else {
        match result {
            Some(pricing) => {
                println!("\n  Pricing for: {}", model_id.bold());
                println!("  Matched key: {}", pricing.matched_key);
                println!(
                    "  Scope: {} (base rates)",
                    pricing.matched_provider_id.as_deref().unwrap_or(
                        if pricing.source == "Custom" {
                            "global"
                        } else {
                            "upstream"
                        }
                    )
                );
                let source_label = match pricing.source.to_lowercase().as_str() {
                    "custom" => "Custom",
                    "litellm" => "LiteLLM",
                    "openrouter" => "OpenRouter",
                    "models.dev" => "Models.dev",
                    _ => pricing.source.as_str(),
                };
                println!("  Source: {}", source_label);
                let safety = if pricing.evidence.is_submission_safe() {
                    "submission-safe"
                } else {
                    "estimate only"
                };
                println!(
                    "  Resolution: {} ({}, {} candidate{})",
                    pricing.evidence.kind.as_str(),
                    safety,
                    pricing.evidence.candidate_count,
                    if pricing.evidence.candidate_count == 1 {
                        ""
                    } else {
                        "s"
                    }
                );
                println!();
                let input = pricing.pricing.input_cost_per_token.unwrap_or(0.0);
                let output = pricing.pricing.output_cost_per_token.unwrap_or(0.0);
                println!(
                    "  Input:  ${} / 1M tokens",
                    format_per_million(input * 1_000_000.0)
                );
                println!(
                    "  Output: ${} / 1M tokens",
                    format_per_million(output * 1_000_000.0)
                );
                if let Some(cache_read) = pricing.pricing.cache_read_input_token_cost {
                    println!(
                        "  Cache Read:  ${} / 1M tokens",
                        format_per_million(cache_read * 1_000_000.0)
                    );
                }
                if let Some(cache_write) = pricing.pricing.cache_creation_input_token_cost {
                    println!(
                        "  Cache Write: ${} / 1M tokens",
                        format_per_million(cache_write * 1_000_000.0)
                    );
                }
                println!();
            }
            None => {
                println!("\n  {}\n", format!("Model not found: {}", model_id).red());
                std::process::exit(1);
            }
        }
    }

    Ok(())
}

fn run_pricing_list_overrides(json: bool) -> Result<()> {
    use colored::Colorize;
    use tokscale_core::pricing::custom::CustomPricing;
    use tokscale_core::pricing::ModelPricing;

    fn per_million(value: Option<f64>) -> Option<f64> {
        value.map(|v| v * 1_000_000.0)
    }

    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct OverrideEntry {
        model_id: String,
        provider_id: Option<String>,
        scope: &'static str,
        rates: ModelPricing,
        #[serde(skip_serializing_if = "Option::is_none")]
        input_cost_per_million_tokens: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_cost_per_million_tokens: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_read_input_token_cost_per_million_tokens: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_creation_input_token_cost_per_million_tokens: Option<f64>,
    }

    fn entry(provider_id: Option<&str>, model_id: &str, pricing: &ModelPricing) -> OverrideEntry {
        OverrideEntry {
            model_id: model_id.to_string(),
            provider_id: provider_id.map(str::to_string),
            scope: if provider_id.is_some() {
                "provider"
            } else {
                "global"
            },
            rates: pricing.clone(),
            input_cost_per_million_tokens: per_million(pricing.input_cost_per_token),
            output_cost_per_million_tokens: per_million(pricing.output_cost_per_token),
            cache_read_input_token_cost_per_million_tokens: per_million(
                pricing.cache_read_input_token_cost,
            ),
            cache_creation_input_token_cost_per_million_tokens: per_million(
                pricing.cache_creation_input_token_cost,
            ),
        }
    }

    let path = CustomPricing::default_path();
    let overrides = CustomPricing::load_from_path(&path);
    let mut entries: Vec<OverrideEntry> = overrides
        .all_entries()
        .map(|(provider_id, model_id, pricing)| entry(provider_id, model_id, pricing))
        .collect();
    entries.sort_by(|a, b| (&a.provider_id, &a.model_id).cmp(&(&b.provider_id, &b.model_id)));

    if json {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Output {
            path: String,
            count: usize,
            models: Vec<OverrideEntry>,
        }

        println!(
            "{}",
            serde_json::to_string_pretty(&Output {
                path: path.display().to_string(),
                count: entries.len(),
                models: entries,
            })?
        );
        return Ok(());
    }

    if entries.is_empty() {
        println!(
            "\n  {}\n  Tried: {}\n",
            "No custom pricing overrides loaded".yellow(),
            path.display()
        );
        return Ok(());
    }

    println!("\n  {}", "Custom pricing overrides".bold());
    println!("  Path: {}", path.display());
    println!("  Loaded once at startup; restart tokscale after editing this file.");
    println!();

    for entry in entries {
        println!(
            "  {} [{}]",
            entry.model_id.bold(),
            entry.provider_id.as_deref().unwrap_or("Global")
        );
        if let Some(input) = entry.input_cost_per_million_tokens {
            println!("    Input:  ${} / 1M tokens", format_per_million(input));
        }
        if let Some(output) = entry.output_cost_per_million_tokens {
            println!("    Output: ${} / 1M tokens", format_per_million(output));
        }
        if let Some(cache_read) = entry.cache_read_input_token_cost_per_million_tokens {
            println!(
                "    Cache Read:  ${} / 1M tokens",
                format_per_million(cache_read)
            );
        }
        if let Some(cache_write) = entry.cache_creation_input_token_cost_per_million_tokens {
            println!(
                "    Cache Write: ${} / 1M tokens",
                format_per_million(cache_write)
            );
        }
    }
    println!();

    Ok(())
}

/// Decimal places `format_per_million` may add past the first significant
/// digit while looking for a rendering that round-trips back to the value.
const PER_MILLION_EXTRA_DECIMALS: usize = 8;

/// Render a dollar amount that is already scaled to one million tokens.
///
/// Two decimals is $0.01 resolution, and a lot of the pricing sheets live
/// below that: anything under half a cent per 1M tokens collapses to `$0.00`
/// and reads as "this model is free" rather than "this price is too small to
/// show". So precision starts at whatever it takes to keep the first
/// significant digit — which is what makes a real price impossible to render
/// as `$0.00` — and escalates from there until the text round-trips.
///
/// Two decimals stay the floor in both directions. A genuine zero still
/// renders `0.00`, so free models keep reading as free, and ordinary prices
/// keep their cent column instead of being trimmed down to `$0.2`.
fn format_per_million(amount: f64) -> String {
    if !amount.is_finite() || amount == 0.0 {
        return format!("{:.2}", amount);
    }

    // Leading zeros between the point and the first significant digit, so
    // `min_decimals` always renders at least one nonzero digit.
    let leading_zeros = (-amount.abs().log10().floor()).max(0.0) as usize;
    let min_decimals = leading_zeros.saturating_add(1).max(2);
    let max_decimals = min_decimals.saturating_add(PER_MILLION_EXTRA_DECIMALS);

    for decimals in min_decimals..=max_decimals {
        let rendered = format!("{:.*}", decimals, amount);
        let Ok(parsed) = rendered.parse::<f64>() else {
            continue;
        };
        // Sheet values carry the noise of their own decimal-to-binary
        // conversion (a $0.10 price arrives as 0.09999999999999999), so accept
        // the shortest rendering that is within representation error of the
        // value rather than demanding an exact round-trip.
        if (parsed - amount).abs() > f64::EPSILON * amount.abs().max(1.0) {
            continue;
        }
        // Escalation overshoots on values that stop early ($0.0028 is reached
        // at five decimals and renders "0.00280"), so drop the zeros it added.
        // The decimal point stops the trim, so this cannot eat the integer
        // part of a round number like "100.00".
        let trimmed_zeros = rendered.len() - rendered.trim_end_matches('0').len();
        let kept = decimals.saturating_sub(trimmed_zeros).max(2);
        return format!("{:.*}", kept, amount);
    }

    // Smaller than the ceiling can round-trip. `max_decimals` still clears
    // `leading_zeros`, so the price is visible even here.
    format!("{:.*}", max_decimals, amount)
}

fn format_currency(n: f64) -> String {
    format!("${:.2}", n)
}

/// Blended cost per 1M tokens for a report row. A positive rate that `{:.2}`
/// would round to `$0.00` renders as `<$0.01/M` instead: the report tables are
/// fixed-width, so the honest alternative to a lost digit is a bound, not the
/// escalating decimals [`format_per_million`] uses for published sheet prices.
fn format_cost_per_million(cost: f64, total_tokens: i64) -> String {
    if total_tokens <= 0 || !cost.is_finite() || cost < 0.0 {
        return "—".to_string();
    }
    let cost_per_m = cost * 1_000_000.0 / total_tokens as f64;
    if !cost_per_m.is_finite() {
        "—".to_string()
    } else if cost > 0.0 && cost_per_m < 0.01 {
        "<$0.01/M".to_string()
    } else {
        format!("${:.2}/M", cost_per_m)
    }
}

fn format_ms_per_1k(ms_per_1k_tokens: Option<f64>) -> String {
    let Some(value) = ms_per_1k_tokens else {
        return "—".to_string();
    };
    if !value.is_finite() || value <= 0.0 {
        "—".to_string()
    } else if value >= 1000.0 {
        format!("{:.1}s", value / 1000.0)
    } else {
        format!("{:.0}ms", value)
    }
}

/// Saturating sum of the four billable token buckets (input/output/cache
/// read/cache write) used throughout the display layer for per-row and
/// grand-total token counts. tokscale-core saturates these fields at the
/// per-message and per-entry level (see `TokenBreakdown::total` and
/// `model_report_token_totals`), so a corrupt/misbehaving source can
/// legitimately clamp a bucket to `i64::MAX`; combining up to four such
/// buckets with plain `+` can then overflow (debug panic / release wrap).
/// `saturating_add` keeps this fold a no-op for real token counts and only
/// changes behavior in that already-degraded case.
fn saturating_token_total(input: i64, output: i64, cache_read: i64, cache_write: i64) -> i64 {
    input
        .saturating_add(output)
        .saturating_add(cache_read)
        .saturating_add(cache_write)
}

/// Sum every monthly token field (input, output, cache read, cache write, and
/// reasoning) across usage entries with saturating_add. `MonthlyReportV2`
/// (unlike `ModelReport`) doesn't carry precomputed grand totals, so the display
/// layer aggregates `report.entries` itself; a saturating fold keeps that
/// aggregation safe against clamped (i64::MAX) entry buckets.
fn monthly_token_field_totals(
    entries: &[tokscale_core::MonthlyUsageV2],
) -> (i64, i64, i64, i64, i64) {
    entries.iter().fold(
        (0, 0, 0, 0, 0),
        |(input, output, cache_read, cache_write, reasoning), entry| {
            (
                input.saturating_add(entry.input),
                output.saturating_add(entry.output),
                cache_read.saturating_add(entry.cache_read),
                cache_write.saturating_add(entry.cache_write),
                reasoning.saturating_add(entry.reasoning),
            )
        },
    )
}

fn model_entry_total_tokens(entry: &tokscale_core::ModelUsage) -> i64 {
    // saturating_add (mirrors tokscale_core::TokenBreakdown::total) so a
    // clamped (i64::MAX) bucket from a corrupt source can't overflow the
    // per-entry sum.
    entry
        .input
        .max(0)
        .saturating_add(entry.output.max(0))
        .saturating_add(entry.cache_read.max(0))
        .saturating_add(entry.cache_write.max(0))
        .saturating_add(entry.reasoning.max(0))
}

fn aggregate_model_report(
    entries: &[tokscale_core::ModelUsage],
) -> (i64, tokscale_core::ModelPerformance) {
    let mut total_tokens = 0i64;
    let mut performance = tokscale_core::ModelPerformance::default();
    for entry in entries {
        total_tokens = total_tokens.saturating_add(model_entry_total_tokens(entry));
        performance.total_duration_ms = performance
            .total_duration_ms
            .saturating_add(entry.performance.total_duration_ms);
        performance.timed_tokens = performance
            .timed_tokens
            .saturating_add(entry.performance.timed_tokens);
        performance.sample_count = performance
            .sample_count
            .saturating_add(entry.performance.sample_count);
    }
    performance.finalize(total_tokens);
    (total_tokens, performance)
}

/// Format a URL as an OSC 8 clickable hyperlink for supported terminals.
/// Falls back to plain URL text when stdout is not a terminal.
fn osc8_link(url: &str) -> String {
    if std::io::stdout().is_terminal() {
        format!("\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\", url, url)
    } else {
        url.to_string()
    }
}
/// Format text as an OSC 8 clickable hyperlink with custom display text.
/// Falls back to plain display text when stdout is not a terminal.
fn osc8_link_with_text(url: &str, text: &str) -> String {
    if std::io::stdout().is_terminal() {
        format!("\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\", url, text)
    } else {
        text.to_string()
    }
}

fn dim_borders(table_str: &str) -> String {
    let border_chars: &[char] = &['┌', '─', '┬', '┐', '│', '├', '┼', '┤', '└', '┴', '┘'];
    let mut result = String::with_capacity(table_str.len() * 2);

    for ch in table_str.chars() {
        if border_chars.contains(&ch) {
            result.push_str("\x1b[90m");
            result.push(ch);
            result.push_str("\x1b[0m");
        } else {
            result.push(ch);
        }
    }

    result
}

fn format_model_name(model: &str) -> String {
    let name = model.strip_prefix("claude-").unwrap_or(model);
    if name.len() > 9 {
        let potential_date = &name[name.len() - 8..];
        if potential_date.chars().all(|c| c.is_ascii_digit())
            && name.as_bytes()[name.len() - 9] == b'-'
        {
            return name[..name.len() - 9].to_string();
        }
    }
    name.to_string()
}

fn capitalize_client(client: &str) -> String {
    tokscale_core::ClientId::from_str(client)
        .map(|client_id| client_id.display_name().to_string())
        .unwrap_or_else(|| match client {
            // 9Router is a gjc-compatible source alias, not a separately
            // scannable client, so it intentionally remains outside ClientDef.
            "9router" => "9Router".to_string(),
            "synthetic" => "Synthetic".to_string(),
            other => other.to_string(),
        })
}

fn run_clients_command(json: bool, home_dir: Option<String>) -> Result<()> {
    use tokscale_core::{
        built_in_extra_scan_paths_for, extra_scan_paths_for, parse_local_clients,
        sessions::codex::CODEX_HEADLESS_AGENT, ClientId, LocalParseOptions,
    };

    let explicit_home_dir = home_dir;
    let use_env_roots = use_env_roots(&explicit_home_dir);
    let scanner_settings = tui::settings::load_scanner_settings_for_home(&explicit_home_dir);
    let home_dir = explicit_home_dir
        .map(PathBuf::from)
        .or_else(crate::paths::home_dir)
        .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?;
    let home_dir_str = home_dir.to_string_lossy().to_string();

    let parsed = parse_local_clients(LocalParseOptions {
        home_dir: Some(home_dir_str.clone()),
        use_env_roots,
        clients: Some(
            ClientId::iter()
                .filter(|client| client.parse_local())
                .map(|client| client.as_str().to_string())
                .collect(),
        ),
        since: None,
        until: None,
        year: None,
        scanner_settings: scanner_settings.clone(),
    })
    .map_err(|e| anyhow::anyhow!(e))?;

    let headless_roots =
        tokscale_core::scanner::headless_roots_with_env_strategy(&home_dir_str, use_env_roots);
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ClientRow {
        client: String,
        label: String,
        sessions_path: String,
        sessions_path_exists: bool,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        additional_paths: Vec<AdditionalPath>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        legacy_paths: Vec<LegacyPath>,
        message_count: i32,
        headless_supported: bool,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        headless_paths: Vec<HeadlessPath>,
        headless_message_count: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        exporter_status: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        extra_paths: Vec<ExtraPath>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        diagnostics: Vec<client_diagnostics::ClientDiagnostic>,
    }

    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct AdditionalPath {
        path: String,
        exists: bool,
    }

    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyPath {
        path: String,
        exists: bool,
    }

    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct HeadlessPath {
        path: String,
        exists: bool,
    }

    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ExtraPath {
        path: String,
        exists: bool,
        source: String,
    }

    let all_clients: std::collections::HashSet<ClientId> = ClientId::iter().collect();
    let extra_dirs: Vec<(ClientId, String)> = if use_env_roots {
        let extra_dirs_val = std::env::var("TOKSCALE_EXTRA_DIRS").unwrap_or_default();
        tokscale_core::parse_extra_dirs(&extra_dirs_val, &all_clients)
    } else {
        Vec::new()
    };
    let built_in_extra_paths =
        built_in_extra_scan_paths_for(&home_dir_str, &all_clients, use_env_roots);
    let settings_extra_dirs = extra_scan_paths_for(&scanner_settings, &all_clients);
    let copilot_exporter_path =
        tokscale_core::copilot_exporter_path_with_env_strategy(use_env_roots);

    let clients: Vec<ClientRow> = ClientId::iter()
        .map(|client| {
            let prime_agent_roots = (client == ClientId::PrimeAgent).then(|| {
                tokscale_core::scanner::prime_agent_session_roots_with_env_strategy(
                    &home_dir_str,
                    use_env_roots,
                )
            });
            let sessions_path = prime_agent_roots
                .as_ref()
                .map(|roots| roots[0].to_string_lossy().into_owned())
                .unwrap_or_else(|| {
                    client
                        .data()
                        .resolve_path_with_env_strategy(&home_dir_str, use_env_roots)
                });
            let sessions_path_exists = Path::new(&sessions_path).exists();
            let mut additional_paths: Vec<AdditionalPath> = built_in_extra_paths
                .iter()
                .filter(|(c, _)| *c == client)
                .map(|(_, path)| AdditionalPath {
                    path: path.to_string_lossy().to_string(),
                    exists: path.exists(),
                })
                .collect();
            if let Some(roots) = &prime_agent_roots {
                additional_paths.push(AdditionalPath {
                    path: roots[1].to_string_lossy().into_owned(),
                    exists: roots[1].exists(),
                });
            }
            if client == ClientId::OpenCode {
                for db_path in tokscale_core::scanner::discover_all_opencode_dbs(
                    &home_dir_str,
                    use_env_roots,
                    &scanner_settings.opencode_db_paths,
                ) {
                    let path_str = db_path.to_string_lossy().to_string();
                    if path_str != sessions_path
                        && !additional_paths.iter().any(|p| p.path == path_str)
                    {
                        additional_paths.push(AdditionalPath {
                            path: path_str,
                            exists: db_path.exists(),
                        });
                    }
                }
            }
            if client == ClientId::Copilot {
                let copilot_home = client
                    .data()
                    .root
                    .resolve_with_env_strategy(&home_dir_str, use_env_roots);
                for relative in ["session-state", "session-store.db", "data.db"] {
                    let path = Path::new(&copilot_home).join(relative);
                    additional_paths.push(AdditionalPath {
                        path: path.to_string_lossy().into_owned(),
                        exists: path.exists(),
                    });
                }
            }
            if client == ClientId::Zcode {
                let path = home_dir.join(".zcode/cli/db/db.sqlite");
                additional_paths.push(AdditionalPath {
                    path: path.to_string_lossy().to_string(),
                    exists: path.exists(),
                });
            }
            if client == ClientId::Grok {
                let canonical_or_self =
                    |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
                let mut seen_grok_paths = std::collections::HashSet::new();
                seen_grok_paths.insert(canonical_or_self(Path::new(&sessions_path)));
                if let Some(grok_home) = Path::new(&sessions_path).parent() {
                    let agent_host_sessions = grok_home.join("agent-host").join("sessions");
                    seen_grok_paths.insert(canonical_or_self(&agent_host_sessions));
                    additional_paths.push(AdditionalPath {
                        path: agent_host_sessions.to_string_lossy().to_string(),
                        exists: agent_host_sessions.is_dir(),
                    });
                }
                let extra_grok_roots: Vec<std::path::PathBuf> = settings_extra_dirs
                    .iter()
                    .filter(|(c, _)| *c == ClientId::Grok)
                    .map(|(_, path)| path.clone())
                    .chain(
                        extra_dirs
                            .iter()
                            .filter(|(c, _)| *c == ClientId::Grok)
                            .map(|(_, path)| std::path::PathBuf::from(path)),
                    )
                    .collect();
                for root in &extra_grok_roots {
                    seen_grok_paths.insert(canonical_or_self(root));
                }
                for root in &extra_grok_roots {
                    let grok_home = tokscale_core::scanner::grok_home_from_scan_root(root);
                    let candidate = grok_home.join("agent-host").join("sessions");
                    if !candidate.is_dir() {
                        continue;
                    }
                    let canonical_candidate = canonical_or_self(&candidate);
                    if !tokscale_core::scanner::grok_extra_root_scans_agent_host_sessions(
                        root, &grok_home,
                    ) {
                        continue;
                    }
                    if seen_grok_paths.insert(canonical_candidate) {
                        additional_paths.push(AdditionalPath {
                            path: candidate.to_string_lossy().to_string(),
                            exists: true,
                        });
                    }
                }
            }
            if client == ClientId::OpenClaw {
                // Current OpenClaw keeps live transcripts in per-agent
                // SQLite stores beside the legacy JSONL session dirs.
                // List them from every agents root the scanner ingests:
                // the default root, the legacy rebrand roots, and the
                // configured extra roots.
                let mut openclaw_roots: Vec<std::path::PathBuf> =
                    vec![std::path::PathBuf::from(&sessions_path)];
                openclaw_roots.extend(
                    [".clawdbot/agents", ".moltbot/agents", ".moldbot/agents"]
                        .iter()
                        .map(|relative| home_dir.join(relative)),
                );
                openclaw_roots.extend(
                    settings_extra_dirs
                        .iter()
                        .filter(|(c, _)| *c == ClientId::OpenClaw)
                        .map(|(_, path)| path.clone()),
                );
                openclaw_roots.extend(
                    extra_dirs
                        .iter()
                        .filter(|(c, _)| *c == ClientId::OpenClaw)
                        .map(|(_, path)| std::path::PathBuf::from(path)),
                );
                let mut seen_openclaw_dbs = std::collections::HashSet::new();
                for root in openclaw_roots {
                    for db_path in tokscale_core::scanner::discover_openclaw_agent_dbs(&root) {
                        let key =
                            std::fs::canonicalize(&db_path).unwrap_or_else(|_| db_path.clone());
                        if seen_openclaw_dbs.insert(key) {
                            additional_paths.push(AdditionalPath {
                                path: db_path.to_string_lossy().to_string(),
                                exists: true,
                            });
                        }
                    }
                }
            }
            if client == ClientId::DevinCli {
                let mut devin_cli_candidates = Vec::new();
                if let Some(cli_dir) = Path::new(&sessions_path).parent() {
                    devin_cli_candidates.push(cli_dir.join("sessions"));
                }
                for root in
                    tokscale_core::scanner::devin_cli_additional_roots(&home_dir_str, use_env_roots)
                {
                    devin_cli_candidates.push(root.join("sessions"));
                    devin_cli_candidates.push(root.join("sessions.db"));
                }
                for candidate in devin_cli_candidates {
                    let path_str = candidate.to_string_lossy().to_string();
                    if path_str != sessions_path
                        && !additional_paths.iter().any(|p| p.path == path_str)
                    {
                        additional_paths.push(AdditionalPath {
                            path: path_str,
                            exists: candidate.exists(),
                        });
                    }
                }
            }
            if client == ClientId::Pi {
                for root in tokscale_core::scanner::pi_roam_roots(&home_dir_str, use_env_roots) {
                    additional_paths.push(AdditionalPath {
                        path: root.to_string_lossy().into_owned(),
                        exists: true,
                    });
                }
            }
            if client == ClientId::DevinDesktop {
                for root in tokscale_core::scanner::devin_desktop_additional_roots(
                    &home_dir_str,
                    use_env_roots,
                ) {
                    let path_str = root.to_string_lossy().to_string();
                    if path_str != sessions_path
                        && !additional_paths.iter().any(|p| p.path == path_str)
                    {
                        additional_paths.push(AdditionalPath {
                            path: path_str,
                            exists: root.exists(),
                        });
                    }
                }
            }
            let legacy_paths = if client == ClientId::OpenClaw {
                vec![
                    LegacyPath {
                        path: home_dir
                            .join(".clawdbot/agents")
                            .to_string_lossy()
                            .to_string(),
                        exists: home_dir.join(".clawdbot/agents").exists(),
                    },
                    LegacyPath {
                        path: home_dir
                            .join(".moltbot/agents")
                            .to_string_lossy()
                            .to_string(),
                        exists: home_dir.join(".moltbot/agents").exists(),
                    },
                    LegacyPath {
                        path: home_dir
                            .join(".moldbot/agents")
                            .to_string_lossy()
                            .to_string(),
                        exists: home_dir.join(".moldbot/agents").exists(),
                    },
                ]
            } else {
                vec![]
            };
            let (headless_supported, headless_paths, headless_message_count) =
                if client.supports_headless() {
                    (
                        true,
                        headless_roots
                            .iter()
                            .map(|root| {
                                let path = root.join(client.as_str());
                                HeadlessPath {
                                    path: path.to_string_lossy().to_string(),
                                    exists: path.exists(),
                                }
                            })
                            .collect(),
                        parsed
                            .messages
                            .iter()
                            .filter(|message| {
                                matches!(
                                    message.agent.as_deref(),
                                    Some("headless" | CODEX_HEADLESS_AGENT)
                                ) && message.client == client.as_str()
                            })
                            .count() as i32,
                    )
                } else {
                    (false, vec![], 0)
                };

            let label = match client {
                ClientId::Claude => "Claude Code",
                ClientId::Codex => "Codex CLI",
                ClientId::Copilot => "Copilot CLI",
                ClientId::Gemini => "Gemini CLI",
                ClientId::Cursor => "Cursor IDE",
                ClientId::Kimi => "Kimi CLI",
                ClientId::AntigravityCli => "Antigravity CLI",
                ClientId::AntigravityExtension => "Antigravity IDE Extension",
                _ => client_ui::display_name(client),
            }
            .to_string();

            let mut extra_paths: Vec<ExtraPath> = settings_extra_dirs
                .iter()
                .filter(|(c, _)| *c == client)
                .map(|(_, path)| ExtraPath {
                    path: path.to_string_lossy().to_string(),
                    exists: path.exists(),
                    source: "settings".to_string(),
                })
                .collect();
            extra_paths.extend(
                extra_dirs
                    .iter()
                    .filter(|(c, _)| *c == client)
                    .map(|(_, path)| ExtraPath {
                        path: path.clone(),
                        exists: Path::new(path).exists(),
                        source: "env".to_string(),
                    }),
            );

            let diagnostics =
                client_diagnostics::diagnostics_for_clients_row(client, &home_dir, use_env_roots);

            ClientRow {
                client: client.as_str().to_string(),
                label,
                sessions_path,
                sessions_path_exists,
                additional_paths,
                legacy_paths,
                message_count: parsed.counts.get(client),
                headless_supported,
                headless_paths,
                headless_message_count,
                exporter_status: (client == ClientId::Copilot && copilot_exporter_path.is_some())
                    .then(|| "configured".to_string()),
                extra_paths,
                diagnostics,
            }
        })
        .collect();

    if json {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Output {
            headless_roots: Vec<String>,
            clients: Vec<ClientRow>,
            note: String,
        }

        let output = Output {
            headless_roots: headless_roots
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
            clients,
            note: "Headless capture is supported for Codex CLI and MiniMax Code.".to_string(),
        };

        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        use colored::Colorize;

        println!("\n  {}", "Local clients & session counts".cyan());
        println!(
            "  {}",
            format!(
                "Headless roots: {}",
                headless_roots
                    .iter()
                    .map(|p| p.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .bright_black()
        );
        println!();

        for row in clients {
            println!("  {}", row.label.white());
            println!(
                "  {}",
                format!(
                    "sessions: {}",
                    describe_path_for_home(&row.sessions_path, row.sessions_path_exists, &home_dir)
                )
                .bright_black()
            );

            if !row.additional_paths.is_empty() {
                let additional_desc: Vec<String> = row
                    .additional_paths
                    .iter()
                    .map(|ap| describe_path_for_home(&ap.path, ap.exists, &home_dir))
                    .collect();
                println!(
                    "  {}",
                    format!("additional: {}", additional_desc.join(", ")).bright_black()
                );
            }

            if !row.legacy_paths.is_empty() {
                let legacy_desc: Vec<String> = row
                    .legacy_paths
                    .iter()
                    .map(|lp| describe_path_for_home(&lp.path, lp.exists, &home_dir))
                    .collect();
                println!(
                    "  {}",
                    format!("legacy: {}", legacy_desc.join(", ")).bright_black()
                );
            }

            if !row.extra_paths.is_empty() {
                let settings_desc: Vec<String> = row
                    .extra_paths
                    .iter()
                    .filter(|ep| ep.source == "settings")
                    .map(|ep| describe_path_for_home(&ep.path, ep.exists, &home_dir))
                    .collect();
                if !settings_desc.is_empty() {
                    println!(
                        "  {}",
                        format!("extra (settings): {}", settings_desc.join(", ")).bright_black()
                    );
                }

                let env_desc: Vec<String> = row
                    .extra_paths
                    .iter()
                    .filter(|ep| ep.source == "env")
                    .map(|ep| describe_path_for_home(&ep.path, ep.exists, &home_dir))
                    .collect();
                if !env_desc.is_empty() {
                    println!(
                        "  {}",
                        format!("extra (env): {}", env_desc.join(", ")).bright_black()
                    );
                }
            }

            if let Some(exporter_status) = row.exporter_status.as_ref() {
                println!(
                    "  {}",
                    format!("exporter: {}", exporter_status).bright_black()
                );
            }

            if row.headless_supported {
                let headless_desc: Vec<String> = row
                    .headless_paths
                    .iter()
                    .map(|hp| describe_path_for_home(&hp.path, hp.exists, &home_dir))
                    .collect();
                println!(
                    "  {}",
                    format!("headless: {}", headless_desc.join(", ")).bright_black()
                );
                println!(
                    "  {}",
                    format!(
                        "messages: {} (headless: {})",
                        format_number(row.message_count),
                        format_number(row.headless_message_count)
                    )
                    .bright_black()
                );
            } else {
                println!(
                    "  {}",
                    format!("messages: {}", format_number(row.message_count)).bright_black()
                );
            }

            for diagnostic in &row.diagnostics {
                println!(
                    "  {}",
                    format!("{}: {}", diagnostic.severity, diagnostic.message)
                        .color(client_diagnostics::severity_color(diagnostic.severity))
                );
                println!("  {}", diagnostic.help.bright_black());
            }

            println!();
        }

        println!(
            "  {}",
            "Note: Headless capture is supported for Codex CLI and MiniMax Code.".bright_black()
        );
        println!();
    }

    Ok(())
}

fn get_headless_roots(home_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();

    if let Ok(env_dir) = std::env::var("TOKSCALE_HEADLESS_DIR") {
        roots.push(PathBuf::from(env_dir));
    } else {
        roots.push(home_dir.join(".config/tokscale/headless"));

        #[cfg(target_os = "macos")]
        {
            roots.push(home_dir.join("Library/Application Support/tokscale/headless"));
        }
    }

    roots
}

fn describe_path_for_home(path: &str, exists: bool, home: &Path) -> String {
    let path_display = path.replace(&home.to_string_lossy().to_string(), "~");
    if exists {
        format!("{} ✓", path_display)
    } else {
        format!("{} ✗", path_display)
    }
}

fn format_number(n: i32) -> String {
    // Switch to millions where `{:.1}` would round the thousands up to "1000.0K".
    if n >= 999_950 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelTokenBreakdownJson {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cache_write_1h: i64,
    reasoning: i64,
}

impl From<tokscale_core::TokenBreakdown> for ModelTokenBreakdownJson {
    fn from(tokens: tokscale_core::TokenBreakdown) -> Self {
        Self {
            input: tokens.input,
            output: tokens.output,
            cache_read: tokens.cache_read,
            cache_write: tokens.cache_write,
            cache_write_1h: tokens.cache_write_1h,
            reasoning: tokens.reasoning,
        }
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsTokenBreakdown {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsSourceContribution {
    client: String,
    model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_id: Option<String>,
    tokens: TsTokenBreakdown,
    cost: f64,
    messages: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_provenance: Option<tokscale_core::CostProvenance>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsDailyTotals {
    tokens: i64,
    cost: f64,
    messages: i32,
    /// Absent means complete for compatibility with servers and clients that
    /// predate #1044. Only incomplete days pay a wire-format cost.
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_is_complete: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_provenance: Option<tokscale_core::CostProvenance>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsDailyContribution {
    date: String,
    totals: TsDailyTotals,
    intensity: u8,
    token_breakdown: TsTokenBreakdown,
    clients: Vec<TsSourceContribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_time_ms: Option<i64>,
}

#[derive(serde::Serialize)]
struct DateRange {
    start: String,
    end: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsYearSummary {
    year: String,
    total_tokens: i64,
    total_cost: f64,
    range: DateRange,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_provenance: Option<tokscale_core::CostProvenance>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsDataSummary {
    total_tokens: i64,
    total_cost: f64,
    total_days: i32,
    active_days: i32,
    average_per_day: f64,
    max_cost_in_single_day: f64,
    clients: Vec<String>,
    models: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_provenance: Option<tokscale_core::CostProvenance>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsExportMeta {
    generated_at: String,
    version: String,
    date_range: DateRange,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsSubmitDevice {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsTimeMetrics {
    total_active_time_ms: i64,
    longest_continuous_ms: i64,
    max_concurrent_sessions: u32,
    session_count: u32,
}

const SUBMISSION_PARSER_VERSION: u32 = 1;
// v3 removes proved reasoning/output overlap from native Copilot CLI records.
// The receiver applies a matching recount only when switching a v2 device.
const COPILOT_SUBMISSION_PARSER_VERSION: u32 = 3;
// Amp v2 moves existing exported messages from synthesized creation-time dates
// to the server-provided usage timestamp. The receiver replaces the complete
// Amp daily layout at this generation, preserving lifetime totals.
const AMP_SUBMISSION_PARSER_VERSION: u32 = 2;
// Goose v2 dates each recorded call by its usage-ledger timestamp instead of
// the session's creation day. Tokens only move between days, so the receiver
// replaces the complete Goose daily layout at this generation.
const GOOSE_SUBMISSION_PARSER_VERSION: u32 = 2;
// The receiver admits the MiMo CLI/desktop split atomically only when both
// selected surfaces declare this generation and cover the credited history.
// This is a submission contract, independent of the on-disk parser cache version.
const MICODE_SUBMISSION_PARSER_VERSION: u32 = 2;
// Devin CLI generation 2 deduplicates `message_nodes` rows by request_id
// instead of row_id (ea4dd97e, parser cache v3->v4). That generation counts
// the same history strictly LOWER, which no monotonic receiver ledger can
// follow on its own. The scan therefore also ships a per-day recount proof
// (`TsScanScope::recount_proofs`) built from the same rows, and the receiver
// subtracts only the proven over-count from its stored cells. The receiver
// accepts generation 1 only until a device starts this transition, then
// freezes every older submit.
const DEVIN_CLI_SUBMISSION_PARSER_VERSION: u32 = 2;
/// Cursor generation 2 collapses repeated `usageEventId` snapshots (and the
/// matching legacy id-less row) once per cache file. The raw rows remain in the
/// parser cache so the scan can ship the same per-day recount proof used for
/// Devin CLI; generation 1 stays accepted only until a device transitions.
const CURSOR_SUBMISSION_PARSER_VERSION: u32 = 2;
/// Antigravity generation 2 reads the usage fields the way the provider
/// defines them: the model enum is no longer added to input, response and
/// thinking output are no longer swapped, and cache writes are counted
/// (parser cache v1->v2 for all three sources). It counts the same history
/// differently, so the scan ships a per-day recount proof for the family and
/// the receiver (`planAntigravityTransition`) applies it at the one submit
/// that moves a device to this generation. Generation 1 stays accepted only
/// until then.
const ANTIGRAVITY_SUBMISSION_PARSER_VERSION: u32 = 2;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsRecountProofCell {
    tokens: TsTokenBreakdown,
    cost: f64,
    messages: i32,
}

impl From<&tokscale_core::RecountProofCell> for TsRecountProofCell {
    fn from(cell: &tokscale_core::RecountProofCell) -> Self {
        Self {
            tokens: TsTokenBreakdown {
                input: cell.tokens.input,
                output: cell.tokens.output,
                cache_read: cell.tokens.cache_read,
                cache_write: cell.tokens.cache_write,
                reasoning: cell.tokens.reasoning,
            },
            cost: cell.cost,
            messages: cell.messages,
        }
    }
}

/// What the previous and the declared parser generation count for one
/// (day, model) cell from the same local rows. See `recount_proofs` below.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsRecountProofEntry {
    previous: TsRecountProofCell,
    corrected: TsRecountProofCell,
}

/// `client -> date -> model id -> proof`.
type TsRecountProofs = std::collections::BTreeMap<
    String,
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, TsRecountProofEntry>>,
>;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsScanScope {
    parser_versions: std::collections::BTreeMap<String, u32>,
    full_history: bool,
    full_history_clients: Vec<String>,
    /// Clients a date-bounded scan read in full for every day it dates
    /// (`COMPLETE_DAY_SUBMIT_CLIENTS`). Empty on a full-history scan, whose
    /// `full_history_clients` already cover every day.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    complete_day_clients: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retention_floors: Option<std::collections::BTreeMap<String, String>>,
    /// Per-day correction evidence for clients whose declared generation
    /// counts the same history LOWER than the one the receiver may have
    /// stored (Devin CLI request dedup and Cursor event-snapshot collapse). A
    /// generation number alone only proves identity. This proves how much the
    /// older generation over-counted each cell from the exact rows that built
    /// this snapshot, so
    /// the receiver subtracts that difference instead of replacing the cell.
    /// Only sent for clients carrying full-history authority.
    #[serde(skip_serializing_if = "Option::is_none")]
    recount_proofs: Option<TsRecountProofs>,
}

/// Strip full-history and complete-day authority from clients whose history
/// this scan could only partially read.
///
/// `full_history` so far meant "no date filter was passed". A client whose
/// session sources partly failed to open satisfies that and still reports less
/// than it has, and on the receiver a full-history snapshot is what may
/// rewrite or re-baseline stored history. Withholding the declaration keeps
/// those stored rows untouched until a later scan reads everything.
fn withhold_coverage_for_clients(
    scope: &mut TsScanScope,
    incomplete_clients: &std::collections::BTreeSet<String>,
) {
    if incomplete_clients.is_empty() {
        return;
    }
    let declared = scope.parser_versions.len();
    scope
        .full_history_clients
        .retain(|client| !incomplete_clients.contains(client));
    scope
        .complete_day_clients
        .retain(|client| !incomplete_clients.contains(client));
    if let Some(proofs) = &mut scope.recount_proofs {
        for client in incomplete_clients {
            proofs.remove(client);
        }
    }
    scope.full_history = scope.full_history && scope.full_history_clients.len() == declared;
}

/// Clients whose discovered session sources were not all readable.
fn incompletely_read_clients(
    source_reads: &std::collections::BTreeMap<String, tokscale_core::SourceReadSummary>,
) -> std::collections::BTreeSet<String> {
    source_reads
        .iter()
        .filter(|(_, summary)| !summary.complete())
        .map(|(client, _)| client.clone())
        .collect()
}

/// True when the corrected side of one proof cell is empty: the previous
/// generation counted rows that this generation drops entirely, so the
/// submission has no contribution for this (day, model) cell.
fn recount_proof_cell_is_all_duplicates(entry: &tokscale_core::RecountProofEntry) -> bool {
    let tokens = &entry.corrected.tokens;
    tokens.input == 0
        && tokens.output == 0
        && tokens.cache_read == 0
        && tokens.cache_write == 0
        && tokens.cache_write_1h == 0
        && tokens.reasoning == 0
        && entry.corrected.cost == 0.0
        && entry.corrected.messages == 0
}

/// Recount proofs for the clients that carry full-history authority in
/// `scope`, limited to the (day, model) cells the submission actually carries
/// plus cells whose every row the corrected generation drops. The latter have
/// no contribution to submit, yet their stored over-count is exactly what the
/// proof exists to heal. Filtering at model granularity also removes a
/// tokenless-cost row that submission excluded from a day where another model
/// still has usage.
fn submission_recount_proofs(
    graph: &tokscale_core::GraphResultV2,
    scope: &TsScanScope,
) -> Option<TsRecountProofs> {
    let mut proofs = TsRecountProofs::new();
    for (client, proof) in &graph.recount_proofs {
        if !scope.full_history && !scope.full_history_clients.iter().any(|c| c == client) {
            continue;
        }
        let submitted_cells: std::collections::BTreeSet<(&str, &str)> = graph
            .contributions
            .iter()
            .flat_map(|day| {
                day.clients
                    .iter()
                    .filter(|submission| &submission.client == client)
                    .map(|submission| (day.date.as_str(), submission.model_id.as_str()))
            })
            .collect();
        let days: std::collections::BTreeMap<_, _> = proof
            .iter()
            .filter_map(|(date, models)| {
                let models: std::collections::BTreeMap<_, _> = models
                    .iter()
                    .filter(|(model_id, entry)| {
                        submitted_cells.contains(&(date.as_str(), model_id.as_str()))
                            || recount_proof_cell_is_all_duplicates(entry)
                    })
                    .map(|(model_id, entry)| {
                        (
                            model_id.clone(),
                            TsRecountProofEntry {
                                previous: (&entry.previous).into(),
                                corrected: (&entry.corrected).into(),
                            },
                        )
                    })
                    .collect();
                (!models.is_empty()).then_some((date.clone(), models))
            })
            .collect();
        if !days.is_empty() {
            proofs.insert(client.clone(), days);
        }
    }
    (!proofs.is_empty()).then_some(proofs)
}

/// Submission-level provenance (#888): history recovered from an aggregate
/// export rather than scanned from local session files. The server stamps it
/// on every client row it writes and flags the profile as including imported
/// history.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsSubmissionProvenance {
    origin: &'static str,
    importer: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TsTokenContributionData {
    meta: TsExportMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<TsSubmitDevice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scan_scope: Option<TsScanScope>,
    summary: TsDataSummary,
    years: Vec<TsYearSummary>,
    contributions: Vec<TsDailyContribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_metrics: Option<TsTimeMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_servers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provenance: Option<TsSubmissionProvenance>,
}

fn to_ts_token_contribution_data(
    graph: &tokscale_core::GraphResultV2,
    device: Option<&device::SubmitDevice>,
    scan_scope: Option<TsScanScope>,
) -> TsTokenContributionData {
    let scan_scope = scan_scope.map(|mut scope| {
        if scope.full_history || !scope.full_history_clients.is_empty() {
            let mut floors = std::collections::BTreeMap::new();
            for d in &graph.contributions {
                for s in &d.clients {
                    if !scope.full_history
                        && !scope.full_history_clients.iter().any(|c| c == &s.client)
                    {
                        continue;
                    }
                    floors
                        .entry(s.client.clone())
                        .and_modify(|earliest: &mut String| {
                            if d.date < *earliest {
                                *earliest = d.date.clone();
                            }
                        })
                        .or_insert_with(|| d.date.clone());
                }
            }
            if !floors.is_empty() {
                scope.retention_floors = Some(floors);
            }
        }
        scope.recount_proofs = submission_recount_proofs(graph, &scope);
        scope
    });
    TsTokenContributionData {
        meta: TsExportMeta {
            generated_at: graph.meta.generated_at.clone(),
            version: graph.meta.version.clone(),
            date_range: DateRange {
                start: graph.meta.date_range_start.clone(),
                end: graph.meta.date_range_end.clone(),
            },
        },
        device: device.map(|d| TsSubmitDevice {
            id: d.id.clone(),
            name: d.name.clone(),
        }),
        scan_scope,
        summary: TsDataSummary {
            total_tokens: graph.summary.total_tokens,
            total_cost: graph.summary.total_cost,
            total_days: graph.summary.total_days,
            active_days: graph.summary.active_days,
            average_per_day: graph.summary.average_per_day,
            max_cost_in_single_day: graph.summary.max_cost_in_single_day,
            clients: graph.summary.clients.clone(),
            models: graph.summary.models.clone(),
            cost_provenance: graph.summary.cost_provenance,
        },
        years: graph
            .years
            .iter()
            .map(|y| TsYearSummary {
                year: y.year.clone(),
                total_tokens: y.total_tokens,
                total_cost: y.total_cost,
                range: DateRange {
                    start: y.range_start.clone(),
                    end: y.range_end.clone(),
                },
                cost_provenance: y.cost_provenance,
            })
            .collect(),
        contributions: graph
            .contributions
            .iter()
            .map(|d| TsDailyContribution {
                date: d.date.clone(),
                totals: TsDailyTotals {
                    tokens: d.totals.tokens,
                    cost: d.totals.cost,
                    messages: d.totals.messages,
                    cost_is_complete: graph
                        .incomplete_cost_dates
                        .contains(&d.date)
                        .then_some(false),
                    cost_provenance: d.totals.cost_provenance,
                },
                intensity: d.intensity,
                token_breakdown: TsTokenBreakdown {
                    input: d.token_breakdown.input,
                    output: d.token_breakdown.output,
                    cache_read: d.token_breakdown.cache_read,
                    cache_write: d.token_breakdown.cache_write,
                    reasoning: d.token_breakdown.reasoning,
                },
                clients: d
                    .clients
                    .iter()
                    .map(|s| TsSourceContribution {
                        client: s.client.clone(),
                        model_id: s.model_id.clone(),
                        provider_id: if s.provider_id.is_empty() {
                            None
                        } else {
                            Some(s.provider_id.clone())
                        },
                        tokens: TsTokenBreakdown {
                            input: s.tokens.input,
                            output: s.tokens.output,
                            cache_read: s.tokens.cache_read,
                            cache_write: s.tokens.cache_write,
                            reasoning: s.tokens.reasoning,
                        },
                        cost: s.cost,
                        messages: s.messages,
                        cost_provenance: s.cost_provenance,
                    })
                    .collect(),
                active_time_ms: d.active_time_ms,
            })
            .collect(),
        time_metrics: graph.time_metrics.as_ref().map(|tm| TsTimeMetrics {
            total_active_time_ms: tm.total_active_time_ms,
            longest_continuous_ms: tm.longest_continuous_ms,
            max_concurrent_sessions: tm.max_concurrent_sessions,
            session_count: tm.session_count,
        }),
        mcp_servers: {
            let servers = tokscale_core::mcp::discover_mcp_server_names(None);
            if servers.is_empty() {
                None
            } else {
                Some(servers)
            }
        },
        provenance: None,
    }
}

/// Atomic source families: the receiver advances them only when every member
/// arrives in the same snapshot (see MICODE_FAMILY/ANTIGRAVITY_FAMILY in
/// packages/frontend/src/lib/db/parserHighWater.ts).
const MICODE_FAMILY: &[&str] = &["micode", "micode-desktop"];
const ANTIGRAVITY_FAMILY: &[&str] = &["antigravity", "antigravity-cli", "antigravity-extension"];

/// Clients a date-filtered submit still ships complete. The receiver freezes
/// every versioned parser and atomic source family without full-history
/// authority, so letting `since`/`until`/`year` scope them would discard
/// their usage outright instead of narrowing it. Amp additionally needs a
/// complete thread export before any snapshot of it can claim full coverage.
/// An atomic-family member is exempted only when the whole family was
/// selected — otherwise the family plan freezes anyway and the exemption
/// would bypass the requested date bound without advancing anything.
fn full_history_exempt_clients<'a>(
    clients: &'a [String],
    amp_full_history_safe: bool,
) -> impl Iterator<Item = String> + 'a {
    let family_complete = |client: &str| {
        let family: &[&str] = if MICODE_FAMILY.contains(&client) {
            MICODE_FAMILY
        } else if ANTIGRAVITY_FAMILY.contains(&client) {
            ANTIGRAVITY_FAMILY
        } else {
            return true;
        };
        family
            .iter()
            .all(|member| clients.iter().any(|c| c.as_str() == *member))
    };
    clients
        .iter()
        .filter(move |client| {
            tokscale_core::FULL_HISTORY_SUBMIT_CLIENTS.contains(&client.as_str())
                && (client.as_str() != "amp" || amp_full_history_safe)
                && family_complete(client.as_str())
        })
        .cloned()
}

/// Parser identity is declared for every scanned client, even for a partial
/// date range. `full_history` is a separate capability bit: only an unbounded
/// scan can establish or advance a cumulative rollout high-water. A partial
/// scan still names the clients whose messages it ships unfiltered — their
/// snapshot semantics make a partial window unsubmittable, so the graph
/// exempts them from the date filter (see `FULL_HISTORY_SUBMIT_CLIENTS`) —
/// and the clients whose window it ships with every day complete (see
/// `COMPLETE_DAY_SUBMIT_CLIENTS`).
fn submit_scan_scope(
    clients: Option<&[String]>,
    full_history: bool,
    amp_full_history_safe: bool,
) -> Option<TsScanScope> {
    let clients = clients?;
    let parser_versions = clients
        .iter()
        .map(|client| {
            let version = match client.as_str() {
                "amp" => AMP_SUBMISSION_PARSER_VERSION,
                "antigravity" | "antigravity-cli" | "antigravity-extension" => {
                    ANTIGRAVITY_SUBMISSION_PARSER_VERSION
                }
                "copilot" => COPILOT_SUBMISSION_PARSER_VERSION,
                "cursor" => CURSOR_SUBMISSION_PARSER_VERSION,
                "devin-cli" => DEVIN_CLI_SUBMISSION_PARSER_VERSION,
                "goose" => GOOSE_SUBMISSION_PARSER_VERSION,
                "micode" | "micode-desktop" => MICODE_SUBMISSION_PARSER_VERSION,
                _ => SUBMISSION_PARSER_VERSION,
            };
            (client.clone(), version)
        })
        .collect();
    let full_history_clients: Vec<String> = if full_history {
        clients
            .iter()
            .filter(|client| match client.as_str() {
                "amp" => amp_full_history_safe,
                // Subscription is scoped to the active Droid session and
                // refreshed only over a rolling window, even with --full.
                "factory-cloud" => false,
                _ => true,
            })
            .cloned()
            .collect()
    } else {
        full_history_exempt_clients(clients, amp_full_history_safe).collect()
    };
    let complete_day_clients = if full_history {
        Vec::new()
    } else {
        clients
            .iter()
            .filter(|client| tokscale_core::COMPLETE_DAY_SUBMIT_CLIENTS.contains(&client.as_str()))
            .cloned()
            .collect()
    };
    let every_client_complete = full_history_clients.len() == clients.len();
    Some(TsScanScope {
        parser_versions,
        // Fail closed for receivers predating `fullHistoryClients`.
        full_history: full_history && every_client_complete,
        full_history_clients,
        complete_day_clients,
        retention_floors: None,
        recount_proofs: None,
    })
}

/// Names the clients a date-bounded submit ships with their whole history, so
/// a `--week` date range reaching back months reads as intended.
fn full_history_note(
    scope: Option<&TsScanScope>,
    full_history_scan: bool,
    submitted_clients: &[String],
) -> Option<String> {
    if full_history_scan {
        return None;
    }
    let names: Vec<&str> = scope?
        .full_history_clients
        .iter()
        .filter(|client| submitted_clients.contains(client))
        .map(String::as_str)
        .collect();
    (!names.is_empty()).then(|| {
        format!(
            "Full history: {} (the server counts these clients only from a complete snapshot)",
            names.join(", ")
        )
    })
}

/// Whether the post-scan tip pointing at `--client` is worth printing.
///
/// Only the client filter shortens the scan: `--since`/`--until`/`--year` are
/// `retain` predicates applied to already-parsed messages, so a date filter
/// reads and parses exactly the same files. Suggesting one would also cost
/// data — it clears `full_history` on the scan scope, and
/// `planParserHighWaterSubmission` freezes a partial snapshot for every client
/// in `SUPPORTED_VERSIONED_PARSERS` (copilot, droid, Antigravity CLI,
/// Antigravity IDE Extension, antigravity). So the tip names `--client` and
/// nothing else.
///
/// It stays quiet once the user has already passed `--client`, and under
/// autosubmit, whose stdout is the scheduler log file rather than a terminal
/// anyone is reading advice from.
fn should_suggest_client_scope_tip(
    mode: SubmitMode,
    explicit_client_filter: bool,
    full_history_scan: bool,
) -> bool {
    mode == SubmitMode::Interactive && !explicit_client_filter && full_history_scan
}

fn run_login_command(token: Option<String>) -> Result<()> {
    use tokio::runtime::Runtime;

    let rt = Runtime::new()?;
    rt.block_on(async {
        match token {
            Some(token) => auth::login_with_token(&token).await,
            None => auth::login().await,
        }
    })
}

fn run_logout_command() -> Result<()> {
    auth::logout()
}

fn run_whoami_command() -> Result<()> {
    auth::whoami()
}

fn run_qr_command(yes: bool) -> Result<()> {
    auth::show_qr(yes)
}

fn run_delete_data_command() -> Result<()> {
    use colored::Colorize;
    use std::io::{self, Write};
    use tokio::runtime::Runtime;

    let auth_token = auth::resolve_api_token().ok_or_else(|| {
        anyhow::anyhow!("Not logged in. Run `tokscale login` or set TOKSCALE_API_TOKEN.")
    })?;

    println!("\n{}", "  ⚠ Delete all submitted usage data".red().bold());
    println!("{}", "  This will permanently remove:".bright_black());
    println!("{}", "    • Leaderboard entries".bright_black());
    println!("{}", "    • Public profile stats".bright_black());
    println!("{}", "    • Daily usage history".bright_black());
    println!(
        "{}",
        "  Your account and API tokens will stay active.\n".bright_black()
    );

    print!(
        "{}",
        "  Are you sure you want to delete all submitted data? (y/N): ".white()
    );
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    if input.trim().to_lowercase() != "y" {
        println!("{}", "  Cancelled.".bright_black());
        return Ok(());
    }

    print!(
        "{}",
        "  This cannot be undone. You will lose all historical token/cost data. Continue? (y/N): "
            .white()
    );
    io::stdout().flush()?;
    input.clear();
    io::stdin().read_line(&mut input)?;
    if input.trim().to_lowercase() != "y" {
        println!("{}", "  Cancelled.".bright_black());
        return Ok(());
    }

    print!("{}", "  Type \"delete my data\" to confirm: ".white());
    io::stdout().flush()?;
    input.clear();
    io::stdin().read_line(&mut input)?;
    if input.trim().to_lowercase() != "delete my data" {
        println!("{}", "  Confirmation failed. Cancelled.".bright_black());
        return Ok(());
    }

    println!("\n{}", "  Deleting submitted data...".bright_black());

    let api_url = auth::get_api_base_url();
    let rt = Runtime::new()?;

    let response = rt.block_on(async {
        tokscale_core::http::client()
            .delete(format!("{}/api/settings/submitted-data", api_url))
            .header("Authorization", format!("Bearer {}", auth_token.token))
            .send()
            .await
    });

    match response {
        Ok(resp) => {
            let status = resp.status();
            let body: serde_json::Value =
                rt.block_on(async { resp.json().await }).unwrap_or_default();

            match interpret_delete_submitted_data_response(status, &body)? {
                DeleteSubmittedDataOutcome::Deleted(count) => {
                    println!(
                        "{}",
                        format!(
                            "  ✓ Deleted {} submission(s). Leaderboard and profile will refresh shortly.",
                            count
                        )
                        .green()
                    );
                }
                DeleteSubmittedDataOutcome::NotFound => {
                    println!("{}", "  No submitted data found for this account.".yellow());
                }
            }
        }
        Err(e) => {
            return Err(anyhow::anyhow!("Request failed: {}", e));
        }
    }

    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum DeleteSubmittedDataOutcome {
    Deleted(i64),
    NotFound,
}

fn interpret_delete_submitted_data_response(
    status: reqwest::StatusCode,
    body: &serde_json::Value,
) -> Result<DeleteSubmittedDataOutcome> {
    if status.is_success() {
        let deleted = body
            .get("deleted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let count = body
            .get("deletedSubmissions")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        if deleted {
            Ok(DeleteSubmittedDataOutcome::Deleted(count))
        } else {
            Ok(DeleteSubmittedDataOutcome::NotFound)
        }
    } else {
        let err = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown error");
        Err(anyhow::anyhow!("Failed ({}): {}", status, err))
    }
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct StarCache {
    #[serde(default)]
    username: String,
    #[serde(default)]
    has_starred: bool,
    #[serde(default)]
    checked_at: String,
}

fn star_cache_path() -> Option<PathBuf> {
    Some(crate::paths::get_config_dir().join("star-cache.json"))
}

fn legacy_macos_star_cache_path() -> Option<PathBuf> {
    crate::paths::legacy_macos_config_dir().map(|d| d.join("star-cache.json"))
}

fn load_star_cache(username: &str) -> Option<StarCache> {
    // Read the canonical path first; on macOS, fall back once to the
    // pre-#468 location under `~/Library/Application Support/tokscale/`
    // so existing users don't get re-prompted to star the repo just
    // because their previous cache lives at the legacy path. The legacy
    // read is suppressed when `TOKSCALE_CONFIG_DIR` is set so isolated
    // profiles stay hermetic.
    let primary = star_cache_path().and_then(|path| std::fs::read_to_string(path).ok());
    let content = primary.or_else(|| {
        legacy_macos_star_cache_path().and_then(|legacy| std::fs::read_to_string(legacy).ok())
    })?;
    let cache: StarCache = serde_json::from_str(&content).ok()?;
    // Must match username and have hasStarred=true
    if cache.username != username || !cache.has_starred {
        return None;
    }
    Some(cache)
}

fn save_star_cache(username: &str, has_starred: bool) {
    // Only cache positive confirmations (matching v1 behavior)
    if !has_starred {
        return;
    }
    let Some(path) = star_cache_path() else {
        return;
    };
    let now = chrono::Utc::now().to_rfc3339();
    let cache = StarCache {
        username: username.to_string(),
        has_starred,
        checked_at: now,
    };
    if let Ok(content) = serde_json::to_string_pretty(&cache) {
        if let Some(dir) = path.parent() {
            if std::fs::create_dir_all(dir).is_err() {
                return;
            }
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            let tmp_filename = format!(".star-cache.{}.{:x}.tmp", std::process::id(), nanos);
            let tmp_path = dir.join(tmp_filename);

            let write_result = (|| -> std::io::Result<()> {
                use std::io::Write;
                let mut file = std::fs::File::create(&tmp_path)?;
                file.write_all(content.as_bytes())?;
                file.sync_all()?;
                tokscale_core::fs_atomic::replace_file(&tmp_path, &path)
            })();

            if write_result.is_err() {
                let _ = std::fs::remove_file(&tmp_path);
            }
        }
    }
}

fn prompt_star_repo(username: &str) -> Result<()> {
    use colored::Colorize;
    use std::io::{self, Write};
    use std::process::Command;

    // Check local cache first (avoids network call)
    if load_star_cache(username).is_some() {
        return Ok(());
    }

    // Check if gh CLI is available
    let gh_available = Command::new("gh")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);

    if !gh_available {
        return Ok(());
    }

    // Check if user has already starred via gh API
    // Returns exit 0 (HTTP 204) if starred, non-zero (HTTP 404) if not
    let already_starred = Command::new("gh")
        .args(["api", "/user/starred/junhoyeo/tokscale"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if already_starred {
        save_star_cache(username, true);
        return Ok(());
    }

    println!();
    println!("{}", "  Help us grow! \u{2b50}".cyan());
    println!(
        "{}",
        "  Starring tokscale helps others discover the project.".bright_black()
    );
    println!(
        "  {}\n",
        osc8_link("https://github.com/junhoyeo/tokscale").bright_black()
    );
    print!(
        "{}",
        "  \u{2b50} Would you like to star tokscale? (Y/n): ".white()
    );
    io::stdout().flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let answer = input.trim().to_lowercase();
    if answer == "n" || answer == "no" {
        // Decline: don't cache (will re-prompt next time, matching v1)
        println!();
        return Ok(());
    }

    // Star via gh API (gh repo star is not a valid command)
    let status = Command::new("gh")
        .args([
            "api",
            "--silent",
            "--method",
            "PUT",
            "/user/starred/junhoyeo/tokscale",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match status {
        Ok(s) if s.success() => {
            println!(
                "{}",
                "  \u{2713} Starred! Thank you for your support.\n".green()
            );
            save_star_cache(username, true);
        }
        _ => {
            println!(
                "{}",
                "  Failed to star via gh CLI. Continuing to submit...\n".yellow()
            );
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_time_metrics_report(
    json: bool,
    home_dir: Option<String>,
    clients: Option<Vec<String>>,
    date: &DateRangeFlags,
    no_spinner: bool,
) -> Result<()> {
    use tokio::runtime::Runtime;

    let mut context = LocalReportContext::new(
        home_dir,
        clients,
        date,
        (!no_spinner).then_some("Computing time metrics..."),
    );
    let rt = Runtime::new()?;
    let report = rt
        .block_on(context.report().time_metrics())
        .map_err(|e| anyhow::anyhow!(e))?;

    context.stop_spinner();
    emit_cursor_sync_warning(
        context.cursor_sync_result.as_ref(),
        context.had_cursor_cache,
        context.explicit_cursor_filter,
    );

    let m = &report.metrics;

    if json {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct TimeMetricsReportJson<'a> {
            metrics: &'a tokscale_core::TimeMetrics,
            processing_time_ms: u32,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            warnings: Vec<String>,
        }

        let output = TimeMetricsReportJson {
            metrics: &report.metrics,
            processing_time_ms: report.processing_time_ms,
            warnings: context.cursor_setup_warnings,
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        emit_cursor_setup_warnings(&context.cursor_setup_warnings);
        println!("Session Time Metrics");
        println!("====================");
        println!(
            "Total active time:       {}",
            format_duration_ms(m.total_active_time_ms)
        );
        println!(
            "Total wall-clock time:   {}",
            format_duration_ms(m.total_wall_time_ms)
        );
        println!(
            "Longest continuous use:  {}",
            format_duration_ms(m.longest_continuous_ms)
        );
        println!("Max concurrent sessions: {}", m.max_concurrent_sessions);
        println!("Total sessions:          {}", m.session_count);
        println!("Processing time:         {}ms", report.processing_time_ms);
    }

    Ok(())
}

/// One row of `tokscale sessions --json`. Subagent sessions are rolled into
/// their parent, matching the TUI Sessions tab.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionReportRow<'a> {
    client: &'a str,
    session_id: &'a str,
    title: Option<&'a str>,
    workspace: Option<&'a str>,
    workspace_path: Option<&'a str>,
    models: Vec<&'a str>,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    reasoning: u64,
    cost: f64,
    message_count: u32,
    turn_count: u32,
    subagent_count: u32,
    first_active_ms: i64,
    last_active_ms: i64,
}

impl<'a> SessionReportRow<'a> {
    fn new(s: &'a tui::data::SessionUsage, project: Option<&'a tui::data::ProjectUsage>) -> Self {
        let (workspace, workspace_path) = match project {
            Some(project) => (Some(project.label.as_str()), project.path.as_deref()),
            None => (s.workspace_label.as_deref(), None),
        };
        Self {
            client: &s.client,
            session_id: &s.session_id,
            title: s.title.as_deref(),
            workspace,
            workspace_path,
            models: s.models.iter().map(|m| m.display_name.as_str()).collect(),
            input: s.tokens.input,
            output: s.tokens.output,
            cache_read: s.tokens.cache_read,
            cache_write: s.tokens.cache_write,
            reasoning: s.tokens.reasoning,
            cost: s.cost,
            message_count: s.message_count,
            turn_count: s.turn_count,
            subagent_count: s.subagent_count,
            first_active_ms: s.first_active_ms,
            last_active_ms: s.last_active_ms,
        }
    }
}

fn run_sessions_report(
    json: bool,
    clients: Option<Vec<String>>,
    date: &DateRangeFlags,
    home_dir: &Option<String>,
) -> Result<()> {
    use crate::tui::{DataLoader, TUI_DEFAULT_GROUP_BY};

    let factory_session = auto_sync_factory_cloud_for_local_report(home_dir, &clients);
    let (since, until) = build_date_filter(date, home_dir);
    let sources = clients.unwrap_or_else(|| {
        ClientFilter::default_set()
            .into_iter()
            .map(|filter| filter.as_filter_str().to_string())
            .collect()
    });

    let started = std::time::Instant::now();
    let data = DataLoader::with_filters(None, since, until, date.year.clone())
        .with_projects_enabled(true)
        .load_for_sources(sources, &TUI_DEFAULT_GROUP_BY, factory_session.as_deref())?;

    let projects: std::collections::HashMap<_, _> = data
        .projects
        .iter()
        .map(|project| (project.group_key.as_str(), project))
        .collect();
    let mut sessions: Vec<_> = data.sessions_rolled.iter().collect();
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_active_ms));
    let rows: Vec<_> = sessions
        .into_iter()
        .map(|s| {
            let project = s
                .project_group_key
                .as_deref()
                .and_then(|key| projects.get(key).copied());
            SessionReportRow::new(s, project)
        })
        .collect();

    if json {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct SessionsReportJson<'a> {
            sessions: Vec<SessionReportRow<'a>>,
            total_cost: f64,
            processing_time_ms: u128,
        }
        let output = SessionsReportJson {
            total_cost: rows.iter().map(|r| r.cost).sum(),
            sessions: rows,
            processing_time_ms: started.elapsed().as_millis(),
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        for r in &rows {
            let label = r.title.or(r.workspace).unwrap_or(r.session_id);
            let model = r.models.first().copied().unwrap_or("-");
            let span = format_duration_ms(r.last_active_ms - r.first_active_ms);
            println!(
                "{:<10} {:<32} {:<20} {:>9} ${:.2}",
                r.client, label, model, span, r.cost
            );
        }
        println!("{} sessions", rows.len());
    }

    Ok(())
}

fn format_duration_ms(ms: i64) -> String {
    if ms <= 0 {
        return "0s".to_string();
    }
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let secs = total_secs % 60;

    if hours > 0 {
        format!("{}h {}m {}s", hours, minutes, secs)
    } else if minutes > 0 {
        format!("{}m {}s", minutes, secs)
    } else {
        format!("{}s", secs)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_graph_command(
    output: Option<String>,
    home_dir: Option<String>,
    clients: Option<Vec<String>>,
    date: &DateRangeFlags,
    benchmark: bool,
    no_spinner: bool,
) -> Result<()> {
    use colored::Colorize;

    let show_progress = output.is_some() && !no_spinner;
    let mut context = LocalReportContext::new(home_dir, clients, date, None);

    if show_progress {
        eprintln!("  Scanning session data...");
    }
    context.restart_timing();

    if show_progress {
        eprintln!("  Generating graph data...");
    }
    let rt = tokio::runtime::Runtime::new()?;
    let graph_result = rt
        .block_on(context.report().graph())
        .map_err(|e| anyhow::anyhow!(e))?;
    emit_cursor_sync_warning(
        context.cursor_sync_result.as_ref(),
        context.had_cursor_cache,
        context.explicit_cursor_filter,
    );
    emit_cursor_setup_warnings(&context.cursor_setup_warnings);

    let processing_time_ms = context.start.elapsed().as_millis() as u32;
    let output_data = to_ts_token_contribution_data(&graph_result, None, None);
    let json_output = serde_json::to_string_pretty(&output_data)?;

    if let Some(output_path) = output {
        std::fs::write(&output_path, json_output)?;

        eprintln!(
            "{}",
            format!("✓ Graph data written to {}", output_path).green()
        );
        eprintln!(
            "{}",
            format!(
                "  {} days, {} clients, {} models",
                output_data.contributions.len(),
                output_data.summary.clients.len(),
                output_data.summary.models.len()
            )
            .bright_black()
        );
        eprintln!(
            "{}",
            format!(
                "  Total: {}",
                format_currency(output_data.summary.total_cost)
            )
            .bright_black()
        );

        if benchmark {
            eprintln!(
                "{}",
                format!("  Processing time: {}ms (Rust native)", processing_time_ms).bright_black()
            );
            if let Some(sync) = context.cursor_sync_result.as_ref() {
                if sync.synced {
                    eprintln!(
                        "{}",
                        format!(
                            "  Cursor: {} usage events synced (full lifetime data)",
                            sync.rows
                        )
                        .bright_black()
                    );
                } else if let Some(err) = sync.error.as_ref() {
                    if context.had_cursor_cache {
                        eprintln!("{}", format!("  Cursor: sync failed - {}", err).yellow());
                    }
                }
            }
        }
    } else {
        println!("{}", json_output);
    }

    Ok(())
}

fn run_serve_command(
    command: Option<commands::serve_background::ServeCommand>,
    mut args: commands::serve::ServeArgs,
    home_dir: Option<String>,
) -> Result<()> {
    use commands::serve_background::{self, ServeCommand};

    let Some(command) = command else {
        let clients = build_client_filter(std::mem::take(&mut args.clients), &home_dir);
        let reports = serve_reports(home_dir, clients, args.titles);
        return commands::serve::run(args, reports);
    };
    reject_unsupported_home_override(&home_dir, "serve in the background")?;
    match command {
        ServeCommand::Enable(args) => serve_background::enable(args),
        ServeCommand::Status(args) => serve_background::status(args),
        ServeCommand::Disable => serve_background::disable(),
        ServeCommand::Run {
            detach: true,
            config_dir,
        } => serve_background::run_detached(config_dir.as_deref()),
        ServeCommand::Run { .. } => serve_background::run(|clients, titles| {
            let clients = ClientFlags {
                clients: clients
                    .iter()
                    .filter_map(|client| ClientFilter::from_filter_str(client))
                    .collect(),
            };
            serve_reports(None, build_client_filter(clients, &None), titles)
        }),
    }
}

fn serve_reports(
    home_dir: Option<String>,
    clients: Option<Vec<String>>,
    titles: bool,
) -> commands::serve::Reports {
    let graph = {
        let (home_dir, clients) = (home_dir.clone(), clients.clone());
        move || {
            let context = LocalReportContext::new(
                home_dir.clone(),
                clients.clone(),
                &DateRangeFlags::default(),
                None,
            );
            let graph = serve_runtime()?
                .block_on(context.report().graph())
                .map_err(|e| anyhow::anyhow!(e))?;
            serve_report(to_ts_token_contribution_data(&graph, None, None))
        }
    };
    let sources = {
        let (home_dir, clients) = (home_dir.clone(), clients.clone());
        move || serve_sources(&home_dir, clients.as_deref().unwrap_or_default())
    };
    let hourly = {
        let (home_dir, clients) = (home_dir.clone(), clients.clone());
        move || serve_hourly(&home_dir, &clients)
    };
    let no_home = home_dir.is_none();
    let selected = clients.clone();
    let usage = move || {
        // Limits come from the providers, for the accounts signed in on this computer.
        anyhow::ensure!(no_home, "limits do not support --home");
        anyhow::ensure!(
            !tokscale_core::network::is_offline(),
            "limits are not requested with --offline"
        );
        serve_usage(selected.as_deref())
    };
    let sessions = move || {
        // The session loader reads the real home only, like `tokscale sessions`.
        anyhow::ensure!(home_dir.is_none(), "sessions do not support --home");
        serve_sessions(clients.clone(), titles)
    };
    commands::serve::Reports {
        graph: std::sync::Arc::new(graph),
        sources: std::sync::Arc::new(sources),
        usage: std::sync::Arc::new(usage),
        sessions: std::sync::Arc::new(sessions),
        hourly: std::sync::Arc::new(hourly),
    }
}

/// A runtime on the current thread only. A multi-thread one starts its workers for
/// every scan, and when the system refuses one, dropping it waits forever for the
/// others. The server would then keep sharing its last report until it is restarted.
fn serve_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

/// Identifies the state of every session file and database by path, size, and
/// modification time. Contents are not read, so this is far cheaper than a report.
fn serve_sources(home_dir: &Option<String>, clients: &[String]) -> Option<String> {
    let home = resolve_effective_home_dir(home_dir)?;
    let scan = tokscale_core::scanner::scan_all_clients_with_scanner_settings(
        &home.to_string_lossy(),
        clients,
        use_env_roots(home_dir),
        &tui::settings::load_scanner_settings_for_home(home_dir),
    );
    Some(source_state(&scan.source_paths()))
}

fn source_state(paths: &[PathBuf]) -> String {
    use sha2::{Digest, Sha256};

    let mut state = Sha256::new();
    let mut add = |path: &Path| {
        let Ok(file) = std::fs::metadata(path) else {
            return;
        };
        let modified = file
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |time| time.as_nanos());
        state.update(path.as_os_str().as_encoded_bytes());
        state.update([0]);
        state.update(file.len().to_le_bytes());
        state.update(modified.to_le_bytes());
    };
    for path in paths {
        add(path);
        // SQLite keeps recent writes beside the database until a checkpoint.
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        if path
            .extension()
            .is_some_and(|kind| kind != "jsonl" && kind != "json")
        {
            add(Path::new(&wal));
        }
    }
    format!("{:x}", state.finalize())
}

fn serve_body(body: Vec<u8>) -> commands::serve::Report {
    use sha2::{Digest, Sha256};

    commands::serve::Report {
        revision: format!("{:x}", Sha256::digest(&body)),
        body,
        empty_handed: false,
    }
}

fn serve_usage(clients: Option<&[String]>) -> Result<commands::serve::Report> {
    let report = commands::usage::fetch_report_for_clients(clients);
    let empty_handed = report.outputs.is_empty() && !report.diagnostics.is_empty();
    Ok(commands::serve::Report {
        empty_handed,
        ..serve_body(shared_usage(report)?)
    })
}

/// The `tokscale usage --json` array without what identifies the account holder:
/// a paired device needs to tell accounts apart, not know whose they are. A provider
/// that is set up but returned nothing keeps a row, so its limits don't just vanish.
/// The reason stays here because its text can hold local details.
fn shared_usage(report: commands::usage::UsageFetchReport) -> Result<Vec<u8>> {
    use commands::usage::UsageOutput;
    use sha2::{Digest, Sha256};

    #[derive(serde::Serialize)]
    #[serde(untagged)]
    enum Row {
        Read(Box<UsageOutput>),
        Unavailable {
            provider: String,
            metrics: [(); 0],
            unavailable: bool,
        },
    }

    let mut outputs = report.outputs;
    for output in &mut outputs {
        output.email = None;
        output.credential_source = None;
        if let Some(account) = &mut output.account {
            let digest = format!("{:x}", Sha256::digest(account.id.as_bytes()));
            account.id = digest[..12].to_owned();
            account.label = account.label.take().filter(|label| !label.contains('@'));
        }
    }
    let mut failed: Vec<String> = Vec::new();
    for diagnostic in report.diagnostics.iter().filter(|d| d.is_issue()) {
        let provider = &diagnostic.provider;
        if !failed.contains(provider) && !outputs.iter().any(|o| &o.provider == provider) {
            failed.push(provider.clone());
        }
    }
    let rows: Vec<Row> = outputs
        .into_iter()
        .map(|output| Row::Read(Box::new(output)))
        .chain(failed.into_iter().map(|provider| Row::Unavailable {
            provider,
            metrics: [],
            unavailable: true,
        }))
        .collect();
    Ok(serde_json::to_vec(&rows)?)
}

/// A project's name without the folders above it. A label can hold a full path, or
/// Claude Code's dashed form of one, when its folder is gone or nothing else tells two
/// projects apart.
fn shared_project_label<'a>(label: &'a str, group_key: Option<&str>) -> &'a str {
    let last = |separators: &[char]| {
        label
            .rsplit(separators)
            .find(|part| !part.is_empty())
            .unwrap_or("project")
    };
    if let Some(name) = group_key.and_then(|key| {
        label
            .strip_suffix(')')?
            .strip_suffix(key)?
            .strip_suffix(" (")
    }) {
        return shared_project_label(name, None);
    }
    let bytes = label.as_bytes();
    let drive = bytes.first().is_some_and(u8::is_ascii_alphabetic);
    if label.starts_with('-') || (drive && bytes[1..].starts_with(b"--")) {
        return last(&['-', '/', '\\']);
    }
    if label.starts_with(['/', '\\', '~'])
        || (drive && bytes.get(1) == Some(&b':'))
        || (group_key == Some(label) && label.contains(['/', '\\']))
    {
        return last(&['/', '\\']);
    }
    label
}

/// Each project's shared label by group key. Projects left with the same name are
/// numbered, so a device can still tell them apart.
fn shared_project_labels<'a>(
    projects: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> std::collections::BTreeMap<&'a str, String> {
    let sorted: std::collections::BTreeMap<_, _> = projects.into_iter().collect();
    let mut used = std::collections::HashSet::new();
    sorted
        .into_iter()
        .map(|(key, label)| {
            let name = shared_project_label(label, Some(key));
            let label = std::iter::once(name.to_owned())
                .chain((2..).map(|number| format!("{name} ({number})")))
                .find(|label| used.insert(label.clone()))
                .unwrap_or_default();
            (key, label)
        })
        .collect()
}

/// The newest sessions and every project total. Titles can quote a prompt, so they
/// are left out unless `--titles` asks for them; full paths are never sent.
fn serve_sessions(clients: Option<Vec<String>>, titles: bool) -> Result<commands::serve::Report> {
    use crate::tui::{DataLoader, TUI_DEFAULT_GROUP_BY};

    const MAX_SESSIONS: usize = 500;

    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Project<'a> {
        label: &'a str,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        reasoning: u64,
        cost: f64,
        session_count: u32,
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Sessions<'a> {
        total_sessions: usize,
        sessions: Vec<SessionReportRow<'a>>,
        projects: Vec<Project<'a>>,
    }

    let factory_session = auto_sync_factory_cloud_for_local_report(&None, &clients);
    let sources = clients.unwrap_or_else(|| {
        ClientFilter::default_set()
            .into_iter()
            .map(|filter| filter.as_filter_str().to_string())
            .collect()
    });
    let data = DataLoader::with_filters(None, None, None, None)
        .with_projects_enabled(true)
        .load_for_sources(sources, &TUI_DEFAULT_GROUP_BY, factory_session.as_deref())?;

    let by_key: std::collections::HashMap<_, _> = data
        .projects
        .iter()
        .map(|project| (project.group_key.as_str(), project))
        .collect();
    let labels = shared_project_labels(
        data.projects
            .iter()
            .map(|project| (project.group_key.as_str(), project.label.as_str())),
    );
    let mut rolled: Vec<_> = data.sessions_rolled.iter().collect();
    rolled.sort_by(|a, b| {
        (b.last_active_ms, &a.client, &a.session_id).cmp(&(
            a.last_active_ms,
            &b.client,
            &b.session_id,
        ))
    });
    let total_sessions = rolled.len();
    let sessions = rolled
        .into_iter()
        .take(MAX_SESSIONS)
        .map(|session| {
            let project = session
                .project_group_key
                .as_deref()
                .and_then(|key| by_key.get(key).copied());
            let mut row = SessionReportRow::new(session, project);
            row.workspace_path = None;
            row.workspace = match project {
                Some(project) => labels.get(project.group_key.as_str()).map(String::as_str),
                None => row
                    .workspace
                    .map(|label| shared_project_label(label, session.project_group_key.as_deref())),
            };
            row.title = row.title.filter(|_| titles);
            row
        })
        .collect();
    let mut projects: Vec<_> = data
        .projects
        .iter()
        .map(|project| Project {
            label: &labels[project.group_key.as_str()],
            input: project.tokens.input,
            output: project.tokens.output,
            cache_read: project.tokens.cache_read,
            cache_write: project.tokens.cache_write,
            reasoning: project.tokens.reasoning,
            cost: project.cost,
            session_count: project.session_count,
        })
        .collect();
    projects.sort_by(|a, b| b.cost.total_cmp(&a.cost).then(a.label.cmp(b.label)));
    Ok(serve_body(serde_json::to_vec(&Sessions {
        total_sessions,
        sessions,
        projects,
    })?))
}

fn serve_hourly(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
) -> Result<commands::serve::Report> {
    // Enough for a device to show any of its last 30 days, even when its date
    // is not this computer's.
    const DAYS: i64 = 31;

    let since = current_bucket_date(home_dir) - chrono::Duration::days(DAYS - 1);
    let date = DateRangeFlags {
        since: Some(since.format("%Y-%m-%d").to_string()),
        ..Default::default()
    };
    let context = LocalReportContext::new(home_dir.clone(), clients.clone(), &date, None);
    let report = serve_runtime()?
        .block_on(context.report().hourly())
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(serve_body(shared_hourly(&report)?))
}

/// The totals of `tokscale hourly --json`, plus the reasoning tokens that it leaves
/// out, so a day's hours can add up to the same total as its graph entry.
fn shared_hourly(report: &tokscale_core::HourlyReport) -> Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Hour<'a> {
        hour: &'a str,
        input: i64,
        output: i64,
        cache_read: i64,
        cache_write: i64,
        reasoning: i64,
        message_count: i32,
        turn_count: i32,
        cost: f64,
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Hourly<'a> {
        entries: Vec<Hour<'a>>,
        total_cost: f64,
    }

    let entries = report
        .entries
        .iter()
        .map(|entry| Hour {
            hour: &entry.hour,
            input: entry.input,
            output: entry.output,
            cache_read: entry.cache_read,
            cache_write: entry.cache_write,
            reasoning: entry.reasoning,
            message_count: entry.message_count,
            turn_count: entry.turn_count,
            cost: entry.cost,
        })
        .collect();
    Ok(serde_json::to_vec(&Hourly {
        entries,
        total_cost: report.total_cost,
    })?)
}

/// Hash the report without its generation time, and with each day's rows in a
/// fixed order, so an unchanged rescan keeps its revision and paired devices do
/// not download it again. The aggregator collects those rows from a `HashMap`.
fn serve_report(mut data: TsTokenContributionData) -> Result<commands::serve::Report> {
    use sha2::{Digest, Sha256};

    for day in &mut data.contributions {
        day.clients.sort_by(|a, b| {
            (&a.client, &a.model_id, &a.provider_id).cmp(&(&b.client, &b.model_id, &b.provider_id))
        });
    }
    let generated_at = std::mem::take(&mut data.meta.generated_at);
    let revision = format!("{:x}", Sha256::digest(serde_json::to_vec(&data)?));
    data.meta.generated_at = generated_at;
    Ok(commands::serve::Report {
        revision,
        body: serde_json::to_vec(&data)?,
        empty_handed: false,
    })
}

/// Import an aggregate export (clawdboard, or ccusage's own `daily --json`)
/// and emit it as standard tokscale JSON — the same shape `tokscale graph`
/// produces.
///
/// This deliberately does NOT upload: backfilled aggregates cannot be verified
/// the way locally-scanned sessions are, so submitting them requires
/// server-side support for tagging backfilled data distinctly from live CLI
/// usage. See <https://github.com/junhoyeo/tokscale/issues/888>.
fn run_import_command(
    file: String,
    format: String,
    output: Option<String>,
    dry_run: bool,
    submit: bool,
    importer: Option<String>,
    debug: bool,
) -> Result<()> {
    use colored::Colorize;

    let fmt = format.trim().to_lowercase();
    if !commands::import::SUPPORTED_FORMATS.contains(&fmt.as_str()) {
        return Err(anyhow::anyhow!(
            "Unsupported import format '{}'. Supported: {}",
            format,
            commands::import::SUPPORTED_FORMATS.join(", ")
        ));
    }

    // All human-readable banners/summaries/warnings go to stderr so stdout
    // stays pure JSON when no --output path is given (matching `tokscale
    // graph`'s behavior) — e.g. `tokscale import export.json > out.json`
    // must produce a valid JSON file.
    eprintln!("\n  {}\n", "Tokscale - Import Usage Data".cyan());

    let contents = std::fs::read_to_string(&file)
        .map_err(|e| anyhow::anyhow!("Failed to read '{}': {}", file, e))?;
    let outcome = commands::import::parse_export(&fmt, &contents)?;
    let graph = &outcome.graph;

    eprintln!("{}", "  Imported data:".white());
    eprintln!(
        "{}",
        format!(
            "    Date range: {} to {}",
            graph.meta.date_range_start, graph.meta.date_range_end
        )
        .bright_black()
    );
    eprintln!(
        "{}",
        format!("    Active days: {}", graph.summary.active_days).bright_black()
    );
    eprintln!(
        "{}",
        format!(
            "    Total tokens: {}",
            format_tokens_with_commas(graph.summary.total_tokens)
        )
        .bright_black()
    );
    eprintln!(
        "{}",
        format!(
            "    Total cost: {}",
            format_currency(graph.summary.total_cost)
        )
        .bright_black()
    );
    if !graph.summary.clients.is_empty() {
        eprintln!(
            "{}",
            format!("    Clients: {}", graph.summary.clients.join(", ")).bright_black()
        );
    }
    eprintln!(
        "{}",
        format!("    Models: {}", graph.summary.models.len()).bright_black()
    );
    if outcome.agent_attributed_rows > 0 {
        eprintln!(
            "{}",
            format!(
                "    Client attribution: exact, from the export's per-agent breakdowns \
                 ({} row(s))",
                outcome.agent_attributed_rows
            )
            .bright_black()
        );
    }

    if !outcome.unknown_clients.is_empty() {
        eprintln!(
            "\n  {}",
            format!(
                "Warning: unrecognized client id(s): {}. The leaderboard only \
                 accepts known clients, so these would be rejected on submit.",
                outcome.unknown_clients.join(", ")
            )
            .yellow()
        );
    }

    if outcome.negative_values_clamped > 0 {
        eprintln!(
            "{}",
            format!(
                "\n  Warning: {} negative token/cost value(s) in the export were clamped to \
                 zero.",
                outcome.negative_values_clamped
            )
            .yellow()
        );
    }

    if outcome.suspect_cost_rows > 0 {
        eprintln!(
            "{}",
            format!(
                "\n  Warning: {} modelBreakdown row(s) have cost > 0 but all token fields are \
                 0. The server rejects submissions shaped like this (\"Cost submitted without \
                 tokens\"), so these rows would be rejected if ever uploaded.",
                outcome.suspect_cost_rows
            )
            .yellow()
        );
    }

    if outcome.future_dated_rows > 0 {
        eprintln!(
            "{}",
            format!(
                "\n  Warning: {} row(s) are dated in the future. The submit endpoint rejects \
                 dates too far ahead, so these rows would be rejected if ever uploaded.",
                outcome.future_dated_rows
            )
            .yellow()
        );
    }

    if outcome.unparseable_cost_rows > 0 {
        eprintln!(
            "{}",
            format!(
                "\n  Warning: {} totalCost value(s) in the export could not be parsed and were \
                 treated as 0.",
                outcome.unparseable_cost_rows
            )
            .yellow()
        );
    }

    if outcome.non_finite_cost_rows > 0 {
        eprintln!(
            "{}",
            format!(
                "\n  Warning: {} cost value(s) in the export were non-finite (NaN/Infinity) \
                 and were sanitized to 0.",
                outcome.non_finite_cost_rows
            )
            .yellow()
        );
    }

    if outcome.multi_model_fallback_rows > 0 {
        eprintln!(
            "{}",
            format!(
                "\n  Warning: {} row(s) had no per-model breakdown and multiple models used; \
                 all usage in those rows was attributed to the first model only.",
                outcome.multi_model_fallback_rows
            )
            .yellow()
        );
    }

    for warning in &outcome.breakdown_reconciliation_warnings {
        eprintln!("{}", format!("\n  Warning: {}", warning).yellow());
    }

    if submit {
        let importer = importer.unwrap_or_else(|| fmt.clone()).trim().to_string();
        if importer.is_empty() || importer.chars().count() > 64 {
            return Err(anyhow::anyhow!("--importer must be 1-64 characters"));
        }
        // The server rejects a whole submission over one unknown client or one
        // future-dated day, so stop here rather than after an upload that
        // cannot succeed.
        if !outcome.unknown_clients.is_empty() {
            return Err(anyhow::anyhow!(
                "Not submitting: the leaderboard would reject unrecognized client id(s): {}",
                outcome.unknown_clients.join(", ")
            ));
        }
        if outcome.future_dated_rows > 0 {
            return Err(anyhow::anyhow!(
                "Not submitting: {} row(s) are dated in the future, which the leaderboard rejects",
                outcome.future_dated_rows
            ));
        }

        let mut graph = outcome.graph.clone();
        // Capture the imported clients before any filtering: the overlap scan
        // below narrows to the export's clients, and tokenless exclusion may
        // empty the graph's summary (an all-cost-only export), which would
        // otherwise leave the scan with no clients to look at.
        let imported_clients = graph.summary.clients.clone();
        let excluded_rows = exclude_tokenless_cost_contributions(&mut graph);
        report_excluded_tokenless_rows(&excluded_rows);
        // Exclusion can leave a day with no clients at all (e.g. a Cursor
        // export whose rows that day were all cost-only charges). Remove
        // emptied days and recompute the rollups so an all-cost-only import
        // exits below with "Nothing left to submit." instead of POSTing
        // zero-usage backfill days, and a mixed import carries a correct
        // dateRange/summary after the emptied days are gone.
        normalize_graph_after_row_removal(&mut graph);
        if graph.contributions.is_empty() {
            eprintln!("{}", "\n  Nothing left to submit.\n".yellow());
            return Ok(());
        }
        let overlap = drop_locally_scanned_usage(&mut graph, &imported_clients)?;
        if !overlap.is_empty() {
            const MAX_LISTED: usize = 10;
            let listed: Vec<String> = overlap
                .iter()
                .take(MAX_LISTED)
                .map(|(date, client)| format!("{date} {client}"))
                .collect();
            let more = overlap.len().saturating_sub(MAX_LISTED);
            eprintln!(
                "{}",
                format!(
                    "\n  Left out {} day/client row(s) this machine's own scan already covers \
                     (`tokscale submit` reports those), so they are not counted twice: {}{}",
                    overlap.len(),
                    listed.join(", "),
                    if more > 0 {
                        format!(" and {more} more")
                    } else {
                        String::new()
                    }
                )
                .yellow()
            );
        }
        // The overlap pass can remove every remaining row. Stop here too, so
        // an export this machine already reports never becomes an empty
        // backfill POST.
        if graph.contributions.is_empty() {
            eprintln!("{}", "\n  Nothing left to submit.\n".yellow());
            return Ok(());
        }
        eprintln!(
            "{}",
            format!(
                "\n  To submit as imported history ({}): {} days, {} tokens, {}",
                importer,
                graph.summary.active_days,
                format_tokens_with_commas(graph.summary.total_tokens),
                format_currency(graph.summary.total_cost)
            )
            .white()
        );
        let payload = backfill_payload(&graph, &importer);
        if let Some(output_path) = output {
            std::fs::write(&output_path, serde_json::to_string_pretty(&payload)?)?;
            eprintln!(
                "{}",
                format!("\n  ✓ Payload written to {}", output_path).green()
            );
        }
        if dry_run {
            eprintln!("{}", "\n  Dry run - not submitting.\n".yellow());
            return Ok(());
        }
        return submit_imported_graph(&payload, debug);
    }

    if dry_run {
        eprintln!(
            "{}",
            "\n  Dry run - not emitting normalized JSON.\n".yellow()
        );
        return Ok(());
    }

    let mut payload = to_ts_token_contribution_data(graph, None, None);
    // The imported data has no MCP provenance of its own — it's derived
    // purely from a third-party clawdboard export. Reusing the graph/submit
    // converter would otherwise embed the *local* machine's configured MCP
    // server names, leaking unrelated metadata into a file that should only
    // reflect the export's contents.
    payload.mcp_servers = None;
    let json_output = serde_json::to_string_pretty(&payload)?;

    if let Some(output_path) = output {
        std::fs::write(&output_path, json_output)?;
        eprintln!(
            "{}",
            format!("\n  ✓ Normalized tokscale data written to {}", output_path).green()
        );
    } else {
        println!("{}", json_output);
    }

    // Be explicit about the upload boundary so nobody assumes `import` puts
    // data on the leaderboard.
    eprintln!(
        "{}",
        "\n  Note: import only converts data to tokscale's format; it does not \
         upload to the leaderboard.\n  Pass --submit to upload it as imported \
         history, tagged apart from live CLI usage \
         (see https://github.com/junhoyeo/tokscale/issues/888).\n"
            .bright_black()
    );

    Ok(())
}

/// `import --submit`: upload an imported graph tagged `origin: "backfill"` so
/// the server can tell it from a local scan (#888). It carries no device, so
/// it lands on the legacy device row rather than being merged into, or frozen
/// by, this machine's scanned device; that is why the caller first drops what
/// this machine's scan covers. No scan scope, so it never establishes or
/// advances a parser high-water.
fn submit_imported_graph(payload: &TsTokenContributionData, debug: bool) -> Result<()> {
    use colored::Colorize;

    let auth_token = auth::resolve_api_token().ok_or_else(|| {
        anyhow::anyhow!("Not logged in. Run `tokscale login` or set TOKSCALE_API_TOKEN.")
    })?;
    eprintln!("{}", "\n  Submitting as imported history...".bright_black());
    let rt = tokio::runtime::Runtime::new()?;
    post_submission(
        &rt,
        &auth_token,
        payload,
        SubmitMode::Interactive,
        || true,
        debug,
    )
    .map(|_| ())
}

/// Drop the rows of an imported graph that this machine's own scan also
/// reports for the same date, client, and (for Factory Cloud) usage lane. A device-less backfill is summed with
/// the scanned device, so an export of history that is still on disk (the
/// usual `ccusage` case) would otherwise be counted twice. History submitted
/// earlier whose files are gone can't be seen from here — including the days
/// the local recovery overlay reconstructs, which submission never sends and
/// which therefore must not count as coverage.
fn drop_locally_scanned_usage(
    graph: &mut tokscale_core::GraphResultV2,
    imported_clients: &[String],
) -> Result<Vec<(String, String)>> {
    use tokscale_core::{
        generate_source_graph_report_v2_with_factory_session, GroupBy, ReportOptions,
    };

    // This scan only feeds overlap detection, which reads source identities
    // and positive token flags — never costs — so the lenient local
    // report (optional pricing) is the right generator: a cold pricing cache
    // must not abort the whole import over a scan whose costs nobody reads.
    // The imported costs come from the export itself.
    //
    // Source-only, not `generate_local_graph_report_v2`: the question here is
    // "does `tokscale submit` already report this row?", and submission reads
    // source messages alone. The local recovery overlay is never submitted, so
    // counting it as coverage would drop an imported row that nothing else ever
    // uploads (#1364). Read Factory's current scope without syncing it or
    // refreshing credentials; a cached sidecar alone is not overlap evidence.
    let factory_session = imported_clients
        .iter()
        .any(|client| client == tokscale_core::sessions::factory_cloud::CLIENT_ID)
        .then(factory_cloud::verified_local_subscription_identity)
        .flatten();
    let rt = tokio::runtime::Runtime::new()?;
    let local = rt
        .block_on(generate_source_graph_report_v2_with_factory_session(
            ReportOptions {
                home_dir: None,
                use_env_roots: true,
                clients: Some(imported_clients.to_vec()),
                since: Some(graph.meta.date_range_start.clone()),
                until: Some(graph.meta.date_range_end.clone()),
                year: None,
                group_by: GroupBy::default(),
                worktree_rollup: tokscale_core::WorktreeRollup::default(),
                scanner_settings: tui::settings::load_scanner_settings(),
            },
            factory_session.as_deref(),
        ))
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(drop_overlapping_rows(graph, &local))
}

fn drop_overlapping_rows(
    graph: &mut tokscale_core::GraphResultV2,
    local: &tokscale_core::GraphResultV2,
) -> Vec<(String, String)> {
    fn is_factory_subscription(c: &tokscale_core::ClientContributionV2) -> bool {
        use tokscale_core::sessions::factory_cloud::{CLIENT_ID, SUBSCRIPTION_MODEL};
        c.client == CLIENT_ID && c.model_id == SUBSCRIPTION_MODEL
    }

    let scanned: std::collections::HashSet<_> = local
        .contributions
        .iter()
        .flat_map(|day| {
            day.clients
                .iter()
                .filter(|c| c.tokens.total() > 0)
                .map(move |c| {
                    (
                        day.date.as_str(),
                        c.client.as_str(),
                        is_factory_subscription(c),
                    )
                })
        })
        .collect();

    let mut dropped: Vec<(String, String)> = Vec::new();
    for day in graph.contributions.iter_mut() {
        let before = day.clients.len();
        day.clients.retain(|c| {
            let overlaps = scanned.contains(&(
                day.date.as_str(),
                c.client.as_str(),
                is_factory_subscription(c),
            ));
            if overlaps
                && !dropped
                    .iter()
                    .any(|(d, cl)| d == &day.date && cl == &c.client)
            {
                dropped.push((day.date.clone(), c.client.clone()));
            }
            !overlaps
        });
        if day.clients.len() != before {
            let mut breakdown = tokscale_core::TokenBreakdown::default();
            for client in &day.clients {
                breakdown += &client.tokens;
            }
            day.totals.tokens = breakdown.total();
            day.totals.cost = day.clients.iter().map(|c| c.cost).sum();
            day.totals.messages = day.clients.iter().map(|c| c.messages).sum();
            day.token_breakdown = breakdown;
        }
    }

    if !dropped.is_empty() {
        normalize_graph_after_row_removal(graph);
    }
    dropped
}

/// Re-normalize a graph after client rows were removed from its days: drop
/// days left with no clients at all, then rebuild intensities, summary, year
/// rollups, and the meta date range from what remains. Shared by
/// [`drop_overlapping_rows`] and the tokenless-cost exclusion path in
/// `run_import_command`, where exclusion can empty every client of a day.
fn normalize_graph_after_row_removal(graph: &mut tokscale_core::GraphResultV2) {
    graph.contributions.retain(|day| !day.clients.is_empty());
    tokscale_core::calculate_intensities_v2(&mut graph.contributions);
    graph.summary = tokscale_core::calculate_summary_v2(&graph.contributions);
    graph.years = tokscale_core::calculate_years_v2(&graph.contributions);
    if let (Some(first), Some(last)) = (graph.contributions.first(), graph.contributions.last()) {
        graph.meta.date_range_start = first.date.clone();
        graph.meta.date_range_end = last.date.clone();
    }
}

/// The submit payload for an imported graph. MCP names stay the local ones, as
/// `submit` sends them: the server stores the latest list per profile, and an
/// empty one would clear it.
fn backfill_payload(
    graph: &tokscale_core::GraphResultV2,
    importer: &str,
) -> TsTokenContributionData {
    let mut payload = to_ts_token_contribution_data(graph, None, None);
    payload.provenance = Some(TsSubmissionProvenance {
        origin: "backfill",
        importer: importer.to_string(),
    });
    payload
}

#[derive(serde::Deserialize)]
struct SubmitResponse {
    #[serde(rename = "submissionId")]
    submission_id: Option<String>,
    #[allow(dead_code)]
    username: Option<String>,
    metrics: Option<SubmitMetrics>,
    warnings: Option<Vec<String>>,
    error: Option<String>,
    details: Option<Vec<String>>,
}

fn deserialize_optional_i64_from_any<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptionalI64Visitor;
    impl<'de> serde::de::Visitor<'de> for OptionalI64Visitor {
        type Value = Option<i64>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an integer, a string representing an integer, or null")
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
            i64::try_from(v).map(Some).map_err(E::custom)
        }

        fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
            if v.is_finite()
                && v.fract() == 0.0
                && v >= i64::MIN as f64
                && v < 9223372036854775808.0
            {
                Ok(Some(v as i64))
            } else {
                Err(E::custom(format!("invalid integer value: {v}")))
            }
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
            v.parse::<i64>().map(Some).map_err(E::custom)
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: serde::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
    }
    deserializer.deserialize_option(OptionalI64Visitor)
}

#[derive(serde::Deserialize)]
struct SubmitMetrics {
    #[serde(
        rename = "totalTokens",
        default,
        deserialize_with = "deserialize_optional_i64_from_any"
    )]
    total_tokens: Option<i64>,
    #[serde(rename = "totalCost")]
    total_cost: Option<f64>,
    #[serde(rename = "activeDays")]
    active_days: Option<i32>,
    #[allow(dead_code)]
    sources: Option<Vec<String>>,
}

/// A client row dropped from a submission because it carried cost without any
/// token attribution. See [`exclude_tokenless_cost_contributions`].
#[derive(Debug, Clone, PartialEq)]
struct ExcludedTokenlessRow {
    date: String,
    client: String,
    model_id: String,
    provider_id: String,
    cost: f64,
}

fn client_token_total(tokens: &tokscale_core::TokenBreakdown) -> i64 {
    // TokenBreakdown::total() already saturating_adds its fields so a clamped
    // (i64::MAX) bucket from a corrupt source can't overflow this display fold.
    tokens.total()
}

/// Cursor's pre-2025-05 exports include `premium-tool-call` rows billed per
/// tool invocation with no token attribution. The server grandfathers these
/// (cost > 0, tokens = 0) rather than rejecting them, so the client must not
/// drop them either — otherwise that legitimate cost silently disappears from
/// the submission. Keep in sync with `CURSOR_LEGACY_TOKENLESS_MODELS` in
/// packages/frontend/src/lib/validation/submission.ts.
fn is_legacy_tokenless_cursor_row(client: &tokscale_core::ClientContributionV2) -> bool {
    client.client == "cursor"
        && client.model_id == "premium-tool-call"
        && client_token_total(&client.tokens) == 0
}

fn is_aggregate_only_warp_row(client: &tokscale_core::ClientContributionV2) -> bool {
    client.client == "warp"
        && client.model_id == "aggregate-requests"
        && client_token_total(&client.tokens) == 0
}

/// A row the server's "Cost submitted without tokens" sanity check would
/// reject: real cost with every token bucket at zero, excluding the Cursor
/// `premium-tool-call` carve-out above.
fn is_tokenless_costed_row(client: &tokscale_core::ClientContributionV2) -> bool {
    (is_aggregate_only_warp_row(client) || client.cost > 0.0)
        && client_token_total(&client.tokens) == 0
        && !is_legacy_tokenless_cursor_row(client)
}

/// Drop client rows that report cost without any tokens so the submission
/// passes the server's cost-without-tokens validation instead of being
/// rejected wholesale.
///
/// Cursor's usage export lists historical request/On-Demand charges (e.g.
/// `auto`, `claude-3.5-sonnet`, `o3`) with empty token columns, and Warp/Oz
/// only exposes aggregate request/spend counters. The server rejects cost with
/// no tokens, and request counts must not be submitted as fabricated tokens, so
/// we exclude the offending rows here and report them to the user.
///
/// Excluded rows always carry zero tokens, so only cost/messages change; token
/// totals, breakdowns, and intensities are untouched. Summary and year rollups
/// are recomputed from the trimmed contributions.
fn exclude_tokenless_cost_contributions(
    graph_result: &mut tokscale_core::GraphResultV2,
) -> Vec<ExcludedTokenlessRow> {
    let mut excluded: Vec<ExcludedTokenlessRow> = Vec::new();

    for day in graph_result.contributions.iter_mut() {
        let date = day.date.clone();
        let mut removed_cost = 0.0;
        let mut removed_messages: i32 = 0;

        day.clients.retain(|client| {
            if is_tokenless_costed_row(client) {
                excluded.push(ExcludedTokenlessRow {
                    date: date.clone(),
                    client: client.client.clone(),
                    model_id: client.model_id.clone(),
                    provider_id: client.provider_id.clone(),
                    cost: client.cost,
                });
                removed_cost += client.cost;
                removed_messages = removed_messages.saturating_add(client.messages);
                false
            } else {
                true
            }
        });

        if removed_cost > 0.0 || removed_messages > 0 {
            day.totals.cost = (day.totals.cost - removed_cost).max(0.0);
            day.totals.messages = day.totals.messages.saturating_sub(removed_messages).max(0);

            // The day's provenance folded in the rows just dropped, so rebuild
            // it from the clients that remain.
            let mut provenance = tokscale_core::CostProvenanceAccumulator::default();
            for client in &day.clients {
                provenance.add_usage(
                    client.tokens.total(),
                    client.cost,
                    &client.cost_provenance(),
                );
            }
            day.totals.cost_provenance = Some(provenance.finish());
        }
    }

    if !excluded.is_empty() {
        graph_result.summary = tokscale_core::calculate_summary_v2(&graph_result.contributions);
        graph_result.years = tokscale_core::calculate_years_v2(&graph_result.contributions);
    }

    excluded
}

/// Print the rows dropped by [`exclude_tokenless_cost_contributions`] so the
/// user can see exactly what was left out, capping the per-row detail so a long
/// history of legacy Cursor charges doesn't flood the terminal.
fn report_excluded_tokenless_rows(excluded: &[ExcludedTokenlessRow]) {
    use colored::Colorize;

    if excluded.is_empty() {
        return;
    }

    const MAX_DETAIL_ROWS: usize = 20;
    let total_cost: f64 = excluded.iter().map(|row| row.cost).sum();

    println!(
        "{}",
        format!(
            "  Excluded {} aggregate/cost-only row(s) with no token data:",
            excluded.len()
        )
        .yellow()
    );

    for row in excluded.iter().take(MAX_DETAIL_ROWS) {
        let provider = if row.provider_id.is_empty() {
            String::new()
        } else {
            format!(" (provider={})", row.provider_id)
        };
        println!(
            "{}",
            format!(
                "    - {}/{}{} on {}: ${:.4}",
                row.client, row.model_id, provider, row.date, row.cost
            )
            .bright_black()
        );
    }

    if excluded.len() > MAX_DETAIL_ROWS {
        println!(
            "{}",
            format!("    ... and {} more", excluded.len() - MAX_DETAIL_ROWS).bright_black()
        );
    }

    println!(
        "{}",
        format!(
            "    Excluded {} total; the rest is submitted.",
            format_currency(total_cost)
        )
        .bright_black()
    );
    println!();
}

/// Name the clients whose local session sources this scan could not read in
/// full, and say what that costs the submission. The payload itself stays
/// path-free; the paths are only printed here for the person at the prompt.
fn report_incompletely_read_sources(
    source_reads: &std::collections::BTreeMap<String, tokscale_core::SourceReadSummary>,
) {
    use colored::Colorize;

    for (client, summary) in source_reads {
        if summary.complete() {
            continue;
        }
        let label = tokscale_core::ClientId::from_str(client)
            .map(|id| id.display_name().to_string())
            .unwrap_or_else(|| client.clone());
        println!(
            "{}",
            format!(
                "  {label}: {} of {} session database{} could not be read; its usage is submitted without full-history authority, so stored history is kept as is.",
                summary.unreadable,
                summary.discovered,
                if summary.discovered == 1 { "" } else { "s" },
            )
            .yellow()
        );
    }
}

fn report_unpriced_submission_usage(unpriced: &[tokscale_core::UnpricedSubmissionUsage]) {
    use colored::Colorize;

    if unpriced.is_empty() {
        return;
    }

    // A long proxy-model history fans out to one row per provider/model pair
    // (dozens in practice), burying the submittable summary. Cap the per-row
    // detail exactly like `report_excluded_tokenless_rows` and report the
    // aggregate instead. This print is the only place the rows surface at all:
    // `GraphResultV2::unpriced_submission_usage` is `#[serde(skip)]` and never
    // reaches a payload, and `--dry-run` runs this same reporter — so the
    // capped rows are still named by id below rather than dropped.
    const MAX_DETAIL_ROWS: usize = 20;

    // Core keys these rows by `(provider, model)`, which hands the cap the
    // alphabetically first rows rather than the ones worth pricing. The hint
    // below asks the user to price the ids printed here, so rank by what
    // pricing them recovers: tokens first (every row is $0.00 by definition,
    // so cost cannot rank them), then message count, with the provider/model
    // key as the tiebreak to keep the output deterministic.
    let mut ranked: Vec<&tokscale_core::UnpricedSubmissionUsage> = unpriced.iter().collect();
    ranked.sort_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| b.message_count.cmp(&a.message_count))
            .then_with(|| (&a.provider_id, &a.model_id).cmp(&(&b.provider_id, &b.model_id)))
    });

    for row in ranked.iter().take(MAX_DETAIL_ROWS) {
        println!(
            "{}",
            format!(
                "  Warning: submitting {} unpriced {}/{} message(s) ({} tokens) at $0.00: {}. Affected days are marked cost-incomplete so they cannot lower previously recorded spend.",
                row.message_count,
                row.provider_id,
                row.model_id,
                format_tokens_with_commas(row.total_tokens),
                row.reason,
            )
            .yellow()
        );
    }

    // Name the capped rows even though their prose is dropped: the hint tells
    // the user to add pricing keyed by the ids printed above, so an id that
    // never prints is an unfixable gap. Wrapped a few per line rather than
    // truncated -- dropping an id makes it unfixable, whereas one long line is
    // only unreadable, and a 45-row history put every id on that one line.
    if ranked.len() > MAX_DETAIL_ROWS {
        const TAIL_IDS_PER_LINE: usize = 4;
        let capped = &ranked[MAX_DETAIL_ROWS..];
        println!(
            "{}",
            format!("    ... and {} more at $0.00:", capped.len()).bright_black()
        );
        for chunk in capped.chunks(TAIL_IDS_PER_LINE) {
            let ids = chunk
                .iter()
                .map(|row| format!("{}/{}", row.provider_id, row.model_id))
                .collect::<Vec<_>>()
                .join(", ");
            println!("{}", format!("      {}", ids).bright_black());
        }
    }

    let total_messages: usize = unpriced
        .iter()
        .fold(0usize, |acc, row| acc.saturating_add(row.message_count));
    let total_tokens: i64 = unpriced
        .iter()
        .fold(0i64, |acc, row| acc.saturating_add(row.total_tokens));
    println!(
        "{}",
        format!(
            "  Unpriced total: {} message(s) ({} tokens) at $0.00 across {} provider/model(s).",
            total_messages,
            format_tokens_with_commas(total_tokens),
            unpriced.len(),
        )
        .bright_black()
    );

    // Homebrew-style follow-up: the warnings above name the gap, but nothing
    // told the user the fix is one file away. #1021/#1035 reporters (and the
    // custom-pricing docs added after them) all had to read core sources to
    // discover that an exact-match entry in custom-pricing.json — including
    // explicit 0 rates for free models and routing labels — is the supported fix.
    let pricing_path = crate::paths::get_config_dir().join("custom-pricing.json");
    println!(
        "{}",
        format!(
            "  Hint: unpriced usage is included in token totals with zero cost. Add exact-match entries to\n          {}\n          using global `models` or scoped `provider_overrides`; explicit 0 declares a free rate.\n          Run `tokscale pricing explain --json --no-spinner` to copy the log billing channel\n          and raw model, then query `pricing <model-id> --billing-provider <id> --source custom`.\n          Re-check with `tokscale submit --dry-run`, then resubmit\n          to replace the temporary cost floor with a complete total.",
            pricing_path.display(),
        )
        .bright_black()
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmitMode {
    Interactive,
    Autosubmit,
}

fn run_autosubmit_command(
    subcommand: commands::autosubmit::AutosubmitSubcommand,
    debug: bool,
) -> Result<()> {
    use commands::autosubmit::{AutosubmitRunDecision, AutosubmitSubcommand};

    match subcommand {
        AutosubmitSubcommand::Enable(args) => commands::autosubmit::enable(args),
        AutosubmitSubcommand::Status { json } => commands::autosubmit::status(json),
        AutosubmitSubcommand::Disable => commands::autosubmit::disable(),
        AutosubmitSubcommand::Run { force } => {
            let now_ms = chrono::Utc::now().timestamp_millis();
            let (settings, decision) = commands::autosubmit::load_run_config(force, now_ms)?;
            match decision {
                AutosubmitRunDecision::Disabled => {
                    println!("Autosubmit is disabled.");
                    return Ok(());
                }
                AutosubmitRunDecision::NotDue { next_run_at_ms } => {
                    println!(
                        "Autosubmit is not due yet. Next run: {}.",
                        commands::autosubmit::format_timestamp_ms(next_run_at_ms)
                    );
                    return Ok(());
                }
                AutosubmitRunDecision::Due => {}
            }

            let Some(_lock) = commands::autosubmit::try_acquire_run_lock()? else {
                println!("Autosubmit is already running.");
                return Ok(());
            };

            let (clients, since, until, year) = commands::autosubmit::submit_filters(&settings);
            match run_submit_command(
                clients,
                since,
                until,
                year,
                None,
                SubmitRunOptions {
                    dry_run: false,
                    mode: SubmitMode::Autosubmit,
                    debug,
                },
            ) {
                Ok(()) => {
                    commands::autosubmit::record_run_success(now_ms)?;
                    Ok(())
                }
                Err(err) => {
                    let message = err.to_string();
                    let _ = commands::autosubmit::record_run_error(&message);
                    Err(err)
                }
            }
        }
    }
}

/// Keep the operation's original Factory authority only while it still
/// matches the canonical local session. Once revoked, this invocation must
/// never pick up a replacement or try to re-authorize subscription rows.
fn recheck_factory_submission_scope(
    captured: &mut Option<String>,
    resolve_current: impl FnOnce() -> Option<String>,
) -> bool {
    if let Some(identity) = captured.as_deref() {
        if resolve_current().as_deref() != Some(identity) {
            *captured = None;
            return false;
        }
    }
    true
}

struct SubmitRunOptions {
    dry_run: bool,
    mode: SubmitMode,
    debug: bool,
}

fn run_submit_command(
    clients: Option<Vec<String>>,
    since: Option<String>,
    until: Option<String>,
    year: Option<String>,
    cursor_timeout: Option<std::time::Duration>,
    options: SubmitRunOptions,
) -> Result<()> {
    use colored::Colorize;
    use std::io::IsTerminal;
    use tokio::runtime::Runtime;
    use tokscale_core::{
        generate_submission_graph_v2_with_factory_session, GroupBy, ReportOptions,
    };

    let SubmitRunOptions {
        dry_run,
        mode,
        debug,
    } = options;
    let auth_token = match auth::resolve_api_token() {
        Some(token) => token,
        None => {
            if mode == SubmitMode::Autosubmit {
                return Err(anyhow::anyhow!(
                    "Autosubmit requires login. Run `tokscale login` or set TOKSCALE_API_TOKEN."
                ));
            }
            eprintln!("\n  {}", "Not logged in.".yellow());
            eprintln!(
                "{}",
                "  Run 'bunx tokscale@latest login' or set TOKSCALE_API_TOKEN.\n".bright_black()
            );
            std::process::exit(1);
        }
    };

    if mode == SubmitMode::Interactive
        && auth_token.source == auth::ApiTokenSource::StoredCredentials
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
    {
        if let Some(username) = auth_token.username.as_deref() {
            let _ = prompt_star_repo(username);
        }
    }

    println!("\n  {}\n", "Tokscale - Submit Usage Data".cyan());

    let explicit_cursor_filter = client_filter_explicitly_requests_cursor(&clients);
    let explicit_warp_filter = client_filter_explicitly_requests_warp(&clients);
    let explicit_hindsight_filter = client_filter_explicitly_requests_hindsight(&clients);
    let full_history_scan = since.is_none() && until.is_none() && year.is_none();
    let explicit_client_filter = clients.is_some();
    let clients = Some(effective_submit_clients(clients));

    let include_cursor = clients
        .as_ref()
        .is_none_or(|s| s.iter().any(|src| src == "cursor"));
    let report_home: Option<String> = None;
    let has_cursor_cache = has_cursor_usage_cache_for_report(&report_home);
    if include_cursor && cursor::ensure_cursor_session_for_sync() {
        println!("{}", "  Syncing Cursor usage data...".bright_black());
        let rt_sync = Runtime::new()?;
        let sync_result =
            rt_sync.block_on(async { cursor::sync_cursor_cache_for_submit(cursor_timeout).await });
        if sync_result.synced {
            println!(
                "{}",
                format!("  Cursor: {} usage events synced", sync_result.rows).bright_black()
            );
        } else if let Some(err) = sync_result.error {
            if has_cursor_cache {
                println!(
                    "{}",
                    format!("  Cursor sync failed; using cached data: {}", err).yellow()
                );
            }
        }
    }

    let include_capy = clients
        .as_ref()
        .is_none_or(|s| s.iter().any(|src| src == "capy"));
    if include_capy && capy::has_credentials() {
        println!("{}", "  Syncing Capy usage data...".bright_black());
        let had_capy_cache = capy::has_reportable_usage_cache();
        let rt_sync = Runtime::new()?;
        let sync_result = rt_sync.block_on(capy::sync_capy_cache());
        if sync_result.synced {
            println!(
                "{}",
                format!("  Capy: {} model usage rows synced", sync_result.rows).bright_black()
            );
        } else if let Some(err) = sync_result.error {
            println!(
                "{}",
                capy::sync_failure_warning(&err, had_capy_cache).yellow()
            );
        }
    }

    let include_devin_cloud = client_filter_includes_source(&clients, "devin-cloud");
    if include_devin_cloud && devin_cloud::has_credentials() {
        println!("{}", "  Syncing Devin Cloud usage data...".bright_black());
        let had_devin_cloud_cache = devin_cloud::has_reportable_usage_cache();
        let rt_sync = Runtime::new()?;
        let sync_result = rt_sync.block_on(devin_cloud::sync_devin_cloud_cache(full_history_scan));
        if sync_result.synced {
            println!(
                "{}",
                format!(
                    "  Devin Cloud: {} consumption rows synced ({} with exact tokens)",
                    sync_result.rows, sync_result.token_rows
                )
                .bright_black()
            );
        } else if let Some(err) = sync_result.error {
            println!(
                "{}",
                devin_cloud::sync_failure_warning(&err, had_devin_cloud_cache).yellow()
            );
        }
    }

    let include_antigravity = clients
        .as_ref()
        .is_none_or(|s| s.iter().any(|src| src == "antigravity"));
    let has_antigravity_cache = antigravity::has_antigravity_cache();
    if include_antigravity {
        match antigravity::detect_antigravity_connections() {
            Ok(active_connections) if !active_connections.is_empty() => {
                println!("{}", "  Syncing Antigravity usage data...".bright_black());
                let sync_result = antigravity::sync_antigravity_cache_with_connections(
                    &active_connections,
                    false,
                );
                if sync_result.synced {
                    println!(
                        "{}",
                        format!(
                            "  Antigravity: {} session{} synced from {} active connection{}",
                            sync_result.sessions,
                            if sync_result.sessions == 1 { "" } else { "s" },
                            sync_result.connections,
                            if sync_result.connections == 1 {
                                ""
                            } else {
                                "s"
                            }
                        )
                        .bright_black()
                    );
                } else if sync_result.partial {
                    println!(
                        "{}",
                        format!(
                            "  Antigravity sync was partial: {} session{} refreshed, {} retained from cache, {} failed: {}",
                            sync_result.sessions,
                            if sync_result.sessions == 1 { "" } else { "s" },
                            sync_result.retained_sessions,
                            sync_result.failed_sessions,
                            sync_result.error.as_deref().unwrap_or("unknown sync error")
                        )
                        .yellow()
                    );
                } else if let Some(err) = sync_result.error {
                    if has_antigravity_cache {
                        println!(
                            "{}",
                            format!("  Antigravity sync failed; using cached data: {}", err)
                                .yellow()
                        );
                    } else {
                        println!("{}", format!("  Antigravity sync failed: {}", err).yellow());
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                if has_antigravity_cache {
                    println!(
                        "{}",
                        format!("  Antigravity discovery failed; using cached data: {}", err)
                            .yellow()
                    );
                } else {
                    println!(
                        "{}",
                        format!("  Antigravity discovery failed: {}", err).yellow()
                    );
                }
            }
        }
    }
    let amp_sync = auto_sync_amp_for_local_report(&report_home, &clients);
    emit_amp_sync_warning(
        amp_sync
            .as_ref()
            .and_then(|result| result.warning.as_deref()),
    );
    let amp_full_history_safe = amp_sync
        .as_ref()
        .is_none_or(amp::AutoSyncAmpResult::allows_full_history);
    // The receivers freeze these clients without complete coverage, so a
    // date-bounded submit ships their whole snapshot rather than dropping it.
    // The same list the scan scope serializes as `fullHistoryClients` is
    // handed to the graph, so what the payload declares and what it ships
    // cannot diverge.
    let full_history_clients: std::collections::BTreeSet<String> =
        submit_scan_scope(clients.as_deref(), full_history_scan, amp_full_history_safe)
            .map(|scope| scope.full_history_clients.into_iter().collect())
            .unwrap_or_default();
    if explicit_cursor_filter || explicit_warp_filter || explicit_hindsight_filter {
        let cursor_setup_warnings = setup_warnings_for_report(&report_home, &clients);
        emit_cursor_setup_warnings(&cursor_setup_warnings);
    }

    // Name the effective scope up front: an unbounded `submit` re-scans every
    // client directory, so a slow run should at least say what it is chewing
    // through — and the label advertises the flags that narrow it.
    let scan_scope_label = {
        let scans_all_clients = clients
            .as_deref()
            .is_none_or(|c| c.iter().any(|s| s == "synthetic"));
        let client_count = if scans_all_clients {
            tokscale_core::ClientId::COUNT
        } else {
            clients
                .as_ref()
                .map(Vec::len)
                .unwrap_or(tokscale_core::ClientId::COUNT)
        };
        let range_label = match (&since, &until, &year) {
            (None, None, None) => "full history".to_string(),
            _ => {
                let mut parts = Vec::new();
                if let Some(since) = &since {
                    parts.push(format!("since {since}"));
                }
                if let Some(until) = &until {
                    parts.push(format!("until {until}"));
                }
                if let Some(year) = &year {
                    parts.push(format!("year {year}"));
                }
                parts.join(" ")
            }
        };
        format!(
            "{} {}, {range_label}",
            client_count,
            if client_count == 1 {
                "client"
            } else {
                "clients"
            }
        )
    };
    let mut factory_session = if client_filter_includes_source(&clients, "factory-cloud") {
        let mut inputs = factory_cloud::SyncInputs::load();
        if inputs.has_credentials() {
            println!("{}", "  Syncing Factory Cloud usage data...".bright_black());
            let rt_sync = Runtime::new()?;
            let sync_result = rt_sync.block_on(factory_cloud::sync_factory_cloud_cache(
                full_history_scan,
                &mut inputs,
            ));
            if sync_result.synced {
                println!(
                    "{}",
                    format!(
                        "  Factory Cloud: {} consumption rows synced ({} with exact tokens)",
                        sync_result.rows, sync_result.token_rows
                    )
                    .bright_black()
                );
            } else if let Some(err) = sync_result.error {
                println!(
                    "{}",
                    factory_cloud::sync_failure_warning(&err, inputs.has_reportable_usage_cache())
                        .yellow()
                );
            }
        }
        inputs.verified_subscription_identity()
    } else {
        None
    };

    println!(
        "{}",
        format!("  Scanning local session data ({scan_scope_label})...").bright_black()
    );

    let rt = Runtime::new()?;
    let report_options = ReportOptions {
        home_dir: None,
        use_env_roots: true,
        clients,
        since,
        until,
        year,
        group_by: GroupBy::default(),
        worktree_rollup: tokscale_core::WorktreeRollup::default(),
        scanner_settings: tui::settings::load_scanner_settings(),
    };
    let report_factory_scope_change = || {
        eprintln!(
            "{}",
            "  Factory session changed or could not be verified; rescanning without Factory subscription usage."
                .yellow()
        );
    };
    loop {
        let scan_started = std::time::Instant::now();
        let graph_result = rt.block_on(generate_submission_graph_v2_with_factory_session(
            report_options.clone(),
            &full_history_clients,
            factory_session.as_deref(),
        ));
        // A long sync or scan may have outlived this Droid account/org. Don't
        // present or submit aggregates from it, even for a dry run.
        if !recheck_factory_submission_scope(
            &mut factory_session,
            factory_cloud::verified_local_subscription_identity,
        ) {
            report_factory_scope_change();
            continue;
        }
        let mut graph_result = graph_result.map_err(|e| anyhow::anyhow!(e))?;
        println!(
            "{}",
            format!("  Scanned in {:.1}s.", scan_started.elapsed().as_secs_f64()).bright_black()
        );
        if should_suggest_client_scope_tip(mode, explicit_client_filter, full_history_scan) {
            println!(
                "{}",
                "  Tip: narrow the scan with `--client <id>` for a faster submit.".bright_black()
            );
        }

        // Preserve local-calendar contributions here. The API validator owns the
        // UTC+ timezone buffer; client-side UTC capping silently drops current-day
        // usage for users east of UTC. See #318 and #360.
        // Drop cost-only rows the server would reject (Cursor historical exports
        // record per-request cost with empty token columns) and report what was
        // left out, so a single legacy charge can't block the whole submission.
        let excluded_rows = exclude_tokenless_cost_contributions(&mut graph_result);
        report_excluded_tokenless_rows(&excluded_rows);
        report_unpriced_submission_usage(&graph_result.unpriced_submission_usage);
        // A declared parser generation is identity, not proof that every local
        // source was read. Withhold full-history authority from any client whose
        // discovered sources partly failed to open, so the receiver keeps its
        // stored rows instead of treating a half-read history as the whole.
        let incomplete_source_clients = incompletely_read_clients(&graph_result.source_reads);
        report_incompletely_read_sources(&graph_result.source_reads);
        let mut scan_scope = submit_scan_scope(
            report_options.clients.as_deref(),
            full_history_scan,
            amp_full_history_safe,
        );
        if let Some(scope) = scan_scope.as_mut() {
            withhold_coverage_for_clients(scope, &incomplete_source_clients);
        }

        println!("{}", "  Data to submit:".white());
        println!(
            "{}",
            format!(
                "    Date range: {} to {}",
                graph_result.meta.date_range_start, graph_result.meta.date_range_end,
            )
            .bright_black()
        );
        if let Some(note) = full_history_note(
            scan_scope.as_ref(),
            full_history_scan,
            &graph_result.summary.clients,
        ) {
            println!("{}", format!("    {note}").bright_black());
        }
        println!(
            "{}",
            format!("    Active days: {}", graph_result.summary.active_days).bright_black()
        );
        println!(
            "{}",
            format!(
                "    Total tokens: {}",
                format_tokens_with_commas(graph_result.summary.total_tokens)
            )
            .bright_black()
        );
        println!(
            "{}",
            format!(
                "    Total cost: {}",
                format_currency(graph_result.summary.total_cost)
            )
            .bright_black()
        );
        println!(
            "{}",
            format!("    Clients: {}", graph_result.summary.clients.join(", ")).bright_black()
        );
        println!(
            "{}",
            format!("    Models: {} models", graph_result.summary.models.len()).bright_black()
        );
        println!();

        if graph_result.summary.total_tokens == 0 {
            println!("{}", "  No usage data found to submit.\n".yellow());
            return Ok(());
        }

        if dry_run {
            println!("{}", "  Dry run - not submitting data.\n".yellow());
            return Ok(());
        }

        let submit_device = device::resolve_submit_device()?;
        let submit_payload =
            to_ts_token_contribution_data(&graph_result, Some(&submit_device), scan_scope);
        // Recheck after reqwest has serialized the request, just before it
        // can send it. If the scope changed, rebuild and show corrected totals.
        let sent = post_submission(
            &rt,
            &auth_token,
            &submit_payload,
            mode,
            || {
                let allowed = recheck_factory_submission_scope(
                    &mut factory_session,
                    factory_cloud::verified_local_subscription_identity,
                );
                if allowed {
                    println!("{}", "  Submitting to server...".bright_black());
                }
                allowed
            },
            debug,
        )?;
        if sent {
            break;
        }
        report_factory_scope_change();
    }

    // Warm the TUI cache so the next `tokscale` launch is instant.
    // Detached subprocess so submit returns to the shell immediately on large
    // datasets — a full re-scan would otherwise block for tens of seconds.
    if mode == SubmitMode::Interactive {
        spawn_warm_tui_cache_detached();
    }

    Ok(())
}

/// POST a prepared payload to `/api/submit` and report the outcome. Shared by
/// `submit` (a local scan) and `import --submit` (an aggregate export).
fn post_submission(
    rt: &tokio::runtime::Runtime,
    auth_token: &auth::ApiTokenAuth,
    submit_payload: &TsTokenContributionData,
    mode: SubmitMode,
    ready_to_send: impl FnOnce() -> bool,
    debug: bool,
) -> Result<bool> {
    use colored::Colorize;

    let api_url = auth::get_api_base_url();
    let request = tokscale_core::http::client()
        .post(format!("{}/api/submit", api_url))
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", auth_token.token))
        .json(submit_payload);
    if !ready_to_send() {
        return Ok(false);
    }
    let response = rt.block_on(async { request.send().await });

    match response {
        Ok(resp) => {
            let status = resp.status();
            let body: SubmitResponse =
                rt.block_on(async { resp.json().await })
                    .unwrap_or_else(|err| SubmitResponse {
                        submission_id: None,
                        username: None,
                        metrics: None,
                        warnings: None,
                        // Same reason as the transport arm below: reqwest's
                        // Display for a decode failure is the bare "error
                        // decoding response body", and the serde cause naming
                        // the offending field is only reachable via `source()`.
                        error: Some(format!(
                            "Server returned {} with unparseable response: {}",
                            status,
                            tokscale_core::pricing::describe_error(&err)
                        )),
                        details: None,
                    });

            if !status.is_success() {
                let error = body
                    .error
                    .clone()
                    .unwrap_or_else(|| "Submission failed".to_string());
                eprintln!("\n  {}", format!("Error: {}", error).red());
                if let Some(details) = body.details {
                    for detail in details {
                        eprintln!("{}", format!("    - {}", detail).bright_black());
                    }
                }
                println!();
                if mode == SubmitMode::Autosubmit {
                    return Err(anyhow::anyhow!(error));
                }
                std::process::exit(1);
            }

            println!("\n  {}", "Successfully submitted!".green());
            println!();
            // The server reports the profile after merging, not this payload.
            println!("{}", "  Profile totals:".white());
            if let Some(id) = body.submission_id {
                println!("{}", format!("    Submission ID: {}", id).bright_black());
            }
            if let Some(metrics) = &body.metrics {
                if let Some(tokens) = metrics.total_tokens {
                    println!(
                        "{}",
                        format!("    Total tokens: {}", format_tokens_with_commas(tokens))
                            .bright_black()
                    );
                }
                if let Some(cost) = metrics.total_cost {
                    println!(
                        "{}",
                        format!("    Total cost: {}", format_currency(cost)).bright_black()
                    );
                }
                if let Some(days) = metrics.active_days {
                    println!("{}", format!("    Active days: {}", days).bright_black());
                }
            }
            if auth_token.source == auth::ApiTokenSource::StoredCredentials {
                if let Some(server_username) = body.username.as_deref() {
                    let _ = auth::sync_stored_credentials_profile(
                        &auth_token.token,
                        server_username,
                        None,
                    );
                }
            }
            if let Some(username) = body
                .username
                .clone()
                .or_else(|| auth_token.username.clone())
            {
                println!();
                println!(
                    "{}",
                    osc8_link_with_text(
                        &format!("{}/u/{}", api_url, username),
                        &format!("  View your profile: {}/u/{}", api_url, username),
                    )
                    .cyan()
                );
                println!();
            }

            if let Some(warnings) = body.warnings {
                if !warnings.is_empty() {
                    println!("{}", "  Warnings:".yellow());
                    for line in submission_warnings::compact(&warnings, debug) {
                        println!("{}", format!("    {line}").bright_black());
                    }
                    println!();
                }
            }
        }
        Err(err) => {
            // `err` alone renders every transport failure as the same
            // "error sending request for url (...)" line, which is what left
            // #1238 undiagnosable: a proxy rejecting the certificate, a
            // refused connection and a DNS failure were indistinguishable in
            // the output the reporter could paste. The cause hangs off
            // `source()`, so walk it.
            let described = tokscale_core::pricing::describe_error(&err);
            eprintln!("\n  {}", "Error: Failed to connect to server.".red());
            eprintln!("{}\n", format!("  {}", described).bright_black());
            if mode == SubmitMode::Autosubmit {
                return Err(anyhow::anyhow!("Failed to connect to server: {described}"));
            }
            std::process::exit(1);
        }
    }

    Ok(true)
}

fn spawn_warm_tui_cache_detached() {
    use std::process::{Command, Stdio};

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };

    let mut cmd = Command::new(exe);
    cmd.arg("warm-tui-cache")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // New process group so the child is not killed by Ctrl-C in the
        // parent's shell and survives after submit exits.
        cmd.process_group(0);
    }

    let _ = cmd.spawn();
}

/// Resolve the filter set used by a no-`--client`-flag TUI launch.
///
/// Mirrors the resolution that `build_client_filter` + `tui::run` perform
/// when the user passes no CLI client flag:
///
/// 1. If `defaultClients` from `~/.config/tokscale/settings.json` is
///    set, use that (after dropping unknown ids).
/// 2. Otherwise fall back to `ClientFilter::default_set()` (every real
///    client, Synthetic excluded).
///
/// This **must** stay in lockstep with the resolution that
/// `tui::run(.., clients = None, ..)` would compute. If it drifts, the
/// `submit` warm cache uses one filter set while the next no-flag TUI
/// launch wants another, the cache key mismatches, and the warming
/// becomes a wasted background scan.
fn resolve_default_tui_filter_set() -> std::collections::HashSet<ClientFilter> {
    resolve_default_tui_filter_set_with(&tui::settings::load_default_clients())
}

/// Pure variant of `resolve_default_tui_filter_set` for unit-testable
/// resolution. `configured` is the (raw, pre-validation) list of ids
/// from settings.json.
fn resolve_default_tui_filter_set_with(
    configured: &[String],
) -> std::collections::HashSet<ClientFilter> {
    let parsed: Vec<ClientFilter> = configured
        .iter()
        .filter_map(|s| ClientFilter::from_filter_str(s))
        .collect();
    if parsed.is_empty() {
        ClientFilter::default_set()
    } else {
        parsed.into_iter().collect()
    }
}

fn resolve_should_write_cache(
    cli_write: bool,
    cli_no_write: bool,
    settings: &tui::settings::Settings,
) -> bool {
    if cli_no_write {
        return false;
    }
    if cli_write {
        return true;
    }
    settings.light.write_cache
}

fn resolve_light_cache_filter_set(
    clients: &Option<Vec<String>>,
) -> std::collections::HashSet<ClientFilter> {
    if let Some(clients) = clients {
        clients
            .iter()
            .filter_map(|client| ClientFilter::from_filter_str(client))
            .collect()
    } else {
        resolve_default_tui_filter_set()
    }
}

fn light_cache_group_by(_report_group_by: &tokscale_core::GroupBy) -> tokscale_core::GroupBy {
    // The light report may use a caller-selected grouping, but this file is the
    // startup cache for the TUI, whose initial grouping key is always `model`.
    // Writing the report grouping makes the next TUI launch miss its cache.
    crate::tui::TUI_DEFAULT_GROUP_BY
}

fn write_light_cache(
    home_dir: &Option<String>,
    clients: &Option<Vec<String>>,
    since: &Option<String>,
    until: &Option<String>,
    year: &Option<String>,
    group_by: &tokscale_core::GroupBy,
) {
    use crate::tui::{save_cached_data, CacheReportScope, DataLoader};

    // The TUI cache key includes date filters, but not `--home`. Writing
    // home-scoped data would still poison the default cache, so keep that
    // guard until home is part of the cache key.
    if home_dir.is_some() {
        eprintln!(
            "tokscale: --write-cache skipped because --home is set; \
             the TUI cache key does not include that filter and writing would poison future TUI launches."
        );
        return;
    }

    let enabled_set = resolve_light_cache_filter_set(clients);
    let scan_clients: Vec<tokscale_core::ClientId> = enabled_set
        .iter()
        .filter_map(|filter| filter.to_client_id())
        .collect();
    let include_synthetic = enabled_set.contains(&ClientFilter::Synthetic);

    // Cache writes are best-effort: the report has already been flushed
    // to stdout by the time we reach here, so a scan failure from the
    // background loader must NOT propagate up and turn a successful
    // user-visible report into a non-zero exit code. Mirrors the
    // pattern in `run_warm_tui_cache` below.
    let loader = DataLoader::with_filters(None, since.clone(), until.clone(), year.clone());
    let report_scope = CacheReportScope::new(since.clone(), until.clone(), year.clone());
    let cache_group_by = light_cache_group_by(group_by);
    if let Ok(data) = loader.load(&scan_clients, &cache_group_by, include_synthetic) {
        save_cached_data(&data, &enabled_set, &cache_group_by, &report_scope);
    }
}

fn run_warm_tui_cache() -> Result<()> {
    use crate::tui::{save_cached_data, CacheReportScope, DataLoader, TUI_DEFAULT_GROUP_BY};
    use tokscale_core::ClientId;

    // Warm the cache using the same default filter set the TUI uses on
    // a no-flag launch. Going through `resolve_default_tui_filter_set()`
    // keeps these two paths in lockstep — including the user's
    // `defaultClients` setting, which the TUI honors via
    // `build_client_filter`. If they drift, every TUI launch after
    // `submit` becomes a cache miss instead of a fresh hit, defeating
    // the warming.
    //
    // The `group_by` MUST be `TUI_DEFAULT_GROUP_BY`, NOT
    // `GroupBy::default()`. Using `GroupBy::default()` here is the bug
    // that motivated this constant — the TUI's cache reader keys on
    // `TUI_DEFAULT_GROUP_BY` (= `GroupBy::Model`) while
    // `GroupBy::default()` is `GroupBy::ClientModel`, so the warm cache
    // was written under a key the TUI never queried. Every submit
    // silently invalidated the next TUI launch.
    let enabled_set = resolve_default_tui_filter_set();
    let scan_clients: Vec<ClientId> = enabled_set
        .iter()
        .filter_map(|f| f.to_client_id())
        .collect();
    let include_synthetic = enabled_set.contains(&ClientFilter::Synthetic);
    let loader = DataLoader::with_filters(None, None, None, None);
    if let Ok(data) = loader.load(&scan_clients, &TUI_DEFAULT_GROUP_BY, include_synthetic) {
        save_cached_data(
            &data,
            &enabled_set,
            &TUI_DEFAULT_GROUP_BY,
            &CacheReportScope::default(),
        );
    }
    Ok(())
}

fn run_cursor_command(subcommand: CursorSubcommand) -> Result<()> {
    match subcommand {
        CursorSubcommand::Login { name } => cursor::run_cursor_login(name),
        CursorSubcommand::Logout {
            name,
            all,
            purge_cache,
        } => cursor::run_cursor_logout(name, all, purge_cache),
        CursorSubcommand::Status { name } => cursor::run_cursor_status(name),
        CursorSubcommand::Accounts { json } => cursor::run_cursor_accounts(json),
        CursorSubcommand::Sync {
            json,
            timeout,
            billing_since,
        } => cursor::run_cursor_sync(json, timeout, billing_since),
        CursorSubcommand::Switch { name } => cursor::run_cursor_switch(&name),
    }
}

fn run_codex_command(subcommand: CodexSubcommand) -> Result<()> {
    match subcommand {
        CodexSubcommand::Import { name } => commands::usage::codex::run_codex_import(name),
        CodexSubcommand::Accounts { json } => commands::usage::codex::run_codex_accounts(json),
        CodexSubcommand::Switch { name } => commands::usage::codex::run_codex_switch(&name),
        CodexSubcommand::Remove { name } => commands::usage::codex::run_codex_remove(&name),
        CodexSubcommand::Status { name, json } => {
            commands::usage::codex::run_codex_status(name, json)
        }
        CodexSubcommand::Activity { thread, json } => commands::codex_activity::run(thread, json),
    }
}

fn run_antigravity_command(subcommand: AntigravitySubcommand) -> Result<()> {
    match subcommand {
        AntigravitySubcommand::Sync => antigravity::run_antigravity_sync(),
        AntigravitySubcommand::Status { json } => antigravity::run_antigravity_status(json),
        AntigravitySubcommand::PurgeCache => antigravity::run_antigravity_purge_cache(),
    }
}

/// Parse `--variant` into a typed value.
///
/// Returns:
/// - `Ok(Some(v))` when a recognized value was provided
/// - `Ok(None)` when the flag was omitted entirely
/// - `Err` when an unrecognized value was provided
///
/// The earlier version returned `Option<_>` and merged the "unrecognized" and
/// "omitted" cases, which let callers silently fall through to "all variants"
/// when the user typed something like `--variant slo` — they got every variant
/// touched instead of an error.
fn parse_variant_arg(arg: Option<&str>) -> Result<Option<trae::auth::TraeVariant>> {
    match arg {
        Some("solo") => Ok(Some(trae::auth::TraeVariant::Solo)),
        Some("ide") => Ok(Some(trae::auth::TraeVariant::Ide)),
        Some(other) => anyhow::bail!("unknown variant: {other}, valid values: solo, ide"),
        None => Ok(None),
    }
}

fn run_trae_command(subcommand: TraeSubcommand) -> Result<()> {
    use colored::Colorize;
    let rt = tokio::runtime::Runtime::new()?;

    match subcommand {
        TraeSubcommand::Login { manual, variant } => {
            if manual {
                use std::io::{self, Write};
                // Default to international Solo when `--variant` is omitted.
                let selected =
                    parse_variant_arg(variant.as_deref())?.unwrap_or(trae::auth::TraeVariant::Solo);
                println!();
                println!("  {}", "Trae Manual Token Login".cyan());
                println!(
                    "  {}",
                    "Paste your JWT access token from the browser DevTools:".bright_black()
                );
                println!(
                    "  {}",
                    "1. Open https://www.trae.ai/account-setting#usage".bright_black()
                );
                println!(
                    "  {}",
                    "2. F12 → Network → filter 'query_user_usage' → copy Authorization value"
                        .bright_black()
                );
                print!("  Token: ");
                io::stdout().flush()?;
                let mut token = String::new();
                io::stdin().read_line(&mut token)?;
                let token = token.trim().to_string();
                if token.is_empty() {
                    anyhow::bail!("token must not be empty");
                }
                trae::auth::save_manual_token(selected, token, None)?;
                println!(
                    "\n  {}",
                    format!("Token saved for {}", selected.client_str()).green()
                );
            } else {
                let variants: Vec<trae::auth::TraeVariant> =
                    match parse_variant_arg(variant.as_deref())? {
                        Some(v) => vec![v],
                        None => trae::auth::all_variants().to_vec(),
                    };

                let mut any_success = false;
                for v in variants {
                    match rt.block_on(trae::auth::resolve_token(v)) {
                        Ok(_) => {
                            println!("  {} logged in (auto-detected)", v.client_str().green());
                            any_success = true;
                        }
                        Err(e) => {
                            println!("  {} auto-login failed: {}", v.client_str().yellow(), e);
                        }
                    }
                }
                if !any_success {
                    println!(
                        "  {}",
                        "No Trae credentials found. Use --manual to paste a token by hand."
                            .yellow()
                    );
                }
            }
            Ok(())
        }
        TraeSubcommand::Logout { variant } => {
            let variants: Vec<trae::auth::TraeVariant> =
                match parse_variant_arg(variant.as_deref())? {
                    Some(v) => vec![v],
                    None => trae::auth::all_variants().to_vec(),
                };
            for v in variants {
                trae::auth::logout(v)?;
                println!("  {} logged out", v.client_str().green());
            }
            Ok(())
        }
        TraeSubcommand::Status { json } => {
            let mut status = serde_json::Map::new();
            for v in trae::auth::all_variants() {
                let has = trae::auth::has_credentials(v);
                if json {
                    status.insert(v.client_str().to_string(), serde_json::Value::Bool(has));
                } else {
                    println!(
                        "  {}: {}",
                        v.client_str(),
                        if has {
                            "authenticated".green()
                        } else {
                            "not authenticated".yellow()
                        }
                    );
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
            Ok(())
        }
        TraeSubcommand::Sync { since, include_aux } => {
            let days = since.unwrap_or(30);
            // Negative `days` would compute `now - (negative * 86400)` → a
            // future `start_time`, and zero collapses the query window to an
            // empty range. Reject both at the CLI boundary instead of
            // forwarding garbage to the sync layer.
            if days <= 0 {
                anyhow::bail!("--since must be a positive number of days (got {days})");
            }
            // Trae IDE and Trae Solo share account-level usage data, so we
            // always sync once using whichever credential source is available.
            let variants: Vec<trae::auth::TraeVariant> = trae::auth::all_variants()
                .into_iter()
                .filter(|v| trae::auth::has_credentials(*v))
                .collect();
            rt.block_on(trae::sync::run_trae_sync(&variants, days, include_aux))
        }
    }
}

fn run_capy_command(subcommand: CapySubcommand) -> Result<()> {
    match subcommand {
        CapySubcommand::Login { key, users } => capy::run_capy_login(key, users),
        CapySubcommand::Logout { purge_cache } => capy::run_capy_logout(purge_cache),
        CapySubcommand::Status { json } => capy::run_capy_status(json),
        CapySubcommand::Sync { json } => capy::run_capy_sync(json),
    }
}

fn run_devin_cloud_command(subcommand: DevinCloudSubcommand) -> Result<()> {
    match subcommand {
        DevinCloudSubcommand::Login { users } => devin_cloud::run_devin_cloud_login(users),
        DevinCloudSubcommand::Logout { purge_cache } => {
            devin_cloud::run_devin_cloud_logout(purge_cache)
        }
        DevinCloudSubcommand::Status { json } => devin_cloud::run_devin_cloud_status(json),
        DevinCloudSubcommand::Sync { json, full } => devin_cloud::run_devin_cloud_sync(json, full),
    }
}

fn run_factory_cloud_command(subcommand: FactoryCloudSubcommand) -> Result<()> {
    match subcommand {
        FactoryCloudSubcommand::Login {} => factory_cloud::run_factory_cloud_login(),
        FactoryCloudSubcommand::Logout { purge_cache } => {
            factory_cloud::run_factory_cloud_logout(purge_cache)
        }
        FactoryCloudSubcommand::Status { json } => factory_cloud::run_factory_cloud_status(json),
        FactoryCloudSubcommand::Sync { json, full } => {
            factory_cloud::run_factory_cloud_sync(json, full)
        }
    }
}

fn run_warp_command(subcommand: WarpSubcommand) -> Result<()> {
    match subcommand {
        WarpSubcommand::Login { token, cookie } => warp::run_warp_login(token, cookie),
        WarpSubcommand::Logout { purge_cache } => warp::run_warp_logout(purge_cache),
        WarpSubcommand::Status { json } => warp::run_warp_status(json),
        WarpSubcommand::Sync { json } => warp::run_warp_sync(json),
    }
}

fn run_hindsight_command(subcommand: HindsightSubcommand, home: Option<&str>) -> Result<()> {
    match subcommand {
        HindsightSubcommand::Sync {
            api,
            tenant,
            token,
            json,
        } => {
            let home_path = home.map(PathBuf::from);
            hindsight::run_hindsight_sync(hindsight::SyncHindsightOptions {
                api,
                tenant,
                token,
                json,
                home: home_path,
            })
        }
    }
}

fn format_tokens_with_commas(n: i64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut result = String::with_capacity(len + len / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(b as char);
    }
    result
}

struct CaptureCommandOutcome {
    exit_code: i32,
    timed_out: bool,
}

/// How long the stdout pump gets to finish draining a killed child's pipe.
///
/// Bounded because a *descendant* of the child may still hold the write end, in
/// which case the pump never reaches EOF and an unbounded wait hangs the whole
/// timeout (#1049). Two seconds because the ordinary case -- the pipe closing
/// with the child -- only has to move at most one pipe buffer, so anything past
/// a few milliseconds already means a descendant is holding it open.
const STDOUT_DRAIN_GRACE: Duration = Duration::from_secs(2);

fn run_capture_command(
    command: &str,
    args: &[String],
    output_path: &Path,
    timeout: Duration,
    header: Option<&str>,
) -> Result<CaptureCommandOutcome> {
    use std::io::{Read, Write};
    use std::process::Command;
    use std::thread;
    use std::time::Instant;

    let mut child = Command::new(command)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .stdin(std::process::Stdio::inherit())
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed to spawn '{}': {}", command, e))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to capture stdout from command"))?;

    let mut output_file = (|| -> Result<std::fs::File> {
        let mut output_file = std::fs::File::create(output_path).map_err(|e| {
            anyhow::anyhow!(
                "Failed to create output file '{}': {}",
                output_path.display(),
                e
            )
        })?;
        if let Some(header) = header {
            output_file
                .write_all(header.as_bytes())
                .and_then(|()| output_file.write_all(b"\n"))
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to write capture header to '{}': {}",
                        output_path.display(),
                        e
                    )
                })?;
        }
        Ok(output_file)
    })()
    .inspect_err(|_| {
        let _ = child.kill();
        let _ = child.wait();
    })?;

    // The pump reports completion over a channel rather than only through its
    // JoinHandle, so the timeout path below can wait for it with a bound.
    let (pump_done_tx, pump_done_rx) = std::sync::mpsc::channel::<Result<()>>();
    thread::spawn(move || {
        let result = (|| -> Result<()> {
            let mut reader = std::io::BufReader::new(stdout);
            let mut buffer = [0; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => return Ok(()),
                    Ok(n) => output_file
                        .write_all(&buffer[..n])
                        .map_err(|e| anyhow::anyhow!("Failed to write to output file: {}", e))?,
                    Err(e) => {
                        return Err(anyhow::anyhow!(
                            "Failed to read from subprocess stdout: {}",
                            e
                        ));
                    }
                }
            }
        })();
        // A panic drops the sender instead, surfacing as RecvError below.
        let _ = pump_done_tx.send(result);
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| anyhow::anyhow!("Failed to wait for subprocess: {}", e))?
        {
            break status;
        }

        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            break child
                .wait()
                .map_err(|e| anyhow::anyhow!("Failed to wait for timed-out subprocess: {}", e))?;
        }

        thread::sleep(Duration::from_millis(25));
    };

    if timed_out {
        // Wait, but with a bound. An unbounded wait hangs whenever a descendant
        // holds the pipe open (#1049); no wait at all loses output, because the
        // caller prints "Partial output saved" and then calls process::exit,
        // which does not wait for threads -- so anything the child had already
        // written but the pump had not yet copied would be dropped.
        //
        // A drain error is deliberately ignored: the run already failed on the
        // timeout, and the partial file is best-effort by definition.
        let _ = pump_done_rx.recv_timeout(STDOUT_DRAIN_GRACE);
    } else {
        // The child exited on its own, but that does NOT mean the pipe is closed:
        // a descendant it spawned can still hold the write end, and then the pump
        // never reaches EOF. This branch has no deadline behind it -- `timed_out`
        // is false precisely because the deadline was never reached -- so an
        // unbounded wait here hangs forever with nothing to rescue it. That was
        // true of the original unconditional join too, and #1166 only bounded the
        // timeout branch, so it survived both.
        //
        // Bound it by whatever is left of the caller's own deadline, plus the same
        // drain grace. Total wall time therefore stays within the configured
        // timeout plus the grace, whichever path is taken.
        let remaining = deadline.saturating_duration_since(Instant::now());
        match pump_done_rx.recv_timeout(remaining + STDOUT_DRAIN_GRACE) {
            Ok(pump_result) => pump_result?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Report rather than silently truncate: the child succeeded, so
                // returning Ok here would present a capture file we cannot show
                // is complete.
                return Err(anyhow::anyhow!(
                    "Subprocess '{}' exited but its stdout stayed open past the capture deadline, \
                     which happens when it leaves a background process holding the pipe. \
                     The output file may be incomplete.",
                    command
                ));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(anyhow::anyhow!("Subprocess stdout reader thread panicked"));
            }
        }
    }

    Ok(CaptureCommandOutcome {
        exit_code: status.code().unwrap_or(1),
        timed_out,
    })
}

/// Explicit model/provider hints for a Codex headless capture, taken only
/// from command flags before `--`. Only the parsed flag values are kept, so
/// prompts, URLs and other arguments never reach the capture header.
#[derive(Debug, Default, PartialEq, Eq)]
struct HeadlessHints {
    model: Option<String>,
    provider: Option<String>,
}

fn extract_headless_hints(source: &str, args: &[String]) -> HeadlessHints {
    if source != "codex" {
        return HeadlessHints::default();
    }
    let mut model: Option<String> = None;
    let mut local_provider: Option<String> = None;
    let mut saw_oss = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            break;
        }
        let next_value = |index: usize| -> Option<String> {
            args.get(index + 1).and_then(|value| {
                (!value.starts_with('-') && !value.trim().is_empty())
                    .then(|| value.trim().to_string())
            })
        };
        if arg == "--oss" {
            saw_oss = true;
        } else if arg == "--model" || arg == "-m" {
            if let Some(value) = next_value(index) {
                model = Some(value);
                index += 1;
            }
        } else if let Some(value) = arg.strip_prefix("--model=") {
            if !value.trim().is_empty() {
                model = Some(value.trim().to_string());
            }
        } else if arg == "--local-provider" {
            if let Some(value) = next_value(index) {
                local_provider = Some(value);
                index += 1;
            }
        } else if let Some(value) = arg.strip_prefix("--local-provider=") {
            if !value.trim().is_empty() {
                local_provider = Some(value.trim().to_string());
            }
        }
        index += 1;
    }
    HeadlessHints {
        model,
        provider: if saw_oss { local_provider } else { None },
    }
}

fn headless_hints_header(hints: &HeadlessHints) -> Option<String> {
    if hints.model.is_none() && hints.provider.is_none() {
        return None;
    }
    let mut object = serde_json::Map::new();
    object.insert(
        "type".to_string(),
        serde_json::Value::String("tokscale_headless_hints".to_string()),
    );
    if let Some(model) = &hints.model {
        object.insert(
            "model".to_string(),
            serde_json::Value::String(model.clone()),
        );
    }
    if let Some(provider) = &hints.provider {
        object.insert(
            "model_provider".to_string(),
            serde_json::Value::String(provider.clone()),
        );
    }
    Some(serde_json::Value::Object(object).to_string())
}

fn run_headless_command(
    source: &str,
    args: Vec<String>,
    format: Option<String>,
    output: Option<String>,
    no_auto_flags: bool,
) -> Result<()> {
    use chrono::Utc;
    use uuid::Uuid;

    let source_lower = source.to_lowercase();
    if source_lower != "codex" && source_lower != "mcode" {
        eprintln!("\n  Error: Unknown headless source '{}'.", source);
        eprintln!("  Supported sources are 'codex' and 'mcode'.\n");
        std::process::exit(1);
    }

    let resolved_format = match format {
        Some(f) if f == "json" || f == "jsonl" => f,
        Some(f) => {
            eprintln!("\n  Error: Invalid format '{}'. Use json or jsonl.\n", f);
            std::process::exit(1);
        }
        None => "jsonl".to_string(),
    };

    if source_lower == "mcode" && resolved_format != "jsonl" {
        eprintln!("\n  Error: MiniMax Code headless capture requires jsonl output.\n");
        std::process::exit(1);
    }

    let final_args = prepare_headless_args(&source_lower, args, no_auto_flags)?;

    let home_dir = crate::paths::home_dir()
        .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?;
    let headless_roots = get_headless_roots(&home_dir);

    let output_path = if let Some(custom_output) = output {
        let parent = Path::new(&custom_output)
            .parent()
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        custom_output
    } else {
        let root = headless_roots
            .first()
            .cloned()
            .unwrap_or_else(|| home_dir.join(".config/tokscale/headless"));
        let dir = root.join(&source_lower);
        std::fs::create_dir_all(&dir)?;

        let now = Utc::now();
        let timestamp = now.format("%Y-%m-%dT%H-%M-%S-%3fZ").to_string();
        let uuid_short = Uuid::new_v4()
            .to_string()
            .replace("-", "")
            .chars()
            .take(8)
            .collect::<String>();
        let filename = format!(
            "{}-{}-{}.{}",
            source_lower, timestamp, uuid_short, resolved_format
        );

        dir.join(filename).to_string_lossy().to_string()
    };

    let settings = tui::settings::Settings::load();
    let timeout = settings.get_native_timeout();

    use colored::Colorize;
    println!("\n  {}", "Headless capture".cyan());
    println!("  {}", format!("source: {}", source_lower).bright_black());
    println!("  {}", format!("output: {}", output_path).bright_black());
    println!(
        "  {}",
        format!("timeout: {}s", timeout.as_secs()).bright_black()
    );
    println!();

    let hint_header = headless_capture_header(&source_lower, &final_args);
    let outcome = run_capture_command(
        &source_lower,
        &final_args,
        Path::new(&output_path),
        timeout,
        hint_header.as_deref(),
    )?;

    if outcome.timed_out {
        eprintln!(
            "{}",
            format!("\n  Subprocess timed out after {}s", timeout.as_secs()).red()
        );
        eprintln!("{}", "  Partial output saved. Increase timeout with TOKSCALE_NATIVE_TIMEOUT_MS or settings.json".bright_black());
        println!();
        std::process::exit(124);
    }

    println!(
        "{}",
        format!("✓ Saved headless output to {}", output_path).green()
    );
    println!();

    if outcome.exit_code != 0 {
        std::process::exit(outcome.exit_code);
    }

    Ok(())
}

fn codex_option_end(args: &[String]) -> usize {
    args.iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len())
}

fn has_codex_json_flag(args: &[String]) -> bool {
    args[..codex_option_end(args)]
        .iter()
        .any(|arg| matches!(arg.as_str(), "--json" | "--experimental-json"))
}

fn headless_capture_header(source: &str, args: &[String]) -> Option<String> {
    // With --no-auto-flags the subprocess can emit plain text. Only add a
    // JSONL header when the subprocess is itself emitting JSONL.
    if source != "codex" || !has_codex_json_flag(args) {
        return None;
    }
    headless_hints_header(&extract_headless_hints(source, args))
}

fn prepare_headless_args(
    source: &str,
    mut args: Vec<String>,
    no_auto_flags: bool,
) -> Result<Vec<String>> {
    if no_auto_flags {
        return Ok(args);
    }

    if source == "codex" {
        if !has_codex_json_flag(&args) {
            args.insert(codex_option_end(&args), "--json".to_string());
        }
        return Ok(args);
    }

    let exec_index = args.iter().position(|arg| arg == "exec").ok_or_else(|| {
        anyhow::anyhow!("MiniMax Code headless capture requires the `exec` subcommand")
    })?;
    let has_output_format = args.iter().any(|arg| {
        arg == "--output-format"
            || arg.starts_with("--output-format=")
            || arg == "--format"
            || arg.starts_with("--format=")
    });
    if !has_output_format {
        args.splice(
            exec_index + 1..exec_index + 1,
            ["--output-format".to_string(), "stream-json".to_string()],
        );
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_state_follows_files_and_database_logs() {
        let dir = tempfile::tempdir().unwrap();
        let (log, db) = (dir.path().join("a.jsonl"), dir.path().join("b.db"));
        std::fs::write(&log, "1").unwrap();
        std::fs::write(&db, "1").unwrap();
        let paths = [log.clone(), db];
        let mut seen = vec![source_state(&paths)];
        assert_eq!(source_state(&paths), seen[0]);
        std::fs::write(&log, "12").unwrap();
        seen.push(source_state(&paths));
        std::fs::write(dir.path().join("b.db-wal"), "1").unwrap();
        seen.push(source_state(&paths));
        std::fs::remove_file(&log).unwrap();
        seen.push(source_state(&paths));
        let distinct: std::collections::HashSet<_> = seen.iter().collect();
        assert_eq!(distinct.len(), seen.len());
    }

    #[test]
    fn shared_hourly_includes_reasoning_and_names_no_client_or_model() {
        let report = tokscale_core::HourlyReport {
            entries: vec![tokscale_core::HourlyUsage {
                hour: "2026-12-23 14:00".to_owned(),
                clients: vec!["claude".to_owned()],
                models: vec!["private-model".to_owned()],
                input: 1,
                output: 2,
                cache_read: 3,
                cache_write: 4,
                message_count: 5,
                turn_count: 6,
                reasoning: 7,
                cost: 0.5,
            }],
            total_cost: 0.5,
            processing_time_ms: 12,
        };
        let body: serde_json::Value =
            serde_json::from_slice(&shared_hourly(&report).unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "entries": [{
                    "hour": "2026-12-23 14:00",
                    "input": 1,
                    "output": 2,
                    "cacheRead": 3,
                    "cacheWrite": 4,
                    "reasoning": 7,
                    "messageCount": 5,
                    "turnCount": 6,
                    "cost": 0.5,
                }],
                "totalCost": 0.5,
            })
        );
    }

    #[test]
    fn shared_usage_keeps_a_row_for_a_provider_that_failed() {
        use crate::commands::usage::{UsageFetchDiagnostic, UsageFetchReport, UsageOutput};

        let output: UsageOutput = serde_json::from_str(
            r#"{"provider":"Codex","plan":"Pro","email":"person@example.invalid","metrics":[]}"#,
        )
        .unwrap();
        let failed = |provider: &str| {
            UsageFetchDiagnostic::new(provider, None, "token in /home/example was rejected")
        };
        let body = shared_usage(UsageFetchReport {
            outputs: vec![output],
            diagnostics: vec![failed("Claude"), failed("Claude"), failed("Codex")],
        })
        .unwrap();
        let text = String::from_utf8(body.clone()).unwrap();
        assert!(!text.contains("example"), "{text}");
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["provider"], "Codex");
        assert!(rows[0].get("unavailable").is_none());
        assert_eq!(
            rows[1],
            serde_json::json!({"provider": "Claude", "metrics": [], "unavailable": true})
        );

        let only = shared_usage(UsageFetchReport {
            outputs: Vec::new(),
            diagnostics: vec![failed("Claude")],
        })
        .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&only).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["unavailable"], true);
        assert_eq!(shared_usage(UsageFetchReport::default()).unwrap(), b"[]");
    }

    #[test]
    fn shared_project_labels_never_hold_a_path() {
        let gone = "-Users-example-clients-secret";
        let windows = "C--Users-example-secret";
        let real = "/home/example/work/app";
        let copy = "/mnt/example/work/app";
        let labels = shared_project_labels([
            ("/home/example/tokscale", "tokscale ⑃ my-branch"),
            ("/home/example/a/site", "a/site"),
            (gone, gone),
            (windows, windows),
            (real, "app (/home/example/work/app)"),
            (copy, "app (/mnt/example/work/app)"),
            ("/home/example/Codex Chat", "/home/example/Codex Chat"),
        ]);
        assert!(
            labels.values().all(|label| !label.contains("example")),
            "{labels:?}"
        );
        assert_eq!(labels["/home/example/tokscale"], "tokscale ⑃ my-branch");
        assert_eq!(labels["/home/example/a/site"], "a/site");
        assert_eq!(labels[real], "app");
        assert_eq!(labels[copy], "app (2)");
        assert_eq!(labels["/home/example/Codex Chat"], "Codex Chat");
        assert_eq!(
            [&labels[gone], &labels[windows]].map(String::as_str),
            ["secret", "secret (2)"]
        );
    }
    use clap::Parser;
    use reqwest::StatusCode;
    use tokscale_core::{
        calculate_summary_v2, calculate_years_v2, ClientContributionV2, DailyContributionV2,
        DailyTotalsV2, GraphMeta, GraphResultV2, TokenBreakdown,
    };

    #[test]
    fn headless_capture_stops_child_on_output_setup_error() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("subprocess-survived");
        // The fixture stays silent so closing stdout cannot stop it before
        // it writes the marker.
        let marker_path = marker.to_str().unwrap();
        #[cfg(windows)]
        let (command, args) = (
            "powershell.exe",
            [
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                format!(
                    "Start-Sleep -Milliseconds 200; [IO.File]::WriteAllText('{}', 'survived')",
                    marker_path.replace('\'', "''"),
                ),
            ],
        );
        #[cfg(not(windows))]
        let (command, args) = (
            "/bin/sh",
            [
                "-c".to_string(),
                r#"sleep 0.2; printf survived > "$1""#.to_string(),
                "sh".to_string(),
                marker_path.to_string(),
            ],
        );
        // Linux can fail the header write after a successful open. Elsewhere
        // fail file creation to exercise the same child cleanup.
        #[cfg(target_os = "linux")]
        let (output, message) = (Path::new("/dev/full"), "Failed to write capture header");
        #[cfg(not(target_os = "linux"))]
        let (output, message) = (temp.path(), "Failed to create output file");
        let result =
            run_capture_command(command, &args, output, Duration::from_secs(5), Some("{}"));
        assert!(matches!(result, Err(ref error) if error.to_string().contains(message)));
        std::thread::sleep(Duration::from_secs(2));
        assert!(
            !marker.exists(),
            "the subprocess survived failed capture setup"
        );
    }

    #[test]
    fn headless_hints_do_not_change_raw_capture_output() {
        let args = ["exec", "-m", "fixture", "--", "--json"].map(str::to_string);
        let raw_args = prepare_headless_args("codex", args.to_vec(), true).unwrap();
        assert_eq!(raw_args, args);
        assert!(headless_capture_header("codex", &raw_args).is_none());

        let json_args = prepare_headless_args("codex", args.to_vec(), false).unwrap();
        assert_eq!(
            json_args,
            ["exec", "-m", "fixture", "--json", "--", "--json"]
        );
        assert!(headless_capture_header("codex", &json_args).is_some());

        let experimental = ["exec", "-m", "fixture", "--experimental-json"].map(str::to_string);
        let alias_args = prepare_headless_args("codex", experimental.to_vec(), false).unwrap();
        assert_eq!(alias_args, experimental);
        assert!(headless_capture_header("codex", &alias_args).is_some());
    }

    #[test]
    fn headless_hints_use_only_explicit_oss_flags_before_double_dash() {
        let args: Vec<String> = [
            "exec",
            "--ephemeral",
            "--json",
            "--oss",
            "--local-provider",
            "ollama",
            "-m",
            "muse-glimmer-1.5:latest",
            "--",
            "-m",
            "should-not-win",
            "--local-provider",
            "should-not-win",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            extract_headless_hints("codex", &args),
            HeadlessHints {
                model: Some("muse-glimmer-1.5:latest".to_string()),
                provider: Some("ollama".to_string()),
            }
        );
        let header = headless_hints_header(&extract_headless_hints("codex", &args)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&header).unwrap(),
            serde_json::json!({
                "type": "tokscale_headless_hints",
                "model": "muse-glimmer-1.5:latest",
                "model_provider": "ollama",
            })
        );
        // Equals forms work, and --local-provider without --oss is ignored.
        let eq_args: Vec<String> = [
            "exec",
            "--oss",
            "--local-provider=ollama",
            "--model=gpt-5.4",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            extract_headless_hints("codex", &eq_args),
            HeadlessHints {
                model: Some("gpt-5.4".to_string()),
                provider: Some("ollama".to_string()),
            }
        );
        let non_oss: Vec<String> = ["exec", "--local-provider", "ollama", "-m", "gpt-5.4"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            extract_headless_hints("codex", &non_oss),
            HeadlessHints {
                model: Some("gpt-5.4".to_string()),
                provider: None,
            }
        );
        assert_eq!(
            extract_headless_hints("mcode", &args),
            HeadlessHints::default()
        );
    }

    #[test]
    fn format_number_promotes_to_millions_at_the_rounding_boundary() {
        assert_eq!(format_number(999_949), "999.9K");
        assert_eq!(format_number(999_950), "1.0M");
        assert_eq!(format_number(1_500), "1.5K");
    }

    #[test]
    fn model_token_breakdown_json_preserves_all_buckets_in_camel_case() {
        let tokens = TokenBreakdown {
            input: 11,
            output: 22,
            cache_read: 33,
            cache_write: 44,
            cache_write_1h: 15,
            reasoning: 66,
        };
        let json = serde_json::to_value(ModelTokenBreakdownJson::from(tokens)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "input":11, "output":22, "cacheRead":33, "cacheWrite":44,
                "cacheWrite1h":15, "reasoning":66,
            })
        );
    }

    /// The overwhelming majority of the pricing sheet is at or above a cent
    /// per 1M tokens, and that output must not move.
    #[test]
    fn format_per_million_keeps_two_decimals_for_ordinary_prices() {
        // claude-sonnet-4 input/output, as `tokscale pricing` scales them.
        assert_eq!(format_per_million(0.000003 * 1_000_000.0), "3.00");
        assert_eq!(format_per_million(0.000015 * 1_000_000.0), "15.00");
        // Its cache read: $0.30, stored as a value that is not exactly 0.3 in
        // binary. The cent column has to survive that.
        assert_eq!(format_per_million(0.0000003 * 1_000_000.0), "0.30");
        assert_eq!(format_per_million(0.00000375 * 1_000_000.0), "3.75");
        assert_eq!(format_per_million(0.06), "0.06");
        assert_eq!(format_per_million(100.0), "100.00");
    }

    /// A model with no price is a different fact than a model with a small
    /// one, and `$0.00` belongs to the first.
    #[test]
    fn format_per_million_renders_absent_price_as_zero() {
        assert_eq!(format_per_million(0.0), "0.00");
    }

    /// The bug: below half a cent per 1M tokens, `{:.2}` rendered a real price
    /// as free. Values are the ones LiteLLM actually publishes.
    #[test]
    fn format_per_million_never_renders_a_real_price_as_free() {
        // perplexity/pplx-embed-v1-0.6b input.
        assert_eq!(format_per_million(0.000000004 * 1_000_000.0), "0.004");
        // fireworks_ai SSD-1B input, the cheapest key on the sheet.
        assert_eq!(format_per_million(0.00000000013 * 1_000_000.0), "0.00013");
        // tencent/deepseek-v4-pro cache read, whose input and output stay
        // visible — so a zero here reads as a real price, not a lost digit.
        assert_eq!(format_per_million(0.000000003625 * 1_000_000.0), "0.003625");
        // tencent/deepseek-v4-flash cache read.
        assert_eq!(format_per_million(0.0000000028 * 1_000_000.0), "0.0028");
        // meta/muse-spark-1.2-contributor cache read.
        assert_eq!(format_per_million(0.000000002 * 1_000_000.0), "0.002");
        // Its input and output are ordinary and must not change alongside.
        assert_eq!(format_per_million(0.000000435 * 1_000_000.0), "0.435");
    }

    /// gpt-5-nano and its four siblings sit at exactly $0.005 cache read.
    /// `5e-9 * 1e6` lands a hair above the rounding boundary in binary, so two
    /// decimals reported double the real price rather than half of it.
    #[test]
    fn format_per_million_shows_exact_half_cent_rather_than_doubling_it() {
        let rendered = format_per_million(0.000000005 * 1_000_000.0);
        assert_eq!(rendered, "0.005");
        assert_ne!(rendered, "0.01");
    }

    /// The property worth holding across the whole sheet, not just the keys
    /// that happen to break today: a nonzero price never reads as free.
    #[test]
    fn format_per_million_keeps_every_nonzero_price_visible() {
        let mut cost_per_token = 0.5;
        for _ in 0..40 {
            cost_per_token /= 10.0;
            let rendered = format_per_million(cost_per_token * 1_000_000.0);
            assert!(
                rendered.chars().any(|c| ('1'..='9').contains(&c)),
                "{cost_per_token:e} per token rendered as ${rendered}"
            );
        }
    }

    /// A report row priced below half a cent per 1M rounded to `$0.00/M` under
    /// `{:.2}`, which read as free. Negative cost is the missing-value marker
    /// rather than a bound: a refund is not a cheap rate.
    #[test]
    fn format_cost_per_million_renders_sub_cent_and_zero_cleanly() {
        assert_eq!(format_cost_per_million(0.0, 0), "—");
        assert_eq!(format_cost_per_million(-1.0, 100), "—");
        assert_eq!(format_cost_per_million(f64::NAN, 100), "—");
        assert_eq!(format_cost_per_million(f64::INFINITY, 100), "—");
        assert_eq!(format_cost_per_million(0.0, 1000), "$0.00/M");
        assert_eq!(format_cost_per_million(0.000004, 1000), "<$0.01/M");
        assert_eq!(format_cost_per_million(0.003625, 1_000_000), "<$0.01/M");
        assert_eq!(format_cost_per_million(0.005, 1_000_000), "<$0.01/M");
        assert_eq!(format_cost_per_million(0.0099, 1_000_000), "<$0.01/M");
        assert_eq!(format_cost_per_million(0.01, 1_000_000), "$0.01/M");
        assert_eq!(format_cost_per_million(15.0, 1_000_000), "$15.00/M");
    }

    #[test]
    fn mcode_headless_args_inject_stream_json_immediately_after_exec() {
        assert_eq!(
            prepare_headless_args(
                "mcode",
                vec!["exec".to_string(), "review this".to_string()],
                false,
            )
            .unwrap(),
            vec!["exec", "--output-format", "stream-json", "review this"]
        );
    }

    #[test]
    fn mcode_headless_args_preserve_explicit_format_and_no_auto_mode() {
        let explicit = vec![
            "exec".to_string(),
            "--output-format=json".to_string(),
            "review this".to_string(),
        ];
        assert_eq!(
            prepare_headless_args("mcode", explicit.clone(), false).unwrap(),
            explicit
        );
        assert_eq!(
            prepare_headless_args("mcode", vec!["version".to_string()], true).unwrap(),
            vec!["version"]
        );
        assert!(prepare_headless_args("mcode", vec!["version".to_string()], false).is_err());
    }

    #[test]
    fn test_parse_variant_arg_accepts_known_values() {
        assert_eq!(
            parse_variant_arg(Some("solo")).unwrap(),
            Some(trae::auth::TraeVariant::Solo)
        );
        assert_eq!(
            parse_variant_arg(Some("ide")).unwrap(),
            Some(trae::auth::TraeVariant::Ide)
        );
    }

    #[test]
    fn test_parse_variant_arg_none_when_omitted() {
        assert_eq!(parse_variant_arg(None).unwrap(), None);
    }

    #[test]
    fn test_parse_variant_arg_rejects_unknown_value() {
        // The earlier `Option`-returning version converted this to `None`
        // and the caller fell through to "all variants" — a typo like
        // `--variant slo` would log out every variant. Now we error out.
        let err = parse_variant_arg(Some("slo")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown variant"), "got: {msg}");
        assert!(msg.contains("slo"), "got: {msg}");
    }

    #[test]
    fn test_parse_variant_arg_rejects_empty_string() {
        assert!(parse_variant_arg(Some("")).is_err());
    }

    #[test]
    fn saturating_token_total_saturates_instead_of_overflowing() {
        // tokscale-core (PR #823) clamps corrupt per-field token buckets to
        // i64::MAX. The CLI display layer combines up to four such buckets
        // (input/output/cache_read/cache_write) into row and grand totals; a
        // plain `+` fold would panic in debug builds / wrap in release once
        // two clamped buckets are combined.
        assert_eq!(saturating_token_total(i64::MAX, i64::MAX, 0, 0), i64::MAX);
        assert_eq!(saturating_token_total(i64::MAX, 1, i64::MAX, 1), i64::MAX);
        // Real, non-overflowing counts still combine normally.
        assert_eq!(saturating_token_total(10, 20, 30, 40), 100);
    }

    #[test]
    fn monthly_token_field_totals_saturate_across_entries() {
        // MonthlyReportV2 has no precomputed grand totals, so the display layer
        // aggregates report.entries itself. Two entries each carrying a
        // clamped (i64::MAX) input bucket must not overflow that aggregation.
        let make = |input: i64, reasoning: i64| tokscale_core::MonthlyUsageV2 {
            month: "2026-07".to_string(),
            models: vec![],
            input,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning,
            message_count: 1,
            cost: 0.0,
        };
        let entries = vec![make(i64::MAX, 100), make(i64::MAX, 23)];
        let (total_input, total_output, total_cache_read, total_cache_write, total_reasoning) =
            monthly_token_field_totals(&entries);
        assert_eq!(total_input, i64::MAX);
        assert_eq!(total_output, 0);
        assert_eq!(total_cache_read, 0);
        assert_eq!(total_cache_write, 0);
        assert_eq!(total_reasoning, 123);
    }

    #[test]
    fn model_entry_total_tokens_saturates_a_single_entrys_buckets() {
        let entry = tokscale_core::ModelUsage {
            client: "antigravity-cli".to_string(),
            merged_clients: None,
            workspace_key: None,
            workspace_label: None,
            session_id: None,
            machine: None,
            model: "gemini-3-pro".to_string(),
            provider: "antigravity".to_string(),
            codex_ollama_tokens: None,
            input: i64::MAX,
            output: 0,
            cache_read: i64::MAX,
            cache_write: 0,
            reasoning: 0,
            message_count: 1,
            cost: 0.0,
            performance: tokscale_core::ModelPerformance::default(),
        };
        assert_eq!(model_entry_total_tokens(&entry), i64::MAX);
        let entry = tokscale_core::ModelUsage {
            input: i64::MAX - 1,
            cache_read: 0,
            reasoning: 2,
            ..entry
        };
        assert_eq!(model_entry_total_tokens(&entry), i64::MAX);
    }

    #[test]
    fn aggregate_model_report_saturates_cross_entry_total() {
        // model_entry_total_tokens already saturates each entry to i64::MAX;
        // folding two such entries with plain `.sum()` would still overflow.
        let make = || tokscale_core::ModelUsage {
            client: "antigravity-cli".to_string(),
            merged_clients: None,
            workspace_key: None,
            workspace_label: None,
            session_id: None,
            machine: None,
            model: "gemini-3-pro".to_string(),
            provider: "antigravity".to_string(),
            codex_ollama_tokens: None,
            input: i64::MAX,
            output: 0,
            cache_read: i64::MAX,
            cache_write: 0,
            reasoning: 0,
            message_count: 1,
            cost: 0.0,
            performance: tokscale_core::ModelPerformance::default(),
        };
        let entries = vec![make(), make()];
        let (total, performance) = aggregate_model_report(&entries);
        assert_eq!(total, i64::MAX);
        assert_eq!(performance.timed_tokens, 0);
    }

    #[test]
    fn client_token_total_saturates_instead_of_overflowing() {
        let tokens = TokenBreakdown {
            input: i64::MAX,
            output: 0,
            cache_read: i64::MAX,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        };
        assert_eq!(client_token_total(&tokens), i64::MAX);
    }

    fn token_breakdown(total_tokens: i64) -> TokenBreakdown {
        TokenBreakdown {
            input: total_tokens,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        }
    }

    fn daily_contribution(
        date: &str,
        total_tokens: i64,
        total_cost: f64,
        client: &str,
        model_id: &str,
    ) -> DailyContributionV2 {
        DailyContributionV2 {
            date: date.to_string(),
            totals: DailyTotalsV2 {
                tokens: total_tokens,
                cost: total_cost,
                messages: 1,
                cost_provenance: None,
            },
            intensity: 0,
            token_breakdown: token_breakdown(total_tokens),
            clients: vec![ClientContributionV2 {
                client: client.to_string(),
                model_id: model_id.to_string(),
                provider_id: "openai".to_string(),
                tokens: token_breakdown(total_tokens),
                cost: total_cost,
                messages: 1,
                cost_provenance: None,
            }],
            active_time_ms: None,
        }
    }

    fn graph_result_with_contributions(contributions: Vec<DailyContributionV2>) -> GraphResultV2 {
        GraphResultV2 {
            meta: GraphMeta {
                generated_at: "2026-03-24T00:00:00Z".to_string(),
                version: "test".to_string(),
                date_range_start: contributions
                    .first()
                    .map(|c| c.date.clone())
                    .unwrap_or_default(),
                date_range_end: contributions
                    .last()
                    .map(|c| c.date.clone())
                    .unwrap_or_default(),
                processing_time_ms: 0,
            },
            summary: calculate_summary_v2(&contributions),
            years: calculate_years_v2(&contributions),
            contributions,
            time_metrics: None,
            unpriced_submission_usage: Vec::new(),
            incomplete_cost_dates: std::collections::BTreeSet::new(),
            recount_proofs: std::collections::BTreeMap::new(),
            source_reads: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn serve_revision_ignores_row_order_and_generation_time() {
        let mut day = daily_contribution("2026-03-23", 100, 1.0, "claude", "claude-opus-5-5");
        let mut other = day.clients[0].clone();
        other.client = "codex".to_string();
        day.clients.push(other);
        let first = graph_result_with_contributions(vec![day.clone()]);

        day.clients.reverse();
        let mut reordered = graph_result_with_contributions(vec![day.clone()]);
        reordered.meta.generated_at = "2026-03-24T00:01:00Z".to_string();

        day.totals.tokens += 1;
        let changed = graph_result_with_contributions(vec![day]);

        let revision = |graph: &GraphResultV2| {
            serve_report(to_ts_token_contribution_data(graph, None, None))
                .unwrap()
                .revision
        };
        assert_eq!(revision(&first), revision(&reordered));
        assert_ne!(revision(&first), revision(&changed));

        let body = serve_report(to_ts_token_contribution_data(&reordered, None, None))
            .unwrap()
            .body;
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["meta"]["generatedAt"], "2026-03-24T00:01:00Z");
        assert_eq!(body["contributions"][0]["clients"][0]["client"], "claude");
    }

    // Tests below call `build_client_filter_with_defaults` directly with
    // an explicit `defaults` slice instead of `build_client_filter`, which
    // reads from `~/.config/tokscale/settings.json`. Reading host config
    // makes tests non-hermetic — a developer with their own
    // `defaultClients` set would break the assertions. The wrapper is
    // covered separately by tests that pass an explicit `&[]`.

    #[test]
    fn test_build_client_filter_all_false() {
        let flags = ClientFlags::default();
        assert_eq!(build_client_filter_with_defaults(flags, &[]), None);
    }

    /// The 32 per-client boolean flags removed in 4.0.0. After removal every
    /// one of these must produce a clap parse error — backward-compat parsing
    /// is intentionally gone (breaking change). Keep this list in sync with the
    /// flags deleted from `ClientFlags`.
    const REMOVED_LEGACY_CLIENT_FLAGS: [&str; 32] = [
        "opencode",
        "claude",
        "codex",
        "copilot",
        "gemini",
        "cursor",
        "amp",
        "codebuff",
        "droid",
        "openclaw",
        "hermes",
        "pi",
        "kimi",
        "qwen",
        "roocode",
        "kilocode",
        "kilo",
        "mux",
        "crush",
        "goose",
        "antigravity",
        "zed",
        "kiro",
        "trae",
        "warp",
        "cline",
        "gjc",
        "grok",
        "jcode",
        "commandcode",
        "micode",
        "synthetic",
    ];

    #[test]
    fn test_removed_legacy_client_flags_now_error() {
        for flag in REMOVED_LEGACY_CLIENT_FLAGS {
            let arg = format!("--{flag}");
            let result = Cli::try_parse_from(["tokscale", arg.as_str()]);
            assert!(
                result.is_err(),
                "expected `{arg}` to be rejected after removal, but it parsed"
            );
        }
    }

    #[test]
    fn test_canonical_client_still_parses_for_removed_flag_names() {
        // Every removed boolean flag name remains a valid `--client` value.
        for flag in REMOVED_LEGACY_CLIENT_FLAGS {
            let cli = Cli::try_parse_from(["tokscale", "--client", flag])
                .unwrap_or_else(|_| panic!("`--client {flag}` should parse"));
            assert_eq!(
                build_client_filter_with_defaults(cli.clients, &[]),
                Some(vec![flag.to_string()]),
                "`--client {flag}` should resolve to a single source"
            );
        }
    }

    #[test]
    fn test_canonical_client_parses_single_and_multi() {
        let cli = Cli::try_parse_from(["tokscale", "--client", "opencode"]).expect("parse ok");
        assert_eq!(
            build_client_filter_with_defaults(cli.clients, &[]),
            Some(vec!["opencode".to_string()])
        );

        let cli =
            Cli::try_parse_from(["tokscale", "--client", "opencode,claude"]).expect("parse ok");
        assert_eq!(
            build_client_filter_with_defaults(cli.clients, &[]),
            Some(vec!["opencode".to_string(), "claude".to_string()])
        );

        let cli = Cli::try_parse_from(["tokscale", "--client", "synthetic"]).expect("parse ok");
        assert_eq!(
            build_client_filter_with_defaults(cli.clients, &[]),
            Some(vec!["synthetic".to_string()])
        );
    }

    #[test]
    fn test_build_client_filter_canonical_clients_preserve_user_order() {
        // `--client claude,opencode,pi` should keep user-typed order so
        // downstream display (e.g. table grouping previews) is stable.
        let flags = ClientFlags {
            clients: vec![
                ClientFilter::Claude,
                ClientFilter::Opencode,
                ClientFilter::Pi,
            ],
        };
        assert_eq!(
            build_client_filter_with_defaults(flags, &[]),
            Some(vec![
                "claude".to_string(),
                "opencode".to_string(),
                "pi".to_string(),
            ])
        );
    }

    #[test]
    fn test_build_client_filter_canonical_dedups_repeats() {
        let flags = ClientFlags {
            clients: vec![
                ClientFilter::Claude,
                ClientFilter::Claude,
                ClientFilter::Opencode,
            ],
        };
        assert_eq!(
            build_client_filter_with_defaults(flags, &[]),
            Some(vec!["claude".to_string(), "opencode".to_string()])
        );
    }

    #[test]
    fn test_client_filter_as_filter_str_matches_client_id_for_overlap() {
        // Every ClientFilter variant except Synthetic and NineRouter must
        // agree with ClientId::as_str() so the core filter list stays
        // consistent.  NineRouter is a filter-only alias that maps to
        // ClientId::Gjc and intentionally has no matching ClientId of its own.
        for filter in ClientFilter::value_variants() {
            if matches!(filter, ClientFilter::Synthetic | ClientFilter::NineRouter) {
                continue;
            }
            let id = filter.as_filter_str();
            assert!(
                tokscale_core::ClientId::from_str(id).is_some(),
                "ClientFilter::{:?} -> {:?} has no matching ClientId",
                filter,
                id,
            );
        }
    }

    #[test]
    fn test_client_filter_to_client_id_round_trip() {
        // For every non-Synthetic filter:
        //   from_client_id(to_client_id(filter).unwrap()) == filter
        // and the canonical id strings agree.
        for filter in ClientFilter::value_variants() {
            match filter.to_client_id() {
                Some(id) => {
                    // NineRouter is a filter-only alias that maps to Gjc's
                    // scan root; it intentionally does not round-trip.
                    if !matches!(filter, ClientFilter::NineRouter) {
                        assert_eq!(
                            ClientFilter::from_client_id(id),
                            *filter,
                            "round-trip mismatch for {:?}",
                            filter
                        );
                        assert_eq!(
                            id.as_str(),
                            filter.as_filter_str(),
                            "id string drift between ClientId and ClientFilter for {:?}",
                            filter
                        );
                    }
                }
                None => {
                    // Synthetic is the only meta-client without a ClientId.
                    assert!(matches!(filter, ClientFilter::Synthetic));
                }
            }
        }
    }

    #[test]
    fn test_client_filter_nine_router_round_trip() {
        use tokscale_core::ClientId;
        // 9Router maps to Gjc scan roots and round-trips through
        // both the ClientId<->ClientFilter conversions and the id string.
        assert_eq!(ClientFilter::NineRouter.as_filter_str(), "9router");
        assert_eq!(ClientFilter::NineRouter.to_client_id(), Some(ClientId::Gjc));
        assert_eq!(
            ClientFilter::from_client_id(ClientId::Gjc),
            ClientFilter::Gjc
        );
        // --client gjc also round-trips correctly.
        assert_eq!(ClientFilter::Gjc.as_filter_str(), "gjc");
        assert_eq!(ClientFilter::Gjc.to_client_id(), Some(ClientId::Gjc));
        assert_eq!(
            ClientFilter::Gjc.to_client_id(),
            Some(ClientId::Gjc),
            "--client gjc should map to ClientId::Gjc"
        );
    }

    #[test]
    fn test_client_filter_order_matches_client_id_all() {
        // Picker rendering, --help possible-values listing, and any
        // future iteration over `ClientFilter::value_variants()` all
        // assume the variant order mirrors `ClientId::ALL` (with
        // Synthetic appended). Guard that invariant explicitly.
        let filters: Vec<ClientFilter> = ClientFilter::value_variants()
            .iter()
            .copied()
            .filter(|f| !matches!(f, ClientFilter::Synthetic | ClientFilter::NineRouter))
            .collect();
        let ids: Vec<tokscale_core::ClientId> = tokscale_core::ClientId::ALL.to_vec();
        assert_eq!(filters.len(), ids.len());
        for (filter, id) in filters.iter().zip(ids.iter()) {
            assert_eq!(
                filter.to_client_id(),
                Some(*id),
                "ClientFilter declaration order diverged from ClientId::ALL at {:?}",
                filter
            );
        }
        // Synthetic is the very last variant.
        assert_eq!(
            ClientFilter::value_variants().last().copied(),
            Some(ClientFilter::Synthetic)
        );
    }

    #[test]
    fn test_client_filter_from_filter_str_accepts_canonical_ids() {
        for filter in ClientFilter::value_variants() {
            let id = filter.as_filter_str();
            assert_eq!(ClientFilter::from_filter_str(id), Some(*filter));
        }
        assert_eq!(ClientFilter::from_filter_str("not-a-client"), None);
    }

    #[test]
    fn test_client_filter_default_set_excludes_non_distinct_clients() {
        // Synthetic detection is opt-in: it post-processes other clients'
        // sessions to re-attribute messages to a different bucket. The
        // pre-refactor default was "every ClientId, include_synthetic =
        // false"; default_set() must preserve that contract.
        //
        // NineRouter is likewise excluded: it's a CLI-level alias filter
        // for Gjc (`--client 9router` round-trips to `ClientId::Gjc`, see
        // test_client_filter_nine_router_round_trip), not a distinct
        // scannable client. Including it in the default set alongside Gjc
        // would not add coverage — it would just be a second name for the
        // same scan root.
        let default = ClientFilter::default_set();
        assert!(
            !default.contains(&ClientFilter::Synthetic),
            "default_set() must NOT include Synthetic — it is opt-in only"
        );
        assert!(
            !default.contains(&ClientFilter::NineRouter),
            "default_set() must NOT include NineRouter — it is a Gjc alias, not a distinct client"
        );
        // Every real, non-alias client must be present so first-launch
        // reports cover every integration the binary knows about.
        for filter in ClientFilter::value_variants() {
            if matches!(filter, ClientFilter::Synthetic | ClientFilter::NineRouter) {
                continue;
            }
            assert!(default.contains(filter), "default_set() missing {filter:?}");
        }
        // Size sanity: every variant minus Synthetic and the NineRouter alias.
        assert_eq!(
            default.len(),
            ClientFilter::value_variants().len() - 2,
            "default_set() size drifted from value_variants() - 2"
        );
    }

    #[test]
    fn test_resolve_default_tui_filter_set_uses_configured_defaults() {
        // When `defaultClients` is set, the warm-cache resolver must use
        // it verbatim — otherwise the warm cache would store every real
        // client while the next no-flag TUI launch wants only the configured
        // ones, producing a guaranteed cache miss.
        let configured = vec!["opencode".to_string(), "claude".to_string()];
        let set = resolve_default_tui_filter_set_with(&configured);
        let mut expected = std::collections::HashSet::new();
        expected.insert(ClientFilter::Opencode);
        expected.insert(ClientFilter::Claude);
        assert_eq!(set, expected);
    }

    #[test]
    fn test_resolve_default_tui_filter_set_falls_back_when_empty() {
        // No defaultClients configured → use the canonical default set.
        let set = resolve_default_tui_filter_set_with(&[]);
        assert_eq!(set, ClientFilter::default_set());
    }

    #[test]
    fn test_resolve_default_tui_filter_set_drops_unknown_ids() {
        // A stale settings.json entry (renamed/removed client) must not
        // crash; unknown ids are dropped and the resolver still produces
        // a usable filter set.
        let configured = vec!["opencode".to_string(), "not-a-real-client".to_string()];
        let set = resolve_default_tui_filter_set_with(&configured);
        let mut expected = std::collections::HashSet::new();
        expected.insert(ClientFilter::Opencode);
        assert_eq!(set, expected);
    }

    #[test]
    fn test_resolve_default_tui_filter_set_all_unknown_falls_back() {
        // If every configured id is invalid, treat as if nothing is
        // configured rather than producing an empty filter set (which
        // would mean "scan nothing", definitely not the intent).
        let configured = vec!["not-real".to_string(), "also-fake".to_string()];
        let set = resolve_default_tui_filter_set_with(&configured);
        assert_eq!(set, ClientFilter::default_set());
    }

    #[test]
    fn test_resolve_default_tui_filter_set_supports_synthetic() {
        // Power users who explicitly want synthetic detection on every
        // launch can put it in defaultClients.
        let configured = vec!["claude".to_string(), "synthetic".to_string()];
        let set = resolve_default_tui_filter_set_with(&configured);
        let mut expected = std::collections::HashSet::new();
        expected.insert(ClientFilter::Claude);
        expected.insert(ClientFilter::Synthetic);
        assert_eq!(set, expected);
    }

    #[test]
    fn test_build_client_filter_with_defaults_when_no_flags() {
        // No CLI flags + a defaultClients list → defaults apply.
        let flags = ClientFlags::default();
        let defaults = vec!["opencode".to_string(), "claude".to_string()];
        assert_eq!(
            build_client_filter_with_defaults(flags, &defaults),
            Some(vec!["opencode".to_string(), "claude".to_string()])
        );
    }

    #[test]
    fn test_build_client_filter_cli_overrides_defaults_completely() {
        // User passes --client → defaults must be ignored entirely
        // (no merge). This is the predictable semantics: "I asked for X,
        // give me X" not "I asked for X but you also added Y from settings".
        let flags = ClientFlags {
            clients: vec![ClientFilter::Codex],
        };
        let defaults = vec!["opencode".to_string(), "claude".to_string()];
        assert_eq!(
            build_client_filter_with_defaults(flags, &defaults),
            Some(vec!["codex".to_string()])
        );
    }

    #[test]
    fn test_build_client_filter_canonical_flag_overrides_defaults() {
        // A canonical `--client` value counts as "user passed something" →
        // defaults ignored. CLI flags always win over settings.json.
        let flags = ClientFlags {
            clients: vec![ClientFilter::Opencode],
        };
        let defaults = vec!["claude".to_string()];
        assert_eq!(
            build_client_filter_with_defaults(flags, &defaults),
            Some(vec!["opencode".to_string()])
        );
    }

    #[test]
    fn test_build_client_filter_defaults_dropped_for_unknown_ids() {
        // Stale settings entry (e.g. removed/renamed client) → silently
        // dropped, never errors. Ensures a typo never breaks tokscale.
        let flags = ClientFlags::default();
        let defaults = vec!["opencode".to_string(), "not-a-client".to_string()];
        assert_eq!(
            build_client_filter_with_defaults(flags, &defaults),
            Some(vec!["opencode".to_string()])
        );
    }

    #[test]
    fn test_build_client_filter_defaults_dedup_preserves_order() {
        let flags = ClientFlags::default();
        let defaults = vec![
            "claude".to_string(),
            "opencode".to_string(),
            "claude".to_string(),
        ];
        assert_eq!(
            build_client_filter_with_defaults(flags, &defaults),
            Some(vec!["claude".to_string(), "opencode".to_string()])
        );
    }

    #[test]
    fn test_build_client_filter_no_flags_no_defaults_returns_none() {
        let flags = ClientFlags::default();
        let defaults: Vec<String> = vec![];
        assert_eq!(build_client_filter_with_defaults(flags, &defaults), None);
    }

    #[test]
    fn test_client_filter_parses_lowercase_canonical_names() {
        // clap ValueEnum should accept the lowercase ids verbatim so
        // `--client opencode,claude` mirrors the legacy flag spelling.
        for filter in ClientFilter::value_variants() {
            let id = filter.as_filter_str();
            let parsed =
                <ClientFilter as ValueEnum>::from_str(id, true).expect("variant should parse");
            assert_eq!(parsed.as_filter_str(), id, "round-trip mismatch for {id}");
        }
    }

    #[test]
    fn test_client_flags_parses_canonical_form() {
        // End-to-end smoke test: ensure clap derives accept the new
        // `--client a,b` and `-c a -c b` shapes through the CLI parser.
        let cli =
            Cli::try_parse_from(["tokscale", "--client", "opencode,claude"]).expect("parse ok");
        assert_eq!(
            cli.clients.clients,
            vec![ClientFilter::Opencode, ClientFilter::Claude]
        );

        let cli =
            Cli::try_parse_from(["tokscale", "-c", "opencode", "-c", "claude"]).expect("parse ok");
        assert_eq!(
            cli.clients.clients,
            vec![ClientFilter::Opencode, ClientFilter::Claude]
        );
    }

    #[test]
    fn test_wrapped_parses_clients_view_flag() {
        let cli = Cli::try_parse_from(["tokscale", "wrapped"]).expect("parse ok");
        let Some(Commands::Wrapped {
            show_clients,
            agents,
            ..
        }) = cli.command
        else {
            panic!("expected wrapped command");
        };
        assert!(!show_clients);
        assert!(!agents);

        let cli = Cli::try_parse_from(["tokscale", "wrapped", "--clients"]).expect("parse ok");
        let Some(Commands::Wrapped { show_clients, .. }) = cli.command else {
            panic!("expected wrapped command");
        };
        assert!(show_clients);
    }

    #[test]
    fn test_wrapped_client_filter_coexists_with_clients_view_flag() {
        let cli =
            Cli::try_parse_from(["tokscale", "wrapped", "--client", "opencode"]).expect("parse ok");
        let Some(Commands::Wrapped {
            client_flags,
            show_clients,
            ..
        }) = cli.command
        else {
            panic!("expected wrapped command");
        };
        assert_eq!(client_flags.clients, vec![ClientFilter::Opencode]);
        assert!(!show_clients);

        let cli = Cli::try_parse_from(["tokscale", "wrapped", "--clients", "--client", "opencode"])
            .expect("parse ok");
        let Some(Commands::Wrapped {
            client_flags,
            show_clients,
            ..
        }) = cli.command
        else {
            panic!("expected wrapped command");
        };
        assert_eq!(client_flags.clients, vec![ClientFilter::Opencode]);
        assert!(show_clients);
    }

    #[test]
    fn test_client_flag_accepts_uppercase() {
        let cli =
            Cli::try_parse_from(["tokscale", "--client", "OPENCODE"]).expect("uppercase parses");
        assert_eq!(cli.clients.clients, vec![ClientFilter::Opencode]);

        let cli = Cli::try_parse_from(["tokscale", "-c", "Codebuff,Antigravity"])
            .expect("mixed-case parses");
        assert_eq!(
            cli.clients.clients,
            vec![ClientFilter::Codebuff, ClientFilter::Antigravity]
        );
    }

    #[test]
    fn test_client_flag_rejects_unknown_and_empty_values() {
        assert!(Cli::try_parse_from(["tokscale", "--client", "unknown"]).is_err());
        assert!(Cli::try_parse_from(["tokscale", "--client", ""]).is_err());
    }

    #[test]
    fn global_flags_work_on_either_side_of_the_subcommand() {
        for args in [
            ["--no-spinner", "--offline", "--home", "fixture", "models"],
            ["models", "--no-spinner", "--offline", "--home", "fixture"],
        ] {
            let cli = Cli::try_parse_from(["tokscale"].into_iter().chain(args)).unwrap();
            cli.validate_filter_placement().unwrap();
            assert!(cli.no_spinner && cli.offline);
            assert_eq!(cli.home.as_deref(), Some("fixture"));
        }
    }

    #[test]
    fn headless_source_filters_are_not_root_filters() {
        let args = [
            "--client",
            "codex",
            "--since",
            "2026-01-03",
            "--offline",
            "--home",
            "/source",
        ];
        let cli = Cli::try_parse_from(
            ["tokscale", "--no-spinner", "headless", "codex", "--"]
                .into_iter()
                .chain(args),
        )
        .unwrap();
        cli.validate_filter_placement().unwrap();
        assert!(!cli.offline);
        assert!(cli.home.is_none());
        let Some(Commands::Headless {
            args: forwarded, ..
        }) = cli.command
        else {
            panic!()
        };
        assert_eq!(forwarded, args);
    }

    #[test]
    fn submit_filter_placement() {
        let before = Cli::try_parse_from([
            "tokscale",
            "--no-spinner",
            "--client",
            "codex",
            "--since",
            "2026-01-03",
            "submit",
            "--dry-run",
        ])
        .unwrap();
        let error = before.validate_filter_placement().unwrap_err().to_string();
        assert!(error.contains("--client"));
        assert!(error.contains("--since"));
        assert!(error.contains("after the subcommand"));

        let after = Cli::try_parse_from([
            "tokscale",
            "--no-spinner",
            "submit",
            "--client",
            "codex",
            "--since",
            "2026-01-03",
            "--dry-run",
        ])
        .unwrap();
        after.validate_filter_placement().unwrap();
        let Some(Commands::Submit {
            clients,
            date,
            dry_run,
            ..
        }) = after.command
        else {
            panic!()
        };
        assert!(dry_run);
        assert_eq!(
            effective_submit_clients(build_submit_client_filter(clients)),
            ["codex"]
        );
        let (since, until) = build_date_filter_for_date(&date, chrono::NaiveDate::MIN);
        assert_eq!(since.as_deref(), Some("2026-01-03"));
        assert_eq!(until, None);
    }

    #[test]
    fn test_default_submit_clients_excludes_crush() {
        let clients = default_submit_clients();
        assert!(clients.contains(&"synthetic".to_string()));
        assert!(clients.contains(&"zed".to_string()));
        assert!(!clients.contains(&"crush".to_string()));
    }

    #[test]
    fn test_build_client_filter_with_defaults_uses_defaults_when_no_flags() {
        let flags = ClientFlags::default();
        let defaults = vec!["opencode".to_string(), "claude".to_string()];
        assert_eq!(
            build_client_filter_with_defaults(flags, &defaults),
            Some(vec!["opencode".to_string(), "claude".to_string()])
        );
    }

    #[test]
    fn test_build_client_filter_with_defaults_empty_defaults_returns_none() {
        let flags = ClientFlags::default();
        assert_eq!(build_client_filter_with_defaults(flags, &[]), None);
    }

    #[test]
    fn test_client_filter_goose_round_trip() {
        assert_eq!(
            ClientFilter::from_filter_str("goose"),
            Some(ClientFilter::Goose)
        );
        assert_eq!(ClientFilter::Goose.as_filter_str(), "goose");
        assert_eq!(
            ClientFilter::Goose.to_client_id(),
            Some(tokscale_core::ClientId::Goose)
        );
        assert_eq!(
            ClientFilter::from_client_id(tokscale_core::ClientId::Goose),
            ClientFilter::Goose
        );
    }

    #[test]
    fn test_client_filter_zed_round_trip() {
        assert_eq!(
            ClientFilter::from_filter_str("zed"),
            Some(ClientFilter::Zed)
        );
        assert_eq!(ClientFilter::Zed.as_filter_str(), "zed");
        assert_eq!(
            ClientFilter::Zed.to_client_id(),
            Some(tokscale_core::ClientId::Zed)
        );
        assert_eq!(
            ClientFilter::from_client_id(tokscale_core::ClientId::Zed),
            ClientFilter::Zed
        );
    }

    #[test]
    fn test_client_filter_default_set_includes_goose() {
        let default = ClientFilter::default_set();
        assert!(
            default.contains(&ClientFilter::Goose),
            "default_set() must include Goose so the no-filter path scans it"
        );
    }

    #[test]
    fn test_delete_submitted_data_command_parses() {
        let cli = Cli::try_parse_from(["tokscale", "delete-submitted-data"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::DeleteSubmittedData)));
    }

    #[test]
    fn test_codex_activity_command_parses() {
        let cli = Cli::try_parse_from(["tokscale", "codex", "activity", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Codex {
                subcommand: CodexSubcommand::Activity {
                    thread: None,
                    json: true
                }
            })
        ));
    }

    #[test]
    fn test_autosubmit_commands_parse() {
        let cli = Cli::try_parse_from([
            "tokscale",
            "autosubmit",
            "enable",
            "--interval",
            "2h",
            "--client",
            "opencode,claude",
            "--week",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Autosubmit {
                subcommand: commands::autosubmit::AutosubmitSubcommand::Enable(_)
            })
        ));

        let cli = Cli::try_parse_from(["tokscale", "autosubmit", "status", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Autosubmit {
                subcommand: commands::autosubmit::AutosubmitSubcommand::Status { json: true }
            })
        ));

        let cli = Cli::try_parse_from(["tokscale", "autosubmit", "run", "--force"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Autosubmit {
                subcommand: commands::autosubmit::AutosubmitSubcommand::Run { force: true }
            })
        ));

        let cli = Cli::try_parse_from(["tokscale", "autosubmit", "disable"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Autosubmit {
                subcommand: commands::autosubmit::AutosubmitSubcommand::Disable
            })
        ));
    }

    #[test]
    fn test_login_token_option_parses() {
        let cli = Cli::try_parse_from(["tokscale", "login", "--token", "tt_ci_token"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Login {
                token: Some(token)
            }) if token == "tt_ci_token"
        ));
    }

    #[test]
    fn test_interpret_delete_submitted_data_response_success() {
        let body = serde_json::json!({
            "deleted": true,
            "deletedSubmissions": 2
        });

        let outcome = interpret_delete_submitted_data_response(StatusCode::OK, &body).unwrap();
        match outcome {
            DeleteSubmittedDataOutcome::Deleted(count) => assert_eq!(count, 2),
            DeleteSubmittedDataOutcome::NotFound => panic!("expected deleted outcome"),
        }
    }

    #[test]
    fn test_interpret_delete_submitted_data_response_failure() {
        let body = serde_json::json!({
            "error": "Not authenticated"
        });

        let err = interpret_delete_submitted_data_response(StatusCode::UNAUTHORIZED, &body)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Failed (401 Unauthorized): Not authenticated"));
    }

    /// `--home` points at another device's profile, and every date-filtered
    /// command already builds its scanner settings from that profile — so the
    /// day keys it scans are in *that* device's pinned zone. Resolving "today"
    /// from this machine's settings instead selects the wrong day out of the
    /// right buckets, which is the inconsistency pinning exists to remove.
    ///
    /// Pacific/Kiritimati (UTC+14) and Pacific/Niue (UTC-11) are 25 hours
    /// apart, so they are never on the same calendar date. A helper that
    /// ignores its argument returns the same day for both homes.
    #[test]
    fn test_current_bucket_date_follows_the_home_overrides_pinned_zone() {
        use chrono::Datelike;

        fn home_pinned_to(zone: &str) -> tempfile::TempDir {
            let home = tempfile::TempDir::new().unwrap();
            let config = home.path().join(if cfg!(windows) {
                "AppData/Roaming/tokscale"
            } else {
                ".config/tokscale"
            });
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(
                config.join("settings.json"),
                format!(r#"{{"scanner":{{"bucketTimezone":"{zone}"}}}}"#),
            )
            .unwrap();
            home
        }

        let kiritimati_home = home_pinned_to("Pacific/Kiritimati");
        let niue_home = home_pinned_to("Pacific/Niue");

        let kiritimati =
            current_bucket_date(&Some(kiritimati_home.path().to_string_lossy().into_owned()));
        let niue = current_bucket_date(&Some(niue_home.path().to_string_lossy().into_owned()));
        let kiritimati_home_path = Some(kiritimati_home.path().to_string_lossy().into_owned());
        let niue_home_path = Some(niue_home.path().to_string_lossy().into_owned());
        let month = DateRangeFlags {
            month: true,
            ..DateRangeFlags::default()
        };
        let kiritimati_settings =
            tui::settings::load_scanner_settings_for_home(&kiritimati_home_path);
        let niue_settings = tui::settings::load_scanner_settings_for_home(&niue_home_path);
        let kiritimati_fixed_date = chrono::NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        let niue_fixed_date = chrono::NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let kiritimati_report_date = ResolvedReportDate::from_current_date(
            &month,
            kiritimati_settings,
            kiritimati_fixed_date,
        );
        let niue_report_date =
            ResolvedReportDate::from_current_date(&month, niue_settings, niue_fixed_date);
        let report_settings = tui::settings::load_scanner_settings_for_home(&kiritimati_home_path);
        let today = DateRangeFlags {
            today: true,
            ..DateRangeFlags::default()
        };
        let kiritimati_today = ResolvedReportDate::new(&today, &kiritimati_home_path);
        let niue_today = ResolvedReportDate::new(&today, &niue_home_path);

        assert_eq!(
            kiritimati,
            tokscale_core::BucketTimezone::from_pinned_name(Some("Pacific/Kiritimati")).today(),
            "the date filter must resolve today in the --home profile's pinned zone"
        );
        assert_ne!(
            kiritimati, niue,
            "two homes pinned 25 hours apart can never share a calendar date — \
             equal values mean the override was ignored"
        );
        assert_eq!(
            report_settings.bucket_timezone.as_deref(),
            Some("Pacific/Kiritimati"),
            "report must rebucket sessions with the --home profile's timezone"
        );
        let expected_kiritimati_today = kiritimati.to_string();
        let expected_niue_today = niue.to_string();
        assert_eq!(
            kiritimati_today.until.as_deref(),
            Some(expected_kiritimati_today.as_str()),
            "production date resolution must use the --home profile's pinned zone"
        );
        assert_eq!(
            niue_today.until.as_deref(),
            Some(expected_niue_today.as_str()),
            "production date resolution must use the --home profile's pinned zone"
        );
        assert_ne!(
            kiritimati_today.until, niue_today.until,
            "profiles 25 hours apart must resolve today to different dates"
        );
        let expected_kiritimati = kiritimati_fixed_date.to_string();
        let expected_niue = niue_fixed_date.to_string();
        let expected_kiritimati_start = kiritimati_fixed_date.with_day(1).unwrap().to_string();
        let expected_niue_start = niue_fixed_date.with_day(1).unwrap().to_string();
        let expected_kiritimati_label = kiritimati_fixed_date.format("%B %Y").to_string();
        let expected_niue_label = niue_fixed_date.format("%B %Y").to_string();
        assert_eq!(
            kiritimati_report_date.since.as_deref(),
            Some(expected_kiritimati_start.as_str()),
            "fixed-date month bounds must use the injected date"
        );
        assert_eq!(
            kiritimati_report_date.until.as_deref(),
            Some(expected_kiritimati.as_str()),
            "fixed-date month bounds must use the injected date"
        );
        assert_eq!(
            niue_report_date.since.as_deref(),
            Some(expected_niue_start.as_str()),
            "fixed-date month bounds must use the injected date"
        );
        assert_eq!(
            niue_report_date.until.as_deref(),
            Some(expected_niue.as_str()),
            "fixed-date month bounds must use the injected date"
        );
        assert_eq!(
            kiritimati_report_date.date_range.as_deref(),
            Some(expected_kiritimati_label.as_str())
        );
        assert_eq!(
            niue_report_date.date_range.as_deref(),
            Some(expected_niue_label.as_str())
        );
    }

    #[test]
    fn test_build_date_filter_custom_range() {
        let (since, until) = build_date_filter(
            &DateRangeFlags {
                since: Some("2024-01-01".to_string()),
                until: Some("2024-12-31".to_string()),
                ..DateRangeFlags::default()
            },
            &None,
        );
        assert_eq!(since, Some("2024-01-01".to_string()));
        assert_eq!(until, Some("2024-12-31".to_string()));
    }

    #[test]
    fn test_build_date_filter_no_filters() {
        let (since, until) = build_date_filter(&DateRangeFlags::default(), &None);
        assert_eq!(since, None);
        assert_eq!(until, None);
    }

    #[test]
    fn test_build_date_filter_today_uses_provided_local_date() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
        let (since, until) = build_date_filter_for_date(
            &DateRangeFlags {
                today: true,
                ..DateRangeFlags::default()
            },
            today,
        );
        assert_eq!(since, Some("2026-03-08".to_string()));
        assert_eq!(until, Some("2026-03-08".to_string()));
    }

    #[test]
    fn test_build_date_filter_yesterday_uses_provided_local_date() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
        let (since, until) = build_date_filter_for_date(
            &DateRangeFlags {
                yesterday: true,
                ..DateRangeFlags::default()
            },
            today,
        );
        assert_eq!(since, Some("2026-03-07".to_string()));
        assert_eq!(until, Some("2026-03-07".to_string()));
    }

    #[test]
    fn test_build_date_filter_week_uses_provided_local_date() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
        let (since, until) = build_date_filter_for_date(
            &DateRangeFlags {
                week: true,
                ..DateRangeFlags::default()
            },
            today,
        );
        assert_eq!(since, Some("2026-03-02".to_string()));
        assert_eq!(until, Some("2026-03-08".to_string()));
    }

    #[test]
    fn test_build_date_filter_month_uses_provided_local_date() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
        let (since, until) = build_date_filter_for_date(
            &DateRangeFlags {
                month: true,
                ..DateRangeFlags::default()
            },
            today,
        );
        assert_eq!(since, Some("2026-03-01".to_string()));
        assert_eq!(until, Some("2026-03-08".to_string()));
    }

    #[test]
    fn test_normalize_year_filter_with_year() {
        let year = normalize_year_filter(&DateRangeFlags {
            year: Some("2024".to_string()),
            ..DateRangeFlags::default()
        });
        assert_eq!(year, Some("2024".to_string()));
    }

    #[test]
    fn test_normalize_year_filter_with_today() {
        let year = normalize_year_filter(&DateRangeFlags {
            today: true,
            year: Some("2024".to_string()),
            ..DateRangeFlags::default()
        });
        assert_eq!(year, None);
    }

    #[test]
    fn test_normalize_year_filter_with_yesterday() {
        let year = normalize_year_filter(&DateRangeFlags {
            yesterday: true,
            year: Some("2024".to_string()),
            ..DateRangeFlags::default()
        });
        assert_eq!(year, None);
    }

    #[test]
    fn test_normalize_year_filter_with_week() {
        let year = normalize_year_filter(&DateRangeFlags {
            week: true,
            year: Some("2024".to_string()),
            ..DateRangeFlags::default()
        });
        assert_eq!(year, None);
    }

    #[test]
    fn test_normalize_year_filter_with_month() {
        let year = normalize_year_filter(&DateRangeFlags {
            month: true,
            year: Some("2024".to_string()),
            ..DateRangeFlags::default()
        });
        assert_eq!(year, None);
    }

    #[test]
    fn test_normalize_year_filter_no_year() {
        let year = normalize_year_filter(&DateRangeFlags::default());
        assert_eq!(year, None);
    }

    /// Parses `args` expecting failure; panics if parsing unexpectedly
    /// succeeds. Avoids `unwrap_err()` since `Cli` does not derive `Debug`.
    fn expect_parse_error(args: &[&str]) -> clap::Error {
        match Cli::try_parse_from(args) {
            Ok(_) => panic!("expected `{}` to fail to parse", args.join(" ")),
            Err(err) => err,
        }
    }

    #[test]
    fn test_date_shortcut_flags_conflict() {
        let err = expect_parse_error(&["tokscale", "--today", "--yesterday"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);

        let err = expect_parse_error(&["tokscale", "--week", "--month"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn test_date_shortcut_conflicts_with_since_until_year() {
        let err = expect_parse_error(&["tokscale", "--today", "--since", "2024-01-01"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);

        let err = expect_parse_error(&["tokscale", "--week", "--until", "2024-12-31"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);

        let err = expect_parse_error(&["tokscale", "--month", "--year", "2024"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn test_date_shortcut_conflict_applies_to_subcommands() {
        let err = expect_parse_error(&["tokscale", "models", "--today", "--yesterday"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn test_since_until_year_still_combine() {
        let cli = Cli::try_parse_from([
            "tokscale",
            "--since",
            "2024-01-01",
            "--until",
            "2024-12-31",
            "--year",
            "2024",
        ])
        .unwrap();
        assert_eq!(cli.date.since.as_deref(), Some("2024-01-01"));
        assert_eq!(cli.date.until.as_deref(), Some("2024-12-31"));
        assert_eq!(cli.date.year.as_deref(), Some("2024"));
    }

    #[test]
    fn test_format_tokens_with_commas_small() {
        assert_eq!(format_tokens_with_commas(123), "123");
    }

    #[test]
    fn test_format_tokens_with_commas_thousands() {
        assert_eq!(format_tokens_with_commas(1234), "1,234");
    }

    #[test]
    fn test_format_tokens_with_commas_millions() {
        assert_eq!(format_tokens_with_commas(1234567), "1,234,567");
    }

    #[test]
    fn test_format_tokens_with_commas_billions() {
        assert_eq!(format_tokens_with_commas(1234567890), "1,234,567,890");
    }

    #[test]
    fn test_format_tokens_with_commas_zero() {
        assert_eq!(format_tokens_with_commas(0), "0");
    }

    #[test]
    fn test_format_tokens_with_commas_negative() {
        assert_eq!(format_tokens_with_commas(-1234567), "-1,234,567");
    }

    #[test]
    fn test_format_currency_zero() {
        assert_eq!(format_currency(0.0), "$0.00");
    }

    #[test]
    fn test_format_currency_small() {
        assert_eq!(format_currency(12.34), "$12.34");
    }

    #[test]
    fn test_format_currency_large() {
        assert_eq!(format_currency(1234.56), "$1234.56");
    }

    #[test]
    fn test_format_currency_rounds() {
        assert_eq!(format_currency(12.345), "$12.35");
        assert_eq!(format_currency(12.344), "$12.34");
    }

    #[test]
    fn test_capitalize_client_opencode() {
        assert_eq!(capitalize_client("opencode"), "OpenCode");
    }

    #[test]
    fn test_capitalize_client_claude() {
        assert_eq!(capitalize_client("claude"), "Claude Code");
    }

    #[test]
    fn test_capitalize_client_codex() {
        assert_eq!(capitalize_client("codex"), "Codex CLI");
    }

    #[test]
    fn test_capitalize_client_cursor() {
        assert_eq!(capitalize_client("cursor"), "Cursor IDE");
    }

    #[test]
    fn test_capitalize_client_gemini() {
        assert_eq!(capitalize_client("gemini"), "Gemini CLI");
    }

    #[test]
    fn test_capitalize_client_amp() {
        assert_eq!(capitalize_client("amp"), "Amp");
    }

    #[test]
    fn test_capitalize_client_droid() {
        assert_eq!(capitalize_client("droid"), "Droid");
    }

    #[test]
    fn test_capitalize_client_crush() {
        assert_eq!(capitalize_client("crush"), "Crush");
    }

    #[test]
    fn test_capitalize_client_openclaw() {
        assert_eq!(capitalize_client("openclaw"), "OpenClaw");
    }

    #[test]
    fn test_capitalize_client_hermes() {
        assert_eq!(capitalize_client("hermes"), "Hermes Agent");
    }

    #[test]
    fn test_capitalize_client_codebuff() {
        assert_eq!(capitalize_client("codebuff"), "Codebuff");
    }

    #[test]
    fn test_capitalize_client_pi() {
        assert_eq!(capitalize_client("pi"), "Pi");
    }

    #[test]
    fn test_capitalize_client_jcode() {
        assert_eq!(capitalize_client("jcode"), "Jcode");
    }

    #[test]
    fn test_capitalize_client_muse() {
        assert_eq!(capitalize_client("muse"), "Muse Code");
    }

    #[test]
    fn test_capitalize_client_covers_every_registered_client() {
        for client in tokscale_core::ClientId::iter() {
            assert_eq!(capitalize_client(client.as_str()), client.display_name());
        }
    }

    #[test]
    fn test_capitalize_client_unknown() {
        assert_eq!(capitalize_client("unknown"), "unknown");
    }

    #[test]
    fn test_get_date_range_label_today() {
        let label = get_date_range_label_for_date(
            &DateRangeFlags {
                today: true,
                ..DateRangeFlags::default()
            },
            chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(),
        );
        assert_eq!(label, Some("Today".to_string()));
    }

    #[test]
    fn test_get_date_range_label_yesterday() {
        let label = get_date_range_label_for_date(
            &DateRangeFlags {
                yesterday: true,
                ..DateRangeFlags::default()
            },
            chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(),
        );
        assert_eq!(label, Some("Yesterday".to_string()));
    }

    #[test]
    fn test_get_date_range_label_week() {
        let label = get_date_range_label_for_date(
            &DateRangeFlags {
                week: true,
                ..DateRangeFlags::default()
            },
            chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(),
        );
        assert_eq!(label, Some("Last 7 days".to_string()));
    }

    #[test]
    fn test_get_date_range_label_month_uses_provided_local_date() {
        let label = get_date_range_label_for_date(
            &DateRangeFlags {
                month: true,
                ..DateRangeFlags::default()
            },
            chrono::NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(),
        );
        assert_eq!(label, Some("March 2026".to_string()));
    }

    #[test]
    fn test_get_date_range_label_year() {
        let label = get_date_range_label_for_date(
            &DateRangeFlags {
                year: Some("2024".to_string()),
                ..DateRangeFlags::default()
            },
            chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(),
        );
        assert_eq!(label, Some("2024".to_string()));
    }

    #[test]
    fn test_get_date_range_label_custom_since() {
        let label = get_date_range_label_for_date(
            &DateRangeFlags {
                since: Some("2024-01-01".to_string()),
                ..DateRangeFlags::default()
            },
            chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(),
        );
        assert_eq!(label, Some("from 2024-01-01".to_string()));
    }

    #[test]
    fn test_get_date_range_label_custom_until() {
        let label = get_date_range_label_for_date(
            &DateRangeFlags {
                until: Some("2024-12-31".to_string()),
                ..DateRangeFlags::default()
            },
            chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(),
        );
        assert_eq!(label, Some("to 2024-12-31".to_string()));
    }

    #[test]
    fn test_get_date_range_label_custom_range() {
        let label = get_date_range_label_for_date(
            &DateRangeFlags {
                since: Some("2024-01-01".to_string()),
                until: Some("2024-12-31".to_string()),
                ..DateRangeFlags::default()
            },
            chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(),
        );
        assert_eq!(label, Some("from 2024-01-01 to 2024-12-31".to_string()));
    }

    #[test]
    fn test_get_date_range_label_none() {
        let label = get_date_range_label_for_date(
            &DateRangeFlags::default(),
            chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(),
        );
        assert_eq!(label, None);
    }

    #[test]
    fn test_light_spinner_releases_stderr_between_frames() {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let spinner = LightSpinner::start_with_ready("Testing stderr locking...", Some(ready_tx));
        assert!(
            ready_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "spinner must render a frame before testing stderr access"
        );

        let (tx, rx) = std::sync::mpsc::channel();
        let writer = thread::spawn(move || {
            let _stderr = io::stderr().lock();
            tx.send(()).unwrap();
        });

        let acquired_while_running = rx.recv_timeout(Duration::from_secs(2)).is_ok();
        spinner.stop();
        writer.join().unwrap();
        assert!(
            acquired_while_running,
            "spinner must not hold stderr locked while idle"
        );
    }

    #[test]
    fn test_light_spinner_frame_0() {
        let frame = LightSpinner::frame(0);
        assert!(frame.contains(Glyphs::ascii_safe().scanner_active));
        assert!(frame.contains(Glyphs::ascii_safe().scanner_inactive));
    }

    #[test]
    fn test_light_spinner_frame_1() {
        let frame = LightSpinner::frame(1);
        assert!(frame.contains(Glyphs::ascii_safe().scanner_active));
        assert!(frame.contains(Glyphs::ascii_safe().scanner_inactive));
    }

    #[test]
    fn test_light_spinner_frame_2() {
        let frame = LightSpinner::frame(2);
        assert!(frame.contains(Glyphs::ascii_safe().scanner_active));
        assert!(frame.contains(Glyphs::ascii_safe().scanner_inactive));
    }

    #[test]
    fn test_light_spinner_scanner_state_forward_start() {
        let (position, forward) = LightSpinner::scanner_state(0);
        assert_eq!(position, 0);
        assert!(forward);
    }

    #[test]
    fn test_light_spinner_scanner_state_forward_mid() {
        let (position, forward) = LightSpinner::scanner_state(4);
        assert_eq!(position, 4);
        assert!(forward);
    }

    #[test]
    fn test_light_spinner_scanner_state_forward_end() {
        let (position, forward) = LightSpinner::scanner_state(7);
        assert_eq!(position, 7);
        assert!(forward);
    }

    #[test]
    fn test_light_spinner_scanner_state_hold_end() {
        let (position, forward) = LightSpinner::scanner_state(8);
        assert_eq!(position, 7);
        assert!(forward);
    }

    #[test]
    fn test_light_spinner_scanner_state_backward_start() {
        let (position, forward) = LightSpinner::scanner_state(17);
        assert_eq!(position, 6);
        assert!(!forward);
    }

    #[test]
    fn test_light_spinner_scanner_state_backward_end() {
        let (position, forward) = LightSpinner::scanner_state(23);
        assert_eq!(position, 0);
        assert!(!forward);
    }

    #[test]
    fn test_light_spinner_scanner_state_hold_start() {
        let (position, forward) = LightSpinner::scanner_state(24);
        assert_eq!(position, 0);
        assert!(!forward);
    }

    #[test]
    fn test_light_spinner_scanner_state_cycle_wrap() {
        // Total cycle = 8 + 9 + 7 + 30 = 54
        let (position1, forward1) = LightSpinner::scanner_state(0);
        let (position2, forward2) = LightSpinner::scanner_state(54);
        assert_eq!(position1, position2);
        assert_eq!(forward1, forward2);
    }

    fn client_contribution(
        client: &str,
        model_id: &str,
        provider_id: &str,
        total_tokens: i64,
        cost: f64,
        messages: i32,
    ) -> ClientContributionV2 {
        ClientContributionV2 {
            client: client.to_string(),
            model_id: model_id.to_string(),
            provider_id: provider_id.to_string(),
            tokens: token_breakdown(total_tokens),
            cost,
            messages,
            cost_provenance: None,
        }
    }

    fn day_with_clients(
        date: &str,
        token_breakdown_total: i64,
        clients: Vec<ClientContributionV2>,
    ) -> DailyContributionV2 {
        let tokens: i64 = clients.iter().map(|c| client_token_total(&c.tokens)).sum();
        let cost: f64 = clients.iter().map(|c| c.cost).sum();
        let messages: i32 = clients.iter().map(|c| c.messages).sum();
        DailyContributionV2 {
            date: date.to_string(),
            totals: DailyTotalsV2 {
                tokens,
                cost,
                messages,
                cost_provenance: None,
            },
            intensity: 0,
            token_breakdown: token_breakdown(token_breakdown_total),
            clients,
            active_time_ms: None,
        }
    }

    #[test]
    fn test_exclude_tokenless_cost_drops_offenders_and_keeps_the_rest() {
        // A token-bearing row shares the day with a tokenless cursor charge
        // (cost, no tokens) and a grandfathered premium-tool-call row.
        let mut graph = graph_result_with_contributions(vec![day_with_clients(
            "2025-05-28",
            100,
            vec![
                client_contribution("cursor", "claude-3.7-sonnet", "anthropic", 100, 0.03, 1),
                client_contribution("cursor", "auto", "cursor", 0, 0.04, 1),
                client_contribution("cursor", "premium-tool-call", "cursor", 0, 2.05, 44),
            ],
        )]);

        let excluded = exclude_tokenless_cost_contributions(&mut graph);

        // Only the tokenless `auto` row is dropped.
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].model_id, "auto");
        assert!((excluded[0].cost - 0.04).abs() < 1e-9);

        let day = &graph.contributions[0];
        assert_eq!(day.clients.len(), 2);
        assert!(day.clients.iter().all(|c| c.model_id != "auto"));
        // premium-tool-call is preserved (server carve-out).
        assert!(day
            .clients
            .iter()
            .any(|c| c.model_id == "premium-tool-call"));
        // Tokens untouched; cost/messages reduced by the dropped row only.
        assert_eq!(day.totals.tokens, 100);
        assert!((day.totals.cost - 2.08).abs() < 1e-9);
        assert_eq!(day.totals.messages, 45);
        assert!((graph.summary.total_cost - 2.08).abs() < 1e-9);
        assert_eq!(graph.summary.total_tokens, 100);
    }

    #[test]
    fn test_exclude_tokenless_cost_rebuilds_day_provenance_from_retained_rows() {
        let mut kept =
            client_contribution("cursor", "claude-3.7-sonnet", "anthropic", 100, 0.03, 1);
        kept.cost_provenance = Some(tokscale_core::CostProvenance::provider_reported());
        let mut dropped = client_contribution("cursor", "auto", "cursor", 0, 0.04, 1);
        dropped.cost_provenance = Some(tokscale_core::CostProvenance::estimated(
            tokscale_core::EstimateSource::Catalog,
        ));
        let empty = client_contribution("cursor", "empty", "cursor", 0, 0.0, 1);
        let mut day = day_with_clients("2025-05-28", 100, vec![kept, dropped, empty]);
        day.totals.cost_provenance = Some(tokscale_core::CostProvenance::mixed(None));
        let mut graph = graph_result_with_contributions(vec![day]);

        exclude_tokenless_cost_contributions(&mut graph);

        assert_eq!(
            graph.contributions[0].totals.cost_provenance,
            Some(tokscale_core::CostProvenance::provider_reported())
        );
        assert_eq!(
            graph.summary.cost_provenance(),
            tokscale_core::CostProvenance::provider_reported()
        );
    }

    #[test]
    fn test_exclude_tokenless_cost_zeroes_a_fully_tokenless_day() {
        let mut graph = graph_result_with_contributions(vec![day_with_clients(
            "2025-05-30",
            0,
            vec![
                client_contribution("cursor", "auto", "cursor", 0, 0.04, 1),
                client_contribution("cursor", "auto", "cursor", 0, 0.04, 1),
            ],
        )]);

        let excluded = exclude_tokenless_cost_contributions(&mut graph);

        assert_eq!(excluded.len(), 2);
        let day = &graph.contributions[0];
        assert!(day.clients.is_empty());
        assert_eq!(day.totals.cost, 0.0);
        assert_eq!(day.totals.tokens, 0);
        assert_eq!(graph.summary.total_cost, 0.0);
    }

    #[test]
    fn test_exclude_tokenless_cost_is_noop_without_offenders() {
        let mut graph = graph_result_with_contributions(vec![day_with_clients(
            "2025-05-28",
            100,
            vec![
                client_contribution("codex", "gpt-5", "openai", 100, 0.03, 1),
                // Grandfathered cursor legacy row must not be dropped.
                client_contribution("cursor", "premium-tool-call", "cursor", 0, 2.05, 44),
            ],
        )]);
        let original_cost = graph.summary.total_cost;

        let excluded = exclude_tokenless_cost_contributions(&mut graph);

        assert!(excluded.is_empty());
        assert_eq!(graph.contributions[0].clients.len(), 2);
        assert_eq!(graph.summary.total_cost, original_cost);
    }

    #[test]
    fn test_exclude_tokenless_cost_drops_warp_aggregate_requests() {
        let mut graph = graph_result_with_contributions(vec![day_with_clients(
            "2026-01-02",
            0,
            vec![client_contribution(
                "warp",
                "aggregate-requests",
                "warp",
                0,
                12.34,
                42,
            )],
        )]);

        let excluded = exclude_tokenless_cost_contributions(&mut graph);

        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].client, "warp");
        assert_eq!(excluded[0].model_id, "aggregate-requests");
        assert!(graph.contributions[0].clients.is_empty());
        assert_eq!(graph.summary.total_tokens, 0);
        assert_eq!(graph.summary.total_cost, 0.0);
    }

    #[test]
    fn test_submit_payload_includes_device_when_provided() {
        let graph = graph_result_with_contributions(vec![daily_contribution(
            "2026-12-31",
            20,
            2.50,
            "codex",
            "model-b",
        )]);
        let device = device::SubmitDevice {
            id: "dev_test".to_string(),
            name: Some("Test device".to_string()),
        };

        let payload = to_ts_token_contribution_data(&graph, Some(&device), None);

        assert_eq!(payload.device.as_ref().unwrap().id, "dev_test");
        assert_eq!(
            payload.device.as_ref().unwrap().name.as_deref(),
            Some("Test device")
        );
    }

    #[test]
    fn submit_payload_marks_only_incomplete_cost_days() {
        let mut graph = graph_result_with_contributions(vec![
            daily_contribution("2026-12-30", 10, 0.0, "opencode", "unknown"),
            daily_contribution("2026-12-31", 20, 2.50, "codex", "model-b"),
        ]);
        graph.incomplete_cost_dates.insert("2026-12-30".to_string());

        let payload = to_ts_token_contribution_data(&graph, None, None);
        assert_eq!(
            payload.contributions[0].totals.cost_is_complete,
            Some(false)
        );
        assert_eq!(payload.contributions[1].totals.cost_is_complete, None);

        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(
            json.pointer("/contributions/0/totals/costIsComplete"),
            Some(&serde_json::Value::Bool(false))
        );
        assert!(json
            .pointer("/contributions/1/totals/costIsComplete")
            .is_none());
    }

    #[test]
    fn submit_payload_serializes_cost_provenance_on_all_aggregates() {
        let mut day1 = daily_contribution("2026-12-30", 100, 1.50, "claude", "claude-sonnet-4-5");
        day1.totals.cost_provenance = Some(tokscale_core::CostProvenance::provider_reported());
        day1.clients[0].cost_provenance = Some(tokscale_core::CostProvenance::provider_reported());

        let mut day2 = daily_contribution("2026-12-31", 200, 2.00, "codex", "gpt-5");
        day2.totals.cost_provenance = Some(tokscale_core::CostProvenance::estimated(
            tokscale_core::EstimateSource::Catalog,
        ));
        day2.clients[0].cost_provenance = Some(tokscale_core::CostProvenance::estimated(
            tokscale_core::EstimateSource::Catalog,
        ));

        let mut graph = graph_result_with_contributions(vec![day1, day2]);
        graph.summary.cost_provenance = Some(tokscale_core::CostProvenance::mixed(None));
        graph.years[0].cost_provenance = Some(tokscale_core::CostProvenance::mixed(None));

        let payload = to_ts_token_contribution_data(&graph, None, None);
        let json = serde_json::to_value(&payload).unwrap();

        // summary
        assert_eq!(
            json.pointer("/summary/costProvenance"),
            Some(&serde_json::json!({ "kind": "mixed" }))
        );

        // years
        assert_eq!(
            json.pointer("/years/0/costProvenance"),
            Some(&serde_json::json!({ "kind": "mixed" }))
        );

        // contributions[0].totals and clients[0]
        assert_eq!(
            json.pointer("/contributions/0/totals/costProvenance"),
            Some(&serde_json::json!({ "kind": "providerReported" }))
        );
        assert_eq!(
            json.pointer("/contributions/0/clients/0/costProvenance"),
            Some(&serde_json::json!({ "kind": "providerReported" }))
        );

        // contributions[1].totals and clients[0]
        assert_eq!(
            json.pointer("/contributions/1/totals/costProvenance"),
            Some(&serde_json::json!({ "kind": "estimated", "estimateSource": "catalog" }))
        );
        assert_eq!(
            json.pointer("/contributions/1/clients/0/costProvenance"),
            Some(&serde_json::json!({ "kind": "estimated", "estimateSource": "catalog" }))
        );

        // existing fields preserved
        assert_eq!(
            json.pointer("/summary/totalCost"),
            Some(&serde_json::json!(3.5))
        );
        assert_eq!(
            json.pointer("/contributions/0/totals/cost"),
            Some(&serde_json::json!(1.5))
        );
        assert_eq!(
            json.pointer("/contributions/0/clients/0/cost"),
            Some(&serde_json::json!(1.5))
        );
    }

    /// Both payload builders call `discover_mcp_server_names(None)`, which falls
    /// back to `dirs::home_dir()` and reads the developer's own
    /// `~/.claude/.mcp.json`. That made the `mcpServers` assertion below depend
    /// on ambient state: on a machine with configured MCP servers the two
    /// payloads were compared while a *concurrent* test swapped `HOME` between
    /// the two calls, so the lists disagreed and the test failed — while
    /// passing alone and under a clean `HOME`.
    ///
    /// `serial_test` plus an isolated `HOME` makes the list empty and stable on
    /// every machine, which is what the assertion actually wants: the two
    /// payloads agree, whatever the list is.
    #[test]
    #[serial_test::serial]
    fn imported_graph_submits_as_backfill_without_device_or_scope() {
        let graph = graph_result_with_contributions(vec![daily_contribution(
            "2026-05-01",
            1_000,
            1.25,
            "claude",
            "claude-opus-4-8",
        )]);

        struct HomeRestore(Option<std::ffi::OsString>);
        impl Drop for HomeRestore {
            fn drop(&mut self) {
                unsafe {
                    match self.0.take() {
                        Some(value) => std::env::set_var("HOME", value),
                        None => std::env::remove_var("HOME"),
                    }
                }
            }
        }

        let home = tempfile::TempDir::new().unwrap();
        let _restore = HomeRestore(std::env::var_os("HOME"));
        unsafe { std::env::set_var("HOME", home.path()) };

        let json = serde_json::to_value(backfill_payload(&graph, "ccusage")).unwrap();
        assert_eq!(
            json.get("provenance"),
            Some(&serde_json::json!({ "origin": "backfill", "importer": "ccusage" }))
        );
        // No device: the server files it on the legacy row, where `origin` in
        // the ratchet key keeps it additive with scanned history.
        assert!(json.get("device").is_none());
        // No scan scope: a backfill never sets or advances a parser high-water.
        assert!(json.get("scanScope").is_none());
        assert_eq!(
            json.pointer("/contributions/0/date"),
            Some(&serde_json::json!("2026-05-01"))
        );

        // An ordinary scan payload stays unlabelled, and both carry the same
        // (local) MCP list, so a backfill doesn't clear the profile's.
        let scanned =
            serde_json::to_value(to_ts_token_contribution_data(&graph, None, None)).unwrap();
        assert!(scanned.get("provenance").is_none());
        assert_eq!(json.get("mcpServers"), scanned.get("mcpServers"));
        // The isolated home configures no MCP servers, so the agreed-on value
        // is absent rather than whatever this machine happens to have. Asserting
        // it pins the isolation itself: a future `HOME` leak shows up here
        // instead of as an intermittent inequality above.
        assert!(
            json.get("mcpServers").is_none(),
            "mcpServers leaked from outside the isolated HOME: {:?}",
            json.get("mcpServers")
        );
    }

    #[test]
    fn import_submit_drops_rows_this_machine_already_scanned() {
        let mut both = daily_contribution("2026-05-01", 100, 1.0, "claude", "claude-opus-4-8");
        let codex = daily_contribution("2026-05-01", 40, 0.5, "codex", "gpt-5.5");
        both.clients.extend(codex.clients);
        both.totals.tokens = 140;
        both.totals.cost = 1.5;
        both.totals.messages = 2;
        both.token_breakdown = token_breakdown(140);
        let mut imported = graph_result_with_contributions(vec![
            both,
            daily_contribution("2026-05-02", 70, 0.7, "claude", "claude-opus-4-8"),
        ]);
        // This machine's scan still has Claude on 05-01 (a different model even),
        // and nothing on 05-02.
        let local = graph_result_with_contributions(vec![daily_contribution(
            "2026-05-01",
            90,
            0.9,
            "claude",
            "claude-fable-5",
        )]);

        let dropped = drop_overlapping_rows(&mut imported, &local);
        assert_eq!(
            dropped,
            vec![("2026-05-01".to_string(), "claude".to_string())]
        );
        let may = &imported.contributions[0];
        assert_eq!(may.clients.len(), 1);
        assert_eq!(may.clients[0].client, "codex");
        assert_eq!(may.totals.tokens, 40);
        assert_eq!(may.token_breakdown.total(), 40);
        assert!((may.totals.cost - 0.5).abs() < 1e-9);
        assert_eq!(imported.summary.total_tokens, 110);
        assert_eq!(imported.contributions[1].totals.tokens, 70);

        // A day left with no clients disappears, and the range follows.
        let mut only_claude = graph_result_with_contributions(vec![
            daily_contribution("2026-05-01", 100, 1.0, "claude", "claude-opus-4-8"),
            daily_contribution("2026-05-02", 70, 0.7, "claude", "claude-opus-4-8"),
        ]);
        drop_overlapping_rows(&mut only_claude, &local);
        assert_eq!(only_claude.contributions.len(), 1);
        assert_eq!(only_claude.meta.date_range_start, "2026-05-02");
        assert_eq!(only_claude.summary.total_tokens, 70);
    }

    #[test]
    fn import_overlap_requires_matching_factory_lane_and_positive_local_tokens() {
        use tokscale_core::sessions::factory_cloud::{CLIENT_ID, SUBSCRIPTION_MODEL};

        let date = "2026-05-01";
        for (local_day, retained_model, retained_tokens) in [
            (
                daily_contribution(date, 12, 0.5, CLIENT_ID, "claude-sonnet-4-5"),
                SUBSCRIPTION_MODEL,
                90,
            ),
            (
                daily_contribution(date, 90, 0.0, CLIENT_ID, SUBSCRIPTION_MODEL),
                "gpt-5.5",
                40,
            ),
        ] {
            let subscription =
                client_contribution(CLIENT_ID, SUBSCRIPTION_MODEL, CLIENT_ID, 90, 0.0, 1);
            let analytics = client_contribution(CLIENT_ID, "gpt-5.5", "openai", 40, 0.5, 1);
            let mut imported = graph_result_with_contributions(vec![day_with_clients(
                date,
                130,
                vec![subscription, analytics],
            )]);
            let local = graph_result_with_contributions(vec![local_day]);

            assert_eq!(
                drop_overlapping_rows(&mut imported, &local),
                vec![(date.to_string(), CLIENT_ID.to_string())],
            );
            assert_eq!(imported.summary.total_tokens, retained_tokens);
            assert_eq!(imported.contributions[0].clients.len(), 1);
            assert_eq!(
                imported.contributions[0].clients[0].model_id,
                retained_model
            );
        }

        let mut imported = graph_result_with_contributions(vec![daily_contribution(
            date,
            90,
            0.0,
            CLIENT_ID,
            SUBSCRIPTION_MODEL,
        )]);
        let no_subscription = graph_result_with_contributions(vec![]);
        assert!(drop_overlapping_rows(&mut imported, &no_subscription).is_empty());
        let zero_subscription = graph_result_with_contributions(vec![daily_contribution(
            date,
            0,
            0.0,
            CLIENT_ID,
            SUBSCRIPTION_MODEL,
        )]);
        assert!(drop_overlapping_rows(&mut imported, &zero_subscription).is_empty());
        assert_eq!(imported.summary.total_tokens, 90);
    }

    /// F1: tokenless-cost exclusion can empty every client of a day. The
    /// import submit path must drop that day and recompute the graph (what
    /// `drop_overlapping_rows` already does after overlap drops), so a mixed
    /// import never uploads zero-usage backfill days with a stale date range.
    #[test]
    fn import_submit_drops_days_tokenless_exclusion_emptied() {
        let mut imported = graph_result_with_contributions(vec![
            // 05-01: real usage plus a cost-only Cursor charge.
            day_with_clients(
                "2026-05-01",
                100,
                vec![
                    client_contribution("cursor", "claude-3.7-sonnet", "anthropic", 100, 0.03, 1),
                    client_contribution("cursor", "auto", "cursor", 0, 0.04, 1),
                ],
            ),
            // 05-02: only cost-only charges — exclusion empties the whole day.
            day_with_clients(
                "2026-05-02",
                0,
                vec![client_contribution("cursor", "auto", "cursor", 0, 0.04, 1)],
            ),
        ]);

        let excluded = exclude_tokenless_cost_contributions(&mut imported);
        assert_eq!(excluded.len(), 2);
        // Exclusion alone leaves the emptied day in place.
        assert_eq!(imported.contributions.len(), 2);
        assert!(imported.contributions[1].clients.is_empty());

        normalize_graph_after_row_removal(&mut imported);

        assert_eq!(imported.contributions.len(), 1);
        assert_eq!(imported.contributions[0].date, "2026-05-01");
        assert_eq!(imported.meta.date_range_start, "2026-05-01");
        assert_eq!(imported.meta.date_range_end, "2026-05-01");
        assert_eq!(imported.summary.total_tokens, 100);
        assert!((imported.summary.total_cost - 0.03).abs() < 1e-9);
        assert_eq!(imported.summary.active_days, 1);
        assert_eq!(imported.years.len(), 1);
        assert_eq!(imported.years[0].range_start, "2026-05-01");
        assert_eq!(imported.years[0].range_end, "2026-05-01");
    }

    /// F1: an export whose rows are ALL cost-only (no tokens anywhere) must
    /// normalize to zero contributions, which is exactly what
    /// `run_import_command`'s "Nothing left to submit." early exit keys on —
    /// no payload is ever built or POSTed for it.
    #[test]
    fn import_submit_all_cost_only_normalizes_to_nothing_to_submit() {
        let mut imported = graph_result_with_contributions(vec![
            day_with_clients(
                "2026-05-01",
                0,
                vec![client_contribution("cursor", "auto", "cursor", 0, 0.04, 1)],
            ),
            day_with_clients(
                "2026-05-02",
                0,
                vec![client_contribution("cursor", "auto", "cursor", 0, 0.04, 1)],
            ),
        ]);

        let excluded = exclude_tokenless_cost_contributions(&mut imported);
        assert_eq!(excluded.len(), 2);

        normalize_graph_after_row_removal(&mut imported);

        assert!(imported.contributions.is_empty());
        assert_eq!(imported.summary.total_tokens, 0);
        assert_eq!(imported.summary.active_days, 0);
    }

    #[test]
    fn submit_scan_scope_separates_parser_identity_from_full_history() {
        let clients = vec!["codex".to_string(), "copilot".to_string()];
        let full = submit_scan_scope(Some(&clients), true, true).expect("full scope");
        let partial = submit_scan_scope(Some(&clients), false, true).expect("partial scope");

        assert!(full.full_history);
        assert!(!partial.full_history);
        assert_eq!(full.parser_versions, partial.parser_versions);
        assert_eq!(full.parser_versions.len(), 2);
        assert_eq!(
            full.parser_versions.get("copilot"),
            Some(&COPILOT_SUBMISSION_PARSER_VERSION)
        );
        assert!(!full.parser_versions.contains_key("claude"));
    }

    #[test]
    fn submit_scan_scope_gates_amp_full_history_on_cache_completeness() {
        let clients = vec!["amp".to_string(), "codex".to_string()];
        let incomplete = submit_scan_scope(Some(&clients), true, false).expect("scope");
        let complete = submit_scan_scope(Some(&clients), true, true).expect("scope");

        assert_eq!(
            incomplete.parser_versions.get("amp"),
            Some(&AMP_SUBMISSION_PARSER_VERSION)
        );
        assert!(!incomplete.full_history);
        assert!(!incomplete.full_history_clients.contains(&"amp".to_string()));
        assert!(incomplete
            .full_history_clients
            .contains(&"codex".to_string()));
        assert!(complete.full_history);
        assert!(complete.full_history_clients.contains(&"amp".to_string()));
    }

    #[test]
    fn submit_scan_scope_keeps_a_partial_client_filter_narrow() {
        let clients = vec!["codex".to_string()];
        let scope = submit_scan_scope(Some(&clients), true, true).expect("codex scope");

        assert_eq!(
            scope.parser_versions,
            std::collections::BTreeMap::from([("codex".to_string(), SUBMISSION_PARSER_VERSION)])
        );
    }

    #[test]
    fn submit_scan_scope_declares_micode_family_without_expanding_selection() {
        let clients = vec!["micode".to_string(), "micode-desktop".to_string()];
        for full_history in [true, false] {
            let scope = submit_scan_scope(Some(&clients), full_history, true).unwrap();
            let json = serde_json::to_value(&scope).unwrap();
            assert_eq!(json["parserVersions"]["micode"], 2);
            assert_eq!(json["parserVersions"]["micode-desktop"], 2);
            assert_eq!(json["fullHistory"], full_history);
            assert_eq!(scope.parser_versions.len(), 2);
        }

        for selected in ["micode", "micode-desktop"] {
            let scope = submit_scan_scope(Some(&[selected.to_string()]), true, true).unwrap();
            assert_eq!(
                scope.parser_versions,
                std::collections::BTreeMap::from([(
                    selected.to_string(),
                    MICODE_SUBMISSION_PARSER_VERSION,
                )])
            );
        }
    }

    /// Droid is bounded by the server's device/client lifetime high-water
    /// (`SUPPORTED_VERSIONED_PARSERS` in packages/frontend/src/lib/db/parserHighWater.ts),
    /// which accepts generation 1 for it. The submission generation is not the
    /// cache `parser_version`: re-attribution changes which day a token lands
    /// on, never the lifetime total, so no installed generation has to be
    /// frozen out. Declaring anything else here freezes every Droid submission
    /// server-side until the registry is bumped in lockstep.
    #[test]
    fn submit_scan_scope_declares_the_droid_generation_the_server_registers() {
        let clients = vec!["droid".to_string()];
        let scope = submit_scan_scope(Some(&clients), true, true).expect("droid scope");

        assert_eq!(scope.parser_versions.get("droid"), Some(&1));
    }

    /// Goose generation 2 moves recorded calls from the session's creation day
    /// to their usage-ledger day. The receiver replaces the Goose daily layout
    /// only from a full snapshot at that generation, so even a date-bounded
    /// submit must declare it and ship Goose complete.
    #[test]
    fn submit_scan_scope_declares_goose_generation_and_full_history() {
        let clients = vec!["codex".to_string(), "goose".to_string()];
        for full_history in [true, false] {
            let scope = submit_scan_scope(Some(&clients), full_history, true).expect("scope");
            assert_eq!(
                scope.parser_versions.get("goose"),
                Some(&GOOSE_SUBMISSION_PARSER_VERSION)
            );
            assert!(scope.full_history_clients.contains(&"goose".to_string()));
        }
        assert_eq!(GOOSE_SUBMISSION_PARSER_VERSION, 2);
    }

    /// The receiver registers generation 2 for the whole Antigravity family
    /// (`SUPPORTED_VERSIONED_PARSERS`) and freezes a family that declares two
    /// generations at once, so all three sources must move together.
    #[test]
    fn submit_scan_scope_declares_the_antigravity_family_generation() {
        let family = [
            "antigravity".to_string(),
            "antigravity-cli".to_string(),
            "antigravity-extension".to_string(),
        ];
        for full_history in [true, false] {
            let scope = submit_scan_scope(Some(&family), full_history, true).expect("scope");
            for client in &family {
                assert_eq!(scope.parser_versions.get(client), Some(&2), "{client}");
            }
        }
    }

    /// A date-bounded submit still ships the snapshot-integrity clients
    /// complete: `SUPPORTED_VERSIONED_PARSERS` and the atomic source families
    /// freeze on a partial snapshot, so scoping them by date would discard
    /// the window's usage instead of narrowing it. Bounded-growth clients
    /// stay filtered.
    #[test]
    fn submit_scan_scope_names_snapshot_clients_complete_on_a_partial_scan() {
        let clients = vec![
            "codex".to_string(),
            "copilot".to_string(),
            "droid".to_string(),
        ];
        let scope = submit_scan_scope(Some(&clients), false, true).expect("partial scope");

        assert!(!scope.full_history);
        assert_eq!(
            scope.full_history_clients,
            vec!["copilot".to_string(), "droid".to_string()]
        );
        assert!(!scope.full_history_clients.contains(&"codex".to_string()));
    }

    /// Amp only carries full-history authority when its thread export was
    /// complete; the same gate applies on a partial scan as on a full one.
    #[test]
    fn submit_scan_scope_partial_scan_still_gates_amp_on_cache_completeness() {
        let clients = vec!["amp".to_string(), "droid".to_string()];
        let incomplete = submit_scan_scope(Some(&clients), false, false).expect("scope");
        let complete = submit_scan_scope(Some(&clients), false, true).expect("scope");

        assert!(!incomplete.full_history_clients.contains(&"amp".to_string()));
        assert!(incomplete
            .full_history_clients
            .contains(&"droid".to_string()));
        assert!(complete.full_history_clients.contains(&"amp".to_string()));
    }

    /// Selecting one member of an atomic family on a bounded scan cannot
    /// satisfy the receiver's all-members completeness contract, so it must
    /// not be exempted — its messages stay inside the requested date window.
    /// With every member selected, the family ships complete as a unit.
    #[test]
    fn submit_scan_scope_partial_scan_skips_incomplete_atomic_families() {
        let solo = submit_scan_scope(Some(&["micode".to_string()]), false, true).expect("scope");
        assert!(solo.full_history_clients.is_empty());

        let solo_ag = submit_scan_scope(
            Some(&["antigravity-cli".to_string(), "codex".to_string()]),
            false,
            true,
        )
        .expect("scope");
        assert!(solo_ag.full_history_clients.is_empty());

        let family = vec!["micode".to_string(), "micode-desktop".to_string()];
        let together = submit_scan_scope(Some(&family), false, true).expect("scope");
        assert_eq!(together.full_history_clients, family);
    }

    /// The receiver budgets Cursor and Devin CLI growth per day, so a bounded
    /// submit ships only their window and declares each day it dates complete
    /// instead of shipping their whole history.
    #[test]
    fn submit_scan_scope_declares_per_day_clients_complete_by_day_on_a_partial_scan() {
        let clients = vec![
            "codex".to_string(),
            "cursor".to_string(),
            "devin-cli".to_string(),
        ];
        let scope = submit_scan_scope(Some(&clients), false, true).expect("scope");

        assert!(!scope.full_history);
        assert!(scope.full_history_clients.is_empty());
        assert_eq!(
            scope.complete_day_clients,
            vec!["cursor".to_string(), "devin-cli".to_string()]
        );
        assert_eq!(scope.parser_versions.get("cursor"), Some(&2));
        assert_eq!(scope.parser_versions.get("devin-cli"), Some(&2));

        let full = submit_scan_scope(Some(&clients), true, true).expect("scope");
        assert_eq!(full.full_history_clients, clients);
        assert!(full.complete_day_clients.is_empty());
    }

    /// The blocker class from #1414 applies to the bounded path too: a client
    /// the scan could only partially read must never be declared complete,
    /// even though the date-filter exemption already shipped what it could
    /// read. Withholding the declaration keeps the receiver's stored rows —
    /// an undeclared versioned parser freezes instead of replacing history.
    #[test]
    fn bounded_scan_withholds_declaration_from_partially_read_exempt_clients() {
        let clients = vec![
            "codex".to_string(),
            "cursor".to_string(),
            "devin-cli".to_string(),
            "droid".to_string(),
        ];
        let mut scope = submit_scan_scope(Some(&clients), false, true).expect("scope");
        assert_eq!(scope.full_history_clients, vec!["droid".to_string()]);
        assert_eq!(
            scope.complete_day_clients,
            vec!["cursor".to_string(), "devin-cli".to_string()]
        );

        let mut reads = std::collections::BTreeMap::new();
        for client in ["cursor", "droid"] {
            reads.insert(
                client.to_string(),
                tokscale_core::SourceReadSummary {
                    discovered: 2,
                    unreadable: 1,
                },
            );
        }
        withhold_coverage_for_clients(&mut scope, &incompletely_read_clients(&reads));

        assert!(!scope.full_history);
        assert!(scope.full_history_clients.is_empty());
        assert_eq!(scope.complete_day_clients, vec!["devin-cli".to_string()]);
        // Identity stays declared; only the unread clients lose completeness.
        assert_eq!(scope.parser_versions.get("cursor"), Some(&2));
    }

    #[test]
    fn full_history_note_names_only_bounded_clients_that_shipped_history() {
        let clients: Vec<String> = ["codex", "cursor", "droid", "copilot"]
            .iter()
            .map(|c| c.to_string())
            .collect();
        let bounded = submit_scan_scope(Some(&clients), false, true);
        let submitted = vec![
            "codex".to_string(),
            "cursor".to_string(),
            "droid".to_string(),
        ];

        assert_eq!(
            full_history_note(bounded.as_ref(), false, &submitted).as_deref(),
            Some("Full history: droid (the server counts these clients only from a complete snapshot)")
        );
        let full = submit_scan_scope(Some(&clients), true, true);
        assert_eq!(full_history_note(full.as_ref(), true, &submitted), None);
        assert_eq!(
            full_history_note(bounded.as_ref(), false, &["codex".to_string()]),
            None
        );
    }

    /// Generation 2 lowers both recounting clients: Devin CLI collapses
    /// request_id copies and Cursor collapses usageEventId snapshots. The
    /// receiver registers the same submission generation and freezes generation
    /// 1 only after a device transitions.
    #[test]
    fn submit_scan_scope_declares_the_recount_generations_the_server_registers() {
        let clients = vec!["cursor".to_string(), "devin-cli".to_string()];
        let scope = submit_scan_scope(Some(&clients), true, true).expect("recount scope");

        assert_eq!(scope.parser_versions.get("cursor"), Some(&2));
        assert_eq!(scope.parser_versions.get("devin-cli"), Some(&2));
        // The desktop surface parses an unrelated ACP stream and is unaffected
        // by the CLI request_id dedup; it keeps the default generation.
        let desktop = vec!["devin-desktop".to_string()];
        let scope = submit_scan_scope(Some(&desktop), true, true).expect("devin-desktop scope");
        assert_eq!(scope.parser_versions.get("devin-desktop"), Some(&1));
    }

    fn recount_cell(input: i64, cost: f64, messages: i32) -> tokscale_core::RecountProofCell {
        tokscale_core::RecountProofCell {
            tokens: tokscale_core::TokenBreakdown {
                input,
                ..Default::default()
            },
            cost,
            messages,
        }
    }

    /// The proof rides only on full-history authority and only for days the
    /// payload actually dates for that client: a bounded scan freezes on the
    /// receiver anyway, and a proof for a day the submission never covers
    /// could not be checked against the snapshot it claims to describe. The
    /// one exception is a day whose corrected side is empty, where "nothing
    /// submitted" IS the snapshot the proof describes.
    #[test]
    fn submit_payload_ships_recount_proofs_only_with_full_history_authority() {
        let mut graph = graph_result_with_contributions(vec![day_with_clients(
            "2026-10-08",
            350,
            vec![client_contribution(
                "devin-cli",
                "swe-2-high",
                "devin",
                350,
                3.5,
                7,
            )],
        )]);
        let mut proof = tokscale_core::ClientRecountProof::new();
        proof.entry("2026-10-08".to_string()).or_default().insert(
            "swe-2-high".to_string(),
            tokscale_core::RecountProofEntry {
                previous: recount_cell(400, 4.0, 8),
                corrected: recount_cell(350, 3.5, 7),
            },
        );
        // Excluded below: a day the contributions no longer carry.
        proof.entry("2026-10-01".to_string()).or_default().insert(
            "swe-2-high".to_string(),
            tokscale_core::RecountProofEntry {
                previous: recount_cell(10, 0.1, 1),
                corrected: recount_cell(10, 0.1, 1),
            },
        );
        // Kept below: every row of this day was a request_id duplicate of a
        // row the corrected generation dated elsewhere, so the day has no
        // contribution and yet its stored over-count still needs the proof.
        proof.entry("2026-10-02".to_string()).or_default().insert(
            "swe-2-high".to_string(),
            tokscale_core::RecountProofEntry {
                previous: recount_cell(25, 0.25, 2),
                corrected: recount_cell(0, 0.0, 0),
            },
        );
        graph.recount_proofs.insert("devin-cli".to_string(), proof);
        let clients = vec!["devin-cli".to_string()];

        let full = to_ts_token_contribution_data(
            &graph,
            None,
            submit_scan_scope(Some(&clients), true, true),
        );
        let json = serde_json::to_value(&full).unwrap();
        let proofs = &json["scanScope"]["recountProofs"]["devin-cli"];
        assert_eq!(
            proofs["2026-10-08"]["swe-2-high"]["previous"]["tokens"]["input"],
            400
        );
        assert_eq!(
            proofs["2026-10-08"]["swe-2-high"]["previous"]["messages"],
            8
        );
        assert_eq!(
            proofs["2026-10-08"]["swe-2-high"]["corrected"]["tokens"]["input"],
            350
        );
        assert_eq!(proofs["2026-10-08"]["swe-2-high"]["corrected"]["cost"], 3.5);
        assert!(proofs.get("2026-10-01").is_none());
        assert_eq!(
            proofs["2026-10-02"]["swe-2-high"]["previous"]["tokens"]["input"],
            25
        );
        assert_eq!(
            proofs["2026-10-02"]["swe-2-high"]["corrected"]["messages"],
            0
        );

        // A date-bounded submit ships only devin-cli's window, and the
        // receiver applies no proof from one.
        let bounded = to_ts_token_contribution_data(
            &graph,
            None,
            submit_scan_scope(Some(&clients), false, true),
        );
        let bounded_scope = bounded.scan_scope.as_ref().expect("bounded scope");
        assert!(!bounded_scope.full_history);
        assert!(bounded_scope.full_history_clients.is_empty());
        assert_eq!(bounded_scope.complete_day_clients, clients);
        assert!(bounded_scope.recount_proofs.is_none());
        let bounded_json = serde_json::to_value(&bounded).unwrap();
        assert_eq!(
            bounded_json["scanScope"]["completeDayClients"],
            serde_json::json!(["devin-cli"])
        );
        assert!(json["scanScope"].get("completeDayClients").is_none());

        // Full-history authority withheld for this client withholds its proof.
        let mut withheld = submit_scan_scope(Some(&clients), true, true).unwrap();
        withhold_coverage_for_clients(
            &mut withheld,
            &["devin-cli".to_string()].into_iter().collect(),
        );
        let payload = to_ts_token_contribution_data(&graph, None, Some(withheld));
        let scope = payload.scan_scope.as_ref().unwrap();
        assert!(!scope.full_history);
        assert!(scope.full_history_clients.is_empty());
        assert!(scope.recount_proofs.is_none());
    }

    #[test]
    fn cursor_payload_ships_only_snapshot_matching_proof_cells_with_authority() {
        let mut graph = graph_result_with_contributions(vec![day_with_clients(
            "2026-10-08",
            350,
            vec![client_contribution(
                "cursor",
                "gemini-4-argon-medium",
                "cursor",
                350,
                3.5,
                1,
            )],
        )]);
        let mut proof = tokscale_core::ClientRecountProof::new();
        proof.entry("2026-10-08".to_string()).or_default().insert(
            "gemini-4-argon-medium".to_string(),
            tokscale_core::RecountProofEntry {
                previous: recount_cell(900, 9.0, 3),
                corrected: recount_cell(350, 3.5, 1),
            },
        );
        // Submission strips tokenless cost rows after the core proof is built.
        // Model-granular filtering must not let this absent cell invalidate the
        // otherwise matching Cursor proof for the day.
        proof.entry("2026-10-08".to_string()).or_default().insert(
            "tokenless-model".to_string(),
            tokscale_core::RecountProofEntry {
                previous: recount_cell(0, 2.0, 2),
                corrected: recount_cell(0, 1.0, 1),
            },
        );
        // A genuinely all-duplicate cell has no submitted contribution and is
        // still required to heal the stored day.
        proof.entry("2026-10-07".to_string()).or_default().insert(
            "gemini-4-argon-medium".to_string(),
            tokscale_core::RecountProofEntry {
                previous: recount_cell(25, 0.25, 1),
                corrected: recount_cell(0, 0.0, 0),
            },
        );
        graph.recount_proofs.insert("cursor".to_string(), proof);
        let clients = vec!["cursor".to_string()];

        let full = to_ts_token_contribution_data(
            &graph,
            None,
            submit_scan_scope(Some(&clients), true, true),
        );
        let proofs = full
            .scan_scope
            .as_ref()
            .and_then(|scope| scope.recount_proofs.as_ref())
            .expect("Cursor proof ships with authority");
        let cursor = &proofs["cursor"];
        assert_eq!(
            cursor["2026-10-08"]["gemini-4-argon-medium"]
                .previous
                .tokens
                .input,
            900
        );
        assert!(!cursor["2026-10-08"].contains_key("tokenless-model"));
        assert_eq!(
            cursor["2026-10-07"]["gemini-4-argon-medium"]
                .corrected
                .messages,
            0
        );

        // A bounded request ships Cursor's window, which carries no proof.
        let bounded = to_ts_token_contribution_data(
            &graph,
            None,
            submit_scan_scope(Some(&clients), false, true),
        );
        assert!(bounded
            .scan_scope
            .as_ref()
            .is_some_and(|scope| scope.recount_proofs.is_none()));

        let mut withheld = submit_scan_scope(Some(&clients), true, true).unwrap();
        withhold_coverage_for_clients(&mut withheld, &["cursor".to_string()].into_iter().collect());
        let withheld = to_ts_token_contribution_data(&graph, None, Some(withheld));
        assert!(withheld
            .scan_scope
            .as_ref()
            .and_then(|scope| scope.recount_proofs.as_ref())
            .is_none());
    }

    /// `fullHistory` only ever meant "no date filter". A Devin database that
    /// fails to open yields an empty row set, indistinguishable from no usage,
    /// so the scan's source-read summary is what demotes the client: it keeps
    /// its declared generation but loses the authority to rewrite history.
    #[test]
    fn unreadable_sources_withhold_full_history_from_that_client_only() {
        let mut reads = std::collections::BTreeMap::new();
        reads.insert(
            "devin-cli".to_string(),
            tokscale_core::SourceReadSummary {
                discovered: 2,
                unreadable: 1,
            },
        );
        reads.insert(
            "claude".to_string(),
            tokscale_core::SourceReadSummary {
                discovered: 3,
                unreadable: 0,
            },
        );
        let incomplete = incompletely_read_clients(&reads);
        assert_eq!(incomplete.len(), 1);
        assert!(incomplete.contains("devin-cli"));

        let clients = vec!["claude".to_string(), "devin-cli".to_string()];
        let mut scope = submit_scan_scope(Some(&clients), true, true).unwrap();
        assert!(scope.full_history);
        withhold_coverage_for_clients(&mut scope, &incomplete);
        // Fail closed for receivers predating `fullHistoryClients`, but keep
        // the complete sibling's authority for receivers that read it.
        assert!(!scope.full_history);
        assert_eq!(scope.full_history_clients, vec!["claude".to_string()]);
        assert_eq!(scope.parser_versions.get("devin-cli"), Some(&2));

        // Nothing unreadable leaves the scope untouched.
        let mut intact = submit_scan_scope(Some(&clients), true, true).unwrap();
        withhold_coverage_for_clients(&mut intact, &std::collections::BTreeSet::new());
        assert!(intact.full_history);
        assert_eq!(intact.full_history_clients.len(), 2);
    }

    struct SubmitGraphEnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl Drop for SubmitGraphEnvRestore {
        fn drop(&mut self) {
            for (key, previous) in self.0.drain(..).rev() {
                unsafe {
                    match previous {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    // Call only from serial tests; HOME and pricing settings are process-wide.
    fn isolate_submit_graph_env(home: &Path, config: &Path) -> SubmitGraphEnvRestore {
        let values = [
            ("HOME", home.as_os_str().to_owned()),
            ("TOKSCALE_CONFIG_DIR", config.as_os_str().to_owned()),
            ("TOKSCALE_PRICING_CACHE_ONLY", "1".into()),
            ("TOKSCALE_EXTRA_DIRS", "".into()),
            ("TOKSCALE_HEADLESS_DIR", "".into()),
        ];
        let restore = SubmitGraphEnvRestore(
            values
                .iter()
                .map(|(key, _)| (*key, std::env::var_os(key)))
                .collect(),
        );
        for (key, value) in values {
            unsafe { std::env::set_var(key, value) };
        }
        restore
    }

    #[test]
    #[serial_test::serial]
    fn copilot_submission_recounts_only_a_complete_native_snapshot() {
        let home = tempfile::TempDir::new().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _restore = isolate_submit_graph_env(home.path(), config.path());
        let path = home
            .path()
            .join(".copilot/session-state/copilot-synthetic/events.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let fixture =
            include_str!("../../tokscale-core/tests/fixtures/copilot-native-inclusive.jsonl");
        std::fs::write(&path, fixture).unwrap();
        let clients = vec!["copilot".to_string()];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let scan = || {
            let graph = rt
                .block_on(tokscale_core::generate_source_graph_report_v2(
                    tokscale_core::ReportOptions {
                        home_dir: Some(home.path().to_string_lossy().into_owned()),
                        use_env_roots: false,
                        clients: Some(clients.clone()),
                        ..Default::default()
                    },
                ))
                .unwrap();
            let mut scope = submit_scan_scope(Some(&clients), true, true).unwrap();
            withhold_coverage_for_clients(
                &mut scope,
                &incompletely_read_clients(&graph.source_reads),
            );
            serde_json::to_value(to_ts_token_contribution_data(&graph, None, Some(scope))).unwrap()
        };
        let payload = scan();
        let scope = &payload["scanScope"];
        assert_eq!(scope["parserVersions"]["copilot"], 3);
        assert_eq!(scope["fullHistoryClients"], serde_json::json!(["copilot"]));
        let day = payload["contributions"][0]["date"].as_str().unwrap();
        let proof = &scope["recountProofs"]["copilot"][day]["gpt-6-luna"];
        let contribution = &payload["contributions"][0]["clients"][0];
        assert_eq!(proof["previous"]["tokens"]["output"], 802);
        assert_eq!(proof["corrected"]["tokens"]["output"], 349);
        assert_eq!(proof["corrected"]["tokens"], contribution["tokens"]);
        assert_eq!(proof["corrected"]["tokens"]["reasoning"], 453);
        assert_eq!(proof["previous"]["cost"], proof["corrected"]["cost"]);
        assert!((contribution["cost"].as_f64().unwrap() - 0.002_863_95).abs() < 1e-12);
        assert_eq!(payload["contributions"][0]["totals"]["tokens"], 52_647);

        std::fs::write(
            &path,
            format!("{fixture}{{\"type\":\"session.usage_record\",\n"),
        )
        .unwrap();
        let partial = scan();
        assert_eq!(partial["contributions"][0]["totals"]["tokens"], 52_647);
        assert_eq!(partial["scanScope"]["fullHistory"], false);
        assert_eq!(
            partial["scanScope"]["fullHistoryClients"],
            serde_json::json!([])
        );
        assert!(partial["scanScope"].get("recountProofs").is_none());
    }

    /// A readable SQLite COUNT is not proof that every Devin row decoded.
    /// Exercise the real source graph, then the same authority filtering and
    /// serializer as submit; a partial graph must not authorize history repair.
    #[test]
    #[serial_test::serial]
    fn partial_devin_graph_withholds_serialized_submission_authority() {
        let home = tempfile::TempDir::new().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _restore = isolate_submit_graph_env(home.path(), config.path());

        let db = home.path().join(".local/share/devin/cli/sessions.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, working_directory TEXT, title TEXT);
             CREATE TABLE message_nodes (row_id INTEGER PRIMARY KEY, session_id TEXT, chat_message TEXT, created_at INTEGER);
             INSERT INTO sessions VALUES ('sess', 'gpt-5', '/tmp/project', 'Task');",
        ).unwrap();
        // The duplicate supplies a genuine recount proof on a complete read.
        for _ in 0..2 {
            conn.execute(
                "INSERT INTO message_nodes (session_id, chat_message, created_at) VALUES ('sess', ?1, 1700000000)",
                [r#"{"role":"assistant","metadata":{"request_id":"req-1","metrics":{"input_tokens":67,"output_tokens":103}}}"#],
            ).unwrap();
        }
        let cursor_dir = home.path().join("imports/cursor");
        std::fs::create_dir_all(&cursor_dir).unwrap();
        std::fs::write(
            cursor_dir.join("usage.json"),
            serde_json::to_vec(&serde_json::json!({
                "usageEventsDisplay": [{
                    "timestamp": "1700000000000",
                    "model": "gpt-5",
                    "chargedCents": 1.0,
                    "tokenUsage": {"inputTokens": 11, "outputTokens": 7, "totalCents": 1.0},
                    "conversationId": "complete-sibling",
                    "usageEventId": "cursor-event"
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let clients = vec!["cursor".to_string(), "devin-cli".to_string()];
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let scan = || {
            // This public source-only graph uses the same streaming parser and
            // SourceReadSummary as submission, without remote pricing fetches.
            runtime
                .block_on(tokscale_core::generate_source_graph_report_v2(
                    tokscale_core::ReportOptions {
                        home_dir: Some(home.path().to_str().unwrap().to_string()),
                        use_env_roots: false,
                        clients: Some(clients.clone()),
                        scanner_settings: tokscale_core::scanner::ScannerSettings {
                            extra_scan_paths: [("cursor".to_string(), vec![cursor_dir.clone()])]
                                .into_iter()
                                .collect(),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ))
                .unwrap()
        };
        let payload = |graph: &tokscale_core::GraphResultV2, full_history| {
            let mut scope = submit_scan_scope(Some(&clients), full_history, true).unwrap();
            withhold_coverage_for_clients(
                &mut scope,
                &incompletely_read_clients(&graph.source_reads),
            );
            serde_json::to_value(to_ts_token_contribution_data(graph, None, Some(scope))).unwrap()
        };

        let complete = scan();
        assert!(complete.source_reads["devin-cli"].complete());
        assert!(complete.source_reads["cursor"].complete());
        assert_eq!(complete.source_reads["cursor"].discovered, 1);
        let full = payload(&complete, true);
        assert_eq!(full["scanScope"]["fullHistory"], true);
        assert!(full["scanScope"]["recountProofs"]["devin-cli"].is_object());
        let bounded = payload(&complete, false);
        assert_eq!(
            bounded["scanScope"]["completeDayClients"],
            serde_json::json!(["cursor", "devin-cli"])
        );

        for broken_row in ["X'FF'", "'{invalid json'"] {
            conn.execute_batch(&format!(
                "DELETE FROM message_nodes WHERE row_id = 3;
                 INSERT INTO message_nodes VALUES (3, 'sess', {broken_row}, 1700000000);"
            ))
            .unwrap();
            let partial = scan();
            assert!(
                partial.contributions.iter().any(|day| {
                    day.clients
                        .iter()
                        .any(|client| client.client == "devin-cli")
                }),
                "readable Devin usage must remain available for local display"
            );
            for full_history in [true, false] {
                let json = payload(&partial, full_history);
                let scope = &json["scanScope"];
                assert_eq!(
                    scope["fullHistory"], false,
                    "{broken_row}: partial history must not be authoritative"
                );
                for field in ["fullHistoryClients", "completeDayClients"] {
                    assert!(
                        scope[field].as_array().is_none_or(|clients| {
                            !clients.iter().any(|client| client == "devin-cli")
                        }),
                        "{broken_row}: Devin must be absent from {field}: {scope}"
                    );
                }
                assert!(scope["recountProofs"].get("devin-cli").is_none());
                assert_eq!(scope["parserVersions"]["devin-cli"], 2);
                if full_history {
                    assert_eq!(scope["fullHistoryClients"], serde_json::json!(["cursor"]));
                    assert!(scope["recountProofs"]["cursor"].is_object());
                } else {
                    assert_eq!(scope["completeDayClients"], serde_json::json!(["cursor"]));
                }
            }
            assert!(!partial.source_reads["devin-cli"].complete());
            assert!(partial.source_reads["cursor"].complete());
        }

        // Repairing the unreadable row restores authority; no partial warm
        // cache may keep serving an incomplete snapshot after the repair.
        conn.execute("DELETE FROM message_nodes WHERE row_id = 3", [])
            .unwrap();
        let repaired = payload(&scan(), true);
        assert_eq!(repaired["scanScope"]["fullHistory"], true);
        assert!(repaired["scanScope"]["recountProofs"]["devin-cli"].is_object());
    }

    /// The tip is advice for a person at a prompt. Autosubmit's stdout is the
    /// scheduler log (`StandardOutPath` in the launchd plist), so printing it
    /// there is pure noise on every scheduled run.
    #[test]
    fn client_scope_tip_is_interactive_only() {
        assert!(should_suggest_client_scope_tip(
            SubmitMode::Interactive,
            false,
            true
        ));
        assert!(!should_suggest_client_scope_tip(
            SubmitMode::Autosubmit,
            false,
            true
        ));
    }

    /// Nothing left to suggest once the scan is already narrowed, and the
    /// bounded runs are not the slow default the tip exists for.
    #[test]
    fn client_scope_tip_stays_quiet_once_the_scan_is_narrowed() {
        assert!(!should_suggest_client_scope_tip(
            SubmitMode::Interactive,
            true,
            true
        ));
        assert!(!should_suggest_client_scope_tip(
            SubmitMode::Interactive,
            false,
            false
        ));
    }

    #[test]
    #[cfg(target_os = "macos")]
    #[serial_test::serial]
    fn test_load_star_cache_falls_back_to_legacy_macos_path() {
        // Existing macOS users have star-cache.json at the pre-#468 path under
        // `~/Library/Application Support/tokscale/`. After upgrade, the read
        // path moves to `~/.config/tokscale/`, so without the legacy fallback
        // load_star_cache returns None and the user gets re-prompted to star
        // the repo even though they already starred it.
        use std::env;
        let temp = tempfile::TempDir::new().unwrap();
        let prev_home = env::var_os("HOME");
        let prev_override = env::var_os("TOKSCALE_CONFIG_DIR");
        unsafe {
            env::set_var("HOME", temp.path());
            env::remove_var("TOKSCALE_CONFIG_DIR");
        }

        let legacy_dir = temp.path().join("Library/Application Support/tokscale");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("star-cache.json"),
            r#"{"username":"junhoyeo","hasStarred":true,"checkedAt":"2025-01-12T03:48:00Z"}"#,
        )
        .unwrap();

        let new_path = temp.path().join(".config/tokscale/star-cache.json");
        assert!(!new_path.exists());

        let cache = load_star_cache("junhoyeo");
        assert!(
            cache.is_some(),
            "legacy macOS star-cache.json must satisfy load_star_cache after upgrade"
        );
        let cache = cache.unwrap();
        assert_eq!(cache.username, "junhoyeo");
        assert!(cache.has_starred);

        unsafe {
            match prev_home {
                Some(v) => env::set_var("HOME", v),
                None => env::remove_var("HOME"),
            }
            match prev_override {
                Some(v) => env::set_var("TOKSCALE_CONFIG_DIR", v),
                None => env::remove_var("TOKSCALE_CONFIG_DIR"),
            }
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    #[serial_test::serial]
    fn test_load_star_cache_skips_legacy_fallback_when_config_dir_overridden() {
        // Same hermeticity contract as the Settings test: TOKSCALE_CONFIG_DIR
        // must isolate the test/CI/sandbox profile from the real user's
        // legacy macOS star-cache.json.
        use std::env;
        let temp = tempfile::TempDir::new().unwrap();
        let legacy_root = tempfile::TempDir::new().unwrap();
        let prev_home = env::var_os("HOME");
        let prev_override = env::var_os("TOKSCALE_CONFIG_DIR");
        unsafe {
            env::set_var("HOME", legacy_root.path());
            env::set_var("TOKSCALE_CONFIG_DIR", temp.path());
        }

        let legacy_dir = legacy_root
            .path()
            .join("Library/Application Support/tokscale");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("star-cache.json"),
            r#"{"username":"junhoyeo","hasStarred":true,"checkedAt":"2025-01-12T03:48:00Z"}"#,
        )
        .unwrap();

        assert!(
            load_star_cache("junhoyeo").is_none(),
            "override must not leak the legacy star-cache hit"
        );

        unsafe {
            match prev_home {
                Some(v) => env::set_var("HOME", v),
                None => env::remove_var("HOME"),
            }
            match prev_override {
                Some(v) => env::set_var("TOKSCALE_CONFIG_DIR", v),
                None => env::remove_var("TOKSCALE_CONFIG_DIR"),
            }
        }
    }

    #[test]
    fn resolve_cli_write_overrides_settings_false() {
        let settings = tui::settings::Settings {
            light: tui::settings::LightSettings { write_cache: false },
            ..tui::settings::Settings::default()
        };
        assert!(resolve_should_write_cache(true, false, &settings));
    }

    #[test]
    fn resolve_cli_no_write_overrides_settings_true() {
        let settings = tui::settings::Settings {
            light: tui::settings::LightSettings { write_cache: true },
            ..tui::settings::Settings::default()
        };
        assert!(!resolve_should_write_cache(false, true, &settings));
    }

    #[test]
    fn resolve_settings_true_with_no_cli_flag() {
        let settings = tui::settings::Settings {
            light: tui::settings::LightSettings { write_cache: true },
            ..tui::settings::Settings::default()
        };
        assert!(resolve_should_write_cache(false, false, &settings));
    }

    #[test]
    fn resolve_settings_false_with_no_cli_flag() {
        let settings = tui::settings::Settings {
            light: tui::settings::LightSettings { write_cache: false },
            ..tui::settings::Settings::default()
        };
        assert!(!resolve_should_write_cache(false, false, &settings));
    }

    #[test]
    fn resolve_settings_default_returns_false() {
        assert!(!resolve_should_write_cache(
            false,
            false,
            &tui::settings::Settings::default()
        ));
    }

    #[test]
    fn clap_rejects_write_cache_without_light() {
        assert!(Cli::try_parse_from(["tokscale", "--write-cache"]).is_err());
    }

    #[test]
    fn clap_rejects_no_write_cache_without_light() {
        assert!(Cli::try_parse_from(["tokscale", "--no-write-cache"]).is_err());
    }

    #[test]
    fn clap_rejects_both_write_flags_together() {
        assert!(
            Cli::try_parse_from(["tokscale", "--light", "--write-cache", "--no-write-cache",])
                .is_err()
        );
    }

    #[test]
    fn clap_accepts_models_light_write_cache_after_subcommand() {
        assert!(Cli::try_parse_from(["tokscale", "models", "--light", "--write-cache"]).is_ok());
    }

    #[test]
    fn clap_accepts_cursor_sync_command() {
        assert!(Cli::try_parse_from(["tokscale", "cursor", "sync"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "cursor", "sync", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "cursor", "sync", "--timeout", "300"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "cursor", "sync", "--timeout", "0"]).is_err());
        assert!(Cli::try_parse_from(["tokscale", "cursor", "sync", "--timeout", "86400"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "cursor", "sync", "--timeout", "86401"]).is_err());
        // A 19-digit value used to parse and then panic on `Instant` overflow.
        assert!(Cli::try_parse_from([
            "tokscale",
            "cursor",
            "sync",
            "--timeout",
            "18446744073709551615"
        ])
        .is_err());
    }

    #[test]
    fn clap_accepts_submit_timeout_options() {
        assert!(Cli::try_parse_from(["tokscale", "submit"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "submit", "--timeout", "300"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "submit", "--cursor-timeout", "300"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "submit", "--timeout", "0"]).is_err());
        assert!(Cli::try_parse_from(["tokscale", "submit", "--timeout", "86400"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "submit", "--timeout", "86401"]).is_err());
    }

    #[test]
    fn clap_accepts_codex_account_commands() {
        assert!(Cli::try_parse_from(["tokscale", "codex", "import", "--name", "work"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "codex", "accounts"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "codex", "accounts", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "codex", "switch", "work"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "codex", "remove", "work"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "codex", "status"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "codex", "status", "--name", "work"]).is_ok());
        assert!(
            Cli::try_parse_from(["tokscale", "codex", "status", "--name", "work", "--json"])
                .is_ok()
        );
    }

    #[test]
    fn clap_accepts_warp_status_and_sync_commands() {
        assert!(Cli::try_parse_from(["tokscale", "warp", "status"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "warp", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "warp", "sync"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "warp", "sync", "--json"]).is_ok());
    }

    #[test]
    fn clap_accepts_capy_commands() {
        assert!(Cli::try_parse_from(["tokscale", "capy", "status"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "capy", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "capy", "sync"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "capy", "sync", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "capy", "logout"]).is_ok());
    }

    #[test]
    fn client_filter_round_trips_capy() {
        assert_eq!(
            ClientFilter::from_filter_str("capy"),
            Some(ClientFilter::Capy)
        );
        assert_eq!(ClientFilter::Capy.as_filter_str(), "capy");
        assert_eq!(
            ClientFilter::Capy.to_client_id(),
            Some(tokscale_core::ClientId::Capy)
        );
    }

    #[test]
    fn clap_accepts_devin_cloud_commands() {
        assert!(Cli::try_parse_from(["tokscale", "devin-cloud", "status"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "devin-cloud", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "devin-cloud", "sync"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "devin-cloud", "sync", "--full"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "devin-cloud", "logout"]).is_ok());
    }

    #[test]
    fn clap_devin_cloud_login_accepts_user_filters_but_not_key_arguments() {
        assert!(Cli::try_parse_from(["tokscale", "devin-cloud", "login"]).is_ok());
        let cli = Cli::try_parse_from([
            "tokscale",
            "devin-cloud",
            "login",
            "--user",
            "devin@example.com",
            "--user",
            "user-123",
        ])
        .expect("Devin Cloud login should accept repeated --user filters");
        assert!(matches!(
            cli.command,
            Some(Commands::DevinCloud {
                subcommand: DevinCloudSubcommand::Login { users, .. },
            }) if users == ["devin@example.com", "user-123"]
        ));

        // Org secrets must not be accepted through shell history or process arguments.
        let error = Cli::try_parse_from(["tokscale", "devin-cloud", "login", "--key", "synthetic"])
            .err()
            .expect("Devin Cloud login should reject --key");
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn devin_cloud_submit_requires_explicit_client_selection() {
        let submit_flags = |args: &[&str]| {
            let cli = Cli::try_parse_from(
                ["tokscale", "submit"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap();
            let Some(Commands::Submit { clients, .. }) = cli.command else {
                panic!("expected submit");
            };
            clients
        };
        let view_defaults = vec!["devin-cloud".to_string()];
        assert_eq!(
            build_client_filter_with_defaults(submit_flags(&[]), &view_defaults),
            Some(view_defaults.clone())
        );
        let implicit_submit = build_submit_client_filter(submit_flags(&[]));
        assert!(implicit_submit.is_none());
        let default_submit = effective_submit_clients(implicit_submit);
        assert!(!default_submit.contains(&"devin-cloud".to_string()));
        let explicit_submit =
            build_submit_client_filter(submit_flags(&["--client", "devin-cloud"]));
        assert_eq!(effective_submit_clients(explicit_submit), view_defaults);
    }

    #[test]
    fn devin_cloud_submit_respects_offline_and_home_boundaries() {
        for command in [
            &["submit", "--client", "devin-cloud"][..],
            &["autosubmit", "run"][..],
        ] {
            let cli = Cli::try_parse_from(
                ["tokscale", "--offline", "--home", "isolated-home"]
                    .into_iter()
                    .chain(command.iter().copied()),
            )
            .unwrap();
            assert!(validate_offline_command(cli.command.as_ref()).is_err());
            assert!(reject_unsupported_home_override(&cli.home, command[0]).is_err());
        }
        let local = Cli::try_parse_from([
            "tokscale",
            "--offline",
            "--home",
            "isolated-home",
            "graph",
            "--client",
            "devin-cloud",
            "--no-spinner",
        ])
        .unwrap();
        assert!(validate_offline_command(local.command.as_ref()).is_ok());
        assert!(!use_env_roots(&local.home));
    }

    #[test]
    fn client_filter_round_trips_devin_cloud() {
        assert_eq!(
            ClientFilter::from_filter_str("devin-cloud"),
            Some(ClientFilter::DevinCloud)
        );
        assert_eq!(ClientFilter::DevinCloud.as_filter_str(), "devin-cloud");
        assert_eq!(
            ClientFilter::DevinCloud.to_client_id(),
            Some(tokscale_core::ClientId::DevinCloud)
        );
    }

    #[test]
    fn clap_accepts_factory_cloud_commands() {
        assert!(Cli::try_parse_from(["tokscale", "factory-cloud", "status"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "factory-cloud", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "factory-cloud", "sync"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "factory-cloud", "sync", "--full"]).is_ok());
        assert!(Cli::try_parse_from(["tokscale", "factory-cloud", "logout"]).is_ok());
        // The API key is a secret: it must not be passable as a CLI argument,
        // where shell history and process listings would expose it.
        assert!(Cli::try_parse_from(["tokscale", "factory-cloud", "login"]).is_ok());
        assert!(Cli::try_parse_from([
            "tokscale",
            "factory-cloud",
            "login",
            "--key",
            "factory_synthetic"
        ])
        .is_err());
    }

    #[test]
    fn factory_cloud_is_not_submitted_by_default_but_round_trips_explicitly() {
        // Factory Cloud rows are org-wide UTC day/model aggregates that overlap
        // the same BYOK usage Droid logs locally, so the default submit set
        // must exclude factory-cloud; only explicit selection may include it.
        let default_clients = default_submit_clients();
        assert!(!default_clients.contains(&"factory-cloud".to_string()));
        assert!(default_clients.contains(&"droid".to_string()));

        assert_eq!(
            ClientFilter::from_filter_str("factory-cloud"),
            Some(ClientFilter::FactoryCloud)
        );
        assert_eq!(
            ClientFilter::FactoryCloud.to_client_id(),
            Some(tokscale_core::ClientId::FactoryCloud)
        );
        assert!(!tokscale_core::ClientId::FactoryCloud.submit_default());
    }

    #[test]
    fn factory_cloud_submit_recheck_never_adopts_a_replacement_scope() {
        use tokscale_core::sessions::factory_cloud::{CLIENT_ID, SUBSCRIPTION_MODEL};

        let initial = "user:owner:org:original";
        let date = "2026-05-01";
        let build_graph = |scope: Option<&str>| {
            let mut rows = vec![client_contribution(
                CLIENT_ID,
                "claude-sonnet-4-5",
                "anthropic",
                15,
                0.1,
                1,
            )];
            if scope == Some(initial) {
                rows.push(client_contribution(
                    CLIENT_ID,
                    SUBSCRIPTION_MODEL,
                    CLIENT_ID,
                    90,
                    0.0,
                    1,
                ));
            }
            let tokens = rows.iter().map(|row| row.tokens.total()).sum();
            graph_result_with_contributions(vec![day_with_clients(date, tokens, rows)])
        };

        let mut unchanged = Some(initial.to_owned());
        assert!(recheck_factory_submission_scope(&mut unchanged, || Some(
            initial.to_owned()
        )));
        assert_eq!(build_graph(unchanged.as_deref()).summary.total_tokens, 105);

        for current in [
            Some("user:owner:org:switched"),
            Some("user:other:org:original"),
            None,
        ] {
            let mut captured = Some(initial.to_owned());
            let discarded = build_graph(captured.as_deref());
            assert_eq!(discarded.summary.total_tokens, 105);
            assert!(!recheck_factory_submission_scope(&mut captured, || current.map(str::to_owned)));
            assert_eq!(captured, None);
            let rebuilt = build_graph(captured.as_deref());
            assert_eq!(rebuilt.summary.total_tokens, 15);
            assert_eq!(rebuilt.contributions[0].clients.len(), 1);
            assert_eq!(
                rebuilt.contributions[0].clients[0].model_id,
                "claude-sonnet-4-5"
            );

            // A signed-out/default/failed operation stays unscoped even if
            // Droid later signs back in. It must not do another auth read.
            assert!(recheck_factory_submission_scope(&mut captured, || panic!(
                "must not look up"
            )));
        }
        assert!(recheck_factory_submission_scope(&mut None, || panic!(
            "must not look up"
        )));
    }

    #[test]
    fn factory_cloud_submit_does_not_claim_complete_coverage() {
        let clients = vec!["factory-cloud".to_string(), "droid".to_string()];
        for full_history in [true, false] {
            let scope = submit_scan_scope(Some(&clients), full_history, true).unwrap();
            assert!(scope.parser_versions.contains_key("factory-cloud"));
            assert!(!scope.full_history);
            assert_eq!(scope.full_history_clients, ["droid"]);
            assert!(scope.complete_day_clients.is_empty());
        }
    }

    #[test]
    fn client_filter_round_trips_factory_cloud() {
        assert_eq!(
            ClientFilter::from_filter_str("factory-cloud"),
            Some(ClientFilter::FactoryCloud)
        );
        assert_eq!(ClientFilter::FactoryCloud.as_filter_str(), "factory-cloud");
        assert_eq!(
            ClientFilter::FactoryCloud.to_client_id(),
            Some(tokscale_core::ClientId::FactoryCloud)
        );
    }

    #[test]
    fn client_filter_round_trips_warp() {
        assert_eq!(
            ClientFilter::from_filter_str("warp"),
            Some(ClientFilter::Warp)
        );
        assert_eq!(ClientFilter::Warp.as_filter_str(), "warp");
        assert_eq!(
            ClientFilter::Warp.to_client_id(),
            Some(tokscale_core::ClientId::Warp)
        );
        assert_eq!(
            ClientFilter::from_client_id(tokscale_core::ClientId::Warp),
            ClientFilter::Warp
        );
    }

    #[test]
    fn client_filter_round_trips_grok() {
        assert_eq!(
            ClientFilter::from_filter_str("grok"),
            Some(ClientFilter::Grok)
        );
        assert_eq!(ClientFilter::Grok.as_filter_str(), "grok");
        assert_eq!(
            ClientFilter::Grok.to_client_id(),
            Some(tokscale_core::ClientId::Grok)
        );
        assert_eq!(
            ClientFilter::from_client_id(tokscale_core::ClientId::Grok),
            ClientFilter::Grok
        );
    }

    #[test]
    fn default_submit_clients_excludes_warp_aggregate_source() {
        let clients = default_submit_clients();
        assert!(!clients.contains(&"warp".to_string()));
    }

    #[test]
    fn warp_setup_warning_explains_missing_aggregate_cache() {
        let temp = tempfile::TempDir::new().unwrap();
        let warnings = warp_setup_warnings_for_report(
            &Some(temp.path().to_string_lossy().to_string()),
            &Some(vec!["warp".to_string()]),
        );

        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("tokscale warp"));
        assert!(warnings[0].contains("does not infer tokens from request counts"));
    }

    #[test]
    fn client_filter_round_trips_empryo() {
        assert_eq!(
            ClientFilter::from_filter_str("empryo"),
            Some(ClientFilter::Empryo)
        );
        assert_eq!(ClientFilter::Empryo.as_filter_str(), "empryo");
        assert_eq!(
            ClientFilter::Empryo.to_client_id(),
            Some(tokscale_core::ClientId::Empryo)
        );
        assert_eq!(
            ClientFilter::from_client_id(tokscale_core::ClientId::Empryo),
            ClientFilter::Empryo
        );
    }

    #[test]
    fn client_filter_round_trips_hindsight() {
        assert_eq!(
            ClientFilter::from_filter_str("hindsight"),
            Some(ClientFilter::Hindsight)
        );
        assert_eq!(ClientFilter::Hindsight.as_filter_str(), "hindsight");
        assert_eq!(
            ClientFilter::Hindsight.to_client_id(),
            Some(tokscale_core::ClientId::Hindsight)
        );
        assert_eq!(
            ClientFilter::from_client_id(tokscale_core::ClientId::Hindsight),
            ClientFilter::Hindsight
        );
    }

    #[test]
    fn hindsight_setup_warning_explains_missing_ledger_cache() {
        let temp = tempfile::TempDir::new().unwrap();
        let warnings = hindsight_setup_warnings_for_report(
            &Some(temp.path().to_string_lossy().to_string()),
            &Some(vec!["hindsight".to_string()]),
        );

        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("tokscale hindsight sync"));
        assert!(warnings[0].contains("Tokscale does not parse the local Hindsight database"));
    }

    #[test]
    fn cursor_auto_sync_enabled_for_default_report() {
        assert!(should_auto_sync_cursor_for_local_report(&None, &None));
    }

    #[test]
    fn cursor_auto_sync_enabled_when_cursor_filter_is_explicit() {
        assert!(should_auto_sync_cursor_for_local_report(
            &None,
            &Some(vec!["cursor".to_string()])
        ));
    }

    #[test]
    fn cursor_auto_sync_disabled_when_filter_excludes_cursor() {
        assert!(!should_auto_sync_cursor_for_local_report(
            &None,
            &Some(vec!["codex".to_string()])
        ));
    }

    #[test]
    fn cursor_auto_sync_disabled_for_home_override() {
        assert!(!should_auto_sync_cursor_for_local_report(
            &Some("/tmp/other-home".to_string()),
            &None
        ));
        assert!(!should_auto_sync_cursor_for_local_report(
            &Some("/tmp/other-home".to_string()),
            &Some(vec!["cursor".to_string()])
        ));
    }

    #[test]
    fn cursor_auto_sync_runtime_init_failure_is_best_effort() {
        let result = run_best_effort_cursor_sync_with_runtime_factory(|| {
            Err(std::io::Error::other("runtime unavailable"))
        });

        assert!(!result.synced);
        assert_eq!(result.rows, 0);
        assert!(result
            .error
            .as_deref()
            .is_some_and(|error| error.contains("runtime unavailable")));
    }

    #[test]
    fn light_cache_uses_the_tui_grouping_key() {
        assert_eq!(
            light_cache_group_by(&tokscale_core::GroupBy::default()),
            tui::TUI_DEFAULT_GROUP_BY
        );
        assert_eq!(
            light_cache_group_by(&tokscale_core::GroupBy::WorkspaceModel),
            tui::TUI_DEFAULT_GROUP_BY
        );
    }

    #[test]
    #[serial_test::serial]
    fn light_cache_writer_round_trips_through_the_tui_key() {
        struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                for (key, previous) in self.0.drain(..).rev() {
                    unsafe {
                        match previous {
                            Some(value) => std::env::set_var(key, value),
                            None => std::env::remove_var(key),
                        }
                    }
                }
            }
        }

        let home = tempfile::TempDir::new().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let values = vec![
            ("HOME", home.path().as_os_str().to_owned()),
            ("TOKSCALE_CONFIG_DIR", config.path().as_os_str().to_owned()),
            (
                "CLAUDE_CONFIG_DIR",
                home.path().join(".claude").into_os_string(),
            ),
            ("CODEX_HOME", home.path().join(".codex").into_os_string()),
            ("TOKSCALE_PRICING_CACHE_ONLY", "1".into()),
            ("TOKSCALE_EXTRA_DIRS", "".into()),
            ("TOKSCALE_HEADLESS_DIR", "".into()),
        ];
        let _restore = EnvRestore(
            values
                .iter()
                .map(|(key, _)| (*key, std::env::var_os(key)))
                .collect(),
        );
        for (key, value) in values {
            unsafe { std::env::set_var(key, value) };
        }

        let clients = Some(vec!["claude".to_string(), "codex".to_string()]);
        write_light_cache(
            &None,
            &clients,
            &None,
            &None,
            &None,
            &tokscale_core::GroupBy::default(),
        );

        let enabled = resolve_light_cache_filter_set(&clients);
        let result = tui::load_cache(
            &enabled,
            &tui::TUI_DEFAULT_GROUP_BY,
            &tui::CacheReportScope::default(),
        );
        assert!(matches!(result, tui::CacheResult::Fresh(_)));
        assert!(matches!(
            tui::load_cache(
                &enabled,
                &tokscale_core::GroupBy::default(),
                &tui::CacheReportScope::default(),
            ),
            tui::CacheResult::Miss
        ));
    }

    #[test]
    fn sessions_json_row_uses_camel_case_and_keeps_activity_window() {
        let mut usage = tui::data::SessionUsage::new("claude", "abc");
        usage.tokens.input = 10;
        usage.tokens.output = 20;
        usage.cost = 1.5;
        usage.first_active_ms = 1_000;
        usage.last_active_ms = 61_000;
        let row = SessionReportRow::new(&usage, None);
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["sessionId"], "abc");
        assert_eq!(json["client"], "claude");
        assert_eq!(json["input"], 10);
        assert_eq!(json["output"], 20);
        assert_eq!(json["firstActiveMs"], 1_000);
        assert_eq!(json["lastActiveMs"], 61_000);
        assert!(json["workspace"].is_null());
    }

    #[test]
    fn write_light_cache_refuses_when_home_dir_set() {
        // --home rebinds the scan root; DataLoader::load currently ignores
        // this field and resolves home from crate::paths::home_dir() with
        // use_env_roots=true, so the printed --light report is built from
        // <home> while a naive cache write would store data scanned from
        // the default home. Refuse the write to avoid that drift.
        let group_by = tokscale_core::GroupBy::default();
        write_light_cache(
            &Some("/tmp/fake-home".to_string()),
            &None,
            &None,
            &None,
            &None,
            &group_by,
        );
    }
    #[test]
    fn submit_payload_never_contains_private_billing_diagnostics() {
        let message = tokscale_core::UnifiedMessage::new(
            "codex",
            "gpt-5",
            "openai",
            "s",
            1780000000000,
            tokscale_core::TokenBreakdown {
                input: 10,
                ..Default::default()
            },
            0.25,
        )
        .with_billing(
            Some("PRIVATE_BILLING_SENTINEL"),
            tokscale_core::sessions::BillingIdentityOrigin::ExplicitRecord,
        );
        let private_json = serde_json::to_string(&message).unwrap();
        assert!(private_json.contains("private_billing_sentinel"));
        let contributions = tokscale_core::aggregate_by_date_v2(vec![message]);
        let graph = graph_result_with_contributions(contributions);
        let payload =
            serde_json::to_string(&to_ts_token_contribution_data(&graph, None, None)).unwrap();
        assert!(!payload.to_lowercase().contains("private_billing_sentinel"));
        assert!(!payload.contains("billingIdentity"));
        assert!(!payload.contains("matchedProviderId"));
        assert!(payload.contains("openai"));
    }

    #[test]
    fn submit_payload_populates_retention_floors_for_full_history_clients() {
        let graph = graph_result_with_contributions(vec![
            day_with_clients(
                "2026-08-07",
                200,
                vec![
                    client_contribution("antigravity-cli", "gemini-3-pro", "google", 100, 0.1, 1),
                    client_contribution("amp", "claude-sonnet-4", "anthropic", 100, 0.1, 1),
                ],
            ),
            day_with_clients(
                "2026-08-05",
                100,
                vec![client_contribution(
                    "antigravity-cli",
                    "gemini-3-pro",
                    "google",
                    100,
                    0.1,
                    1,
                )],
            ),
        ]);
        let clients = vec!["antigravity-cli".to_string(), "amp".to_string()];

        let full_scope = submit_scan_scope(Some(&clients), true, true);
        let full_payload = to_ts_token_contribution_data(&graph, None, full_scope);
        let floors = full_payload
            .scan_scope
            .as_ref()
            .and_then(|s| s.retention_floors.as_ref())
            .expect("retention floors populated for full history");
        assert_eq!(
            floors.get("antigravity-cli").map(String::as_str),
            Some("2026-08-05")
        );
        assert_eq!(floors.get("amp").map(String::as_str), Some("2026-08-07"));

        let partial_amp_scope = submit_scan_scope(Some(&clients), true, false);
        let partial_amp_payload = to_ts_token_contribution_data(&graph, None, partial_amp_scope);
        let partial_floors = partial_amp_payload
            .scan_scope
            .as_ref()
            .and_then(|s| s.retention_floors.as_ref())
            .expect("retention floors populated for full_history_clients");
        assert_eq!(
            partial_floors.get("antigravity-cli").map(String::as_str),
            Some("2026-08-05")
        );
        assert!(!partial_floors.contains_key("amp"));

        // A bounded submit still ships snapshot-integrity clients complete and
        // names them in `full_history_clients`, so their floors are populated.
        // A lone atomic-family member is not exempted — the receiver's family
        // contract needs every member — so antigravity-cli carries no floor
        // until the whole trio is selected.
        let solo_bounded = submit_scan_scope(Some(&clients), false, true);
        let solo_payload = to_ts_token_contribution_data(&graph, None, solo_bounded);
        let solo_floors = solo_payload
            .scan_scope
            .as_ref()
            .and_then(|s| s.retention_floors.as_ref())
            .expect("floor populated for amp on a bounded submit");
        assert!(!solo_floors.contains_key("antigravity-cli"));
        assert_eq!(
            solo_floors.get("amp").map(String::as_str),
            Some("2026-08-07")
        );

        let family_clients = vec![
            "antigravity".to_string(),
            "antigravity-cli".to_string(),
            "antigravity-extension".to_string(),
            "amp".to_string(),
        ];
        let bounded_scope = submit_scan_scope(Some(&family_clients), false, true);
        let bounded_payload = to_ts_token_contribution_data(&graph, None, bounded_scope);
        let bounded_floors = bounded_payload
            .scan_scope
            .as_ref()
            .and_then(|s| s.retention_floors.as_ref())
            .expect("floors populated for exempt clients on a bounded submit");
        assert_eq!(
            bounded_floors.get("antigravity-cli").map(String::as_str),
            Some("2026-08-05")
        );
        assert_eq!(
            bounded_floors.get("amp").map(String::as_str),
            Some("2026-08-07")
        );

        // A bounded submit of only bounded-growth clients carries no floors.
        let growth_only = submit_scan_scope(Some(&["codex".to_string()]), false, true);
        let growth_payload = to_ts_token_contribution_data(&graph, None, growth_only);
        assert!(growth_payload
            .scan_scope
            .as_ref()
            .and_then(|s| s.retention_floors.as_ref())
            .is_none());
    }

    #[test]
    fn submit_metrics_deserializes_total_tokens_and_rejects_overflow() {
        let from_int: SubmitMetrics =
            serde_json::from_str(r#"{"totalTokens":240000,"totalCost":1.5}"#).unwrap();
        assert_eq!(from_int.total_tokens, Some(240_000));

        let from_str: SubmitMetrics =
            serde_json::from_str(r#"{"totalTokens":"240000","totalCost":1.5}"#).unwrap();
        assert_eq!(from_str.total_tokens, Some(240_000));

        let from_float: SubmitMetrics =
            serde_json::from_str(r#"{"totalTokens":240000.0,"totalCost":1.5}"#).unwrap();
        assert_eq!(from_float.total_tokens, Some(240_000));

        let from_null: SubmitMetrics =
            serde_json::from_str(r#"{"totalTokens":null,"totalCost":1.5}"#).unwrap();
        assert_eq!(from_null.total_tokens, None);

        let from_omitted: SubmitMetrics = serde_json::from_str(r#"{"totalCost":1.5}"#).unwrap();
        assert_eq!(from_omitted.total_tokens, None);

        // u64::MAX must not silently wrap to -1
        assert!(serde_json::from_str::<SubmitMetrics>(
            r#"{"totalTokens":18446744073709551615,"totalCost":1.5}"#
        )
        .is_err());

        // Non-integral floats must be rejected
        assert!(serde_json::from_str::<SubmitMetrics>(
            r#"{"totalTokens":240000.5,"totalCost":1.5}"#
        )
        .is_err());
    }
}
