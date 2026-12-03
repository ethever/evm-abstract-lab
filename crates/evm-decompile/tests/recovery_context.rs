//! Regressions for frame-local facts and demand for internal continuations.
use evm_bytecode::Program;
use evm_decompile::{
    Artifact, Completion, Config, ExecutionLimits, Fork, Input, MemoryHost, Stage, StageKind, U256,
    ValidationStatus, ValueFact, decompile, execute_bytecode, execute_ir, execute_structured,
};

#[path = "lifted/error_payloads/fixtures/asm.rs"]
#[allow(dead_code)]
mod assembly;
use assembly::Asm;

fn analyze(hex: &str) -> Artifact {
    let program = Program::from_hex_with_fork(hex, Fork::Osaka).unwrap();
    let artifact = decompile(
        &Input::new(program.bytes().to_vec(), Fork::Osaka),
        &Config::default(),
    );
    assert!(
        artifact
            .stages
            .iter()
            .all(|s| s.validation.status == ValidationStatus::Passed)
    );
    artifact
}

fn baseline(artifact: &Artifact) -> &Stage {
    artifact
        .stages
        .iter()
        .find(|s| s.kind == StageKind::Baseline)
        .unwrap()
}

fn facts(stage: &Stage, opcode: u8) -> Vec<&ValueFact> {
    stage
        .ir
        .blocks
        .iter()
        .flat_map(|block| &block.operations)
        .filter(|op| op.opcode == opcode)
        .map(|op| &stage.ir.value(op.outputs[0]).unwrap().fact)
        .collect()
}

#[test]
fn call_flag_alias_prunes_only_the_contradictory_arm() {
    for (hex, impossible) in [
        ("5f5f5f5f5f5f5ff18015600e57005b601357005b3456", 19),
        ("5f5f5f5f5f5ffa8015600d57005b601257005b3456", 18),
    ] {
        let artifact = analyze(hex);
        let stage = baseline(&artifact);
        assert!(
            stage
                .ir
                .blocks
                .iter()
                .all(|b| b.source.unwrap().pc != impossible)
        );
        assert!(
            stage
                .ir
                .blocks
                .iter()
                .flat_map(|b| &b.operations)
                .any(|op| op.effects.call)
        );
    }
}

#[test]
fn a_later_call_in_the_failure_arm_can_still_succeed() {
    let artifact = analyze("5f5f5f5f5f335af18015600e57005b505f5f5f5f5f335af1601c57005b00");
    let stage = baseline(&artifact);
    for pc in [27, 28] {
        assert!(stage.ir.blocks.iter().any(|b| b.source.unwrap().pc == pc));
    }
}

#[test]
fn new_return_buffer_and_new_call_results_have_separate_facts() {
    let frame = analyze("3d600557005b3456");
    assert!(
        baseline(&frame)
            .ir
            .blocks
            .iter()
            .all(|b| b.source.unwrap().pc != 5)
    );
    let calls = analyze("3d505f5f5f5f5f335af1503d00");
    let observations = facts(baseline(&calls), 0x3d);
    assert_eq!(observations.len(), 2);
    assert_eq!(observations[0].singleton(), Some(U256::ZERO));
    assert_eq!(observations[1], &ValueFact::Unknown);

    // One predecessor reaches the join with a fresh buffer, the other calls.
    let merged = analyze("346007576011565b5f5f5f5f5f335af1505b3d00");
    assert_eq!(facts(baseline(&merged), 0x3d), vec![&ValueFact::Unknown]);
}

#[test]
fn overwritten_memory_continuation_returns_to_each_caller() {
    let artifact = analyze(
        "6100095f5261005b565b6100135f5261005b565b61001d5f5261005b565b6100275f5261005b565b6100315f5261005b565b61003b5f5261005b565b6100455f5261005b565b61004f5f5261005b565b6100595f5261005b565b005b5f5156",
    );
    let stage = baseline(&artifact);
    let returns: Vec<_> = stage
        .ir
        .blocks
        .iter()
        .filter(|b| b.source.unwrap().pc == 91)
        .collect();
    assert_eq!(returns.len(), 9);
    for b in returns {
        assert!(!b.terminator.is_partial());
        assert_eq!(b.terminator.edges().len(), 1);
    }
}

