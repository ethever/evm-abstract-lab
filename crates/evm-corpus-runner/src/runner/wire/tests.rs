use super::*;

#[test]
fn frame_preserves_binary_empty_input_and_truncation() {
    let mut stream = vec![];
    write_frame(&mut stream, &[]).unwrap();
    write_frame(&mut stream, &[0, 0xff, 0x0a]).unwrap();
    let mut r = stream.as_slice();
    let mut data = vec![9];
    assert!(read_frame(&mut r, &mut data, 10).unwrap() && data.is_empty());
    assert!(read_frame(&mut r, &mut data, 10).unwrap());
    assert_eq!(data, [0, 0xff, 0x0a]);
    assert!(!read_frame(&mut r, &mut data, 10).unwrap());
    for mut truncated in [&stream[4..5], &stream[4..9]] {
        assert_eq!(
            read_frame(&mut truncated, &mut data, 10)
                .unwrap_err()
                .kind(),
            ErrorKind::UnexpectedEof
        );
    }
    assert_eq!(
        read_frame(&mut &stream[4..], &mut data, 2)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn silent_peer_cannot_hold_a_slot_past_its_deadline() {
    let (socket, _held) = UnixStream::pair().unwrap();
    socket.set_nonblocking(true).unwrap();
    let mut timed = Deadline::new(&socket, Duration::from_millis(15)).unwrap();
    assert_eq!(
        timed.read_exact(&mut [0]).unwrap_err().kind(),
        ErrorKind::TimedOut
    );
}

#[test]
fn v2_reply_is_strict_and_retains_residuals_as_completed_metrics() {
    let metrics = Metrics::from([("residual_jump_contracts".into(), 1), ("blocks".into(), 9)]);
    let result = Outcome::Completed(metrics);
    let mut encoded = Vec::new();
    write_reply(&mut encoded, Protocol::V2, &result).unwrap();
    let mut frame = Vec::new();
    assert!(read_frame(&mut encoded.as_slice(), &mut frame, MAX_RESPONSE).unwrap());
    assert_eq!(read_reply(Protocol::V2, &frame).unwrap(), result);
    let reason = serde_json::json!({"kind":"engine_error","message":"failed"});
    let failure = serde_json::to_vec(&Outcome::Failed(reason.clone())).unwrap();
    assert_eq!(
        read_reply(Protocol::V2, &failure).unwrap(),
        Outcome::Failed(reason)
    );
    for malformed in [
        "",
        "null",
        "[]",
        "{}",
        r#"{"status":"completed"}"#,
        r#"{"status":"completed","metrics":null}"#,
        r#"{"status":"completed","metrics":{"x":-1}}"#,
        r#"{"status":"completed","metrics":{"x":1.0}}"#,
        r#"{"status":"completed","metrics":{"x":18446744073709551616}}"#,
        r#"{"status":"completed","metrics":{},"extra":0}"#,
        r#"{"status":"completed","status":"completed","metrics":{}}"#,
        r#"{"status":"completed","metrics":{"x":1,"x":2}}"#,
        r#"{"status":"failed","reason":{"kind":""}}"#,
        r#"{"status":"failed","reason":{"kind":"error","nested":{"x":1,"x":2}}}"#,
        r#"{"status":"failed","metrics":{}}"#,
    ] {
        assert_eq!(
            read_reply(Protocol::V2, malformed.as_bytes())
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData,
            "{malformed}"
        );
    }
}

#[test]
fn v1_retains_empty_success_and_raw_failure_frames() {
    assert_eq!(
        read_reply(Protocol::V1, &[]).unwrap(),
        Outcome::Completed(Metrics::new())
    );
    assert_eq!(
        read_reply(Protocol::V1, br#"{"kind":"partial"}"#).unwrap(),
        Outcome::Failed(serde_json::json!({"kind":"partial"}))
    );
    let mut bytes = Vec::new();
    write_reply(
        &mut bytes,
        Protocol::V1,
        &Outcome::Completed(Metrics::from([("blocks".into(), 1)])),
    )
    .unwrap();
    assert_eq!(bytes, [0; 4]);
    assert!(read_reply(Protocol::V1, br#"{"kind":"x","kind":"y"}"#).is_err());
    assert_eq!(Protocol::V1.ready(), b"EVMBAT01");
    assert_eq!(Protocol::V2.ready(), b"EVMBAT02");
}

#[test]
fn setup_version_and_options_are_validated_before_readiness() {
    assert_eq!(
        read_setup(br#"{"protocol":2,"options":{"fuel":100}}"#).unwrap(),
        (Protocol::V2, serde_json::json!({"fuel":100}))
    );
    let legacy = serde_json::json!({"fork":"Osaka","config":{},"memory_bytes":1024});
    assert_eq!(
        read_setup(&serde_json::to_vec(&legacy).unwrap()).unwrap(),
        (Protocol::V1, legacy)
    );
    for malformed in [
        r#"{"protocol":1,"options":{}}"#,
        r#"{"protocol":2,"options":[]}"#,
        r#"{"protocol":2,"options":{},"extra":0}"#,
        r#"{"protocol":2,"protocol":2,"options":{}}"#,
        r#"{"protocol":2,"options":{"fuel":1,"fuel":2}}"#,
    ] {
        assert!(read_setup(malformed.as_bytes()).is_err(), "{malformed}");
    }
}

#[test]
fn additive_metric_overflow_leaves_all_totals_unchanged() {
    let mut metrics = Metrics::from([("z".into(), u64::MAX)]);
    let before = metrics.clone();
    assert!(
        merge_metrics(
            &mut metrics,
            &Metrics::from([("a".into(), 1), ("z".into(), 1)])
        )
        .is_err()
    );
    assert_eq!(metrics, before);
    merge_metrics(
        &mut metrics,
        &Metrics::from([("a".into(), 4), ("z".into(), 0)]),
    )
    .unwrap();
    assert_eq!(metrics["a"], 4);
    assert_eq!(metrics["z"], u64::MAX);
}
