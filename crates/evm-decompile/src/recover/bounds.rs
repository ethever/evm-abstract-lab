//! Forward must inequalities over the current executable stack, never wire facts.
//! Each relation is established by numeric bounds or a taken comparison. Raw
//! stack/arithmetic transfers preserve it; joins require both incoming states.
use super::state::{AbstractValue, Cell};
use crate::{EntityId, U256};
use evm_domain::identity::InputIdentity;
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;
mod transfer;

type Key = (usize, usize, U256);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    low: U256,
    high: U256,
}
impl Span {
    fn of(value: &AbstractValue) -> Self {
        let (low, high) = value.numeric().interval().unsigned_bounds();
        Self { low, high }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Comparison {
    opcode: u8,
    left: EntityId,
    right: EntityId,
    inverted: bool,
    left_range: Span,
    right_range: Span,
    left_input: Option<InputIdentity>,
    right_input: Option<InputIdentity>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Bounds {
    ranges: Vec<Span>,
    // Ordinary mathematical left <= coefficient * right + intercept.
    pairs: BTreeMap<Key, U256>,
    // Ordinary mathematical left + coefficient * right <= intercept.
    sums: BTreeMap<Key, U256>,
    predicates: BTreeMap<EntityId, Comparison>,
    // Preserve the operands of same-block Boolean conjunction/disjunction so
    // an ABI bounds check can constrain both the offset and the length.
    boolean_ops: BTreeMap<EntityId, (u8, EntityId, EntityId)>,
    // ISZERO chains describe a test of one SSA value in this block execution.
    zero_tests: BTreeMap<EntityId, (EntityId, bool)>,
    inputs: BTreeMap<InputIdentity, Span>,
}
impl Bounds {
    pub(super) fn work_size(&self) -> usize {
        self.ranges
            .len()
            .saturating_mul(2)
            .saturating_add(self.pairs.len().saturating_mul(5))
            .saturating_add(self.sums.len().saturating_mul(5))
            .saturating_add(self.predicates.len().saturating_mul(20))
            .saturating_add(self.boolean_ops.len().saturating_mul(4))
            .saturating_add(self.zero_tests.len().saturating_mul(4))
            .saturating_add(self.inputs.len().saturating_mul(8))
            .saturating_add(1)
    }
    pub(super) fn has_predicates(&self) -> bool {
        !self.predicates.is_empty() || !self.zero_tests.is_empty() || !self.boolean_ops.is_empty()
    }
    pub(super) fn forget_predicates(&mut self) {
        self.predicates.clear();
        self.boolean_ops.clear();
        self.zero_tests.clear();
    }
    pub(super) fn assume_exact_slot(&mut self, slot: usize, word: U256) -> bool {
        let Some(span) = self.ranges.get_mut(slot) else {
            return true;
        };
        if word < span.low || word > span.high {
            return false;
        }
        *span = Span {
            low: word,
            high: word,
        };
        true
    }
    fn span(&self, stack: &[Cell], slot: usize) -> Span {
        self.ranges
            .get(slot)
            .copied()
            .unwrap_or_else(|| Span::of(&stack[slot].abstract_value))
    }
    fn insert(&mut self, key: Key, intercept: U256) {
        if key.0 != key.1 {
            self.pairs
                .entry(key)
                .and_modify(|old| *old = (*old).min(intercept))
                .or_insert(intercept);
        }
    }
    fn numeric_intercept(&self, stack: &[Cell], key: Key) -> U256 {
        let left = self.span(stack, key.0).high;
        let right = self.span(stack, key.1).low;
        // Overflow makes the mathematical RHS larger than every word.
        key.2
            .checked_mul(right)
            .map_or(U256::ZERO, |product| left.saturating_sub(product))
    }
    fn insert_sum(&mut self, key: Key, intercept: U256) {
        if key.0 != key.1 && key.2 != U256::ZERO {
            self.sums
                .entry(key)
                .and_modify(|old| *old = (*old).min(intercept))
                .or_insert(intercept);
        }
    }
    fn numeric_sum(&self, stack: &[Cell], key: Key) -> Option<U256> {
        self.span(stack, key.1)
            .high
            .checked_mul(key.2)
            .and_then(|right| self.span(stack, key.0).high.checked_add(right))
    }
    fn implied_sum(&self, stack: &[Cell], key: Key) -> Option<U256> {
        self.sums
            .get(&key)
            .copied()
            .or_else(|| self.numeric_sum(stack, key))
    }
    fn implied(&self, stack: &[Cell], key: Key) -> U256 {
        self.pairs
            .get(&key)
            .copied()
            .unwrap_or_else(|| self.numeric_intercept(stack, key))
    }
    pub(super) fn joined(
        old: (&Self, &[Cell]),
        new: (&Self, &[Cell]),
        joined: &[Cell],
        singletons: &[Option<U256>],
        widen: bool,
        discover: bool,
    ) -> Self {
        let (old, old_stack) = old;
        let (new, new_stack) = new;
        let mut result = Self::default();
        for slot in 0..joined.len() {
            let a = old.span(old_stack, slot);
            let b = new.span(new_stack, slot);
            result.ranges.push(Span {
                low: if widen && b.low < a.low {
                    U256::ZERO
                } else {
                    a.low.min(b.low)
                },
                high: if widen && b.high > a.high {
                    U256::MAX
                } else {
                    a.high.max(b.high)
                },
            });
        }
        // Only common, scoped immutable inputs survive an entry join. No
        // runtime definition or expression resemblance establishes this key.
        for (key, a) in &old.inputs {
            let Some(b) = new.inputs.get(key) else {
                continue;
            };
            let range = Span {
                low: if widen && b.low < a.low {
                    U256::ZERO
                } else {
                    a.low.min(b.low)
                },
                high: if widen && b.high > a.high {
                    U256::MAX
                } else {
                    a.high.max(b.high)
                },
            };
            if range.low != U256::ZERO || range.high != U256::MAX {
                result.inputs.insert(*key, range);
            }
        }
        for key in old.pairs.keys().chain(new.pairs.keys()) {
            let previous = old.pairs.get(key).copied();
            // Widening never recreates a key discarded on an earlier trip.
            if widen && previous.is_none() {
                continue;
            }
            let a = previous.unwrap_or_else(|| old.numeric_intercept(old_stack, *key));
            let b = new.implied(new_stack, *key);
            let intercept = a.max(b);
            if widen && previous.is_some_and(|before| intercept > before) {
                continue;
            }
            result.insert(*key, intercept);
        }
        for key in old.sums.keys().chain(new.sums.keys()) {
            let previous = old.sums.get(key).copied();
            if widen && previous.is_none() {
                continue;
            }
            let Some((a, b)) = old
                .implied_sum(old_stack, *key)
                .zip(new.implied_sum(new_stack, *key))
            else {
                continue;
            };
            let intercept = a.max(b);
            if widen && previous.is_some_and(|before| intercept > before) {
                continue;
            }
            result.insert_sum(*key, intercept);
        }
        if discover && !widen {
            // A stride is only a candidate coefficient. Admission below proves
            // the inequality from the actual joined input bounds, independently
            // of any prediction about later loop iterations.
            for (left, cell) in joined.iter().enumerate() {
                let Some(values) = cell.abstract_value.constants().filter(|s| s.len() > 1) else {
                    continue;
                };
                let mut previous = None;
                let mut stride = U256::MAX;
                for value in values {
                    if let Some(before) = previous {
                        stride = stride.min(*value - before);
                    }
                    previous = Some(*value);
                }
                if stride == U256::ZERO || stride == U256::MAX {
                    continue;
                }
                for (right, other) in joined.iter().enumerate() {
                    if left == right || singletons[right].is_some() {
                        continue;
                    }
                    let (low, high) = other.abstract_value.numeric().interval().unsigned_bounds();
                    if high == U256::MAX {
                        continue;
                    }
                    let needed = cell
                        .abstract_value
                        .numeric()
                        .interval()
                        .unsigned_bounds()
                        .1
                        .saturating_sub(stride.checked_mul(low).unwrap_or(U256::MAX));
                    // One coefficient of initial slack survives C advancing
                    // before P, without requiring a signed intercept carrier.
                    result.insert((left, right, stride), needed.max(stride));
                    let before_left = old.span(old_stack, left);
                    let after_left = new.span(new_stack, left);
                    let before_right = old.span(old_stack, right);
                    let after_right = new.span(new_stack, right);
                    // Opposite movement only chooses which optional relation
                    // to discover. Each incoming state independently proves
                    // its bound before the two alternatives are joined.
                    let countdown = after_left.low >= before_left.low
                        && after_left.high > before_left.high
                        && after_right.low < before_right.low
                        && after_right.high <= before_right.high;
                    if countdown
                        && let Some((before, after)) = old
                            .implied_sum(old_stack, (left, right, stride))
                            .zip(new.implied_sum(new_stack, (left, right, stride)))
                    {
                        result.insert_sum((left, right, stride), before.max(after));
                    }
                }
            }
        }
        result
    }
    fn duplicate(&mut self, slot: usize) {
        let next = self.ranges.len();
        self.ranges.push(self.ranges[slot]);
        for relations in [&mut self.pairs, &mut self.sums] {
            let additions: Vec<_> = relations
                .iter()
                .filter_map(|(&(left, right, coeff), &bound)| {
                    if left == slot {
                        Some(((next, right, coeff), bound))
                    } else if right == slot {
                        Some(((left, next, coeff), bound))
                    } else {
                        None
                    }
                })
                .collect();
            relations.extend(additions);
        }
    }
    fn swap(&mut self, left: usize, right: usize) {
        self.ranges.swap(left, right);
        let rename = |i| {
            if i == left {
                right
            } else if i == right {
                left
            } else {
                i
            }
        };
        for relations in [&mut self.pairs, &mut self.sums] {
            let changed: Vec<_> = relations
                .extract_if(.., |&(l, r, _), _| {
                    l == left || l == right || r == left || r == right
                })
                .map(|((l, r, a), b)| ((rename(l), rename(r), a), b))
                .collect();
            relations.extend(changed);
        }
    }
    fn step(
        &mut self,
        opcode: u8,
        args: &[Cell],
        singletons: &[Option<U256>],
        output: Option<&Cell>,
    ) {
        let before = self.ranges.len();
        let retained = before - args.len();
        // Slots below the operands keep their numbering. Leave their
        // relations in place; only consumed operands can contribute facts
        // about arithmetic results. PUSH has no affected relationships.
        let removed = |map: &mut BTreeMap<Key, U256>, keep: bool| -> Vec<(Key, U256)> {
            if args.is_empty() {
                return Vec::new();
            }
            if keep {
                map.extract_if(.., |&(left, right, _), _| {
                    left >= retained || right >= retained
                })
                .collect()
            } else {
                map.retain(|&(left, right, _), _| left < retained && right < retained);
                Vec::new()
            }
        };
        let old = removed(&mut self.pairs, opcode == 0x01);
        let old_sums = removed(&mut self.sums, matches!(opcode, 0x01 | 0x03));
        let mut range = output.map(|v| Span::of(&v.abstract_value));
        if opcode == 0x01 && output.is_some() {
            let upper = args[0]
                .abstract_value
                .numeric()
                .interval()
                .unsigned_bounds()
                .1
                .checked_add(
                    args[1]
                        .abstract_value
                        .numeric()
                        .interval()
                        .unsigned_bounds()
                        .1,
                );
            if upper.is_some() {
                for variable in 0..2 {
                    let Some(increment) = singletons[1 - variable] else {
                        continue;
                    };
                    let slot = before - 1 - variable;
                    if let Some(ref mut range) = range
                        && let Some(low) = self.ranges[slot].low.checked_add(increment)
                    {
                        range.low = range.low.max(low);
                    }
                    for &((left, right, a), b) in &old {
                        if left == slot
                            && right < retained
                            && let Some(b) = b.checked_add(increment)
                        {
                            self.insert((retained, right, a), b);
                        }
                        if right == slot
                            && left < retained
                            && let Some(delta) = a.checked_mul(increment)
                        {
                            self.insert((left, retained, a), b.saturating_sub(delta));
                        }
                    }
                }
            }
        }
        if matches!(opcode, 0x01 | 0x03) && output.is_some() {
            for variable in 0..2 {
                // Only x-k retains a positive coefficient in the output.
                if opcode == 0x03 && variable != 0 {
                    continue;
                }
                let Some(delta) = singletons[1 - variable] else {
                    continue;
                };
                let slot = before - 1 - variable;
                let span = self.ranges[slot];
                let ordinary = if opcode == 0x01 {
                    span.high.checked_add(delta).is_some()
                } else {
                    span.low >= delta
                };
                if !ordinary {
                    continue;
                }
                for &((left, right, a), b) in &old_sums {
                    let replaced = if left == slot && right < retained {
                        Some(((retained, right, a), delta))
                    } else if right == slot && left < retained {
                        a.checked_mul(delta)
                            .map(|delta| ((left, retained, a), delta))
                    } else {
                        None
                    };
                    if let Some((key, delta)) = replaced {
                        let next = if opcode == 0x01 {
                            b.checked_add(delta)
                        } else {
                            b.checked_sub(delta)
                        };
                        if let Some(next) = next {
                            self.insert_sum(key, next);
                        }
                    }
                }
            }
        }
        if let Some(output) = output {
            if matches!(opcode, 0x16 | 0x17)
                && args.iter().any(|cell| {
                    self.predicates.contains_key(&cell.value)
                        || self.zero_tests.contains_key(&cell.value)
                        || self.boolean_ops.contains_key(&cell.value)
                })
            {
                self.boolean_ops
                    .insert(output.value, (opcode, args[0].value, args[1].value));
            }
            if opcode == 0x15 {
                let tested = args[0].value;
                let (root, inverted) = self
                    .zero_tests
                    .get(&tested)
                    .copied()
                    .unwrap_or((tested, false));
                self.zero_tests.insert(output.value, (root, !inverted));
            }
            let predicate = match opcode {
                0x10 | 0x11 => Some(Comparison {
                    opcode,
                    left: args[0].value,
                    right: args[1].value,
                    inverted: false,
                    left_range: Span::of(&args[0].abstract_value),
                    right_range: Span::of(&args[1].abstract_value),
                    left_input: args[0].abstract_value.identity().input().copied(),
                    right_input: args[1].abstract_value.identity().input().copied(),
                }),
                0x15 => self.predicates.get(&args[0].value).cloned().map(|mut p| {
                    p.inverted = !p.inverted;
                    p
                }),
                _ => None,
            };
            if let Some(predicate) = predicate {
                self.predicates.insert(output.value, predicate);
            }
        }
        self.ranges.truncate(retained);
        if let Some(range) = range {
            self.ranges.push(range);
        }
    }
    fn remember_input(&mut self, input: Option<InputIdentity>, range: Span) {
        let Some(input) = input else { return };
        if range.low > range.high || (range.low == U256::ZERO && range.high == U256::MAX) {
            return;
        }
        self.inputs
            .entry(input)
            .and_modify(|old| {
                let low = old.low.max(range.low);
                let high = old.high.min(range.high);
                if low <= high {
                    *old = Span { low, high };
                }
            })
            .or_insert(range);
    }
    fn assume(&mut self, stack: &[Cell], condition: EntityId, nonzero: bool) {
        if self.boolean_ops.is_empty() {
            self.assume_one(stack, condition, nonzero);
            return;
        }
        let mut pending = vec![(condition, nonzero)];
        let mut seen = std::collections::BTreeSet::new();
        while let Some((value, truth)) = pending.pop() {
            if !seen.insert((value, truth)) {
                continue;
            }
            self.assume_one(stack, value, truth);
            let (root, inverted) = self
                .zero_tests
                .get(&value)
                .copied()
                .unwrap_or((value, false));
            if let Some(&(op, left, right)) = self.boolean_ops.get(&root) {
                let positive = truth != inverted;
                // These implications also hold for arbitrary EVM words.
                if (op == 0x17 && !positive) || (op == 0x16 && positive) {
                    pending.push((left, positive));
                    pending.push((right, positive));
                }
            }
        }
    }

    fn assume_one(&mut self, stack: &[Cell], condition: EntityId, nonzero: bool) {
        let tested = self.zero_tests.get(&condition).copied();
        // Zero is exact for any current word alias. Nonzero integer bounds
        // remain restricted to Booleans and checked induction relationships;
        // other words retain the existing source-replay proof policy.
        let mut induction = Vec::new();
        if !self.sums.is_empty() {
            induction.resize(stack.len(), false);
            for &(left, right, _) in self.sums.keys() {
                induction[left] = true;
                induction[right] = true;
            }
        }
        for (slot, (cell, span)) in stack.iter().zip(&mut self.ranges).enumerate() {
            let truth = if cell.value == condition {
                nonzero
            } else if let Some((root, inverted)) = tested
                && root == cell.value
            {
                nonzero != inverted
            } else {
                continue;
            };
            if truth {
                if span.high > U256::from(1) && !induction.get(slot).copied().unwrap_or(false) {
                    continue;
                }
                span.low = span.low.max(U256::from(1));
            } else {
                // A false word or true ISZERO proves exactly zero, including
                // volatile reads without an immutable symbolic expression.
                span.high = U256::ZERO;
            }
        }
        let Some(p) = self.predicates.get(&condition).cloned() else {
            return;
        };
        let positive = nonzero != p.inverted;
        let (left, right, lr, rr, li, ri, strict) = match (p.opcode, positive) {
            (0x10, true) => (
                p.left,
                p.right,
                p.left_range,
                p.right_range,
                p.left_input,
                p.right_input,
                true,
            ),
            (0x10, false) => (
                p.right,
                p.left,
                p.right_range,
                p.left_range,
                p.right_input,
                p.left_input,
                false,
            ),
            (0x11, true) => (
                p.right,
                p.left,
                p.right_range,
                p.left_range,
                p.right_input,
                p.left_input,
                true,
            ),
            (0x11, false) => (
                p.left,
                p.right,
                p.left_range,
                p.right_range,
                p.left_input,
                p.right_input,
                false,
            ),
            _ => return,
        };
        let distance = U256::from(u64::from(strict));
        let high = rr.high.checked_sub(distance).map(|h| h.min(lr.high));
        let low = lr.low.checked_add(distance).map(|l| l.max(rr.low));
        if let Some(high) = high {
            self.remember_input(li, Span { low: lr.low, high });
        }
        if let Some(low) = low {
            self.remember_input(ri, Span { low, high: rr.high });
        }
        let lefts: Vec<_> = stack
            .iter()
            .enumerate()
            .filter_map(|(i, c)| (c.value == left).then_some(i))
            .collect();
        let rights: Vec<_> = stack
            .iter()
            .enumerate()
            .filter_map(|(i, c)| (c.value == right).then_some(i))
            .collect();
        for &l in &lefts {
            if let Some(high) = high {
                self.ranges[l].high = self.ranges[l].high.min(high);
            }
        }
        for &r in &rights {
            if let Some(low) = low {
                self.ranges[r].low = self.ranges[r].low.max(low);
            }
        }
        // A canonical pair avoids Cartesian growth across surviving aliases.
        if let (Some(&l), Some(&r)) = (lefts.first(), rights.first()) {
            self.insert((l, r, U256::from(1)), U256::ZERO);
        }
    }
}
