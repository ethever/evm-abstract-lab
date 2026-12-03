//! Shared numeric transfers and path consequences for private recovery values.
//!
//! This adapter owns identity qualification and charges the recovery root ledger.
//! A refused optional consequence preserves an upper approximation; only proved
//! branch infeasibility removes an edge. Wire publication never feeds back here.

use super::{
    Recovery,
    state::{AbstractValue, Cell, State},
};
use super::{
    covers::{Cover, Observation},
    state::Address,
};
use crate::{Completion, DiagnosticCode, Progress, U256, ValueFact};
use evm_domain::{
    EvmNumericAlgebra, SummaryConstruction,
    identity::Symbol,
    relational::{CheckResult, EvmValueQuery, intersect_numeric},
};

impl<P: FnMut(Progress)> Recovery<'_, P> {
    /// Export only complete finite covers; a product singleton can exist even
    /// when its finite component has already reached top.
    pub(super) fn value_fact(&mut self, value: &AbstractValue) -> Option<ValueFact> {
        if !self.owner.pay(
            value
                .singleton_work()
                .saturating_add(value.work_size().saturating_mul(8)),
        ) {
            return None;
        }
        if let Some(value) = value.singleton() {
            return Some(ValueFact::Constants(vec![value]));
        }
        // The finite component is already a complete cover of the product.
        // Keeping extra candidates avoids one membership query per candidate.
        Some(value.constants().map_or(ValueFact::Unknown, |constants| {
            ValueFact::Constants(constants.iter().copied().collect())
        }))
    }
    pub(super) fn join_value(
        &mut self,
        left: &AbstractValue,
        right: &AbstractValue,
        widen: bool,
    ) -> Option<AbstractValue> {
        let work = self
            .algebra
            .numeric_algebra()
            .summary_join_work(left.numeric(), right.numeric(), false)
            .saturating_add(
                left.work_size()
                    .saturating_add(right.work_size())
                    .saturating_mul(8),
            );
        if !self.owner.pay(work) {
            return None;
        }
        let joined = self.algebra.join(left, right);
        if !widen {
            return Some(joined);
        }
        if let Some(candidates) = joined.constants() {
            // A complete finite cover enumerates this product's entire concrete
            // denotation after membership filtering. Rebuild its numeric fields
            // through shared joins of exact literals, preserving all metadata.
            // The canonical sets ascend only up to capacity; their other fields
            // depend only on that set, so redundant interval chains cannot grow.
            if !self.owner.pay(
                candidates
                    .len()
                    .saturating_mul(joined.numeric().work_size()),
            ) {
                return None;
            }
            let mut canonical = None;
            for candidate in candidates {
                if !self.owner.pay(0) {
                    return None;
                }
                if !joined.numeric().contains(*candidate) {
                    continue;
                }
                if !self.owner.pay(self.algebra.literal_quote_work(*candidate)) {
                    return None;
                }
                let literal = evm_domain::NumericValue::constant(*candidate);
                canonical = Some(if let Some(previous) = canonical {
                    if !self.owner.pay(
                        self.algebra
                            .numeric_algebra()
                            .summary_join_work(&previous, &literal, false),
                    ) {
                        return None;
                    }
                    self.algebra
                        .numeric_algebra()
                        .join_numeric(&previous, &literal)
                } else {
                    literal
                });
            }
            // An empty optional projection never invents a bottom state.
            return Some(match canonical {
                Some(numeric) => joined.with_numeric(numeric),
                None => joined,
            });
        }
        if !self.owner.pay(
            self.algebra
                .numeric_algebra()
                .summary_join_work(left.numeric(), joined.numeric(), true)
                .saturating_add(
                    left.work_size()
                        .saturating_add(joined.work_size())
                        .saturating_mul(8),
                ),
        ) {
            return None;
        }
        // Once the finite cover exceeds capacity, its Top is absorbing at
        // later entry joins. The shared procedure policy also prevents
        // interval-implied bits from undoing acceleration of moving loops.
        Some(self.algebra.widen_procedure(left, &joined))
    }
    /// Shared helpers charge this run's root ledger directly. Its refusal bit
    /// must be surfaced even when a subsequent zero-sized charge would fit.
    pub(super) fn shared_complete(&mut self) -> bool {
        if !self.owner.pay(0) {
            return false;
        }
        if self.owner.budget.exhausted() {
            self.owner.stop(
                Completion::Limited,
                DiagnosticCode::Limit,
                "shared abstract semantics exhausted logical work",
            );
            return false;
        }
        true
    }
    pub(super) fn refine_value(
        &mut self,
        value: &mut AbstractValue,
        relations: &evm_domain::relational::RelationState,
    ) -> bool {
        if relations.is_empty() || value.expression().is_none() {
            return true;
        }
        if !self.owner.pay(value.singleton_work()) {
            return false;
        }
        if value.singleton().is_some() {
            return true;
        }
        let expression = value.expression().expect("checked expression").clone();
        let limits = self.algebra.spec().relations();
        let query = relations.local_value_budgeted(
            &expression,
            &limits,
            &mut self.owner.budget,
            self.algebra.borrowed(),
        );
        if !self.shared_complete() {
            return false;
        }
        let bounds = match query {
            EvmValueQuery::Exact(word) => {
                if !self.owner.pay(self.algebra.literal_quote_work(word)) {
                    return false;
                }
                evm_domain::NumericValue::constant(word)
            }
            EvmValueQuery::Bounds(bounds) => *bounds,
            // Only branch feasibility checks eliminate a path. Refusal and
            // optional projection failures retain the original upper bound.
            EvmValueQuery::ProvenImpossible | EvmValueQuery::Undetermined(_) => return true,
        };
        if !self.owner.pay(
            self.algebra
                .numeric_algebra()
                .refinement_work(value.numeric(), bounds.work_size())
                .saturating_add(bounds.work_size().saturating_mul(8)),
        ) {
            return false;
        }
        if let Some(numeric) = intersect_numeric(value.numeric(), &bounds, self.algebra.borrowed())
        {
            *value = value.clone().with_numeric(numeric);
        }
        true
    }
    fn refine_state(&mut self, state: &mut State) -> bool {
        if state.relations.is_empty() {
            return true;
        }
        for cell in state.stack.iter_mut() {
            if cell.abstract_value.expression().is_some()
                && !self.refine_value(&mut cell.abstract_value, &state.relations)
            {
                return false;
            }
        }
        for value in state
            .memory
            .words
            .values_mut()
            .chain(state.storage.slots.values_mut())
            .chain(state.transient.slots.values_mut())
        {
            if !self.refine_value(value, &state.relations) {
                return false;
            }
        }
        true
    }
    /// `None` is a resource stop; `Some(None)` is a proved infeasible edge.
    pub(super) fn assume_state(
        &mut self,
        state: &State,
        condition: &Cell,
        nonzero: bool,
    ) -> Option<Option<State>> {
        let witness = condition.value;
        let condition = &condition.abstract_value;
        if !self.owner.pay(
            state
                .work_size()
                .saturating_mul(4)
                .saturating_add(condition.singleton_work())
                .saturating_add(condition.work_size()),
        ) {
            return None;
        }
        let possible = if nonzero {
            condition.may_be_nonzero()
        } else {
            condition.may_be_zero()
        };
        if !possible {
            return Some(None);
        }
        let mut state = state.clone();
        if let Some(expression) = condition.expression() {
            let result = state.relations.assume_checked_budgeted(
                expression,
                nonzero,
                &self.algebra.spec().relations(),
                &mut self.owner.budget,
                self.algebra.borrowed(),
            );
            if !self.shared_complete() {
                return None;
            }
            if result == Ok(CheckResult::ProvenImpossible) {
                return Some(None);
            }
            if !self.refine_state(&mut state) {
                return None;
            }
        }
        self.assume_bounds(&mut state, witness, nonzero)?;
        Some(Some(state))
    }
    pub(super) fn operation_value(
        &mut self,
        code: u8,
        immediate: Option<U256>,
        pc: usize,
        args: &[Cell],
        state: &State,
    ) -> Option<Observation> {
        if matches!(code, 0x35 | 0x40 | 0x49 | 0x51 | 0x54 | 0x5c)
            && !self.owner.pay(args[0].abstract_value.singleton_work())
        {
            return None;
        }
        let value = match code {
            0x3d if state.empty_return_data => {
                if !self.owner.pay(self.algebra.literal_quote_work(U256::ZERO)) {
                    return None;
                }
                AbstractValue::constant(U256::ZERO)
            }
            0x5f..=0x7f | 0x58 | 0x38 => {
                let literal = match code {
                    0x58 => U256::from(pc),
                    0x38 => U256::from(self.program.byte_len()),
                    _ => immediate.unwrap_or(U256::ZERO),
                };
                if !self.owner.pay(self.algebra.literal_quote_work(literal)) {
                    return None;
                }
                AbstractValue::constant(literal)
            }
            0x59 => {
                if let Some(size) = state.memory.active_size {
                    if !self.owner.pay(self.algebra.literal_quote_work(size)) {
                        return None;
                    }
                    AbstractValue::constant(size)
                } else {
                    if !self.owner.pay(
                        self.algebra
                            .numeric_algebra()
                            .summary_construction_work(SummaryConstruction::Top),
                    ) {
                        return None;
                    }
                    AbstractValue::top()
                }
            }
            0x51 | 0x54 | 0x5c => {
                // Map hits clone an existing value under instruction_work.
                // Missing observations construct Top or an implicit zero word;
                // reserve both possible native factories before the lookup.
                let factories = self
                    .algebra
                    .numeric_algebra()
                    .summary_construction_work(SummaryConstruction::Top)
                    .saturating_add(if code == 0x51 {
                        self.algebra.literal_quote_work(U256::ZERO)
                    } else {
                        0
                    });
                if !self.owner.pay(factories) {
                    return None;
                }
                if code == 0x51
                    && let Some(pointer) = &args[0].addresses
                    && let Some(value) = self.read_relative(pointer, state)?
                {
                    return Some(value);
                }
                let address = Address::of(&args[0].abstract_value);
                match code {
                    0x51 => {
                        return self.memory_value(
                            &args[0].abstract_value,
                            args[0].cover.as_ref(),
                            state,
                            address,
                            factories,
                        );
                    }
                    0x54 => state.storage.read(address.as_ref()),
                    _ => state.transient.read(address.as_ref()),
                }
            }
            _ if evm_bytecode::word::arity(code).is_some() => {
                let values: Vec<_> = args
                    .iter()
                    .map(|cell| cell.abstract_value.owned())
                    .collect();
                if !self.owner.pay(self.algebra.operation_work(code, &values)) {
                    return None;
                }
                self.algebra.apply(code, &values)
            }
            _ => {
                let symbol = match code {
                    0x30 => Some(Symbol::To),
                    0x32 => Some(Symbol::Origin),
                    0x33 => Some(Symbol::Caller),
                    0x34 => Some(Symbol::CallValue),
                    0x35 => args[0].abstract_value.singleton().map(Symbol::CalldataWord),
                    0x36 => Some(Symbol::CalldataLength),
                    0x3a => Some(Symbol::GasPrice),
                    0x40 => args[0].abstract_value.singleton().map(Symbol::BlockHash),
                    0x41 => Some(Symbol::Coinbase),
                    0x42 => Some(Symbol::Timestamp),
                    0x43 => Some(Symbol::Number),
                    0x44 => Some(Symbol::Prevrandao),
                    0x45 => Some(Symbol::GasLimit),
                    0x46 => Some(Symbol::ChainId),
                    0x48 => Some(Symbol::BaseFee),
                    0x49 => args[0].abstract_value.singleton().map(Symbol::BlobHash),
                    0x4a => Some(Symbol::BlobBaseFee),
                    _ => None,
                };
                let construction = match code {
                    0x30 | 0x32 | 0x33 | 0x41 | 0xf0 | 0xf5 => SummaryConstruction::UnknownAddress,
                    0xf1 | 0xf2 | 0xf4 | 0xfa => SummaryConstruction::UnsignedRange {
                        lower: U256::ZERO,
                        upper: U256::from(1),
                    },
                    _ => SummaryConstruction::Top,
                };
                if !self.owner.pay(
                    self.algebra
                        .numeric_algebra()
                        .summary_construction_work(construction)
                        .saturating_add(32),
                ) {
                    return None;
                }
                let value = match code {
                    0x30 | 0x32 | 0x33 | 0x41 | 0xf0 | 0xf5 => AbstractValue::unknown_address(),
                    0xf1 | 0xf2 | 0xf4 | 0xfa => {
                        AbstractValue::unsigned_range(U256::ZERO, U256::from(1))
                            .expect("boolean range")
                    }
                    _ => AbstractValue::top(),
                };
                // These are immutable values in this one runtime frame. Dynamic
                // observations (GAS/MSIZE/return data/storage/calls) get no term.
                match symbol {
                    Some(symbol) => value.with_symbol(symbol, Some(0)),
                    None if code == 0x35 && args[0].abstract_value.expression().is_some() => {
                        // CALLDATALOAD at an immutable symbolic offset is the
                        // same zero-padded read each time in this EVM frame.
                        let at = args[0].abstract_value.expression().expect("checked offset");
                        if !self.owner.pay(
                            at.work_size()
                                .saturating_add(self.calldata.nodes())
                                .saturating_mul(48),
                        ) {
                            return None;
                        }
                        match evm_domain::symbolic::ExprId::word_read(
                            self.calldata.clone(),
                            at.clone(),
                            self.algebra.spec().relations().expressions(),
                        ) {
                            Ok(term) => value.with_expression(term),
                            Err(_) => value,
                        }
                    }
                    None => value,
                }
            }
        };
        Some(Observation::numeric(value))
    }

    /// Observe every address in a complete finite cover without conflating
    /// independent observations. Exact/trusted address hits retain their
    /// stronger value identity; missing or overlapping candidates still join.
    fn memory_value(
        &mut self,
        offset: &AbstractValue,
        offset_cover: Option<&Cover>,
        state: &State,
        address: Option<Address>,
        factories: usize,
    ) -> Option<Observation> {
        // A proved numeric singleton does not replace the address's immutable
        // identity. A prior symbolic store can hold a stronger observation
        // than the weak concrete-key join for the same refined address.
        if matches!(address, Some(Address::Exact(_)))
            && let Some(expression) = offset.expression().filter(|expression| {
                !matches!(
                    expression.kind(),
                    evm_domain::symbolic::ExprKind::Constant(_)
                )
            })
        {
            if !self.owner.pay(analysis_kernel::cost::key_lookup_work(
                state.memory.words.len(),
                expression.work_size(),
            )) {
                return None;
            }
            let symbolic = Address::expression(expression.clone());
            if state.memory.words.contains_key(&symbolic) {
                return self.memory_observation(state, Some(&symbolic));
            }
        }
        let forwarding = match address.as_ref() {
            Some(Address::Exact(_)) => true,
            Some(address @ Address::Expression(..)) => {
                // This probe is additional to the read already reserved by
                // instruction_work, including comparison of its symbolic key.
                if !self.owner.pay(analysis_kernel::cost::key_lookup_work(
                    state.memory.words.len(),
                    offset.work_size(),
                )) {
                    return None;
                }
                state.memory.words.contains_key(address)
            }
            None => false,
        };
        if forwarding {
            return self.memory_observation(state, address.as_ref());
        }
        let candidates: Vec<_> = if let Some(candidates) = offset_cover {
            if !self.owner.pay(
                candidates
                    .len()
                    .saturating_mul(offset.work_size().saturating_add(8)),
            ) {
                return None;
            }
            candidates
                .iter()
                .copied()
                .filter(|candidate| offset.numeric().contains(*candidate))
                .collect()
        } else if let Some(candidates) = offset.constants().filter(|set| !set.is_empty()) {
            if !self.owner.pay(candidates.len().saturating_mul(4)) {
                return None;
            }
            candidates.iter().copied().collect()
        } else {
            if !state.memory.has_static_bytes() {
                return self.memory_observation(state, address.as_ref());
            }
            let Some(candidates) =
                self.bounded_observation_offsets(offset, state.memory.zero_after())?
            else {
                return self.memory_observation(state, address.as_ref());
            };
            candidates
        };
        if candidates.is_empty() {
            return self.memory_observation(state, address.as_ref());
        }
        // The instruction and its factory reservation cover one read only.
        // Reserve all additional reads/factories and enumeration before the
        // first lookup or clone. Joins keep their existing individual quotes.
        let additional = candidates.len().saturating_sub(1);
        if !self.owner.pay(candidates.len().saturating_add(
            additional.saturating_mul(state.memory.read_work().saturating_add(factories)),
        )) {
            return None;
        }
        let mut result = None;
        let mut result_cover = None;
        let mut from_code = false;
        for candidate in candidates {
            if !self.owner.pay(0) {
                return None;
            }
            let Observation {
                value: observed,
                cover: observed_cover,
                code_cover,
            } = self.memory_observation(state, Some(&Address::Exact(candidate)))?;
            from_code |= code_cover.is_some();
            result = Some(match result {
                Some(previous) => {
                    let joined = self.join_value(&previous, &observed, false)?;
                    result_cover = if joined.constants().is_some() {
                        None
                    } else {
                        let left = self.complete_cover(&previous, result_cover.as_ref())?;
                        let right = self.complete_cover(&observed, observed_cover.as_ref())?;
                        self.union_covers(left, right)?
                    };
                    joined
                }
                None => {
                    result_cover = observed_cover;
                    observed
                }
            });
        }
        // A refused traversal never publishes a finite prefix as complete.
        if !self.owner.pay(0) {
            return None;
        }
        let code_cover = if from_code && let Some(value) = &result {
            self.complete_cover(value, result_cover.as_ref())?
                .filter(|cover| {
                    cover.len() <= self.algebra.spec().fact_limit()
                        && cover.len() <= self.program.byte_len()
                })
        } else {
            None
        };
        result.map(|value| Observation {
            value,
            cover: result_cover,
            code_cover,
        })
    }

    fn memory_observation(
        &mut self,
        state: &State,
        address: Option<&Address>,
    ) -> Option<Observation> {
        if !state.memory.has_static_bytes()
            || address.is_some_and(|address| state.memory.words.contains_key(address))
        {
            return Some(Observation::numeric(state.memory.read(address)));
        }
        let Some(start) = address.and_then(|address| match address {
            Address::Exact(offset) => u64::try_from(*offset).ok(),
            Address::Expression(..) => None,
        }) else {
            return Some(Observation::numeric(state.memory.read(address)));
        };
        let limit = self.algebra.spec().capacity().max(self.program.byte_len());
        if !self.owner.pay(state.memory.work_size().saturating_mul(64)) {
            return None;
        }
        let Some(variants) = state.memory.static_variant_count(start, limit) else {
            return Some(Observation::numeric(state.memory.read(address)));
        };
        if !self.owner.pay(state.memory.static_read_work(variants)) {
            return None;
        }
        let Some(variants) =
            state
                .memory
                .read_static(start, &self.owner.artifact.input.runtime_bytecode, variants)
        else {
            return Some(Observation::numeric(state.memory.read(address)));
        };
        let mut joined = None;
        for variant in &variants {
            if !self.owner.pay(self.algebra.literal_quote_work(*variant)) {
                return None;
            }
            let value = AbstractValue::constant(*variant);
            joined = Some(match joined {
                Some(previous) => self.join_value(&previous, &value, false)?,
                None => value,
            });
        }
        let value = joined.unwrap_or_else(|| state.memory.read(address));
        let code_cover = if !variants.is_empty()
            && variants.len() <= self.algebra.spec().fact_limit()
            && variants.len() <= self.program.byte_len()
            && state.memory.has_code_source(start)
        {
            if !self.owner.pay(variants.len().saturating_mul(4)) {
                return None;
            }
            Some(variants.clone().into())
        } else {
            None
        };
        let cover = (value.constants().is_none() && !variants.is_empty()).then(|| variants.into());
        Some(Observation {
            value,
            cover,
            code_cover,
        })
    }
}
