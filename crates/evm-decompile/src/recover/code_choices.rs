//! Small correlated code observations live for one block transfer. Repeated
//! uses of one read share its alternatives; distinct reads and CFG joins do
//! not acquire a relation. Ordinary numeric facts remain upper bounds.
use super::{
    Recovery,
    covers::Cover,
    state::{AbstractValue, Cell},
};
use crate::{Cancellation, Config, EntityId, Input, Progress, U256, artifact::Builder};
use analysis_kernel::cost;
use evm_domain::{
    DomainSpec, ProductAlgebra, ValueAlgebra,
    identity::Symbol,
    symbolic::{ExprId, ExprKind},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
    sync::Arc,
};

#[derive(Clone)]
struct Choice {
    seed: EntityId,
    values: Arc<[AbstractValue]>,
}

#[derive(Default)]
pub(super) struct CodeChoices {
    values: BTreeMap<EntityId, Choice>,
    scalars: BTreeMap<EntityId, AbstractValue>,
    algebra: Option<ValueAlgebra<ProductAlgebra>>,
}

impl CodeChoices {
    pub(super) fn new(enabled: bool, spec: DomainSpec) -> Self {
        Self {
            algebra: enabled.then(|| {
                ValueAlgebra::new(ProductAlgebra::from_spec(
                    DomainSpec::new(
                        NonZeroUsize::new(spec.fact_limit()).expect("nonzero fact limit"),
                        NonZeroUsize::new(spec.reduction_rounds()).expect("nonzero rounds"),
                        NonZeroUsize::new(spec.fact_limit()).expect("nonzero fact limit"),
                    )
                    .with_relations(spec.relations()),
                ))
            }),
            ..Self::default()
        }
    }
}

/// These offsets describe complete immutable byte views. A proved zero tail
/// can use the code boundary as its representative even outside a word domain.
pub(super) struct CodeViews {
    pub(super) offsets: Vec<U256>,
}

/// Observe selector constants in immutable entry-table records. This bounded
/// proposal pass evaluates at most the entry block; it makes no reachability
/// claim and does not publish additional numeric facts or target edges.
pub fn propose_code_selectors(input: &Input, config: &Config) -> Vec<u32> {
    if crate::budget::count(input.runtime_bytecode.len()) > config.limits.max_bytecode_bytes
        || config.limits.max_iterations == 0
    {
        return Vec::new();
    }
    let mut bounded = config.clone();
    bounded.limits.max_iterations = bounded.limits.max_iterations.min(1);
    let cancel = Cancellation::default();
    analysis_control::with_cancellation(&cancel, || {
        let mut builder = Builder::new(input, &bounded, &cancel, |_| {});
        if !builder.pay(input.runtime_bytecode.len()) {
            return Vec::new();
        }
        let Ok(program) =
            evm_bytecode::Program::decode_with_fork(&input.runtime_bytecode, input.fork)
        else {
            return Vec::new();
        };
        if !program
            .blocks()
            .first()
            .is_some_and(|block| block.instructions.iter().any(|i| i.opcode == 0x39))
        {
            return Vec::new();
        }
        builder.selector_proposals = Some(BTreeSet::new());
        super::run(&mut builder);
        builder
            .selector_proposals
            .take()
            .unwrap_or_default()
            .into_iter()
            .collect()
    })
}

fn is_selector(expression: &ExprId) -> bool {
    let ExprKind::Operation { opcode, args } = expression.kind() else {
        return false;
    };
    let word = match (opcode, args.as_slice()) {
        (0x1c, [shift, word]) if matches!(shift.kind(), ExprKind::Constant(value) if *value == U256::from(224)) => {
            word
        }
        (0x04, [word, shift]) if matches!(shift.kind(), ExprKind::Constant(value) if *value == U256::from(1) << 224) => {
            word
        }
        _ => return false,
    };
    matches!(word.kind(), ExprKind::Input(atom) if atom.symbol == Symbol::CalldataWord(U256::ZERO))
}

