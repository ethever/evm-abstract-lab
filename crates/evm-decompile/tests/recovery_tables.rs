//! Packed code records keep their fields correlated within one evaluation.
use evm_bytecode::Program;
use evm_decompile::{
    Artifact, Completion, Config, ExecutionLimits, Fork, Input, MemoryHost, StageKind, U256,
    decompile, execute_bytecode, execute_ir, execute_structured,
};
use std::collections::BTreeSet;

#[path = "lifted/error_payloads/fixtures/asm.rs"]
#[allow(dead_code)]
mod assembly;
use assembly::Asm;

fn record_dispatch(independent: bool, counts: &[usize]) -> (Input, [usize; 3]) {
    let mut a = Asm::default();
    a.number(5)
        .number(u64::try_from(counts.len()).unwrap())
        .number(0)
        .op(0x35)
        .op(0x06)
        .number(5)
        .op(0x02)
        .target("headers")
        .op(0x01)
        .number(27)
        .op(0x39)
        .number(0)
        .op(0x51);
    if independent {
        a.number(5)
            .number(u64::try_from(counts.len()).unwrap())
            .number(64)
            .op(0x35)
            .op(0x06)
            .number(5)
            .op(0x02)
            .target("headers")
            .op(0x01)
            .number(59)
            .op(0x39)
            .number(32)
            .op(0x51);
    } else {
        a.op(0x80);
    }
    a.number(255)
        .op(0x16)
        .number(32)
        .op(0x35)
        .op(0x06)
        .number(3)
        .op(0x02)
        .op(0x90)
        .number(8)
        .op(0x1c)
        .op(0x01)
        .number(3)
        .op(0x90)
        .number(93)
        .op(0x39)
        .number(64)
        .op(0x51)
        .number(8)
        .op(0x1c)
        .number(65535)
        .op(0x16)
        .op(0x56);
    a.dest("normal0")
        .number(11)
        .number(0)
        .op(0x55)
        .op(0x00)
        .dest("normal1")
        .number(22)
        .number(0)
        .op(0x55)
        .op(0x00)
        .dest("padding")
        .number(99)
        .number(0)
        .op(0x55)
        .op(0x00);
    let data_bytes = counts.len() * 5 + counts.iter().map(|n| n + 2).sum::<usize>() * 3;
    a.data("headers", &vec![0; data_bytes]);
    let mut input = a.finish();
    let decoded = Program::decode_with_fork(&input.runtime_bytecode, input.fork).unwrap();
    let targets: Vec<_> = decoded.jumpdest_blocks().keys().copied().collect();
    assert_eq!(targets.len(), 3);
    let targets = [targets[0], targets[1], targets[2]];
    let header = input.runtime_bytecode.len() - data_bytes;
    let mut source = header + counts.len() * 5;
    for (group, count) in counts.iter().copied().enumerate() {
        let word = (U256::from(source) << 8usize) | U256::from(count);
        input.runtime_bytecode[header + 5 * group..header + 5 * (group + 1)]
            .copy_from_slice(&word.to_be_bytes::<32>()[27..]);
        for index in 0..count + 2 {
            let target = if index < count {
                targets[index % 2]
            } else {
                targets[2]
            };
            input.runtime_bytecode[source..source + 3]
                .copy_from_slice(&(U256::from(target) << 8usize).to_be_bytes::<32>()[29..]);
            source += 3;
        }
    }
    (input, targets)
}

fn destinations(artifact: &Artifact) -> BTreeSet<usize> {
    let stage = artifact
        .stages
        .iter()
        .find(|stage| stage.kind == StageKind::Baseline)
        .unwrap();
    let entry = stage.ir.block(stage.ir.entry.unwrap()).unwrap();
    entry
        .terminator
        .edges()
        .iter()
        .map(|edge| {
            stage
                .ir
                .block(stage.ir.edge(*edge).unwrap().to)
                .unwrap()
                .source
                .unwrap()
                .pc
        })
        .collect()
}

