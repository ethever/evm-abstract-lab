//! Independent local fixed point. SSA identities stay stable across transfers;
//! temporary equality identities belong to one execution of a block.
//! Stack height and literal control provenance select separate blocks. Numeric
//! facts still converge inside each context; its identity never follows widening.
//! Shared product values and common path guarantees remain private executable
//! facts. Wire summaries only describe observations across all evaluations.

mod bounds;
mod code_choices;
mod context;
mod covers;
mod feedback;
mod fill;
mod memory;
mod pointers;
mod state;
mod targets;
mod value_index;
mod values;

use crate::budget::{constant_capacity, count as wide_count};
use crate::{
    Block, Completion, DiagnosticCode, Edge, EdgeKind, EntityId, ExitKind, FactScope, Ir,
    Operation, Phase, Progress, Severity, SourceSpan, StageKind, Terminator, U256, Value,
    ValueFact, ValueKind, artifact::Builder, effects::effects,
};
use analysis_kernel::{Worklist, cost};
pub use code_choices::propose_code_selectors;
use context::{ContextDemand, ContextKey};
use evm_bytecode::Program;
use evm_domain::{
    DomainSpec, EvmNumericAlgebra, FiniteConstantSet, FiniteSetAlgebra, ProductAlgebra,
    ValueAlgebra,
};
use feedback::FeedbackGraph;
use state::{Address, Cell, State};
use std::{collections::BTreeMap, num::NonZeroUsize};
use targets::{JumpEdges, JumpSite, TargetCandidates, TargetPools};

pub(crate) fn run(owner: &mut Builder<impl FnMut(Progress)>) -> bool {
    if !owner.pay(1) {
        return false;
    }
    if wide_count(owner.artifact.input.runtime_bytecode.len()) > owner.limits().max_bytecode_bytes {
        owner.stop(
            Completion::Limited,
            DiagnosticCode::Limit,
            "bytecode length exceeds max_bytecode_bytes",
        );
        return false;
    }
    let cap = match constant_capacity(owner.limits().max_constant_set) {
        Ok(capacity) => capacity,
        Err(error) => {
            owner.stop(
                Completion::Failed,
                DiagnosticCode::Limit,
                &error.to_string(),
            );
            return false;
        }
    };
    if owner.limits().max_structuring_depth > wide_count(crate::MAX_STRUCTURING_DEPTH) {
        owner.stop(
            Completion::Failed,
            DiagnosticCode::Limit,
            "max_structuring_depth exceeds the supported recursion ceiling (512)",
        );
        return false;
    }
    // Decoding is linear in the supplied bytes, including unreachable tails.
    if !owner.pay(owner.artifact.input.runtime_bytecode.len()) {
        return false;
    }
    let program = match Program::decode_with_fork(
        &owner.artifact.input.runtime_bytecode,
        owner.artifact.input.fork,
    ) {
        Ok(p) => p,
        Err(e) => {
            owner.stop(Completion::Failed, DiagnosticCode::Decode, &e.to_string());
            return false;
        }
    };
    let count: usize = program.blocks().iter().map(|b| b.instructions.len()).sum();
    let value_count = program.blocks().len().saturating_mul(2)
        + program
            .blocks()
            .iter()
            .flat_map(|b| &b.instructions)
            .map(|i| {
                let outputs = if (0x80..=0x9f).contains(&i.opcode) {
                    0
                } else {
                    i.stack_io().1
                };
                outputs
                    + usize::from(effects(i.opcode).memory_write)
                    + usize::from(!effects(i.opcode).is_pure())
            })
            .sum::<usize>();
    if wide_count(program.blocks().len()) > owner.limits().max_blocks
        || wide_count(count) > owner.limits().max_operations
        || wide_count(value_count) > owner.limits().max_values
    {
        owner.stop(
            Completion::Limited,
            DiagnosticCode::Limit,
            "decoded block, operation or value limit exceeded",
        );
        return false;
    }
    if !owner.pay(count.saturating_mul(8).saturating_add(value_count)) {
        return false;
    }
    let Some(source) = source_ir(owner, &program) else {
        return false;
    };
    if !owner.commit(
        StageKind::Decoded,
        source.clone(),
        ("decode", "fork-aware original bytecode decoding"),
        BTreeMap::new(),
        Vec::new(),
        Vec::new(),
    ) {
        return false;
    }
    owner.notify_phase(Phase::Recovery);
    // Use the shared default cooperation/retention policy with this run's
    // finite-set capacity. A precision cap never turns an unknown into bottom.
    let spec = DomainSpec::new(
        cap,
        NonZeroUsize::new(4).expect("nonzero reduction rounds"),
        NonZeroUsize::new(256).expect("nonzero scalar fact bound"),
    );
    let algebra = ValueAlgebra::new(ProductAlgebra::from_spec(spec));
    let blocks = source.blocks.len();
    let Some(demand) = ContextDemand::compute(&program, owner) else {
        return false;
    };
    let Some((discriminants, discriminant_templates)) =
        context::immutable_discriminants(&program, owner)
    else {
        return false;
    };
    let discriminant_base = discriminants
        .iter()
        .flatten()
        .map(|value| value.id)
        .max()
        .map_or(0, |id| id + 1);
    let Some(fills) = fill::Fill::plans(&program, owner) else {
        return false;
    };
    let mut recovery = Recovery {
        discriminants,
        discriminant_templates,
        context_producers: vec![None; blocks],
        discriminant_base,
        dynamic_discriminants: vec![Vec::new(); blocks],
        demand,
        owner,
        calldata: {
            use evm_domain::{
                identity::Symbol,
                symbolic::{ByteStateId, ByteView, ExprId, SourceId},
            };
            let len = ExprId::input(0, Symbol::CalldataLength);
            ByteView::new(
                ByteStateId::input(SourceId::input(0, Symbol::CalldataLength), len.clone()),
                ExprId::constant(U256::ZERO),
                len,
            )
        },
        program: &program,
        templates: source.clone(),
        ir: source,
        states: vec![None; blocks],
        fills,
        fill_entries: (0..blocks).map(|_| fill::Entry::Unseen).collect(),
        pending_parameters: vec![None; blocks],
        origins: (0..blocks).collect(),
        contexts: BTreeMap::new(),
        jump_targets: TargetPools::default(),
        feedback: FeedbackGraph::default(),
        queue: Worklist::default(),
        edges: BTreeMap::new(),
        algebra,
        parents: BTreeMap::new(),
        image_proofs: BTreeMap::new(),
        copies: Vec::new(),
        value_index: value_index::RecoveryValues::default(),
        operation_count: count,
        updates: vec![0; blocks],
        wire_algebra: FiniteSetAlgebra::from_spec(spec),
    };
    recovery.reindex();
    if blocks > 0 {
        recovery.states[0] = Some(std::rc::Rc::new(State::new()));
        recovery
            .contexts
            .insert(ContextKey::new(0, &[], Vec::new()), 0);
        if !recovery.enqueue(0) {
            return false;
        }
    }
    while !recovery.queue.is_empty() {
        if recovery.owner.artifact.statistics.evaluations >= recovery.owner.limits().max_iterations
        {
            recovery.owner.stop(
                Completion::Limited,
                DiagnosticCode::Limit,
                "block transfer iteration limit exhausted",
            );
            break;
        }
        // The shared kernel owns the FIFO selection/removal quote. Each wake
        // separately reserves enqueue_work, including geometric queue growth.
        let index = match recovery.queue.pop_eligible(recovery.owner, |_| true) {
            Ok(Some(index)) => index,
            Ok(None) => break,
            Err(error) => {
                if !recovery.owner.stopped {
                    let (completion, code) = if recovery.owner.cancel.is_cancelled() {
                        (Completion::Cancelled, DiagnosticCode::Cancelled)
                    } else {
                        (Completion::Limited, DiagnosticCode::Limit)
                    };
                    recovery.owner.stop(
                        completion,
                        code,
                        &format!("recovery queue selection refused: {error:?}"),
                    );
                }
                break;
            }
        };
        if recovery.retired_producer_context(index) {
            continue;
        }
        let Some(evaluations) = recovery
            .owner
            .artifact
            .statistics
            .evaluations
            .checked_add(1)
        else {
            recovery.owner.stop(
                Completion::Limited,
                DiagnosticCode::Limit,
                "block transfer evaluation counter exhausted",
            );
            break;
        };
        recovery.owner.artifact.statistics.evaluations = evaluations;
        if !recovery.transfer(index) {
            break;
        }
    }
    if recovery.owner.stopped {
        return false;
    }
    if !recovery
        .owner
        .pay(crate::transform::ir_size(&recovery.ir).saturating_mul(4))
    {
        return false;
    }
    // Discovery retains context edges and conservative entry joins throughout the
    // fixed point. A later transfer may prove an arm infeasible. Publish only
    // the graph reachable through the final terminators, including their SSA data.
    crate::transform::prune(&mut recovery.ir);
    for block in &recovery.ir.blocks {
        if block.terminator.has_invalid_jump() {
            recovery.owner.diagnostic(
                DiagnosticCode::InvalidJump,
                Severity::Info,
                Some(block.id),
                block.source,
                recovery
                    .image_proofs
                    .get(&block.id)
                    .cloned()
                    .unwrap_or_else(|| {
                        "non-JUMPDEST targets are represented as explicit exceptional exits"
                            .to_owned()
                    }),
            );
        }
        if block.terminator.is_partial() {
            recovery.owner.partial();
            recovery.owner.diagnostic(
                DiagnosticCode::UnknownJump,
                Severity::Warning,
                Some(block.id),
                block.source,
                if matches!(block.terminator, Terminator::Pending) {
                    "block remains an explicit recovery frontier"
                } else {
                    "indirect jump retains an unresolved target exit"
                }
                .to_owned(),
            );
        }
    }
    recovery.ir.fact_scope =
        if recovery.ir.blocks.iter().any(|b| b.terminator.is_partial()) || recovery.owner.stopped {
            FactScope::RecoveredPaths
        } else {
            FactScope::CompleteLocalCfg
        };
    let adopted = recovery.owner.commit(
        StageKind::Baseline,
        recovery.ir,
        (
            "local_recovery",
            "bounded stack/value/memory fixed point with explicit phi assignments",
        ),
        recovery.parents,
        recovery.copies,
        Vec::new(),
    );
    adopted && !recovery.owner.stopped
}

