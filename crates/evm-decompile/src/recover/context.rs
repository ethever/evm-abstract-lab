//! Partition by stack-carried control literals and by fixed words used for
//! indirect returns. A discarded stack tail has no influence on later choices.
mod demand;

use super::state::Cell;
use crate::U256;

pub(super) use demand::ContextDemand;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ContextKey {
    original: usize,
    height: usize,
    continuations: Vec<(usize, usize)>,
    memory_returns: Vec<(U256, usize)>,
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
        }
    }
}
