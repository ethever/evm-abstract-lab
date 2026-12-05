use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Self(std::env::temp_dir().join(format!(
            "evm-corpus-store-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }

    fn open(&self, protocol: Protocol) -> Store {
        let identity = match protocol {
            Protocol::V1 => json!({"schema":1}),
            Protocol::V2 => json!({"schema":2,"protocol":2}),
        };
        Store::open(self.0.clone(), &identity).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn row(code: &[u8]) -> Runtime {
    Runtime {
        hash: keccak256(code).0,
        code: code.to_vec(),
    }
}

fn failure(row: &Runtime) -> Failure {
    Failure {
        code_hash: hex::encode_prefixed(row.hash),
        bytecode: hex::encode_prefixed(&row.code),
        reason: json!({"kind":"engine_error","message":"evidence"}),
    }
}

#[test]
fn completed_metrics_and_example_hashes_survive_atomic_parts_without_success_payloads() {
    let fixture = Fixture::new();
    let store = fixture.open(Protocol::V2);
    let rows = [row(&[0x60, 1, 0]), row(&[0xfe])];
    let digest = Store::part_digest(&rows);
    let metrics = Metrics::from([
        ("residual_jump_contracts".into(), 1),
        ("blocks".into(), 4),
        ("zero".into(), 0),
    ]);
    let examples = BTreeMap::from([
        (
            "residual_jump_contracts".into(),
            hex::encode_prefixed(rows[0].hash),
        ),
        ("blocks".into(), hex::encode_prefixed(rows[0].hash)),
    ]);
    store
        .commit(
            0,
            &digest,
            rows.len(),
            vec![failure(&rows[1])],
            metrics.clone(),
            examples.clone(),
        )
        .unwrap();
    let part = store.completed(0, &digest, &rows).unwrap().unwrap();
    assert_eq!(part.metrics, metrics);
    assert_eq!(part.metric_examples, examples);
    assert_eq!(part.failures.len(), 1);
    let persisted: Value = read_json(&store.path(0)).unwrap();
    assert!(persisted.get("results").is_none());
    assert_eq!(persisted["failures"].as_array().unwrap().len(), 1);
    assert_eq!(
        persisted["failures"][0]["bytecode"],
        hex::encode_prefixed(&rows[1].code)
    );
    assert!(
        persisted["result_digest"]
            .as_str()
            .is_some_and(|hash| hash.len() == 64)
    );
    validate_retry_part(&fs::read(store.path(0)).unwrap(), Protocol::V2).unwrap();
}

#[test]
fn changed_covered_accounting_is_rejected_by_resume_and_retry() {
    let fixture = Fixture::new();
    let store = fixture.open(Protocol::V2);
    let rows = [row(&[0]), row(&[0xfe])];
    let digest = Store::part_digest(&rows);
    store
        .commit(
            0,
            &digest,
            2,
            vec![failure(&rows[1])],
            Metrics::from([("residuals".into(), 1)]),
            BTreeMap::from([("residuals".into(), hex::encode_prefixed(rows[0].hash))]),
        )
        .unwrap();
    let original: Value = read_json(&store.path(0)).unwrap();
    let mut mutations = Vec::new();
    let mut value = original.clone();
    value["metrics"]["residuals"] = 3.into();
    mutations.push(value);
    let mut value = original.clone();
    value["metric_examples"]["residuals"] = hex::encode_prefixed(row(&[1]).hash).into();
    mutations.push(value);
    let mut value = original.clone();
    value["failures"][0]["reason"]["message"] = "changed".into();
    mutations.push(value);
    let mut value = original.clone();
    value["input_digest"] = hex::encode([9; 32]).into();
    mutations.push(value);
    for field in ["metrics", "metric_examples", "result_digest"] {
        let mut value = original.clone();
        value.as_object_mut().unwrap().remove(field);
        mutations.push(value);
    }
    let mut value = original.clone();
    value["unknown"] = 1.into();
    mutations.push(value);
    for value in mutations {
        publish(&store.path(0), &value).unwrap();
        assert!(store.completed(0, &digest, &rows).is_err(), "{value}");
        assert!(
            validate_retry_part(&serde_json::to_vec(&value).unwrap(), Protocol::V2).is_err(),
            "{value}"
        );
    }
    let encoded = serde_json::to_string(&original).unwrap();
    let duplicate = encoded.replacen("\"inputs\":2", "\"inputs\":2,\"inputs\":2", 1);
    assert_ne!(duplicate, encoded);
    fs::write(store.path(0), &duplicate).unwrap();
    assert!(store.completed(0, &digest, &rows).is_err());
    assert!(validate_retry_part(duplicate.as_bytes(), Protocol::V2).is_err());
}

#[test]
fn metric_examples_cover_exactly_positive_metrics_and_successful_source_rows() {
    let fixture = Fixture::new();
    let store = fixture.open(Protocol::V2);
    let rows = [row(&[0]), row(&[0xfe])];
    let digest = Store::part_digest(&rows);
    let metrics = Metrics::from([("residuals".into(), 1)]);
    assert!(
        store
            .commit(
                0,
                &digest,
                2,
                vec![failure(&rows[1])],
                metrics.clone(),
                BTreeMap::new()
            )
            .is_err()
    );
    assert!(
        store
            .commit(
                0,
                &digest,
                2,
                vec![failure(&rows[1])],
                metrics.clone(),
                BTreeMap::from([("residuals".into(), hex::encode_prefixed(rows[1].hash))])
            )
            .is_err()
    );
    assert!(
        store
            .commit(
                0,
                &digest,
                2,
                vec![failure(&rows[1])],
                Metrics::from([("residuals".into(), 0)]),
                BTreeMap::from([("residuals".into(), hex::encode_prefixed(rows[0].hash))])
            )
            .is_err()
    );
    let outsider = hex::encode_prefixed(row(&[1]).hash);
    store
        .commit(
            0,
            &digest,
            2,
            vec![failure(&rows[1])],
            metrics,
            BTreeMap::from([("residuals".into(), outsider)]),
        )
        .unwrap();
    // Only the resume reader has the original source rows to check membership.
    assert!(store.completed(0, &digest, &rows).is_err());
}

#[test]
fn v1_checkpoint_without_results_or_metrics_remains_resumable() {
    let fixture = Fixture::new();
    let store = fixture.open(Protocol::V1);
    let rows = [row(&[0]), row(&[0xfe])];
    let digest = Store::part_digest(&rows);
    let old =
        json!({"input_digest":digest,"inputs":2,"succeeded":1,"failures":[failure(&rows[1])]});
    publish(&store.path(0), &old).unwrap();
    let resumed = store.completed(0, &digest, &rows).unwrap().unwrap();
    assert_eq!(resumed.failures.len(), 1);
    assert!(resumed.metrics.is_empty() && resumed.metric_examples.is_empty());
    validate_retry_part(&serde_json::to_vec(&old).unwrap(), Protocol::V1).unwrap();
    store
        .commit(
            0,
            &digest,
            2,
            vec![failure(&rows[1])],
            Metrics::new(),
            BTreeMap::new(),
        )
        .unwrap();
    assert_eq!(read_json::<Value>(&store.path(0)).unwrap(), old);
}
