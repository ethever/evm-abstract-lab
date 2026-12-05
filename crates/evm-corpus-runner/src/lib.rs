//! Stream bytecode worklists through replaceable, isolated worker executables.
//!
//! The supervisor owns input validation, resource limits and atomic checkpoints.
//! Worker setup and successful counters are generic JSON and integer maps; this
//! crate has no dependency on a particular EVM analysis engine.

use clap::Args;
use serde_json::Value;
use std::{
    num::{NonZeroU64, NonZeroUsize},
    path::PathBuf,
};

#[cfg(target_os = "linux")]
mod runner;
#[cfg(target_os = "linux")]
pub use runner::{run, run_legacy, wire, worker};

/// Corpus acquisition, persistence and scheduling options shared by frontends.
#[derive(Args, Clone, Debug)]
pub struct BatchArgs {
    /// Existing read-only DuckDB database containing code_hash and bytecode BLOBs.
    #[arg(
        long,
        required_unless_present = "retry_from",
        conflicts_with = "retry_from"
    )]
    pub database: Option<PathBuf>,
    /// Read only the original failing runtimes from a completed batch output.
    #[arg(
        long,
        required_unless_present = "database",
        conflicts_with = "database"
    )]
    pub retry_from: Option<PathBuf>,
    /// Inclusive physical rowid in a frozen DuckDB worklist.
    #[arg(long, requires = "database")]
    pub from_rowid: Option<u64>,
    /// JSON array of increasing {memory_mib, jobs} tiers.
    #[arg(long, conflicts_with_all = ["jobs", "memory_mib"])]
    pub memory_ladder: Option<PathBuf>,
    /// Read cores N, half, full, status and quit commands from stdin.
    #[arg(long, conflicts_with = "memory_ladder")]
    pub repl: bool,
    /// Initial number of CPUs for the interactive scan (defaults to half mode).
    #[arg(long, requires = "repl")]
    pub cores: Option<NonZeroUsize>,
    /// Worker executable, pinned for the entire scan and memory ladder.
    #[arg(long)]
    pub worker_executable: Option<PathBuf>,
    /// JSON object passed unchanged as options in the version 2 worker setup.
    #[arg(long, value_parser = worker_options)]
    pub worker_options: Option<Value>,
    /// Directory for run identity, resumable parts, failures and summary.
    #[arg(long)]
    pub output: PathBuf,
    /// Materialized worklist table, optionally qualified by schema and catalog.
    #[arg(long, default_value = "gigahorse_stake_to_bytecode_worklist")]
    pub table: String,
    /// DuckDB CLI executable. Nix builds use the pinned package.
    #[arg(long, default_value = option_env!("EVM_BATCH_DUCKDB").unwrap_or("duckdb"))]
    pub duckdb: PathBuf,
    /// Worker processes; defaults to CPU and available memory headroom.
    #[arg(long)]
    pub jobs: Option<NonZeroUsize>,
    /// Hard wall-clock deadline per runtime.
    #[arg(long, default_value = "30")]
    pub timeout_seconds: NonZeroU64,
    /// Address space available to each individual worker, in MiB.
    #[arg(long, default_value = "4096")]
    pub memory_mib: NonZeroU64,
    /// Select the lowest N code hashes for a reproducible bounded run.
    #[arg(long, requires = "database")]
    pub limit: Option<NonZeroU64>,
}

fn worker_options(text: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    if !value.is_object() {
        return Err("worker options must be a JSON object".into());
    }
    Ok(value)
}

/// Run a version 2 worker scan and return the summary JSON.
#[cfg(not(target_os = "linux"))]
pub fn run(_args: BatchArgs) -> std::io::Result<String> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "corpus workers require Linux",
    ))
}

/// Run a compatible version 1 worker with the caller's `{fork, config}` setup.
#[cfg(not(target_os = "linux"))]
pub fn run_legacy(_args: BatchArgs, _setup: Value) -> std::io::Result<String> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "corpus workers require Linux",
    ))
}
