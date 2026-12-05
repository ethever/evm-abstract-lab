use super::*;

#[test]
fn crash_classification_requires_memory_evidence() {
    for message in [
        "memory allocation of 512 bytes failed",
        "LEAN PANIC: out of memory",
        "libc++abi: std::bad_alloc",
        "mmap: Cannot allocate memory",
    ] {
        assert_eq!(
            failure_kind(ErrorKind::UnexpectedEof, message),
            "memory_error"
        );
    }
    assert_eq!(
        failure_kind(ErrorKind::UnexpectedEof, "killed by signal 9"),
        "worker_exit"
    );
    assert_eq!(
        failure_kind(ErrorKind::UnexpectedEof, "memory limit: 100"),
        "worker_exit"
    );
    assert_eq!(
        failure_kind(ErrorKind::UnexpectedEof, "PANIC at Main.lean:10"),
        "worker_panic"
    );
    assert_eq!(
        failure_kind(
            ErrorKind::UnexpectedEof,
            "Stack overflow detected. Aborting."
        ),
        "worker_stack_overflow"
    );
    assert_eq!(
        failure_kind(ErrorKind::TimedOut, "out of memory"),
        "timeout"
    );
    assert_eq!(
        failure_kind(ErrorKind::InvalidData, "panicked at"),
        "worker_protocol"
    );
}

#[test]
fn stderr_is_drained_and_retains_only_its_bounded_tail() {
    let (reader, mut writer) = UnixStream::pair().unwrap();
    let bytes: Vec<_> = (0..16000).map(|index| (index % 251) as u8).collect();
    let expected = bytes[bytes.len() - 4096..].to_vec();
    let writing = thread::spawn(move || writer.write_all(&bytes));
    let tail = stderr_tail(reader, &AtomicBool::new(false)).unwrap();
    writing.join().unwrap().unwrap();
    assert_eq!(tail, expected);
}

#[test]
fn stopped_stderr_drain_does_not_wait_for_an_inherited_open_pipe() {
    let (reader, _held) = UnixStream::pair().unwrap();
    let start = std::time::Instant::now();
    assert!(
        stderr_tail(reader, &AtomicBool::new(true))
            .unwrap()
            .is_empty()
    );
    assert!(start.elapsed() < Duration::from_secs(1));
}
