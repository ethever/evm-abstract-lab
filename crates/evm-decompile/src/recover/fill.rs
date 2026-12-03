//! A must-write fact at the exit of a counted memory initialization. The CFG
//! and its individual MSTORE effects remain intact. Only the normal fallthrough
//! can consume the postcondition, and every non-backedge input must support it.
use super::{
    Recovery,
    state::{Address, Memory, State},
};
use crate::{Progress, U256, artifact::Builder};
use evm_bytecode::{BasicBlock, Program};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Term {
    Input(usize),
    Literal(U256),
    Add(usize, U256),
    Sub(usize, U256),
    Unknown,
}
#[derive(Clone, Copy)]
pub(super) struct Fill {
    arity: usize,
    pointer: usize,
    counter: usize,
    decrement: U256,
    value: Term,
}
impl Fill {
    pub(super) fn plans(
        program: &Program,
        owner: &mut Builder<impl FnMut(Progress)>,
    ) -> Option<Vec<Option<Self>>> {
        let mut out = Vec::with_capacity(program.blocks().len());
        for block in program.blocks() {
            if !owner.pay(block.instructions.len().saturating_mul(6).saturating_add(1)) {
                return None;
            }
            out.push(Self::recognize(block));
        }
        Some(out)
    }
    fn recognize(b: &BasicBlock) -> Option<Self> {
        let ops = &b.instructions;
        if ops.last()?.opcode != 0x57 || !ops.iter().any(|x| x.opcode == 0x52) {
            return None;
        }
        let mut balance = 0isize;
        let mut arity = 0isize;
        for op in ops {
            if !op.is_valid() {
                return None;
            }
            let (need, change) = match op.opcode {
                0x80..=0x8f => (usize::from(op.opcode - 0x7f), 1),
                0x90..=0x9f => (usize::from(op.opcode - 0x8e), 0),
                _ => {
                    let (pop, push) = op.stack_io();
                    (pop, push as isize - pop as isize)
                }
            };
            arity = arity.max(need as isize - balance);
            balance += change;
        }
        if balance != 0 || arity > 1024 {
            return None;
        }
        let arity = usize::try_from(arity).ok()?;
        let mut stack: Vec<_> = (0..arity).map(Term::Input).collect();
        let mut write = None;
        for op in &ops[..ops.len() - 1] {
            match op.opcode {
                0x5b => {}
                0x5f..=0x7f => stack.push(Term::Literal(op.immediate.unwrap_or(U256::ZERO))),
                0x80..=0x8f => {
                    let i = stack.len().checked_sub(usize::from(op.opcode - 0x7f))?;
                    stack.push(stack[i]);
                }
                0x90..=0x9f => {
                    let top = stack.len().checked_sub(1)?;
                    stack.swap(top, top.checked_sub(usize::from(op.opcode - 0x8f))?);
                }
                0x50 => {
                    stack.pop()?;
                }
                0x01 | 0x03 => {
                    let left = stack.pop()?;
                    let right = stack.pop()?;
                    stack.push(match (op.opcode, left, right) {
                        (0x01, Term::Input(s), Term::Literal(k))
                        | (0x01, Term::Literal(k), Term::Input(s)) => Term::Add(s, k),
                        (0x03, Term::Input(s), Term::Literal(k)) => Term::Sub(s, k),
                        _ => Term::Unknown,
                    });
                }
                0x52 => {
                    let Term::Input(slot) = stack.pop()? else {
                        return None;
                    };
                    if write.is_some() {
                        return None;
                    }
                    write = Some((slot, stack.pop()?));
                }
                // Any unmodelled memory access, control transfer or external
                // effect invalidates the whole-loop proof.
                _ => return None,
            }
        }
        let (pointer, value) = write?;
        if stack.pop()? != Term::Literal(U256::from(b.start_pc)) {
            return None;
        }
        let test = stack.pop()?;
        let Term::Sub(counter, decrement) = test else {
            return None;
        };
        if decrement == U256::ZERO
            || counter == pointer
            || stack.get(counter) != Some(&test)
            || stack.get(pointer) != Some(&Term::Add(pointer, U256::from(32)))
        {
            return None;
        }
        if !matches!(value, Term::Literal(_))
            && !matches!(value,Term::Input(s) if s!=pointer&&s!=counter)
        {
            return None;
        }
        if !stack
            .iter()
            .enumerate()
            .all(|(i, t)| i == counter || i == pointer || *t == Term::Input(i))
        {
            return None;
        }
        Some(Self {
            arity,
            pointer,
            counter,
            decrement,
            value,
        })
    }
    fn apply(&self, state: &State, limit: usize) -> Option<Memory> {
        let base = state.stack.len().checked_sub(self.arity)?;
        let word = |slot: usize| state.stack[base + slot].abstract_value.singleton();
        let count = word(self.counter)?;
        if count == U256::ZERO || count % self.decrement != U256::ZERO {
            return None;
        }
        let iterations = u64::try_from(count / self.decrement).ok()?;
        let width = iterations.checked_mul(32)?;
        let val = match self.value {
            Term::Literal(v) => v,
            Term::Input(i) => word(i)?,
            _ => return None,
        };
        let mut memory = (*state.memory).clone();
        if let Some(start) = word(self.pointer) {
            let start = u64::try_from(start).ok()?;
            memory.fill_words(start, start.checked_add(width)?, val);
        } else {
            let pointer = &state.stack[base + self.pointer];
            let address = pointer
                .addresses
                .as_ref()
                .and_then(|p| p.single_key())
                .or_else(|| Address::of(&pointer.abstract_value))?;
            let Address::Expression(root, offset) = address else {
                return None;
            };
            if iterations > limit as u64 {
                return None;
            }
            let (lo, hi) = pointer
                .abstract_value
                .numeric()
                .interval()
                .unsigned_bounds();
            let end = hi.checked_add(U256::from(width))?;
            memory.write_envelope(
                Some(Address::Expression(root.clone(), offset)),
                (lo, hi),
                Some(width),
                None,
            );
            for index in 0..iterations {
                let delta = U256::from(index * 32);
                memory.remember_word(
                    Address::Expression(root.clone(), offset.wrapping_add(delta)),
                    (lo + delta, hi + delta),
                    super::state::AbstractValue::constant(val),
                );
            }
            memory.active_size = memory.active_size.filter(|n| *n >= end);
        }
        Some(memory)
    }
}

