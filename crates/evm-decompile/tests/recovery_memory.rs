//! Code bytes, active allocation and countdown loops feed executable CFG facts.
use evm_decompile::{
    Artifact, Cancellation, Completion, Config, ExecutionDomain, ExecutionLimits, ExternalResponse,
    Fork, Input, MemoryHost, Phase, Stage, StageKind, U256, ValidationStatus, ValueFact, decompile,
    decompile_with_progress, execute_bytecode, execute_ir, execute_structured,
};

#[path = "lifted/error_payloads/fixtures/asm.rs"]
#[allow(dead_code)]
mod assembly;
use assembly::Asm;

fn parse_input(hex: &str) -> Input {
    Input::new(evm_bytecode::parse_hex(hex).unwrap(), Fork::Osaka)
}
fn analyzed(input: &Input) -> Artifact {
    let artifact = decompile(input, &Config::default());
    assert!(
        artifact
            .stages
            .iter()
            .all(|stage| stage.validation.status == ValidationStatus::Passed),
        "{:?}",
        artifact.diagnostics
    );
    artifact
}
fn baseline(artifact: &Artifact) -> &Stage {
    artifact
        .stages
        .iter()
        .find(|stage| stage.kind == StageKind::Baseline)
        .unwrap()
}
fn facts(artifact: &Artifact, opcode: u8) -> Vec<&ValueFact> {
    let stage = baseline(artifact);
    stage
        .ir
        .blocks
        .iter()
        .flat_map(|block| &block.operations)
        .filter(|op| op.opcode == opcode)
        .map(|op| &stage.ir.value(op.outputs[0]).unwrap().fact)
        .collect()
}
fn oracle(input: &Input, artifact: &Artifact, calldata: Vec<u8>) {
    let initial = MemoryHost::new(input, calldata);
    oracle_host(input, artifact, initial);
}
fn oracle_host(input: &Input, artifact: &Artifact, initial: MemoryHost) {
    let limits = ExecutionLimits::default();
    let mut raw_host = initial.clone();
    let raw = execute_bytecode(input, &mut raw_host, &limits);
    for stage in artifact
        .stages
        .iter()
        .filter(|stage| stage.kind != StageKind::Decoded)
    {
        let mut host = initial.clone();
        let result = execute_ir(stage, &mut host, &limits);
        assert_eq!(
            result.as_ref().map(|e| &e.outcome),
            raw.as_ref().map(|e| &e.outcome)
        );
        assert_eq!(host, raw_host);
        if stage.ir.structured.is_some() {
            let mut host = initial.clone();
            let result = execute_structured(stage, &mut host, &limits);
            assert_eq!(
                result.as_ref().map(|e| &e.outcome),
                raw.as_ref().map(|e| &e.outcome)
            );
            assert_eq!(host, raw_host);
        }
    }
}

#[test]
fn codecopy_constant_and_bounded_two_entry_dispatch_are_complete() {
    for (hex, targets) in [
        ("6001600c601f395f51565b000a", vec![10_u64]),
        (
            "60025f3560011660011b601701601e395f51565b005b0000130015",
            vec![19, 21],
        ),
    ] {
        let input = parse_input(hex);
        let artifact = analyzed(&input);
        assert_eq!(
            artifact.completion,
            Completion::Complete,
            "{:?}",
            artifact.diagnostics
        );
        assert_eq!(
            facts(&artifact, 0x51),
            vec![&ValueFact::Constants(
                targets.into_iter().map(U256::from).collect()
            )]
        );
        for index in [0, 1, 2, 255] {
            oracle(
                &input,
                &artifact,
                U256::from(index).to_be_bytes::<32>().to_vec(),
            );
        }
    }
}