fn source_ir(owner: &mut Builder<impl FnMut(Progress)>, program: &Program) -> Option<Ir> {
    let runtime_bytecode = if program
        .blocks()
        .iter()
        .flat_map(|b| &b.instructions)
        .any(|instruction| instruction.opcode == 0x39)
    {
        if !owner.pay(owner.artifact.input.runtime_bytecode.len()) {
            return None;
        }
        Some(owner.artifact.input.runtime_bytecode.clone())
    } else {
        None
    };
    let mut ir = Ir {
        execution_domain: owner.artifact.config.execution_domain,
        execution_fork: (!owner.artifact.config.execution_domain.is_generic())
            .then_some(owner.artifact.input.fork),
        bytecode_len: program.byte_len(),
        runtime_bytecode,
        ..Ir::default()
    };
    for basic in program.blocks() {
        let id = owner.id();
        let memory_parameter = owner.id();
        let effect_parameter = owner.id();
        ir.values.push(Value {
            id: effect_parameter,
            kind: ValueKind::EffectParameter { block: id },
            fact: ValueFact::Unknown,
        });
        ir.values.push(Value {
            id: memory_parameter,
            kind: ValueKind::MemoryParameter { block: id },
            fact: ValueFact::Unknown,
        });
        let mut operations = Vec::new();
        for instruction in &basic.instructions {
            let op_id = owner.id();
            let fx = effects(instruction.opcode);
            let mut outputs = Vec::new();
            if !(0x80..=0x9f).contains(&instruction.opcode) && instruction.is_valid() {
                for index in 0..instruction.stack_io().1 {
                    let value = owner.id();
                    outputs.push(value);
                    ir.values.push(Value {
                        id: value,
                        kind: instruction.immediate.map(ValueKind::Constant).unwrap_or(
                            ValueKind::Operation {
                                operation: op_id,
                                index,
                            },
                        ),
                        fact: ValueFact::Bottom,
                    });
                }
            }
            let effect_output = (!fx.is_pure()).then(|| owner.id());
            if let Some(id) = effect_output {
                ir.values.push(Value {
                    id,
                    kind: ValueKind::Effect {
                        operation: Some(op_id),
                    },
                    fact: ValueFact::Unknown,
                });
            }
            let memory_output = fx.memory_write.then(|| owner.id());
            if let Some(value) = memory_output {
                ir.values.push(Value {
                    id: value,
                    kind: ValueKind::Memory {
                        operation: Some(op_id),
                    },
                    fact: ValueFact::Unknown,
                });
            }
            operations.push(Operation {
                id: op_id,
                source: Some(SourceSpan {
                    pc: instruction.pc,
                    end_pc: instruction
                        .pc
                        .saturating_add(instruction.size)
                        .min(program.byte_len()),
                }),
                opcode: instruction.opcode,
                name: instruction.name().to_owned(),
                inputs: Vec::new(),
                outputs,
                effects: fx,
                memory_input: None,
                memory_output,
                replacement: None,
                effect_input: None,
                effect_output,
            });
        }
        ir.blocks.push(Block {
            id,
            source: Some(SourceSpan {
                pc: basic.start_pc,
                end_pc: basic
                    .instructions
                    .last()
                    .map(|i| i.pc.saturating_add(i.size).min(program.byte_len()))
                    .unwrap_or(basic.start_pc),
            }),
            parameters: Vec::new(),
            memory_parameter,
            effect_parameter,
            operations,
            terminator: Terminator::Pending,
        });
    }
    ir.entry = ir.blocks.first().map(|b| b.id);
    Some(ir)
}

