//! Private executable facts, independent of monotone wire summaries.
//!
//! Addresses contain only exact words or trusted expressions rooted in immutable
//! inputs. Unknown aliases invalidate observations; equal numeric approximations
//! and equal source labels never establish address or value equality.

use crate::{EntityId, U256};
use analysis_kernel::cost;
use evm_domain::{EvmValue, NumericValue, relational::RelationState, symbolic::ExprId};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

mod collections;
mod memory;
pub(super) use collections::SharedValue;
use collections::{Snapshot, Stack, Words};
mod static_bytes;

pub(super) type AbstractValue = EvmValue<NumericValue>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Cell {
    pub addresses: Option<super::pointers::Addresses>,
    pub value: EntityId,
    pub abstract_value: SharedValue,
    // Only code-constant JUMPDEST addresses, independent of the numeric lattice.
    pub control: Option<usize>,
    // Complete optional observations can exceed numeric capacity without
    // changing it. Ordinary finite cells require no extra allocation.
    pub cover: Option<Arc<[U256]>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Address {
    Exact(U256),
    Expression(ExprId, U256),
}
impl Address {
    /// The caller funds the singleton/expression query and key traversal.
    pub fn of(value: &AbstractValue) -> Option<Self> {
        value
            .singleton()
            .map(Self::Exact)
            .or_else(|| value.expression().cloned().map(Self::expression))
    }
    pub(in crate::recover) fn expression(mut expression: ExprId) -> Self {
        use evm_domain::symbolic::ExprKind;
        let mut offset = U256::ZERO;
        while let ExprKind::Operation { opcode, args } = expression.kind() {
            let [a, b] = args.as_slice() else {
                break;
            };
            let (base, n) = match (*opcode, a.as_constant(), b.as_constant()) {
                (0x01, Some(n), _) => (b, n),
                (0x01, _, Some(n)) => (a, n),
                (0x03, _, Some(n)) => (a, U256::ZERO.wrapping_sub(n)),
                _ => break,
            };
            offset = offset.wrapping_add(n);
            expression = base.clone();
        }
        Self::Expression(expression, offset)
    }
    /// Separation on the word-address circle also proves separation for
    /// ordinary, successfully accessed EVM memory ranges.
    fn disjoint_from_write(&self, written: &Self, width: u64) -> bool {
        let (x, y) = match (self, written) {
            (Self::Exact(x), Self::Exact(y)) => (x, y),
            (Self::Expression(a, x), Self::Expression(b, y)) if a == b => (x, y),
            _ => return false,
        };
        x.wrapping_sub(*y) >= U256::from(width) && y.wrapping_sub(*x) >= U256::from(32)
    }
    fn offset(&self) -> Option<u64> {
        match self {
            Self::Exact(value) => u64::try_from(*value).ok(),
            Self::Expression(..) => None,
        }
    }
    fn work_size(&self) -> usize {
        match self {
            Self::Exact(_) => 1,
            Self::Expression(expression, _) => expression.work_size().saturating_add(4),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Memory {
    // Default bytes remain zero outside all possibly written concrete ranges.
    zero: bool,
    written: Vec<(u64, u64)>,
    pub words: Words,
    pub pointer_words: BTreeMap<Address, super::pointers::Addresses>,
    // Numeric envelopes belong to observations, not to an address's identity:
    // two refinements of the same symbolic expression name the same bytes.
    word_bounds: BTreeMap<Address, (U256, U256)>,
    bytes: static_bytes::StaticBytes,
    // Active allocation is observable even when every touched byte is zero.
    pub active_size: Option<U256>,
}
impl Memory {
    pub fn new() -> Self {
        Self {
            zero: true,
            written: Vec::new(),
            words: Words::default(),
            pointer_words: BTreeMap::new(),
            word_bounds: BTreeMap::new(),
            bytes: static_bytes::StaticBytes::default(),
            active_size: Some(U256::ZERO),
        }
    }
    pub fn clear(&mut self) {
        self.zero = false;
        self.written.clear();
        self.words.clear();
        self.word_bounds.clear();
        self.pointer_words.clear();
        self.bytes.clear();
    }
    fn untouched(&self, address: &Address) -> bool {
        address.offset().is_some_and(|offset| {
            offset
                .checked_add(32)
                .is_some_and(|end| self.untouched_range(offset, end))
        })
    }
    fn untouched_range(&self, start: u64, end: u64) -> bool {
        self.zero && self.written.iter().all(|(a, b)| end <= *a || *b <= start)
    }
    pub fn zero_after(&self) -> Option<U256> {
        self.zero
            .then(|| U256::from(self.written.last().map_or(0, |(_, end)| *end)))
    }
    pub fn read(&self, address: Option<&Address>) -> AbstractValue {
        // Every successful read of a pristine zero backing is zero, including
        // symbolic or unrepresentable addresses. Zero-length writes preserve it.
        if self.zero && self.written.is_empty() {
            return AbstractValue::constant(U256::ZERO);
        }
        let Some(address) = address else {
            return AbstractValue::top();
        };
        self.words.get(address).cloned().unwrap_or_else(|| {
            if self.untouched(address) {
                AbstractValue::constant(U256::ZERO)
            } else {
                AbstractValue::top()
            }
        })
    }
    /// One additional concrete read, including its lookup, written-range scan
    /// and any stored value clone. Compute this envelope once before a finite
    /// address traversal; the ordinary instruction reservation funds that scan.
    pub fn read_work(&self) -> usize {
        self.work_size()
            .saturating_mul(cost::tree_work(self.words.len()).saturating_add(1))
            .saturating_mul(8)
    }
    fn mark_written(&mut self, start: u64, end: u64) {
        if !self.zero {
            return;
        }
        let mut ranges = Vec::with_capacity(self.written.len().saturating_add(1));
        let (mut start, mut end) = (start, end);
        let mut inserted = false;
        for (old_start, old_end) in self.written.drain(..) {
            if old_end < start {
                ranges.push((old_start, old_end));
            } else if end < old_start {
                if !inserted {
                    ranges.push((start, end));
                    inserted = true;
                }
                ranges.push((old_start, old_end));
            } else {
                start = start.min(old_start);
                end = end.max(old_end);
            }
        }
        if !inserted {
            ranges.push((start, end));
        }
        self.written = ranges;
    }
    pub(in crate::recover) fn remember_pointer(
        &mut self,
        key: Address,
        ptr: Option<&super::pointers::Addresses>,
    ) {
        if let Some(ptr) = ptr
            && self.words.contains_key(&key)
        {
            self.pointer_words.insert(key, ptr.clone());
        } else {
            self.pointer_words.remove(&key);
        }
    }
    pub(in crate::recover) fn remember_word(
        &mut self,
        address: Address,
        bounds: (U256, U256),
        value: AbstractValue,
    ) {
        if matches!(address, Address::Expression(..)) && bounds != (U256::ZERO, U256::MAX) {
            self.word_bounds.insert(address.clone(), bounds);
        } else {
            self.word_bounds.remove(&address);
        }
        // Pointer provenance describes the previous word. Its producer must
        // explicitly install the new provenance after replacing the value.
        self.pointer_words.remove(&address);
        self.words.insert(address, value);
    }
    fn retain_disjoint_words(
        &mut self,
        address: Option<&Address>,
        lower: U256,
        end: Option<U256>,
        width: Option<u64>,
        relative: Option<&super::pointers::Relative>,
    ) {
        let ranges = &self.word_bounds;
        self.words.retain(|key, _| {
            if relative.is_some_and(|r| r.excludes(key, width)) {
                return true;
            }
            if let (Some(at), Some(width)) = (address, width)
                && key.disjoint_from_write(at, width)
            {
                return true;
            }
            let (low, high) = match key {
                Address::Exact(x) => (*x, *x),
                Address::Expression(..) => match ranges.get(key) {
                    Some(v) => *v,
                    None => return false,
                },
            };
            high.checked_add(U256::from(32))
                .is_some_and(|after| after <= lower)
                || end.is_some_and(|after| after <= low)
        });
        self.word_bounds
            .retain(|key, _| self.words.contains_key(key));
        self.pointer_words
            .retain(|key, _| self.words.contains_key(key));
    }
    pub fn write(&mut self, address: Option<Address>, width: u64, value: Option<AbstractValue>) {
        if width == 0 {
            return;
        }
        let Some(address) = address else {
            self.clear();
            return;
        };
        let range = address
            .offset()
            .and_then(|offset| offset.checked_add(width).map(|end| (offset, end)));
        let bounds = match address {
            Address::Exact(start) => (start, start),
            _ => (U256::ZERO, U256::MAX),
        };
        self.retain_disjoint_words(
            Some(&address),
            bounds.0,
            bounds.1.checked_add(U256::from(width)),
            Some(width),
            None,
        );
        if let Some((start, end)) = range {
            self.bytes.invalidate(start, end);
            self.mark_written(start, end);
        } else {
            // A symbolic write may touch any concrete byte. Its exact word can
            // still be forwarded when the same trusted address is loaded.
            self.zero = false;
            self.written.clear();
            self.bytes.clear();
        }
        if let (Some((start, end)), Some(value)) = (range, value.as_ref()) {
            self.bytes.write_word(start, end, value);
        }
        if width == 32
            && let Some(value) = value
            && (!matches!(address, Address::Exact(_)) || range.is_some())
        {
            self.remember_word(address, bounds, value);
        }
    }
    /// Keep observations true on both paths, joining alternatives at each key.
    /// The caller funds structural work, at most two zero-literal factories
    /// per union key, and each selected value join.
    pub fn merge(
        &mut self,
        other: &Self,
        mut join: impl FnMut(&AbstractValue, &AbstractValue) -> Option<AbstractValue>,
    ) -> Option<()> {
        let keys: BTreeSet<_> = self
            .words
            .keys()
            .chain(other.words.keys())
            .cloned()
            .collect();
        let mut words = BTreeMap::new();
        for key in keys {
            let left = self.words.get(&key).cloned().or_else(|| {
                self.untouched(&key)
                    .then(|| AbstractValue::constant(U256::ZERO))
            });
            let right = other.words.get(&key).cloned().or_else(|| {
                other
                    .untouched(&key)
                    .then(|| AbstractValue::constant(U256::ZERO))
            });
            if let (Some(left), Some(right)) = (left, right) {
                words.insert(key, join(&left, &right)?);
            }
        }
        self.word_bounds.retain(|key, range| {
            if !words.contains_key(key) {
                return false;
            }
            if let Some(other) = other.word_bounds.get(key) {
                range.0 = range.0.min(other.0);
                range.1 = range.1.max(other.1);
                true
            } else {
                false
            }
        });
        self.pointer_words.retain(|key, pointer| {
            words.contains_key(key) && other.pointer_words.get(key) == Some(pointer)
        });
        self.words.replace(words);
        self.bytes.merge(&other.bytes);
        if self.active_size != other.active_size {
            self.active_size = None;
        }
        self.zero &= other.zero;
        if self.zero {
            for (start, end) in &other.written {
                self.mark_written(*start, *end);
            }
        } else {
            self.written.clear();
        }
        Some(())
    }
    pub fn merge_work(&self, other: &Self) -> usize {
        let keys = self.words.len().saturating_add(other.words.len());
        let ranges = self.written.len().saturating_add(other.written.len());
        self.words
            .work()
            .saturating_add(other.words.work())
            .saturating_mul(cost::tree_work(keys).saturating_add(1))
            .saturating_mul(16)
            .saturating_add(keys.saturating_mul(ranges).saturating_mul(8))
            // Repeated ordered interval insertion is bounded quadratically.
            .saturating_add(ranges.saturating_mul(ranges).saturating_mul(8))
            .saturating_add(self.bytes.merge_work(&other.bytes))
    }
    pub fn work_size(&self) -> usize {
        self.words
            .work()
            .saturating_add(self.written.len().saturating_mul(4))
            .saturating_add(self.bytes.work_size())
            .saturating_add(self.word_bounds.len().saturating_mul(8))
            .saturating_add(
                self.pointer_words
                    .values()
                    .fold(0usize, |n, p| n.saturating_add(p.work())),
            )
            .saturating_add(2)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Storage {
    pub slots: Words,
}
impl Storage {
    pub fn read(&self, address: Option<&Address>) -> AbstractValue {
        address
            .and_then(|address| self.slots.get(address))
            .cloned()
            .unwrap_or_else(AbstractValue::top)
    }
    pub fn write(&mut self, address: Option<Address>, value: AbstractValue) {
        let Some(address) = address else {
            self.slots.clear();
            return;
        };
        self.slots.retain(
            |old, _| matches!((old, &address), (Address::Exact(a), Address::Exact(b)) if a != b),
        );
        self.slots.insert(address, value);
    }
    pub fn merge(
        &mut self,
        other: &Self,
        mut join: impl FnMut(&AbstractValue, &AbstractValue) -> Option<AbstractValue>,
    ) -> Option<()> {
        let mut slots = BTreeMap::new();
        for (key, left) in self.slots.iter() {
            if let Some(right) = other.slots.get(key) {
                slots.insert(key.clone(), join(left, right)?);
            }
        }
        self.slots.replace(slots);
        Some(())
    }
    pub fn merge_work(&self, other: &Self) -> usize {
        self.slots
            .work()
            .saturating_add(other.slots.work())
            .saturating_mul(
                cost::tree_work(self.slots.len().saturating_add(other.slots.len()))
                    .saturating_add(1),
            )
            .saturating_mul(16)
    }
    pub fn work_size(&self) -> usize {
        self.slots.work()
    }
}
fn map_work(map: &BTreeMap<Address, AbstractValue>) -> usize {
    map.iter().fold(1usize, |work, (address, value)| {
        work.saturating_add(address.work_size())
            .saturating_add(value.clone_work())
            .saturating_add(value.work_size())
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct State {
    /// One persistent immutable indirect-jump choice; other inputs stay independent.
    pub dispatch: Option<(usize, usize)>,
    /// Last proved operand producer, preserved through intermediate blocks.
    pub producer_phase: Option<(usize, bool)>,
    /// Every fresh EVM frame starts with an empty return buffer (EIP-211).
    pub empty_return_data: bool,
    pub bounds: Snapshot<super::bounds::Bounds>,
    pub stack: Stack,
    pub memory: Snapshot<Memory>,
    pub storage: Snapshot<Storage>,
    pub transient: Snapshot<Storage>,
    pub relations: Snapshot<RelationState>,
}
impl State {
    pub fn new() -> Self {
        Self {
            dispatch: None,
            producer_phase: None,
            empty_return_data: true,
            bounds: super::bounds::Bounds::default().into(),
            stack: Stack::default(),
            memory: Memory::new().into(),
            // An arbitrary runtime invocation can be reentrant, including into
            // an existing transient plane. Neither initial plane is all-zero.
            storage: Storage::default().into(),
            transient: Storage::default().into(),
            relations: RelationState::default().into(),
        }
    }
    pub fn work_size(&self) -> usize {
        self.stack
            .work()
            .saturating_add(
                self.bounds
                    .quote(super::bounds::Bounds::work_size)
                    .saturating_mul(4),
            )
            .saturating_add(self.memory.quote(Memory::work_size))
            .saturating_add(self.storage.quote(Storage::work_size))
            .saturating_add(self.transient.quote(Storage::work_size))
            .saturating_add(
                self.relations
                    .quote(RelationState::work_size)
                    .saturating_mul(4),
            )
    }
    pub fn merge_work(&self, other: &Self) -> usize {
        self.work_size()
            .saturating_add(other.work_size())
            .saturating_mul(8)
            .saturating_add(self.memory.merge_work(&other.memory))
            .saturating_add(self.storage.merge_work(&other.storage))
            .saturating_add(self.transient.merge_work(&other.transient))
            .saturating_add(
                self.relations
                    .work_size()
                    .saturating_add(other.relations.work_size())
                    .saturating_mul(
                        cost::tree_work(self.relations.len().saturating_add(other.relations.len()))
                            .saturating_add(1),
                    )
                    .saturating_mul(8),
            )
    }
    /// Reserve the actual operand footprint and the planes accessed by this
    /// instruction. An arithmetic operation never scans or clones every word
    /// of memory. Full state merges, branch copies and relations have their
    /// own reservations at the corresponding solver boundaries.
    pub fn instruction_work(
        &self,
        instruction: &evm_bytecode::Instruction,
        effects: &crate::Effects,
    ) -> usize {
        let depth = match instruction.opcode {
            0x80..=0x8f => usize::from(instruction.opcode - 0x7f),
            0x90..=0x9f => usize::from(instruction.opcode - 0x8e),
            _ => instruction.stack_io().0,
        };
        let mut work = self
            .stack
            .iter()
            .rev()
            .take(depth)
            .fold(self.stack.mutation_work().saturating_add(16), |n, cell| {
                n.saturating_add(cell.quote())
            });
        if effects.memory_read || effects.memory_write {
            work = work.saturating_add(
                self.memory
                    .quote(Memory::work_size)
                    .saturating_mul(cost::tree_work(self.memory.words.len()).saturating_add(1)),
            );
        }
        if effects.storage_read || effects.storage_write {
            work = work.saturating_add(
                self.storage
                    .quote(Storage::work_size)
                    .saturating_mul(cost::tree_work(self.storage.slots.len()).saturating_add(1)),
            );
        }
        if effects.transient_read || effects.transient_write {
            work = work.saturating_add(
                self.transient
                    .quote(Storage::work_size)
                    .saturating_mul(cost::tree_work(self.transient.slots.len()).saturating_add(1)),
            );
        }
        work.saturating_mul(8)
    }
    /// Runtime identities describe one block execution, never a stored entry.
    pub fn forget_runtime(&mut self) {
        if self.bounds.has_predicates() {
            self.bounds.forget_predicates();
        }
        self.stack.forget_runtime();
        if self.memory.words.has_runtime() {
            self.memory.words.forget_runtime();
        }
        if self.storage.slots.has_runtime() {
            self.storage.slots.forget_runtime();
        }
        if self.transient.slots.has_runtime() {
            self.transient.slots.forget_runtime();
        }
    }
}
