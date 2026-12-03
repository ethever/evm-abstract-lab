//! An indirect edge constrains its own trusted operand, without equating
//! independent calldata words or the remaining bits of a packed message.
use evm_bytecode::Program;
use evm_decompile::{
    Artifact, Completion, Config, ExecutionDomain, ExecutionLimits, Fork, Input, MemoryHost,
    StageKind, U256, ValidationStatus, decompile, execute_bytecode, execute_ir, execute_structured,
};

#[path = "lifted/error_payloads/fixtures/asm.rs"]
#[allow(dead_code)]
mod assembly;
use assembly::Asm;

fn program(second_word: bool, shifted: bool) -> (Input, usize, usize) {
    let mut a = Asm::default();
    a.number(0).op(0x35).number(255).op(0x16).op(0x56);
    a.dest("loop")
        .number(if second_word { 32 } else { 0 })
        .op(0x35);
    if shifted {
        a.number(8).op(0x1c);
    }
    a.number(255).op(0x16).op(0x56);
    a.dest("stop").op(0x00);
    let input = a.finish();
    let decoded = Program::decode_with_fork(&input.runtime_bytecode, Fork::Osaka).unwrap();
    let pcs: Vec<_> = decoded.jumpdest_blocks().keys().copied().collect();
    (input, pcs[0], pcs[1])
}
fn analyze(input: &Input) -> Artifact {
    let config = Config {
        execution_domain: ExecutionDomain::EthereumTransactions,
        ..Config::default()
    };
    let artifact = decompile(input, &config);
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    assert!(
        artifact
            .stages
            .iter()
            .all(|stage| stage.validation.status == ValidationStatus::Passed)
    );
    artifact
}
fn successors(artifact: &Artifact, pc: usize) -> Vec<usize> {
    let ir = &artifact
        .stages
        .iter()
        .find(|stage| stage.kind == StageKind::Baseline)
        .unwrap()
        .ir;
    let block = ir
        .blocks
        .iter()
        .find(|block| block.source.unwrap().pc == pc)
        .unwrap();
    let mut pcs: Vec<_> = ir
        .edges
        .iter()
        .filter(|edge| edge.from == block.id)
        .map(|edge| {
            ir.blocks
                .iter()
                .find(|block| block.id == edge.to)
                .unwrap()
                .source
                .unwrap()
                .pc
        })
        .collect();
    pcs.sort_unstable();
    pcs.dedup();
    pcs
}
fn oracle(input: &Input, artifact: &Artifact, words: &[U256]) {
    let initial = MemoryHost::new(
        input,
        words
            .iter()
            .flat_map(|word| word.to_be_bytes::<32>())
            .collect(),
    );
    oracle_host(input, artifact, initial);
}
fn oracle_host(input: &Input, artifact: &Artifact, initial: MemoryHost) {
    let limits = ExecutionLimits {
        max_steps: 128,
        ..ExecutionLimits::default()
    };
    oracle_host_limits(input, artifact, initial, &limits);
}
fn oracle_host_limits(
    input: &Input,
    artifact: &Artifact,
    initial: MemoryHost,
    limits: &ExecutionLimits,
) {
    let mut expected = initial.clone();
    let raw = execute_bytecode(input, &mut expected, limits);
    for stage in artifact
        .stages
        .iter()
        .filter(|stage| stage.kind != StageKind::Decoded)
    {
        let mut host = initial.clone();
        let actual = execute_ir(stage, &mut host, limits);
        assert_eq!(
            actual.as_ref().map(|execution| &execution.outcome),
            raw.as_ref().map(|execution| &execution.outcome)
        );
        assert_eq!(host, expected);
        if stage.ir.structured.is_some() {
            let mut host = initial.clone();
            let actual = execute_structured(stage, &mut host, limits);
            assert_eq!(
                actual.as_ref().map(|execution| &execution.outcome),
                raw.as_ref().map(|execution| &execution.outcome)
            );
            assert_eq!(host, expected);
        }
    }
}

