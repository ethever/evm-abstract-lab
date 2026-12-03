//! Compare scheduling with the original equation on ordinary bounded CFGs.
use super::*;

fn chain(length: u64) -> Ir {
    let mut ir = Ir {
        entry: Some(id(1)),
        ..Ir::default()
    };
    for n in 1..=length {
        ir.blocks.push(Block {
            id: id(n),
            source: None,
            parameters: vec![],
            memory_parameter: id(1000 + n),
            effect_parameter: id(2000 + n),
            operations: vec![],
            terminator: if n == length {
                Terminator::Exit {
                    kind: ExitKind::Stop,
                    values: vec![],
                }
            } else {
                Terminator::Fallthrough { edge: id(3000 + n) }
            },
        });
        if n != length {
            ir.edges.push(Edge {
                id: id(3000 + n),
                from: id(n),
                to: id(n + 1),
                kind: EdgeKind::Fallthrough,
                arguments: vec![],
                memory: id(1000 + n),
                effect: id(2000 + n),
            });
        }
    }
    ir
}

fn reference(ir: &Ir) -> (BTreeMap<EntityId, BTreeSet<EntityId>>, usize, usize) {
    let exit = id(0);
    let all: BTreeSet<_> = ir
        .blocks
        .iter()
        .map(|block| block.id)
        .chain([exit])
        .collect();
    let mut post: BTreeMap<_, _> = all
        .iter()
        .map(|&id| {
            (
                id,
                if id == exit {
                    BTreeSet::from([exit])
                } else {
                    all.clone()
                },
            )
        })
        .collect();
    let mut rounds = 0;
    let mut evaluations = 0;
    loop {
        rounds += 1;
        let mut changed = false;
        for block in &ir.blocks {
            evaluations += 1;
            let mut successors: Vec<_> = block
                .terminator
                .edges()
                .iter()
                .filter_map(|edge| ir.edge(*edge).map(|edge| edge.to))
                .collect();
            let exceptional = match &block.terminator {
                Terminator::Jump {
                    unresolved,
                    invalid_fallback,
                    invalid_targets,
                    ..
                } => *unresolved || *invalid_fallback || !invalid_targets.is_empty(),
                Terminator::Branch {
                    unresolved,
                    invalid_fallback,
                    invalid_targets,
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
            if successors.is_empty() || exceptional {
                successors.push(exit);
            }
            let mut next = post[&successors[0]].clone();
            for target in successors.iter().skip(1) {
                next = next.intersection(&post[target]).copied().collect();
            }
            next.insert(block.id);
            if post[&block.id] != next {
                post.insert(block.id, next);
                changed = true;
            }
        }
        if !changed {
            return (post, rounds, evaluations);
        }
    }
}

#[test]
fn worklist_preserves_sets_for_branches_loops_multiple_exits_and_exceptional_edges() {
    let mut exceptional = chain(4);
    exceptional.blocks[0].terminator = Terminator::Jump {
        target: id(99),
        edges: vec![id(3001)],
        unresolved: false,
        invalid_targets: vec![],
        invalid_fallback: true,
    };
    let mut unresolved = exceptional.clone();
    if let Terminator::Jump {
        unresolved,
        invalid_fallback,
        ..
    } = &mut unresolved.blocks[0].terminator
    {
        *unresolved = true;
        *invalid_fallback = false;
    }
    let mut finite_invalid = exceptional.clone();
    if let Terminator::Jump {
        invalid_targets,
        invalid_fallback,
        ..
    } = &mut finite_invalid.blocks[0].terminator
    {
        invalid_targets.push(crate::U256::from(1));
        *invalid_fallback = false;
    }
    for mut ir in [
        fixture(false, false),
        fixture(false, true),
        fixture(true, false),
        chain(48),
        exceptional,
        unresolved,
        finite_invalid,
    ] {
        for reversed in [false, true] {
            if reversed {
                ir.blocks.reverse();
            }
            let mut owner = Builder::new(
                &Input::new(vec![], Fork::Osaka),
                &Config::default(),
                &Cancellation::new(),
                |_| {},
            );
            let (actual, _) = super::super::postdom::solve(&ir, &mut owner).unwrap();
            assert_eq!(actual, reference(&ir).0);
        }
    }
}

#[test]
fn linear_cfg_needs_one_evaluation_per_block_in_either_storage_order() {
    for length in [32, 64, 128] {
        for reversed in [false, true] {
            let mut ir = chain(length);
            if reversed {
                ir.blocks.reverse();
            }
            let mut owner = Builder::new(
                &Input::new(vec![], Fork::Osaka),
                &Config::default(),
                &Cancellation::new(),
                |_| {},
            );
            let started = std::time::Instant::now();
            let (actual, statistics) = super::super::postdom::solve(&ir, &mut owner).unwrap();
            let elapsed = started.elapsed();
            let (expected, rounds, evaluations) = reference(&ir);
            assert_eq!(actual, expected);
            assert_eq!(statistics.evaluations, length as usize);
            assert_eq!(statistics.intersections, 0);
            eprintln!(
                "postdom blocks={length} reversed={reversed} evaluations={} intersections={} set_elements={} reference_rounds={rounds} reference_evaluations={evaluations} elapsed={elapsed:?}",
                statistics.evaluations, statistics.intersections, statistics.set_elements
            );
        }
    }
}

#[test]
fn cancelled_postdominator_work_does_not_publish_a_partial_fixed_point() {
    let cancel = Cancellation::new();
    let mut owner = Builder::new(
        &Input::new(vec![], Fork::Osaka),
        &Config::default(),
        &cancel,
        |_| {},
    );
    cancel.cancel();
    assert!(super::super::postdom::solve(&chain(8), &mut owner).is_none());
    assert_eq!(owner.artifact.completion, crate::Completion::Cancelled);
}
