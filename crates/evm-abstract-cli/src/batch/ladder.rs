//! Apply increasing per-worker memory ceilings to the failures of each preceding run.
use super::{BatchArgs, run_once, source::Worklist, store};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write},
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tier {
    memory_mib: NonZeroU64,
    jobs: NonZeroUsize,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn tiers(bytes: &[u8]) -> io::Result<Vec<Tier>> {
    let steps: Vec<Tier> = serde_json::from_slice(bytes)?;
    if steps.is_empty() || steps.windows(2).any(|p| p[0].memory_mib >= p[1].memory_mib) {
        return Err(invalid(
            "memory ladder requires strictly increasing positive MiB limits",
        ));
    }
    if steps
        .iter()
        .any(|s| s.memory_mib.get().checked_mul(1 << 20).is_none())
    {
        return Err(invalid("invalid memory ladder ceiling"));
    }
    Ok(steps)
}

/// One exclusive classification per failed runtime. Individual validation and diagnostic
/// predicates remain available independently for overlapping evidence.
pub(super) fn triage(reason: &Value) -> &'static str {
    let kind = reason["kind"].as_str().unwrap_or_default();
    if matches!(
        kind,
        "memory_error"
            | "timeout"
            | "limited"
            | "cancelled"
            | "text_export_limited"
            | "text_export_cancelled"
    ) {
        return "resource_or_interruption";
    }
    let diagnostic = |code: &str| {
        reason["diagnostics"]
            .as_array()
            .is_some_and(|ds| ds.iter().any(|d| d["code"] == code))
    };
    if matches!(
        kind,
        "worker_panic" | "worker_stack_overflow" | "missing_lifted"
    ) || reason["failed_validation"]
        .as_array()
        .is_some_and(|xs| !xs.is_empty())
        || diagnostic("validation")
    {
        "potential_engine_defect"
    } else if matches!(
        kind,
        "independent_source_check_unproved"
            | "target_upper_bound_unproved"
            | "missing_reachability_witness"
            | "rejected_witness"
            | "target_proof_incomplete"
    ) {
        "target_proof_unproved"
    } else if diagnostic("unknown_jump") {
        "unresolved_control_flow"
    } else if matches!(kind, "worker_exit" | "worker_protocol") {
        "unclassified_worker_failure"
    } else {
        "other_incomplete"
    }
}

#[derive(Deserialize, Serialize)]
struct Plan {
    schema: u32,
    config: Value,
    tiers: Vec<Tier>,
}

fn publish(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = File::create(&tmp)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    File::open(path.parent().expect("ladder output parent"))?.sync_all()
}

fn plan_identity(args: &BatchArgs) -> io::Result<Value> {
    let source = Worklist::open(args)?.identity(args)?;
    Ok(json!({
        "acceptance": super::ACCEPTANCE,
        "binary_sha256":store::file_sha256(Path::new("/proc/self/exe"))?,
        "source":source,"limit":args.limit,"fork":args.fork,"execution_domain":args.execution_domain.to_possible_value()
            .expect("domain is visible").get_name(),"timeout_seconds":args.timeout_seconds,
    }))
}

fn initialize(root: &Path, spec: &Path, plan: Plan) -> io::Result<File> {
    fs::create_dir_all(root)?;
    let spec = spec.canonicalize()?;
    for name in [
        "ladder.lock",
        "ladder.tmp",
        "ladder.json",
        "status.tmp",
        "status.json",
    ] {
        if root.join(name).canonicalize().is_ok_and(|p| p == spec) {
            return Err(invalid(
                "memory ladder spec collides with a reserved output path",
            ));
        }
    }
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("ladder.lock"))?;
    lock.try_lock()
        .map_err(|e| io::Error::other(format!("cannot lock memory ladder: {e}")))?;
    let path = root.join("ladder.json");
    match fs::read(&path) {
        Ok(bytes) => {
            let old: Plan = serde_json::from_slice(&bytes)?;
            if old.schema != plan.schema
                || old.config != plan.config
                || !plan.tiers.starts_with(&old.tiers)
            {
                return Err(invalid(
                    "existing memory ladder plan, executable or source differs",
                ));
            }
            if old.tiers.len() != plan.tiers.len() {
                publish(&path, &plan)?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            for entry in root.read_dir()? {
                let entry = entry?;
                let name = entry.file_name();
                if name != "ladder.lock"
                    && name != "ladder.tmp"
                    && entry.path().canonicalize()? != spec
                {
                    return Err(invalid(
                        "new memory ladder output requires a separate directory",
                    ));
                }
            }
            publish(&path, &plan)?;
        }
        Err(e) => return Err(e),
    }
    Ok(lock)
}

#[derive(Deserialize)]
struct StageCounts {
    source_rows: u64,
    unique_runtimes: u64,
    succeeded: u64,
    failed: u64,
    by_kind: BTreeMap<String, u64>,
    by_triage: BTreeMap<String, u64>,
}

fn sum(hist: &BTreeMap<String, u64>) -> Option<u64> {
    hist.values().try_fold(0u64, |sum, v| sum.checked_add(*v))
}