#[test]
fn codecopy_zero_extension_partial_overwrite_and_unproved_index_are_sound() {
    for source in [U256::MAX, U256::from(0xffff)] {
        let mut a = Asm::default();
        a.number(32).word(source).number(0).op(0x39);
        a.number(0).op(0x51).number(0).op(0x55).op(0x00);
        let input = a.finish();
        let artifact = analyzed(&input);
        assert_eq!(
            facts(&artifact, 0x51),
            vec![&ValueFact::Constants(vec![U256::ZERO])]
        );
        oracle(&input, &artifact, vec![]);
    }
    let mut a = Asm::default();
    a.number(2).target("data").number(30).op(0x39);
    a.number(0x55).number(31).op(0x53);
    a.number(0).op(0x51).number(0).op(0x55).op(0x00);
    a.data("data", &[0x12, 0x34]);
    let input = a.finish();
    let artifact = analyzed(&input);
    assert_eq!(
        facts(&artifact, 0x51),
        vec![&ValueFact::Constants(vec![U256::from(0x1255)])]
    );
    oracle(&input, &artifact, vec![]);

    let input = parse_input("60025f35601e395f515600");
    let artifact = analyzed(&input);
    assert_eq!(facts(&artifact, 0x51), vec![&ValueFact::Unknown]);
}

#[test]
fn captured_codecopy_entry_recovers_every_table_destination() {
    let input = parse_input(include_str!(
        "fixtures/recovery/codecopy-dispatch-87252773.hex"
    ));
    assert_eq!(
        alloy_primitives::keccak256(&input.runtime_bytecode).to_string(),
        "0x8725277375fb7ff8a05dd1043fa3d23dfac86052f81e468a6e82b019b6eab796"
    );
    let artifact = analyzed(&input);
    let entry = &baseline(&artifact).ir.blocks[0];
    let targets: std::collections::BTreeSet<_> = baseline(&artifact)
        .ir
        .edges
        .iter()
        .filter(|edge| edge.from == entry.id)
        .map(|edge| {
            baseline(&artifact)
                .ir
                .blocks
                .iter()
                .find(|block| block.id == edge.to)
                .unwrap()
                .source
                .unwrap()
                .pc
        })
        .collect();
    assert_eq!(targets, [24, 86, 148].into_iter().collect());
    assert!(!entry.terminator.is_partial());
}

fn byte_indexed_table(
    dynamic_source: bool,
    unknown_join: bool,
) -> (Input, Vec<usize>, Option<usize>) {
    let (mut bytes, source_patch) = if dynamic_source {
        (
            vec![
                0x60, 2, 0x5f, 0x35, 0x60, 248, 0x1c, 0x60, 1, 0x1b, 0x61, 0, 0, 0x01, 0x60, 30,
                0x39, 0x5f, 0x51,
            ],
            11,
        )
    } else {
        (
            vec![
                0x61, 2, 0, 0x61, 0, 0, 0x60, 32, 0x39, 0x5f, 0x35, 0x60, 248, 0x1c, 0x60, 1, 0x1b,
                0x60, 32, 0x01, 0x51, 0x60, 240, 0x1c,
            ],
            4,
        )
    };
    let join = if unknown_join {
        let branch = bytes.len();
        bytes.extend([0x60, 32, 0x35, 0x61, 0, 0, 0x57, 0x61, 0, 0, 0x56]);
        let unknown = u16::try_from(bytes.len()).unwrap();
        bytes.extend([0x5b, 0x50, 0x34]);
        let join = u16::try_from(bytes.len()).unwrap();
        bytes.extend([0x5b, 0x56]);
        bytes[branch + 4..branch + 6].copy_from_slice(&unknown.to_be_bytes());
        bytes[branch + 8..branch + 10].copy_from_slice(&join.to_be_bytes());
        Some(usize::from(join))
    } else {
        bytes.push(0x56);
        None
    };
    // An unused legal destination lies inside the table's numeric hull. A
    // convex-hull projection would incorrectly add it to the exact table set.
    let targets: Vec<_> = (0..146)
        .filter(|index| *index != 73)
        .map(|index| bytes.len() + 2 * index)
        .collect();
    for _ in 0..146 {
        bytes.extend([0x5b, 0x00]);
    }
    let table = u16::try_from(bytes.len()).unwrap();
    bytes[source_patch..source_patch + 2].copy_from_slice(&table.to_be_bytes());
    for index in 0..256 {
        bytes.extend(
            u16::try_from(targets[index % targets.len()])
                .unwrap()
                .to_be_bytes(),
        );
    }
    (Input::new(bytes, Fork::Osaka), targets, join)
}

