//! Regressions for frame-local facts and demand for internal continuations.
use evm_bytecode::Program;
use evm_decompile::{
    Artifact, Config, Fork, Input, Stage, StageKind, U256, ValidationStatus, ValueFact, decompile,
};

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