impl<P: FnMut(Progress)> Recovery<'_, P> {
    pub(super) fn record_code_choice(
        &mut self,
        choices: &mut CodeChoices,
        output: EntityId,
        opcode: u8,
        args: &[Cell],
        observation: Option<Cover>,
        output_value: &AbstractValue,
    ) -> Option<()> {
        let Some(algebra) = choices.algebra.as_ref() else {
            return Some(());
        };
        if opcode == 0x14 && args.len() == 2 && self.owner.selector_proposals.is_some() {
            for (selector, field) in [(&args[0], &args[1]), (&args[1], &args[0])] {
                if !selector
                    .abstract_value
                    .expression()
                    .is_some_and(is_selector)
                {
                    continue;
                }
                if !self
                    .owner
                    .pay(cost::key_lookup_work(choices.values.len(), 1))
                {
                    return None;
                }
                let Some(choice) = choices.values.get(&field.value) else {
                    continue;
                };
                for value in choice.values.iter() {
                    if !self.owner.pay(
                        value.singleton_work().saturating_add(cost::key_insert_work(
                            self.owner
                                .selector_proposals
                                .as_ref()
                                .expect("capture enabled")
                                .len(),
                            1,
                            1,
                        )),
                    ) {
                        return None;
                    }
                    if let Some(selector) =
                        value.singleton().and_then(|word| u32::try_from(word).ok())
                    {
                        self.owner
                            .selector_proposals
                            .as_mut()
                            .expect("capture enabled")
                            .insert(selector);
                    }
                }
            }
        }
        if !self.owner.pay(
            args.len()
                .saturating_mul(cost::key_lookup_work(choices.scalars.len(), 1)),
        ) {
            return None;
        }
        let scalar = if evm_bytecode::word::arity(opcode) == Some(args.len()) {
            let mut operands = Vec::with_capacity(args.len());
            for arg in args {
                let value: &AbstractValue = choices
                    .scalars
                    .get(&arg.value)
                    .unwrap_or(&arg.abstract_value);
                if !self.owner.pay(value.clone_work()) {
                    return None;
                }
                operands.push(value.clone());
            }
            if !self.owner.pay(algebra.operation_work(opcode, &operands)) {
                return None;
            }
            algebra.apply(opcode, &operands)
        } else {
            if !self.owner.pay(output_value.clone_work()) {
                return None;
            }
            output_value.clone()
        };
        if !self
            .owner
            .pay(cost::key_insert_work(choices.scalars.len(), 1, 1))
        {
            return None;
        }
        choices.scalars.insert(output, scalar);
        let choice = if let Some(words) = observation.filter(|words| {
            words.len() > 1
                && words.len() <= self.algebra.spec().fact_limit()
                && words.len() <= self.program.byte_len()
        }) {
            if !self.owner.pay(words.len().saturating_mul(8)) {
                return None;
            }
            let mut values = Vec::with_capacity(words.len());
            for word in words.iter() {
                if !self.owner.pay(self.algebra.literal_quote_work(*word)) {
                    return None;
                }
                values.push(AbstractValue::constant(*word));
            }
            Choice {
                seed: output,
                values: values.into(),
            }
        } else {
            if choices.values.is_empty() || evm_bytecode::word::arity(opcode) != Some(args.len()) {
                return Some(());
            }
            if !self.owner.pay(
                args.len()
                    .saturating_mul(cost::key_lookup_work(choices.values.len(), 1)),
            ) {
                return None;
            }
            let related: Vec<_> = args
                .iter()
                .filter_map(|arg| choices.values.get(&arg.value))
                .collect();
            let Some(first) = related.first() else {
                return Some(());
            };
            if related.iter().any(|choice| choice.seed != first.seed) {
                return Some(());
            }
            let mut values = Vec::with_capacity(first.values.len());
            for index in 0..first.values.len() {
                let mut operands = Vec::with_capacity(args.len());
                for arg in args {
                    let value: &AbstractValue = choices.values.get(&arg.value).map_or_else(
                        || {
                            choices
                                .scalars
                                .get(&arg.value)
                                .unwrap_or(&arg.abstract_value)
                        },
                        |choice| &choice.values[index],
                    );
                    if !self.owner.pay(value.clone_work()) {
                        return None;
                    }
                    operands.push(value.clone());
                }
                if !self.owner.pay(algebra.operation_work(opcode, &operands)) {
                    return None;
                }
                values.push(algebra.apply(opcode, &operands));
            }
            Choice {
                seed: first.seed,
                values: values.into(),
            }
        };
        if !self.owner.pay(
            cost::key_insert_work(choices.values.len(), 1, 1).saturating_add(choice.values.len()),
        ) {
            return None;
        }
        choices.values.insert(output, choice);
        Some(())
    }

    pub(super) fn code_choice_views(
        &mut self,
        choices: &CodeChoices,
        source: &Cell,
    ) -> Option<Option<CodeViews>> {
        if choices.algebra.is_none() {
            return Some(None);
        }
        if !self
            .owner
            .pay(cost::key_lookup_work(choices.values.len(), 1))
        {
            return None;
        }
        let values: &[AbstractValue] = if let Some(choice) = choices.values.get(&source.value) {
            &choice.values
        } else if let Some(value) = choices.scalars.get(&source.value) {
            std::slice::from_ref(value)
        } else {
            return Some(None);
        };
        let mut offsets = BTreeSet::new();
        for value in values {
            if !self.owner.pay(value.singleton_work()) {
                return None;
            }
            let words = if let Some(word) = value.singleton() {
                vec![word]
            } else if let Some(words) = value.constants() {
                if !self.owner.pay(
                    words
                        .len()
                        .saturating_mul(value.work_size().saturating_add(4)),
                ) {
                    return None;
                }
                words
                    .iter()
                    .copied()
                    .filter(|word| value.numeric().contains(*word))
                    .collect()
            } else {
                let Some(words) = self.bounded_observation_offsets(
                    value,
                    Some(U256::from(self.program.byte_len())),
                )?
                else {
                    return Some(None);
                };
                words
            };
            if !self
                .owner
                .pay(words.len().saturating_mul(cost::key_insert_work(
                    offsets.len().saturating_add(words.len()),
                    4,
                    4,
                )))
            {
                return None;
            }
            offsets.extend(words);
            if offsets.len() > self.program.byte_len().max(self.algebra.spec().capacity()) {
                return Some(None);
            }
        }
        Some((!offsets.is_empty()).then(|| CodeViews {
            offsets: offsets.into_iter().collect(),
        }))
    }
}
