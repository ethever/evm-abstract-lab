//! Isolated worker lifecycle and reusable engine-side protocol adapter. Limits
//! are installed by the host launcher before the engine executable is entered.
use super::wire::{self, Deadline};
pub use super::wire::{Metrics, Outcome, Protocol, merge_metrics};
use clap::Args;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    process::{
        Resource, Rlimit, Signal, getppid, getrlimit, set_parent_process_death_signal, setrlimit,
    },
};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    io::{self, BufReader, ErrorKind, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

/// Each host CLI dispatches the hidden `batch-launcher` command to [`launch`].
/// Re-executing the host avoids unsafe post-fork callbacks in a threaded parent.
#[derive(Args, Debug)]
pub struct LaunchArgs {
    /// Pinned worker path to execute with the `batch-worker` argument.
    #[arg(long)]
    pub executable: PathBuf,
    /// Hard address-space cap installed before entering the engine.
    #[arg(long)]
    pub memory_bytes: u64,
    /// Expected supervisor pid, used to detect an exit during launcher startup.
    #[arg(long)]
    pub parent_pid: u32,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn protect_parent(parent: u32) -> io::Result<()> {
    if parent == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid supervisor pid",
        ));
    }
    set_parent_process_death_signal(Some(Signal::KILL))?;
    // Installing PR_SET_PDEATHSIG is not retroactive. Comparing with the pid
    // supplied by the supervisor closes the exit-before-installation race.
    if getppid().map(|pid| pid.as_raw_nonzero().get() as u32) != Some(parent) {
        return Err(io::Error::other("worker supervisor exited before launch"));
    }
    Ok(())
}

/// Respect a tighter inherited soft or hard limit, and prevent the engine from
/// raising either limit later. This function only changes the calling process.
pub fn install_limits(memory_bytes: u64) -> io::Result<()> {
    if memory_bytes == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "worker memory limit must be positive",
        ));
    }
    for (resource, requested) in [(Resource::Core, 0), (Resource::As, memory_bytes)] {
        let inherited = getrlimit(resource);
        let limit = inherited
            .current
            .into_iter()
            .chain(inherited.maximum)
            .chain([requested])
            .min()
            .expect("requested limit");
        setrlimit(
            resource,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )?;
    }
    Ok(())
}

/// Set limits and parent-death handling before replacing this launcher with
/// the pinned engine. Exec failures retain their OS error for the host CLI.
pub fn launch(args: LaunchArgs) -> io::Result<Infallible> {
    protect_parent(args.parent_pid)?;
    install_limits(args.memory_bytes)?;
    Err(Command::new(args.executable).arg("batch-worker").exec())
}

/// Serve both wire profiles with one reusable runtime buffer. Initialization
/// receives the original V1 setup or V2's unwrapped options object. The handler
/// may swap the buffer into its own input object and return it before replying.
pub fn serve<H>(initialize: impl FnOnce(Protocol, Value) -> io::Result<H>) -> io::Result<()>
where
    H: FnMut(&mut Vec<u8>) -> io::Result<Outcome>,
{
    let parent = getppid().ok_or_else(|| io::Error::other("worker has no supervisor"))?;
    protect_parent(parent.as_raw_nonzero().get() as u32)?;
    let mut reader = BufReader::new(io::stdin().lock());
    let mut writer = io::stdout().lock();
    let mut data = Vec::new();
    if !wire::read_frame(&mut reader, &mut data, wire::MAX_RESPONSE)? {
        return Err(invalid("missing batch setup"));
    }
    let (protocol, options) = wire::read_setup(&data)?;
    if protocol == Protocol::V1 {
        // An old supervisor does not know the launcher. Keep its original
        // setup-level cap effective when it runs a new Rust worker directly.
        let memory = options["memory_bytes"]
            .as_u64()
            .ok_or_else(|| invalid("legacy worker setup requires memory_bytes"))?;
        install_limits(memory)?;
    }
    let mut handler = initialize(protocol, options)?;
    writer.write_all(protocol.ready())?;
    writer.flush()?;
    while wire::read_frame(&mut reader, &mut data, u32::MAX as usize)? {
        let result = handler(&mut data)?;
        wire::write_reply(&mut writer, protocol, &result)?;
        writer.flush()?;
    }
    Ok(())
}

