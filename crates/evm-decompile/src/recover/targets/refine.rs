//! A normal jump edge establishes equality with its concrete destination.
//! Retain that consequence for trusted immutable terms and current aliases;
//! numeric resemblance or a historical destination witness proves no equality.
use crate::{
    Progress, U256,
    recover::{
        Recovery,
        state::{AbstractValue, Cell, State},
    },
};
use evm_domain::{NumericValue, relational::CheckResult, symbolic::ExprId};
use std::borrow::Cow;

impl<P: FnMut(Progress)> Recovery<'_, P> {
    /// `None` is a resource stop; `Some(None)` is a proved impossible edge.
    pub(in crate::recover) fn jump_state<'a>(
        &mut self,
        state: &'a State,
        target: &Cell,
        target_value: &AbstractValue,
        pc: usize,
        known: bool,
    ) -> Option<Option<Cow<'a, State>>> {
        if !self.owner.pay(state.stack.len().saturating_mul(4)) {
            return None;
        }
        let word = U256::from(pc);
        let expression = (!known).then(|| target_value.expression()).flatten();
        let aliases = state.stack.iter().any(|cell| {
            (cell.value == target.value
                || cell.abstract_value.same_identity(&target.abstract_value))
                && (!known || cell.abstract_value.numeric() != target_value.numeric())
        });
        if expression.is_none() && !aliases {
            return Some(Some(Cow::Borrowed(state)));
        }
        if !self.owner.pay(state.work_size().saturating_mul(8)) {
            return None;
        }
        let mut refined = state.clone();
        if let Some(expression) = expression {
            if !self.owner.pay(
                self.algebra
                    .literal_quote_work(word)
                    .saturating_add(expression.work_size().saturating_mul(8)),
            ) {
                return None;
            }
            let constant = ExprId::constant(word);
            let answer = refined.relations.add_equal_budgeted(
                expression,
                &constant,
                &self.algebra.spec().relations(),
                &mut self.owner.budget,
                self.algebra.borrowed(),
            );
            if !self.shared_complete() {
                return None;
            }
            if answer == Ok(CheckResult::ProvenImpossible) {
                return Some(None);
            }
            // Immutable consequences are queried when values are observed or
            // used as later jump targets. Projecting every dormant stack tail
            // here would repeat the same query for each copied frame slot.
        }
        if aliases {
            for (slot, cell) in refined.stack.iter_mut().enumerate() {
                if cell.value != target.value
                    && !cell.abstract_value.same_identity(&target.abstract_value)
                {
                    continue;
                }
                if known && cell.abstract_value.numeric() == target_value.numeric() {
                    continue;
                }
                if !self.owner.pay(
                    cell.abstract_value
                        .work_size()
                        .saturating_add(self.algebra.literal_quote_work(word)),
                ) {
                    return None;
                }
                if !cell.abstract_value.numeric().contains(word)
                    || !refined.bounds.assume_exact_slot(slot, word)
                {
                    return Some(None);
                }
                cell.abstract_value
                    .replace_numeric_after_singleton(NumericValue::constant(word), Some(word));
                cell.cover = None;
            }
            self.reduce_bounds(&mut refined)?;
        }
        if !self.owner.pay(0) {
            return None;
        }
        Some(Some(if refined == *state {
            Cow::Borrowed(state)
        } else {
            Cow::Owned(refined)
        }))
    }
}
