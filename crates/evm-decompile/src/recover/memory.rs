//! Paid memory writes retain finite alternatives before losing their correlation.
//! Each concrete alternative starts from the same input snapshot. Their merge
//! is a weak update, not a sequence of strong writes to every possible address.
use super::{
    Recovery,
    covers::Cover,
    state::{AbstractValue, Address, Cell, Memory},
};
use crate::{Progress, U256};
use analysis_kernel::cost;

impl<P: FnMut(Progress)> Recovery<'_, P> {
    /// Enumerate a bounded observation region, collapsing the proved all-zero
    /// tail to one representative. Open word domains retain the normal unknown
    /// path instead of initiating a whole-code or whole-memory search.
    pub(super) fn bounded_observation_offsets(
        &mut self,
        value: &AbstractValue,
        zero_after: Option<U256>,
    ) -> Option<Option<Vec<U256>>> {
        let (lower, upper) = value.interval().unsigned_bounds();
        if let Some(zero) = zero_after
            && lower >= zero
        {
            return self.owner.pay(8).then(|| Some(vec![zero]));
        }
        if u64::try_from(upper).is_err() {
            return Some(None);
        }
        let tail = zero_after.filter(|zero| upper >= *zero);
        let scan_upper = tail.map_or(upper, |zero| zero.saturating_sub(U256::ONE));
        let Some(count) = scan_upper
            .checked_sub(lower)
            .and_then(|distance| usize::try_from(distance).ok())
            .and_then(|distance| distance.checked_add(1))
            .filter(|count| *count <= self.program.byte_len())
        else {
            return Some(None);
        };
        if !self.owner.pay(
            count
                .saturating_mul(value.work_size().saturating_add(8))
                .saturating_add(8),
        ) {
            return None;
        }
        let mut offsets: Vec<_> = (0..count)
            .map(|index| lower + U256::from(index))
            .filter(|candidate| value.numeric().contains(*candidate))
            .collect();
        if let Some(tail) = tail {
            offsets.push(tail);
        }
        Some((!offsets.is_empty()).then_some(offsets))
    }
    /// Allocation follows accesses, independently of byte/value observations.
    /// These facts describe successful continuations; exceptional execution
    /// still retains the original operation and its ordered memory effect.
    pub(super) fn expand_memory(
        &mut self,
        memory: &mut Memory,
        opcode: u8,
        args: &[Cell],
    ) -> Option<()> {
        let ranges: &[(usize, Option<usize>, u64)] = match opcode {
            0x51 | 0x52 => &[(0, None, 32)],
            0x53 => &[(0, None, 1)],
            0x20 | 0xa0..=0xa4 | 0xf0 | 0xf5 | 0xf3 | 0xfd => {
                if matches!(opcode, 0xf0 | 0xf5) {
                    &[(1, Some(2), 0)]
                } else {
                    &[(0, Some(1), 0)]
                }
            }
            0x37 | 0x39 | 0x3e => &[(0, Some(2), 0)],
            0x3c => &[(1, Some(3), 0)],
            0x5e => &[(0, Some(2), 0), (1, Some(2), 0)],
            0xf1 | 0xf2 => &[(3, Some(4), 0), (5, Some(6), 0)],
            0xf4 | 0xfa => &[(2, Some(3), 0), (4, Some(5), 0)],
            _ => &[],
        };
        let queries = ranges.iter().fold(0usize, |work, (offset, width, _)| {
            work.saturating_add(args[*offset].abstract_value.singleton_work())
                .saturating_add(
                    width.map_or(0, |index| args[index].abstract_value.singleton_work()),
                )
                .saturating_add(16)
        });
        if !self.owner.pay(queries) {
            return None;
        }
        for &(offset, width, constant) in ranges {
            let width = width.map_or(Some(U256::from(constant)), |index| {
                args[index].abstract_value.singleton()
            });
            if width == Some(U256::ZERO) {
                continue;
            }
            let end = args[offset]
                .abstract_value
                .singleton()
                .zip(width)
                .and_then(|(offset, width)| offset.checked_add(width))
                .and_then(|end| end.checked_add(U256::from(31)))
                .map(|end| end & !U256::from(31));
            memory.active_size = memory.active_size.zip(end).map(|(old, end)| old.max(end));
        }
        Some(())
    }

    pub(super) fn copy_code_memory(
        &mut self,
        memory: &mut Memory,
        offset: &AbstractValue,
        source: &AbstractValue,
        source_cover: Option<&Cover>,
        width: Option<u64>,
    ) -> Option<()> {
        self.write_memory(memory, offset, width, None)?;
        if width == Some(0) {
            return Some(());
        }
        if !self.owner.pay(
            source
                .singleton_work()
                .saturating_add(offset.singleton_work()),
        ) {
            return None;
        }
        let Some((offset, width)) = offset
            .singleton()
            .and_then(|offset| u64::try_from(offset).ok())
            .zip(width)
            .filter(|(offset, width)| offset.checked_add(*width).is_some())
        else {
            return Some(());
        };
        let sources = if let Some(sources) = source_cover {
            if !self.owner.pay(
                sources
                    .len()
                    .saturating_mul(source.work_size().saturating_add(8)),
            ) {
                return None;
            }
            sources
                .iter()
                .copied()
                .filter(|candidate| source.numeric().contains(*candidate))
                .collect()
        } else if let Some(source) = source.singleton() {
            vec![source]
        } else if let Some(sources) = source.constants() {
            if !self.owner.pay(sources.len().saturating_mul(4)) {
                return None;
            }
            sources.iter().copied().collect()
        } else {
            // Immutable code provides a finite observation domain independent
            // of the numeric lattice's retained-value capacity. Never retain a
            // finite prefix of a wider/open source interval.
            let Some(sources) = self
                .bounded_observation_offsets(source, Some(U256::from(self.program.byte_len())))?
            else {
                return Some(());
            };
            sources
        };
        memory.write_code(offset, width, sources);
        self.owner.pay(0).then_some(())
    }
    /// The instruction reservation funds one query/write/value clone. Finite
    /// alternatives and merge factories have separate reservations below.
    pub(super) fn write_memory(
        &mut self,
        memory: &mut Memory,
        offset: &AbstractValue,
        width: Option<u64>,
        value: Option<&AbstractValue>,
    ) -> Option<()> {
        if width == Some(0) {
            return self.owner.pay(0).then_some(());
        }
        let address = Address::of(offset);
        if let (Some(Address::Exact(_)), Some(width)) = (&address, width) {
            memory.write(address, width, value.cloned());
            return self.owner.pay(0).then_some(());
        }
        let Some(candidates) = offset.constants().filter(|set| !set.is_empty()) else {
            if !self.owner.pay(memory.write_work()) {
                return None;
            }
            memory.write_envelope(
                address,
                offset.interval().unsigned_bounds(),
                width,
                value.cloned(),
            );
            return self.owner.pay(0).then_some(());
        };
        let count = candidates.len();
        let clones = memory.work_size().saturating_mul(4).saturating_mul(count);
        let additional = count.saturating_sub(1).saturating_mul(
            memory
                .write_work()
                .saturating_add(value.map_or(0, AbstractValue::clone_work)),
        );
        if !self
            .owner
            .pay(count.saturating_add(clones).saturating_add(additional))
        {
            return None;
        }
        let mut joined: Option<Memory> = None;
        for candidate in candidates {
            if !self.owner.pay(0) {
                return None;
            }
            let mut branch = memory.clone();
            let exact = Some(Address::Exact(*candidate));
            if let Some(width) = width {
                branch.write(exact, width, value.cloned());
            } else {
                branch.write_envelope(exact, (*candidate, *candidate), None, None);
            }
            joined = Some(if let Some(mut previous) = joined {
                let factories = previous
                    .words
                    .len()
                    .saturating_add(branch.words.len())
                    .saturating_mul(2)
                    .saturating_mul(self.algebra.literal_quote_work(U256::ZERO));
                if !self
                    .owner
                    .pay(previous.merge_work(&branch).saturating_add(factories))
                {
                    return None;
                }
                previous.merge(&branch, |left, right| self.join_value(left, right, false))?;
                previous
            } else {
                branch
            });
        }
        let mut joined = joined?;
        // Even when its numeric cover has several addresses, a trusted symbolic
        // store is exactly known to a later load of that same immutable address.
        if width == Some(32)
            && let (Some(address @ Address::Expression(_)), Some(value)) = (address, value)
        {
            if !self.owner.pay(
                cost::key_insert_work(joined.words.len(), offset.work_size(), 0)
                    .saturating_add(value.clone_work()),
            ) {
                return None;
            }
            joined.words.insert(address, value.clone());
        }
        if !self.owner.pay(0) {
            return None;
        }
        *memory = joined;
        Some(())
    }
}
