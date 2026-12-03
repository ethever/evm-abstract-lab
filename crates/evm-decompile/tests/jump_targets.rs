//! Decoded destinations and private numeric facts jointly describe jump outcomes.
use evm_bytecode::Program;
use evm_decompile::{
    Artifact, Cancellation, Completion, Config, DiagnosticCode, ExecutionDomain, ExecutionLimits,
    ExecutionOutcome, Fork, Input, MemoryHost, Stage, StageKind, Strategy, Terminator,
    TextExportStatus, U256, ValidationStatus, decompile, execute_bytecode, execute_ir,
    execute_structured, export_text, render_text,
};
use std::collections::BTreeSet;

#[path = "lifted/error_payloads/fixtures/asm.rs"]
#[allow(dead_code)]
mod assembly;
use assembly::Asm;

fn input(hex: &str) -> Input {
    let program = Program::from_hex_with_fork(hex, Fork::Osaka).unwrap();
    Input::new(program.bytes().to_vec(), Fork::Osaka)
}

fn analyze(input: &Input) -> Artifact {
    let artifact = decompile(
        input,
        &Config {
            strategy: Strategy::Dispatcher,
            execution_domain: ExecutionDomain::EthereumTransactions,
            ..Config::default()
        },
    );
    assert!(
        artifact
            .stages
            .iter()
            .all(|stage| { stage.validation.status == ValidationStatus::Passed }),
        "{:?}",
        artifact.diagnostics
    );
    let restored: Artifact =
        serde_json::from_slice(&serde_json::to_vec(&artifact).unwrap()).unwrap();
    assert_eq!(artifact, restored);
    assert!(artifact.admits_schema());
    artifact
}

fn baseline(artifact: &Artifact) -> &Stage {
    artifact
        .stages
        .iter()
        .find(|stage| stage.kind == StageKind::Baseline)
        .unwrap()
}

fn destinations(stage: &Stage, terminator: &Terminator) -> BTreeSet<usize> {
    terminator
        .edges()
        .into_iter()
        .map(|id| {
            let edge = stage.ir.edge(id).unwrap();
            stage.ir.block(edge.to).unwrap().source.unwrap().pc
        })
        .collect()
}

fn equivalent(input: &Input, artifact: &Artifact, host: MemoryHost) {
    let limits = ExecutionLimits::default();
    let mut raw_host = host.clone();
    let raw = execute_bytecode(input, &mut raw_host, &limits).unwrap();
    for stage in artifact
        .stages
        .iter()
        .filter(|stage| stage.kind != StageKind::Decoded)
    {
        let mut graph_host = host.clone();
        let graph = execute_ir(stage, &mut graph_host, &limits).unwrap();
        assert_eq!(raw.outcome, graph.outcome, "{:?}", stage.kind);
        assert_eq!(raw.observations(), graph.observations(), "{:?}", stage.kind);
        assert_eq!(raw_host, graph_host);
        if stage.ir.structured.is_some() {
            let mut syntax_host = host.clone();
            let syntax = execute_structured(stage, &mut syntax_host, &limits).unwrap();
            assert_eq!(raw.outcome, syntax.outcome, "{:?}", stage.kind);
            assert_eq!(
                raw.observations(),
                syntax.observations(),
                "{:?}",
                stage.kind
            );
            assert_eq!(raw_host, syntax_host);
        }
    }
}

#[test]
fn dynamic_jumps_without_decoded_destinations_are_explicitly_exceptional() {
    for hex in ["3456", "605b503456"] {
        let input = input(hex);
        let artifact = analyze(&input);
        assert_eq!(
            artifact.completion,
            Completion::Complete,
            "{:?}",
            artifact.diagnostics
        );
        assert!(matches!(&baseline(&artifact).ir.blocks[0].terminator,
            Terminator::Jump { edges, unresolved: false, invalid_fallback: true, .. }
            if edges.is_empty()));
        assert!(
            !artifact
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == DiagnosticCode::UnknownJump)
        );
        for target in [U256::ZERO, U256::from(1), U256::MAX] {
            let mut host = MemoryHost::new(&input, Vec::new());
            host.context.insert(0x34, target);
            equivalent(&input, &artifact, host);
        }
        let mut downgraded = artifact.clone();
        downgraded.schema_version = 12;
        assert!(!downgraded.admits_schema());
    }
}

