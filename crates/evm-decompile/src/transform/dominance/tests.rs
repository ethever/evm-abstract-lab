//! Scheduling preserves the complete equation, including unreachable cycles.
use super::*;
use crate::Terminator;
use crate::{Block, Cancellation, Config, Edge, EdgeKind, Fork, Input};

fn graph(n: u64, links: &[(u64, u64)]) -> Ir {
    let mut ir = Ir {
        entry: Some(EntityId(1)),
        ..Ir::default()
    };
    for id in 1..=n {
        ir.blocks.push(Block {
            id: EntityId(id),
            source: None,
            parameters: Vec::new(),
            memory_parameter: EntityId(1000 + id),
            effect_parameter: EntityId(2000 + id),
            operations: Vec::new(),
            terminator: Terminator::Pending,
        });
    }
    for (index, &(from, to)) in links.iter().enumerate() {
        ir.edges.push(Edge {
            id: EntityId(3000 + index as u64),
            from: EntityId(from),
            to: EntityId(to),
            kind: EdgeKind::Fallthrough,
            arguments: Vec::new(),
            memory: EntityId(1000 + from),
            effect: EntityId(2000 + from),
        });
    }
    ir
}

fn reference(ir: &Ir) -> BTreeMap<EntityId, BTreeSet<EntityId>> {
    let all: BTreeSet<_> = ir.blocks.iter().map(|block| block.id).collect();
    let mut dom: BTreeMap<_, _> = all
        .iter()
        .map(|&id| {
            (
                id,
                if Some(id) == ir.entry {
                    BTreeSet::from([id])
                } else {
                    all.clone()
                },
            )
        })
        .collect();
    loop {
        let mut changed = false;
        for &id in &all {
            if Some(id) == ir.entry {
                continue;
            }
            let predecessors: Vec<_> = ir
                .edges
                .iter()
                .filter(|edge| edge.to == id)
                .map(|edge| edge.from)
                .collect();
            let mut next = predecessors
                .first()
                .map(|id| dom[id].clone())
                .unwrap_or_default();
            for predecessor in predecessors.iter().skip(1) {
                next = next.intersection(&dom[predecessor]).copied().collect();
            }
            next.insert(id);
            if next != dom[&id] {
                dom.insert(id, next);
                changed = true;
            }
        }
        if !changed {
            return dom;
        }
    }
}

#[test]
fn indexed_schedule_preserves_branches_loops_and_unreachable_components() {
    for mut ir in [
        graph(4, &[(1, 2), (1, 3), (2, 4), (3, 4)]),
        graph(5, &[(1, 2), (2, 3), (3, 2), (2, 4), (4, 5)]),
        graph(5, &[(1, 2), (3, 4), (4, 3)]),
        graph(4, &[(1, 2), (2, 1), (2, 3), (2, 3), (3, 4)]),
    ] {
        for reversed in [false, true] {
            if reversed {
                ir.blocks.reverse();
                ir.edges.reverse();
            }
            let mut owner = Builder::new(
                &Input::new(Vec::new(), Fork::Osaka),
                &Config::default(),
                &Cancellation::new(),
                |_| {},
            );
            assert_eq!(solve(&ir, &mut owner).unwrap().0, reference(&ir));
        }
    }
}

#[test]
fn a_linear_graph_processes_each_nonentry_block_once_regardless_of_storage_order() {
    let links: Vec<_> = (1..96).map(|id| (id, id + 1)).collect();
    for reversed in [false, true] {
        let mut ir = graph(96, &links);
        if reversed {
            ir.blocks.reverse();
        }
        let mut owner = Builder::new(
            &Input::new(Vec::new(), Fork::Osaka),
            &Config::default(),
            &Cancellation::new(),
            |_| {},
        );
        let (actual, statistics) = solve(&ir, &mut owner).unwrap();
        assert_eq!(actual, reference(&ir));
        assert_eq!(statistics.evaluations, 95);
        assert_eq!(statistics.intersections, 0);
    }
}