#[derive(Default)]
pub(super) enum Entry {
    #[default]
    Unseen,
    Proven(Memory),
    Unknown,
}
impl<P: FnMut(Progress)> Recovery<'_, P> {
    pub(super) fn observe_fill_entry(
        &mut self,
        index: usize,
        orig: usize,
        state: &State,
    ) -> Option<bool> {
        let Some(plan) = self.fills[orig] else {
            return Some(false);
        };
        if matches!(self.fill_entries[index], Entry::Unknown) {
            return Some(false);
        }
        if !self.owner.pay(
            state
                .work_size()
                .saturating_mul(8)
                .saturating_add(state.memory.write_work()),
        ) {
            return None;
        }
        // Concrete fills install one sparse byte fragment. A symbolic fill
        // materializes bounded relative fields with separately owned keys.
        let base = state.stack.len().checked_sub(plan.arity);
        if let Some(base) = base
            && state.stack[base + plan.pointer]
                .abstract_value
                .singleton()
                .is_none()
        {
            let count = state.stack[base + plan.counter]
                .abstract_value
                .singleton()
                .and_then(|n| usize::try_from(n / plan.decrement).ok())
                .unwrap_or(0);
            let n = count.min(self.algebra.spec().fact_limit());
            let cost = self
                .algebra
                .literal_quote_work(U256::MAX)
                .saturating_add(state.stack[base + plan.pointer].abstract_value.work_size());
            if !self.owner.pay(
                n.saturating_mul(cost.saturating_add(analysis_kernel::cost::key_insert_work(
                    state.memory.words.len().saturating_add(n),
                    8,
                    4,
                )))
                .saturating_mul(4),
            ) {
                return None;
            }
        }
        let result = plan.apply(state, self.algebra.spec().fact_limit());
        let prior = std::mem::take(&mut self.fill_entries[index]);
        let (next, changed) = match (prior, result) {
            (Entry::Unseen, Some(mem)) => (Entry::Proven(mem), true),
            (Entry::Proven(old), Some(mem)) => {
                if old == mem {
                    (Entry::Proven(old), false)
                } else {
                    let mut joined = old.clone();
                    let zeros = joined
                        .words
                        .len()
                        .saturating_add(mem.words.len())
                        .saturating_mul(2)
                        .saturating_mul(self.algebra.literal_quote_work(U256::ZERO));
                    if !self
                        .owner
                        .pay(joined.merge_work(&mem).saturating_add(zeros))
                    {
                        return None;
                    }
                    joined.merge(&mem, |a, b| self.join_value(a, b, false))?;
                    let changed = joined != old;
                    (Entry::Proven(joined), changed)
                }
            }
            (Entry::Unknown, _) => unreachable!(),
            (_, None) => (Entry::Unknown, true),
        };
        self.fill_entries[index] = next;
        Some(changed)
    }
}
