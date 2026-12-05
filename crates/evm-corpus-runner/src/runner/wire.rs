//! Versioned binary framing shared with engine adapters. Runtime bytes are never
//! interpreted here. A partial frame is an error, rather than a clean EOF.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde::{Deserialize, Serialize, de};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt,
    io::{self, ErrorKind, IoSlice, Read, Write},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

/// Raw readiness bytes for the original Rust decompiler worker.
pub const READY_V1: &[u8; 8] = b"EVMBAT01";
/// Raw readiness bytes for the engine-independent metrics protocol.
pub const READY_V2: &[u8; 8] = b"EVMBAT02";
/// Maximum setup or result payload accepted by the supervisor, in bytes.
pub const MAX_RESPONSE: usize = 1 << 20;

/// V1 retains the original empty-success/raw-failure exchange. V2 always sends
/// a JSON result and carries additive engine metrics for completed runtimes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// Original setup object, empty completed frame, or raw failure object.
    V1,
    /// Versioned setup and a completed/failed JSON envelope for every runtime.
    V2,
}

impl Protocol {
    /// Stable report label describing what a completed runtime means.
    pub fn acceptance(self) -> &'static str {
        match self {
            Self::V1 => "target-proof",
            Self::V2 => "worker-completed",
        }
    }

    /// Readiness marker, written directly without a frame header.
    pub fn ready(self) -> &'static [u8; 8] {
        match self {
            Self::V1 => READY_V1,
            Self::V2 => READY_V2,
        }
    }
}

/// Engine-defined counters summed across completed runtimes with overflow checks.
pub type Metrics = BTreeMap<String, u64>;

/// Successful analysis can still report residuals through metrics. Such a
/// runtime stays completed and is not retried as a process/analysis failure.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// Analysis completed, including any residuals described by its counters.
    Completed(Metrics),
    /// Engine or process failure with a nonempty string `reason.kind`.
    Failed(Value),
}

impl Serialize for Outcome {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(tag = "status", rename_all = "snake_case")]
        enum Reply<'a> {
            Completed { metrics: &'a Metrics },
            Failed { reason: &'a Value },
        }
        match self {
            Self::Completed(metrics) => Reply::Completed { metrics }.serialize(serializer),
            Self::Failed(reason) => Reply::Failed { reason }.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Outcome {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = UniqueValue::deserialize(deserializer)?.0;
        decode_outcome(value).map_err(de::Error::custom)
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

pub(crate) fn validate_reason(reason: &Value) -> io::Result<()> {
    if !reason.is_object() || !reason["kind"].as_str().is_some_and(|kind| !kind.is_empty()) {
        return Err(invalid(
            "worker failure requires a nonempty reason.kind string",
        ));
    }
    Ok(())
}

fn decode_outcome(value: Value) -> io::Result<Outcome> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid("worker result must be an object"))?;
    if object.len() != 2 {
        return Err(invalid("worker result has missing or unexpected fields"));
    }
    match object.get("status").and_then(Value::as_str) {
        Some("completed") => {
            let values = object
                .get("metrics")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid("completed worker result requires metrics"))?;
            let metrics = values
                .iter()
                .map(|(key, value)| {
                    let count = value
                        .as_u64()
                        .ok_or_else(|| invalid("worker metrics must be u64 integers"))?;
                    Ok((key.clone(), count))
                })
                .collect::<io::Result<_>>()?;
            Ok(Outcome::Completed(metrics))
        }
        Some("failed") => {
            let reason = object
                .get("reason")
                .ok_or_else(|| invalid("failed worker result requires reason"))?;
            validate_reason(reason)?;
            Ok(Outcome::Failed(reason.clone()))
        }
        _ => Err(invalid("worker result has unknown status")),
    }
}

/// Merge atomically: overflow leaves the destination unchanged.
pub fn merge_metrics(total: &mut Metrics, other: &Metrics) -> io::Result<()> {
    for (key, count) in other {
        if total
            .get(key)
            .copied()
            .unwrap_or_default()
            .checked_add(*count)
            .is_none()
        {
            return Err(invalid(format!("metric count overflow: {key}")));
        }
    }
    for (key, count) in other {
        *total.entry(key.clone()).or_default() += count;
    }
    Ok(())
}

/// Decode a result frame's payload and reject duplicate or malformed JSON.
pub fn read_reply(protocol: Protocol, bytes: &[u8]) -> io::Result<Outcome> {
    match protocol {
        Protocol::V1 if bytes.is_empty() => Ok(Outcome::Completed(Metrics::new())),
        Protocol::V1 => {
            let reason = parse_json(bytes)?;
            validate_reason(&reason)?;
            Ok(Outcome::Failed(reason))
        }
        Protocol::V2 => serde_json::from_slice(bytes).map_err(|error| invalid(error.to_string())),
    }
}

/// Encode one length-prefixed result in the selected profile; does not flush.
pub fn write_reply(
    writer: &mut impl Write,
    protocol: Protocol,
    result: &Outcome,
) -> io::Result<()> {
    if let Outcome::Failed(reason) = result {
        validate_reason(reason)?;
    }
    match (protocol, result) {
        (Protocol::V1, Outcome::Completed(_)) => write_frame(writer, &[]),
        (Protocol::V1, Outcome::Failed(reason)) => {
            write_frame(writer, &serde_json::to_vec(reason)?)
        }
        (Protocol::V2, result) => write_frame(writer, &serde_json::to_vec(result)?),
    }
}

pub(crate) fn read_setup(bytes: &[u8]) -> io::Result<(Protocol, Value)> {
    let value = parse_json(bytes)?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid("worker setup must be an object"))?;
    if let Some(version) = object.get("protocol") {
        if version.as_u64() != Some(2) || object.len() != 2 {
            return Err(invalid("incompatible worker setup protocol"));
        }
        let options = object
            .get("options")
            .filter(|options| options.is_object())
            .ok_or_else(|| invalid("worker setup requires an options object"))?;
        Ok((Protocol::V2, options.clone()))
    } else {
        Ok((Protocol::V1, value))
    }
}

/// JSON map duplicates are ambiguous in a protocol and in persisted accounting.
/// Check every nesting level before a typed decoder can discard overwritten keys.
pub(crate) fn parse_json(bytes: &[u8]) -> io::Result<Value> {
    serde_json::from_slice::<UniqueValue>(bytes)
        .map(|value| value.0)
        .map_err(|error| invalid(error.to_string()))
}

struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = UniqueValue;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON without duplicate object keys")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                self.visit_unit()
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = sequence.next_element::<UniqueValue>()? {
                    values.push(value.0);
                }
                Ok(UniqueValue(Value::Array(values)))
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some((key, value)) = map.next_entry::<String, UniqueValue>()? {
                    if values.insert(key.clone(), value.0).is_some() {
                        return Err(de::Error::custom(format!("duplicate JSON field: {key}")));
                    }
                }
                Ok(UniqueValue(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// Write a u32 little-endian length followed by the unmodified payload.
pub fn write_frame(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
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

/// Reuse `bytes` for a bounded frame. Returns false only on EOF before a header;
/// truncated headers and payloads return `UnexpectedEof`.
pub fn read_frame(reader: &mut impl Read, bytes: &mut Vec<u8>, limit: usize) -> io::Result<bool> {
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
mod tests;
