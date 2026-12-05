//! Acquisition and identity of the first pass and of subsequent failure-only passes.
use super::{BatchArgs, input, ladder, retry};
use alloy_primitives::{hex, keccak256};
use serde_json::{Value, json};
use std::{io, os::unix::fs::MetadataExt, path::PathBuf};

pub(super) enum Worklist {
    Database(PathBuf),
    Failures(retry::Source),
}

impl Worklist {
    pub(super) fn open(args: &BatchArgs) -> io::Result<Self> {
        match (&args.database, &args.retry_from) {
            (Some(path), None) => Ok(Self::Database(path.canonicalize()?)),
            (None, Some(path)) => Ok(Self::Failures(retry::Source::open(path)?)),
            _ => Err(io::Error::other(
                "requires one of --database or --retry-from",
            )),
        }
    }

    pub(super) fn identity(&self, args: &BatchArgs) -> io::Result<Value> {
        Ok(match self {
            Self::Database(path) => {
                let meta = path.metadata()?;
                json!({"database":path,"device":meta.dev(),"inode":meta.ino(),"size":meta.len(),
                    "mtime":[meta.mtime(),meta.mtime_nsec()],"table":args.table,"from_rowid":args.from_rowid})
            }
            Self::Failures(source) => source.identity(),
        })
    }

    pub(super) fn scan(
        &self,
        args: &BatchArgs,
        resources_only: bool,
        mut visit: impl FnMut([u8; 32], Vec<u8>) -> Result<(), String>,
    ) -> Result<u64, String> {
        match self {
            Self::Database(path) => input::scan(
                &args.duckdb,
                path,
                &args.table,
                args.limit.map(|n| n.get()),
                args.from_rowid,
                |h, code| {
                    if keccak256(&code).0 != h {
                        return Err(format!(
                            "runtime does not match stored Keccak {}",
                            hex::encode_prefixed(h)
                        ));
                    }
                    visit(h, code)
                },
            ),
            Self::Failures(source) => {
                let mut selected = 0;
                source.scan(|hash, code, kind| {
                    if !resources_only || ladder::resource_failure(kind) {
                        visit(hash, code)?;
                        selected += 1;
                    }
                    Ok(())
                })?;
                Ok(selected)
            }
        }
    }
}
