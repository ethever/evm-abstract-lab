//! Stream a code-hash worklist into persistent isolated decompiler processes.
mod affinity;
mod input;
mod ladder;
mod live;
mod repl;
mod retry;
mod schedule;
mod source;
mod store;
mod wire;
pub(crate) mod worker;

use alloy_primitives::{B256, hex, map::B256Set};
use clap::{Args, ValueEnum};
use evm_decompile::{Config, ExecutionDomain, Fork};
use live::{FailureCounts, Progress};
use schedule::{Next, Schedule};
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    fs, io,
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use store::{Failure, Store};

const ACCEPTANCE: &str = "target-proof";
const PART_ROWS: usize = 256;
const PART_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, ValueEnum)]
enum Domain {
    Generic,
    EthereumTransactions,
}

#[derive(Args, Clone)]
pub(crate) struct BatchArgs {
    /// Existing read-only DuckDB database containing code_hash and bytecode BLOBs.
    #[arg(
        long,
        required_unless_present = "retry_from",
        conflicts_with = "retry_from"
    )]
    database: Option<PathBuf>,
    /// Read only the original failing runtimes from a completed batch output.
    #[arg(
        long,
        required_unless_present = "database",
        conflicts_with = "database"
    )]
    retry_from: Option<PathBuf>,
    /// Inclusive physical rowid in a frozen DuckDB worklist; useful for a verified prefix handoff.
    #[arg(long, requires = "database")]
    from_rowid: Option<u64>,
    /// JSON array of increasing {memory_mib, jobs} tiers. Only failures advance.
    #[arg(long, conflicts_with_all = ["jobs", "memory_mib"])]
    memory_ladder: Option<PathBuf>,
    /// Read cores N, half, full, status and quit commands from stdin during this scan.
    #[arg(long, conflicts_with = "memory_ladder")]
    repl: bool,
    /// Initial number of CPUs for the interactive scan (defaults to half mode).
    #[arg(long, requires = "repl")]
    cores: Option<NonZeroUsize>,
    /// Pin an existing batch-worker executable, retaining its checkpoint identity.
    #[arg(long, requires = "repl")]
    worker_executable: Option<PathBuf>,
    /// Directory for run identity, resumable parts, failures and summary.
    #[arg(long)]
    output: PathBuf,
    #[arg(long, default_value = "gigahorse_stake_to_bytecode_worklist")]
    table: String,
    /// DuckDB CLI executable. Nix builds use the pinned package.
    #[arg(long, default_value = option_env!("EVM_BATCH_DUCKDB").unwrap_or("duckdb"))]
    duckdb: PathBuf,
    /// Worker processes. Default uses the smaller of available CPU and memory headroom.
    #[arg(long)]
    jobs: Option<NonZeroUsize>,
    /// Hard wall-clock deadline per runtime.
    #[arg(long, default_value = "30")]
    timeout_seconds: NonZeroU64,
    /// Address space available to each individual worker, in MiB.
    #[arg(long, default_value = "4096")]
    memory_mib: NonZeroU64,
    /// Select the lowest N code hashes for a reproducible bounded run.
    #[arg(long, requires = "database")]
    limit: Option<NonZeroU64>,
    #[arg(long, default_value_t = Fork::default())]
    fork: Fork,
    #[arg(long, value_enum, default_value = "ethereum-transactions")]
    execution_domain: Domain,
}

struct Runtime {
    hash: [u8; 32],
    code: Vec<u8>,
}

struct PartWork {
    index: u64,
    digest: String,
    inputs: usize,
    remaining: AtomicUsize,
    failures: Mutex<Vec<Failure>>,
}

struct Job {
    row: Runtime,
    part: Arc<PartWork>,
}

fn default_jobs(memory: u64, cpus: usize) -> usize {
    let cpu = cpus.saturating_sub(5).max(1);
    let bytes = available_memory().unwrap_or(memory);
    cpu.min(
        usize::try_from((bytes - bytes / 4) / memory)
            .unwrap_or(usize::MAX)
            .max(1),
    )
}

fn available_memory() -> Option<u64> {
    let available = fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
        s.lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    });
    // Inside containers MemAvailable can describe the host. Respect a tighter cgroup
    // budget as well; an explicit --jobs is available for measured deployments.
    let group = fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|text| {
            let name = text.lines().find_map(|line| line.strip_prefix("0::"))?;
            let dir = Path::new("/sys/fs/cgroup").join(name.trim_start_matches('/'));
            let left = |p: &Path| {
                let max = fs::read_to_string(p.join("memory.max"))
                    .ok()?
                    .trim()
                    .parse::<u64>()
                    .ok()?;
                let used = fs::read_to_string(p.join("memory.current"))
                    .ok()?
                    .trim()
                    .parse::<u64>()
                    .ok()?;
                Some(max.saturating_sub(used))
            };
            dir.ancestors()
                .take_while(|p| p.starts_with("/sys/fs/cgroup"))
                .filter_map(left)
                .min()
        });
    available.into_iter().chain(group).min()
}

