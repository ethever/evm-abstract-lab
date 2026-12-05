//! Aggregate committed parts and point to reproducible failure evidence during a run.
use super::{
    ladder,
    store::{self, Failure},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Serialize)]
struct Candidate {
    contracts: u64,
    code_hash: String,
    part: String,
}

impl Candidate {
    fn include(&mut self, hash: &str, part: &str, n: u64) {
        self.contracts += n;
        if (hash, part) < (&self.code_hash, &self.part) {
            self.code_hash = hash.to_owned();
            self.part = part.to_owned();
        }
    }
}

#[derive(Default, Serialize)]
pub(super) struct FailureCounts {
    by_kind: BTreeMap<String, u64>,
    by_triage: BTreeMap<String, u64>,
    by_validation: BTreeMap<String, u64>,
    by_diagnostic: BTreeMap<String, u64>,
    candidate_examples: BTreeMap<String, Candidate>,
}

impl FailureCounts {
    pub(super) fn from_failures(index: u64, failures: &[Failure]) -> Self {
        let mut s = Self::default();
        for f in failures {
            let triage = ladder::triage(&f.reason);
            let kind = f.reason["kind"].as_str().expect("validated failure kind");
            *s.by_kind.entry(kind.to_owned()).or_default() += 1;
            *s.by_triage.entry(triage.to_owned()).or_default() += 1;
            let mut suspects = BTreeSet::new();
            for (field, key, map) in [
                ("failed_validation", "check", &mut s.by_validation),
                ("diagnostics", "code", &mut s.by_diagnostic),
            ] {
                if let Some(records) = f.reason[field].as_array() {
                    let names: BTreeSet<_> =
                        records.iter().filter_map(|r| r[key].as_str()).collect();
                    for name in names {
                        *map.entry(name.to_owned()).or_default() += 1;
                        if field == "failed_validation" && triage == "potential_engine_defect" {
                            suspects.insert(format!("validation/{name}"));
                        }
                    }
                }
            }
            if triage == "potential_engine_defect" {
                if matches!(
                    kind,
                    "worker_panic" | "worker_stack_overflow" | "missing_lifted"
                ) {
                    suspects.insert(format!("kind/{kind}"));
                }
                if suspects.is_empty() {
                    suspects.insert("diagnostic/validation".into());
                }
                let part = format!("parts/{index:08}.json");
                for key in suspects {
                    s.candidate_examples
                        .entry(key)
                        .or_insert_with(|| Candidate {
                            contracts: 0,
                            code_hash: f.code_hash.clone(),
                            part: part.clone(),
                        })
                        .include(&f.code_hash, &part, 1);
                }
            }
        }
        s
    }

    fn merge(&mut self, other: Self) {
        for (a, b) in [
            (&mut self.by_kind, other.by_kind),
            (&mut self.by_triage, other.by_triage),
            (&mut self.by_validation, other.by_validation),
            (&mut self.by_diagnostic, other.by_diagnostic),
        ] {
            for (k, n) in b {
                *a.entry(k).or_default() += n;
            }
        }
        for (k, c) in other.candidate_examples {
            self.candidate_examples
                .entry(k)
                .and_modify(|old| old.include(&c.code_hash, &c.part, c.contracts))
                .or_insert(c);
        }
    }
}

#[derive(Default)]
struct Totals {
    completed: u64,
    failed: u64,
    reused: u64,
    counts: FailureCounts,
}

impl Totals {
    fn report(&self) -> Value {
        let mut out = json!(&self.counts);
        out["acceptance"] = super::ACCEPTANCE.into();
        out["checkpointed"] = self.completed.into();
        out["succeeded"] = (self.completed - self.failed).into();
        out["failed"] = self.failed.into();
        out["previously_checkpointed"] = self.reused.into();
        out
    }
}

pub(super) struct Progress {
    path: PathBuf,
    floor: u64,
    totals: Mutex<Totals>,
}

impl Progress {
    pub(super) fn open(output: &Path) -> io::Result<Self> {
        let path = output.join("progress.json");
        let floor = match fs::read(&path) {
            Ok(data) => serde_json::from_slice::<Value>(&data)?["checkpointed"]
                .as_u64()
                .ok_or_else(|| io::Error::other("invalid live progress count"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        Ok(Self {
            path,
            floor,
            totals: Mutex::default(),
        })
    }

    pub(super) fn record(
        &self,
        inputs: usize,
        failed: usize,
        counts: FailureCounts,
        reused: bool,
    ) -> io::Result<()> {
        // Each part has already been published. Serialize aggregation and publication
        // together so out-of-order completions cannot overwrite a newer snapshot.
        let mut t = self.totals.lock().expect("progress lock");
        let before = t.completed;
        t.completed += inputs as u64;
        t.failed += failed as u64;
        if reused {
            t.reused += inputs as u64;
        }
        t.counts.merge(counts);
        if before / 4096 < t.completed / 4096 {
            eprintln!(
                "{} runtimes checkpointed, {} failures",
                t.completed, t.failed
            );
        }
        if t.completed >= self.floor && (before == 0 || before / 1024 < t.completed / 1024) {
            store::publish(&self.path, &t.report())?;
        }
        Ok(())
    }

    pub(super) fn snapshot(&self) -> (u64, u64, u64) {
        let t = self.totals.lock().expect("progress lock");
        (t.completed, t.completed - t.failed, t.failed)
    }

    pub(super) fn stopped(self) -> io::Result<Value> {
        let t = self.totals.into_inner().expect("progress lock");
        // Quitting during the scan of earlier parts must not move the last
        // published progress counter backwards.
        if t.completed < self.floor {
            return Ok(serde_json::from_slice(&fs::read(self.path)?)?);
        }
        let report = t.report();
        store::publish(&self.path, &report)?;
        Ok(report)
    }

    pub(super) fn finish(self, expected: u64) -> io::Result<(Value, u64)> {
        let t = self.totals.into_inner().expect("progress lock");
        if t.completed != expected || t.completed < self.floor {
            return Err(io::Error::other("incomplete batch checkpoint accounting"));
        }
        let report = t.report();
        store::publish(&self.path, &report)?;
        Ok((report, t.reused))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples_are_deterministic_and_count_each_contract_once_per_predicate() {
        let f = |hash: &str| Failure {
            code_hash: hash.into(),
            bytecode: "0x00".into(),
            reason: json!({"kind":"partial","failed_validation":[{"check":"edge"},{"check":"edge"}]}),
        };
        let mut high = FailureCounts::from_failures(9, &[f("0xbb")]);
        let low = FailureCounts::from_failures(7, &[f("0xaa")]);
        high.merge(low);
        let c = &high.candidate_examples["validation/edge"];
        assert_eq!(
            (&*c.code_hash, &*c.part, c.contracts),
            ("0xaa", "parts/00000007.json", 2)
        );
        assert_eq!(high.by_validation["edge"], 2);
        assert_eq!(high.by_triage["potential_engine_defect"], 2);
        let exhausted = Failure {
            code_hash: "0x00".into(),
            bytecode: "0x00".into(),
            reason: json!({"kind":"memory_error"}),
        };
        assert!(
            FailureCounts::from_failures(0, &[exhausted])
                .candidate_examples
                .is_empty()
        );
    }
}