#[test]
fn a_nonzero_byte_jump_bounds_the_immutable_index_on_its_normal_edges() {
    let mut a = Asm::default();
    a.number(0).op(0x35).op(0x46).op(0x1a).op(0x56);
    a.dest("check")
        .number(32)
        .op(0x46)
        .op(0x10)
        .number(0)
        .op(0x55)
        .op(0x00);
    a.dest("stop").op(0x00);
    let input = a.finish();
    let decoded = Program::decode_with_fork(&input.runtime_bytecode, Fork::Osaka).unwrap();
    let pc = *decoded.jumpdest_blocks().keys().next().unwrap();
    let artifact = analyze(&input);
    let ir = &artifact
        .stages
        .iter()
        .find(|stage| stage.kind == StageKind::Baseline)
        .unwrap()
        .ir;
    for block in ir
        .blocks
        .iter()
        .filter(|block| block.source.unwrap().pc == pc)
    {
        let compare = block
            .operations
            .iter()
            .find(|op| op.opcode == 0x10)
            .unwrap();
        assert_eq!(
            ir.value(compare.outputs[0]).unwrap().fact.singleton(),
            Some(U256::ONE)
        );
    }
    for index in [0_usize, 1, 31] {
        let mut data = vec![0; 32];
        data[index] = u8::try_from(pc).unwrap();
        let mut host = MemoryHost::new(&input, data);
        host.context.insert(0x46, U256::from(index));
        oracle_host(&input, &artifact, host);
    }
}

#[test]
fn repeated_immutable_jump_operand_keeps_the_selected_destination() {
    let (input, loop_pc, stop_pc) = program(false, false);
    let artifact = analyze(&input);
    assert_eq!(successors(&artifact, loop_pc), vec![loop_pc]);
    for word in [0, loop_pc, stop_pc, 255] {
        oracle(&input, &artifact, &[U256::from(word)]);
    }
}

#[test]
fn different_words_and_different_packed_bits_keep_independent_destinations() {
    for (second_word, shifted) in [(true, false), (false, true)] {
        let (input, loop_pc, stop_pc) = program(second_word, shifted);
        let artifact = analyze(&input);
        assert_eq!(successors(&artifact, loop_pc), vec![loop_pc, stop_pc]);
        let words = if second_word {
            vec![U256::from(loop_pc), U256::from(stop_pc)]
        } else {
            vec![(U256::from(stop_pc) << 8) | U256::from(loop_pc)]
        };
        oracle(&input, &artifact, &words);
    }
}

#[test]
fn refining_a_jump_address_keeps_its_trusted_symbolic_memory_observation() {
    let mut a = Asm::default();
    a.number(0).op(0x35).number(255).op(0x16);
    a.op(0x80).target("done").op(0x90).op(0x52);
    a.op(0x80).op(0x56);
    a.dest("left").op(0x51).op(0x56);
    a.dest("right").op(0x51).op(0x56);
    a.dest("done").op(0x00);
    let input = a.finish();
    let artifact = analyze(&input);
    let decoded = Program::decode_with_fork(&input.runtime_bytecode, Fork::Osaka).unwrap();
    for pc in decoded.jumpdest_blocks().keys() {
        oracle(&input, &artifact, &[U256::from(*pc)]);
    }
}

#[test]
fn a_shared_dispatcher_keeps_distinct_packet_producers_across_handler_blocks() {
    let mut a = Asm::default();
    a.number(0).op(0x35).number(0);
    a.dest("dispatch")
        .op(0x90)
        .op(0x80)
        .number(8)
        .op(0x1c)
        .op(0x90)
        .number(255)
        .op(0x16)
        .op(0x56);
    a.dest("next").op(0x90).target("dispatch").op(0x56);
    a.dest("done").op(0x00);
    let input = a.finish();
    let decoded = Program::decode_with_fork(&input.runtime_bytecode, Fork::Osaka).unwrap();
    let pcs: Vec<_> = decoded.jumpdest_blocks().keys().copied().collect();
    let mut config = Config {
        execution_domain: ExecutionDomain::EthereumTransactions,
        ..Config::default()
    };
    config.limits.max_iterations = 4096;
    let artifact = decompile(&input, &config);
    assert!(
        artifact
            .stages
            .iter()
            .any(|stage| stage.kind == StageKind::Baseline),
        "{:?}",
        artifact.diagnostics
    );
    assert!(artifact.statistics.evaluations < 4096);
    oracle(
        &input,
        &artifact,
        &[(U256::from(pcs[2]) << 8) | U256::from(pcs[1])],
    );
}