struct Recovery<'a, P: FnMut(Progress)> {
    owner: &'a mut Builder<P>,
    program: &'a Program,
    calldata: evm_domain::symbolic::ByteView,
    templates: Ir,
    ir: Ir,
    states: Vec<Option<std::rc::Rc<State>>>,
    fills: Vec<Option<fill::Fill>>,
    fill_entries: Vec<fill::Entry>,
    // A queued transfer publishes only entry parameters whose numeric facts
    // may have changed since its last evaluation. Store a compact span, not
    // one history copy per incoming edge.
    pending_parameters: Vec<Option<std::ops::Range<usize>>>,
    origins: Vec<usize>,
    contexts: BTreeMap<ContextKey, usize>,
    demand: Vec<ContextDemand>,
    discriminants: Vec<Option<context::Discriminant>>,
    discriminant_templates: Vec<Option<context::Producer>>,
    context_producers: Vec<Option<(usize, bool)>>,
    discriminant_base: usize,
    dynamic_discriminants: Vec<Vec<evm_domain::symbolic::ExprId>>,
    jump_targets: TargetPools,
    feedback: FeedbackGraph,
    queue: Worklist<usize>,
    edges: BTreeMap<(usize, usize, EdgeKind), usize>,
    algebra: ValueAlgebra<ProductAlgebra>,
    // Coarse publication joins are separate from the executable product state.
    wire_algebra: FiniteSetAlgebra,
    updates: Vec<usize>,
    value_index: value_index::RecoveryValues,
    parents: BTreeMap<EntityId, Vec<EntityId>>,
    image_proofs: BTreeMap<EntityId, String>,
    copies: Vec<(EntityId, EntityId)>,
    // Includes source templates and real recovery context copies.
    operation_count: usize,
}
impl<P: FnMut(Progress)> Recovery<'_, P> {
    fn enqueue(&mut self, index: usize) -> bool {
        if !self.owner.pay(self.queue.enqueue_work()) {
            return false;
        }
        self.queue.enqueue(index);
        true
    }
    fn reindex(&mut self) {
        for v in &self.ir.values {
            self.value_index.register(v.id);
        }
    }
    fn add_value(&mut self, value: Value) -> bool {
        if wide_count(self.ir.values.len()) >= self.owner.limits().max_values {
            self.owner.stop(
                Completion::Limited,
                DiagnosticCode::Limit,
                "value identity limit exceeded",
            );
            return false;
        }
        self.value_index.register(value.id);
        self.ir.values.push(value);
        true
    }
    fn numeric(fact: &ValueFact) -> FiniteConstantSet {
        match fact {
            ValueFact::Constants(c) => {
                FiniteConstantSet::try_from_values(c.iter().copied().collect())
                    .expect("nonempty finite fact")
            }
            _ => FiniteConstantSet::top(),
        }
    }
    fn fact(value: FiniteConstantSet) -> ValueFact {
        value
            .as_values()
            .map(|v| ValueFact::Constants(v.iter().copied().collect()))
            .unwrap_or(ValueFact::Unknown)
    }
    fn join(&self, a: &ValueFact, b: &ValueFact) -> ValueFact {
        if *a == ValueFact::Bottom {
            return b.clone();
        }
        if *b == ValueFact::Bottom {
            return a.clone();
        }
        Self::fact(
            self.wire_algebra
                .join_numeric(&Self::numeric(a), &Self::numeric(b)),
        )
    }
    // Publication never returns an executable value: this summary can include
    // other paths and earlier iterations of the same static SSA operation.
    fn publish(&mut self, id: EntityId, fact: ValueFact) -> Option<()> {
        let index = self.value_index.position(id);
        let count = match &fact {
            ValueFact::Constants(words) => words.len(),
            _ => 0,
        };
        if !self
            .owner
            .pay(1usize.saturating_add(count).saturating_add(1))
        {
            return None;
        }
        if self.ir.values[index].fact == fact {
            return Some(());
        }
        if let ValueFact::Constants(values) = &fact {
            self.remember_target_words(id, values)?;
        }
        let candidates =
            [&self.ir.values[index].fact, &fact]
                .into_iter()
                .fold(0usize, |count, fact| {
                    count.saturating_add(match fact {
                        ValueFact::Constants(values) => values.len(),
                        _ => 0,
                    })
                });
        // The coarse wire carrier uses owned trees/vectors, including operand
        // import and result export, independently of private product joins.
        if !self.owner.pay(
            candidates
                .saturating_mul(cost::tree_work(candidates).saturating_add(1))
                .saturating_mul(16)
                .saturating_add(32),
        ) {
            return None;
        }
        let fact = self.join(&self.ir.values[index].fact, &fact);
        self.ir.values[index].fact = fact;
        Some(())
    }
    fn remember_target_words(&mut self, id: EntityId, values: &[U256]) -> Option<()> {
        if !self.owner.pay(values.len().saturating_mul(
            cost::key_lookup_work(values.len(), 4).saturating_add(cost::key_lookup_work(
                self.program.jumpdest_blocks().len(),
                1,
            )),
        )) {
            return None;
        }
        let mut targets = TargetCandidates::default();
        for word in values {
            if let Some(pc) = u64::try_from(*word)
                .ok()
                .and_then(|pc| usize::try_from(pc).ok())
                .filter(|pc| self.program.jumpdest_blocks().contains_key(pc))
            {
                targets.legal.insert(pc);
            } else if targets.invalid.len() < self.algebra.spec().capacity() {
                targets.invalid.insert(*word);
            }
        }
        self.remember_targets(id, targets)?;
        Some(())
    }
    fn remember_targets(&mut self, id: EntityId, targets: TargetCandidates) -> Option<bool> {
        if targets.is_empty() {
            return Some(false);
        }
        self.extend_targets(id, std::rc::Rc::new(targets))
    }
    fn extend_targets(
        &mut self,
        id: EntityId,
        source: std::rc::Rc<TargetCandidates>,
    ) -> Option<bool> {
        let old = self.value_index.witnesses(id);
        if old.is_some_and(|old| std::rc::Rc::ptr_eq(old, &source)) {
            return self.owner.pay(1).then_some(false);
        }
        let additions = source.len();
        if let Some(old) = old {
            let pairs = additions.saturating_mul(
                cost::key_lookup_work(old.len().saturating_add(additions), 4).saturating_mul(2),
            );
            let cloning = if std::rc::Rc::strong_count(old) > 1 {
                old.len().saturating_mul(8)
            } else {
                0
            };
            if !self
                .owner
                .pay(pairs.saturating_add(cloning).saturating_add(1))
            {
                return None;
            }
        } else if !self.owner.pay(1) {
            return None;
        }
        Some(
            self.value_index
                .inherit(id, source, self.algebra.spec().capacity()),
        )
    }
    fn inherit_targets(&mut self, id: EntityId, source: EntityId) -> Option<bool> {
        if !self.owner.pay(1) {
            return None;
        }
        if id == source {
            return Some(false);
        }
        let Some(witnesses) = self.value_index.witnesses(source).cloned() else {
            return Some(false);
        };
        self.extend_targets(id, witnesses)
    }
    fn context_key(&mut self, original: usize, state: &State) -> Option<ContextKey> {
        let returns = self.demand[original].memory_returns(state, self.program, self.owner)?;
        let height = state
            .stack
            .len()
            .saturating_add(returns.len().saturating_mul(3));
        // Include key construction, comparison and a possible owned insertion.
        if !self.owner.pay(cost::key_lookup_work(
            self.contexts.len(),
            height.saturating_mul(2).saturating_add(2),
        )) {
            return None;
        }
        let producer = self.producer_class(original, state)?;
        Some(
            ContextKey::new(original, &state.stack, returns)
                .with_dispatch(state.dispatch)
                .with_producer(producer)
                .with_phase(producer.or(self.retained_producer_phase(state))),
        )
    }
    fn copy_context(&mut self, original: usize) -> Option<usize> {
        if wide_count(self.ir.blocks.len()) >= self.owner.limits().max_blocks {
            self.owner.stop(
                Completion::Limited,
                DiagnosticCode::Limit,
                "recovery context block limit exceeded",
            );
            return None;
        }
        let operations = self.templates.blocks[original].operations.len();
        if wide_count(self.operation_count)
            .checked_add(wide_count(operations))
            .is_none_or(|total| total > self.owner.limits().max_operations)
        {
            self.owner.stop(
                Completion::Limited,
                DiagnosticCode::Limit,
                "recovery context operation limit exceeded; prior validated stage retained",
            );
            return None;
        }
        if !self.owner.pay(
            self.templates
                .values
                .len()
                .saturating_add(operations.saturating_mul(8)),
        ) {
            return None;
        }
        self.operation_count += operations;
        let mut block = self.templates.blocks[original].clone();
        let mut map = BTreeMap::new();
        let ids: Vec<_> = std::iter::once(block.id)
            .chain(std::iter::once(block.memory_parameter))
            .chain(std::iter::once(block.effect_parameter))
            .chain(block.operations.iter().flat_map(|o| {
                std::iter::once(o.id)
                    .chain(o.outputs.iter().copied())
                    .chain(o.memory_output)
                    .chain(o.effect_output)
            }))
            .collect();
        for id in ids {
            map.insert(id, self.owner.id());
        }
        for (old, new) in &map {
            self.parents.insert(*new, vec![*old]);
            self.copies.push((*old, *new));
        }
        let values: Vec<_> = self
            .templates
            .values
            .iter()
            .filter(|v| map.contains_key(&v.id))
            .cloned()
            .collect();
        for mut v in values {
            v.id = map[&v.id];
            match &mut v.kind {
                ValueKind::Operation { operation, .. } => *operation = map[operation],
                ValueKind::Memory {
                    operation: Some(op),
                }
                | ValueKind::Effect {
                    operation: Some(op),
                } => *op = map[op],
                ValueKind::MemoryParameter { block }
                | ValueKind::Parameter { block, .. }
                | ValueKind::EffectParameter { block } => *block = map[block],
                _ => {}
            }
            if !self.add_value(v) {
                return None;
            }
        }
        block.id = map[&block.id];
        block.memory_parameter = map[&block.memory_parameter];
        block.effect_parameter = map[&block.effect_parameter];
        for op in &mut block.operations {
            op.id = map[&op.id];
            for v in &mut op.outputs {
                *v = map[v];
            }
            if let Some(e) = &mut op.effect_output {
                *e = map[e];
            }
            if let Some(m) = &mut op.memory_output {
                *m = map[m];
            }
        }
        let index = self.ir.blocks.len();
        self.ir.blocks.push(block);
        self.states.push(None);
        self.context_producers.push(None);
        self.fill_entries.push(fill::Entry::Unseen);
        self.pending_parameters.push(None);
        self.origins.push(original);
        self.updates.push(0);
        Some(index)
    }
    fn connect(
        &mut self,
        from: usize,
        original: usize,
        kind: EdgeKind,
        state: &State,
        memory: EntityId,
        effect: EntityId,
    ) -> Option<EntityId> {
        if !self.owner.pay(state.work_size().saturating_mul(4)) {
            return None;
        }
        let mut edge_state = state.clone();
        edge_state.forget_runtime();
        if (edge_state.dispatch.is_some() || edge_state.producer_phase.is_some())
            && self.demand[original].is_stop_suffix()
        {
            // This dispatch phase has no future local jump. The decoded proof
            // stops at every JUMP/JUMPI and excludes RETURN/REVERT suffixes, whose
            // separate contexts preserve distinct output proofs. Physical height
            // and every scalar/world guarantee still join in the ordinary state.
            edge_state.dispatch = None;
            edge_state.producer_phase = None;
            if edge_state.stack.iter().any(|cell| cell.control.is_some()) {
                for cell in edge_state.stack.iter_mut() {
                    cell.control = None;
                }
            }
        }
        let key = self.context_key(original, &edge_state)?;
        let producer = key.producer();
        edge_state.producer_phase = key.phase();
        let state = &edge_state;
        let index = if let Some(i) = self.contexts.get(&key) {
            *i
        } else {
            let i = if self.states[original].is_none() {
                original
            } else {
                self.copy_context(original)?
            };
            self.contexts.insert(key, i);
            i
        };
        if self.states[index].is_none() {
            self.context_producers[index] = producer;
        } else {
            debug_assert_eq!(self.context_producers[index], producer);
        }
        // Topology uses the actual continuation/height context, never source
        // PC ordering. Admit cycle-closing edges before choosing acceleration.
        self.feedback.observe(from, index, self.owner)?;
        if (from != index || kind != EdgeKind::True)
            && self.observe_fill_entry(index, original, state)?
            && !self.enqueue(index)
        {
            return None;
        }
        if self.states[index].is_none() {
            let block_id = self.ir.blocks[index].id;
            let mut parameters = Vec::new();
            let mut incoming = state.clone();
            for (slot, cell) in incoming.stack.iter_mut().enumerate() {
                let id = self.owner.id();
                parameters.push(id);
                if !self.add_value(Value {
                    id,
                    kind: ValueKind::Parameter {
                        block: block_id,
                        index: slot,
                    },
                    fact: ValueFact::Bottom,
                }) {
                    return None;
                }
                self.inherit_targets(id, cell.value)?;
                cell.value = id;
            }
            self.pending_parameters[index] = Some(0..parameters.len());
            self.ir.blocks[index].parameters = parameters;
            self.states[index] = Some(std::rc::Rc::new(incoming));
            if !self.enqueue(index) {
                return None;
            }
            return Some(self.connect_edge(from, index, kind, state, memory, effect));
        }
        self.connect_context(from, index, kind, state, memory, effect)
    }
    fn connect_context(
        &mut self,
        from: usize,
        index: usize,
        kind: EdgeKind,
        state: &State,
        memory: EntityId,
        effect: EntityId,
    ) -> Option<EntityId> {
        let feedback = self.feedback.is_point(index, self.owner)?;
        let previous = std::rc::Rc::clone(self.states[index].as_ref().expect("reached context"));
        // A missing memory key may synthesize its backing's known zero.
        // Reserve both sides for every possible union key before merging.
        let zero_factories = previous
            .memory
            .words
            .len()
            .saturating_add(state.memory.words.len())
            .saturating_mul(2)
            .saturating_mul(self.algebra.literal_quote_work(U256::ZERO));
        if !self
            .owner
            .pay(previous.merge_work(state).saturating_add(zero_factories))
        {
            return None;
        }
        let mut incoming = previous.as_ref().clone();
        debug_assert_eq!(incoming.stack.len(), state.stack.len());
        let mut new_targets = false;
        let widen = feedback && self.updates[index] >= self.algebra.spec().widening_after_updates();
        for (old, new) in incoming.stack.iter_mut().zip(&state.stack) {
            // Control tags are immutable context identity, including the active
            // target. Numeric/candidate growth never changes this projection.
            debug_assert_eq!(old.control, new.control);
            new_targets |= self.inherit_targets(old.value, new.value)?;
            old.addresses = self.join_pointers(&old.addresses, &new.addresses, widen)?;
            let cover = if old.cover.is_some() || new.cover.is_some() {
                self.join_cell_covers(old, new)?
            } else {
                None
            };
            if !old.abstract_value.same_snapshot(&new.abstract_value)
                && old.abstract_value != new.abstract_value
            {
                old.abstract_value = self
                    .join_value(&old.abstract_value, &new.abstract_value, widen)?
                    .into();
            }
            old.cover = if old.abstract_value.constants().is_some() {
                None
            } else {
                cover
            };
        }
        if !incoming.memory.shared(&state.memory) {
            incoming.memory.merge(&state.memory, |left, right| {
                self.join_value(left, right, widen)
            })?;
        }
        if !incoming.storage.shared(&state.storage) {
            incoming.storage.merge(&state.storage, |left, right| {
                self.join_value(left, right, widen)
            })?;
        }
        if !incoming.transient.shared(&state.transient) {
            incoming.transient.merge(&state.transient, |left, right| {
                self.join_value(left, right, widen)
            })?;
        }
        if !incoming.relations.shared(&state.relations) {
            incoming.relations = incoming.relations.join(&state.relations).into();
        }
        incoming.empty_return_data &= state.empty_return_data;
        self.join_bounds(
            &previous.bounds,
            &previous.stack,
            state,
            &mut incoming,
            widen,
            feedback,
        )?;
        // A widening followed by reduction can restore the exact old state.
        // Only the final entry or independent jump evidence can wake this block.
        let state_changed = previous.as_ref() != &incoming;
        if state_changed {
            let pending = &mut self.pending_parameters[index];
            for (slot, (before, after)) in previous.stack.iter().zip(&incoming.stack).enumerate() {
                if !before.abstract_value.same_snapshot(&after.abstract_value)
                    && before.abstract_value.numeric() != after.abstract_value.numeric()
                {
                    let span = pending.get_or_insert(slot..slot + 1);
                    span.start = span.start.min(slot);
                    span.end = span.end.max(slot + 1);
                }
            }
        }
        if new_targets || state_changed {
            self.updates[index] = self.updates[index].saturating_add(1);
            self.states[index] = Some(std::rc::Rc::new(incoming));
            if !self.enqueue(index) {
                return None;
            }
        }
        Some(self.connect_edge(from, index, kind, state, memory, effect))
    }
    fn connect_edge(
        &mut self,
        from: usize,
        index: usize,
        kind: EdgeKind,
        state: &State,
        memory: EntityId,
        effect: EntityId,
    ) -> EntityId {
        // Recovery appends edges until publication. The existing context-edge
        // index can address the vector directly on every subsequent visit.
        let position = *self.edges.entry((from, index, kind)).or_insert_with(|| {
            let position = self.ir.edges.len();
            self.ir.edges.push(Edge {
                id: self.owner.id(),
                from: self.ir.blocks[from].id,
                to: self.ir.blocks[index].id,
                kind,
                arguments: Vec::new(),
                memory,
                effect,
            });
            position
        });
        let edge = &mut self.ir.edges[position];
        edge.arguments.clear();
        edge.arguments
            .extend(state.stack.iter().map(|cell| cell.value));
        edge.memory = memory;
        edge.effect = effect;
        edge.id
    }
    fn jump(
        &mut self,
        from: usize,
        target: &Cell,
        kind: EdgeKind,
        state: &State,
        memory: EntityId,
        effect: EntityId,
    ) -> Option<JumpEdges> {
        let site = JumpSite {
            original: self.origins[from],
            height: self.states[from]
                .as_ref()
                .expect("reached source")
                .stack
                .len(),
            kind,
        };
        // JUMPI already popped its target. Refine this operand explicitly with
        // the selected edge's guarantees, rather than only its surviving stack.
        let mut target_value = target.abstract_value.clone();
        if !self.refine_value(&mut target_value, &state.relations) {
            return None;
        }
        let discriminant = self.jump_discriminant(from, &target_value)?;
        let producer_phase = self.jump_producer_phase(from, &target_value)?;
        if let Some(discriminant) = &discriminant
            && let Some((id, selected)) = state.dispatch
            && id == discriminant.id
        {
            if !self.owner.pay(target_value.numeric().work_size()) {
                return None;
            }
            if !target_value.numeric().contains(U256::from(selected)) {
                // This context already selected this immutable function's
                // value. A disjoint numeric cover proves the path empty.
                return Some(JumpEdges::absent());
            }
            if !self
                .owner
                .pay(self.algebra.literal_quote_work(U256::from(selected)))
            {
                return None;
            }
            target_value.replace_numeric_after_singleton(
                evm_domain::NumericValue::constant(U256::from(selected)),
                Some(U256::from(selected)),
            );
        }
        let mut invalid = Vec::new();
        let target_fact = self.value_fact(&target_value)?;
        let finite_targets = target.cover.as_deref().or(match &target_fact {
            ValueFact::Constants(values) => Some(values.as_slice()),
            _ => None,
        });
        let (discovered, unresolved, invalid_fallback) = if let Some(targets) = finite_targets {
            if !self.owner.pay(
                targets.len().saturating_mul(
                    cost::key_lookup_work(self.program.jumpdest_blocks().len(), 1)
                        .saturating_add(cost::tree_work(targets.len()))
                        .saturating_add(target_value.numeric().work_size())
                        .saturating_add(2),
                ),
            ) {
                return None;
            }
            let mut discovered = Vec::new();
            for pc in targets {
                if !target_value.numeric().contains(*pc) {
                    continue;
                }
                let legal = u64::try_from(*pc)
                    .ok()
                    .and_then(|pc| usize::try_from(pc).ok())
                    .filter(|pc| self.program.jumpdest_blocks().contains_key(pc));
                if let Some(pc) = legal {
                    discovered.push(pc);
                } else {
                    invalid.push(*pc);
                }
            }
            discovered.sort_unstable();
            discovered.dedup();
            (discovered, false, false)
        } else {
            // Preserve finite contributions that joined top before the first
            // evaluation, including untagged computed control addresses.
            if !self.owner.pay(1) {
                return None;
            }
            let known = self
                .value_index
                .witnesses(target.value)
                .map(std::rc::Rc::as_ref);
            if !self.owner.pay(
                known.map_or(0, TargetCandidates::len).saturating_mul(
                    target_value
                        .numeric()
                        .work_size()
                        .saturating_add(cost::key_lookup_work(
                            self.program.jumpdest_blocks().len(),
                            1,
                        ))
                        .saturating_add(cost::tree_work(known.map_or(0, TargetCandidates::len)))
                        .saturating_add(2),
                ),
            ) {
                return None;
            }
            let mut discovered = Vec::new();
            if let Some(known) = known {
                for pc in &known.legal {
                    if target_value.numeric().contains(U256::from(*pc)) {
                        discovered.push(*pc);
                    }
                }
                for word in &known.invalid {
                    if target_value.numeric().contains(*word) {
                        invalid.push(*word);
                    }
                }
            }
            let projection =
                if let Some(image) = self.exact_image_targets(from, &target_value, state)? {
                    Some(image)
                } else {
                    targets::bounded_projection(
                        self.program,
                        target_value.numeric(),
                        self.algebra.spec().capacity(),
                        self.owner,
                    )?
                };
            match projection {
                Some(projected) => (projected.legal, false, projected.invalid_fallback),
                None => (discovered, true, false),
            }
        };
        let wake = self.jump_targets.observe(site, &discovered, self.owner)?;
        for context in wake {
            if !self.enqueue(context) {
                return None;
            }
        }
        let targets = if unresolved {
            self.jump_targets.subscribe(site, from, self.owner)?
        } else {
            // A finite literal context follows only its own targets. Sharing
            // discoveries must not reintroduce sibling return correlations.
            discovered
        };
        if !self
            .owner
            .pay(targets.len().saturating_mul(cost::key_lookup_work(
                self.program.jumpdest_blocks().len(),
                1,
            )))
        {
            return None;
        }
        let mut edges = Vec::new();
        for pc in targets {
            if !self.owner.pay(target_value.numeric().work_size()) {
                return None;
            }
            if !target_value.numeric().contains(U256::from(pc)) {
                continue;
            }
            let original = self.program.jumpdest_blocks()[&pc];
            let Some(mut successor) = self.jump_state(
                state,
                target,
                &target_value,
                pc,
                target_fact.singleton() == Some(U256::from(pc)),
            )?
            else {
                continue;
            };
            if producer_phase.is_some() && successor.producer_phase != producer_phase {
                if !self.owner.pay(state.work_size().saturating_mul(4)) {
                    return None;
                }
                successor.to_mut().producer_phase = producer_phase;
            }
            if let Some(discriminant) = &discriminant
                && successor.dispatch.is_none_or(|(id, _)| {
                    id >= self.discriminant_base && discriminant.id < self.discriminant_base
                })
            {
                let selected = Some((discriminant.id, pc));
                if successor.dispatch != selected {
                    if !self.owner.pay(state.work_size().saturating_mul(4)) {
                        return None;
                    }
                    successor.to_mut().dispatch = selected;
                }
            }
            // Reconnect each discovered PC with this context's own frame. Its
            // stable full tag vector selects the same physical successor on
            // every evaluation, including target/pool widening.
            edges.push(self.connect(from, original, kind, &successor, memory, effect)?);
        }
        Some(JumpEdges {
            edges,
            unresolved,
            invalid_targets: invalid,
            invalid_fallback,
        })
    }
    fn transfer(&mut self, index: usize) -> bool {
        // Instructions and SSA names are fixed for this context. Temporarily
        // own its operation storage so transfers can mutate the solver without
        // deep-cloning every opcode, input vector and mnemonic at every visit.
        let mut operations = std::mem::take(&mut self.ir.blocks[index].operations);
        let complete = self.evaluate(index, &mut operations);
        self.ir.blocks[index].operations = operations;
        complete
    }

    fn evaluate(&mut self, index: usize, operations: &mut Vec<Operation>) -> bool {
        let origin = self.origins[index];
        let program = self.program;
        let instructions = &program.blocks()[origin].instructions;
        let entry = self.states[index].as_ref().expect("queued reachable state");
        if !self.owner.pay(entry.work_size().saturating_mul(4)) {
            return false;
        }
        let mut state = entry.as_ref().clone();
        let pending = self.pending_parameters[index].take().unwrap_or(0..0);
        for cell in &state.stack[pending] {
            let Some(fact) = self.value_fact(&cell.abstract_value) else {
                return false;
            };
            if self.publish(cell.value, fact).is_none() {
                return false;
            }
        }
        let mut memory = self.ir.blocks[index].memory_parameter;
        let mut effect = self.ir.blocks[index].effect_parameter;
        if !self.owner.pay(instructions.len()) {
            return false;
        }
        let mut choices = code_choices::CodeChoices::new(
            instructions
                .iter()
                .any(|instruction| instruction.opcode == 0x39),
            self.algebra.spec(),
        );
        let mut terminator = None;
        for (position, instruction) in instructions.iter().enumerate() {
            if !self.owner.pay(
                state
                    .instruction_work(instruction, &operations[position].effects)
                    .saturating_add(8),
            ) {
                return false;
            }
            let op = &mut operations[position];
            if !instruction.is_valid() {
                terminator = Some(Terminator::Trap {
                    reason: instruction
                        .invalid_reason()
                        .expect("invalid reason")
                        .to_string(),
                });
                operations.truncate(position + 1);
                break;
            }
            if !op.effects.is_pure() {
                op.effect_input = Some(effect);
                effect = op.effect_output.expect("effectful operation token");
            }
            let code = instruction.opcode;
            let required = if (0x80..=0x8f).contains(&code) {
                usize::from(code - 0x7f)
            } else if (0x90..=0x9f).contains(&code) {
                usize::from(code - 0x8f) + 1
            } else {
                instruction.stack_io().0
            };
            if state.stack.len() < required {
                self.owner.diagnostic(
                    DiagnosticCode::StackUnderflow,
                    Severity::Info,
                    Some(op.id),
                    op.source,
                    format!(
                        "{} needs {required} stack items, has {}",
                        op.name,
                        state.stack.len()
                    ),
                );
                terminator = Some(Terminator::Trap {
                    reason: "EVM stack underflow".to_owned(),
                });
                operations.truncate(position + 1);
                break;
            }
            let next_height = if (0x80..=0x8f).contains(&code) {
                state.stack.len() + 1
            } else if (0x90..=0x9f).contains(&code) {
                state.stack.len()
            } else {
                state.stack.len() - required + instruction.stack_io().1
            };
            if next_height > 1024 {
                self.owner.diagnostic(
                    DiagnosticCode::StackOverflow,
                    Severity::Info,
                    Some(op.id),
                    op.source,
                    "EVM stack exceeds 1024 items".to_owned(),
                );
                terminator = Some(Terminator::Trap {
                    reason: "EVM stack overflow".to_owned(),
                });
                operations.truncate(position + 1);
                break;
            }
            op.inputs.clear();
            if (0x80..=0x9f).contains(&code) && self.bounds_stack(&mut state, code).is_none() {
                return false;
            }
            if (0x80..=0x8f).contains(&code) {
                let cell = state.stack[state.stack.len() - required].clone();
                op.inputs.push(cell.value);
                state.stack.push(cell);
            } else if (0x90..=0x9f).contains(&code) {
                let top = state.stack.len() - 1;
                let other = state.stack.len() - required;
                op.inputs
                    .extend([state.stack[top].value, state.stack[other].value]);
                state.stack.swap(top, other);
            } else {
                let args: Vec<_> = (0..required)
                    .map(|_| {
                        state
                            .stack
                            .pop()
                            .expect("checked stack")
                            .operand(self.owner.artifact.statistics.evaluations)
                    })
                    .collect();
                op.inputs.extend(args.iter().map(|c| c.value));
                if op.effects.memory_read || op.effects.memory_write {
                    op.memory_input = Some(memory);
                }
                if let Some(output) = op.outputs.first().copied() {
                    let Some(observation) = self.operation_value(
                        code,
                        instruction.immediate,
                        instruction.pc,
                        &args,
                        &state,
                    ) else {
                        return false;
                    };
                    let mut abstract_value = observation.value;
                    if !self.refine_value(&mut abstract_value, &state.relations) {
                        return false;
                    }
                    let Some(cover) =
                        self.operation_cover(code, &args, &abstract_value, observation.cover)
                    else {
                        return false;
                    };
                    if self
                        .record_code_choice(
                            &mut choices,
                            output,
                            code,
                            &args,
                            observation.code_cover,
                            &abstract_value,
                        )
                        .is_none()
                    {
                        return false;
                    }
                    // Fresh identities are materialized on operand use. Stack
                    // slots carried through this block can share their input payload.
                    let Some(fact) = self.value_fact(&abstract_value) else {
                        return false;
                    };
                    let control = if self.demand[origin].keeps_literal(position) {
                        self.demand[origin].computed_control(position).or_else(|| {
                            (0x5f..=0x7f)
                                .contains(&code)
                                .then(|| instruction.immediate.unwrap_or(U256::ZERO))
                                .and_then(|word| usize::try_from(word).ok())
                                .filter(|pc| self.program.jumpdest_blocks().contains_key(pc))
                        })
                    } else {
                        None
                    };
                    if let Some(cover) = &cover
                        && self.remember_target_words(output, cover).is_none()
                    {
                        return false;
                    }
                    if self.publish(output, fact).is_none() {
                        return false;
                    }
                    let Some(addresses) = self.pointer_result(code, &args, &abstract_value, &state)
                    else {
                        return false;
                    };
                    state.stack.push(Cell {
                        addresses,
                        value: output,
                        abstract_value: abstract_value.into(),
                        control,
                        cover,
                    });
                }
                if self
                    .bounds_step(&mut state, code, &args, op.outputs.len())
                    .is_none()
                {
                    return false;
                }
                if self.expand_memory(&mut state.memory, code, &args).is_none() {
                    return false;
                }
                if op.effects.memory_write {
                    let query_operands: &[usize] = match code {
                        0x52 | 0x53 => &[0],
                        0xf1 | 0xf2 => &[5, 6],
                        0xf4 | 0xfa => &[4, 5],
                        0x37 | 0x39 | 0x3e | 0x5e => &[0, 2],
                        0x3c => &[1, 3],
                        _ => &[],
                    };
                    let query_work = query_operands.iter().fold(0usize, |work, index| {
                        work.saturating_add(args[*index].abstract_value.singleton_work())
                    });
                    if !self.owner.pay(query_work) {
                        return false;
                    }
                    let written = match code {
                        0x52 => self.store_word(&mut state.memory, &args[0], &args[1]),
                        0x53 => self.write_memory(
                            &mut state.memory,
                            &args[0],
                            Some(1),
                            Some(&args[1].abstract_value),
                        ),
                        0xf1 | 0xf2 | 0xf4 | 0xfa => {
                            let base = if matches!(code, 0xf1 | 0xf2) { 3 } else { 2 };
                            let width = args[base + 3]
                                .abstract_value
                                .singleton()
                                .and_then(|v| u64::try_from(v).ok());
                            self.write_memory(&mut state.memory, &args[base + 2], width, None)
                        }
                        0x39 => {
                            let width = args[2]
                                .abstract_value
                                .singleton()
                                .and_then(|v| u64::try_from(v).ok());
                            let Some(views) = self.code_choice_views(&choices, &args[1]) else {
                                return false;
                            };
                            self.copy_code_memory(
                                &mut state.memory,
                                &args[0],
                                &args[1].abstract_value,
                                args[1].cover.as_ref(),
                                views,
                                width,
                            )
                        }
                        0x5e => {
                            let width = args[2]
                                .abstract_value
                                .singleton()
                                .and_then(|value| u64::try_from(value).ok());
                            self.copy_memory(
                                &mut state.memory,
                                &args[0],
                                &args[1].abstract_value,
                                width,
                            )
                        }
                        0x37 | 0x3e | 0x3c => {
                            let (offset, width) = if code == 0x3c { (1, 3) } else { (0, 2) };
                            let width = args[width]
                                .abstract_value
                                .singleton()
                                .and_then(|v| u64::try_from(v).ok());
                            self.write_memory(&mut state.memory, &args[offset], width, None)
                        }
                        _ => {
                            state.memory.clear();
                            Some(())
                        }
                    };
                    if written.is_none() {
                        return false;
                    }
                    memory = op.memory_output.expect("writers own a memory token");
                }
                if op.effects.return_data_write {
                    state.empty_return_data = false;
                }
                if matches!(code, 0x55 | 0x5d)
                    && !self.owner.pay(args[0].abstract_value.singleton_work())
                {
                    return false;
                }
                match code {
                    0x55 => state.storage.write(
                        Address::of(&args[0].abstract_value),
                        args[1].abstract_value.owned(),
                    ),
                    0x5d => state.transient.write(
                        Address::of(&args[0].abstract_value),
                        args[1].abstract_value.owned(),
                    ),
                    _ => {
                        if op.effects.storage_write {
                            state.storage.slots.clear();
                        }
                        if op.effects.transient_write {
                            state.transient.slots.clear();
                        }
                    }
                }
                match code {
                    0x56 => {
                        let Some(JumpEdges {
                            edges,
                            unresolved,
                            invalid_targets,
                            invalid_fallback,
                        }) = self.jump(index, &args[0], EdgeKind::Jump, &state, memory, effect)
                        else {
                            return false;
                        };
                        terminator = Some(Terminator::Jump {
                            target: args[0].value,
                            edges,
                            unresolved,
                            invalid_targets,
                            invalid_fallback,
                        });
                    }
                    0x57 => {
                        let Some(then_state) = self.assume_state(&state, &args[1], true) else {
                            return false;
                        };
                        let Some(else_state) = self.assume_state(&state, &args[1], false) else {
                            return false;
                        };
                        let then_possible = then_state.is_some();
                        let else_possible = else_state.is_some();
                        let JumpEdges {
                            edges: then_edges,
                            unresolved,
                            invalid_targets,
                            invalid_fallback,
                        } = if let Some(then_state) = then_state {
                            let Some(result) = self.jump(
                                index,
                                &args[0],
                                EdgeKind::True,
                                &then_state,
                                memory,
                                effect,
                            ) else {
                                return false;
                            };
                            result
                        } else {
                            JumpEdges::absent()
                        };
                        let else_edge = if let Some(mut else_state) = else_state
                            && origin + 1 < self.program.blocks().len()
                        {
                            if let fill::Entry::Proven(memory) = &self.fill_entries[index] {
                                if !self.owner.pay(memory.work_size().saturating_mul(4)) {
                                    return false;
                                }
                                else_state.memory = memory.clone().into();
                            }
                            self.connect(
                                index,
                                origin + 1,
                                EdgeKind::False,
                                &else_state,
                                memory,
                                effect,
                            )
                        } else {
                            None
                        };
                        if self.owner.stopped {
                            return false;
                        }
                        // A private path proof need not make the aggregate
                        // wire condition constant. Represent its actual CFG
                        // consequence directly so later graph consumers see a
                        // closed successor, while the original operations keep
                        // every condition evaluation and ordered effect.
                        // Missing EOF fallthrough alone is never such a proof.
                        terminator = Some(if !then_possible {
                            else_edge.map_or(
                                Terminator::Exit {
                                    kind: ExitKind::EndOfCode,
                                    values: Vec::new(),
                                },
                                |edge| Terminator::Fallthrough { edge },
                            )
                        } else if !else_possible {
                            Terminator::Jump {
                                target: args[0].value,
                                edges: then_edges,
                                unresolved,
                                invalid_targets,
                                invalid_fallback,
                            }
                        } else {
                            Terminator::Branch {
                                condition: args[1].value,
                                target: args[0].value,
                                then_edges,
                                else_edge,
                                unresolved,
                                invalid_targets,
                                invalid_fallback,
                            }
                        });
                    }
                    0x00 | 0xf3 | 0xfd | 0xff => {
                        terminator = Some(Terminator::Exit {
                            kind: match code {
                                0x00 => ExitKind::Stop,
                                0xf3 => ExitKind::Return,
                                0xfd => ExitKind::Revert,
                                _ => ExitKind::SelfDestruct,
                            },
                            values: op.inputs.clone(),
                        })
                    }
                    _ => {}
                }
            }
            if terminator.is_some() {
                break;
            }
        }
        if terminator.is_none() {
            if origin + 1 < self.program.blocks().len() {
                let Some(edge) = self.connect(
                    index,
                    origin + 1,
                    EdgeKind::Fallthrough,
                    &state,
                    memory,
                    effect,
                ) else {
                    return false;
                };
                terminator = Some(Terminator::Fallthrough { edge });
            } else {
                terminator = Some(Terminator::Exit {
                    kind: ExitKind::EndOfCode,
                    values: Vec::new(),
                });
            }
        }
        self.ir.blocks[index].terminator = terminator.expect("all transfers are explicit");
        true
    }
}