#[test]
fn full_byte_indexed_tables_keep_exact_targets_at_default_numeric_capacity() {
    for dynamic_source in [false, true] {
        let (input, targets, _) = byte_indexed_table(dynamic_source, false);
        let artifact = analyzed(&input);
        assert_eq!(artifact.config.limits.max_constant_set, 8);
        assert_eq!(
            artifact.completion,
            Completion::Complete,
            "{:?}",
            artifact.diagnostics
        );
        let ir = &baseline(&artifact).ir;
        let entry = &ir.blocks[0];
        let actual: std::collections::BTreeSet<_> = ir
            .edges
            .iter()
            .filter(|edge| edge.from == entry.id)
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
        assert_eq!(actual, targets.into_iter().collect());
        assert!(!entry.terminator.has_invalid_jump());
        for index in [0_u8, 1, 144, 145, 255] {
            let mut data = vec![0; 32];
            data[0] = index;
            oracle(&input, &artifact, data);
        }
    }
}

#[test]
fn an_unknown_incoming_arm_discards_table_cover_completeness() {
    let (input, _, join) = byte_indexed_table(false, true);
    let artifact = analyzed(&input);
    assert_eq!(artifact.completion, Completion::Partial);
    let joined: Vec<_> = baseline(&artifact)
        .ir
        .blocks
        .iter()
        .filter(|block| block.source.unwrap().pc == join.unwrap())
        .collect();
    assert!(!joined.is_empty());
    assert!(joined.iter().all(|block| block.terminator.is_partial()));
    oracle(&input, &artifact, vec![0; 64]);
}

#[test]
fn bounded_indices_past_code_or_initialized_memory_share_a_zero_tail() {
    for dynamic_source in [false, true] {
        let (mut bytes, patch) = if dynamic_source {
            (
                vec![
                    0x60, 32, 0x5f, 0x35, 0x60, 248, 0x1c, 0x60, 5, 0x1b, 0x61, 0, 0, 0x01, 0x5f,
                    0x39, 0x5f, 0x51, 0x56,
                ],
                11,
            )
        } else {
            (
                vec![
                    0x60, 4, 0x61, 0, 0, 0x5f, 0x39, 0x5f, 0x35, 0x60, 248, 0x1c, 0x60, 1, 0x1b,
                    0x51, 0x60, 240, 0x1c, 0x56,
                ],
                3,
            )
        };
        let targets = [bytes.len(), bytes.len() + 2];
        bytes.extend([0x5b, 0x00, 0x5b, 0x00]);
        let source = u16::try_from(bytes.len()).unwrap();
        bytes[patch..patch + 2].copy_from_slice(&source.to_be_bytes());
        for target in targets {
            if dynamic_source {
                bytes.extend(U256::from(target).to_be_bytes::<32>());
            } else {
                bytes.extend(u16::try_from(target).unwrap().to_be_bytes());
            }
        }
        let input = Input::new(bytes, Fork::Osaka);
        let artifact = analyzed(&input);
        assert_eq!(
            artifact.completion,
            Completion::Complete,
            "{:?}",
            artifact.diagnostics
        );
        let stage = baseline(&artifact);
        assert!(stage.ir.blocks[0].terminator.has_invalid_jump());
        for index in [0_u8, 1, 2, 127, 255] {
            let mut data = vec![0; 32];
            data[0] = index;
            oracle(&input, &artifact, data);
        }
    }
}