struct Pool<'a> {
    executable: &'a Path,
    config: &'a Config,
    args: &'a BatchArgs,
    memory: u64,
    store: &'a Store,
    source: &'a source::Worklist,
    progress: &'a Progress,
}

impl Pool<'_> {
    fn process(&self, lane: usize, schedule: &Schedule<Job>) -> io::Result<()> {
        let mut slot = None;
        loop {
            let job = match schedule.next(lane, slot.is_some()) {
                Next::Done => return Ok(()),
                Next::Release => {
                    slot = None;
                    continue;
                }
                Next::Job(job) => job,
            };
            let result = self.process_job(job, &mut slot);
            schedule.finished();
            result?;
        }
    }

    fn process_job(
        &self,
        Job { row, part }: Job,
        slot: &mut Option<worker::Slot>,
    ) -> io::Result<()> {
        let slot = match slot {
            Some(slot) => slot,
            None => slot.insert(worker::Slot::new(
                self.executable,
                self.args.fork,
                self.config,
                self.memory,
                Duration::from_secs(self.args.timeout_seconds.get()),
            )?),
        };
        if let Some(reason) = slot.run(&row.code)? {
            let failure = Failure {
                code_hash: hex::encode_prefixed(row.hash),
                bytecode: hex::encode_prefixed(row.code),
                reason,
            };
            part.failures.lock().expect("failure lock").push(failure);
        }
        if part.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let failures = std::mem::take(&mut *part.failures.lock().expect("failure lock"));
            let n = failures.len();
            let counts = FailureCounts::from_failures(part.index, &failures);
            self.store
                .commit(part.index, &part.digest, part.inputs, failures)?;
            self.progress.record(part.inputs, n, counts, false)?;
        }
        Ok(())
    }

    fn submit(
        &self,
        schedule: &Schedule<Job>,
        index: u64,
        mut rows: Vec<Runtime>,
    ) -> io::Result<()> {
        let digest = Store::part_digest(&rows);
        let inputs = rows.len();
        if let Some(failures) = self.store.completed(index, &digest, &rows)? {
            self.progress.record(
                inputs,
                failures.len(),
                FailureCounts::from_failures(index, &failures),
                true,
            )?;
            return Ok(());
        }
        // Start large jobs early without globally sorting or materializing the corpus.
        rows.sort_unstable_by_key(|r| Reverse(r.code.len()));
        let part = Arc::new(PartWork {
            index,
            digest,
            inputs,
            remaining: AtomicUsize::new(inputs),
            failures: Mutex::default(),
        });
        for row in rows {
            schedule.send(Job {
                row,
                part: Arc::clone(&part),
            })?;
        }
        Ok(())
    }

    fn feed(&self, schedule: &Schedule<Job>) -> io::Result<Option<(u64, u64, u64)>> {
        let mut rows = Vec::with_capacity(PART_ROWS);
        let mut bytes = 0;
        let mut index = 0;
        // A previous-stage source already enforces uniqueness while checking its failure records.
        let delta = matches!(self.source, source::Worklist::Failures(_));
        let mut seen = B256Set::default();
        let mut unique = 0;
        let mut interrupted = false;
        let scanned = self.source.scan(self.args, |hash, code| {
            // Stop between complete part submissions. Buffered, unsubmitted rows
            // will be rediscovered with the same part boundaries on resume.
            if schedule.draining() {
                interrupted = true;
                return Err("batch drain requested".into());
            }
            if delta || seen.insert(B256::from(hash)) {
                unique += 1;
                bytes += code.len();
                rows.push(Runtime { hash, code });
                if rows.len() >= PART_ROWS || bytes >= PART_BYTES {
                    self.submit(
                        schedule,
                        index,
                        std::mem::replace(&mut rows, Vec::with_capacity(PART_ROWS)),
                    )
                    .map_err(|e| e.to_string())?;
                    index += 1;
                    bytes = 0;
                }
            }
            Ok(())
        });
        if interrupted {
            return Ok(None);
        }
        let scanned = scanned.map_err(io::Error::other)?;
        if !rows.is_empty() {
            self.submit(schedule, index, rows)?;
            index += 1;
        }
        Ok(Some((scanned, unique, index)))
    }

    fn execute(&self, schedule: &Schedule<Job>) -> io::Result<Option<(u64, u64, u64)>> {
        use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
        thread::scope(|scope| {
            let mut handles = Vec::new();
            for lane in 0..schedule.max_jobs() {
                let handle = thread::Builder::new().spawn_scoped(scope, move || {
                    let result = catch_unwind(AssertUnwindSafe(|| self.process(lane, schedule)))
                        .unwrap_or_else(|_| {
                            Err(io::Error::other("batch supervisor thread panicked"))
                        });
                    if result.is_err() {
                        schedule.abort();
                    }
                    result
                });
                match handle {
                    Ok(handle) => handles.push(handle),
                    Err(err) => {
                        schedule.abort();
                        return Err(err);
                    }
                }
            }
            let source = catch_unwind(AssertUnwindSafe(|| self.feed(schedule)));
            schedule.close();
            for handle in handles {
                handle
                    .join()
                    .map_err(|_| io::Error::other("batch supervisor thread panicked"))??;
            }
            source.unwrap_or_else(|panic| resume_unwind(panic))
        })
    }
}