/// Executable and setup identity shared by all slots of one batch run.
#[derive(Clone, Debug)]
pub struct WorkerConfig {
    /// Pinned executable path held valid for every initial start and restart.
    pub executable: PathBuf,
    /// Full setup: V2 {protocol:2,options:{...}}, or legacy {fork,config}.
    pub setup: Value,
    /// Wire profile required in both the setup and readiness marker.
    pub protocol: Protocol,
}

struct Worker {
    child: Child,
    socket: UnixStream,
    stderr: Option<StderrDrain>,
}

impl Worker {
    fn start(config: &WorkerConfig, memory_bytes: u64, setup: &[u8]) -> io::Result<Self> {
        let (socket, peer) = UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        let mut child = Command::new("/proc/self/exe")
            .arg("batch-launcher")
            .arg("--executable")
            .arg(&config.executable)
            .arg("--memory-bytes")
            .arg(memory_bytes.to_string())
            .arg("--parent-pid")
            .arg(std::process::id().to_string())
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
        worker.stderr = Some(StderrDrain::start(pipe)?);
        let mut link = Deadline::new(&worker.socket, Duration::from_secs(15))?;
        let handshake = (|| {
            wire::write_frame(&mut link, setup)?;
            let mut ready = [0; 8];
            link.read_exact(&mut ready)?;
            if &ready != config.protocol.ready() {
                return Err(invalid("incompatible batch worker protocol"));
            }
            Ok(())
        })();
        if let Err(error) = handshake {
            let (status, stderr, killed) = worker.stop()?;
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "worker startup: {error}; exit_code={:?}; signal={:?}; supervisor_requested_kill={killed}; {stderr}",
                    status.code(),
                    status.signal()
                ),
            ));
        }
        Ok(worker)
    }

    fn exchange(&self, protocol: Protocol, code: &[u8], timeout: Duration) -> io::Result<Outcome> {
        let mut link = Deadline::new(&self.socket, timeout)?;
        wire::write_frame(&mut link, code)?;
        let mut result = Vec::new();
        if !wire::read_frame(&mut link, &mut result, wire::MAX_RESPONSE)? {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "worker exited before replying",
            ));
        }
        wire::read_reply(protocol, &result)
    }

    fn stop(&mut self) -> io::Result<(ExitStatus, String, bool)> {
        let killed = self.child.try_wait()?.is_none();
        if killed {
            self.child.kill()?;
        }
        let status = self.child.wait()?;
        let tail = match self.stderr.take() {
            Some(drain) => drain.finish()?,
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

struct StderrDrain {
    stop: Arc<AtomicBool>,
    done: Receiver<io::Result<Vec<u8>>>,
}

impl StderrDrain {
    fn start(pipe: impl Read + AsFd + Send + 'static) -> io::Result<Self> {
        let stop = Arc::default();
        let reader_stop = Arc::clone(&stop);
        let (finished, done) = mpsc::sync_channel(1);
        // The result channel also reports a reader that exits without sending.
        // It avoids JoinHandle's dynamically typed panic payload and puts a
        // deadline around shutdown, including unexpected reader stalls.
        thread::Builder::new()
            .name("corpus-stderr".into())
            .spawn(move || {
                let result = stderr_tail(pipe, &reader_stop);
                let _ = finished.send(result);
            })?;
        Ok(Self { stop, done })
    }

    fn finish(self) -> io::Result<Vec<u8>> {
        self.stop.store(true, Ordering::Release);
        match self.done.recv_timeout(Duration::from_secs(1)) {
            Ok(result) => result,
            Err(RecvTimeoutError::Disconnected) => {
                Err(io::Error::other("stderr reader exited without a result"))
            }
            Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
                ErrorKind::TimedOut,
                "stderr reader did not stop before its deadline",
            )),
        }
    }
}

