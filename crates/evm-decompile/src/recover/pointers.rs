//! Memory addresses relative to a common immutable word. Numeric start bounds
//! and relative displacements are separate proofs: the latter preserve fields
//! of the same allocation even when the absolute envelopes overlap.
use super::{
    Recovery,
    covers::Observation,
    state::{AbstractValue, Address, Cell, Memory, State},
};
use crate::{Progress, U256};
use evm_domain::symbolic::ExprId;
use std::{collections::BTreeSet, rc::Rc};
type Range = (U256, U256);
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Relative {
    base: ExprId,
    base_range: Range,
    delta: Range,
    // An empty vector means the interval is available without a finite cover.
    offsets: Vec<U256>,
}
pub(super) type Addresses = Rc<Relative>;
impl Relative {
    pub(super) fn work(&self) -> usize {
        self.base
            .work_size()
            .saturating_add(16)
            .saturating_add(self.offsets.len().saturating_mul(4))
    }
    pub(in crate::recover) fn single_key(&self) -> Option<Address> {
        let [one] = self.offsets.as_slice() else {
            return None;
        };
        Some(self.key(*one))
    }
    fn key(&self, k: U256) -> Address {
        if let Some(v) = self.base.as_constant() {
            Address::Exact(v.wrapping_add(k))
        } else {
            Address::Expression(self.base.clone(), k)
        }
    }
    fn from_value(v: &AbstractValue) -> Option<Addresses> {
        if let Some(w) = v.singleton() {
            return Some(Rc::new(Self {
                base: ExprId::constant(U256::ZERO),
                base_range: (U256::ZERO, U256::ZERO),
                delta: (w, w),
                offsets: vec![w],
            }));
        }
        let Address::Expression(base, k) = Address::expression(v.expression()?.clone()) else {
            return None;
        };
        let (lo, hi) = v.numeric().interval().unsigned_bounds();
        let base_range = lo
            .checked_sub(k)
            .map_or((U256::ZERO, U256::MAX), |a| (a, hi - k));
        Some(Rc::new(Self {
            base,
            base_range,
            delta: (k, k),
            offsets: vec![k],
        }))
    }
    pub(in crate::recover) fn absolute_range(&self) -> Option<Range> {
        Some((
            self.base_range.0.checked_add(self.delta.0)?,
            self.base_range.1.checked_add(self.delta.1)?,
        ))
    }
    /// A non-wrapping offset from the same root starts strictly after the old
    /// word. The length of the new write is immaterial for that direction.
    pub(in crate::recover) fn excludes(&self, old: &Address, width: Option<u64>) -> bool {
        let k = match old {
            Address::Expression(base, k) if *base == self.base => *k,
            Address::Exact(k) if self.base.as_constant() == Some(U256::ZERO) => *k,
            _ => return false,
        };
        if self.base_range.1.checked_add(k).is_none()
            || self.base_range.1.checked_add(self.delta.1).is_none()
        {
            return false;
        }
        k.checked_add(U256::from(32))
            .is_some_and(|end| end <= self.delta.0)
            || width
                .and_then(|w| self.delta.1.checked_add(U256::from(w)))
                .is_some_and(|end| end <= k)
    }
    fn union(left: &Self, right: &Self, cap: usize, widen: bool) -> Option<Self> {
        if left.base != right.base {
            return None;
        }
        let mut lo = left.delta.0.min(right.delta.0);
        let mut hi = left.delta.1.max(right.delta.1);
        let mut offsets = Vec::new();
        if !left.offsets.is_empty() && !right.offsets.is_empty() {
            let xs: BTreeSet<_> = left.offsets.iter().chain(&right.offsets).copied().collect();
            if xs.len() <= cap || xs.len() == left.offsets.len() {
                offsets = xs.into_iter().collect();
            }
        }
        if widen && offsets.is_empty() {
            if lo < left.delta.0 {
                lo = U256::ZERO;
            }
            if hi > left.delta.1 {
                hi = U256::MAX;
            }
        }
        Some(Self {
            base: left.base.clone(),
            base_range: (
                left.base_range.0.min(right.base_range.0),
                left.base_range.1.max(right.base_range.1),
            ),
            delta: (lo, hi),
            offsets,
        })
    }
}
impl<P: FnMut(Progress)> Recovery<'_, P> {
    pub(super) fn pointer_result(
        &mut self,
        op: u8,
        args: &[Cell],
        value: &AbstractValue,
        state: &State,
    ) -> Option<Option<Addresses>> {
        if op == 0x51 {
            if !self.owner.pay(
                value
                    .singleton_work()
                    .saturating_add(value.work_size())
                    .saturating_add(args[0].abstract_value.work_size())
                    .saturating_add(16),
            ) {
                return None;
            }
            let key = args[0]
                .addresses
                .as_ref()
                .and_then(|p| p.single_key())
                .or_else(|| Address::of(&args[0].abstract_value));
            if let Some(stored) = key.and_then(|key| state.memory.pointer_words.get(&key)) {
                return Some(Some(Rc::clone(stored)));
            }
            return Some(Relative::from_value(value));
        }
        if !matches!(op, 1 | 3) {
            return Some(None);
        }
        let (base, other) = match (&args[0].addresses, &args[1].addresses) {
            (Some(base), None) => (base, &args[1]),
            (None, Some(base)) if op == 1 => (base, &args[0]),
            (Some(a), Some(b))
                if op == 1 && a.base.as_constant().is_none() && b.base.as_constant().is_some() =>
            {
                (a, &args[1])
            }
            (Some(a), Some(b))
                if op == 1 && b.base.as_constant().is_none() && a.base.as_constant().is_some() =>
            {
                (b, &args[0])
            }
            _ => return Some(None),
        };
        let (lo, hi) = other.abstract_value.numeric().interval().unsigned_bounds();
        let range = if op == 1 {
            base.delta
                .0
                .checked_add(lo)
                .zip(base.delta.1.checked_add(hi))
        } else {
            base.delta
                .0
                .checked_sub(hi)
                .zip(base.delta.1.checked_sub(lo))
        };
        let Some(delta) = range else {
            return Some(None);
        };
        let mut offsets = vec![];
        if !base.offsets.is_empty() {
            let small = if let Some(c) =
                self.complete_cover(&other.abstract_value, other.cover.as_ref())?
            {
                Some(c.to_vec())
            } else {
                self.bounded_observation_offsets(&other.abstract_value, None)?
            };
            if let Some(shifts) = small {
                let n = base.offsets.len().saturating_mul(shifts.len());
                if n > 0 && n <= self.algebra.spec().fact_limit() {
                    if !self.owner.pay(
                        n.saturating_mul(analysis_kernel::cost::tree_work(n).saturating_add(6)),
                    ) {
                        return None;
                    }
                    let mut xs = BTreeSet::new();
                    for x in &base.offsets {
                        for y in &shifts {
                            xs.insert(if op == 1 {
                                x.wrapping_add(*y)
                            } else {
                                x.wrapping_sub(*y)
                            });
                        }
                    }
                    offsets = xs.into_iter().collect();
                }
            }
        }
        Some(Some(Rc::new(Relative {
            base: base.base.clone(),
            base_range: base.base_range,
            delta,
            offsets,
        })))
    }
    pub(super) fn join_pointers(
        &mut self,
        left: &Option<Addresses>,
        right: &Option<Addresses>,
        widen: bool,
    ) -> Option<Option<Addresses>> {
        let (Some(left), Some(right)) = (left, right) else {
            return Some(None);
        };
        if Rc::ptr_eq(left, right) {
            return Some(Some(Rc::clone(left)));
        }
        let n = left.offsets.len().saturating_add(right.offsets.len());
        if !self.owner.pay(
            left.work()
                .saturating_add(right.work())
                .saturating_mul(analysis_kernel::cost::tree_work(n).saturating_add(1)),
        ) {
            return None;
        }
        // A growing loop address follows the scalar widening capacity. Stable
        // complete covers can stay larger; acyclic table observations retain
        // their independently budgeted fact limit.
        let capacity = if widen {
            self.algebra.spec().capacity()
        } else {
            self.algebra.spec().fact_limit()
        };
        Some(Relative::union(left, right, capacity, widen).map(Rc::new))
    }
    pub(super) fn read_relative(
        &mut self,
        pointer: &Addresses,
        state: &State,
    ) -> Option<Option<Observation>> {
        if pointer.offsets.is_empty() {
            return Some(None);
        }
        // These reads consult only the word index. They do not scan written
        // ranges or static byte views. Exact keys compare in constant work;
        // symbolic keys reserve the worst comparison along any lookup path.
        let comparison = if pointer.base.as_constant().is_some() {
            8
        } else {
            if !self
                .owner
                .pay(state.memory.words.len().saturating_mul(8).saturating_add(8))
            {
                return None;
            }
            state.memory.words.keys().fold(8usize, |work, key| {
                let other = match key {
                    Address::Exact(_) => 8,
                    Address::Expression(base, _) => {
                        pointer.base.comparison_work(base).saturating_add(8)
                    }
                };
                work.max(other)
            })
        };
        let lookup = analysis_kernel::cost::key_lookup_work(state.memory.words.len(), comparison)
            .saturating_add(8);
        let mut value = None;
        let mut cover = None;
        for &offset in &pointer.offsets {
            if !self.owner.pay(lookup) {
                return None;
            }
            let Some(word) = state.memory.words.get(&pointer.key(offset)) else {
                return Some(None);
            };
            if let Some(old) = value {
                let next = self.join_value(&old, word, false)?;
                if next.constants().is_none() {
                    let l = self.complete_cover(&old, cover.as_ref())?;
                    let r = self.complete_cover(word, None)?;
                    cover = self.union_covers(l, r)?;
                } else {
                    cover = None;
                }
                value = Some(next);
            } else {
                if !self.owner.pay(word.clone_work()) {
                    return None;
                }
                value = Some(word.clone());
            }
        }
        Some(value.map(|value| Observation {
            value,
            cover,
            code_cover: None,
        }))
    }
    pub(super) fn store_word(&mut self, memory: &mut Memory, dst: &Cell, src: &Cell) -> Option<()> {
        let ptr = dst.addresses.as_ref();
        let value = &*src.abstract_value;
        let numeric = dst.abstract_value.numeric().interval().unsigned_bounds();
        let span = ptr
            .and_then(|p| p.absolute_range())
            .map_or(numeric, |(lo, hi)| (lo.max(numeric.0), hi.min(numeric.1)));
        let key = Address::of(&dst.abstract_value).or_else(|| ptr.and_then(|p| p.single_key()));
        if let Some(pointer) =
            ptr.filter(|p| p.offsets.len() > 1 && dst.abstract_value.singleton().is_none())
        {
            if !self.owner.pay(
                pointer
                    .offsets
                    .len()
                    .saturating_mul(pointer.base.work_size().saturating_add(16)),
            ) {
                return None;
            }
            let addresses: Vec<_> = pointer
                .offsets
                .iter()
                .map(|offset| pointer.key(*offset))
                .collect();
            let zeros = addresses
                .len()
                .saturating_mul(self.algebra.literal_quote_work(U256::ZERO));
            if !self.owner.pay(
                memory
                    .weak_word_write_work(&addresses, value, src.addresses.as_ref())
                    .saturating_add(zeros)
                    .saturating_add(value.clone_work()),
            ) {
                return None;
            }
            memory.weak_write_word(&addresses, span, value, src.addresses.as_ref(), |a, b| {
                self.join_value(a, b, false)
            })?;
            if let Some(address) = &key {
                memory.remember_word(address.clone(), span, value.clone());
            }
        } else if dst.abstract_value.singleton().is_some() || ptr.is_none() {
            self.write_memory(memory, dst, Some(32), Some(value))?;
        } else {
            if !self
                .owner
                .pay(memory.write_work().saturating_add(value.clone_work()))
            {
                return None;
            }
            memory.write_relative_envelope(
                key.clone(),
                span,
                Some(32),
                Some(value.clone()),
                ptr.map(Rc::as_ref),
            );
        }
        if let Some(address) = key {
            memory.remember_pointer(address, src.addresses.as_ref());
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::{AbstractValue, ExprId, Memory, Rc, Relative, U256};
    use evm_domain::identity::Symbol;

    fn relative(lo: u64, hi: u64) -> Relative {
        Relative {
            base: ExprId::input(0, Symbol::CallValue),
            base_range: (U256::ZERO, U256::from(1_000)),
            delta: (U256::from(lo), U256::from(hi)),
            offsets: vec![],
        }
    }

    #[test]
    fn relative_write_only_kills_provenance_for_overlapping_words() {
        let mut mem = Memory::new();
        let pointer = Rc::new(relative(32, 96));
        let k = pointer.key(U256::ZERO);
        let install = |mem: &mut Memory| {
            mem.remember_word(
                k.clone(),
                (U256::ZERO, U256::from(1_000)),
                AbstractValue::top(),
            );
            mem.remember_pointer(k.clone(), Some(&pointer));
        };
        install(&mut mem);
        mem.write_relative_envelope(None, (U256::ZERO, U256::MAX), None, None, Some(&pointer));
        assert!(mem.words.contains_key(&k));
        assert!(mem.pointer_words.contains_key(&k));

        let overlap = relative(31, 96);
        mem.write_relative_envelope(None, (U256::ZERO, U256::MAX), Some(1), None, Some(&overlap));
        assert!(!mem.words.contains_key(&k));
        assert!(!mem.pointer_words.contains_key(&k));

        install(&mut mem);
        mem.remember_word(
            k.clone(),
            (U256::ZERO, U256::from(1_000)),
            AbstractValue::constant(U256::ONE),
        );
        assert!(!mem.pointer_words.contains_key(&k));
        let wrapping = Relative {
            base_range: (U256::ZERO, U256::MAX),
            ..relative(32, 96)
        };
        assert!(!wrapping.excludes(&k, None));
    }

    #[test]
    fn pointer_widening_covers_growing_offsets_and_retains_stable_large_tables() {
        let mut left = relative(0, 31);
        left.offsets = (0_u64..32).map(U256::from).collect();
        let mut right = relative(32, 32);
        right.offsets = vec![U256::from(32)];
        let widened = Relative::union(&left, &right, 8, true).unwrap();
        assert!(widened.offsets.is_empty());
        assert_eq!(widened.delta, (U256::ZERO, U256::MAX));

        let mut table = relative(0, 144);
        table.offsets = (0_u64..145).map(U256::from).collect();
        let mut subset = relative(0, 144);
        subset.offsets = vec![U256::ZERO, U256::from(144)];
        let stable = Relative::union(&table, &subset, 8, true).unwrap();
        assert_eq!(stable.offsets, table.offsets);
        assert_eq!(stable.delta, table.delta);
    }
}