#[test]
fn imported_artifacts_cannot_combine_unknown_and_exceptional_fallbacks() {
    for hex in ["3456", "33345700"] {
        let input = input(hex);
        let artifact = analyze(&input);
        for schema in [12, 13] {
            let mut changed = artifact.clone();
            changed.schema_version = schema;
            for stage in &mut changed.stages {
                for block in &mut stage.ir.blocks {
                    match &mut block.terminator {
                        Terminator::Jump {
                            unresolved,
                            invalid_fallback: true,
                            ..
                        }
                        | Terminator::Branch {
                            unresolved,
                            invalid_fallback: true,
                            ..
                        } => *unresolved = true,
                        _ => {}
                    }
                }
            }
            let imported: Artifact =
                serde_json::from_slice(&serde_json::to_vec(&changed).unwrap()).unwrap();
            assert!(!imported.admits_schema());
            let output = export_text(&imported, &Cancellation::default());
            assert_eq!(output.status, TextExportStatus::Limited);
            assert!(
                output
                    .text
                    .contains("invalid artifact schema or execution scope")
            );
            assert!(
                !output.text.contains("partial_indirect_exit(")
                    && !output.text.contains("invalid_jump(")
            );
        }
    }
}

#[test]
fn impossible_dynamic_taken_arm_preserves_jumpi_false_continuation() {
    let input = input("33345700");
    let artifact = analyze(&input);
    assert_eq!(artifact.completion, Completion::Complete);
    assert!(matches!(&baseline(&artifact).ir.blocks[0].terminator,
        Terminator::Branch { then_edges, else_edge: Some(_), unresolved: false, invalid_fallback: true, .. }
        if then_edges.is_empty()));
    for condition in [U256::ZERO, U256::from(1)] {
        for target in [U256::ZERO, U256::MAX] {
            let mut host = MemoryHost::new(&input, Vec::new());
            host.context.extend([(0x33, condition), (0x34, target)]);
            equivalent(&input, &artifact, host);
        }
    }
}

#[test]
fn arbitrary_unknown_target_with_a_destination_keeps_the_discovery_policy() {
    let artifact = analyze(&input("34565b00"));
    assert_eq!(artifact.completion, Completion::Partial);
    assert!(matches!(&baseline(&artifact).ir.blocks[0].terminator,
        Terminator::Jump { edges, unresolved: true, invalid_fallback: false, .. }
        if edges.is_empty()));
}

#[test]
fn broad_address_and_nearly_unbounded_targets_do_not_expand_to_every_destination() {
    let mut modulo = vec![0x7f];
    modulo.extend([0xff; 32]);
    modulo.extend([0x34, 0x06, 0x56, 0x5b, 0x00]);
    for input in [input("33565b00"), Input::new(modulo, Fork::Osaka)] {
        let artifact = analyze(&input);
        assert_eq!(artifact.completion, Completion::Partial);
        assert!(matches!(&baseline(&artifact).ir.blocks[0].terminator,
            Terminator::Jump { edges, unresolved: true, invalid_fallback: false, .. }
            if edges.is_empty()));
    }
}

#[test]
fn caller_permutation_has_exact_target_and_exception_witnesses() {
    let input = input("33602018565b00");
    let artifact = analyze(&input);
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    let stage = baseline(&artifact);
    assert_eq!(
        destinations(stage, &stage.ir.blocks[0].terminator),
        BTreeSet::from([5])
    );
    assert!(matches!(
        &stage.ir.blocks[0].terminator,
        Terminator::Jump {
            unresolved: false,
            invalid_fallback: true,
            ..
        }
    ));
    assert!(
        artifact
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.starts_with("exact_image:")
                && diagnostic.message.contains("nonempty invalid complement"))
    );
    for caller in [0, 37] {
        let mut host = MemoryHost::new(&input, Vec::new());
        host.context.insert(0x33, U256::from(caller));
        let outcome = execute_bytecode(&input, &mut host.clone(), &ExecutionLimits::default())
            .unwrap()
            .outcome;
        assert_eq!(
            matches!(outcome, ExecutionOutcome::Exit { .. }),
            caller == 37
        );
        equivalent(&input, &artifact, host);
    }
}