#[test]
fn msize_tracks_zero_initial_memory_reads_writes_and_rounding() {
    for (hex, expected) in [
        ("5900", 0_u64),
        ("5f5f535900", 32),
        ("5f51505900", 32),
        ("5f5f5f375900", 0),
        ("5f6020535900", 64),
        ("60015f601f375900", 32),
        ("60025f601f375900", 64),
        (
            "5f5f7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff375900",
            0,
        ),
    ] {
        let input = parse_input(hex);
        let artifact = analyzed(&input);
        assert_eq!(
            facts(&artifact, 0x59),
            vec![&ValueFact::Constants(vec![U256::from(expected)])],
            "{hex}"
        );
        oracle(&input, &artifact, vec![]);
    }
    let input = parse_input("59600557005b3456");
    let artifact = analyzed(&input);
    assert_eq!(artifact.completion, Completion::Complete);
    assert!(
        baseline(&artifact)
            .ir
            .blocks
            .iter()
            .all(|block| block.source.unwrap().pc != 5)
    );
    oracle(&input, &artifact, vec![]);
}

#[test]
fn msize_unproved_access_and_different_path_allocations_remain_unknown() {
    let input = parse_input("5f3551505900");
    let artifact = analyzed(&input);
    assert_eq!(facts(&artifact, 0x59), vec![&ValueFact::Unknown]);
    for offset in [0_u64, 64, 1024] {
        oracle(
            &input,
            &artifact,
            U256::from(offset).to_be_bytes::<32>().to_vec(),
        );
    }
    let mut a = Asm::default();
    a.number(0)
        .op(0x35)
        .target("expanded")
        .op(0x57)
        .target("join")
        .op(0x56);
    a.dest("expanded").number(0).number(0).op(0x53);
    a.dest("join").op(0x59).number(0).op(0x55).op(0x00);
    let input = a.finish();
    let artifact = analyzed(&input);
    assert_eq!(facts(&artifact, 0x59), vec![&ValueFact::Unknown]);
    for condition in [0_u64, 1] {
        oracle(
            &input,
            &artifact,
            U256::from(condition).to_be_bytes::<32>().to_vec(),
        );
    }
}

#[test]
fn msize_accounts_for_read_ranges_and_full_call_buffers() {
    for opcode in [0x20, 0xa0, 0x5e, 0xf1, 0xf2, 0xf4, 0xfa, 0xf0, 0xf5] {
        let mut a = Asm::default();
        let expected = match opcode {
            0x20 | 0xa0 => {
                a.number(1).number(64).op(opcode);
                if opcode == 0x20 {
                    a.op(0x50);
                }
                96
            }
            0x5e => {
                a.number(1).number(64).number(0).op(opcode);
                96
            }
            0xf1 | 0xf2 | 0xf4 | 0xfa => {
                a.number(1).number(128).number(1).number(64);
                if matches!(opcode, 0xf1 | 0xf2) {
                    a.number(0);
                }
                a.number(1).number(10000).op(opcode).op(0x50);
                160
            }
            _ => {
                if opcode == 0xf5 {
                    a.number(0);
                }
                a.number(1).number(64).number(0).op(opcode).op(0x50);
                96
            }
        };
        a.op(0x59).op(0x00);
        let input = a.finish();
        let artifact = analyzed(&input);
        assert_eq!(
            facts(&artifact, 0x59),
            vec![&ValueFact::Constants(vec![U256::from(expected)])],
            "{opcode:#x}"
        );
        let mut host = MemoryHost::new(&input, vec![]);
        if matches!(opcode, 0xf0..=0xf2 | 0xf4 | 0xf5 | 0xfa) {
            host.responses.push_back(ExternalResponse {
                result: U256::ONE,
                return_data: vec![],
                storage_writes: Default::default(),
            });
        }
        oracle_host(&input, &artifact, host);
    }
}