fn equivalent(
    input: &Input,
    artifact: &Artifact,
    first: usize,
    index: usize,
    second: usize,
    expected: u64,
) {
    let mut calldata = Vec::new();
    for word in [first, index, second] {
        calldata.extend(U256::from(word).to_be_bytes::<32>());
    }
    let host = MemoryHost::new(input, calldata);
    let limits = ExecutionLimits::default();
    let mut raw_host = host.clone();
    let raw = execute_bytecode(input, &mut raw_host, &limits).unwrap();
    assert_eq!(
        raw_host.storage.get(&U256::ZERO),
        Some(&U256::from(expected))
    );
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
fn one_code_record_cannot_mix_its_base_with_another_records_modulus() {
    let (input, targets) = record_dispatch(false, &[2, 3, 4, 5, 6, 7]);
    let artifact = decompile(&input, &Config::default());
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    let stage = artifact
        .stages
        .iter()
        .find(|stage| stage.kind == StageKind::Baseline)
        .unwrap();
    assert!(
        !stage
            .ir
            .block(stage.ir.entry.unwrap())
            .unwrap()
            .terminator
            .has_invalid_jump()
    );
    assert_eq!(
        destinations(&artifact),
        BTreeSet::from([targets[0], targets[1]])
    );
    for (first, count) in [2, 3, 4, 5, 6, 7].into_iter().enumerate() {
        for index in 0..count {
            equivalent(
                &input,
                &artifact,
                first,
                index,
                0,
                if index % 2 == 0 { 11 } else { 22 },
            );
        }
    }
}

#[test]
fn independent_code_record_reads_keep_their_cross_record_possibilities() {
    let (input, targets) = record_dispatch(true, &[2, 3, 4, 5, 6, 7]);
    let artifact = decompile(&input, &Config::default());
    assert!(destinations(&artifact).contains(&targets[2]));
    equivalent(&input, &artifact, 0, 2, 5, 99);
    equivalent(&input, &artifact, 0, 1, 5, 22);
}

#[test]
fn correlated_code_headers_can_exceed_the_numeric_constant_capacity() {
    let counts = [2, 3, 4, 5, 6, 7, 8, 9, 10];
    let (input, targets) = record_dispatch(false, &counts);
    let artifact = decompile(&input, &Config::default());
    assert_eq!(artifact.config.limits.max_constant_set, 8);
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    let stage = artifact
        .stages
        .iter()
        .find(|stage| stage.kind == StageKind::Baseline)
        .unwrap();
    assert!(
        !stage
            .ir
            .block(stage.ir.entry.unwrap())
            .unwrap()
            .terminator
            .has_invalid_jump()
    );
    assert_eq!(
        destinations(&artifact),
        BTreeSet::from([targets[0], targets[1]])
    );
    for (first, count) in counts.into_iter().enumerate() {
        equivalent(
            &input,
            &artifact,
            first,
            count - 1,
            0,
            if count % 2 == 0 { 22 } else { 11 },
        );
    }
}

#[test]
fn real_packed_hash_records_keep_their_odd_strides_and_selector_candidates() {
    let program = Program::from_hex_with_fork(
        include_str!("fixtures/recovery/packed-records-948ae9e4.hex"),
        Fork::Osaka,
    )
    .unwrap();
    let input = Input::new(program.bytes().to_vec(), Fork::Osaka);
    let config = Config::default();
    let proposals = evm_decompile::propose_code_selectors(&input, &config);
    assert_eq!(proposals.len(), 61);
    let mut refused = config.clone();
    refused.limits.max_iterations = 0;
    assert!(evm_decompile::propose_code_selectors(&input, &refused).is_empty());
    refused = config.clone();
    refused.limits.max_work = 0;
    assert!(evm_decompile::propose_code_selectors(&input, &refused).is_empty());
    let artifact = decompile(&input, &config);
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    assert!(
        !artifact
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == evm_decompile::DiagnosticCode::UnknownJump)
    );
}
