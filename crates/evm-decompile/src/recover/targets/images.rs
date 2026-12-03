//! Exact images of total entry expressions over a full immutable address
//! domain. Every retained PC has an inverse source witness; unsupported or
//! path-constrained expressions retain the ordinary open-target policy.
use super::ClosedTargets;
use crate::{
    Progress, U256,
    recover::{
        Recovery,
        state::{AbstractValue, State},
    },
};
use analysis_kernel::cost;
use evm_domain::{
    identity::Symbol,
    symbolic::{ExprId, ExprKind},
};

#[derive(Clone, Copy, Debug)]
enum Step {
    Xor(U256),
    Add(U256),
    Sub(U256),
    ReverseSub(U256),
    Not,
}
impl Step {
    fn inverse(self, word: U256) -> U256 {
        match self {
            Self::Xor(constant) => word ^ constant,
            Self::Add(constant) => word.wrapping_sub(constant),
            Self::Sub(constant) => word.wrapping_add(constant),
            Self::ReverseSub(constant) => constant.wrapping_sub(word),
            Self::Not => !word,
        }
    }
}

#[derive(Clone)]
struct Image {
    source: Symbol,
    steps: Vec<Step>,
}

impl Image {
    fn parse(mut expression: &ExprId) -> Option<Self> {
        let mut steps = Vec::new();
        loop {
            match expression.kind() {
                ExprKind::Input(atom)
                    if matches!(
                        atom.symbol,
                        Symbol::Caller | Symbol::Origin | Symbol::To | Symbol::Coinbase
                    ) =>
                {
                    // Direct open inputs keep the discovery policy; this proof
                    // rule owns explicit word permutations and their inverses.
                    return (!steps.is_empty()).then_some(Self {
                        source: atom.symbol,
                        steps,
                    });
                }
                ExprKind::Operation { opcode: 0x19, args } if args.len() == 1 => {
                    steps.push(Step::Not);
                    expression = &args[0];
                }
                ExprKind::Operation { opcode, args } if args.len() == 2 => {
                    let (constant, variable, left_constant) = match (args[0].kind(), args[1].kind())
                    {
                        (ExprKind::Constant(constant), _) => (*constant, &args[1], true),
                        (_, ExprKind::Constant(constant)) => (*constant, &args[0], false),
                        _ => return None,
                    };
                    steps.push(match opcode {
                        0x18 => Step::Xor(constant),
                        0x01 => Step::Add(constant),
                        0x03 if left_constant => Step::ReverseSub(constant),
                        0x03 => Step::Sub(constant),
                        _ => return None,
                    });
                    expression = variable;
                }
                _ => return None,
            }
        }
    }
    fn witness(&self, target: U256) -> Option<U256> {
        let source = self
            .steps
            .iter()
            .fold(target, |word, step| step.inverse(word));
        (source >> 160usize == U256::ZERO).then_some(source)
    }
}

impl<P: FnMut(Progress)> Recovery<'_, P> {
    pub(in crate::recover) fn exact_image_targets(
        &mut self,
        from: usize,
        value: &AbstractValue,
        state: &State,
    ) -> Option<Option<ClosedTargets>> {
        if self.ir.entry != Some(self.ir.blocks[from].id)
            || !self.states[from]
                .as_ref()
                .expect("reached entry")
                .stack
                .is_empty()
            || !state.relations.is_empty()
        {
            return Some(None);
        }
        let instructions = &self.program.blocks()[self.origins[from]].instructions;
        if !self.owner.pay(instructions.len().saturating_mul(4)) {
            return None;
        }
        if instructions
            .last()
            .is_none_or(|instruction| instruction.opcode != 0x56)
            || instructions[..instructions.len() - 1]
                .iter()
                .any(|instruction| {
                    !matches!(
                        instruction.opcode,
                        0x30 | 0x32 | 0x33 | 0x38 | 0x41 | 0x50 | 0x58 | 0x5b | 0x5f..=0x9f
                    ) && evm_bytecode::word::arity(instruction.opcode).is_none()
                })
        {
            return Some(None);
        }
        let Some(expression) = value.expression() else {
            return Some(None);
        };
        if !self.owner.pay(expression.work_size().saturating_mul(16)) {
            return None;
        }
        let Some(image) = Image::parse(expression) else {
            return Some(None);
        };
        let count = self.program.jumpdest_blocks().len();
        let step_work = image
            .steps
            .len()
            .saturating_mul(128)
            .saturating_add(value.numeric().work_size())
            .saturating_add(256);
        if !self.owner.pay(
            count
                .saturating_add(1)
                .saturating_mul(step_work)
                .saturating_add(count.saturating_mul(cost::key_lookup_work(count, 1))),
        ) {
            return None;
        }
        let mut legal = Vec::new();

        for pc in self.program.jumpdest_blocks().keys().copied() {
            if image.witness(U256::from(pc)).is_some() {
                if !value.numeric().contains(U256::from(pc)) {
                    return Some(None);
                }
                legal.push(pc);

                if legal.len() > self.algebra.spec().fact_limit() {
                    return Some(None);
                }
            }
        }
        // The image contains 2^160 distinct words. Host-sized bytecode has
        // strictly fewer destinations, so at least one image word is invalid.
        let proof = format!(
            "exact_image: {:?} permutation over 160 bits, {} matching JUMPDESTs, nonempty invalid complement",
            image.source,
            legal.len()
        );
        if !self
            .owner
            .pay(
                proof
                    .len()
                    .saturating_add(cost::key_insert_work(self.image_proofs.len(), 1, 1)),
            )
        {
            return None;
        }
        self.image_proofs.insert(self.ir.blocks[from].id, proof);
        Some(Some(ClosedTargets {
            legal,
            invalid_fallback: true,
        }))
    }
}
