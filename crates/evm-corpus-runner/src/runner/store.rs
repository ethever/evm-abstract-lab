//! Only failures retain full runtime records. Aggregate metrics and their example
//! hashes survive each atomic part, so resumed accounting never needs success IR.
use alloy_primitives::{hex, keccak256};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use super::{
    Runtime,
    wire::{self, Metrics, Protocol},
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Failure {
    pub code_hash: String,
    pub bytecode: String,
    pub reason: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    input_digest: String,
    inputs: usize,
    succeeded: usize,
    failures: Vec<Failure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metrics: Option<Metrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metric_examples: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result_digest: Option<String>,
}

impl Part {
    fn result_digest(&self) -> io::Result<String> {
        let bytes = serde_json::to_vec(&(
            &self.input_digest,
            self.inputs,
            self.succeeded,
            &self.failures,
            &self.metrics,
            &self.metric_examples,
        ))?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    fn validate(&self, protocol: Protocol) -> io::Result<()> {
        if self.inputs == 0
            || self.succeeded.checked_add(self.failures.len()) != Some(self.inputs)
            || hex::decode_to_array::<_, 32>(&self.input_digest).is_err()
        {
            return Err(io::Error::other(
                "invalid checkpoint counts or input digest",
            ));
        }
        let mut failed = HashSet::new();
        for failure in &self.failures {
            wire::validate_reason(&failure.reason)?;
            let hash =
                hex::decode_to_array::<_, 32>(&failure.code_hash).map_err(io::Error::other)?;
            let code = hex::decode(&failure.bytecode).map_err(io::Error::other)?;
            if !failed.insert(hash) {
                return Err(io::Error::other("duplicate checkpoint failure"));
            }
            if keccak256(code).0 != hash {
                return Err(io::Error::other("wrong Keccak for checkpoint failure"));
            }
        }
        match protocol {
            Protocol::V1
                if self.metrics.is_some()
                    || self.metric_examples.is_some()
                    || self.result_digest.is_some() =>
            {
                return Err(io::Error::other("legacy checkpoint contains v2 accounting"));
            }
            Protocol::V1 => {}
            Protocol::V2 => {
                let metrics = self
                    .metrics
                    .as_ref()
                    .ok_or_else(|| io::Error::other("checkpoint is missing metrics"))?;
                let examples = self
                    .metric_examples
                    .as_ref()
                    .ok_or_else(|| io::Error::other("checkpoint is missing metric examples"))?;
                let digest = self.result_digest()?;
                if self.result_digest.as_deref() != Some(digest.as_str()) {
                    return Err(io::Error::other(
                        "checkpoint result metadata digest differs",
                    ));
                }
                validate_examples(metrics, examples, self.succeeded)?;
                for hash in examples.values() {
                    let key = hex::decode_to_array::<_, 32>(hash).map_err(io::Error::other)?;
                    if hex::encode_prefixed(key) != *hash || failed.contains(&key) {
                        return Err(io::Error::other("invalid checkpoint metric example hash"));
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct CompletedPart {
    pub failures: Vec<Failure>,
    pub metrics: Metrics,
    pub metric_examples: BTreeMap<String, String>,
}

pub(super) struct Store {
    directory: PathBuf,
    parts: PathBuf,
    protocol: Protocol,
    _lock: File,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    decode_json(&fs::read(path)?)
}

fn decode_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    let value = wire::parse_json(bytes)?;
    serde_json::from_value(value).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Retry readers have no original successful runtime rows. Validate everything
/// covered by the part itself before their borrowed failure-only projection.
pub(super) fn validate_retry_part(bytes: &[u8], protocol: Protocol) -> io::Result<()> {
    decode_json::<Part>(bytes)?.validate(protocol)
}

pub(super) fn publish(path: &Path, data: &impl Serialize) -> io::Result<()> {
    // This single-writer output is locked for the run. Concurrent workers commit distinct parts.
    let tmp = path.with_extension("tmp");
    let mut out = BufWriter::new(File::create(&tmp)?);
    serde_json::to_writer(&mut out, data)?;
    out.write_all(b"\n")?;
    out.flush()?;
    out.get_ref().sync_data()?;
    fs::rename(tmp, path)?;
    File::open(path.parent().expect("output has a parent"))?.sync_all()
}

pub(super) fn file_sha256(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    loop {
        let size = file.read(&mut buf)?;
        if size == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(&buf[..size]);
    }
}

impl Store {
    pub fn open(directory: PathBuf, identity: &Value) -> io::Result<Self> {
        let protocol = match identity["schema"].as_u64() {
            Some(1) => Protocol::V1,
            Some(2) if identity["protocol"] == 2 => Protocol::V2,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unsupported batch checkpoint schema",
                ));
            }
        };
        fs::create_dir_all(&directory)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join("run.lock"))?;
        lock.try_lock()
            .map_err(|e| io::Error::other(format!("cannot lock batch output: {e}")))?;
        let path = directory.join("run.json");
        let parts = directory.join("parts");
        if path.try_exists()? {
            if read_json::<Value>(&path)? != *identity {
                return Err(io::Error::other(
                    "output belongs to a different executable, dataset or configuration",
                ));
            }
        } else {
            for entry in directory.read_dir()? {
                let name = entry?.file_name();
                if name != "run.lock" && name != "run.tmp" {
                    return Err(io::Error::other(
                        "new batch output must be an empty directory",
                    ));
                }
            }
            publish(&path, identity)?;
        }
        fs::create_dir_all(&parts)?;
        Ok(Self {
            directory,
            parts,
            protocol,
            _lock: lock,
        })
    }

    fn path(&self, index: u64) -> PathBuf {
        self.parts.join(format!("{index:08}.json"))
    }

    pub fn part_digest(rows: &[Runtime]) -> String {
        let mut hash = Sha256::new();
        for row in rows {
            hash.update(row.hash);
        }
        hex::encode(hash.finalize())
    }

    pub fn completed(
        &self,
        index: u64,
        digest: &str,
        rows: &[Runtime],
    ) -> io::Result<Option<CompletedPart>> {
        let path = self.path(index);
        let part: Part = match read_json(&path) {
            Ok(part) => part,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        part.validate(self.protocol)?;
        if part.input_digest != digest || part.inputs != rows.len() {
            return Err(io::Error::other(format!(
                "input or counts differ for checkpoint {index}"
            )));
        }
        // Verify retained failure data against the source, including duplicate records.
        for failure in &part.failures {
            let key: [u8; 32] =
                hex::decode_to_array(&failure.code_hash).map_err(io::Error::other)?;
            let bytes = hex::decode(&failure.bytecode).map_err(io::Error::other)?;
            if !rows.iter().any(|row| row.hash == key && row.code == bytes) {
                return Err(io::Error::other(format!(
                    "invalid failure record in checkpoint {index}"
                )));
            }
        }
        if let Some(examples) = &part.metric_examples {
            for hash in examples.values() {
                let key = hex::decode_to_array::<_, 32>(hash).map_err(io::Error::other)?;
                if !rows.iter().any(|row| row.hash == key) {
                    return Err(io::Error::other(format!(
                        "invalid metric example in checkpoint {index}"
                    )));
                }
            }
        }
        Ok(Some(CompletedPart {
            failures: part.failures,
            metrics: part.metrics.unwrap_or_default(),
            metric_examples: part.metric_examples.unwrap_or_default(),
        }))
    }

    pub fn commit(
        &self,
        index: u64,
        digest: &str,
        inputs: usize,
        mut failures: Vec<Failure>,
        metrics: Metrics,
        metric_examples: BTreeMap<String, String>,
    ) -> io::Result<()> {
        let succeeded = inputs
            .checked_sub(failures.len())
            .ok_or_else(|| io::Error::other("too many checkpoint failures"))?;
        failures.sort_unstable_by(|a, b| a.code_hash.cmp(&b.code_hash));
        if self.protocol == Protocol::V1 && (!metrics.is_empty() || !metric_examples.is_empty()) {
            return Err(io::Error::other("legacy worker cannot persist v2 metrics"));
        }
        let mut part = Part {
            input_digest: digest.to_owned(),
            inputs,
            succeeded,
            failures,
            metrics: (self.protocol == Protocol::V2).then_some(metrics),
            metric_examples: (self.protocol == Protocol::V2).then_some(metric_examples),
            result_digest: None,
        };
        if self.protocol == Protocol::V2 {
            part.result_digest = Some(part.result_digest()?);
        }
        part.validate(self.protocol)?;
        publish(&self.path(index), &part)
    }

    pub fn finish(&self, expected_parts: u64, summary: &Value) -> io::Result<()> {
        let mut parts = 0;
        for entry in self.parts.read_dir()? {
            if entry?.path().extension().is_some_and(|e| e == "json") {
                parts += 1;
            }
        }
        if parts != expected_parts {
            return Err(io::Error::other(
                "unexpected checkpoint parts for this input",
            ));
        }
        publish(&self.directory.join("summary.json"), summary)
    }
}

fn validate_examples(
    metrics: &Metrics,
    examples: &BTreeMap<String, String>,
    succeeded: usize,
) -> io::Result<()> {
    if (succeeded == 0 && !metrics.is_empty())
        || metrics
            .iter()
            .any(|(key, value)| (*value > 0) != examples.contains_key(key))
        || examples.keys().any(|key| !metrics.contains_key(key))
    {
        return Err(io::Error::other(
            "metric examples do not cover the positive completed metrics",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