#[test]
fn independent_callback_choices_do_not_erase_the_first_immutable_selector() {
    let mut a = Asm::default();
    a.dest("entry")
        .number(0)
        .op(0x35)
        .number(255)
        .op(0x16)
        .op(0x56);
    a.dest("first")
        .number(32)
        .op(0x35)
        .number(255)
        .op(0x16)
        .op(0x56);
    a.dest("second")
        .number(32)
        .op(0x35)
        .number(255)
        .op(0x16)
        .op(0x56);
    a.dest("bridge")
        .number(0)
        .op(0x35)
        .number(255)
        .op(0x16)
        .op(0x56);
    a.dest("done").op(0x00);
    let input = a.finish();
    let decoded = Program::decode_with_fork(&input.runtime_bytecode, Fork::Osaka).unwrap();
    let pcs: Vec<_> = decoded.jumpdest_blocks().keys().copied().collect();
    let artifact = analyze(&input);
    let ir = &artifact
        .stages
        .iter()
        .find(|stage| stage.kind == StageKind::Baseline)
        .unwrap()
        .ir;
    let bridges: Vec<_> = ir
        .blocks
        .iter()
        .filter(|block| block.source.unwrap().pc == pcs[3])
        .collect();
    assert!(bridges.len() >= 3);
    for bridge in bridges {
        let targets: std::collections::BTreeSet<_> = ir
            .edges
            .iter()
            .filter(|edge| edge.from == bridge.id)
            .map(|edge| {
                ir.blocks
                    .iter()
                    .find(|block| block.id == edge.to)
                    .unwrap()
                    .source
                    .unwrap()
                    .pc
            })
            .collect();
        assert_eq!(targets.len(), 1, "{targets:?}");
        assert!(!bridge.terminator.has_invalid_jump());
    }
    for source in [pcs[1], pcs[2]] {
        oracle(&input, &artifact, &[U256::from(source), U256::from(pcs[4])]);
        oracle(&input, &artifact, &[U256::from(source), U256::from(pcs[3])]);
    }
}

#[test]
fn terminal_contexts_join_control_metadata_and_keep_their_words_and_physical_heights() {
    for extra_tail in [false, true] {
        let mut a = Asm::default();
        a.number(0).op(0x35).number(255).op(0x16).op(0x56);
        a.dest("left").target("left").target("done").op(0x56);
        a.dest("right");
        if extra_tail {
            a.number(17);
        }
        a.target("right").target("done").op(0x56);
        // The shared terminal is outside the initial BYTE-sized target range.
        a.data("padding", &[0; 256]);
        a.dest("done").number(0).op(0x55).op(0x00);
        let input = a.finish();
        let decoded = Program::decode_with_fork(&input.runtime_bytecode, Fork::Osaka).unwrap();
        let pcs: Vec<_> = decoded.jumpdest_blocks().keys().copied().collect();
        let artifact = analyze(&input);
        let ir = &artifact
            .stages
            .iter()
            .find(|stage| stage.kind == StageKind::Baseline)
            .unwrap()
            .ir;
        let terminal: Vec<_> = ir
            .blocks
            .iter()
            .filter(|block| block.source.unwrap().pc == pcs[2])
            .collect();
        let mut heights: Vec<_> = terminal
            .iter()
            .map(|block| block.parameters.len())
            .collect();
        heights.sort_unstable();
        assert_eq!(heights, if extra_tail { vec![1, 2] } else { vec![1] });
        for source in [pcs[0], pcs[1]] {
            oracle(&input, &artifact, &[U256::from(source)]);
        }
    }
}

#[test]
fn terminal_context_subsumption_keeps_overflow_sensitive_physical_heights() {
    let mut a = Asm::default();
    a.number(0).op(0x35).target("right").op(0x57);
    a.target("left").target("done").op(0x56);
    a.dest("right")
        .number(17)
        .target("right")
        .target("done")
        .op(0x56);
    a.dest("left").op(0x00);
    a.dest("done");
    for _ in 0..1022 {
        a.op(0x5f);
    }
    a.op(0x80).op(0x00);
    let input = a.finish();
    let artifact = analyze(&input);
    let limits = ExecutionLimits {
        max_steps: 2048,
        ..ExecutionLimits::default()
    };
    for condition in [U256::ZERO, U256::ONE] {
        let initial = MemoryHost::new(&input, condition.to_be_bytes::<32>().to_vec());
        let raw = execute_bytecode(&input, &mut initial.clone(), &limits).unwrap();
        assert_eq!(
            matches!(raw.outcome, evm_decompile::ExecutionOutcome::Exceptional { reason } if reason == "EVM stack overflow"),
            condition == U256::ONE
        );
        oracle_host_limits(&input, &artifact, initial, &limits);
    }
}