#[test]
fn exact_address_image_respects_width_and_supported_inverse_operations() {
    for (hex, target, caller) in [
        ("5b33600101565b00", 6, 5),
        ("33600301565b00", 5, 2),
        ("33606403565b00", 5, 95),
        ("3360039003565b00", 6, 9),
    ] {
        let input = input(hex);
        let artifact = analyze(&input);
        assert_eq!(
            artifact.completion,
            Completion::Complete,
            "{hex}: {:?}",
            artifact.diagnostics
        );
        let stage = baseline(&artifact);
        assert_eq!(
            destinations(stage, &stage.ir.blocks[0].terminator),
            BTreeSet::from([target])
        );
        for word in [U256::ZERO, U256::from(caller), U256::MAX >> 96usize] {
            let mut host = MemoryHost::new(&input, Vec::new());
            host.context.insert(0x33, word);
            equivalent(&input, &artifact, host);
        }
    }
    let artifact = analyze(&input("333018565b00"));
    assert_eq!(artifact.completion, Completion::Partial);
    assert!(
        !artifact
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.starts_with("exact_image:"))
    );
}

#[test]
fn wide_target_constraints_still_close_empty_or_selective_intersections() {
    let mut empty = vec![0x34, 0x79];
    empty.extend(
        (U256::from(1) << 200usize).to_be_bytes::<32>()[6..]
            .iter()
            .copied(),
    );
    empty.extend([0x17, 0x56, 0x5b, 0x00]);
    let input = Input::new(empty, Fork::Osaka);
    let artifact = analyze(&input);
    assert_eq!(artifact.completion, Completion::Complete);
    assert!(matches!(&baseline(&artifact).ir.blocks[0].terminator,
        Terminator::Jump { edges, unresolved: false, invalid_fallback: true, .. }
        if edges.is_empty()));
    for value in [U256::ZERO, U256::MAX] {
        let mut host = MemoryHost::new(&input, Vec::new());
        host.context.insert(0x34, value);
        equivalent(&input, &artifact, host);
    }
    let mut selective = vec![0x34, 0x7f];
    selective.extend((U256::MAX - U256::from(1)).to_be_bytes::<32>());
    selective.extend([0x16, 0x56, 0x5b, 0x5b, 0x00]);
    let input = Input::new(selective, Fork::Osaka);
    let artifact = analyze(&input);
    assert_eq!(artifact.completion, Completion::Complete);
    let stage = baseline(&artifact);
    assert_eq!(
        destinations(stage, &stage.ir.blocks[0].terminator),
        BTreeSet::from([36])
    );
    for value in [0, 36, 37, 38] {
        let mut host = MemoryHost::new(&input, Vec::new());
        host.context.insert(0x34, U256::from(value));
        equivalent(&input, &artifact, host);
    }
}

#[test]
fn bounded_modulo_recovers_all_67_destinations_at_default_constant_capacity() {
    let mut bytes = vec![0x60, 67, 0x48, 0x06, 0x60, 8, 0x01, 0x56];
    bytes.extend([0x5b; 67]);
    bytes.push(0);
    let input = Input::new(bytes, Fork::Osaka);
    let artifact = analyze(&input);
    assert_eq!(artifact.config.limits.max_constant_set, 8);
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    let stage = baseline(&artifact);
    assert_eq!(
        destinations(stage, &stage.ir.blocks[0].terminator),
        (8..75).collect()
    );
    assert!(!stage.ir.blocks[0].terminator.has_invalid_jump());
    for basefee in [0, 1, 66, 67, 133, u64::MAX] {
        let mut host = MemoryHost::new(&input, Vec::new());
        host.context.insert(0x48, U256::from(basefee));
        equivalent(&input, &artifact, host);
    }
}

#[test]
fn byte_targets_retain_normal_edges_and_the_non_enumerable_invalid_remainder() {
    let input = input("5f355f1a565b005b00");
    let artifact = analyze(&input);
    assert_eq!(
        artifact.completion,
        Completion::Complete,
        "{:?}",
        artifact.diagnostics
    );
    let stage = baseline(&artifact);
    assert_eq!(
        destinations(stage, &stage.ir.blocks[0].terminator),
        BTreeSet::from([5, 7])
    );
    assert!(matches!(
        stage.ir.blocks[0].terminator,
        Terminator::Jump {
            unresolved: false,
            invalid_fallback: true,
            ..
        }
    ));
    for target in 0..=u8::MAX {
        equivalent(&input, &artifact, MemoryHost::new(&input, vec![target]));
    }
}

