//! Complete dominator sets with indexed, successor-driven fixed-point updates.
use super::{BTreeMap, BTreeSet, Builder, EntityId, Ir, Progress};
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Statistics {
    pub evaluations: usize,
    pub intersections: usize,
}

pub(super) fn solve(
    ir: &Ir,
    owner: &mut Builder<impl FnMut(Progress)>,
) -> Option<(BTreeMap<EntityId, BTreeSet<EntityId>>, Statistics)> {
    let n = ir.blocks.len();
    if !owner.pay(
        n.saturating_mul(n)
            .saturating_mul(16)
            .saturating_add(n.saturating_add(ir.edges.len()).saturating_mul(8)),
    ) {
        return None;
    }
    let blocks: BTreeMap<_, _> = ir
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| (block.id, index))
        .collect();
    let entry = ir.entry.and_then(|id| blocks.get(&id).copied());
    let mut predecessors = vec![Vec::new(); n];
    let mut successors = vec![Vec::new(); n];
    for edge in &ir.edges {
        let (from, to) = (*blocks.get(&edge.from)?, *blocks.get(&edge.to)?);
        predecessors[to].push(from);
        successors[from].push(to);
    }
    let all: BTreeSet<_> = blocks.keys().copied().collect();
    // None is the universal initial fact. Most source CFGs have small final
    // ancestor sets; allocating a full V-by-V matrix before shrinking them is
    // unnecessary. Materialize universal sets only if an unreachable component
    // actually retains that fixed point in the public result.
    let mut dominators = vec![None; n];
    if let Some(entry) = entry {
        dominators[entry] = Some(BTreeSet::from([ir.blocks[entry].id]));
    }

    // Entry reverse postorder solves an acyclic graph in one pass. Retain the
    // universal initial fact for unreachable components: closed cycles must
    // keep the same greatest fixed point as the previous whole-graph solver.
    let mut order = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    for root in entry.into_iter().chain(0..n) {
        if seen[root] {
            continue;
        }
        let start = order.len();
        let mut pending = vec![(root, 0)];
        seen[root] = true;
        while let Some((index, cursor)) = pending.last_mut() {
            if let Some(&next) = successors[*index].get(*cursor) {
                *cursor += 1;
                if !seen[next] {
                    seen[next] = true;
                    pending.push((next, 0));
                }
            } else {
                order.push(pending.pop()?.0);
            }
        }
        order[start..].reverse();
    }
    let mut pending: VecDeque<_> = order.into_iter().filter(|id| Some(*id) != entry).collect();
    let mut queued = vec![true; n];
    let mut statistics = Statistics::default();
    while let Some(index) = pending.pop_front() {
        queued[index] = false;
        let work = predecessors[index].iter().fold(
            dominators[index]
                .as_ref()
                .map_or(0, BTreeSet::len)
                .saturating_add(1),
            |work, predecessor| {
                work.saturating_add(
                    dominators[*predecessor]
                        .as_ref()
                        .map_or(0, BTreeSet::len)
                        .saturating_mul(2),
                )
            },
        );
        if !owner.pay(work.saturating_add(successors[index].len())) {
            return None;
        }
        statistics.evaluations += 1;
        let mut finite = predecessors[index]
            .iter()
            .filter_map(|&predecessor| dominators[predecessor].as_ref());
        let mut next = if let Some(first) = finite.next() {
            let mut set = first.clone();
            for predecessor in finite {
                statistics.intersections += 1;
                set = set.intersection(predecessor).copied().collect();
            }
            Some(set)
        } else if predecessors[index].is_empty() {
            Some(BTreeSet::new())
        } else {
            None
        };
        if let Some(next) = &mut next {
            next.insert(ir.blocks[index].id);
        }
        if dominators[index] != next {
            dominators[index] = next;
            for &successor in &successors[index] {
                if Some(successor) != entry && !queued[successor] {
                    queued[successor] = true;
                    pending.push_back(successor);
                }
            }
        }
    }
    Some((
        ir.blocks
            .iter()
            .map(|block| block.id)
            .zip(dominators)
            .map(|(id, set)| (id, set.unwrap_or_else(|| all.clone())))
            .collect(),
        statistics,
    ))
}

#[cfg(test)]
mod tests;
