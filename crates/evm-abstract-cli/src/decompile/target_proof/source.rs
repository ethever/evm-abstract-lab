//! Validate the stack def-use equations and physical branch/fallthrough coverage
//! that the independent upper-bound calculation relies on. A valid witness for
//! one retained arm cannot make a missing predecessor sound.
use super::upper::Checker;
use evm_bytecode::Program;
use evm_decompile::{Block, Edge, EdgeKind, EntityId, ExitKind, Stage, Terminator};
use std::collections::{BTreeMap, BTreeSet};
#[derive(serde::Serialize)]
pub(super) struct Failure {
    pub pc: Option<usize>,
    pub reason: &'static str,
}
pub(super) fn check(
    stage: &Stage,
    program: &Program,
    blocks: &BTreeMap<EntityId, &Block>,
    edges: &BTreeMap<EntityId, &Edge>,
    upper: &mut Checker<'_>,
) -> Result<(), Failure> {
    if blocks.len() != stage.ir.blocks.len() || edges.len() != stage.ir.edges.len() {
        return Err(Failure {
            pc: None,
            reason: "duplicate block or edge ID",
        });
    }
    if program.blocks().is_empty() {
        return (blocks.is_empty() && edges.is_empty() && stage.ir.entry.is_none())
            .then_some(())
            .ok_or(Failure {
                pc: None,
                reason: "decoded empty input has a nonempty CFG",
            });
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
        return Err(Failure {
            pc: Some(0),
            reason: "entry block does not start at PC zero with an empty stack",
        });
    }
    let raw_index: BTreeMap<_, _> = program
        .blocks()
        .iter()
        .enumerate()
        .map(|(i, b)| (b.start_pc, i))
        .collect();
    for b in &stage.ir.blocks {
        let Some(index) = b.source.and_then(|s| raw_index.get(&s.pc)).copied() else {
            return Err(Failure {
                pc: b.source.map(|span| span.pc),
                reason: "no corresponding decoded block",
            });
        };
        if !b.parameters.iter().all(|id| words.insert(*id)) {
            return Err(Failure {
                pc: b.source.map(|span| span.pc),
                reason: "stack parameter is defined twice",
            });
        }
        let raw = &program.blocks()[index];
        let mut stack = b.parameters.clone();
        let mut fault = false;
        for (i, ins) in raw.instructions.iter().enumerate() {
            let Some(op) = b.operations.get(i) else {
                return Err(Failure {
                    pc: Some(ins.pc),
                    reason: "missing instruction",
                });
            };
            if ins.opcode != op.opcode || !op.source.is_some_and(|s| s.pc == ins.pc) {
                return Err(Failure {
                    pc: Some(ins.pc),
                    reason: "instruction opcode or PC mismatch",
                });
            }
            if !op.outputs.iter().all(|id| words.insert(*id)) {
                return Err(Failure {
                    pc: Some(ins.pc),
                    reason: "word output is defined twice",
                });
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
                    return Err(Failure {
                        pc: Some(ins.pc),
                        reason: "source stack fault and recovered terminator disagree",
                    });
                }
                fault = true;
                break;
            }
            match c {
                0x80..=0x8f => {
                    let id = stack[stack.len() - need];
                    if op.inputs != [id] || !op.outputs.is_empty() {
                        return Err(Failure {
                            pc: Some(ins.pc),
                            reason: "DUP input disagrees with the source stack",
                        });
                    }
                    stack.push(id);
                }
                0x90..=0x9f => {
                    let top = stack.len() - 1;
                    let other = stack.len() - need;
                    if op.inputs != [stack[top], stack[other]] || !op.outputs.is_empty() {
                        return Err(Failure {
                            pc: Some(ins.pc),
                            reason: "SWAP inputs disagree with the source stack",
                        });
                    }
                    stack.swap(top, other);
                }
                _ => {
                    if op.inputs.len() != drop
                        || op.outputs.len() != add
                        || !stack.iter().rev().take(drop).eq(op.inputs.iter())
                    {
                        return Err(Failure {
                            pc: Some(ins.pc),
                            reason: "stack operands or output count disagree with source instruction",
                        });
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
            return Err(Failure {
                pc: Some(raw.start_pc),
                reason: "extra instructions in recovered block",
            });
        }
        for id in b.terminator.edges() {
            let Some(e) = edges.get(&id) else {
                return Err(Failure {
                    pc: Some(raw.start_pc),
                    reason: "terminator refers to a missing edge",
                });
            };
            let Some(dst) = blocks.get(&e.to) else {
                return Err(Failure {
                    pc: Some(raw.start_pc),
                    reason: "edge refers to a missing block",
                });
            };
            if !consumed.insert(id)
                || e.from != b.id
                || e.arguments != stack
                || dst.parameters.len() != stack.len()
            {
                return Err(Failure {
                    pc: Some(raw.start_pc),
                    reason: "edge ownership, successor stack or stack arguments disagree",
                });
            }
        }
        let Some(last) = b.operations.last() else {
            return Err(Failure {
                pc: Some(raw.start_pc),
                reason: "missing terminator instruction",
            });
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
            return Err(Failure {
                pc: last.source.map(|s| s.pc),
                reason: "declared invalid target is a decoded JUMPDEST",
            });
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
            return Err(Failure {
                pc: last.source.map(|s| s.pc),
                reason: "independent check of the terminator, branch condition or physical successor failed",
            });
        }
    }
    (consumed.len() == edges.len())
        .then_some(())
        .ok_or(Failure {
            pc: None,
            reason: "CFG contains an edge absent from every terminator",
        })
}