pub(crate) fn run(mut args: BatchArgs) -> io::Result<String> {
    if let Some(spec) = args.memory_ladder.take() {
        return ladder::run(args, &spec);
    }
    Ok(run_once(args)?.to_string())
}

fn run_once(args: BatchArgs) -> io::Result<Value> {
    let started = Instant::now();
    let memory = args
        .memory_mib
        .get()
        .checked_mul(1 << 20)
        .ok_or_else(|| io::Error::other("invalid memory limit"))?;
    let affinity = args.repl.then(affinity::Affinity::inherited).transpose()?;
    let initial_mode = match (&affinity, args.cores) {
        (Some(cpus), Some(count)) => cpus
            .count_profile(count.get())
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?,
        _ => affinity::Profile::Half,
    };
    let baseline_cpus = match &affinity {
        Some(cpus) => cpus.cpus(affinity::Profile::Half).len(),
        None => thread::available_parallelism().map_or(1, NonZeroUsize::get),
    };
    let configured = args
        .jobs
        .map_or_else(|| default_jobs(memory, baseline_cpus), NonZeroUsize::get);
    let half_jobs = if affinity.is_some() {
        configured.min(baseline_cpus)
    } else {
        configured
    };
    let jobs = args
        .cores
        .map_or(half_jobs, |count| half_jobs.min(count.get()));
    let max_jobs = if let Some(cpus) = &affinity {
        cpus.apply_tree(initial_mode)?;
        cpus.cpus(affinity::Profile::Full).len()
    } else {
        jobs
    };
    // The fd holds the same worker image for the identity check, launch and
    // all replacements, even when its original pathname is moved or upgraded.
    use std::os::fd::AsRawFd;
    let pinned = fs::File::open(
        args.worker_executable
            .as_deref()
            .unwrap_or(Path::new("/proc/self/exe")),
    )?;
    let executable = PathBuf::from(format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        pinned.as_raw_fd()
    ));
    let source = source::Worklist::open(&args)?;
    let config = Config {
        execution_domain: match args.execution_domain {
            Domain::Generic => ExecutionDomain::Generic,
            Domain::EthereumTransactions => ExecutionDomain::EthereumTransactions,
        },
        ..Default::default()
    };
    let identity = json!({"schema":1, "acceptance": ACCEPTANCE, "binary_sha256":store::file_sha256(&executable)?,
        "source":source.identity(&args)?, "limit":args.limit,
        "fork":args.fork, "config":config, "timeout_seconds":args.timeout_seconds,
        "memory_mib":args.memory_mib, "part_rows":PART_ROWS, "part_bytes":PART_BYTES});
    let store = Store::open(args.output.clone(), &identity)?;
    let progress = Progress::open(&args.output)?;
    let pool = Pool {
        executable: &executable,
        config: &config,
        args: &args,
        memory,
        store: &store,
        source: &source,
        progress: &progress,
    };
    eprintln!(
        "Checking exact jump targets in {} using {jobs} persistent workers",
        args.table
    );
    let schedule = Schedule::new(jobs, max_jobs);
    let completed = if let Some(cpus) = affinity {
        repl::run(&pool, &schedule, &cpus, half_jobs, initial_mode)?
    } else {
        pool.execute(&schedule)?
    };
    let Some((scanned, unique, parts)) = completed else {
        let mut report = progress.stopped()?;
        report["state"] = "stopped".into();
        return Ok(report);
    };
    let (mut summary, resumed) = progress.finish(unique)?;
    let elapsed = started.elapsed().as_secs_f64();
    summary["source_rows"] = scanned.into();
    summary["unique_runtimes"] = unique.into();
    summary["newly_processed"] = (unique - resumed).into();
    summary["workers"] = jobs.into();
    summary["elapsed_seconds"] = elapsed.into();
    summary["new_runtimes_per_second"] = ((unique - resumed) as f64 / elapsed).into();
    store.finish(parts, &summary)?;
    Ok(summary)
}
