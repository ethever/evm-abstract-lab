//! Linux process isolation and checkpointed corpus scheduling.
mod affinity;
mod input;
mod ladder;
mod live;
mod repl;
mod retry;
mod schedule;
mod source;
mod store;
pub mod wire;
pub mod worker;

use super::BatchArgs;
use alloy_primitives::{B256, hex, map::B256Set};
use live::{FailureCounts, Progress};
use schedule::{Next, Schedule};
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    fs, io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use store::{CompletedPart, Failure, Store};
use worker::{Outcome, Protocol, WorkerConfig};

const ACCEPTANCE: &str = "target-proof";
const PART_ROWS: usize = 256;
const PART_BYTES: usize = 4 * 1024 * 1024;

struct Runtime {
    hash: [u8; 32],
    code: Vec<u8>,
}

struct PartWork {
    index: u64,
    digest: String,
    inputs: usize,
    remaining: AtomicUsize,
    results: Mutex<CompletedPart>,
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
    worker: &'a WorkerConfig,
    args: &'a BatchArgs,
    memory: u64,
    store: &'a Store,
    source: &'a source::Worklist,
    progress: &'a Progress,
    resources_only: bool,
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
                self.worker,
                self.memory,
                Duration::from_secs(self.args.timeout_seconds.get()),
            )?),
        };
        match slot.run(&row.code)? {
            Outcome::Failed(reason) => {
                let failure = Failure {
                    code_hash: hex::encode_prefixed(row.hash),
                    bytecode: hex::encode_prefixed(row.code),
                    reason,
                };
                part.results
                    .lock()
                    .expect("part results lock")
                    .failures
                    .push(failure);
            }
            Outcome::Completed(metrics) if !metrics.is_empty() => {
                let mut results = part.results.lock().expect("part results lock");
                worker::merge_metrics(&mut results.metrics, &metrics)?;
                let mut hash = None;
                for (name, value) in &metrics {
                    if *value > 0 {
                        let hash: &String =
                            hash.get_or_insert_with(|| hex::encode_prefixed(row.hash));
                        results
                            .metric_examples
                            .entry(name.clone())
                            .and_modify(|old| {
                                if hash.as_str() < old.as_str() {
                                    old.clone_from(hash);
                                }
                            })
                            .or_insert_with(|| hash.clone());
                    }
                }
            }
            // V1 successes have no counters. They only participate in the final
            // completion decrement and never lock or allocate per-runtime data.
            Outcome::Completed(_) => {}
        }
        if part.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let CompletedPart {
                failures,
                metrics,
                metric_examples,
            } = std::mem::take(&mut *part.results.lock().expect("part results lock"));
            let counts = FailureCounts::from_failures(part.index, &failures);
            self.store.commit(
                part.index,
                &part.digest,
                part.inputs,
                failures,
                metrics.clone(),
                metric_examples.clone(),
            )?;
            self.progress.record(
                part.index,
                part.inputs,
                counts,
                metrics,
                metric_examples,
                false,
            )?;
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
        if let Some(part) = self.store.completed(index, &digest, &rows)? {
            self.progress.record(
                index,
                inputs,
                FailureCounts::from_failures(index, &part.failures),
                part.metrics,
                part.metric_examples,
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
            results: Mutex::default(),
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
        let scanned = self
            .source
            .scan(self.args, self.resources_only, |hash, code| {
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

/// Run a generic version 2 worker, returning the final JSON summary.
pub fn run(args: BatchArgs) -> io::Result<String> {
    let options = args.worker_options.clone().unwrap_or_else(|| json!({}));
    if !options.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worker options must be a JSON object",
        ));
    }
    if args.worker_executable.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--worker-executable is required for a standalone scan",
        ));
    }
    run_configured(args, Protocol::V2, json!({"protocol":2,"options":options}))
}

/// Run a version 1 worker with an engine-specific `{fork, config}` setup.
///
/// The historical target-proof identity retains its fields and values, allowing
/// a pinned old worker to reuse its existing checkpoints.
pub fn run_legacy(args: BatchArgs, setup: Value) -> io::Result<String> {
    if !setup.is_object() || setup.get("fork").is_none() || !setup["config"].is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "legacy worker setup requires fork and config",
        ));
    }
    if args.worker_options.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--worker-options requires a version 2 worker",
        ));
    }
    run_configured(args, Protocol::V1, setup)
}

fn run_configured(mut args: BatchArgs, protocol: Protocol, setup: Value) -> io::Result<String> {
    // Keep the same open file for hashing, every tier and every worker restart,
    // including when its original pathname is replaced during a long scan.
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
    let worker = WorkerConfig {
        executable,
        setup,
        protocol,
    };
    if let Some(spec) = args.memory_ladder.take() {
        return ladder::run(args, &spec, &worker);
    }
    Ok(run_once(args, &worker, false)?.to_string())
}

fn acceptance(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::V1 => ACCEPTANCE,
        Protocol::V2 => "worker-completed",
    }
}

fn run_identity(
    args: &BatchArgs,
    source: &source::Worklist,
    worker: &WorkerConfig,
    resources_only: bool,
) -> io::Result<Value> {
    let binary = store::file_sha256(&worker.executable)?;
    let source = source.identity(args)?;
    Ok(match worker.protocol {
        Protocol::V1 => json!({"schema":1, "acceptance":ACCEPTANCE,"binary_sha256":binary,
            "source":source,"limit":args.limit,"fork":worker.setup["fork"],"config":worker.setup["config"],
            "timeout_seconds":args.timeout_seconds,"memory_mib":args.memory_mib,
            "part_rows":PART_ROWS,"part_bytes":PART_BYTES}),
        Protocol::V2 => json!({"schema":2,"protocol":2,"acceptance":acceptance(worker.protocol),
            "worker_sha256":binary,"options":worker.setup["options"],"source":source,"limit":args.limit,
            "timeout_seconds":args.timeout_seconds,"memory_mib":args.memory_mib,
            "retry_filter":if resources_only {"resource_failures"} else {"all_failures"},
            "part_rows":PART_ROWS,"part_bytes":PART_BYTES}),
    })
}

fn run_once(args: BatchArgs, worker: &WorkerConfig, resources_only: bool) -> io::Result<Value> {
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
    let source = source::Worklist::open(&args)?;
    let identity = run_identity(&args, &source, worker, resources_only)?;
    let store = Store::open(args.output.clone(), &identity)?;
    let progress = Progress::open(&args.output, worker.protocol)?;
    let pool = Pool {
        worker,
        args: &args,
        memory,
        store: &store,
        source: &source,
        progress: &progress,
        resources_only,
    };
    eprintln!(
        "Scanning {} using {jobs} persistent workers ({})",
        args.table,
        acceptance(worker.protocol)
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
