//! Branch feasibility and outgoing edges must describe the same execution paths.
use super::{Asm, baseline};
use evm_bytecode::Program;
use evm_decompile::{
    Block, Config, EdgeKind, Execution, ExecutionDomain, ExecutionLimits, ExecutionOutcome,
    ExitKind, ExternalResponse, Fork, Input, MemoryHost, Stage, Strategy, Terminator, U256,
    ValidationStatus, decompile, execute_bytecode, execute_ir,
};
use std::collections::{BTreeMap, BTreeSet};

fn consistent(stage: &Stage) {
    assert_eq!(
        stage.validation.status,
        ValidationStatus::Passed,
        "{:?}: {:?}",
        stage.kind,
        stage.validation
    );
    let blocks: BTreeMap<_, _> = stage
        .ir
        .blocks
        .iter()
        .map(|block| (block.id, block))
        .collect();
    let edges: BTreeMap<_, _> = stage.ir.edges.iter().map(|edge| (edge.id, edge)).collect();
    let mut outgoing: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for edge in &stage.ir.edges {
        outgoing.entry(edge.from).or_default().insert(edge.id);
    }
    for block in &stage.ir.blocks {
        let referenced: BTreeSet<_> = block.terminator.edges().into_iter().collect();
        assert_eq!(
            referenced,
            outgoing.remove(&block.id).unwrap_or_default(),
            "outgoing edges at {:?}: {:?}",
            block.source,
            block.terminator
        );
    }
    assert!(outgoing.is_empty(), "outgoing edges from unknown blocks");
    let mut reachable = BTreeSet::new();
    let mut pending: Vec<_> = stage.ir.entry.into_iter().collect();
    while let Some(id) = pending.pop() {
        if reachable.insert(id) {
            pending.extend(
                blocks[&id]
                    .terminator
                    .edges()
                    .into_iter()
                    .map(|edge| edges[&edge].to),
            );
        }
    }
    assert_eq!(
        reachable,
        blocks.keys().copied().collect(),
        "unreachable Baseline blocks"
    );
}

fn branches(stage: &Stage, jumpi_pc: usize) -> Vec<&Block> {
    let blocks: Vec<_> = stage
        .ir
        .blocks
        .iter()
        .filter(|block| {
            block.operations.last().is_some_and(|op| {
                op.source.is_some_and(|source| source.pc == jumpi_pc) && op.opcode == 0x57
            })
        })
        .collect();
    assert!(!blocks.is_empty(), "missing JUMPI at PC {jumpi_pc}");
    blocks
}

fn arms(stage: &Stage, block: &Block) -> BTreeSet<(EdgeKind, usize)> {
    block
        .terminator
        .edges()
        .into_iter()
        .map(|id| {
            let edge = stage.ir.edges.iter().find(|edge| edge.id == id).unwrap();
            (
                edge.kind,
                stage.ir.block(edge.to).unwrap().source.unwrap().pc,
            )
        })
        .collect()
}

fn oracle(input: &Input, stage: &Stage, value: U256, expected: Option<U256>) {
    let host = MemoryHost::new(input, value.to_be_bytes::<32>().to_vec());
    let (raw, raw_host) = equivalent(input, stage, host);
    assert_eq!(
        raw.outcome,
        ExecutionOutcome::Exit {
            kind: ExitKind::Stop,
            values: Vec::new(),
        }
    );
    assert_eq!(raw_host.storage.get(&U256::ZERO).copied(), expected);
}

fn equivalent(input: &Input, stage: &Stage, host: MemoryHost) -> (Execution, MemoryHost) {
    let limits = ExecutionLimits::default();
    let mut raw_host = host.clone();
    let raw = execute_bytecode(input, &mut raw_host, &limits).unwrap();
    let mut graph_host = host;
    let graph = execute_ir(stage, &mut graph_host, &limits).unwrap();
    assert_eq!(raw.outcome, graph.outcome);
    assert_eq!(raw.observations(), graph.observations());
    assert_eq!(raw_host, graph_host);
    (raw, raw_host)
}

