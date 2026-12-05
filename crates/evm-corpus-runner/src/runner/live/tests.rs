use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "evm-corpus-live-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn examples_are_deterministic_and_count_each_contract_once_per_predicate() {
    let f = |hash: &str| Failure {
        code_hash: hash.into(),
        bytecode: "0x00".into(),
        reason: json!({"kind":"partial","failed_validation":[{"check":"edge"},{"check":"edge"}]}),
    };
    let mut high = FailureCounts::from_failures(9, &[f("0xbb")]);
    let low = FailureCounts::from_failures(7, &[f("0xaa")]);
    high.merge(low).unwrap();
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

#[test]
fn residual_metrics_and_deterministic_examples_rebuild_from_resumed_parts() {
    let fixture = Fixture::new();
    let metrics = Metrics::from([("residual_jump_contracts".into(), 1)]);
    let high = BTreeMap::from([(
        "residual_jump_contracts".into(),
        format!("0x{}", "bb".repeat(32)),
    )]);
    let low = BTreeMap::from([(
        "residual_jump_contracts".into(),
        format!("0x{}", "aa".repeat(32)),
    )]);
    let failure = Failure {
        code_hash: "0xcc".into(),
        bytecode: "0xfe".into(),
        reason: json!({"kind":"engine_error"}),
    };
    let progress = Progress::open(&fixture.0, Protocol::V2).unwrap();
    progress
        .record(
            9,
            1,
            FailureCounts::default(),
            metrics.clone(),
            high.clone(),
            false,
        )
        .unwrap();
    progress
        .record(
            7,
            2,
            FailureCounts::from_failures(7, &[failure]),
            metrics.clone(),
            low.clone(),
            false,
        )
        .unwrap();
    let (report, reused) = progress.finish(3).unwrap();
    assert_eq!(report["metrics"]["residual_jump_contracts"], 2);
    assert_eq!(report["succeeded"], 2);
    assert_eq!(report["failed"], 1);
    assert_eq!(
        report["metric_examples"]["residual_jump_contracts"]["code_hash"],
        low["residual_jump_contracts"]
    );
    assert_eq!(
        report["metric_examples"]["residual_jump_contracts"]["part"],
        "parts/00000007.json"
    );
    assert_eq!(reused, 0);
    let progress = Progress::open(&fixture.0, Protocol::V2).unwrap();
    progress
        .record(
            9,
            1,
            FailureCounts::default(),
            metrics.clone(),
            high.clone(),
            true,
        )
        .unwrap();
    assert_eq!(progress.stopped().unwrap(), report);
    let progress = Progress::open(&fixture.0, Protocol::V2).unwrap();
    let failure = Failure {
        code_hash: "0xcc".into(),
        bytecode: "0xfe".into(),
        reason: json!({"kind":"engine_error"}),
    };
    progress
        .record(
            7,
            2,
            FailureCounts::from_failures(7, &[failure]),
            metrics.clone(),
            low,
            true,
        )
        .unwrap();
    progress
        .record(9, 1, FailureCounts::default(), metrics, high, true)
        .unwrap();
    let (resumed, reused) = progress.finish(3).unwrap();
    assert_eq!(reused, 3);
    assert_eq!(resumed["metrics"], report["metrics"]);
    assert_eq!(resumed["metric_examples"], report["metric_examples"]);
    assert_eq!(resumed["failed"], report["failed"]);
}

#[test]
fn overflowing_metric_part_is_rejected_without_advancing_live_accounting() {
    let fixture = Fixture::new();
    let progress = Progress::open(&fixture.0, Protocol::V2).unwrap();
    let example = BTreeMap::from([("blocks".into(), format!("0x{}", "aa".repeat(32)))]);
    progress
        .record(
            0,
            1,
            FailureCounts::default(),
            Metrics::from([("blocks".into(), u64::MAX)]),
            example.clone(),
            false,
        )
        .unwrap();
    assert!(
        progress
            .record(
                1,
                1,
                FailureCounts::default(),
                Metrics::from([("blocks".into(), 1)]),
                example,
                false
            )
            .is_err()
    );
    assert_eq!(progress.snapshot(), (1, 1, 0));
    let (report, _) = progress.finish(1).unwrap();
    assert_eq!(report["metrics"]["blocks"], u64::MAX);
}
