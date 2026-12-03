//! Immutable byte fragments, with alternatives correlated across each fragment.
//! Code views retain offsets rather than allocating the copied memory range.
use super::{AbstractValue, Memory, U256, cost};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Code(U256),
    Word { value: U256, offset: u8 },
    Repeated { value: U256, offset: u8 },
    Zero,
}
impl Source {
    fn shifted(&self, distance: u64) -> Self {
        match self {
            Self::Code(offset) => offset
                .checked_add(U256::from(distance))
                .map_or(Self::Zero, Self::Code),
            Self::Word { value, offset } => u8::try_from(distance)
                .ok()
                .and_then(|distance| offset.checked_add(distance))
                .filter(|offset| *offset < 32)
                .map_or(Self::Zero, |offset| Self::Word {
                    value: *value,
                    offset,
                }),
            Self::Repeated { value, offset } => Self::Repeated {
                value: *value,
                offset: ((u64::from(*offset) + distance % 32) % 32) as u8,
            },
            Self::Zero => Self::Zero,
        }
    }
    fn byte(&self, distance: u64, code: &[u8]) -> u8 {
        match self.shifted(distance) {
            Self::Code(offset) => usize::try_from(offset)
                .ok()
                .and_then(|offset| code.get(offset))
                .copied()
                .unwrap_or(0),
            Self::Word { value, offset } | Self::Repeated { value, offset } => {
                value.to_be_bytes::<32>()[usize::from(offset)]
            }
            Self::Zero => 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fragment {
    end: u64,
    sources: Vec<Source>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct StaticBytes {
    ranges: BTreeMap<u64, Fragment>,
}
impl StaticBytes {
    pub(super) fn clear(&mut self) {
        self.ranges.clear();
    }
    pub(super) fn invalidate(&mut self, start: u64, end: u64) {
        let mut retained = BTreeMap::new();
        for (old_start, fragment) in std::mem::take(&mut self.ranges) {
            if fragment.end <= start || end <= old_start {
                retained.insert(old_start, fragment);
                continue;
            }
            if old_start < start {
                retained.insert(
                    old_start,
                    Fragment {
                        end: start,
                        sources: fragment.sources.clone(),
                    },
                );
            }
            if end < fragment.end {
                retained.insert(
                    end,
                    Fragment {
                        end: fragment.end,
                        sources: fragment
                            .sources
                            .iter()
                            .map(|source| source.shifted(end - old_start))
                            .collect(),
                    },
                );
            }
        }
        self.ranges = retained;
    }
    pub(super) fn retain_outside(&mut self, lower: U256, end: Option<U256>) {
        self.ranges.retain(|start, fragment| {
            U256::from(fragment.end) <= lower || end.is_some_and(|end| end <= U256::from(*start))
        });
    }
    pub(super) fn write_word(&mut self, start: u64, end: u64, value: &AbstractValue) {
        let width = end - start;
        if !matches!(width, 1 | 32) {
            return;
        }
        let Some(values) = value.constants().filter(|values| !values.is_empty()) else {
            return;
        };
        self.ranges.insert(
            start,
            Fragment {
                end,
                sources: values
                    .iter()
                    .map(|value| Source::Word {
                        value: *value,
                        offset: if width == 1 { 31 } else { 0 },
                    })
                    .collect(),
            },
        );
    }
    pub(super) fn merge(&mut self, other: &Self) {
        // Different partitions or write histories can still denote equal
        // bytes. Dropping their optional observation is a safe upper bound.
        self.ranges.retain(|start, fragment| {
            other
                .ranges
                .get(start)
                .is_some_and(|other| other == fragment)
        });
    }
    pub(super) fn merge_work(&self, other: &Self) -> usize {
        self.work_size()
            .saturating_add(other.work_size())
            .saturating_mul(
                cost::tree_work(self.ranges.len().saturating_add(other.ranges.len())) + 1,
            )
            .saturating_mul(8)
    }
    pub(super) fn work_size(&self) -> usize {
        self.ranges.values().fold(1usize, |work, fragment| {
            work.saturating_add(fragment.sources.len().saturating_mul(4))
                .saturating_add(2)
        })
    }
}

impl Memory {
    /// Copy from the pre-write snapshot. Only complete known fragments or
    /// pristine zero backing become destination facts; unknown holes stay holes.
    pub fn copy_from(&mut self, previous: &Self, destination: u64, source: u64, width: u64) {
        let Some(end) = source.checked_add(width) else {
            return;
        };
        let mut cursor = source;
        while cursor < end {
            let fragment = previous
                .bytes
                .ranges
                .range(..=cursor)
                .next_back()
                .filter(|(_, fragment)| cursor < fragment.end);
            let start = destination + (cursor - source);
            let (stop, sources) = if let Some((&origin, fragment)) = fragment {
                (
                    end.min(fragment.end),
                    Some(
                        fragment
                            .sources
                            .iter()
                            .map(|source| source.shifted(cursor - origin))
                            .collect(),
                    ),
                )
            } else {
                let stop = previous
                    .bytes
                    .ranges
                    .range(cursor..)
                    .next()
                    .map_or(end, |(next, _)| end.min(*next));
                (
                    stop,
                    previous
                        .untouched_range(cursor, stop)
                        .then(|| vec![Source::Zero]),
                )
            };
            if let Some(sources) = sources {
                self.bytes.ranges.insert(
                    start,
                    Fragment {
                        end: destination + (stop - source),
                        sources,
                    },
                );
            }
            cursor = stop;
        }
        for (address, value) in previous.words.iter() {
            if let super::Address::Exact(start) = address
                && let Ok(start) = u64::try_from(*start)
                && start >= source
                && start
                    .checked_add(32)
                    .is_some_and(|word_end| word_end <= end)
            {
                self.words.insert(
                    super::Address::Exact(U256::from(destination + (start - source))),
                    value.clone(),
                );
            }
        }
    }
    pub fn has_code_source(&self, start: u64) -> bool {
        start.checked_add(32).is_some_and(|end| {
            self.bytes.ranges.range(..end).any(|(_, fragment)| {
                start < fragment.end
                    && fragment
                        .sources
                        .iter()
                        .any(|source| matches!(source, Source::Code(_)))
            })
        })
    }
    /// A verified counted loop wrote the same full word at every aligned
    /// position relative to start. Keep one fragment independently of length.
    pub(in crate::recover) fn fill_words(&mut self, start: u64, end: u64, value: U256) {
        self.write(
            Some(super::Address::Exact(U256::from(start))),
            end - start,
            None,
        );
        self.bytes.ranges.insert(
            start,
            Fragment {
                end,
                sources: vec![Source::Repeated { value, offset: 0 }],
            },
        );
        let rounded = (U256::from(end) + U256::from(31)) & !U256::from(31);
        self.active_size = self.active_size.map(|n| n.max(rounded));
    }
    pub fn has_static_bytes(&self) -> bool {
        !self.bytes.ranges.is_empty()
    }
    /// Install a proved code view after the ordinary may-write invalidation.
    /// Every source in this complete cover is retained as one coherent choice.
    pub fn write_code(&mut self, start: u64, width: u64, sources: Vec<U256>) {
        let Some(end) = start.checked_add(width).filter(|_| width != 0) else {
            return;
        };
        if sources.is_empty() {
            return;
        }
        self.bytes.ranges.insert(
            start,
            Fragment {
                end,
                sources: sources.into_iter().map(Source::Code).collect(),
            },
        );
    }

    /// Enumeration is optional and bounded independently of copy length. The
    /// caller reserves this quote before reading or constructing any values.
    pub fn static_read_work(&self, limit: usize) -> usize {
        self.bytes
            .work_size()
            .saturating_add(self.written.len())
            .saturating_add(limit.saturating_mul(32))
            .saturating_mul(64)
    }
    /// Metadata-only quote selection. The caller funds this interval traversal
    /// before reserving byte reconstruction and native literal factories.
    pub fn static_variant_count(&self, start: u64, limit: usize) -> Option<usize> {
        let end = start.checked_add(32)?;
        let mut cursor = start;
        let mut count = 1usize;
        while cursor < end {
            let fragment = self
                .bytes
                .ranges
                .range(..=cursor)
                .next_back()
                .filter(|(_, fragment)| cursor < fragment.end);
            if let Some((_, fragment)) = fragment {
                count = count
                    .checked_mul(fragment.sources.len())
                    .filter(|count| *count <= limit)?;
                cursor = end.min(fragment.end);
            } else {
                let stop = self
                    .bytes
                    .ranges
                    .range(cursor..)
                    .next()
                    .map_or(end, |(next, _)| end.min(*next));
                if !self.untouched_range(cursor, stop) {
                    return None;
                }
                cursor = stop;
            }
        }
        Some(count)
    }
    pub fn read_static(&self, start: u64, code: &[u8], limit: usize) -> Option<Vec<U256>> {
        let end = start.checked_add(32)?;
        let mut cursor = start;
        let mut values = vec![[0_u8; 32]];
        while cursor < end {
            let fragment = self
                .bytes
                .ranges
                .range(..=cursor)
                .next_back()
                .filter(|(_, fragment)| cursor < fragment.end);
            if let Some((&origin, fragment)) = fragment {
                if values.len().saturating_mul(fragment.sources.len()) > limit {
                    return None;
                }
                let stop = end.min(fragment.end);
                let mut next = Vec::new();
                for value in values {
                    for source in &fragment.sources {
                        let mut candidate = value;
                        for byte in cursor..stop {
                            candidate[usize::try_from(byte - start).ok()?] =
                                source.byte(byte - origin, code);
                        }
                        next.push(candidate);
                    }
                }
                values = next;
                cursor = stop;
            } else {
                let stop = self
                    .bytes
                    .ranges
                    .range(cursor..)
                    .next()
                    .map_or(end, |(next, _)| end.min(*next));
                if !self.untouched_range(cursor, stop) {
                    return None;
                }
                cursor = stop;
            }
        }
        let mut values: Vec<_> = values.into_iter().map(U256::from_be_bytes).collect();
        values.sort_unstable();
        values.dedup();
        Some(values)
    }
}
