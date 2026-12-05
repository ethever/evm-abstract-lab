//! Exercise the installed process boundary using this test executable as a worker.
#[cfg(target_os = "linux")]
mod linux {
    use alloy_primitives::{hex, keccak256};
    use evm_corpus_runner::worker::{self, Metrics, Outcome, Protocol};
    use rustix::process::{Resource, getrlimit};
    use serde_json::{Value, json};
    use std::{env, fs, io, path::Path, process::Command, thread, time::Duration};

    fn fixture_worker() -> io::Result<()> {
        worker::serve(|protocol, options| {
            assert!(matches!(protocol, Protocol::V2));
            assert_eq!(options, json!({"fixture":true}));
            // These limits must already be in force before this worker handles its first job.
            let limit = getrlimit(Resource::As)
                .current
                .expect("address space is bounded")
                >> 20;
            assert_eq!(getrlimit(Resource::Core).current, Some(0));
            assert!((256..=512).contains(&limit));
            Ok(move |bytes: &mut Vec<u8>| {
                match bytes[0] {
                    1 if limit < 512 => thread::sleep(Duration::from_secs(20)),
                    2 => std::process::exit(42),
                    3 if limit < 512 => return Ok(Outcome::Failed(json!({"kind":"memory_error"}))),
                    _ => {}
                }
                Ok(Outcome::Completed(Metrics::from([(
                    "address_space_mib".into(),
                    limit,
                )])))
            })
        })
    }

    fn check(output: std::process::Output) -> Vec<u8> {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn scan(db: &Path, out: &Path, tiers: &Path) -> Value {
        let result = Command::new(env!("CARGO_BIN_EXE_evm-corpus-runner"))
            .arg("--worker-executable")
            .arg(env::current_exe().unwrap())
            .args(["--worker-options", r#"{"fixture":true}"#])
            .arg("--database")
            .arg(db)
            .args(["--table", "jobs"])
            .arg("--memory-ladder")
            .arg(tiers)
            .args(["--timeout-seconds", "2"])
            .arg("--output")
            .arg(out)
            .output()
            .unwrap();
        serde_json::from_slice(&check(result)).unwrap()
    }

    pub(super) fn run() -> io::Result<()> {
        if env::args().nth(1).as_deref() == Some("batch-worker") {
            return fixture_worker();
        }
        let dir = env::temp_dir().join(format!("evm-corpus-runner-it-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let db = dir.join("jobs.duckdb");
        let tiers = dir.join("tiers.json");
        let out = dir.join("results");
        let codes: &[&[u8]] = &[&[1, 1, 1, 1], &[2, 2, 2], &[3, 3], &[0], &[0]];
        let rows = codes
            .iter()
            .map(|code| {
                format!(
                    "(unhex('{:x}'),unhex('{}'))",
                    keccak256(code),
                    hex::encode(code)
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let sql =
            format!("CREATE TABLE jobs AS SELECT * FROM (VALUES {rows}) t(code_hash,bytecode)");
        check(
            Command::new(option_env!("EVM_BATCH_DUCKDB").unwrap_or("duckdb"))
                .args(["-init", "/dev/null", "-batch", "-bail"])
                .arg(&db)
                .args(["-c", &sql])
                .output()?,
        );
        fs::write(
            &tiers,
            r#"[{"memory_mib":256,"jobs":1},{"memory_mib":512,"jobs":1}]"#,
        )?;
        let result = scan(&db, &out, &tiers);
        let first = &result["completed_stages"][0]["summary"];
        let next = &result["completed_stages"][1]["summary"];
        assert_eq!(first["source_rows"], 5);
        assert_eq!(first["unique_runtimes"], 4);
        assert_eq!(first["succeeded"], 1);
        assert_eq!(first["by_kind"]["timeout"], 1);
        assert_eq!(first["by_kind"]["worker_exit"], 1);
        assert_eq!(first["by_kind"]["memory_error"], 1);
        assert_eq!(first["metrics"]["address_space_mib"], 256);
        assert_eq!(next["unique_runtimes"], 2);
        assert_eq!(next["succeeded"], 2);
        assert_eq!(next["metrics"]["address_space_mib"], 1024);
        assert_eq!(result["remaining_failed"], 1);
        let resumed = scan(&db, &out, &tiers);
        for stage in resumed["completed_stages"].as_array().unwrap() {
            assert_eq!(stage["summary"]["newly_processed"], 0);
        }
        assert_eq!(
            resumed["completed_stages"][0]["summary"]["metric_examples"],
            first["metric_examples"]
        );
        fs::remove_dir_all(dir)
    }
}

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {}
