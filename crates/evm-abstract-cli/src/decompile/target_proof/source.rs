//! Validate the stack def-use equations and physical branch/fallthrough coverage
//! that the independent upper-bound calculation relies on. A valid witness for
//! one retained arm cannot make a missing predecessor sound.
use super::upper::Checker;
use evm_bytecode::Program;
use evm_decompile::{Block, Edge, EdgeKind, EntityId, ExitKind, Stage, Terminator};
use std::collections::{BTreeMap, BTreeSet};
pub(super) fn check(
    stage: &Stage,
    program: &Program,
    blocks: &BTreeMap<EntityId, &Block>,
    edges: &BTreeMap<EntityId, &Edge>,
    upper: &mut Checker<'_>,
) -> bool {
    if blocks.len() != stage.ir.blocks.len() || edges.len() != stage.ir.edges.len() {
        return false;
    }
    if program.blocks().is_empty() {
        return blocks.is_empty() && edges.is_empty() && stage.ir.entry.is_none();
    }
    // The upper bound indexes definitions by word ID. Aliased definitions could
    // otherwise lend one producer's bound to another source instruction.
    let mut words = BTreeSet::new();
    let mut consumed = BTreeSet::new();
    if !stage
        .ir
        .entry
        .and_then(|id| blocks.get(&id))
        .is_some_and(|b| b.parameters.is_empty() && b.source.is_some_and(|s| s.pc == 0))
    {
        return false;
    }
    let raw_index: BTreeMap<_, _> = program
        .blocks()
        .iter()
        .enumerate()
        .map(|(i, b)| (b.start_pc, i))
        .collect();
    for b in &stage.ir.blocks {
        let Some(index) = b.source.and_then(|s| raw_index.get(&s.pc)).copied() else {
            return false;
        };
        if !b.parameters.iter().all(|id| words.insert(*id)) {
            return false;
        }
        let raw = &program.blocks()[index];
        let mut stack = b.parameters.clone();
        let mut fault = false;
        for (i, ins) in raw.instructions.iter().enumerate() {
            let Some(op) = b.operations.get(i) else {
                return false;
            };
            if ins.opcode != op.opcode || !op.source.is_some_and(|s| s.pc == ins.pc) {
                return false;
            }
            if !op.outputs.iter().all(|id| words.insert(*id)) {
                return false;
            }
            let c = op.opcode;
            let (need, drop, add) = match c {
                0x80..=0x8f => (usize::from(c - 0x7f), 0, 1),
                0x90..=0x9f => (usize::from(c - 0x8e), 0, 0),
                _ => {
                    let (d, a) = ins.stack_io();
                    (d, d, a)
                }
            };
            if !ins.is_valid() || stack.len() < need || stack.len() - drop + add > 1024 {
                if !matches!(b.terminator, Terminator::Trap { .. }) || i + 1 != b.operations.len() {
                    return false;
                }
                fault = true;
                break;
            }
            match c {
                0x80..=0x8f => {
                    let id = stack[stack.len() - need];
                    if op.inputs != [id] || !op.outputs.is_empty() {
                        return false;
                    }
                    stack.push(id);
                }
                0x90..=0x9f => {
                    let top = stack.len() - 1;
                    let other = stack.len() - need;
                    if op.inputs != [stack[top], stack[other]] || !op.outputs.is_empty() {
                        return false;
                    }
                    stack.swap(top, other);
                }
                _ => {
                    if op.inputs.len() != drop
                        || op.outputs.len() != add
                        || !stack.iter().rev().take(drop).eq(op.inputs.iter())
                    {
                        return false;
                    }
                    stack.truncate(stack.len() - drop);
                    stack.extend_from_slice(&op.outputs);
                }
            }
        }
        if fault {
            continue;
        }
        if b.operations.len() != raw.instructions.len() {
            return false;
        }
        for id in b.terminator.edges() {
            let Some(e) = edges.get(&id) else {
                return false;
            };
            let Some(dst) = blocks.get(&e.to) else {
                return false;
            };
            if !consumed.insert(id)
                || e.from != b.id
                || e.arguments != stack
                || dst.parameters.len() != stack.len()
            {
                return false;
            }
        }
        let Some(last) = b.operations.last() else {
            return false;
        };
        let next = program.blocks().get(index + 1).map(|b| b.start_pc);
        let edge_to = |id: &EntityId, kind: EdgeKind, pc: Option<usize>| {
            edges.get(id).is_some_and(|e| {
                e.kind == kind && blocks.get(&e.to).and_then(|dst| dst.source).map(|s| s.pc) == pc
            })
        };
        let taken_edges = |ids: &[EntityId], kind: EdgeKind| {
            let mut pcs = BTreeSet::new();
            ids.iter().all(|id| {
                let e = edges[id];
                let pc = blocks[&e.to].source.map(|span| span.pc);
                e.kind == kind
                    && pc.is_some_and(|pc| {
                        program.jumpdest_blocks().contains_key(&pc) && pcs.insert(pc)
                    })
            })
        };
        if let Terminator::Jump {
            invalid_targets, ..
        }
        | Terminator::Branch {
            invalid_targets, ..
        } = &b.terminator
            && invalid_targets.iter().any(|value| {
                usize::try_from(*value).is_ok_and(|pc| program.jumpdest_blocks().contains_key(&pc))
            })
        {
            return false;
        }
        let valid = match (&b.terminator, last.opcode) {
            (Terminator::Jump { target, edges, .. }, 0x56) => {
                *target == last.inputs[0] && taken_edges(edges, EdgeKind::Jump)
            }
            (Terminator::Jump { target, edges, .. }, 0x57) => {
                *target == last.inputs[0]
                    && taken_edges(edges, EdgeKind::True)
                    && upper.must_be_nonzero(last.inputs[1])
            }
            (
                Terminator::Branch {
                    target,
                    condition,
                    then_edges,
                    else_edge,
                    ..
                },
                0x57,
            ) => {
                *target == last.inputs[0]
                    && *condition == last.inputs[1]
                    && taken_edges(then_edges, EdgeKind::True)
                    && match else_edge {
                        Some(id) => next.is_some() && edge_to(id, EdgeKind::False, next),
                        None => next.is_none() || upper.must_be_nonzero(*condition),
                    }
            }
            (Terminator::Fallthrough { edge }, 0x57) => {
                next.is_some()
                    && edge_to(edge, EdgeKind::False, next)
                    && upper.must_be_zero(last.inputs[1])
            }
            (
                Terminator::Exit {
                    kind: ExitKind::EndOfCode,
                    values,
                },
                0x57,
            ) => next.is_none() && values.is_empty() && upper.must_be_zero(last.inputs[1]),
            (Terminator::Exit { kind, values }, op @ (0x00 | 0xf3 | 0xfd | 0xff)) => {
                *kind
                    == match op {
                        0x00 => ExitKind::Stop,
                        0xf3 => ExitKind::Return,
                        0xfd => ExitKind::Revert,
                        _ => ExitKind::SelfDestruct,
                    }
                    && *values == last.inputs
            }
            (_, 0x00 | 0x56 | 0x57 | 0xf3 | 0xfd | 0xff) => false,
            (Terminator::Fallthrough { edge }, _) => {
                next.is_some() && edge_to(edge, EdgeKind::Fallthrough, next)
            }
            (
                Terminator::Exit {
                    kind: ExitKind::EndOfCode,
                    values,
                },
                _,
            ) => next.is_none() && values.is_empty(),
            _ => false,
        };
        if !valid {
            return false;
        }
    }
    consumed.len() == edges.len()
}