#[test]
fn captured_runtime_baseline_keeps_edges_and_terminators_consistent() {
    // Mainnet block 25,048,431; Keccak-256 ce064825dc7646becc9f7bbf304468c69
    // 82c56514686afc370dcacdb34f8d533. Keep the original complete runtime.
    let program = Program::from_hex_with_fork(
        include_str!("../fixtures/recovery/orphan-edges-ce064825.hex"),
        Fork::Osaka,
    )
    .unwrap();
    let input = Input::new(program.bytes().to_vec(), Fork::Osaka);
    assert_eq!(input.runtime_bytecode.len(), 2898);
    for strategy in [Strategy::Dispatcher, Strategy::CodeDuplication] {
        let artifact = decompile(
            &input,
            &Config {
                execution_domain: ExecutionDomain::EthereumTransactions,
                strategy,
                ..Config::default()
            },
        );
        let stage = baseline(&artifact);
        // Empty calldata and an unmatched four-byte selector reach the same
        // contribution code with different stack/return contexts. Both have
        // passed the nonzero-CALLVALUE guard before these multiplication tests.
        for calldata in [Vec::new(), vec![0, 0, 0, 0]] {
            for amount in [0, 1, 7] {
                let mut host = MemoryHost::new(&input, calldata.clone());
                host.context.extend([
                    (0x33, U256::from(1)),
                    (0x34, U256::from(amount)),
                    (0x3b, U256::from(1)),
                    (0x42, U256::from(1)),
                    (0x5a, U256::from(1_000_000)),
                ]);
                host.storage.extend([
                    (U256::from(2), U256::from(1)),
                    (U256::from(4), U256::from(1000)),
                    (U256::from(6), U256::from(1000)),
                ]);
                for _ in 0..2 {
                    host.responses.push_back(ExternalResponse {
                        result: U256::from(1),
                        return_data: U256::from(1).to_be_bytes::<32>().to_vec(),
                        ..ExternalResponse::default()
                    });
                }
                let (raw, final_host) = equivalent(&input, stage, host);
                if amount == 0 {
                    assert_eq!(
                        raw.outcome,
                        ExecutionOutcome::Exit {
                            kind: ExitKind::Revert,
                            values: vec![U256::ZERO, U256::ZERO],
                        }
                    );
                    assert!(
                        !raw.trace
                            .iter()
                            .any(|step| matches!(step.pc, Some(2602 | 2625)))
                    );
                    assert!(!final_host.storage.contains_key(&U256::from(3)));
                    continue;
                }
                assert_eq!(
                    raw.outcome,
                    ExecutionOutcome::Exit {
                        kind: ExitKind::Stop,
                        values: Vec::new(),
                    }
                );
                assert_eq!(
                    final_host.storage.get(&U256::from(3)),
                    Some(&U256::from(amount))
                );
                for (pc, target) in [(2602, 2611), (2625, 2627)] {
                    let position = raw
                        .trace
                        .iter()
                        .position(|step| step.pc == Some(pc))
                        .unwrap();
                    assert_ne!(raw.trace[position].inputs[1], U256::ZERO);
                    assert_eq!(raw.trace[position + 1].pc, Some(target));
                }
            }
        }
        consistent(stage);
        for (pc, taken_pc, fallthrough_pc) in [(2602, 2611, 2603), (2625, 2627, 2626)] {
            let mut proved = 0;
            let mut uncertain = 0;
            for block in branches(stage, pc) {
                // 0x8d8 is the caller's real return continuation, independent
                // of recovery's allocated entity IDs and evaluation order.
                if block.parameters.iter().any(|id| {
                    stage.ir.value(*id).unwrap().fact.singleton() == Some(U256::from(0x8d8))
                }) {
                    proved += 1;
                    assert!(matches!(block.terminator, Terminator::Jump { .. }));
                    assert_eq!(
                        arms(stage, block),
                        BTreeSet::from([(EdgeKind::True, taken_pc)])
                    );
                } else {
                    uncertain += 1;
                    assert!(matches!(block.terminator, Terminator::Branch { .. }));
                    assert_eq!(
                        arms(stage, block),
                        BTreeSet::from([
                            (EdgeKind::True, taken_pc),
                            (EdgeKind::False, fallthrough_pc),
                        ])
                    );
                }
            }
            assert!(
                proved > 0 && uncertain > 0,
                "missing caller context at PC {pc}"
            );
        }
    }
}

#[test]
fn path_proved_jumpi_retains_only_its_feasible_direction() {
    for nonzero in [false, true] {
        let mut a = Asm::default();
        a.op(0x5f)
            .op(0x35)
            .op(0x80)
            .target("guarded")
            .op(0x57)
            .op(0x00)
            .dest("guarded")
            .op(0x80);
        if !nonzero {
            a.op(0x15);
        }
        a.target("taken");
        let jumpi_pc = a.bytes.len();
        a.op(0x57);
        let fallthrough_pc = a.bytes.len();
        a.push(11).op(0x5f).op(0x55).op(0x00).dest("taken");
        let taken_pc = a.labels["taken"];
        a.push(22).op(0x5f).op(0x55).op(0x00);
        let input = a.finish();
        let artifact = decompile(&input, &Config::default());
        let stage = baseline(&artifact);
        consistent(stage);
        for block in branches(stage, jumpi_pc) {
            let expected = if nonzero {
                assert!(matches!(block.terminator, Terminator::Jump { .. }));
                (EdgeKind::True, taken_pc)
            } else {
                assert!(matches!(block.terminator, Terminator::Fallthrough { .. }));
                (EdgeKind::False, fallthrough_pc)
            };
            assert_eq!(arms(stage, block), BTreeSet::from([expected]));
        }
        oracle(&input, stage, U256::ZERO, None);
        for value in [U256::from(1), U256::MAX] {
            oracle(
                &input,
                stage,
                value,
                Some(U256::from(if nonzero { 22 } else { 11 })),
            );
        }
    }
}

