//! Only failed inputs have individual records. Each completed part is an atomic checkpoint.
use alloy_primitives::hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use super::Runtime;

#[derive(Serialize, Deserialize)]
pub(super) struct Failure {
    pub code_hash: String,
    pub bytecode: String,
    pub reason: Value,
}

#[derive(Serialize, Deserialize)]
struct Part {
    input_digest: String,
    inputs: usize,
    succeeded: usize,
    failures: Vec<Failure>,
}

pub(super) struct Store {
    directory: PathBuf,
    parts: PathBuf,
    _lock: File,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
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
    ) -> io::Result<Option<Vec<Failure>>> {
        let path = self.path(index);
        let part: Part = match read_json(&path) {
            Ok(part) => part,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if part.input_digest != digest
            || part.inputs != rows.len()
            || part.succeeded.checked_add(part.failures.len()) != Some(rows.len())
        {
            return Err(io::Error::other(format!(
                "input or counts differ for checkpoint {index}"
            )));
        }
        // Verify retained failure data against the source, including duplicate records.
        let mut hashes = std::collections::HashSet::new();
        for failure in &part.failures {
            let key: [u8; 32] =
                hex::decode_to_array(&failure.code_hash).map_err(io::Error::other)?;
            let bytes = hex::decode(&failure.bytecode).map_err(io::Error::other)?;
            if !hashes.insert(key)
                || failure.reason["kind"].as_str().is_none()
                || !rows.iter().any(|row| row.hash == key && row.code == bytes)
            {
                return Err(io::Error::other(format!(
                    "invalid failure record in checkpoint {index}"
                )));
            }
        }
        Ok(Some(part.failures))
    }

    pub fn commit(
        &self,
        index: u64,
        digest: &str,
        inputs: usize,
        mut failures: Vec<Failure>,
    ) -> io::Result<()> {
        failures.sort_unstable_by(|a, b| a.code_hash.cmp(&b.code_hash));
        publish(
            &self.path(index),
            &Part {
                input_digest: digest.to_owned(),
                inputs,
                succeeded: inputs - failures.len(),
                failures,
            },
        )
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