#[test]
fn an_overwritten_memory_continuation_cannot_select_the_old_return() {
    let artifact = analyze("600b5f525f355f52600d565b005b5f5156");
    let stage = baseline(&artifact);
    let helper = stage
        .ir
        .blocks
        .iter()
        .find(|b| b.source.unwrap().pc == 13)
        .unwrap();
    assert!(helper.terminator.is_partial());
}

#[test]
fn discarded_stack_literals_share_the_join_block() {
    // The two branches put different literal JUMPDESTs on the stack. The join
    // discards the value, so it needs one context with two incoming edges.
    let artifact = analyze("34600957600f600c565b60105b50005b5b00");
    let stage = baseline(&artifact);
    let joins: Vec<_> = stage
        .ir
        .blocks
        .iter()
        .filter(|b| b.source.unwrap().pc == 12)
        .collect();
    assert_eq!(joins.len(), 1);
    assert_eq!(
        stage
            .ir
            .edges
            .iter()
            .filter(|e| e.to == joins[0].id)
            .count(),
        2
    );
}

fn equivalent(input: &Input, artifact: &Artifact, callvalue: u64) {
    equivalent_data(input, artifact, callvalue, Vec::new());
}

fn equivalent_data(input: &Input, artifact: &Artifact, callvalue: u64, calldata: Vec<u8>) {
    let mut host = MemoryHost::new(input, calldata);
    host.context.insert(0x34, U256::from(callvalue));
    let mut raw_host = host.clone();
    let limits = ExecutionLimits::default();
    let raw = execute_bytecode(input, &mut raw_host, &limits).unwrap();
    for stage in artifact
        .stages
        .iter()
        .filter(|stage| stage.kind != StageKind::Decoded)
    {
        let mut graph_host = host.clone();
        let graph = execute_ir(stage, &mut graph_host, &limits).unwrap();
        assert_eq!(raw.outcome, graph.outcome);
        assert_eq!(raw.observations(), graph.observations());
        assert_eq!(raw_host, graph_host);
        if stage.ir.structured.is_some() {
            let mut syntax_host = host.clone();
            let syntax = execute_structured(stage, &mut syntax_host, &limits).unwrap();
            assert_eq!(raw.outcome, syntax.outcome);
            assert_eq!(raw.observations(), syntax.observations());
            assert_eq!(raw_host, syntax_host);
        }
    }
}

#[test]
fn code_constant_computed_continuations_keep_each_internal_return() {
    let mut a = Asm::default();
    for label in ["a", "b", "c", "d", "e", "f", "g", "h", "i"] {
        a.number(6)
            .op(0x58)
            .op(0x01)
            .target("helper")
            .op(0x56)
            .dest(label);
    }
    a.op(0x00).dest("helper").op(0x56);
    let input = a.finish();
    let helper = input.runtime_bytecode.len() - 2;
    let artifact = decompile(&input, &Config::default());
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    let returns: Vec<_> = baseline(&artifact)
        .ir
        .blocks
        .iter()
        .filter(|block| block.source.unwrap().pc == helper)
        .collect();
    assert_eq!(returns.len(), 9);
    assert!(
        returns
            .iter()
            .all(|block| !block.terminator.is_partial() && block.terminator.edges().len() == 1)
    );
    equivalent(&input, &artifact, 0);
}

