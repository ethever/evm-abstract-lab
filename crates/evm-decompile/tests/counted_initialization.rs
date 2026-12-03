//! Loop exit facts describe writes that actually execute on every normal exit.
use evm_decompile::{
    Config, ExecutionLimits, Fork, Input, MemoryHost, StageKind, U256, ValidationStatus, decompile,
    execute_bytecode, execute_ir,
};
#[path = "lifted/error_payloads/fixtures/asm.rs"]
#[allow(dead_code)]
mod assembly;
use assembly::Asm;

fn fill_program(two_bases: bool, overwrite: bool) -> Input {
    let mut a = Asm::default();
    a.number(3);
    if two_bases {
        a.number(0).op(0x35).target("second").op(0x57);
        a.number(128).target("head").op(0x56);
        a.dest("second").number(256).target("head").op(0x56);
    } else {
        a.number(128);
    }
    a.dest("head")
        .number(0x34ab)
        .op(0x81)
        .op(0x52)
        .number(32)
        .op(0x01)
        .op(0x90)
        .number(1)
        .op(0x90)
        .op(0x03)
        .op(0x90)
        .op(0x81)
        .target("head")
        .op(0x57)
        .op(0x50)
        .op(0x50);
    if overwrite {
        a.number(32).op(0x35).number(160).op(0x52);
    }
    a.number(160).op(0x51).number(0).op(0x55).op(0x00);
    a.finish()
}
#[test]
fn counted_writes_are_exact_after_the_last_iteration() {
    let input = fill_program(false, false);
    let a = decompile(&input, &Config::default());
    assert!(
        a.stages
            .iter()
            .all(|s| s.validation.status == ValidationStatus::Passed)
    );
    let stage = a
        .stages
        .iter()
        .find(|s| s.kind == StageKind::Baseline)
        .unwrap();
    let loads = stage
        .ir
        .blocks
        .iter()
        .flat_map(|b| &b.operations)
        .filter(|o| o.opcode == 0x51)
        .collect::<Vec<_>>();
    assert!(!loads.is_empty());
    for load in loads {
        assert_eq!(
            stage.ir.value(load.outputs[0]).unwrap().fact.singleton(),
            Some(U256::from(0x34ab))
        );
    }
    assert!(
        stage
            .ir
            .blocks
            .iter()
            .any(|b| b.operations.iter().any(|o| o.opcode == 0x52))
    );
}
#[test]
fn alternate_entries_and_overwrites_preserve_the_actual_word() {
    for overwrite in [false, true] {
        let input = fill_program(true, overwrite);
        let a = decompile(&input, &Config::default());
        let stage = a
            .stages
            .iter()
            .find(|s| s.kind == StageKind::Baseline)
            .unwrap();
        assert_eq!(input.fork, Fork::Osaka);
        for base_selector in [0_u8, 1] {
            let mut data = vec![0; 64];
            data[31] = base_selector;
            data[63] = 17;
            let mut raw = MemoryHost::new(&input, data);
            let mut graph = raw.clone();
            let limits = ExecutionLimits::default();
            let original = execute_bytecode(&input, &mut raw, &limits).unwrap();
            let recovered = execute_ir(stage, &mut graph, &limits).unwrap();
            assert_eq!(original.outcome, recovered.outcome);
            assert_eq!(raw, graph);
            let expected = if overwrite {
                17
            } else if base_selector == 0 {
                0x34ab
            } else {
                0
            };
            assert_eq!(
                graph.storage.get(&U256::ZERO).copied().unwrap_or_default(),
                U256::from(expected)
            );
        }
    }
}
