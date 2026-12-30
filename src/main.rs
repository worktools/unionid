use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use unionid::{cli, project, server};

#[derive(Debug, Parser)]
#[command(
    name = "unionid",
    version,
    about = "A lightweight database with algebraic types and pipeline queries",
    after_help = "First run / 首次使用:\n  unionid init tasks && cd tasks\n  unionid project check --dir .\n  unionid migration apply --db data/tasks.redb --dir migrations\n  unionid run --db data/tasks.redb --file seed.unid\n  unionid docs                 # bundled version-matched guide / 内置版本匹配文档"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Format {
    Table,
    Json,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CompactFormat {
    Plain,
    Json,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DocsFormat {
    Markdown,
    Json,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DocsCategoryArg {
    Learn,
    Language,
    Application,
    Lifecycle,
    Integration,
    Operations,
}

impl From<DocsCategoryArg> for unionid::DocsCategory {
    fn from(value: DocsCategoryArg) -> Self {
        match value {
            DocsCategoryArg::Learn => Self::Learn,
            DocsCategoryArg::Language => Self::Language,
            DocsCategoryArg::Application => Self::Application,
            DocsCategoryArg::Lifecycle => Self::Lifecycle,
            DocsCategoryArg::Integration => Self::Integration,
            DocsCategoryArg::Operations => Self::Operations,
        }
    }
}

#[derive(Debug, Subcommand)]
enum DocsCommand {
    /// List bundled topics, optionally within one category. / 列出内置主题，可按类别筛选。
    List {
        #[arg(long, value_enum)]
        category: Option<DocsCategoryArg>,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Read one bundled topic. / 阅读一个内置主题。
    Show {
        topic: String,
        #[arg(long, value_enum, default_value = "markdown")]
        format: DocsFormat,
    },
    /// Print compact query guidance and runnable examples for LLMs. / 输出适合 LLM 的查询规则与示例。
    Query {
        #[arg(long, value_enum, default_value = "markdown")]
        format: DocsFormat,
    },
}

#[derive(Debug, Subcommand)]
enum IncrementalBackupCommand {
    /// Create and activate a verified baseline and database journal.
    Init {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        journal_max_commits: Option<u64>,
        #[arg(long)]
        journal_max_bytes: Option<u64>,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Seal contiguous journal commits into immutable archive segments.
    Export {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        through_sequence: Option<u64>,
        #[arg(long, default_value_t = 1_000)]
        max_segment_commits: u64,
        #[arg(long, default_value_t = 64 * 1024 * 1024)]
        max_segment_bytes: u64,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// List bounded manifest metadata without reading business records.
    List {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Verify all manifest-referenced baseline and segment artifacts.
    Verify {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Replace retained history with a verified baseline at the current head.
    Checkpoint {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Preview or remove retired artifacts before a retained sequence.
    Prune {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        before_sequence: u64,
        #[arg(long)]
        confirm: bool,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Seal an incremental archive and disable its database journal.
    Disable {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        discard_unexported: bool,
        #[arg(long)]
        confirm: bool,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
}

#[derive(Debug, Subcommand)]
enum BackupCommand {
    /// Manage a portable baseline and incremental segment chain.
    Incremental {
        #[command(subcommand)]
        command: IncrementalBackupCommand,
    },
}

#[derive(Debug, Subcommand)]
enum RestoreCommand {
    /// Restore one sealed incremental archive sequence to a new redb database.
    Incremental {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        at_sequence: u64,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
}

#[derive(Debug, Subcommand)]
enum ProjectCommand {
    /// Validate schema, migrations, and queries without opening a database. / 不打开数据库，检查 schema、migration 和 query。
    Check {
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AgentFormat {
    Markdown,
    Json,
}

#[derive(Debug, clap::Args)]
struct ServerArgs {
    #[arg(long, default_value = "127.0.0.1:7878")]
    addr: String,
    /// Disable the TCP listener; requires --http-addr.
    #[arg(long, requires = "http_addr")]
    no_tcp: bool,
    /// Serve versioned HTTP v1 endpoints (/v1/health, /v1/query, /v1/stream, /v1/stream/cancel).
    #[arg(long, value_name = "ADDR")]
    http_addr: Option<String>,
    /// Per-request HTTP execution deadline in milliseconds (1..=25000).
    #[arg(
        long,
        default_value_t = server::DEFAULT_HTTP_REQUEST_TIMEOUT_MS,
        value_name = "MILLISECONDS"
    )]
    http_request_timeout_ms: u64,
    /// Environment variable containing the HTTP Bearer token (required for non-loopback --http-addr).
    #[arg(long, requires = "http_addr", value_name = "ENV_VAR")]
    http_auth_token_env: Option<String>,
    /// Store data in a durable redb database.
    #[arg(long, conflicts_with_all = ["db_dir", "wal_path", "snapshot_path", "snapshot_every"])]
    db: Option<PathBuf>,
    /// Serve multiple isolated <name>.redb databases from this directory using per-DB Bearer tokens.
    #[arg(
        long,
        value_name = "DIR",
        requires = "http_addr",
        conflicts_with_all = [
            "db",
            "wal_path",
            "snapshot_path",
            "snapshot_every",
            "http_auth_token_env",
            "receipt_retention_seconds"
        ]
    )]
    db_dir: Option<PathBuf>,
    /// Path to a newline-delimited db_name=token mapping file for --db-dir mode.
    #[arg(
        long,
        alias = "auth-tokens-file",
        value_name = "PATH",
        requires = "db_dir",
        conflicts_with = "tokens_env"
    )]
    tokens_file: Option<PathBuf>,
    /// Environment variable containing db_name=token mappings (newline or comma separated) for --db-dir mode.
    #[arg(
        long,
        alias = "auth-tokens-env",
        value_name = "ENV_VAR",
        requires = "db_dir",
        conflicts_with = "tokens_file"
    )]
    tokens_env: Option<String>,
    /// Environment variable containing the opt-in admin Bearer token for /v1/admin/dbs lifecycle endpoints in --db-dir mode.
    #[arg(long, value_name = "ENV_VAR", requires = "db_dir")]
    admin_token_env: Option<String>,
    /// Automatically close idle databases after this many seconds in --db-dir mode (0 disables auto-close).
    #[arg(
        long,
        default_value_t = server::DEFAULT_IDLE_CLOSE_SECS,
        value_name = "SECONDS"
    )]
    idle_close_secs: u64,
    /// Per-database redb read cache size in MiB (defaults to 4 MiB in --db-dir mode).
    #[arg(long, value_name = "MIB")]
    redb_cache_mb: Option<usize>,
    /// Worker thread count for the Tokio HTTP runtime.
    #[arg(long, requires = "http_addr", value_name = "THREADS")]
    worker_threads: Option<usize>,
    #[arg(long)]
    wal_path: Option<PathBuf>,
    #[arg(long)]
    snapshot_path: Option<PathBuf>,
    #[arg(long, default_value_t = 0)]
    snapshot_every: usize,
    /// Reject every mutating request; requires --db or --db-dir.
    #[arg(long)]
    read_only: bool,
    /// Opt in to cleanup; pruned keys can execute again. Requires trusted UTC.
    #[arg(long)]
    receipt_retention_seconds: Option<u64>,
    /// Maintenance cadence (default 60 seconds); requires an explicit window.
    #[arg(long, requires = "receipt_retention_seconds")]
    receipt_retention_interval_seconds: Option<u64>,
    /// Maximum receipts per pass (default 1000); requires an explicit window.
    #[arg(long, requires = "receipt_retention_seconds")]
    receipt_retention_max_receipts: Option<usize>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print software, protocol, storage, codec, and target versions.
    Version {
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Print a machine-readable capability manifest for agents and tools.
    Agent {
        #[arg(long, value_enum, default_value = "markdown")]
        format: AgentFormat,
    },
    /// Diagnose this binary and optionally inspect an existing database without repairing it.
    Doctor {
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Inspect one local Parquet file without importing it into redb.
    Parquet {
        path: PathBuf,
        /// Maximum preview rows (default: 5 for text, 20 for JSON).
        #[arg(long)]
        limit: Option<usize>,
        /// Show column definitions only, without decoding rows.
        #[arg(long, conflicts_with_all = ["query", "interactive"])]
        schema: bool,
        /// Select top-level columns, separated by commas, in display order.
        #[arg(long, value_delimiter = ',', conflicts_with_all = ["query", "interactive"])]
        columns: Vec<String>,
        /// Skip this many rows before the preview (zero-based).
        #[arg(long, default_value_t = 0, conflicts_with_all = ["query", "interactive"])]
        offset: usize,
        /// Display each row vertically, one field per line.
        #[arg(long, conflicts_with_all = ["query", "interactive"])]
        expanded: bool,
        /// Show complete cell values in text output (JSON always retains full values).
        #[arg(long, conflicts_with_all = ["query", "interactive"])]
        full: bool,
        /// Execute one read-only UnionID pipeline against the request-local table `data`.
        #[arg(long, conflicts_with = "interactive")]
        query: Option<String>,
        /// Open a read-only UnionID REPL over the request-local table `data`.
        #[arg(long)]
        interactive: bool,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Read version-matched language documentation bundled with this binary. / 读取二进制内置且版本匹配的语言文档。
    Docs {
        #[command(subcommand)]
        command: Option<DocsCommand>,
    },
    /// Create a runnable starter project in a new or empty directory. / 在新目录或空目录创建可运行的入门项目。
    Init {
        directory: PathBuf,
    },
    /// Work with a Unionid source project. / 操作 Unionid 源码项目。
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    Server(Box<ServerArgs>),
    /// Execute an atomic script in memory or in a local redb database.
    Run {
        /// Execute against a durable redb database instead of fresh memory.
        #[arg(long)]
        db: Option<PathBuf>,
        /// Reject every mutating script; requires --db.
        #[arg(long, requires = "db")]
        read_only: bool,
        #[arg(short, long, conflicts_with = "file")]
        query: Option<String>,
        #[arg(short, long)]
        file: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Connect to a server, or use --memory for a local interactive session.
    #[command(
        after_long_help = "Examples:\n  unionid cli --memory\n  unionid cli --db app.redb --read-only --query .tables\n  unionid cli --addr 127.0.0.1:7878 --query \"from tasks | take 10\"\n\nIntrospection commands (interactive or sole --query/--file/stdin input):\n  .schema  .tables  .types  .storage\n\nInteractive-only commands:\n  .help  .quit"
    )]
    Cli {
        /// Connect to this TCP server unless --memory or --db is used.
        #[arg(long, default_value = "127.0.0.1:7878")]
        addr: String,
        /// Use a fresh in-memory database instead of TCP.
        #[arg(long)]
        memory: bool,
        /// Use a local durable redb database instead of connecting over TCP.
        #[arg(long, conflicts_with = "memory")]
        db: Option<PathBuf>,
        /// Reject every mutating script; requires --db.
        #[arg(long, requires = "db")]
        read_only: bool,
        /// Execute one script or introspection command and exit.
        #[arg(short, long, conflicts_with = "file")]
        query: Option<String>,
        /// Execute one script or introspection command from a file and exit.
        #[arg(short, long)]
        file: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
        /// Store safe interactive entries at this JSON Lines path.
        #[arg(long, value_name = "PATH", conflicts_with = "no_history")]
        history: Option<PathBuf>,
        /// Disable persistent interactive history.
        #[arg(long)]
        no_history: bool,
    },
    /// Format a script using the canonical semicolon-free style.
    Fmt {
        /// Read source from a file; may be repeated or combined with positional files.
        #[arg(short, long)]
        file: Vec<PathBuf>,
        /// Files to check or rewrite; one file without flags prints to stdout.
        files: Vec<PathBuf>,
        /// Exit nonzero when any input differs from canonical formatting.
        #[arg(long, conflicts_with = "write")]
        check: bool,
        /// Replace files with canonical source after validating the whole batch.
        #[arg(long)]
        write: bool,
    },
    /// Verify redb and unionid logical storage integrity.
    Check {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Offline compact an existing redb file after complete pre/post checks.
    Compact {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, value_enum, default_value = "plain")]
        format: CompactFormat,
    },
    /// Clone an offline redb database file using Copy-on-Write reflink when supported.
    Clone {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        target: PathBuf,
        /// Fail with E_COW_UNSUPPORTED instead of falling back to a regular file copy.
        #[arg(long)]
        require_reflink: bool,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Explicitly upgrade all durable codecs in one transaction.
    Upgrade {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        target: u32,
        /// Verify the active incremental archive before upgrading its storage header.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Install capabilities in an already upgraded database, including required dependencies.
        #[arg(long = "require")]
        capabilities: Vec<String>,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Create, inspect, and apply ordered schema migrations.
    Migration {
        #[command(subcommand)]
        command: MigrationCommand,
    },
    /// Inspect or explicitly prune durable idempotency receipts.
    Receipts {
        #[command(subcommand)]
        command: ReceiptCommand,
    },
    /// Validate and print declarative schema files.
    Schema {
        #[command(subcommand)]
        command: SchemaCommand,
    },
    /// Validate and describe static query files for generated bindings.
    Query {
        #[command(subcommand)]
        command: QueryCommand,
    },
    /// Create a verified logical backup from a redb database.
    Backup {
        #[command(subcommand)]
        command: Option<BackupCommand>,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Restore a verified backup to a new redb path.
    Restore {
        #[command(subcommand)]
        command: Option<RestoreCommand>,
        #[arg(long)]
        backup: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Explicitly convert the supported prototype snapshot/WAL into redb.
    ImportLegacy {
        #[arg(long)]
        snapshot: Option<PathBuf>,
        #[arg(long)]
        wal: Option<PathBuf>,
        #[arg(long)]
        db: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
}

#[derive(Debug, Subcommand)]
enum ReceiptCommand {
    /// Preview age-based receipt cleanup. Pruned keys can execute again.
    Retain {
        #[arg(long)]
        db: PathBuf,
        /// Must exceed every supported client, queue, and manual retry window.
        #[arg(long)]
        min_age_seconds: u64,
        #[arg(long, default_value_t = 1000)]
        max_receipts: usize,
        /// Delete the selected receipts; without this flag only preview.
        #[arg(long)]
        confirm: bool,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Show receipt capacity and oldest/newest retained boundaries.
    Status {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Preview eligible receipts; pass --confirm to delete that exact bounded selection.
    Prune {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        before_unix_ms: Option<u64>,
        #[arg(long)]
        through_sequence: Option<u64>,
        #[arg(long, default_value_t = 1000)]
        max_receipts: usize,
        #[arg(long)]
        confirm: bool,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum QueryReportFormat {
    Full,
    Compact,
}

#[derive(Debug, Subcommand)]
enum MigrationCommand {
    /// Create the next migration file.
    New {
        name: String,
        #[arg(long, default_value = "migrations")]
        dir: PathBuf,
    },
    /// Validate and preview all pending migrations without changing the database.
    Plan {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, default_value = "migrations")]
        dir: PathBuf,
        /// Use an explicit query directory (default: queries beside the migrations directory).
        #[arg(long, value_name = "DIR")]
        queries: Option<PathBuf>,
        /// Explicitly disable automatic saved-query preflight.
        #[arg(long, conflicts_with = "queries")]
        no_queries: bool,
        /// Report representation: compact (v2, default, lossless error intervals) or full (v1).
        #[arg(
            long,
            value_enum,
            default_value = "compact",
            conflicts_with = "no_queries"
        )]
        query_report: QueryReportFormat,
        /// Show every saved-query checkpoint failure in text output.
        #[arg(long)]
        verbose: bool,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Apply pending migrations, committing each file atomically.
    Apply {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, default_value = "migrations")]
        dir: PathBuf,
        /// Use an explicit query directory (default: queries beside the migrations directory).
        #[arg(long, value_name = "DIR")]
        queries: Option<PathBuf>,
        /// Explicitly disable automatic saved-query preflight.
        #[arg(long, conflicts_with = "queries")]
        no_queries: bool,
        /// Report representation: compact (v2, default, lossless error intervals) or full (v1).
        #[arg(
            long,
            value_enum,
            default_value = "compact",
            conflicts_with = "no_queries"
        )]
        query_report: QueryReportFormat,
        /// Show every saved-query checkpoint failure in text output.
        #[arg(long)]
        verbose: bool,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Commit a deterministic bounded number of format-6 migration steps.
    Advance {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, default_value = "migrations")]
        dir: PathBuf,
        #[arg(long, default_value_t = 1)]
        max_steps: usize,
        /// Pause between committed steps to reduce sustained migration pressure.
        #[arg(long, default_value_t = 0, value_name = "MILLISECONDS")]
        step_delay_ms: u64,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Show applied and pending migrations.
    Status {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, default_value = "migrations")]
        dir: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Abort and clean an unfinished shadow-generation migration.
    Abort {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Apply pending migrations against a copy and report cost without touching the source.
    Rehearse {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, default_value = "migrations")]
        dir: PathBuf,
        /// Keep the rehearsal copy at this path instead of a temporary file.
        #[arg(long)]
        copy: Option<PathBuf>,
        /// Use an explicit query directory (default: queries beside the migrations directory).
        #[arg(long, value_name = "DIR")]
        queries: Option<PathBuf>,
        /// Explicitly disable automatic saved-query preflight.
        #[arg(long, conflicts_with = "queries")]
        no_queries: bool,
        /// Report representation: compact (v2, default, lossless error intervals) or full (v1).
        #[arg(
            long,
            value_enum,
            default_value = "compact",
            conflicts_with = "no_queries"
        )]
        query_report: QueryReportFormat,
        /// Show every saved-query checkpoint failure in text output.
        #[arg(long)]
        verbose: bool,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Generate an explicit migration draft from a target schema.
    Diff {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        schema: PathBuf,
        #[arg(long, default_value = "migrations")]
        dir: PathBuf,
        #[arg(long, default_value = "schema update")]
        name: String,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SchemaPrintFormat {
    Table,
    Json,
    Source,
}

#[derive(Debug, Subcommand)]
enum SchemaCommand {
    /// Validate a schema file and print its normalized form.
    Check {
        #[arg(long)]
        file: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Print the normalized schema stored in a redb database.
    Print {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: SchemaPrintFormat,
    },
    /// Generate Rust type bindings from a schema file or database.
    Rust {
        /// Schema file to read.
        #[arg(long, conflicts_with = "db")]
        file: Option<PathBuf>,
        /// Existing redb database whose stored schema is used.
        #[arg(long)]
        db: Option<PathBuf>,
        /// Write the generated bindings to this path instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Emit the versioned portable ADT contract as JSON.
    Describe {
        /// Schema file to read.
        #[arg(long, conflicts_with = "db")]
        file: Option<PathBuf>,
        /// Existing redb database whose live catalog is described.
        #[arg(long)]
        db: Option<PathBuf>,
        /// Write JSON to this path instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum QueryCommand {
    /// Bind one query against a schema and emit its versioned contract.
    Describe {
        #[arg(long, conflicts_with = "db")]
        schema: Option<PathBuf>,
        /// Existing redb database whose exact live catalog is used.
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Generate Rust bindings for one query or a directory of queries.
    Rust {
        #[arg(long, conflicts_with = "db")]
        schema: Option<PathBuf>,
        /// Existing redb database whose exact live catalog is used.
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, conflicts_with = "dir", required_unless_present = "dir")]
        file: Option<PathBuf>,
        /// Recursively generate one shared-model bundle from every `.unid` file.
        #[arg(long, conflicts_with = "file")]
        dir: Option<PathBuf>,
        /// Public Rust function name; defaults to the query file stem.
        #[arg(long, requires = "file")]
        name: Option<String>,
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

fn source(query: Option<String>, file: Option<PathBuf>) -> Result<Option<String>, String> {
    match file {
        Some(path) => {
            if let Some(warning) = unionid::syntax::legacy_extension_warning(&path) {
                eprintln!("warning: {warning}");
            }
            cli::read_source(
                std::fs::File::open(&path)
                    .map_err(|e| format!("open '{}': {e}", path.display()))?,
            )
            .map(Some)
        }
        None => Ok(query),
    }
}

#[derive(Serialize)]
struct VersionReport {
    schema_version: u32,
    software_version: &'static str,
    target: &'static str,
    protocol_versions: [u32; 2],
    stream_protocol_versions: [u32; 1],
    readable_storage_formats: [u32; 14],
    readable_backup_formats: [u32; 8],
    supported_storage_capabilities: [&'static str; 4],
    current_storage: unionid::StorageVersions,
}

#[derive(Serialize)]
struct DoctorReport {
    schema_version: u32,
    ok: bool,
    version: VersionReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<DatabaseDiagnostics>,
}

#[derive(Serialize)]
struct DatabaseDiagnostics {
    receipt_capacity: unionid::ReceiptCapacity,
    storage: unionid::StorageMode,
    storage_versions: Option<unionid::StorageVersions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    required_storage_capabilities: Option<Vec<String>>,
    read_only: bool,
    schema: unionid::SchemaInfo,
    migration_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    migration_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup_journal: Option<unionid::BackupJournalStatus>,
    table_count: usize,
    type_count: usize,
}

struct DoctorCopy(PathBuf);

impl DoctorCopy {
    fn create(source: &std::path::Path) -> Result<Self, String> {
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|error| format!("E_IO: generate doctor copy name: {error}"))?;
        let nonce = nonce
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let path = std::env::temp_dir().join(format!(
            "unionid-doctor-{}-{nonce}.redb",
            std::process::id()
        ));
        let mut input = std::fs::File::open(source)
            .map_err(|error| format!("E_IO: open database for read-only diagnosis: {error}"))?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut output = options
            .open(&path)
            .map_err(|error| format!("E_IO: create private doctor copy: {error}"))?;
        if let Err(error) = std::io::copy(&mut input, &mut output) {
            let _ = std::fs::remove_file(&path);
            return Err(format!(
                "E_IO: copy database for read-only diagnosis: {error}"
            ));
        }
        drop(output);
        Ok(Self(path))
    }
}

impl Drop for DoctorCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Serialize)]
struct ErrorEnvelope {
    schema_version: u32,
    ok: bool,
    exit_code: i32,
    error: unionid::Error,
}

#[derive(Clone, Copy)]
struct ErrorOutput {
    json: bool,
    query_response: bool,
    integrity: bool,
}

impl Args {
    fn error_output(&self) -> ErrorOutput {
        match &self.command {
            Command::Run { format, .. } | Command::Cli { format, .. } => ErrorOutput {
                json: matches!(format, Format::Json),
                query_response: true,
                integrity: false,
            },
            Command::Parquet {
                query,
                interactive,
                format,
                ..
            } if query.is_some() || *interactive => ErrorOutput {
                json: matches!(format, Format::Json),
                query_response: true,
                integrity: false,
            },
            Command::Check { format, .. } => ErrorOutput {
                json: matches!(format, Format::Json),
                query_response: false,
                integrity: true,
            },
            Command::Compact { format, .. } => ErrorOutput {
                json: matches!(format, CompactFormat::Json),
                query_response: false,
                integrity: false,
            },
            Command::Clone { format, .. } => ErrorOutput {
                json: matches!(format, Format::Json),
                query_response: false,
                integrity: false,
            },
            Command::Docs {
                command: Some(DocsCommand::List { format, .. }),
            } => ErrorOutput {
                json: matches!(format, Format::Json),
                query_response: false,
                integrity: false,
            },
            Command::Docs {
                command: Some(DocsCommand::Show { format, .. } | DocsCommand::Query { format, .. }),
            } => ErrorOutput {
                json: matches!(format, DocsFormat::Json),
                query_response: false,
                integrity: false,
            },
            Command::Schema {
                command: SchemaCommand::Print { format, .. },
            } => ErrorOutput {
                json: matches!(format, SchemaPrintFormat::Json),
                query_response: false,
                integrity: false,
            },
            Command::Version { format }
            | Command::Parquet { format, .. }
            | Command::Doctor { format, .. }
            | Command::Project {
                command: ProjectCommand::Check { format, .. },
            }
            | Command::Upgrade { format, .. }
            | Command::ImportLegacy { format, .. }
            | Command::Receipts {
                command:
                    ReceiptCommand::Status { format, .. }
                    | ReceiptCommand::Prune { format, .. }
                    | ReceiptCommand::Retain { format, .. },
            }
            | Command::Schema {
                command: SchemaCommand::Check { format, .. },
            }
            | Command::Migration {
                command:
                    MigrationCommand::Plan { format, .. }
                    | MigrationCommand::Apply { format, .. }
                    | MigrationCommand::Advance { format, .. }
                    | MigrationCommand::Status { format, .. }
                    | MigrationCommand::Abort { format, .. }
                    | MigrationCommand::Rehearse { format, .. }
                    | MigrationCommand::Diff { format, .. },
            } => ErrorOutput {
                json: matches!(format, Format::Json),
                query_response: false,
                integrity: false,
            },
            Command::Restore {
                command: Some(RestoreCommand::Incremental { format, .. }),
                ..
            }
            | Command::Restore {
                command: None,
                format,
                ..
            } => ErrorOutput {
                json: matches!(format, Format::Json),
                query_response: false,
                integrity: false,
            },
            Command::Backup {
                command, format, ..
            } => {
                let json = command
                    .as_ref()
                    .map_or(matches!(format, Format::Json), |command| {
                        matches!(
                            command,
                            BackupCommand::Incremental {
                                command: IncrementalBackupCommand::Init {
                                    format: Format::Json,
                                    ..
                                } | IncrementalBackupCommand::Export {
                                    format: Format::Json,
                                    ..
                                } | IncrementalBackupCommand::List {
                                    format: Format::Json,
                                    ..
                                } | IncrementalBackupCommand::Verify {
                                    format: Format::Json,
                                    ..
                                } | IncrementalBackupCommand::Checkpoint {
                                    format: Format::Json,
                                    ..
                                } | IncrementalBackupCommand::Prune {
                                    format: Format::Json,
                                    ..
                                } | IncrementalBackupCommand::Disable {
                                    format: Format::Json,
                                    ..
                                }
                            }
                        )
                    });
                ErrorOutput {
                    json,
                    query_response: false,
                    integrity: false,
                }
            }
            _ => ErrorOutput {
                json: false,
                query_response: false,
                integrity: false,
            },
        }
    }
}

fn version_report() -> VersionReport {
    VersionReport {
        schema_version: 1,
        software_version: env!("CARGO_PKG_VERSION"),
        target: env!("UNIONID_BUILD_TARGET"),
        protocol_versions: [
            unionid::protocol::VERSION,
            unionid::protocol::PRODUCTION_VERSION,
        ],
        stream_protocol_versions: [unionid::stream::VERSION],
        readable_storage_formats: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
        readable_backup_formats: [1, 2, 3, 4, 5, 6, 7, 8],
        supported_storage_capabilities: [
            "generated_defaults",
            "partial_unique_index",
            "typed_map",
            "typed_references",
        ],
        current_storage: unionid::Engine::current_storage_versions(),
    }
}

fn print_version(json: bool) -> Result<(), String> {
    let report = version_report();
    if json {
        println!(
            "{}",
            serde_json::to_string(&report).map_err(|e| e.to_string())?
        );
    } else {
        let storage_read = report
            .readable_storage_formats
            .map(|format| format.to_string())
            .join(",");
        let backup_read = report
            .readable_backup_formats
            .map(|format| format.to_string())
            .join(",");
        let capabilities = report.supported_storage_capabilities.join(",");
        println!(
            "unionid {}\ntarget {}\nprotocols 1,2; streams 1\nstorage read {storage_read}; write {}\nbackup read {backup_read}\nsupported storage capabilities {capabilities}\ncodecs catalog/value/index/migration/receipt/maintenance/journal/backup {}/{}/{}/{}/{}/{}/{}/{}",
            report.software_version,
            report.target,
            report.current_storage.format,
            report.current_storage.catalog_codec,
            report.current_storage.value_codec,
            report.current_storage.index_key_codec,
            report.current_storage.migration_codec,
            report.current_storage.receipt_codec,
            report.current_storage.maintenance_codec,
            report.current_storage.journal_codec,
            report.current_storage.backup_codec,
        );
    }
    Ok(())
}

fn print_agent_manifest(json: bool) -> Result<(), String> {
    if json {
        println!(
            "{}",
            serde_json::to_string(&unionid::agent::manifest()).map_err(|e| e.to_string())?
        );
    } else {
        print!("{}", unionid::agent::render_markdown());
    }
    Ok(())
}

fn print_query_docs(json: bool) -> Result<(), String> {
    if json {
        println!(
            "{}",
            serde_json::to_string(&unionid::query_docs()).map_err(|error| error.to_string())?
        );
    } else {
        print!("{}", unionid::render_query_docs_markdown());
    }
    Ok(())
}

fn print_docs_catalog(category: Option<DocsCategoryArg>, json: bool) -> Result<(), String> {
    let catalog = unionid::docs_catalog(category.map(Into::into));
    if json {
        println!(
            "{}",
            serde_json::to_string(&catalog).map_err(|error| error.to_string())?
        );
        return Ok(());
    }

    println!("Unionid {} bundled documentation", catalog.software_version);
    let mut current_category = None;
    for topic in catalog.topics {
        let category = topic.category.as_str();
        if current_category != Some(category) {
            if current_category.is_some() {
                println!();
            }
            println!("{category}");
            current_category = Some(category);
        }
        println!("  {:<20} {}", topic.name, topic.title);
        println!("                       {}", topic.summary);
    }
    println!("\nRead a topic: unionid docs show <topic>");
    println!("LLM query bundle: unionid docs query");
    Ok(())
}

fn print_bundled_document(topic: &str, json: bool) -> Result<(), String> {
    let document = unionid::bundled_document(topic)
        .ok_or_else(|| format!("unknown documentation topic `{topic}`; run `unionid docs list`"))?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&document).map_err(|error| error.to_string())?
        );
    } else {
        print!("{}", unionid::render_bundled_document_markdown(&document));
    }
    Ok(())
}

fn doctor(db: Option<PathBuf>, json: bool) -> Result<(), String> {
    let database = match db {
        Some(path) => {
            if !path.is_file() {
                return Err("E_CONFIG: doctor database must already exist and be a file".into());
            }
            // redb may perform recovery bookkeeping while opening. Diagnose a
            // private byte-for-byte copy so the requested path is never repaired,
            // upgraded, created, or otherwise changed by doctor.
            let copy = DoctorCopy::create(&path)?;
            let engine =
                unionid::Engine::open_redb_read_only(&copy.0).map_err(|error| error.to_string())?;
            let introspection = engine.introspection();
            let receipt_capacity = engine
                .idempotency_status()
                .map_err(|error| error.to_string())?
                .capacity
                .expect("current Engine always supplies capacity");
            Some(DatabaseDiagnostics {
                receipt_capacity,
                storage: introspection.storage,
                storage_versions: introspection.storage_versions,
                required_storage_capabilities: introspection.required_storage_capabilities,
                read_only: introspection.read_only,
                schema: introspection.schema,
                migration_count: introspection.migration_count,
                migration_head: introspection.migration_head,
                backup_journal: introspection.backup_journal,
                table_count: introspection.tables.len(),
                type_count: introspection.types.len(),
            })
        }
        None => None,
    };
    let report = DoctorReport {
        schema_version: 1,
        ok: true,
        version: version_report(),
        database,
    };
    if json {
        println!(
            "{}",
            serde_json::to_string(&report).map_err(|e| e.to_string())?
        );
    } else {
        print_version(false)?;
        if let Some(database) = report.database {
            println!(
                "receipt capacity {:?}: {}/{} entries, {}/{} bytes",
                database.receipt_capacity.state,
                database.receipt_capacity.count,
                database.receipt_capacity.max_count,
                database.receipt_capacity.encoded_bytes,
                database.receipt_capacity.max_encoded_bytes
            );
            println!(
                "database {:?}\nread only yes\nschema revision {}\nschema hash {}\nmigrations {}",
                database.storage,
                database.schema.revision,
                database.schema.hash,
                database.migration_count
            );
        } else {
            println!("database not requested");
        }
        println!("doctor ok");
    }
    Ok(())
}

fn run(args: Args) -> Result<(), String> {
    match args.command {
        Command::Version { format } => print_version(matches!(format, Format::Json)),
        Command::Agent { format } => print_agent_manifest(matches!(format, AgentFormat::Json)),
        Command::Doctor { db, format } => doctor(db, matches!(format, Format::Json)),
        Command::Parquet {
            path,
            limit,
            schema,
            columns,
            offset,
            expanded,
            full,
            query,
            interactive,
            format,
        } => {
            let json = matches!(format, Format::Json);
            if query.is_some() || interactive {
                cli::query_parquet(&path, query, json)
            } else {
                cli::inspect_parquet_with_options(
                    &path,
                    &unionid::parquet::PreviewOptions {
                        limit: if schema {
                            0
                        } else {
                            limit.unwrap_or(if json {
                                unionid::parquet::DEFAULT_PREVIEW_ROWS
                            } else {
                                5
                            })
                        },
                        offset,
                        columns,
                    },
                    json,
                    full,
                    expanded,
                )
            }
        }
        Command::Docs { command: None } => print_docs_catalog(None, false),
        Command::Docs {
            command: Some(command),
        } => match command {
            DocsCommand::List { category, format } => {
                print_docs_catalog(category, matches!(format, Format::Json))
            }
            DocsCommand::Show { topic, format } => {
                print_bundled_document(&topic, matches!(format, DocsFormat::Json))
            }
            DocsCommand::Query { format } => print_query_docs(matches!(format, DocsFormat::Json)),
        },
        Command::Init { directory } => project::init(directory),
        Command::Project { .. } => unreachable!("project commands are handled before run"),
        Command::Server(server_args) => {
            let ServerArgs {
                addr,
                no_tcp,
                http_addr,
                http_request_timeout_ms,
                http_auth_token_env,
                db,
                db_dir,
                tokens_file,
                tokens_env,
                admin_token_env,
                idle_close_secs,
                redb_cache_mb,
                worker_threads,
                wal_path,
                snapshot_path,
                snapshot_every,
                read_only,
                receipt_retention_seconds,
                receipt_retention_interval_seconds,
                receipt_retention_max_receipts,
            } = *server_args;
            if !(1..=server::MAX_HTTP_REQUEST_TIMEOUT_MS).contains(&http_request_timeout_ms) {
                return Err(format!(
                    "E_CONFIG: --http-request-timeout-ms must be between 1 and {}",
                    server::MAX_HTTP_REQUEST_TIMEOUT_MS
                ));
            }
            server::run_server_with_options(server::ServerOptions {
                addr,
                db_path: db,
                db_dir,
                tokens_file,
                tokens_env,
                admin_token_env,
                idle_close_secs,
                redb_cache_mb,
                wal_path,
                snapshot_path,
                snapshot_every,
                read_only,
                retention: receipt_retention_seconds.map(|min_age_seconds| {
                    server::ReceiptRetentionSchedule {
                        policy: unionid::ReceiptRetentionPolicy {
                            min_age_seconds,
                            max_receipts: receipt_retention_max_receipts.unwrap_or(1000),
                        },
                        interval_seconds: receipt_retention_interval_seconds.unwrap_or(60),
                    }
                }),
                http: http_addr.map(|addr| server::HttpServerOptions {
                    addr,
                    no_tcp,
                    request_timeout_ms: http_request_timeout_ms,
                    auth_token_env: http_auth_token_env,
                    worker_threads,
                }),
            })
        }
        Command::Run {
            db,
            query,
            file,
            format,
            read_only,
        } => {
            let source = match source(query, file)? {
                Some(source) => source,
                None => cli::read_source(std::io::stdin().lock())?,
            };
            match db {
                Some(path) => cli::run_local_redb_read_only_with_options(
                    path,
                    Some(source),
                    matches!(format, Format::Json),
                    cli::HistoryOptions::default(),
                    read_only,
                ),
                None => cli::run_local(Some(source), matches!(format, Format::Json)),
            }
        }
        Command::Cli {
            addr,
            memory,
            db,
            query,
            file,
            format,
            history,
            no_history,
            read_only,
        } => {
            let source = source(query, file)?;
            let history = cli::HistoryOptions {
                disabled: no_history,
                path: history,
            };
            if let Some(path) = db {
                cli::run_local_redb_cli_read_only_with_options(
                    path,
                    source,
                    matches!(format, Format::Json),
                    history,
                    read_only,
                )
            } else if memory {
                cli::run_local_cli_with_options(source, matches!(format, Format::Json), history)
            } else {
                cli::run_cli_with_options(&addr, source, matches!(format, Format::Json), history)
            }
        }
        Command::Fmt {
            mut file,
            files,
            check,
            write,
        } => {
            file.extend(files);
            cli::format_files::run(file, check, write)
        }
        Command::Check { db, format } => cli::check_redb(db, matches!(format, Format::Json)),
        Command::Compact { db, format } => {
            cli::compact_redb(db, matches!(format, CompactFormat::Json))
        }
        Command::Clone {
            source,
            target,
            require_reflink,
            format,
        } => {
            let report = unionid::cow::clone_file(&source, &target, !require_reflink)
                .map_err(|error| error.to_string())?;
            if matches!(format, Format::Json) {
                println!(
                    "{}",
                    serde_json::to_string(&report).map_err(|error| error.to_string())?
                );
            } else {
                let mode = match report.mode {
                    unionid::cow::CloneMode::Reflink => "reflink",
                    unionid::cow::CloneMode::Copy => "copy",
                };
                println!(
                    "cloned {} -> {} (mode: {mode}, bytes: {})",
                    source.display(),
                    target.display(),
                    report.bytes
                );
            }
            Ok(())
        }
        Command::Upgrade {
            db,
            target,
            repo,
            capabilities,
            format,
        } => cli::upgrade_redb_with_capabilities(
            db,
            target,
            repo.as_deref(),
            &capabilities,
            matches!(format, Format::Json),
        ),
        Command::Migration { command } => match command {
            MigrationCommand::New { name, dir } => {
                let path = cli::migration_new(dir, &name)?;
                println!("{}", path.display());
                Ok(())
            }
            MigrationCommand::Plan {
                db, dir, format, ..
            } => cli::migration_plan(db, dir, matches!(format, Format::Json)),
            MigrationCommand::Apply {
                db, dir, format, ..
            } => cli::migration_apply(db, dir, matches!(format, Format::Json)),
            MigrationCommand::Advance {
                db,
                dir,
                max_steps,
                step_delay_ms,
                format,
            } => cli::migration_advance(
                db,
                dir,
                max_steps,
                step_delay_ms,
                matches!(format, Format::Json),
            ),
            MigrationCommand::Status { db, dir, format } => {
                cli::migration_status(db, dir, matches!(format, Format::Json))
            }
            MigrationCommand::Abort { db, format } => {
                cli::migration_abort(db, matches!(format, Format::Json))
            }
            MigrationCommand::Rehearse {
                db,
                dir,
                copy,
                format,
                ..
            } => cli::migration_rehearse(db, dir, copy, matches!(format, Format::Json)),
            MigrationCommand::Diff {
                db,
                schema,
                dir,
                name,
                format,
            } => cli::migration_diff(db, schema, dir, &name, matches!(format, Format::Json)),
        },
        Command::Receipts { command } => match command {
            ReceiptCommand::Retain {
                db,
                min_age_seconds,
                max_receipts,
                confirm,
                format,
            } => cli::receipt_retain(
                db,
                unionid::ReceiptRetentionPolicy {
                    min_age_seconds,
                    max_receipts,
                },
                confirm,
                matches!(format, Format::Json),
            ),
            ReceiptCommand::Status { db, format } => {
                cli::receipt_status(db, matches!(format, Format::Json))
            }
            ReceiptCommand::Prune {
                db,
                before_unix_ms,
                through_sequence,
                max_receipts,
                confirm,
                format,
            } => cli::receipt_prune(
                db,
                unionid::IdempotencyPruneOptions {
                    completed_before_unix_ms: before_unix_ms,
                    committed_through_sequence: through_sequence,
                    max_receipts,
                },
                confirm,
                matches!(format, Format::Json),
            ),
        },
        Command::Schema { command } => match command {
            SchemaCommand::Check { file, format } => {
                cli::schema_check(file, matches!(format, Format::Json))
            }
            SchemaCommand::Print { db, format } => match format {
                SchemaPrintFormat::Source => cli::schema_print_source(db),
                SchemaPrintFormat::Table => cli::schema_print(db, false),
                SchemaPrintFormat::Json => cli::schema_print(db, true),
            },
            SchemaCommand::Rust { file, db, output } => {
                cli::schema_rust(file.as_deref(), db, output.as_deref())
            }
            SchemaCommand::Describe { file, db, output } => {
                cli::schema_describe(file.as_deref(), db, output.as_deref())
            }
        },
        Command::Query { command } => match command {
            QueryCommand::Describe {
                schema,
                db,
                file,
                output,
            } => cli::query_describe(schema.as_deref(), db, &file, output.as_deref()),
            QueryCommand::Rust {
                schema,
                db,
                file,
                dir,
                name,
                output,
            } => match (file.as_deref(), dir.as_deref()) {
                (Some(file), None) => cli::query_rust(
                    schema.as_deref(),
                    db,
                    file,
                    name.as_deref(),
                    output.as_deref(),
                ),
                (None, Some(dir)) => {
                    cli::query_rust_bundle(schema.as_deref(), db, dir, output.as_deref())
                }
                _ => Err("provide exactly one of --file or --dir".into()),
            },
        },
        Command::Backup {
            command,
            db,
            output,
            format,
        } => match command {
            None => cli::backup_create(
                db.ok_or_else(|| "E_ARGUMENT: logical backup requires --db".to_owned())?,
                output.ok_or_else(|| "E_ARGUMENT: logical backup requires --output".to_owned())?,
                matches!(format, Format::Json),
            ),
            Some(BackupCommand::Incremental { command }) => match command {
                IncrementalBackupCommand::Init {
                    db,
                    repo,
                    journal_max_commits,
                    journal_max_bytes,
                    format,
                } => {
                    let mut options =
                        unionid::backup::incremental::IncrementalInitOptions::default();
                    if let Some(value) = journal_max_commits {
                        options.journal_max_commits = value;
                    }
                    if let Some(value) = journal_max_bytes {
                        options.journal_max_bytes = value;
                    }
                    cli::incremental_backup_init(db, repo, options, matches!(format, Format::Json))
                }
                IncrementalBackupCommand::Export {
                    db,
                    repo,
                    through_sequence,
                    max_segment_commits,
                    max_segment_bytes,
                    format,
                } => {
                    let options = unionid::backup::incremental::IncrementalExportOptions {
                        through_sequence,
                        max_commits_per_segment: max_segment_commits,
                        max_expanded_bytes_per_segment: max_segment_bytes,
                        ..Default::default()
                    };
                    cli::incremental_backup_export(
                        db,
                        repo,
                        options,
                        matches!(format, Format::Json),
                    )
                }
                IncrementalBackupCommand::List { repo, format } => {
                    cli::incremental_backup_list(repo, matches!(format, Format::Json))
                }
                IncrementalBackupCommand::Verify { repo, format } => {
                    cli::incremental_backup_verify(repo, matches!(format, Format::Json))
                }
                IncrementalBackupCommand::Checkpoint { db, repo, format } => {
                    cli::incremental_backup_checkpoint(db, repo, matches!(format, Format::Json))
                }
                IncrementalBackupCommand::Prune {
                    repo,
                    before_sequence,
                    confirm,
                    format,
                } => cli::incremental_backup_prune(
                    repo,
                    before_sequence,
                    confirm,
                    matches!(format, Format::Json),
                ),
                IncrementalBackupCommand::Disable {
                    db,
                    repo,
                    discard_unexported,
                    confirm,
                    format,
                } => cli::incremental_backup_disable(
                    db,
                    repo,
                    discard_unexported,
                    confirm,
                    matches!(format, Format::Json),
                ),
            },
        },
        Command::Restore {
            command,
            backup,
            db,
            format,
        } => match command {
            Some(RestoreCommand::Incremental {
                repo,
                db,
                at_sequence,
                format,
            }) => cli::incremental_backup_restore(
                repo,
                db,
                at_sequence,
                matches!(format, Format::Json),
            ),
            None => cli::backup_restore(
                backup.ok_or_else(|| "logical restore requires --backup".to_owned())?,
                db.ok_or_else(|| "logical restore requires --db".to_owned())?,
                matches!(format, Format::Json),
            ),
        },
        Command::ImportLegacy {
            snapshot,
            wal,
            db,
            format,
        } => cli::import_legacy(snapshot, wal, db, matches!(format, Format::Json)),
    }
}

fn run_migration_query_command(args: &Args) -> Option<i32> {
    use cli::migration_queries::{self, Action};
    let Command::Migration { command } = &args.command else {
        return None;
    };
    let (action, db, dir, queries, no_queries, query_report, verbose, format) = match command {
        MigrationCommand::Plan {
            db,
            dir,
            queries,
            no_queries,
            query_report,
            verbose,
            format,
        } => (
            Action::Plan,
            db,
            dir,
            queries,
            *no_queries,
            *query_report,
            *verbose,
            format,
        ),
        MigrationCommand::Apply {
            db,
            dir,
            queries,
            no_queries,
            query_report,
            verbose,
            format,
        } => (
            Action::Apply,
            db,
            dir,
            queries,
            *no_queries,
            *query_report,
            *verbose,
            format,
        ),
        MigrationCommand::Rehearse {
            db,
            dir,
            copy,
            queries,
            no_queries,
            query_report,
            verbose,
            format,
        } => (
            Action::Rehearse { copy: copy.clone() },
            db,
            dir,
            queries,
            *no_queries,
            *query_report,
            *verbose,
            format,
        ),
        _ => return None,
    };
    let json = matches!(format, Format::Json);
    let mode = match query_report {
        QueryReportFormat::Full => migration_queries::ReportMode::Full,
        QueryReportFormat::Compact => migration_queries::ReportMode::Compact,
    };
    match migration_queries::run_with_report(action, db, dir, queries.as_deref(), no_queries, mode)
    {
        Ok(None) => None,
        Ok(Some(report)) => match report.print_with_details(json, verbose) {
            Ok(()) => Some(0),
            Err(message) => exit_error(format!("E_IO: {message}"), args.error_output(), None),
        },
        Err(failure) => {
            let exit_code = classify_exit(&failure.error.code, false);
            if json {
                #[derive(Serialize)]
                struct Failure {
                    #[serde(flatten)]
                    envelope: ErrorEnvelope,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    query_validation: Option<migration_queries::Validation>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    retained_copy: Option<PathBuf>,
                }
                // Preserve typed fields while applying the existing non-query
                // JSON redaction policy to execution/I/O error messages.
                let mut error = *failure.error;
                error.message = structured_error(&error.to_string()).message;
                println!(
                    "{}",
                    serde_json::to_string(&Failure {
                        envelope: ErrorEnvelope {
                            schema_version: 1,
                            ok: false,
                            exit_code,
                            error
                        },
                        query_validation: failure.query_validation,
                        retained_copy: failure.retained_copy,
                    })
                    .expect("migration preflight error serialization cannot fail")
                );
            } else {
                eprintln!("{}", failure.error);
                if let Some(report) = failure.query_validation {
                    report.print_with_details(verbose);
                }
                if let Some(copy) = failure.retained_copy {
                    eprintln!("retained copy: {} (inspect before reusing)", copy.display());
                }
            }
            Some(exit_code)
        }
    }
}

fn run_project_command(args: &Args) -> Option<i32> {
    let Command::Project { command } = &args.command else {
        return None;
    };
    let ProjectCommand::Check { dir, format } = command;
    let report = project::check(dir);
    if matches!(format, Format::Json) {
        println!(
            "{}",
            serde_json::to_string(&report).expect("project check report serialization cannot fail")
        );
    } else {
        for stage in &report.stages {
            let phase = match stage.phase {
                project::ProjectCheckPhase::Schema => "schema",
                project::ProjectCheckPhase::Migrations => "migrations",
                project::ProjectCheckPhase::Queries => "queries",
            };
            let status = match stage.status {
                project::ProjectCheckStatus::NotChecked => "not checked",
                project::ProjectCheckStatus::Passed => "passed",
                project::ProjectCheckStatus::Failed => "failed",
            };
            println!(
                "{phase}: {status} ({} files, {} bytes)",
                stage.files, stage.source_bytes
            );
        }
        if let Some(error) = &report.error {
            if let Some(span) = error.span {
                eprintln!(
                    "{}: {}: {} (line {}, column {})",
                    error.path, error.code, error.message, span.line, span.column
                );
            } else {
                eprintln!("{}: {}: {}", error.path, error.code, error.message);
            }
        } else {
            println!("project check ok");
        }
    }
    Some(
        report
            .error
            .as_ref()
            .map_or(0, |error| classify_exit(&error.code, false)),
    )
}

fn main() {
    let raw = std::env::args_os().collect::<Vec<_>>();
    let json_requested = raw.iter().any(|argument| argument == "--format=json")
        || raw
            .windows(2)
            .any(|pair| pair[0] == "--format" && pair[1] == "json");
    let query_command = raw
        .get(1)
        .and_then(|value| value.to_str())
        .is_some_and(|value| matches!(value, "run" | "cli"));
    let args = match Args::try_parse_from(raw) {
        Ok(args) => args,
        Err(error) => {
            let exit_code = error.exit_code();
            if exit_code == 0 {
                let _ = error.print();
                std::process::exit(0);
            }
            if json_requested && !query_command {
                exit_error(
                    format!("E_ARGUMENT: {error}"),
                    ErrorOutput {
                        json: true,
                        query_response: false,
                        integrity: false,
                    },
                    Some(2),
                );
            }
            let _ = error.print();
            std::process::exit(exit_code);
        }
    };
    if let Some(exit_code) =
        run_migration_query_command(&args).or_else(|| run_project_command(&args))
    {
        if exit_code != 0 {
            std::process::exit(exit_code);
        }
        return;
    }
    let output = args.error_output();
    if let Err(error) = run(args) {
        exit_error(error, output, None);
    }
}

fn exit_error(message: String, output: ErrorOutput, forced: Option<i32>) -> ! {
    let error = structured_error(&message);
    let exit_code = forced.unwrap_or_else(|| classify_exit(&error.code, output.integrity));
    if output.json && !output.query_response {
        println!(
            "{}",
            serde_json::to_string(&ErrorEnvelope {
                schema_version: 1,
                ok: false,
                exit_code,
                error,
            })
            .expect("error envelope serialization cannot fail")
        );
    } else {
        eprintln!("{message}");
    }
    std::process::exit(exit_code);
}

fn structured_error(message: &str) -> unionid::Error {
    let code = message
        .split_once(':')
        .map(|(prefix, _)| prefix)
        .filter(|prefix| {
            prefix.starts_with("E_") && prefix.chars().all(|c| c == '_' || c.is_ascii_uppercase())
        })
        .unwrap_or_else(|| {
            if message.starts_with("connect ") || message.contains("connection") {
                "E_CONNECTION"
            } else if message.contains("canonically formatted") {
                "E_INPUT"
            } else {
                "E_IO"
            }
        });
    let detail = if code == "E_ARGUMENT" {
        "invalid command-line arguments; run --help"
    } else {
        message
            .strip_prefix(code)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(str::trim)
            .unwrap_or(message)
    };
    // Parquet file and schema-field paths are part of this local inspection
    // command's diagnostic contract. Other commands retain the conservative
    // quoted-content redaction used by shared non-query JSON envelopes.
    let detail = if code.starts_with("E_PARQUET_") {
        detail.to_owned()
    } else {
        redact_quoted(detail)
    };
    let error = unionid::Error::new(code, detail);
    match code {
        "E_PARQUET_FORMAT" => {
            error.with_hint("verify that the path is a complete local Parquet file")
        }
        "E_PARQUET_TYPE" | "E_PARQUET_VALUE" => {
            error.with_hint("project or convert the field to a supported lossless Parquet type")
        }
        "E_PARQUET_IO" => error.with_hint("check that the local path exists and is readable"),
        _ => error,
    }
}

fn redact_quoted(message: &str) -> String {
    let mut output = String::with_capacity(message.len());
    let mut quoted = false;
    for character in message.chars() {
        if character == '\'' {
            if quoted {
                output.push_str("<redacted>'");
            } else {
                output.push('\'');
            }
            quoted = !quoted;
        } else if !quoted {
            output.push(character);
        }
    }
    if quoted {
        output.push_str("<redacted>");
    }
    output
}

fn classify_exit(code: &str, integrity: bool) -> i32 {
    if integrity {
        return 6;
    }
    match code {
        "E_ARGUMENT" | "E_CONFIG" => 2,
        "E_ARITH"
        | "E_BYTES"
        | "E_CELLS"
        | "E_CONSTRAINT"
        | "E_CURSOR_CODEC"
        | "E_CURSOR_DATABASE"
        | "E_CURSOR_INTEGRITY"
        | "E_CURSOR_LIMIT"
        | "E_CURSOR_QUERY"
        | "E_CURSOR_SCHEMA"
        | "E_CURSOR_STALE"
        | "E_DECIMAL_RANGE"
        | "E_DECIMAL_TYPE"
        | "E_EVALUATIONS"
        | "E_EXPECTATION"
        | "E_EXPECTATION_CONTEXT"
        | "E_FIELD"
        | "E_IDEMPOTENCY_CAPACITY"
        | "E_IDEMPOTENCY_CONFLICT"
        | "E_IDEMPOTENCY_DIGEST"
        | "E_IDEMPOTENCY_KEY"
        | "E_IDEMPOTENCY_LIMIT"
        | "E_IDEMPOTENCY_NOT_MUTATION"
        | "E_IDEMPOTENCY_PRUNE"
        | "E_INCOMPLETE"
        | "E_INDEX"
        | "E_INDEX_KEY_LIMIT"
        | "E_INPUT"
        | "E_KEY"
        | "E_LIMIT"
        | "E_MAINTENANCE_REQUIRED"
        | "E_MATCH"
        | "E_MIGRATION"
        | "E_OUTPUTS"
        | "E_PAGE_ORDER"
        | "E_PAGE_SHAPE"
        | "E_PARAM_EXTRA"
        | "E_PARAM_MISSING"
        | "E_PARAM_TYPE"
        | "E_PARQUET_FORMAT"
        | "E_PARQUET_TYPE"
        | "E_PARQUET_VALUE"
        | "E_PREPARE"
        | "E_PROTOCOL_TYPE"
        | "E_QUERY"
        | "E_READ_ONLY"
        | "E_RECEIPTS"
        | "E_SCALAR_LITERAL"
        | "E_SCHEMA"
        | "E_SCHEMA_CHANGED"
        | "E_SCHEMA_DIFF"
        | "E_SERDE"
        | "E_STEPS"
        | "E_SYNTAX"
        | "E_TABLE"
        | "E_TYPE" => 3,
        "E_BUSY" | "E_CONNECTION" | "E_PROTOCOL" | "E_PROTOCOL_VERSION" | "E_READ_SNAPSHOT"
        | "E_SHUTDOWN" | "E_TIMEOUT" => 4,
        "E_BACKUP"
        | "E_BACKUP_ARCHIVE"
        | "E_BACKUP_CHAIN"
        | "E_CHECKPOINT"
        | "E_CODEC"
        | "E_CODEC_KEY"
        | "E_CODEC_VERSION"
        | "E_FORMAT_VERSION"
        | "E_IO"
        | "E_PARQUET_IO"
        | "E_STORAGE"
        | "E_STORAGE_REOPEN_REQUIRED"
        | "E_STORAGE_UPGRADE"
        | "E_STORAGE_UPGRADE_REQUIRED"
        | "E_TIME" => 5,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Args, BackupCommand, Command, IncrementalBackupCommand, classify_exit};

    #[test]
    fn compaction_state_errors_keep_stable_exit_classes() {
        assert_eq!(classify_exit("E_MAINTENANCE_REQUIRED", false), 3);
        assert_eq!(classify_exit("E_BUSY", false), 4);
        assert_eq!(classify_exit("E_STORAGE_REOPEN_REQUIRED", false), 5);
    }

    #[test]
    fn logical_and_incremental_backup_cli_shapes_coexist() {
        let logical = Args::try_parse_from([
            "unionid", "backup", "--db", "app.redb", "--output", "app.json",
        ])
        .unwrap();
        assert!(matches!(
            logical.command,
            Command::Backup { command: None, .. }
        ));

        let incremental = Args::try_parse_from([
            "unionid",
            "backup",
            "incremental",
            "verify",
            "--repo",
            "backups",
        ])
        .unwrap();
        assert!(matches!(
            incremental.command,
            Command::Backup {
                command: Some(BackupCommand::Incremental {
                    command: IncrementalBackupCommand::Verify { .. }
                }),
                ..
            }
        ));
    }

    #[test]
    fn incremental_lifecycle_commands_select_json_error_output() {
        for command in ["checkpoint", "prune", "disable"] {
            let mut arguments = vec![
                "unionid",
                "backup",
                "incremental",
                command,
                "--repo",
                "backups",
                "--format",
                "json",
            ];
            if command != "prune" {
                arguments.extend(["--db", "app.redb"]);
            } else {
                arguments.extend(["--before-sequence", "1"]);
            }
            let args = Args::try_parse_from(arguments).unwrap();
            assert!(args.error_output().json, "{command}");
        }
    }
}
