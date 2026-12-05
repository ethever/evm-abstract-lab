//! Failed runtimes from a completed lower-budget run, in checkpoint order.
use super::{
    store,
    wire::{self, Protocol},
};
use alloy_primitives::{B256, hex, keccak256, map::B256Set};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Deserialize)]
struct Summary {
    source_rows: u64,
    unique_runtimes: u64,
    succeeded: u64,
    failed: u64,
    previously_checkpointed: u64,
    newly_processed: u64,
}

#[derive(Deserialize)]
struct Part<'a> {
    input_digest: &'a str,
    inputs: u64,
    succeeded: u64,
    #[serde(borrow)]
    failures: Vec<Record<'a>>,
}

#[derive(Deserialize)]
struct Record<'a> {
    code_hash: &'a str,
    bytecode: &'a str,
    reason: Reason<'a>,
}

#[derive(Deserialize)]
struct Reason<'a> {
    kind: &'a str,
}

pub(super) struct Source {
    directory: PathBuf,
    _lock: File,
    summary: Summary,
    part_rows: u64,
    digests: Vec<String>,
    identity: Value,
    protocol: Protocol,
}

impl Source {
    pub(super) fn open(directory: &Path) -> io::Result<Self> {
        let directory = directory.canonicalize()?;
        // The producer holds this lock exclusively until all work has finished.
        let lock = File::open(directory.join("run.lock"))?;
        lock.try_lock_shared().map_err(|e| {
            io::Error::other(format!("cannot lock previous batch for reading: {e}"))
        })?;
        let run = fs::read(directory.join("run.json"))?;
        let config = wire::parse_json(&run)?;
        let protocol = match config["schema"].as_u64() {
            Some(1) => Protocol::V1,
            Some(2) if config["protocol"] == 2 => Protocol::V2,
            _ => return Err(invalid("unsupported previous batch schema")),
        };
        let part_rows = config["part_rows"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("missing previous batch part size"))?;
        let summary_file = fs::read(directory.join("summary.json")).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("a completed previous batch requires summary.json: {e}"),
            )
        })?;
        let summary: Summary = serde_json::from_value(wire::parse_json(&summary_file)?)?;
        if summary.succeeded.checked_add(summary.failed) != Some(summary.unique_runtimes)
            || summary
                .newly_processed
                .checked_add(summary.previously_checkpointed)
                != Some(summary.unique_runtimes)
            || summary.source_rows < summary.unique_runtimes
        {
            return Err(invalid("inconsistent previous batch summary"));
        }
        let parts = directory.join("parts");
        let mut count = 0usize;
        for entry in parts.read_dir()? {
            if entry?.path().extension().is_some_and(|ext| ext == "json") {
                count += 1;
            }
        }
        if (count as u64) > summary.unique_runtimes
            || (count as u64) < summary.unique_runtimes.div_ceil(part_rows)
        {
            return Err(invalid(
                "previous batch has an incomplete set of checkpoint parts",
            ));
        }
        let mut digest = Sha256::new();
        let mut digests = Vec::with_capacity(count);
        for index in 0..count {
            let path = parts.join(format!("{index:08}.json"));
            let part_digest = store::file_sha256(&path)
                .map_err(|e| io::Error::new(e.kind(), format!("previous part {index}: {e}")))?;
            digest.update(part_digest.as_bytes());
            digests.push(part_digest);
        }
        // Timings and counts of reused rows can change after verifying a completed
        // run. The actual failed dataset is bound to ordered checkpoint contents.
        let identity = json!({
            "kind": "previous_failures", "directory": directory,
            "previous_run_sha256": hex::encode(Sha256::digest(&run)),
            "parts_sha256": hex::encode(digest.finalize()), "parts": count,
            "prior_source_rows": summary.source_rows, "prior_unique_runtimes": summary.unique_runtimes,
            "prior_succeeded": summary.succeeded, "prior_failed": summary.failed,
        });
        Ok(Self {
            directory,
            _lock: lock,
            summary,
            part_rows,
            digests,
            identity,
            protocol,
        })
    }

    pub(super) fn identity(&self) -> Value {
        self.identity.clone()
    }

    pub(super) fn scan(
        &self,
        mut visit: impl FnMut([u8; 32], Vec<u8>, &str) -> Result<(), String>,
    ) -> Result<u64, String> {
        let mut inputs = 0u64;
        let mut failed = 0u64;
        let mut seen = B256Set::default();
        for (index, expected) in self.digests.iter().enumerate() {
            let path = self
                .directory
                .join("parts")
                .join(format!("{index:08}.json"));
            let data = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if hex::encode(Sha256::digest(&data)) != *expected {
                return Err(format!(
                    "previous checkpoint changed while reading: {}",
                    path.display()
                ));
            }
            store::validate_retry_part(&data, self.protocol)
                .map_err(|e| format!("invalid previous part {index}: {e}"))?;
            let part: Part<'_> = serde_json::from_slice(&data)
                .map_err(|e| format!("invalid previous part {index}: {e}"))?;
            let count = part.failures.len() as u64;
            if part.inputs == 0
                || part.inputs > self.part_rows
                || part.succeeded.checked_add(count) != Some(part.inputs)
                || part.input_digest.len() != 64
                || hex::decode_to_array::<_, 32>(part.input_digest).is_err()
            {
                return Err(format!(
                    "invalid counts or input digest in previous part {index}"
                ));
            }
            inputs = inputs
                .checked_add(part.inputs)
                .ok_or("previous input count overflow")?;
            failed = failed
                .checked_add(count)
                .ok_or("previous failure count overflow")?;
            if inputs > self.summary.unique_runtimes || failed > self.summary.failed {
                return Err(format!(
                    "previous part {index} exceeds the completed summary counts"
                ));
            }
            for record in part.failures {
                let hash = hex::decode_to_array(record.code_hash)
                    .map_err(|e| format!("invalid previous failure hash in part {index}: {e}"))?;
                let bytes = hex::decode(record.bytecode).map_err(|e| {
                    format!("invalid previous failure bytecode in part {index}: {e}")
                })?;
                if bytes.is_empty() || record.reason.kind.is_empty() {
                    return Err(format!("empty previous failure evidence in part {index}"));
                }
                if keccak256(&bytes).0 != hash {
                    return Err(format!(
                        "wrong Keccak for previous failure {} in part {index}",
                        record.code_hash
                    ));
                }
                if !seen.insert(B256::from(hash)) {
                    return Err(format!(
                        "duplicate previous failure {} in part {index}",
                        record.code_hash
                    ));
                }
                visit(hash, bytes, record.reason.kind)?;
            }
        }
        if inputs != self.summary.unique_runtimes || failed != self.summary.failed {
            return Err(
                "previous checkpoint contents disagree with the completed summary".to_owned(),
            );
        }
        Ok(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static ID: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "evm-batch-retry-{}-{}",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            fs::create_dir(path.join("parts")).unwrap();
            File::create(path.join("run.lock")).unwrap();
            fs::write(path.join("run.json"), br#"{"schema":1,"part_rows":256}"#).unwrap();
            Self(path)
        }

        fn summary(&self, inputs: u64, failed: u64) {
            let counts = json!({"source_rows":inputs, "unique_runtimes":inputs,
                "succeeded":inputs-failed, "failed":failed,"previously_checkpointed":0,"newly_processed":inputs});
            fs::write(self.0.join("summary.json"), counts.to_string()).unwrap();
        }

        fn part(&self, index: usize, inputs: usize, failures: &[Value]) {
            fs::write(
                self.0.join("parts").join(format!("{index:08}.json")),
                json!({"input_digest":hex::encode(Sha256::digest([index as u8])),"inputs":inputs,
                       "succeeded":inputs-failures.len(),"failures":failures})
                .to_string(),
            )
            .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn failure(code: &[u8], kind: &str) -> Value {
        json!({"code_hash":hex::encode_prefixed(keccak256(code)), "bytecode":hex::encode_prefixed(code),
            "reason":{"kind":kind,"details":{"pc":12}}})
    }

    #[test]
    fn reads_only_failures_with_reasons_and_stable_identity() {
        let f = Fixture::new();
        f.part(0, 2, &[failure(&[0x5b], "memory_error")]);
        f.part(1, 1, &[failure(&[0], "partial")]);
        f.summary(3, 2);
        let src = Source::open(&f.0).unwrap();
        let id = src.identity();
        let mut selected = vec![];
        let n = src
            .scan(|hash, bytes, kind| {
                if kind == "memory_error" {
                    selected.push((hash, bytes));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(selected, [(keccak256([0x5b]).0, vec![0x5b])]);
        drop(src);
        let path = f.0.join("summary.json");
        let mut summary: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        summary["newly_processed"] = 0.into();
        summary["previously_checkpointed"] = 3.into();
        fs::write(path, summary.to_string()).unwrap();
        assert_eq!(Source::open(&f.0).unwrap().identity(), id);
    }

    #[test]
    fn requires_a_finished_source_and_preserves_its_read_lock() {
        let f = Fixture::new();
        assert!(Source::open(&f.0).is_err());
        f.summary(0, 0);
        let source = Source::open(&f.0).unwrap();
        assert_eq!(source.scan(|_, _, _| panic!("no failures")).unwrap(), 0);
        let producer = File::options()
            .write(true)
            .open(f.0.join("run.lock"))
            .unwrap();
        assert!(producer.try_lock().is_err());
        drop(source);
        producer.try_lock().unwrap();
        assert!(Source::open(&f.0).is_err());
        drop(producer);
        f.summary(1, 1);
        f.part(1, 1, &[failure(&[0x02], "timeout")]);
        assert!(Source::open(&f.0).is_err()); // missing ordinal zero
    }

    #[test]
    fn rejects_mismatched_counts_changed_parts_and_invalid_failure_evidence() {
        let f = Fixture::new();
        f.summary(2, 2);
        let item = failure(&[0], "partial");
        f.part(0, 2, std::slice::from_ref(&item));
        let src = Source::open(&f.0).unwrap();
        assert!(src.scan(|_, _, _| Ok(())).unwrap_err().contains("summary"));
        f.part(0, 2, &[item.clone(), item.clone()]);
        assert!(src.scan(|_, _, _| Ok(())).unwrap_err().contains("changed"));
        drop(src);
        assert!(
            Source::open(&f.0)
                .unwrap()
                .scan(|_, _, _| Ok(()))
                .unwrap_err()
                .contains("duplicate")
        );
        let mut other = failure(&[0x01], "timeout");
        other["bytecode"] = "0x02".into();
        f.part(0, 2, &[item, other]);
        assert!(
            Source::open(&f.0)
                .unwrap()
                .scan(|_, _, _| Ok(()))
                .unwrap_err()
                .contains("Keccak")
        );
    }
}
