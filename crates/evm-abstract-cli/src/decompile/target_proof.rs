//! Strict audit of a freshly produced Baseline. Recovery supplies the upper
//! bound. Only separately replayed, taken EVM transfers supply the lower
//! bound; a syntactic JUMPDEST, an untaken branch or an SSA value is not a
//! witness. Copies of the same source PC have distinct obligations.
mod reference;
mod source;
mod upper;
use alloy_primitives::{Address, Bytes, U256};
use evm_decompile::{
    Artifact, Completion, EdgeKind, EntityId, Stage, StageKind, Terminator, ValidationStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Case {
    #[serde(default)]
    calldata: Bytes,
    #[serde(default = "default_caller")]
    caller: Address,
    #[serde(default)]
    address: Option<Address>,
    #[serde(default)]
    coinbase: Option<Address>,
    #[serde(default)]
    value: U256,
}
fn default_caller() -> Address {
    Address::with_last_byte(0x80)
}
impl Default for Case {
    fn default() -> Self {
        Self {
            caller: default_caller(),
            address: None,
            coinbase: None,
            calldata: Bytes::new(),
            value: U256::ZERO,
        }
    }
}
/// Proposals supply inputs only. Their target sets never enter the upper or
/// lower bound directly: the fork-specific VM must execute each claimed edge.
pub(super) fn proposals(input: &evm_decompile::Input) -> Vec<Case> {
    let mut cases = vec![Case::default()];
    // Sender- or state-dependent entry reachability needs supplied evidence.
    // Automatic proposals here exercise ordinary calldata dispatch only.
    let Ok(program) = evm_bytecode::Program::decode_with_fork(&input.runtime_bytecode, input.fork)
    else {
        return cases;
    };
    let Some(entry) = program.blocks().first() else {
        return cases;
    };
    let ops = &entry.instructions;
    if ops.last().is_some_and(|i| i.opcode == 0x56) && ops.iter().any(|i| i.opcode == 0x35) {
        if ops.iter().any(|i| i.opcode == 0x39) {
            // Small selector residues cover many compact code tables. A run
            // that does not reach a particular table entry proves nothing.
            for selector in 0_u32..256 {
                cases.push(Case {
                    calldata: Bytes::copy_from_slice(&selector.to_be_bytes()),
                    ..Case::default()
                });
            }
        } else if ops.iter().any(|i| i.opcode == 0x1a || i.opcode == 0x1c) {
            for &dest in program.jumpdest_blocks().keys() {
                if let Ok(byte) = u8::try_from(dest) {
                    cases.push(Case {
                        calldata: Bytes::from(vec![byte]),
                        ..Case::default()
                    });
                }
            }
        }
    }
    cases
}

#[derive(Serialize)]
struct Destination {
    pc: usize,
    witness: Option<usize>,
}
#[derive(Serialize)]
struct Site {
    block: EntityId,
    source_pc: usize,
    covered: bool,
    upper_evidence: &'static str,
    destinations: Vec<Destination>,
    exceptional_candidate: bool,
    exceptional_witness: Option<usize>,
}
impl Site {
    fn exact(&self) -> bool {
        self.covered
            && self.destinations.iter().all(|d| d.witness.is_some())
            && (!self.exceptional_candidate || self.exceptional_witness.is_some())
    }
}

/// Audit a batch product after the worker has checked its complete text export.
pub(crate) fn batch_target_failure(artifact: &Artifact) -> Option<serde_json::Value> {
    let report = Report::check(artifact, true, &proposals(&artifact.input));
    if report.exact_complete {
        return None;
    }
    use serde_json::json;
    let reason = if !report.pipeline_complete {
        json!({ "kind": "pipeline_incomplete" })
    } else if let Some(failure) = report.source_failure {
        json!({ "kind": "independent_source_check_unproved", "pc": failure.pc, "detail": failure.reason })
    } else if let Some(site) = report.sites.iter().find(|site| !site.covered) {
        json!({ "kind": "target_upper_bound_unproved", "pc": site.source_pc, "block": site.block, "detail": site.upper_evidence })
    } else if let Some((case, detail)) = report.rejected_witnesses.first() {
        json!({ "kind": "rejected_witness", "case": case, "detail": detail })
    } else if let Some(site) = report.sites.iter().find(|site| !site.exact()) {
        let target = site.destinations.iter().find(|d| d.witness.is_none());
        json!({
            "kind": "missing_reachability_witness",
            "pc": site.source_pc,
            "block": site.block,
            "missing_target_pc": target.map(|d| d.pc),
            "missing_invalid_jump": site.exceptional_candidate && site.exceptional_witness.is_none()
        })
    } else {
        json!({ "kind": "target_proof_incomplete" })
    };
    Some(reason)
}

#[derive(Serialize)]
pub(super) struct Report {
    artifact_id: evm_decompile::ArtifactId,
    reference_model: &'static str,
    execution_domain: evm_decompile::ExecutionDomain,
    fork: evm_decompile::Fork,
    reference_cases: Vec<Case>,
    transaction_gas_limit: u64,
    pub(super) exact_complete: bool,
    pipeline_complete: bool,
    text_complete: bool,
    site_count: usize,
    exact_sites: usize,
    source_checked: bool,
    source_failure: Option<source::Failure>,
    rejected_witnesses: Vec<(usize, String)>,
    sites: Vec<Site>,
}
impl Report {
    pub(super) fn check(a: &Artifact, text_complete: bool, cases: &[Case]) -> Self {
        let pipeline_complete = a.completion == Completion::Complete
            && a.current().is_some_and(|s| s.kind == StageKind::Lifted)
            && a.stages
                .iter()
                .all(|s| s.validation.status == ValidationStatus::Passed);
        let mut report = Self {
            artifact_id: a.id.clone(),
            execution_domain: a.config.execution_domain,
            fork: a.input.fork,
            reference_cases: cases.to_vec(),
            transaction_gas_limit: reference::GAS,

            reference_model: "synthetic REVM root-frame traces under the selected fork, with the supplied calldata/caller/value, an installed runtime, initially empty storage, a funded sender, zero gas price and zero block base fee; evidence is limited to executed transfers before unanchored context or external state. This reports model reachability, not replay of an authenticated historical deployment.",
            exact_complete: false,
            pipeline_complete,
            text_complete,
            site_count: 0,
            exact_sites: 0,
            source_checked: false,
            source_failure: None,
            rejected_witnesses: vec![],
            sites: vec![],
        };
        let Some(stage) = a.stages.iter().find(|s| s.kind == StageKind::Baseline) else {
            report.source_failure = Some(source::Failure {
                pc: None,
                reason: "Baseline unavailable",
            });
            return report;
        };
        let Ok(program) =
            evm_bytecode::Program::decode_with_fork(&a.input.runtime_bytecode, a.input.fork)
        else {
            report.source_failure = Some(source::Failure {
                pc: None,
                reason: "runtime decoding failed",
            });
            return report;
        };
        let mut upper = upper::Checker::new(&stage.ir, &program);
        let edges = stage
            .ir
            .edges
            .iter()
            .map(|e| (e.id, e))
            .collect::<BTreeMap<_, _>>();
        let blocks = stage
            .ir
            .blocks
            .iter()
            .map(|b| (b.id, b))
            .collect::<BTreeMap<_, _>>();
        report.source_failure = source::check(stage, &program, &blocks, &edges, &mut upper).err();
        report.source_checked = report.source_failure.is_none();
        let mut indices = BTreeMap::new();
        for block in &stage.ir.blocks {
            let Some(op) = block
                .operations
                .last()
                .filter(|o| matches!(o.opcode, 0x56 | 0x57))
            else {
                continue;
            };
            let Some(source) = op.source else {
                continue;
            };
            let jumps = match &block.terminator {
                Terminator::Jump { edges, .. } => edges.as_slice(),
                Terminator::Branch { then_edges, .. } => then_edges.as_slice(),
                // An infeasible taken arm or an instruction that traps before jumping.
                _ => &[],
            };
            let mut destinations = BTreeSet::new();
            let mut valid = true;
            for id in jumps {
                if let Some(pc) = edges
                    .get(id)
                    .and_then(|e| blocks.get(&e.to))
                    .and_then(|b| b.source)
                    .map(|s| s.pc)
                {
                    destinations.insert(pc);
                } else {
                    valid = false;
                }
            }
            let (invalid, fallback) = match &block.terminator {
                Terminator::Jump {
                    invalid_targets,
                    invalid_fallback,
                    ..
                }
                | Terminator::Branch {
                    invalid_targets,
                    invalid_fallback,
                    ..
                } => (invalid_targets.as_slice(), *invalid_fallback),
                _ => ([].as_slice(), false),
            };
            let (upper_closed, upper_evidence) =
                if matches!(block.terminator, Terminator::Trap { .. }) && report.source_checked {
                    (true, "checked fault before EVM jump")
                } else {
                    upper.covers(op, &destinations, invalid, fallback)
                };
            indices.insert(block.id, report.sites.len());
            report.sites.push(Site {
                block: block.id,
                source_pc: source.pc,
                covered: report.source_checked
                    && valid
                    && upper_closed
                    && !block.terminator.is_partial(),
                upper_evidence,
                destinations: destinations
                    .into_iter()
                    .map(|pc| Destination { pc, witness: None })
                    .collect(),
                exceptional_candidate: block.terminator.has_invalid_jump(),
                exceptional_witness: None,
            });
        }
        for (id, case) in cases.iter().enumerate() {
            let result = reference::replay(&a.input, case)
                .and_then(|trace| match_trace(stage, &trace, &blocks, &edges, &indices));
            match result {
                Ok(proofs) => {
                    for (site, outcome) in proofs {
                        let site = &mut report.sites[site];
                        match outcome {
                            Some(pc) => {
                                if let Some(d) = site.destinations.iter_mut().find(|d| d.pc == pc) {
                                    d.witness.get_or_insert(id);
                                }
                            }
                            None => {
                                site.exceptional_witness.get_or_insert(id);
                            }
                        }
                    }
                }
                Err(reason) => report.rejected_witnesses.push((id, reason)),
            }
        }
        report.site_count = report.sites.len();
        report.exact_sites = report.sites.iter().filter(|s| s.exact()).count();
        // Reject mismatched reference traces even if another witness happens
        // to cover every destination. Never promote an open abstract outcome.
        report.exact_complete = report.source_checked
            && pipeline_complete
            && text_complete
            && report.rejected_witnesses.is_empty()
            && report.exact_sites == report.site_count;
        report
    }
}

fn match_trace(
    stage: &Stage,
    trace: &reference::Trace,
    blocks: &BTreeMap<EntityId, &evm_decompile::Block>,
    edges: &BTreeMap<EntityId, &evm_decompile::Edge>,
    sites: &BTreeMap<EntityId, usize>,
) -> Result<Vec<(usize, Option<usize>)>, String> {
    let Some(mut current) = stage.ir.entry else {
        return if trace.steps.is_empty() {
            Ok(vec![])
        } else {
            Err("nonempty trace without an entry block".into())
        };
    };
    let mut position = 0;
    let mut proofs = Vec::new();
    for (i, step) in trace.steps.iter().enumerate() {
        let b = blocks.get(&current).ok_or("missing context")?;
        let op = b
            .operations
            .get(position)
            .ok_or("reference instruction missing from Baseline")?;
        if op.opcode != step.op || op.source.map(|s| s.pc) != Some(step.pc) {
            return Err(format!("source mismatch at PC {}", step.pc));
        }
        if position + 1 < b.operations.len() {
            position += 1;
            continue;
        }
        let taken =
            step.op == 0x56 || step.op == 0x57 && step.condition.is_some_and(|v| v != U256::ZERO);
        let Some(next) = trace.steps.get(i + 1) else {
            if taken
                && trace.invalid_jump
                && let Some(site) = sites.get(&current)
            {
                if !b.terminator.has_invalid_jump() {
                    return Err(format!("missing exceptional outcome at {}", step.pc));
                }
                proofs.push((*site, None));
            }
            break;
        };
        let expected = match step.op {
            0x56 => EdgeKind::Jump,
            0x57 if taken => EdgeKind::True,
            0x57 => EdgeKind::False,
            _ => EdgeKind::Fallthrough,
        };
        let mut candidates = b
            .terminator
            .edges()
            .into_iter()
            .filter_map(|id| edges.get(&id).copied())
            .filter(|e| {
                e.kind == expected
                    && blocks
                        .get(&e.to)
                        .and_then(|b| b.source)
                        .is_some_and(|s| s.pc == next.pc)
            });
        let to = candidates
            .next()
            .ok_or_else(|| {
                format!(
                    "unrepresented reference transfer {} -> {}",
                    step.pc, next.pc
                )
            })?
            .to;
        if candidates.next().is_some() {
            return Err(format!("ambiguous context at PC {}", step.pc));
        }
        if taken {
            if step.target != Some(U256::from(next.pc)) {
                return Err(format!("operand disagrees with taken PC at {}", step.pc));
            }
            proofs.push((
                *sites.get(&current).ok_or("missing jump site")?,
                Some(next.pc),
            ));
        }
        current = to;
        position = 0;
    }
    Ok(proofs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm_decompile::{Config, Fork, Input, decompile};
    fn artifact(hex: &str) -> Artifact {
        decompile(
            &Input::new(evm_bytecode::parse_hex(hex).unwrap(), Fork::Osaka),
            &Config::default(),
        )
    }
    fn case(x: u8) -> Case {
        Case {
            calldata: Bytes::from(vec![x]),
            ..Case::default()
        }
    }

    #[test]
    fn batch_acceptance_matches_the_default_target_proof() {
        let exact = artifact("5f355f1a565b005b00");
        assert!(Report::check(&exact, true, &proposals(&exact.input)).exact_complete);
        assert!(batch_target_failure(&exact).is_none());
        let missing = artifact("3a15600657005b00");
        let proof = Report::check(&missing, true, &proposals(&missing.input));
        assert!(proof.pipeline_complete && !proof.exact_complete);
        let reason = batch_target_failure(&missing).unwrap();
        assert_eq!(reason["kind"], "missing_reachability_witness");
        assert_eq!(reason["pc"], 4);
        assert_eq!(reason["missing_target_pc"], 6);
    }

    #[test]
    fn a_closed_upper_set_requires_witnesses_for_each_destination_and_the_fault() {
        let a = artifact("5f355f1a565b005b00");
        assert_eq!(a.completion, Completion::Complete);
        let missing = Report::check(&a, true, &[case(5), case(1)]);
        assert!(!missing.exact_complete);
        let jump = &missing.sites[0];
        assert_eq!(
            jump.destinations
                .iter()
                .map(|d| (d.pc, d.witness))
                .collect::<Vec<_>>(),
            [(5, Some(0)), (7, None)]
        );
        assert_eq!(jump.exceptional_witness, Some(1));
        let all = Report::check(&a, true, &[case(5), case(7), case(1)]);
        assert!(all.exact_complete, "{:?}", all.rejected_witnesses);
        assert!(!Report::check(&a, false, &[case(5), case(7), case(1)]).exact_complete);
    }

    #[test]
    fn one_witness_cannot_certify_sibling_return_contexts_at_the_same_pc() {
        let a = artifact("5f35600a5760106014565b60126014565b005b005b56");
        let one = Report::check(&a, true, &[case(0)]);
        let returns: Vec<_> = one.sites.iter().filter(|s| s.source_pc == 21).collect();
        assert_eq!(returns.len(), 2);
        assert_eq!(returns.iter().filter(|s| s.exact()).count(), 1);
        assert!(!one.exact_complete);
        let both = Report::check(&a, true, &[case(0), case(1)]);
        assert!(both.exact_complete, "{:?}", both.rejected_witnesses);
    }

    #[test]
    fn replay_never_closes_an_unrepresented_dynamic_exit() {
        let a = artifact("5f35565b00");
        assert_eq!(a.completion, Completion::Partial);
        let report = Report::check(&a, true, &[Case::default()]);
        assert!(!report.exact_complete);
        assert!(!report.sites[0].covered);
    }
    #[test]
    fn replay_of_the_retained_target_cannot_hide_an_omitted_legal_destination() {
        let mut a = artifact("5f355f1a565b005b00");
        let base = a
            .stages
            .iter_mut()
            .find(|s| s.kind == StageKind::Baseline)
            .unwrap();
        let seven = base
            .ir
            .blocks
            .iter()
            .find(|b| b.source.unwrap().pc == 7)
            .unwrap()
            .id;
        let hidden = base.ir.edges.iter().find(|e| e.to == seven).unwrap().id;
        let Terminator::Jump { edges, .. } = &mut base.ir.blocks[0].terminator else {
            panic!("entry jump")
        };
        edges.retain(|id| *id != hidden);
        base.ir.edges.retain(|e| e.id != hidden);
        // The remaining legal choice and invalid default both have real
        // witnesses. The independent decoded cover must still reject this IR.
        let proof = Report::check(&a, true, &[case(5), case(1)]);
        assert!(!proof.sites[0].covered);
        assert!(!proof.exact_complete);
    }

    fn baseline_mut(a: &mut Artifact) -> &mut Stage {
        a.stages
            .iter_mut()
            .find(|s| s.kind == StageKind::Baseline)
            .unwrap()
    }

    #[test]
    fn memory_write_opcodes_remain_writers_without_producer_effect_annotations() {
        // MSTORE(0, BYTE(0, CALLDATALOAD(0))) and MLOAD(0) supply the jump
        // word. Calldata 09 takes the jump while empty calldata traps.
        let mut a = artifact("5f355f1a5f525f51565b00");
        assert!(Report::check(&a, true, &[case(9), case(0)]).exact_complete);
        let ir = &mut baseline_mut(&mut a).ir;
        let entry = &mut ir.blocks[0];
        entry
            .operations
            .iter_mut()
            .find(|op| op.opcode == 0x52)
            .unwrap()
            .effects
            .memory_write = false;
        let Terminator::Jump { edges, .. } = &mut entry.terminator else {
            panic!()
        };
        edges.clear();
        ir.edges.clear();
        let report = Report::check(&a, true, &[case(0)]);
        assert!(report.sites[0].exceptional_witness.is_some());
        assert!(!report.sites[0].covered && !report.exact_complete);
    }

    #[test]
    fn jumpi_at_eof_requires_the_implicit_zero_arm() {
        // The sole taken arm is an invalid jump, so one nonzero input already
        // witnesses it. On zero input the final JUMPI instead falls off code.
        let mut a = artifact("600456005b5f355f57");
        assert!(Report::check(&a, true, &[case(1)]).exact_complete);
        let b = &mut baseline_mut(&mut a).ir.blocks[1];
        let Terminator::Branch {
            target,
            then_edges,
            invalid_targets,
            invalid_fallback,
            ..
        } = b.terminator.clone()
        else {
            panic!()
        };
        b.terminator = Terminator::Jump {
            target,
            edges: then_edges,
            unresolved: false,
            invalid_targets,
            invalid_fallback,
        };
        let report = Report::check(&a, true, &[case(1)]);
        assert!(!report.source_checked && !report.exact_complete);
        assert_eq!(report.source_failure.unwrap().pc, Some(8));
    }

    #[test]
    fn later_push_cannot_redefine_an_earlier_jump_word() {
        let mut a = artifact("5f355f1a565b6001005b00");
        let ir = &mut baseline_mut(&mut a).ir;
        let Terminator::Jump { target, edges, .. } = &mut ir.blocks[0].terminator else {
            panic!()
        };
        let duplicate = *target;
        edges.clear();
        ir.edges.clear();
        ir.blocks[1]
            .operations
            .iter_mut()
            .find(|op| op.opcode == 0x60)
            .unwrap()
            .outputs[0] = duplicate;
        let report = Report::check(&a, true, &[case(0)]);
        assert!(!report.source_checked && !report.exact_complete);
    }

    #[test]
    fn stop_cannot_substitute_a_different_exit_or_hide_a_later_checked_input() {
        let mut a = artifact("00");
        assert!(Report::check(&a, true, &[]).exact_complete);
        let Terminator::Exit { kind, .. } = &mut baseline_mut(&mut a).ir.blocks[0].terminator
        else {
            panic!()
        };
        *kind = evm_decompile::ExitKind::SelfDestruct;
        assert!(!Report::check(&a, true, &[]).source_checked);

        let a = artifact("6003565b00");
        let sender_is_runtime = Case {
            address: Some(default_caller()),
            ..Case::default()
        };
        let report = Report::check(&a, true, &[Case::default(), sender_is_runtime]);
        assert_eq!(report.exact_sites, 1);
        assert_eq!(report.rejected_witnesses.len(), 1);
        assert!(!report.exact_complete);
    }

    #[test]
    fn unspecified_gas_price_is_not_evidence_of_a_taken_branch() {
        let a = artifact("3a15600657005b00");
        let proof = Report::check(&a, true, &[Case::default()]);
        assert_eq!(proof.sites[0].destinations[0].pc, 6);
        assert!(proof.sites[0].destinations[0].witness.is_none());
        assert!(!proof.exact_complete);
    }

    #[test]
    fn vm_fault_before_a_taken_transfer_is_not_an_invalid_jump_witness() {
        let trace = |hex: &str| {
            let input = Input::new(evm_bytecode::parse_hex(hex).unwrap(), Fork::Osaka);
            reference::replay(&input, &Case::default()).unwrap()
        };
        assert!(!trace("56").invalid_jump); // Missing target on stack.
        assert!(!trace(&format!("60017f{}525f56", "ff".repeat(32))).invalid_jump); // Memory expansion fails first.
        assert!(trace("5f56").invalid_jump); // A taken jump to a non-JUMPDEST.
    }
    #[test]
    fn a_checked_branch_proves_the_truth_of_its_carried_operand() {
        // x = calldata[0:32]. Branch on x (or ISZERO(x)) after a DUP,
        // then test the surviving x at a successor with a fresh SSA parameter.
        for hex in [
            "5f3580600b575b600d57005b005b00",   // false arm implies x == 0
            "5f358060085750005b600d57005b00",   // true arm implies x != 0
            "5f3580600c575b5b600e57005b005b00", // cross a second ordinary fallthrough
            "5f358015600c575b600e57005b005b00", // false ISZERO(x) implies x != 0
        ] {
            let report = Report::check(&artifact(hex), true, &[case(0), case(1)]);
            assert!(
                report.exact_complete,
                "{hex}: {:?}",
                report.rejected_witnesses
            );
        }
    }

    #[test]
    fn converging_opposite_arms_do_not_prove_one_branch_direction() {
        // Both edges of the entry JUMPI pass x to the very same JUMPDEST/parameter.
        // Distinct input cases reach it with opposite truth values.
        for pretend_true in [false, true] {
            let mut a = artifact("5f35806006575b600b57005b00");
            assert!(Report::check(&a, true, &[case(0), case(1)]).exact_complete);
            let ir = &mut baseline_mut(&mut a).ir;
            let block = ir
                .blocks
                .iter_mut()
                .find(|b| b.source.unwrap().pc == 6)
                .unwrap();
            let Terminator::Branch {
                target,
                then_edges,
                else_edge: Some(zero),
                ..
            } = block.terminator.clone()
            else {
                panic!()
            };
            block.terminator = if pretend_true {
                ir.edges.retain(|e| e.id != zero);
                Terminator::Jump {
                    target,
                    edges: then_edges,
                    unresolved: false,
                    invalid_targets: vec![],
                    invalid_fallback: false,
                }
            } else {
                ir.edges.retain(|e| !then_edges.contains(&e.id));
                Terminator::Fallthrough { edge: zero }
            };
            let report = Report::check(&a, true, &[case(1)]);
            assert!(!report.source_checked && !report.exact_complete);
        }
    }

    #[test]
    fn a_taken_backedge_cannot_constrain_the_initial_loop_parameter() {
        let mut a = artifact("5f356005565b8060055700");
        let program =
            evm_bytecode::Program::decode_with_fork(&a.input.runtime_bytecode, a.input.fork)
                .unwrap();
        let ir = &baseline_mut(&mut a).ir;
        let loop_parameter = ir
            .blocks
            .iter()
            .find(|b| b.source.unwrap().pc == 5)
            .unwrap()
            .parameters[0];
        let mut upper = upper::Checker::new(ir, &program);
        assert!(!upper.must_be_zero(loop_parameter));
        assert!(!upper.must_be_nonzero(loop_parameter));
    }
}
