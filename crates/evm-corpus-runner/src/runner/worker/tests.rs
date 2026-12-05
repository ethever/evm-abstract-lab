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
    let drain = StderrDrain::start(reader).unwrap();
    writer.write_all(&bytes).unwrap();
    drop(writer);
    let tail = drain.finish().unwrap();
    assert_eq!(tail, expected);
}

#[test]
fn stopped_stderr_drain_does_not_wait_for_an_inherited_open_pipe() {
    let (reader, _held) = UnixStream::pair().unwrap();
    let start = std::time::Instant::now();
    assert!(
        StderrDrain::start(reader)
            .unwrap()
            .finish()
            .unwrap()
            .is_empty()
    );
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn stderr_reader_io_error_survives_the_thread_handoff() {
    struct FailedReader(UnixStream);

    impl AsFd for FailedReader {
        fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.0.as_fd()
        }
    }

    impl Read for FailedReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "reader fixture",
            ))
        }
    }

    let (reader, mut writer) = UnixStream::pair().unwrap();
    writer.write_all(&[1]).unwrap();
    let error = StderrDrain::start(FailedReader(reader))
        .unwrap()
        .finish()
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    assert_eq!(error.to_string(), "reader fixture");
}