#[test]
fn bit_membership_excludes_destinations_outside_the_mask() {
    let mut bytes = vec![0x5f, 0x35, 0x60, 0xa0, 0x16, 0x56];
    for pc in [32, 64, 128, 160] {
        bytes.resize(pc, 0);
        bytes.extend([0x5b, 0]);
    }
    let input = Input::new(bytes, Fork::Osaka);
    let artifact = analyze(&input);
    assert_eq!(artifact.completion, Completion::Complete);
    let stage = baseline(&artifact);
    assert_eq!(
        destinations(stage, &stage.ir.blocks[0].terminator),
        BTreeSet::from([32, 128, 160])
    );
    for value in [0, 32, 64, 128, 160, 255] {
        equivalent(
            &input,
            &artifact,
            MemoryHost::new(&input, U256::from(value).to_be_bytes::<32>().to_vec()),
        );
    }
}

#[test]
fn finite_invalid_witness_survives_merging_into_an_unknown_target() {
    let input = input("34600757600d565b60ff601b565b6011565b6015565b5f35601b565b56");
    let artifact = analyze(&input);
    assert_eq!(artifact.completion, Completion::Partial);
    let stage = baseline(&artifact);
    let merged = stage
        .ir
        .blocks
        .iter()
        .find(|block| block.source.is_some_and(|span| span.pc == 27))
        .unwrap();
    assert!(matches!(&merged.terminator,
        Terminator::Jump { unresolved: true, invalid_targets, invalid_fallback: false, .. }
        if invalid_targets.contains(&U256::from(255))));
    let text = render_text(&artifact);
    assert!(text.contains("0xff => invalid_jump("), "{text}");
    let mut known_host = MemoryHost::new(&input, Vec::new());
    known_host.context.insert(0x34, U256::from(1));
    equivalent(&input, &artifact, known_host);
    let mut dynamic_host = MemoryHost::new(&input, U256::from(254).to_be_bytes::<32>().to_vec());
    dynamic_host.context.insert(0x34, U256::ZERO);
    let dynamic = execute_ir(stage, &mut dynamic_host, &ExecutionLimits::default()).unwrap();
    assert_eq!(
        dynamic.outcome,
        ExecutionOutcome::PartialJump {
            target: Some(U256::from(254))
        }
    );
}

#[test]
fn refined_target_discards_the_invalid_witness_excluded_by_its_guard() {
    let mut a = Asm::default();
    a.op(0x34)
        .target("constant")
        .op(0x57)
        .op(0x5f)
        .op(0x35)
        .target("join")
        .op(0x56)
        .dest("constant")
        .number(255)
        .target("join")
        .op(0x56)
        .dest("join")
        .op(0x80)
        .number(128)
        .op(0x90)
        .op(0x10)
        .target("small")
        .op(0x57)
        .op(0x50)
        .op(0x00)
        .dest("small")
        .op(0x56);
    let input = a.finish();
    let artifact = analyze(&input);
    let pc = input.runtime_bytecode.len() - 1;
    let jumps: Vec<_> = baseline(&artifact)
        .ir
        .blocks
        .iter()
        .filter(|block| {
            matches!(block.terminator, Terminator::Jump { .. })
                && block
                    .operations
                    .last()
                    .is_some_and(|op| op.source.is_some_and(|span| span.pc == pc))
        })
        .collect();
    assert!(!jumps.is_empty());
    for block in jumps {
        assert!(
            matches!(&block.terminator, Terminator::Jump { invalid_targets, .. }
            if !invalid_targets.contains(&U256::from(255))),
            "{:?}",
            block.terminator
        );
    }
    for route in [0, 1] {
        for value in [0, 127, 128, 255] {
            let mut host = MemoryHost::new(&input, U256::from(value).to_be_bytes::<32>().to_vec());
            host.context.insert(0x34, U256::from(route));
            equivalent(&input, &artifact, host);
        }
    }
}