fn countdown_fill(alias: bool) -> Input {
    let mut a = Asm::default();
    a.number(352).number(64).op(0x52);
    a.number(64)
        .op(0x51)
        .op(0x80)
        .number(192)
        .op(0x01)
        .number(64)
        .op(0x52);
    a.op(0x80).number(6).op(0x90);
    a.dest("loop").number(8722).op(0x81).op(0x52);
    if alias {
        a.number(0).op(0x35).number(64).op(0x52);
    }
    a.number(32)
        .op(0x01)
        .op(0x90)
        .number(1)
        .op(0x90)
        .op(0x03)
        .op(0x90);
    a.op(0x81)
        .target("loop")
        .op(0x57)
        .op(0x90)
        .op(0x50)
        .op(0x50)
        .op(0x50);
    a.number(64).op(0x51).number(0).op(0x55).op(0x00);
    a.finish()
}

#[test]
fn countdown_array_writes_preserve_disjoint_free_pointer_and_real_aliases_invalidate_it() {
    for alias in [false, true] {
        let input = countdown_fill(alias);
        let artifact = analyzed(&input);
        let expected = if alias {
            ValueFact::Unknown
        } else {
            ValueFact::Constants(vec![U256::from(544)])
        };
        assert_eq!(facts(&artifact, 0x51).last().copied(), Some(&expected));
        let mut host = MemoryHost::new(&input, U256::from(1234).to_be_bytes::<32>().to_vec());
        let raw = execute_bytecode(&input, &mut host, &ExecutionLimits::default()).unwrap();
        let writes: Vec<_> = raw
            .trace
            .iter()
            .filter(|step| step.opcode == 0x52 && step.inputs[1] == U256::from(8722))
            .map(|step| step.inputs[0])
            .collect();
        assert_eq!(
            writes,
            [352_u64, 384, 416, 448, 480, 512]
                .into_iter()
                .map(U256::from)
                .collect::<Vec<_>>()
        );
        oracle(
            &input,
            &artifact,
            U256::from(1234).to_be_bytes::<32>().to_vec(),
        );
    }
}

fn conditional_word_store(a: &mut Asm, base: u64, stride: u64) {
    a.number(base).number(64).op(0x52);
    a.number(7)
        .number(0)
        .op(0x35)
        .number(1)
        .op(0x16)
        .number(stride)
        .op(0x02)
        .number(64)
        .op(0x51)
        .op(0x01)
        .op(0x52);
}

#[test]
fn conditional_word_stores_preserve_disjoint_unaligned_byte_fragments() {
    let initial: [u8; 32] = std::array::from_fn(|index| u8::try_from(index + 1).unwrap());
    let mut expected = [0; 32];
    expected[..28].copy_from_slice(&initial[4..]);
    expected[3] = 255;
    for (base, stride, disjoint) in [(128, 64, true), (8, 56, false)] {
        let mut a = Asm::default();
        a.word(U256::from_be_bytes(initial))
            .number(0)
            .op(0x52)
            .number(255)
            .number(7)
            .op(0x53);
        conditional_word_store(&mut a, base, stride);
        a.number(4).op(0x51).number(0).op(0x55).op(0x00);
        let input = a.finish();
        let artifact = analyzed(&input);
        let old = ValueFact::Constants(vec![U256::from_be_bytes(expected)]);
        if disjoint {
            assert_eq!(facts(&artifact, 0x51).last().copied(), Some(&old));
        } else {
            assert_ne!(facts(&artifact, 0x51).last().copied(), Some(&old));
        }
        for choice in [0_u64, 1] {
            oracle(
                &input,
                &artifact,
                U256::from(choice).to_be_bytes::<32>().to_vec(),
            );
        }
    }
}

#[test]
fn conditional_word_stores_join_pristine_zeros_and_forget_partial_overlaps() {
    for (partial_overlap, initialized) in [(false, false), (false, true), (true, true)] {
        let mut a = Asm::default();
        if initialized {
            a.word(U256::MAX).number(128).op(0x52);
        }
        conditional_word_store(&mut a, 128, if partial_overlap { 16 } else { 32 });
        a.number(128).op(0x51).number(0).op(0x55).op(0x00);
        let input = a.finish();
        let artifact = analyzed(&input);
        let expected = if partial_overlap {
            ValueFact::Unknown
        } else if initialized {
            ValueFact::Constants(vec![U256::from(7), U256::MAX])
        } else {
            ValueFact::Constants(vec![U256::ZERO, U256::from(7)])
        };
        assert_eq!(facts(&artifact, 0x51).last().copied(), Some(&expected));
        for choice in [0_u64, 1] {
            oracle(
                &input,
                &artifact,
                U256::from(choice).to_be_bytes::<32>().to_vec(),
            );
        }
    }
}

