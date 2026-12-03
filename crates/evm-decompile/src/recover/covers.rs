//! Complete optional observation covers, independent of the numeric set cap.
//! A cover describes every value in this execution state. Unknown incoming
//! observations discard it; historical target witnesses never establish one.
use super::{
    Recovery,
    state::{AbstractValue, Cell},
};
use crate::{Progress, U256};
use analysis_kernel::cost;
use std::{collections::BTreeSet, sync::Arc};

pub(super) type Cover = Arc<[U256]>;

pub(super) struct Observation {
    pub(super) value: AbstractValue,
    pub(super) cover: Option<Cover>,
    pub(super) code_cover: Option<Cover>,
}
impl Observation {
    pub(super) fn numeric(value: AbstractValue) -> Self {
        Self {
            value,
            cover: None,
            code_cover: None,
        }
    }
}

impl<P: FnMut(Progress)> Recovery<'_, P> {
    pub(super) fn complete_cover(
        &mut self,
        value: &AbstractValue,
        observation: Option<&Cover>,
    ) -> Option<Option<Cover>> {
        if let Some(cover) = observation {
            return self.owner.pay(0).then(|| Some(Arc::clone(cover)));
        }
        if !self.owner.pay(value.singleton_work().saturating_add(16)) {
            return None;
        }
        if let Some(value) = value.singleton() {
            return Some(Some(Arc::from([value])));
        }
        let Some(values) = value.constants().filter(|values| !values.is_empty()) else {
            return Some(None);
        };
        if !self.owner.pay(values.len().saturating_mul(8)) {
            return None;
        }
        Some(Some(values.iter().copied().collect::<Vec<_>>().into()))
    }

    pub(super) fn union_covers(
        &mut self,
        left: Option<Cover>,
        right: Option<Cover>,
    ) -> Option<Option<Cover>> {
        let (Some(left), Some(right)) = (left, right) else {
            return Some(None);
        };
        if Arc::ptr_eq(&left, &right) {
            return Some(Some(left));
        }
        let count = left.len().saturating_add(right.len());
        if !self.owner.pay(
            count
                .saturating_mul(cost::tree_work(count).saturating_add(1))
                .saturating_mul(8),
        ) {
            return None;
        }
        let values: BTreeSet<_> = left.iter().chain(right.iter()).copied().collect();
        let limit = self.program.byte_len().max(self.algebra.spec().capacity());
        if values.len() > limit {
            return Some(None);
        }
        Some(Some(values.into_iter().collect::<Vec<_>>().into()))
    }

    pub(super) fn join_cell_covers(&mut self, left: &Cell, right: &Cell) -> Option<Option<Cover>> {
        let left = self.complete_cover(&left.abstract_value, left.cover.as_ref())?;
        let right = self.complete_cover(&right.abstract_value, right.cover.as_ref())?;
        self.union_covers(left, right)
    }

    pub(super) fn operation_cover(
        &mut self,
        opcode: u8,
        args: &[Cell],
        value: &AbstractValue,
        observation: Option<Cover>,
    ) -> Option<Option<Cover>> {
        if value.constants().is_some() {
            return Some(None);
        }
        if let Some(cover) = observation {
            return Some(Some(cover));
        }
        if evm_bytecode::word::arity(opcode) != Some(args.len())
            || !args.iter().any(|arg| arg.cover.is_some())
        {
            return Some(None);
        }
        let limit = self.program.byte_len().max(self.algebra.spec().capacity());
        let mut combinations = 1usize;
        let mut covers = Vec::new();
        for arg in args {
            let Some(cover) = self.complete_cover(&arg.abstract_value, arg.cover.as_ref())? else {
                return Some(None);
            };
            let Some(count) = combinations
                .checked_mul(cover.len())
                .filter(|count| *count <= limit)
            else {
                return Some(None);
            };
            combinations = count;
            covers.push(cover);
        }
        let step = evm_bytecode::word::evaluation_work(opcode)
            .saturating_add(cost::key_insert_work(combinations, 4, 4))
            .saturating_add(args.len().saturating_mul(8));
        if !self
            .owner
            .pay(combinations.saturating_mul(step).saturating_add(16))
        {
            return None;
        }
        let mut values = BTreeSet::new();
        for combination in 0..combinations {
            if !self.owner.pay(0) {
                return None;
            }
            let mut index = combination;
            let mut words = Vec::with_capacity(args.len());
            for cover in &covers {
                words.push(cover[index % cover.len()]);
                index /= cover.len();
            }
            let Ok(result) = evm_bytecode::word::evaluate(opcode, &words) else {
                return Some(None);
            };
            values.insert(result);
        }
        Some(Some(values.into_iter().collect::<Vec<_>>().into()))
    }
}
