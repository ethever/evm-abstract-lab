//! Greatest postdominator fixed point, scheduled from exits toward predecessors.
use super::{BTreeMap, BTreeSet, Builder, EntityId, Ir, Progress, Terminator, VecDeque};

#[derive(Default, Debug)]
pub(super) struct Statistics {
    pub evaluations: usize,
    pub intersections: usize,
    pub set_elements: usize,
}

pub(super) fn solve(
    ir: &Ir,
    owner: &mut Builder<impl FnMut(Progress)>,
) -> Option<(BTreeMap<EntityId, BTreeSet<EntityId>>, Statistics)> {
    let n = ir.blocks.len();
    if !owner.pay(
        n.saturating_mul(n)
            .saturating_mul(16)
            .saturating_add(ir.edges.len().saturating_mul(8)),
    ) {
        return None;
    }
    let exit = EntityId(0);
    let blocks: BTreeMap<_, _> = ir
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| (block.id, index))
        .collect();
    let edges: BTreeMap<_, _> = ir.edges.iter().map(|edge| (edge.id, edge.to)).collect();
    let mut successors = vec![Vec::new(); n];
    let mut predecessors = vec![Vec::new(); n + 1];
    for (index, block) in ir.blocks.iter().enumerate() {
        for edge in block.terminator.edges() {
            if let Some(target) = edges.get(&edge) {
                successors[index].push(*blocks.get(target)?);
            }
        }
        let exceptional = match &block.terminator {
            Terminator::Jump {
                unresolved,
                invalid_targets,
                invalid_fallback,
                ..
            } => *unresolved || *invalid_fallback || !invalid_targets.is_empty(),
            Terminator::Branch {
                unresolved,
                invalid_targets,
                invalid_fallback,
                else_edge,
                ..
            } => {
                *unresolved
                    || *invalid_fallback
                    || !invalid_targets.is_empty()
                    || else_edge.is_none()
            }
            _ => false,
        };
        if successors[index].is_empty() || exceptional {
            successors[index].push(n);
        }
        for &target in &successors[index] {
            predecessors[target].push(index);
        }
    }
    let mut all: BTreeSet<_> = blocks.keys().copied().collect();
    all.insert(exit);
    let mut post = vec![all; n];
    post.push(BTreeSet::from([exit]));

    // Seed once in reverse reachability order. A chain is solved in one pass,
    // regardless of block storage order. Components without an exit are still
    // visited: their universal initial fact preserves the previous greatest
    // fixed point rather than inventing termination for a closed cycle.
    let mut order = Vec::with_capacity(n + 1);
    let mut queued = vec![false; n + 1];
    order.push(n);
    queued[n] = true;
    let mut cursor = 0;
    while cursor < order.len() {
        for &predecessor in &predecessors[order[cursor]] {
            if !queued[predecessor] {
                queued[predecessor] = true;
                order.push(predecessor);
            }
        }
        cursor += 1;
    }
    for index in (0..n).rev() {
        if !queued[index] {
            queued[index] = true;
            order.push(index);
        }
    }
    let mut pending: VecDeque<_> = order.into_iter().skip(1).collect();
    let mut statistics = Statistics::default();
    while let Some(index) = pending.pop_front() {
        queued[index] = false;
        let work = successors[index].iter().fold(1_usize, |work, target| {
            work.saturating_add(post[*target].len())
        });
        if !owner.pay(work.saturating_add(predecessors[index].len())) {
            return None;
        }
        statistics.evaluations += 1;
        statistics.set_elements = statistics.set_elements.saturating_add(work);
        let mut next = post[successors[index][0]].clone();
        for &target in successors[index].iter().skip(1) {
            statistics.intersections += 1;
            next = next.intersection(&post[target]).copied().collect();
        }
        next.insert(ir.blocks[index].id);
        if post[index] != next {
            post[index] = next;
            for &predecessor in &predecessors[index] {
                if !queued[predecessor] {
                    queued[predecessor] = true;
                    pending.push_back(predecessor);
                }
            }
        }
    }
    let result = ir
        .blocks
        .iter()
        .map(|block| block.id)
        .chain([exit])
        .zip(post)
        .collect();
    Some((result, statistics))
}
