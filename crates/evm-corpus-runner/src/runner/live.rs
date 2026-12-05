//! Aggregate committed parts and point to reproducible failure evidence during a run.
use super::{
    ladder,
    store::{self, Failure},
    wire::{self, Metrics, Protocol, merge_metrics},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Clone, Serialize)]
struct Candidate {
    contracts: u64,
    code_hash: String,
    part: String,
}

impl Candidate {
    fn include(&mut self, hash: &str, part: &str, n: u64) -> io::Result<()> {
        self.contracts = self
            .contracts
            .checked_add(n)
            .ok_or_else(|| io::Error::other("candidate count overflow"))?;
        if (hash, part) < (&self.code_hash, &self.part) {
            self.code_hash = hash.to_owned();
            self.part = part.to_owned();
        }
        Ok(())
    }
}

#[derive(Clone, Default, Serialize)]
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
                        .include(&f.code_hash, &part, 1)
                        .expect("part failure count fits u64");
                }
            }
        }
        s
    }

    fn merge(&mut self, other: Self) -> io::Result<()> {
        for (a, b) in [
            (&mut self.by_kind, other.by_kind),
            (&mut self.by_triage, other.by_triage),
            (&mut self.by_validation, other.by_validation),
            (&mut self.by_diagnostic, other.by_diagnostic),
        ] {
            merge_metrics(a, &b)?;
        }
        for (k, c) in other.candidate_examples {
            match self.candidate_examples.entry(k) {
                std::collections::btree_map::Entry::Occupied(mut entry) => entry
                    .get_mut()
                    .include(&c.code_hash, &c.part, c.contracts)?,
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(c);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Serialize)]
struct MetricExample {
    code_hash: String,
    part: String,
}

#[derive(Clone, Default)]
struct Totals {
    completed: u64,
    failed: u64,
    reused: u64,
    counts: FailureCounts,
    metrics: Metrics,
    metric_examples: BTreeMap<String, MetricExample>,
}

impl Totals {
    fn report(&self, protocol: Protocol) -> Value {
        let mut out = json!(&self.counts);
        out["acceptance"] = protocol.acceptance().into();
        out["checkpointed"] = self.completed.into();
        out["succeeded"] = (self.completed - self.failed).into();
        out["failed"] = self.failed.into();
        out["previously_checkpointed"] = self.reused.into();
        if protocol == Protocol::V2 {
            out["metrics"] = json!(&self.metrics);
            out["metric_examples"] = json!(&self.metric_examples);
        }
        out
    }
}

pub(super) struct Progress {
    path: PathBuf,
    floor: u64,
    protocol: Protocol,
    totals: Mutex<Totals>,
}

impl Progress {
    pub(super) fn open(output: &Path, protocol: Protocol) -> io::Result<Self> {
        let path = output.join("progress.json");
        let floor = match fs::read(&path) {
            Ok(data) => wire::parse_json(&data)?["checkpointed"]
                .as_u64()
                .ok_or_else(|| io::Error::other("invalid live progress count"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        Ok(Self {
            path,
            floor,
            protocol,
            totals: Mutex::default(),
        })
    }

    pub(super) fn record(
        &self,
        index: u64,
        inputs: usize,
        counts: FailureCounts,
        metrics: Metrics,
        metric_examples: BTreeMap<String, String>,
        reused: bool,
    ) -> io::Result<()> {
        // Each part has already been published. Serialize aggregation and publication
        // together so out-of-order completions cannot overwrite a newer snapshot.
        let mut t = self.totals.lock().expect("progress lock");
        let before = t.completed;
        let failed = counts
            .by_kind
            .values()
            .try_fold(0u64, |total, count| total.checked_add(*count))
            .ok_or_else(|| io::Error::other("part failure count overflow"))?;
        if failed > inputs as u64 {
            return Err(io::Error::other("live progress failures exceed inputs"));
        }
        let mut next = t.clone();
        next.completed = next
            .completed
            .checked_add(inputs as u64)
            .ok_or_else(|| io::Error::other("live input count overflow"))?;
        next.failed = next
            .failed
            .checked_add(failed)
            .ok_or_else(|| io::Error::other("live failure count overflow"))?;
        if reused {
            next.reused = next
                .reused
                .checked_add(inputs as u64)
                .ok_or_else(|| io::Error::other("live reuse count overflow"))?;
        }
        next.counts.merge(counts)?;
        merge_metrics(&mut next.metrics, &metrics)?;
        let part = format!("parts/{index:08}.json");
        for (key, hash) in metric_examples {
            next.metric_examples
                .entry(key)
                .and_modify(|example| {
                    if (&hash, &part) < (&example.code_hash, &example.part) {
                        example.code_hash = hash.clone();
                        example.part = part.clone();
                    }
                })
                .or_insert_with(|| MetricExample {
                    code_hash: hash,
                    part: part.clone(),
                });
        }
        *t = next;
        if before / 4096 < t.completed / 4096 {
            eprintln!(
                "{} runtimes checkpointed, {} failures",
                t.completed, t.failed
            );
        }
        if t.completed >= self.floor && (before == 0 || before / 1024 < t.completed / 1024) {
            store::publish(&self.path, &t.report(self.protocol))?;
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
            return wire::parse_json(&fs::read(self.path)?);
        }
        let report = t.report(self.protocol);
        store::publish(&self.path, &report)?;
        Ok(report)
    }

    pub(super) fn finish(self, expected: u64) -> io::Result<(Value, u64)> {
        let t = self.totals.into_inner().expect("progress lock");
        if t.completed != expected || t.completed < self.floor {
            return Err(io::Error::other("incomplete batch checkpoint accounting"));
        }
        let report = t.report(self.protocol);
        store::publish(&self.path, &report)?;
        Ok((report, t.reused))
    }
}

#[cfg(test)]
mod tests;
