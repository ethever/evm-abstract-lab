//! A real fork-specific REVM transaction supplies constructive lower witnesses.
//! A fixed in-memory world qualifies these as model witnesses, not historical
//! mainnet transactions. A trace prefix is useful only for transfers actually
//! observed before it ends.
use super::Case;
use alloy_primitives::{Address, Bytes, U256};
use evm_decompile::Input;
use revm::{
    Context, InspectEvm, Inspector, MainBuilder, MainContext,
    context::TxEnv,
    context_interface::{ContextTr, JournalTr},
    database::InMemoryDB,
    interpreter::{Interpreter, interpreter::EthInterpreter, interpreter_types::Jumps},
    primitives::TxKind,
    state::{AccountInfo, Bytecode},
};
pub(super) const GAS: u64 = 1_000_000;
pub(super) struct Step {
    pub pc: usize,
    pub op: u8,
    pub target: Option<U256>,
    pub condition: Option<U256>,
}
pub(super) struct Trace {
    pub steps: Vec<Step>,
    pub invalid_jump: bool,
}
struct Capture {
    root: Address,
    code_length: usize,
    beneficiary_bound: bool,
    depth: Option<usize>,
    steps: Vec<Step>,
    cut: bool,
}
impl<CTX: ContextTr> Inspector<CTX, EthInterpreter> for Capture {
    fn step(&mut self, interpreter: &mut Interpreter, context: &mut CTX) {
        let depth = context.journal().depth();
        let root_depth = *self.depth.get_or_insert(depth);
        if self.cut || depth != root_depth || interpreter.input.target_address != self.root {
            return;
        }
        if interpreter.bytecode.pc() >= self.code_length {
            // REVM pads ordinary runtime with STOP. EndOfCode has no source
            // instruction in the decompiler's graph.
            return;
        }
        if self.steps.len() >= 100_000 {
            self.cut = true;
            return;
        }
        let op = interpreter.bytecode.opcode();
        // The fixture has no authenticated chain state. Do not treat its
        // empty accounts, storage, or canned block environment as evidence of
        // reachability in a real deployment. A prior executed jump is still
        // evidence when this prefix already includes its destination.
        if matches!(op,0x31|0x3a|0x3b|0x3c|0x3f|0x40|0x42..=0x4a|0x54|0x55|0x5c|0x5d|0xf0..=0xf2|0xf4|0xf5|0xfa|0xff)
            || (op == 0x41 && !self.beneficiary_bound)
        {
            self.cut = true;
            return;
        }
        self.steps.push(Step {
            pc: interpreter.bytecode.pc(),
            op,
            target: matches!(op, 0x56 | 0x57)
                .then(|| interpreter.stack.peek(0).ok())
                .flatten(),
            condition: (op == 0x57)
                .then(|| interpreter.stack.peek(1).ok())
                .flatten(),
        });
    }
}
pub(super) fn replay(input: &Input, case: &Case) -> Result<Trace, String> {
    let mut root = case
        .address
        .unwrap_or_else(|| Address::with_last_byte(0xa1));
    if case.address.is_none() && case.caller == root {
        root = Address::with_last_byte(0xa2);
    }
    if root == case.caller {
        return Err("the witness sender cannot also be the installed runtime account".into());
    }
    let code = Bytecode::new_raw(Bytes::copy_from_slice(&input.runtime_bytecode));
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        root,
        AccountInfo::new(U256::ZERO, 1, code.hash_slow(), code),
    );
    db.insert_account_info(
        case.caller,
        AccountInfo {
            balance: U256::MAX,
            ..Default::default()
        },
    );
    let context = Context::mainnet()
        .modify_cfg_chained(|cfg| cfg.set_spec_and_mainnet_gas_params(input.fork.spec_id()))
        .modify_block_chained(|block| {
            block.gas_limit = GAS;
            block.basefee = 0;
            if let Some(coinbase) = case.coinbase {
                block.beneficiary = coinbase;
            }
        })
        .with_db(db);
    let mut evm = context.build_mainnet_with_inspector(Capture {
        root,
        code_length: input.runtime_bytecode.len(),
        beneficiary_bound: case.coinbase.is_some(),
        depth: None,
        steps: vec![],
        cut: false,
    });
    let tx = TxEnv::builder()
        .caller(case.caller)
        .kind(TxKind::Call(root))
        .data(case.calldata.clone())
        .value(case.value)
        .gas_limit(GAS)
        .gas_price(0)
        .build()
        .map_err(|e| e.to_string())?;
    let result = evm.inspect_tx(tx).map_err(|e| e.to_string())?;
    let invalid_jump = !evm.inspector.cut
        && matches!(
            result.result,
            revm::context_interface::result::ExecutionResult::Halt {
                reason: revm::context_interface::result::HaltReason::InvalidJump,
                ..
            }
        );
    Ok(Trace {
        steps: evm.inspector.steps,
        invalid_jump,
    })
}
