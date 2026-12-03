//! Partition by stack-carried control literals and by fixed words used for
//! indirect returns. A discarded stack tail has no influence on later choices.
mod demand;
mod discriminants;
mod producer;

use super::state::Cell;
use crate::U256;

pub(super) use demand::ContextDemand;
pub(super) use discriminants::{Discriminant, compute as immutable_discriminants};
pub(super) use producer::Producer;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ContextKey {
    original: usize,
    height: usize,
    continuations: Vec<(usize, usize)>,
    memory_returns: Vec<(U256, usize)>,
    dispatch: Option<(usize, usize)>,
    producer: Option<(usize, bool)>,
    phase: Option<(usize, bool)>,
}

impl ContextKey {
    pub(super) fn new(original: usize, stack: &[Cell], memory_returns: Vec<(U256, usize)>) -> Self {
        Self {
            original,
            height: stack.len(),
            continuations: stack
                .iter()
                .enumerate()
                .filter_map(|(slot, cell)| cell.control.map(|pc| (slot, pc)))
                .collect(),
            memory_returns,
            dispatch: None,
            producer: None,
            phase: None,
        }
    }
    pub(super) fn with_producer(mut self, producer: Option<(usize, bool)>) -> Self {
        self.producer = producer;
        self
    }
    pub(super) fn with_phase(mut self, phase: Option<(usize, bool)>) -> Self {
        self.phase = phase;
        self
    }
    pub(super) fn phase(&self) -> Option<(usize, bool)> {
        self.phase
    }
    pub(super) fn producer(&self) -> Option<(usize, bool)> {
        self.producer
    }
    pub(super) fn with_dispatch(mut self, dispatch: Option<(usize, usize)>) -> Self {
        self.dispatch = dispatch;
        self
    }
}
