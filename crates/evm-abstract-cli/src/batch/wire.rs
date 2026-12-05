//! One length-prefixed binary request per runtime, one zero-length success
//! or JSON failure frame per response. A partial frame is never a clean EOF.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    io::{self, ErrorKind, IoSlice, Read, Write},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

pub(super) const READY: &[u8; 8] = b"EVMBAT01";
pub(super) const MAX_RESPONSE: usize = 1 << 20;

pub(super) fn write_frame(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let size = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "batch frame exceeds u32"))?;
    let header = size.to_le_bytes();
    // A single writev in the common case, even for a non-empty runtime.
    let mut slices = [IoSlice::new(&header), IoSlice::new(bytes)];
    let mut remaining = &mut slices[..];
    while !remaining.is_empty() {
        match writer.write_vectored(remaining) {
            Ok(0) => return Err(io::Error::from(ErrorKind::WriteZero)),
            Ok(n) => IoSlice::advance_slices(&mut remaining, n),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(super) fn read_frame(
    reader: &mut impl Read,
    bytes: &mut Vec<u8>,
    limit: usize,
) -> io::Result<bool> {
    let mut header = [0; 4];
    loop {
        match reader.read(&mut header) {
            Ok(0) => return Ok(false),
            Ok(n) => {
                reader.read_exact(&mut header[n..])?;
                break;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_le_bytes(header) as usize;
    if len > limit {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "oversized batch frame",
        ));
    }
    bytes.resize(len, 0);
    reader.read_exact(bytes)?;
    Ok(true)
}

/// The same monotonic deadline covers partial writes and reads. A child that
/// stops before reading a request is subject to the same bound as a busy engine.
pub(super) struct Deadline<'a> {
    socket: &'a UnixStream,
    end: Instant,
}

impl<'a> Deadline<'a> {
    pub(super) fn new(socket: &'a UnixStream, duration: Duration) -> io::Result<Self> {
        let end = Instant::now().checked_add(duration).ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "worker timeout out of range")
        })?;
        Ok(Self { socket, end })
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.end
            .checked_duration_since(Instant::now())
            .ok_or_else(|| io::Error::new(ErrorKind::TimedOut, "worker deadline exceeded"))
    }

    fn retry<T>(
        &self,
        events: PollFlags,
        mut op: impl FnMut(&UnixStream) -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            let remaining = self.remaining()?;
            match op(self.socket) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                result => return result,
            }
            let mut fds = [PollFd::new(self.socket, events)];
            let ts = Timespec::try_from(remaining).map_err(|_| {
                io::Error::new(ErrorKind::InvalidInput, "worker timeout out of range")
            })?;
            match poll(&mut fds, Some(&ts)) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "worker deadline exceeded",
                    ));
                }
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl Read for Deadline<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.retry(PollFlags::IN, |mut socket| socket.read(bytes))
    }
}
impl Write for Deadline<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.retry(PollFlags::OUT, |mut socket| socket.write(bytes))
    }
    fn write_vectored(&mut self, bytes: &[IoSlice<'_>]) -> io::Result<usize> {
        self.retry(PollFlags::OUT, |mut socket| socket.write_vectored(bytes))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
}
