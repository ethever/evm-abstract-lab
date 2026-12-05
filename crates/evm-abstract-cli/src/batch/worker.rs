//! One long-lived, address-space-limited child per slot. The parent owns
//! the runtime bytes until the child acknowledges that very runtime.
mod diagnostic;

use super::wire::{self, Deadline};
use evm_decompile::{Config, Fork, Input};
use rustix::process::{
    Resource, Rlimit, Signal, getrlimit, set_parent_process_death_signal, setrlimit,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{self, BufReader, ErrorKind, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread::{self, JoinHandle},
    time::Duration,
};

#[derive(Serialize, Deserialize)]
struct Setup {
    fork: Fork,
    config: Config,
    memory_bytes: u64,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

/// Hidden stdin/stdout entry point. Successful jobs send a single empty
/// frame; neither their IR nor their pseudocode crosses the process boundary.
pub(crate) fn serve() -> io::Result<()> {
    set_parent_process_death_signal(Some(Signal::KILL))?;
    let mut reader = BufReader::new(io::stdin().lock());
    let mut writer = io::stdout().lock();
    let mut data = Vec::new();
    if !wire::read_frame(&mut reader, &mut data, wire::MAX_RESPONSE)? {
        return Err(invalid("missing batch setup"));
    }
    let setup: Setup = serde_json::from_slice(&data)?;
    // A per-process hard cap keeps a single pathological runtime from taking
    // down the scheduler. Respect lower limits inherited from the caller.
    for (resource, requested) in [(Resource::As, setup.memory_bytes), (Resource::Core, 0)] {
        let inherited = getrlimit(resource);
        let limit = inherited.current.unwrap_or(requested).min(requested);
        setrlimit(
            resource,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )?;
    }
    writer.write_all(wire::READY)?;
    writer.flush()?;
    let mut input = Input::new(data, setup.fork);
    while wire::read_frame(&mut reader, &mut input.runtime_bytecode, u32::MAX as usize)? {
        if let Some(failure) = diagnostic::classify(&input, &setup.config) {
            wire::write_frame(&mut writer, &serde_json::to_vec(&failure)?)?;
        } else {
            wire::write_frame(&mut writer, &[])?;
        }
        writer.flush()?;
    }
    Ok(())
}

struct Worker {
    child: Child,
    socket: UnixStream,
    stderr: Option<JoinHandle<io::Result<Vec<u8>>>>,
}

impl Worker {
    fn start(executable: &Path, setup: &[u8]) -> io::Result<Self> {
        let (socket, peer) = UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        let mut child = Command::new(executable)
            .arg("batch-worker")
            .stdin(Stdio::from(OwnedFd::from(peer.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .stderr(Stdio::piped())
            .spawn()?;
        let pipe = child.stderr.take().expect("piped stderr");
        let mut worker = Self {
            child,
            socket,
            stderr: None,
        };
        // A continuously drained, bounded tail also handles a panic or allocator
        // abort. A worker can never deadlock against a full stderr pipe.
        worker.stderr = Some(
            thread::Builder::new()
                .name("decompile-stderr".into())
                .spawn(move || stderr_tail(pipe))?,
        );
        let mut link = Deadline::new(&worker.socket, Duration::from_secs(15))?;
        let handshake = (|| {
            wire::write_frame(&mut link, setup)?;
            let mut ready = [0; wire::READY.len()];
            link.read_exact(&mut ready)?;
            if &ready != wire::READY {
                return Err(invalid("incompatible batch worker protocol"));
            }
            Ok(())
        })();
        if let Err(error) = handshake {
            let (_, stderr, _) = worker.stop()?;
            return Err(io::Error::new(
                error.kind(),
                format!("worker startup: {error}; {stderr}"),
            ));
        }
        Ok(worker)
    }

    fn exchange(&self, code: &[u8], timeout: Duration) -> io::Result<Option<Value>> {
        let mut link = Deadline::new(&self.socket, timeout)?;
        wire::write_frame(&mut link, code)?;
        let mut result = Vec::new();
        if !wire::read_frame(&mut link, &mut result, wire::MAX_RESPONSE)? {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "worker exited before replying",
            ));
        }
        if result.is_empty() {
            return Ok(None);
        }
        let failure: Value = serde_json::from_slice(&result)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        if failure.get("kind").and_then(Value::as_str).is_none() {
            return Err(invalid("worker reply has no failure kind"));
        }
        Ok(Some(failure))
    }

    fn stop(&mut self) -> io::Result<(ExitStatus, String, bool)> {
        let killed = self.child.try_wait()?.is_none();
        if killed {
            self.child.kill()?;
        }
        let status = self.child.wait()?;
        let tail = match self.stderr.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| io::Error::other("stderr reader panicked"))??,
            None => Vec::new(),
        };
        Ok((status, String::from_utf8_lossy(&tail).into_owned(), killed))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn stderr_tail(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    const MAX: usize = 4096;
    let mut buf = [0; MAX];
    let mut tail = Vec::new();
    loop {
        let n = match pipe.read(&mut buf) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(tail);
        }
        let discard = (tail.len() + n).saturating_sub(MAX);
        tail.drain(..discard);
        tail.extend_from_slice(&buf[..n]);
    }
}

pub(super) struct Slot {
    executable: PathBuf,
    setup: Vec<u8>,
    timeout: Duration,
    worker: Option<Worker>,
}

impl Slot {
    pub(super) fn new(
        executable: &Path,
        fork: Fork,
        config: &Config,
        memory_bytes: u64,
        timeout: Duration,
    ) -> io::Result<Self> {
        if timeout.is_zero()
            || memory_bytes == 0
            || std::time::Instant::now().checked_add(timeout).is_none()
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "worker limits must be positive and fit the monotonic clock",
            ));
        }
        let setup = serde_json::to_vec(&Setup {
            fork,
            config: config.clone(),
            memory_bytes,
        })?;
        let worker = Some(Worker::start(executable, &setup)?);
        Ok(Self {
            executable: executable.to_owned(),
            setup,
            timeout,
            worker,
        })
    }

    /// Process or protocol errors after the startup handshake belong to this
    /// runtime. Return the failure first; respawn before taking the next job.
    pub(super) fn run(&mut self, code: &[u8]) -> io::Result<Option<Value>> {
        if self.worker.is_none() {
            self.worker = Some(Worker::start(&self.executable, &self.setup)?);
        }
        let worker = self.worker.as_ref().expect("worker initialized");
        let error = match worker.exchange(code, self.timeout) {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        let mut worker = self.worker.take().expect("worker initialized");
        let (status, stderr, supervisor_requested_kill) = worker.stop()?;
        let kind = match error.kind() {
            ErrorKind::TimedOut => "timeout",
            ErrorKind::InvalidData => "worker_protocol",
            _ if stderr.contains("memory allocation of ") && stderr.contains("bytes failed") => {
                "memory_error"
            }
            _ if stderr.contains("has overflowed its stack") => "worker_stack_overflow",
            _ if stderr.contains("panicked at") => "worker_panic",
            _ => "worker_exit",
        };
        Ok(Some(json!({
            "kind": kind, "message": error.to_string(),
            "exit_code": status.code(), "signal": status.signal(), "supervisor_requested_kill": supervisor_requested_kill, "stderr_tail": stderr,
        })))
    }
}