impl Drop for StderrDrain {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn stderr_tail(mut pipe: impl Read + AsFd, stop: &AtomicBool) -> io::Result<Vec<u8>> {
    const MAX: usize = 4096;
    let mut buf = [0; MAX];
    let mut tail = Vec::new();
    let mut final_reads = 0;
    loop {
        let stopping = stop.load(Ordering::Acquire);
        // A descendant may retain or continuously write stderr after the worker
        // exits. Bound this final drain as well as the amount of retained data.
        if stopping && final_reads >= 16 {
            return Ok(tail);
        }
        let timeout = Timespec::try_from(if stopping {
            Duration::ZERO
        } else {
            Duration::from_millis(25)
        })
        .expect("small poll timeout");
        let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) if stopping => return Ok(tail),
            Ok(0) => continue,
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let n = match pipe.read(&mut buf) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(tail);
        }
        final_reads += usize::from(stopping);
        let discard = (tail.len() + n).saturating_sub(MAX);
        tail.drain(..discard);
        tail.extend_from_slice(&buf[..n]);
    }
}

#[cfg(test)]
mod tests;

fn failure_kind(error: ErrorKind, stderr: &str) -> &'static str {
    match error {
        ErrorKind::TimedOut => "timeout",
        ErrorKind::InvalidData => "worker_protocol",
        _ if (stderr.contains("memory allocation of ") && stderr.contains("bytes failed"))
            || stderr.to_ascii_lowercase().contains("out of memory")
            || stderr.contains("std::bad_alloc")
            || stderr.contains("Cannot allocate memory") =>
        {
            "memory_error"
        }
        _ if stderr.contains("has overflowed its stack")
            || stderr.to_ascii_lowercase().contains("stack overflow") =>
        {
            "worker_stack_overflow"
        }
        _ if stderr.contains("panicked at") || stderr.contains("PANIC at") => "worker_panic",
        _ => "worker_exit",
    }
}

pub(super) struct Slot {
    config: WorkerConfig,
    memory_bytes: u64,
    setup: Vec<u8>,
    timeout: Duration,
    worker: Option<Worker>,
}

impl Slot {
    pub(super) fn new(
        config: &WorkerConfig,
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
        let mut setup = config.setup.clone();
        if config.protocol == Protocol::V1 {
            setup
                .as_object_mut()
                .ok_or_else(|| invalid("legacy worker setup must be an object"))?
                .insert("memory_bytes".into(), memory_bytes.into());
        }
        let setup = serde_json::to_vec(&setup)?;
        if setup.len() > wire::MAX_RESPONSE || wire::read_setup(&setup)?.0 != config.protocol {
            return Err(invalid("worker setup and selected protocol differ"));
        }
        let worker = Some(Worker::start(config, memory_bytes, &setup)?);
        Ok(Self {
            config: config.clone(),
            memory_bytes,
            setup,
            timeout,
            worker,
        })
    }

    /// A process/protocol error belongs to the runtime after readiness. Return
    /// its failure before restarting the slot for the following runtime.
    pub(super) fn run(&mut self, code: &[u8]) -> io::Result<Outcome> {
        if self.worker.is_none() {
            self.worker = Some(Worker::start(&self.config, self.memory_bytes, &self.setup)?);
        }
        let worker = self.worker.as_ref().expect("worker initialized");
        let error = match worker.exchange(self.config.protocol, code, self.timeout) {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        let mut worker = self.worker.take().expect("worker initialized");
        let (status, stderr, supervisor_requested_kill) = worker.stop()?;
        Ok(Outcome::Failed(json!({
            "kind": failure_kind(error.kind(), &stderr), "message": error.to_string(),
            "exit_code": status.code(), "signal": status.signal(),
            "supervisor_requested_kill": supervisor_requested_kill, "stderr_tail": stderr,
        })))
    }
}