fn check_counts(summary: &Value, previous_failed: Option<u64>) -> io::Result<StageCounts> {
    let c: StageCounts = serde_json::from_value(summary.clone())?;
    if c.succeeded.checked_add(c.failed) != Some(c.unique_runtimes)
        || c.source_rows < c.unique_runtimes
        || previous_failed.is_some_and(|n| n != c.unique_runtimes || n != c.source_rows)
        || sum(&c.by_kind) != Some(c.failed)
        || sum(&c.by_triage) != Some(c.failed)
    {
        return Err(invalid(
            "memory ladder stage counts do not match the submitted failure set",
        ));
    }
    Ok(c)
}

pub(super) fn run(args: BatchArgs, spec: &Path) -> io::Result<String> {
    let steps = tiers(&fs::read(spec)?)?;
    let _lock = initialize(
        &args.output,
        spec,
        Plan {
            schema: 1,
            config: plan_identity(&args)?,
            tiers: steps.clone(),
        },
    )?;
    let status_path = args.output.join("status.json");
    let recorded = match fs::read(&status_path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)?["completed_stages"]
            .as_array()
            .ok_or_else(|| invalid("invalid memory ladder status"))?
            .len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let mut statuses = Vec::new();
    let mut previous: Option<(PathBuf, u64)> = None;
    let mut total = 0;
    for (i, step) in steps.iter().enumerate() {
        let mut stage = args.clone();
        stage.memory_ladder = None;
        stage.output = args
            .output
            .join(format!("tier-{:02}-{}mib", i + 1, step.memory_mib));
        stage.jobs = Some(step.jobs);
        stage.memory_mib = step.memory_mib;
        if let Some((dir, _)) = &previous {
            stage.database = None;
            stage.retry_from = Some(dir.clone());
            stage.from_rowid = None;
            stage.limit = None;
        }
        let output = stage.output.clone();
        eprintln!(
            "memory ladder stage {}/{}: {} MiB, {} workers",
            i + 1,
            steps.len(),
            step.memory_mib,
            step.jobs
        );
        let summary = run_once(stage)?;
        let counts = check_counts(&summary, previous.as_ref().map(|(_, n)| *n))?;
        if i == 0 {
            total = counts.unique_runtimes;
        }
        statuses.push(
            json!({"tier":i+1,"memory_mib":step.memory_mib,"jobs":step.jobs,
            "output":output,"summary":summary}),
        );
        previous = Some((output, counts.failed));
        let complete = counts.failed == 0 || i + 1 == steps.len();
        let status = json!({"schema":1,"acceptance":super::ACCEPTANCE,"state":if complete {"complete"}else{"running"},
            "input_unique_runtimes":total, "cumulative_succeeded":total-counts.failed,
            "remaining_failed":counts.failed,"completed_stages":statuses,
            "terminal_by_kind":counts.by_kind,"terminal_by_triage":counts.by_triage});
        // Earlier stages revisit their committed parts on restart. Preserve the last
        // published frontier while those stages are being checked.
        if complete || statuses.len() >= recorded {
            publish(&status_path, &status)?;
        }
        if complete {
            return Ok(status.to_string());
        }
    }
    unreachable!("a validated nonempty ladder always completes its final stage")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_policy_and_progression() {
        assert!(tiers(br#"[]"#).is_err());
        assert!(tiers(br#"[{"memory_mib":64,"jobs":0}]"#).is_err());
        assert!(tiers(br#"[{"memory_mib":64,"jobs":2,"timeout_seconds":1}]"#).is_err());
        assert!(tiers(br#"[{"memory_mib":128,"jobs":2},{"memory_mib":64,"jobs":2}]"#).is_err());
        assert!(tiers(br#"[{"memory_mib":64,"jobs":2},{"memory_mib":64,"jobs":4}]"#).is_err());
        assert_eq!(
            tiers(br#"[{"memory_mib":64,"jobs":2},{"memory_mib":256,"jobs":1}]"#)
                .unwrap()
                .len(),
            2
        );
        let counts = json!({"source_rows":6,"unique_runtimes":6,"succeeded":4,"failed":2,
            "by_kind":{"partial":2},"by_triage":{"unresolved_control_flow":2}});
        assert!(check_counts(&counts, Some(6)).is_ok());
        assert!(check_counts(&counts, Some(5)).is_err());
    }

    #[test]
    fn triage_classifies_each_failure_once() {
        assert_eq!(
            triage(&json!({"kind":"timeout"})),
            "resource_or_interruption"
        );
        assert_eq!(
            triage(&json!({"kind":"worker_exit"})),
            "unclassified_worker_failure"
        );
        assert_eq!(
            triage(&json!({"kind":"worker_panic"})),
            "potential_engine_defect"
        );
        assert_eq!(
            triage(&json!({"kind":"partial","diagnostics":[{"code":"unknown_jump"}]})),
            "unresolved_control_flow"
        );
        assert_eq!(
            triage(
                &json!({"kind":"partial","diagnostics":[{"code":"unknown_jump"}],
            "failed_validation":[{"check":"edge_terminator_consistency"}]})
            ),
            "potential_engine_defect"
        );
        assert_eq!(
            triage(&json!({"kind":"partial","diagnostics":[{"code":"stack_overflow"}]})),
            "other_incomplete"
        );
    }
}
