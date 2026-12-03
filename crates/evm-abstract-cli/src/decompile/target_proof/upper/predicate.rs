//! Branches constrain a carried word only on the specific edge that tested it.
use super::{Bound, Checker, Definition, VALUES};
use evm_decompile::{EdgeKind, EntityId, Ir, Terminator, U256};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) struct Arm {
    owner: EntityId,
    condition: EntityId,
    nonzero: bool,
}

pub(super) fn original_arms(ir: &Ir) -> BTreeMap<EntityId, Arm> {
    let mut arms = BTreeMap::new();
    for block in &ir.blocks {
        let Terminator::Branch {
            condition,
            target,
            then_edges,
            else_edge: Some(zero),
            unresolved: false,
            ..
        } = &block.terminator
        else {
            continue;
        };
        let Some(op) = block.operations.last() else {
            continue;
        };
        // Both outcomes are represented without asking for a proof of the
        // condition. The source check verifies each edge's owner, role, raw
        // JUMPI, stack operands and destination before any report can pass.
        if op.opcode != 0x57 || op.inputs != [*target, *condition] || then_edges.is_empty() {
            continue;
        }
        let on = |nonzero| Arm {
            owner: block.id,
            condition: *condition,
            nonzero,
        };
        arms.insert(*zero, on(false));
        arms.extend(then_edges.iter().map(|&e| (e, on(true))));
    }
    arms
}

impl Checker<'_> {
    pub(super) fn proves_truth(&mut self, id: EntityId, nonzero: bool) -> bool {
        let mut fuel = VALUES;
        self.prove_argument(id, nonzero, &mut Vec::new(), &mut fuel)
    }

    // ISZERO inverts truth, even for arbitrary non-Boolean EVM words.
    // Return the leaf word and the truth it would need. Cycles and depth
    // exhaustion supply no evidence.
    fn basis(&self, mut id: EntityId, mut truth: bool) -> Option<(EntityId, bool)> {
        for _ in 0..64 {
            if let Some(Definition::Op(b, i)) = self.defs.get(&id) {
                let op = &b.operations[*i];
                if op.opcode == 0x15
                    && op.inputs.len() == 1
                    && op
                        .source
                        .and_then(|s| self.raw.get(&s.pc))
                        .is_some_and(|ins| ins.opcode == 0x15)
                {
                    id = op.inputs[0];
                    truth = !truth;
                    continue;
                }
            }
            return Some((id, truth));
        }
        None
    }

    fn prove_argument(
        &mut self,
        id: EntityId,
        truth: bool,
        path: &mut Vec<EntityId>,
        fuel: &mut usize,
    ) -> bool {
        let Some((id, truth)) = self.basis(id, truth) else {
            return false;
        };
        if let Some(&proven) = self.truth_cache.get(&(id, truth)) {
            return proven;
        }
        if *fuel == 0 || path.len() >= 64 || path.contains(&id) {
            return false;
        }
        *fuel -= 1;
        if matches!(self.word(id), Bound::Words(xs) if !xs.is_empty() && xs.iter().all(|x| (*x != U256::ZERO) == truth))
        {
            self.truth_cache.insert((id, truth), true);
            return true;
        }
        let Some(Definition::Param(block, slot)) = self.defs.get(&id).copied() else {
            self.truth_cache.insert((id, truth), false);
            return false;
        };
        let Some(preds) = self.incoming.get(&block) else {
            return false;
        };
        if self.entry == Some(block) || preds.is_empty() || preds.len() > *fuel {
            return false;
        }
        *fuel -= preds.len();
        let preds = preds.clone();
        path.push(id);
        let proved = preds.into_iter().all(|edge| {
            let Some(&arg) = edge.arguments.get(slot) else {
                return false;
            };
            if let Some(arm) = self.arms.get(&edge.id)
                && arm.owner == edge.from
                && edge.kind
                    == if arm.nonzero {
                        EdgeKind::True
                    } else {
                        EdgeKind::False
                    }
                && let (Some(a), Some(c)) = (
                    self.basis(arg, truth),
                    self.basis(arm.condition, arm.nonzero),
                )
                && a.0 == c.0
            {
                return a.1 == c.1;
            }
            self.prove_argument(arg, truth, path, fuel)
        });
        path.pop();
        // An inconclusive subquery may have run out of fuel or encountered an
        // ancestor. Only a successful predecessor proof is context-independent.
        if proved {
            self.truth_cache.insert((id, truth), true);
        }
        proved
    }
}
