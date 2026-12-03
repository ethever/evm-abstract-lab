//! May-write envelopes preserve only observations outside every possible write.
//! Bounds describe the actual unsigned offset word, never unwrapped arithmetic.
use super::{AbstractValue, Address, Memory, U256, cost};
use std::collections::{BTreeMap, BTreeSet};

impl Memory {
    /// Structural quote for an additional write and its changed interval list.
    /// Value/key ownership and weak joins are reserved separately by recovery.
    pub fn write_work(&self) -> usize {
        self.work_size()
            .saturating_mul(cost::tree_work(self.words.len().saturating_add(1)).saturating_add(1))
            .saturating_mul(8)
    }

    /// One conditional word update visits the old keys and candidate starts,
    /// retaining shared expression handles instead of joining whole memories.
    pub(in crate::recover) fn weak_word_write_work(
        &self,
        addresses: &[Address],
        value: &AbstractValue,
        pointer: Option<&super::super::pointers::Addresses>,
    ) -> usize {
        let count = self.words.len().saturating_add(addresses.len());
        let key = self
            .words
            .keys()
            .chain(addresses)
            .map(Address::work_size)
            .max()
            .unwrap_or(1);
        self.write_work()
            .saturating_add(
                count
                    .saturating_mul(addresses.len())
                    .saturating_mul(key.saturating_mul(4).saturating_add(32)),
            )
            .saturating_add(count.saturating_mul(cost::key_lookup_work(count, key)))
            .saturating_add(self.words.values().fold(0usize, |work, value| {
                work.saturating_add(value.clone_work())
            }))
            .saturating_add(
                addresses.len().saturating_mul(
                    value
                        .clone_work()
                        .saturating_add(pointer.map_or(0, |pointer| pointer.work()))
                        .saturating_add(16),
                ),
            )
    }

    /// Exactly one candidate start is written. A word survives only when every
    /// alternative either leaves it disjoint or replaces that same whole word.
    /// Partial overlaps lose the word observation, and the byte backing forgets
    /// only bytes that some alternative may write. Pristine zeros are read from
    /// the pre-write snapshot before installing the may-write footprint.
    pub(in crate::recover) fn weak_write_word(
        &mut self,
        addresses: &[Address],
        bounds: (U256, U256),
        value: &AbstractValue,
        pointer: Option<&super::super::pointers::Addresses>,
        mut join: impl FnMut(&AbstractValue, &AbstractValue) -> Option<AbstractValue>,
    ) -> Option<()> {
        if addresses.is_empty() {
            return Some(());
        }
        let end = bounds.1.checked_add(U256::from(32));
        let effect = |key: &Address| {
            let range = match key {
                Address::Exact(word) => Some((*word, *word)),
                Address::Expression(..) => self.word_bounds.get(key).copied(),
            };
            let outside = range.is_some_and(|(lower, upper)| {
                upper
                    .checked_add(U256::from(32))
                    .is_some_and(|end| end <= bounds.0)
                    || end.is_some_and(|end| end <= lower)
            });
            let mut written = false;
            for address in addresses {
                if key == address {
                    written = true;
                } else if !outside && !key.disjoint_from_write(address, 32) {
                    return None;
                }
            }
            Some(written)
        };
        let mut words = BTreeMap::new();
        let mut written = BTreeSet::new();
        for (key, old) in self.words.iter() {
            let Some(replaced) = effect(key) else {
                continue;
            };
            let next = if replaced {
                written.insert(key.clone());
                join(old, value)?
            } else {
                old.clone()
            };
            words.insert(key.clone(), next);
        }
        for key in addresses {
            if self.words.contains_key(key) || !self.untouched(key) || effect(key) != Some(true) {
                continue;
            }
            let zero = AbstractValue::constant(U256::ZERO);
            words.insert(key.clone(), join(&zero, value)?);
            written.insert(key.clone());
        }
        let mut updated = self.clone();
        updated.word_bounds.retain(|key, range| {
            if !words.contains_key(key) {
                return false;
            }
            if written.contains(key) {
                if bounds == (U256::ZERO, U256::MAX) {
                    return false;
                }
                range.0 = range.0.min(bounds.0);
                range.1 = range.1.max(bounds.1);
            }
            true
        });
        updated.pointer_words.retain(|key, old| {
            words.contains_key(key) && (!written.contains(key) || pointer == Some(old))
        });
        updated.words.replace(words);
        let concrete: Option<Vec<_>> = addresses
            .iter()
            .map(|address| {
                let start = address.offset()?;
                Some((start, start.checked_add(32)?))
            })
            .collect();
        if let Some(ranges) = concrete {
            for (start, end) in ranges {
                updated.bytes.invalidate(start, end);
                updated.mark_written(start, end);
            }
        } else {
            updated.bytes.retain_outside(bounds.0, end);
            if let Some((start, end)) = u64::try_from(bounds.0)
                .ok()
                .zip(end.and_then(|end| u64::try_from(end).ok()))
            {
                updated.mark_written(start, end);
            } else {
                updated.zero = false;
                updated.written.clear();
            }
        }
        *self = updated;
        Some(())
    }

    /// A range summarizes possible starts; it does not strongly update every
    /// point in the hull. Only a trusted exact address can create a new word.
    /// Unknown widths or overflowing endpoints provide no upper exclusion.
    pub fn write_envelope(
        &mut self,
        address: Option<Address>,
        bounds: (U256, U256),
        width: Option<u64>,
        value: Option<AbstractValue>,
    ) {
        self.write_relative_envelope(address, bounds, width, value, None);
    }
    pub(in crate::recover) fn write_relative_envelope(
        &mut self,
        address: Option<Address>,
        bounds: (U256, U256),
        width: Option<u64>,
        value: Option<AbstractValue>,
        relative: Option<&super::super::pointers::Relative>,
    ) {
        if width == Some(0) {
            return;
        }
        let (lower, upper) = bounds;
        let end = width.and_then(|size| upper.checked_add(U256::from(size)));
        // Static byte fragments use the same may-write exclusion as words.
        self.bytes.retain_outside(lower, end);
        self.retain_disjoint_words(address.as_ref(), lower, end, width, relative);
        if let Some((start, end)) = u64::try_from(lower)
            .ok()
            .zip(end.and_then(|end| u64::try_from(end).ok()))
        {
            self.mark_written(start, end);
        } else {
            self.zero = false;
            self.written.clear();
        }
        if width == Some(32)
            && let (Some(address), Some(value)) = (address, value)
        {
            self.remember_word(address, bounds, value);
        }
    }
}

#[cfg(test)]
mod tests;
