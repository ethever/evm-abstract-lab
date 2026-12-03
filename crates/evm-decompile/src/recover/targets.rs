//! Monotone discovery shared by sibling contexts of the same indirect jump.
//!
//! Only legal destinations contributed by numeric facts or retained witnesses
//! enter a pool. Unresolved contexts subscribe and get woken on growth; they
//! propagate their own frames and keep their unknown exit. Finite contexts never
//! follow sibling targets. Site identity excludes changing numeric facts and
//! separates incompatible input heights and branch roles.

use crate::{EdgeKind, EntityId, Progress, U256, artifact::Builder};
use analysis_kernel::cost;
use evm_bytecode::Program;
use evm_domain::NumericValue;
use std::collections::{BTreeMap, BTreeSet};

mod images;
mod refine;

#[derive(Clone, Default)]
pub(super) struct TargetCandidates {
    pub(super) legal: BTreeSet<usize>,
    pub(super) invalid: BTreeSet<U256>,
}

impl TargetCandidates {
    pub(super) fn is_empty(&self) -> bool {
        self.legal.is_empty() && self.invalid.is_empty()
    }
    pub(super) fn len(&self) -> usize {
        self.legal.len().saturating_add(self.invalid.len())
    }
}

pub(super) struct ClosedTargets {
    pub(super) legal: Vec<usize>,
    pub(super) invalid_fallback: bool,
}

/// A complete decoded-index intersection is useful for PC-sized domains, a
/// proof of no legal target, or a selective result within the finite capacity.
/// Broad address-format guarantees retain the ordinary discovery policy.
pub(super) fn bounded_projection(
    program: &Program,
    numeric: &NumericValue,
    capacity: usize,
    owner: &mut Builder<impl FnMut(Progress)>,
) -> Option<Option<ClosedTargets>> {
    if program.jumpdest_blocks().is_empty() {
        return Some(Some(ClosedTargets {
            legal: Vec::new(),
            invalid_fallback: true,
        }));
    }
    if !owner.pay(numeric.work_size().saturating_add(16)) {
        return None;
    }
    if numeric.is_top() {
        return Some(None);
    }
    let (low, high) = numeric.interval().unsigned_bounds();
    let low = low.max(numeric.known_bits().one());
    let high = high.min(!numeric.known_bits().zero());
    let pc_bits = usize::try_from(
        program
            .byte_len()
            .saturating_sub(1)
            .checked_ilog2()
            .unwrap_or(0),
    )
    .expect("native PC bit width")
    .saturating_add(1)
    .div_ceil(8)
    .saturating_mul(8);
    let pc_max = (U256::from(1) << pc_bits) - U256::from(1);
    let pc_sized = high <= pc_max;
    // Every possible code PC fits in this whole-byte universe. Covering that
    // universe without a lower-bit or congruence restriction proves the numeric
    // guarantee cannot select destinations; avoid even scanning the index.
    if !pc_sized
        && numeric.contains(U256::ZERO)
        && numeric.interval().contains(pc_max)
        && numeric.known_bits().zero() & pc_max == U256::ZERO
        && numeric.congruence().is_top()
    {
        return Some(None);
    }
    if !owner.pay(
        program
            .jumpdest_blocks()
            .len()
            .saturating_mul(numeric.work_size().saturating_add(2)),
    ) {
        return None;
    }
    let legal: Vec<_> = program
        .jumpdest_blocks()
        .keys()
        .copied()
        .filter(|pc| numeric.contains(U256::from(*pc)))
        .collect();
    let all_legal = high
        .checked_sub(low)
        .and_then(|span| span.checked_add(U256::from(1)))
        .is_some_and(|size| size == U256::from(legal.len()));
    let selective = legal.len() <= capacity && legal.len() < program.jumpdest_blocks().len();
    Some(
        (pc_sized || legal.is_empty() || all_legal || selective).then_some(ClosedTargets {
            legal,
            invalid_fallback: !all_legal,
        }),
    )
}

pub(super) struct JumpEdges {
    pub(super) edges: Vec<EntityId>,
    pub(super) unresolved: bool,
    pub(super) invalid_targets: Vec<U256>,
    pub(super) invalid_fallback: bool,
}

impl JumpEdges {
    pub(super) fn absent() -> Self {
        Self {
            edges: Vec::new(),
            unresolved: false,
            invalid_targets: Vec::new(),
            invalid_fallback: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct JumpSite {
    pub(super) original: usize,
    pub(super) height: usize,
    pub(super) kind: EdgeKind,
}

#[derive(Default)]
struct Discovered {
    targets: BTreeSet<usize>,
    subscribers: BTreeSet<usize>,
}

#[derive(Default)]
pub(super) struct TargetPools {
    sites: BTreeMap<JumpSite, Discovered>,
}

impl TargetPools {
    /// Add discovered legal PCs, returning the unresolved contexts to requeue.
    pub(super) fn observe(
        &mut self,
        site: JumpSite,
        targets: &[usize],
        owner: &mut Builder<impl FnMut(Progress)>,
    ) -> Option<Vec<usize>> {
        if targets.is_empty() {
            return Some(Vec::new());
        }
        if !owner.pay(cost::key_lookup_work(self.sites.len(), 3)) {
            return None;
        }
        let (known, subscribers) = self
            .sites
            .get(&site)
            .map_or((0, 0), |s| (s.targets.len(), s.subscribers.len()));
        // Reserve owned insertions and a possible subscriber copy before growth.
        // Each actual wake separately pays the queue's enqueue tariff.
        if !owner.pay(
            targets
                .len()
                .saturating_mul(cost::tree_work(known.saturating_add(targets.len())))
                .saturating_add(subscribers),
        ) {
            return None;
        }
        let discovered = self.sites.entry(site).or_default();
        discovered.targets.extend(targets.iter().copied());
        Some(if discovered.targets.len() != known {
            discovered.subscribers.iter().copied().collect()
        } else {
            Vec::new()
        })
    }

    /// Register an unresolved context and copy the currently discovered PCs.
    pub(super) fn subscribe(
        &mut self,
        site: JumpSite,
        context: usize,
        owner: &mut Builder<impl FnMut(Progress)>,
    ) -> Option<Vec<usize>> {
        if !owner.pay(cost::key_lookup_work(self.sites.len(), 3)) {
            return None;
        }
        let (known, subscribers) = self
            .sites
            .get(&site)
            .map_or((0, 0), |s| (s.targets.len(), s.subscribers.len()));
        if !owner.pay(cost::tree_work(subscribers).saturating_add(known)) {
            return None;
        }
        let discovered = self.sites.entry(site).or_default();
        discovered.subscribers.insert(context);
        Some(discovered.targets.iter().copied().collect())
    }
}
