//! Exercise the real binary DuckDB scan, persistent worker, failure publication and resume.
#![cfg(target_os = "linux")]

use alloy_primitives::{hex, keccak256};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn scan(db: &Path, out: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_evm-abstract"))
        .arg("decompile-batch")
        .arg("--database")
        .arg(db)
        .arg("--output")
        .arg(out)
        .args(["--table", "runtimes", "--jobs", "2"])
        .args(extra)
        .output()
        .unwrap()
}

fn summary(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn records_only_failed_code_and_resumes_committed_parts() {
    let dir = std::env::temp_dir().join(format!("evm-decompile-batch-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let db = dir.join("input.duckdb");
    let out = dir.join("out");
    let duckdb = option_env!("EVM_BATCH_DUCKDB").unwrap_or("duckdb");
    let stop = keccak256([0]);
    let code = [0x5f, 0x35, 0x56, 0x5b, 0];
    let unresolved = keccak256(code);
    let sql = format!(
        "CREATE TABLE runtimes AS SELECT unhex(h) AS code_hash, unhex(b) AS bytecode
         FROM (VALUES ('{stop:x}','00'),('{unresolved:x}','{}'),('{stop:x}','00')) t(h,b)",
        hex::encode(code)
    );
    let fixture = Command::new(duckdb)
        .args(["-init", "/dev/null", "-batch", "-bail"])
        .arg(&db)
        .args(["-c", &sql])
        .output()
        .unwrap();
    assert!(
        fixture.status.success(),
        "{}",
        String::from_utf8_lossy(&fixture.stderr)
    );
    let first = summary(scan(&db, &out, &[]));
    assert_eq!(first["source_rows"], 3);
    assert_eq!(first["succeeded"], 1);
    assert_eq!(first["failed"], 1);

    let checkpoint = out.join("parts/00000000.json");
    let part: Value = serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
    let failures = part["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["code_hash"], hex::encode_prefixed(unresolved));
    assert_eq!(failures[0]["bytecode"], hex::encode_prefixed(code));
    assert_eq!(failures[0]["reason"]["kind"], "partial");
    let second = summary(scan(&db, &out, &[]));
    assert_eq!(second["previously_checkpointed"], 2);
    assert_eq!(second["newly_processed"], 0);
    assert!(
        !scan(&db, &out, &["--timeout-seconds", "42"])
            .status
            .success()
    );

    let mut wrong = part;
    wrong["failures"][0]["bytecode"] = Value::from("0x00");
    fs::write(&checkpoint, serde_json::to_vec(&wrong).unwrap()).unwrap();
    assert!(!scan(&db, &out, &[]).status.success());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn memory_ladder_processes_only_unresolved_hashes_after_a_verified_prefix() {
    let dir = std::env::temp_dir().join(format!("evm-memory-ladder-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let db = dir.join("input.duckdb");
    let out = dir.join("study");
    let spec = dir.join("tiers.json");
    let codes: &[&[u8]] = &[&[0], &[0x5f, 0x50, 0], &[0x5f, 0x35, 0x56, 0x5b, 0]];
    let rows = codes
        .iter()
        .map(|b| format!("(unhex('{:x}'),unhex('{}'))", keccak256(b), hex::encode(b)))
        .collect::<Vec<_>>()
        .join(",");
    let fixture = Command::new(option_env!("EVM_BATCH_DUCKDB").unwrap_or("duckdb"))
        .args(["-init", "/dev/null", "-batch", "-bail"])
        .arg(&db)
        .args([
            "-c",
            &format!("CREATE TABLE t AS SELECT * FROM (VALUES {rows}) w(code_hash,bytecode)"),
        ])
        .output()
        .unwrap();
    assert!(fixture.status.success());
    fs::write(
        &spec,
        r#"[{"memory_mib":256,"jobs":2},{"memory_mib":1024,"jobs":1}]"#,
    )
    .unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_evm-abstract"))
            .arg("decompile-batch")
            .arg("--database")
            .arg(&db)
            .args(["--table", "t", "--from-rowid", "1"])
            .arg("--output")
            .arg(&out)
            .arg("--memory-ladder")
            .arg(&spec)
            .output()
            .unwrap()
    };
    let status = summary(run());
    assert_eq!(status["input_unique_runtimes"], 2);
    assert_eq!(status["cumulative_succeeded"], 1);
    assert_eq!(status["remaining_failed"], 1);
    assert_eq!(status["completed_stages"][0]["summary"]["source_rows"], 2);
    assert_eq!(status["completed_stages"][1]["summary"]["source_rows"], 1);
    assert_eq!(status["terminal_by_triage"]["unresolved_control_flow"], 1);
    let resumed = summary(run());
    for stage in resumed["completed_stages"].as_array().unwrap() {
        assert_eq!(stage["summary"]["newly_processed"], 0);
    }
    fs::remove_dir_all(dir).unwrap();
}