#[test]
fn uncertain_jumpi_retains_both_directions_and_their_effects() {
    let mut a = Asm::default();
    a.op(0x5f).op(0x35).target("taken");
    let jumpi_pc = a.bytes.len();
    a.op(0x57);
    let fallthrough_pc = a.bytes.len();
    a.push(11).op(0x5f).op(0x55).op(0x00).dest("taken");
    let taken_pc = a.labels["taken"];
    a.push(22).op(0x5f).op(0x55).op(0x00);
    let input = a.finish();
    let artifact = decompile(&input, &Config::default());
    let stage = baseline(&artifact);
    consistent(stage);
    for block in branches(stage, jumpi_pc) {
        assert!(matches!(block.terminator, Terminator::Branch { .. }));
        assert_eq!(
            arms(stage, block),
            BTreeSet::from([
                (EdgeKind::True, taken_pc),
                (EdgeKind::False, fallthrough_pc),
            ])
        );
    }
    for (value, expected) in [(0, 11), (1, 22)] {
        oracle(&input, stage, U256::from(value), Some(U256::from(expected)));
    }
}

#[test]
fn uncertain_jumpi_preserves_both_roles_when_the_target_is_the_fallthrough() {
    let mut a = Asm::default();
    a.op(0x5f).op(0x35).target("shared");
    let jumpi_pc = a.bytes.len();
    a.op(0x57).dest("shared");
    let shared_pc = a.labels["shared"];
    a.push(33).op(0x5f).op(0x55).op(0x00);
    let input = a.finish();
    let artifact = decompile(&input, &Config::default());
    let stage = baseline(&artifact);
    consistent(stage);
    for block in branches(stage, jumpi_pc) {
        assert!(matches!(block.terminator, Terminator::Branch { .. }));
        assert_eq!(
            arms(stage, block),
            BTreeSet::from([(EdgeKind::True, shared_pc), (EdgeKind::False, shared_pc)])
        );
    }
    for value in [0, 1] {
        oracle(&input, stage, U256::from(value), Some(U256::from(33)));
    }
}

#[test]
fn reevaluated_return_context_retains_both_observed_directions() {
    let mut a = Asm::default();
    a.push(0)
        .dest("loop")
        .target("returned")
        .target("helper")
        .op(0x56)
        .dest("returned")
        .push(1)
        .op(0x01)
        .op(0x80)
        .push(2)
        .op(0x14)
        .target("end")
        .op(0x57)
        .target("loop")
        .op(0x56)
        .dest("end")
        .op(0x00)
        .dest("helper")
        .op(0x81)
        .target("nonzero");
    let jumpi_pc = a.bytes.len();
    a.op(0x57);
    let fallthrough_pc = a.bytes.len();
    a.push(11).op(0x5f).op(0x55).op(0x56).dest("nonzero");
    let nonzero_pc = a.labels["nonzero"];
    a.push(22).op(0x5f).op(0x55).op(0x56);
    let input = a.finish();
    let artifact = decompile(&input, &Config::default());
    let stage = baseline(&artifact);
    consistent(stage);
    let copies = branches(stage, jumpi_pc);
    assert_eq!(copies.len(), 1, "both loop visits share a return context");
    assert!(matches!(copies[0].terminator, Terminator::Branch { .. }));
    assert_eq!(
        arms(stage, copies[0]),
        BTreeSet::from([
            (EdgeKind::True, nonzero_pc),
            (EdgeKind::False, fallthrough_pc),
        ])
    );
    let (raw, final_host) = equivalent(&input, stage, MemoryHost::new(&input, Vec::new()));
    let conditions: Vec<_> = raw
        .trace
        .iter()
        .filter(|step| step.pc == Some(jumpi_pc))
        .map(|step| step.inputs[1])
        .collect();
    assert_eq!(conditions, vec![U256::ZERO, U256::from(1)]);
    assert_eq!(final_host.storage.get(&U256::ZERO), Some(&U256::from(22)));
}