#[test]
fn captured_countdown_loop_keeps_the_next_free_pointer_in_both_call_contexts() {
    let input = parse_input(include_str!("fixtures/recovery/array-fill-708d9165.hex"));
    assert_eq!(
        alloy_primitives::keccak256(&input.runtime_bytecode).to_string(),
        "0x708d9165c5017fd8d116b33f93990a6b3b22a39d861988aa09de3e6adff22baf"
    );
    let mut config = Config {
        execution_domain: ExecutionDomain::EthereumTransactions,
        ..Config::default()
    };
    config.limits.max_work = 50_000_000_000;
    let cancel = Cancellation::new();
    let artifact = decompile_with_progress(&input, &config, &cancel, |progress| {
        if progress.phase == Phase::Simplify {
            cancel.cancel();
        }
    });
    assert_eq!(
        artifact.completion,
        Completion::Cancelled,
        "{:?}",
        artifact.diagnostics
    );
    let ir = &baseline(&artifact).ir;
    let loads: Vec<_> = ir
        .blocks
        .iter()
        .flat_map(|block| &block.operations)
        .filter(|op| op.source.unwrap().pc == 8617)
        .map(|op| &ir.value(op.outputs[0]).unwrap().fact)
        .collect();
    assert!(
        loads
            .iter()
            .filter(|fact| fact.singleton() == Some(U256::from(544)))
            .count()
            >= 2,
        "{loads:?}"
    );
}

#[test]
fn mcopy_keeps_known_continuations_and_reads_the_pre_write_snapshot() {
    for (source, destination) in [(0, 64), (0, 16), (32, 16)] {
        let mut a = Asm::default();
        a.target("done")
            .number(source)
            .op(0x52)
            .number(32)
            .number(source)
            .number(destination)
            .op(0x5e)
            .number(destination)
            .op(0x51)
            .op(0x56)
            .dest("done")
            .op(0x00);
        let input = a.finish();
        let artifact = analyzed(&input);
        assert_eq!(
            artifact.completion,
            Completion::Complete,
            "{:?}",
            artifact.diagnostics
        );
        oracle(&input, &artifact, vec![]);
    }
}

#[test]
fn mcopy_unaligned_bytes_and_unknown_sources_keep_their_distinct_precision() {
    let word = U256::from_be_bytes::<32>(std::array::from_fn(|index| {
        u8::try_from(index + 1).unwrap()
    }));
    for (source, destination, width) in [(1, 64, 31), (0, 1, 32), (16, 0, 48)] {
        let mut a = Asm::default();
        a.word(word)
            .number(0)
            .op(0x52)
            .number(width)
            .number(source)
            .number(destination)
            .op(0x5e)
            .number(destination)
            .op(0x51)
            .number(0)
            .op(0x55)
            .op(0x00);
        let input = a.finish();
        let artifact = analyzed(&input);
        assert!(facts(&artifact, 0x51).last().unwrap().singleton().is_some());
        oracle(&input, &artifact, vec![]);
    }
    let mut a = Asm::default();
    a.word(word)
        .number(0)
        .op(0x52)
        .number(32)
        .number(0)
        .op(0x35)
        .number(64)
        .op(0x5e)
        .number(64)
        .op(0x51)
        .number(0)
        .op(0x55)
        .op(0x00);
    let input = a.finish();
    let artifact = analyzed(&input);
    assert_eq!(*facts(&artifact, 0x51)[0], ValueFact::Unknown);
    for source in [0, 1, 64] {
        oracle(
            &input,
            &artifact,
            U256::from(source).to_be_bytes::<32>().to_vec(),
        );
    }
}