#[test]
fn discarded_computed_code_constants_do_not_partition_data_only_joins() {
    let mut a = Asm::default();
    a.op(0x34)
        .target("right")
        .op(0x57)
        .target("left_data")
        .number(0)
        .op(0x01)
        .target("join")
        .op(0x56)
        .dest("right")
        .target("right_data")
        .number(0)
        .op(0x01)
        .dest("join")
        .op(0x50)
        .op(0x00)
        .dest("left_data")
        .op(0x00)
        .dest("right_data")
        .op(0x00);
    let input = a.finish();
    let artifact = decompile(&input, &Config::default());
    assert_eq!(artifact.completion, Completion::Complete);
    let joins: Vec<_> = baseline(&artifact)
        .ir
        .blocks
        .iter()
        .filter(|block| block.operations.iter().any(|op| op.opcode == 0x50))
        .collect();
    assert_eq!(joins.len(), 1);
    equivalent(&input, &artifact, 0);
    equivalent(&input, &artifact, 1);
}

#[test]
fn captured_computed_memory_returns_have_complete_continuations() {
    let program = Program::from_hex_with_fork(
        include_str!("fixtures/recovery/computed-return-c1a43d3e.hex"),
        Fork::Osaka,
    )
    .unwrap();
    let input = Input::new(program.bytes().to_vec(), Fork::Osaka);
    assert_eq!(
        alloy_primitives::keccak256(&input.runtime_bytecode).to_string(),
        "0xc1a43d3e88a7fbeb6e4a573a9246ac8272f8f540c6b68b6ff2990e02c0108637"
    );
    let artifact = decompile(&input, &Config::default());
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    let stage = baseline(&artifact);
    for pc in [2721, 2855] {
        let returns: Vec<_> = stage
            .ir
            .blocks
            .iter()
            .filter(|block| block.source.unwrap().pc == pc)
            .collect();
        assert!(!returns.is_empty());
        assert!(returns.iter().all(|block| !block.terminator.is_partial()));
    }
    equivalent(&input, &artifact, 0);
    for selector in [0xce96e098_u32, 0xfee1de3a, 0x70a08231] {
        let mut calldata = selector.to_be_bytes().to_vec();
        calldata.resize(4 + 6 * 32, 0);
        equivalent_data(&input, &artifact, 0, calldata);
    }
}

fn zero_guarded_memory_jump(independent: bool) -> Input {
    let mut a = Asm::default();
    a.number(64).number(0).number(0).op(0x37).number(0).op(0x51);
    if independent {
        a.number(32).op(0x51);
    } else {
        a.op(0x80);
    }
    a.op(0x15)
        .target("zero")
        .op(0x57)
        .op(0x50)
        .op(0x34)
        .op(0x15)
        .target("joined")
        .op(0x56)
        .dest("zero")
        .dest("joined")
        .op(0x56)
        .dest("done")
        .op(0x00);
    a.finish()
}

#[test]
fn exact_zero_edge_refines_this_volatile_read_without_assuming_other_reads_equal() {
    let input = zero_guarded_memory_jump(false);
    let artifact = decompile(&input, &Config::default());
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    for value in [0, 23] {
        for callvalue in [0, 1] {
            let mut data = U256::from(value).to_be_bytes::<32>().to_vec();
            data.extend(U256::ZERO.to_be_bytes::<32>());
            equivalent_data(&input, &artifact, callvalue, data);
        }
    }
    let input = zero_guarded_memory_jump(true);
    let artifact = decompile(&input, &Config::default());
    assert_eq!(artifact.completion, Completion::Partial);
    let done = input.runtime_bytecode.len() - 2;
    let mut data = U256::from(done).to_be_bytes::<32>().to_vec();
    data.extend(U256::ZERO.to_be_bytes::<32>());
    let mut host = MemoryHost::new(&input, data);
    let raw = execute_bytecode(&input, &mut host, &ExecutionLimits::default()).unwrap();
    assert!(matches!(
        raw.outcome,
        evm_decompile::ExecutionOutcome::Exit { .. }
    ));
    assert!(
        baseline(&artifact)
            .ir
            .blocks
            .iter()
            .any(|block| block.terminator.is_partial())
    );
}
