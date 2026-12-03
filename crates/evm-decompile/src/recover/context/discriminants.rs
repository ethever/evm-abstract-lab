//! Optional trace keys for jump operands computed wholly inside a block from
//! immutable frame inputs. Entry-stack values, mutable observations and dynamic
//! calldata offsets never establish a key. Keys use code sites, not growing
//! runtime expressions, so this partition has a finite code-derived universe.
use crate::{Progress, artifact::Builder};
use evm_bytecode::Program;
use evm_domain::symbolic::{ExprId, ExprKind};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(in crate::recover) struct Discriminant {
    pub(in crate::recover) id: usize,
}

type Plans = (
    Vec<Option<Discriminant>>,
    Vec<Option<super::producer::Producer>>,
);

fn immutable_word(expression: &ExprId) -> bool {
    let mut stack = vec![expression];
    let mut input = false;
    while let Some(expression) = stack.pop() {
        match expression.kind() {
            ExprKind::Constant(_) => {}
            ExprKind::Input(_) => input = true,
            ExprKind::Operation { args, .. } => stack.extend(args),
            ExprKind::Ite {
                condition,
                then_value,
                else_value,
            } => stack.extend([condition, then_value, else_value]),
            _ => return false,
        }
    }
    input
}

const MAX_PRODUCERS: usize = 32;

impl<P: FnMut(Progress)> crate::recover::Recovery<'_, P> {
    fn producer_id(&self, origin: usize, index: usize) -> usize {
        self.discriminant_base + origin * (MAX_PRODUCERS + 1) + index
    }

    /// A split requeues all incoming sources. They can select only the current
    /// classes, so old remainder work cannot contribute to the final graph.
    pub(in crate::recover) fn retired_producer_context(&self, index: usize) -> bool {
        if index == 0 {
            return false;
        }
        let origin = self.origins[index];
        if self.discriminants[origin].is_some()
            || self.dynamic_discriminants[origin].is_empty()
            || self.discriminant_templates[origin].is_none()
        {
            return false;
        }
        match self.context_producers[index] {
            Some((_, true)) => false,
            Some((id, false)) => {
                id != self.producer_id(origin, self.dynamic_discriminants[origin].len())
            }
            None => false,
        }
    }

    /// Additional same-input phases prevent joins from losing packet shifts.
    /// The first producer alone anchors PC choices. The bounded remainder
    /// retains every other phase; this is a precision budget, not a path bound.
    fn register_producer(
        &mut self,
        origin: usize,
        expression: &ExprId,
        derived: bool,
    ) -> Option<Option<usize>> {
        for (index, registered) in self.dynamic_discriminants[origin].iter().enumerate() {
            if !self.owner.pay(registered.comparison_work(expression)) {
                return None;
            }
            if registered == expression {
                return Some(Some(index));
            }
        }
        if !derived && !self.dynamic_discriminants[origin].is_empty() {
            return Some(None);
        }
        if self.dynamic_discriminants[origin].len() >= MAX_PRODUCERS
            || expression.nodes() > 128
            || expression.depth() > 64
        {
            return Some(None);
        }
        if !self.owner.pay(expression.work_size().saturating_mul(32)) {
            return None;
        }
        if !immutable_word(expression) {
            return Some(None);
        }
        if let Some(first) = self.dynamic_discriminants[origin].first() {
            if !self.owner.pay(first.work_size().saturating_mul(16)) {
                return None;
            }
            if first.inputs() != expression.inputs() {
                return Some(None);
            }
        }
        let index = self.dynamic_discriminants[origin].len();
        self.dynamic_discriminants[origin].push(expression.clone());
        // Retire earlier remainder classes before a newly proved phase enters
        // them. Replaying predecessors changes edges, never drops behaviors.
        if !self.owner.pay(self.edges.len().saturating_mul(8)) {
            return None;
        }
        let predecessors: Vec<_> = self
            .edges
            .keys()
            .filter(|(_, to, _)| self.origins[*to] == origin)
            .map(|(from, _, _)| *from)
            .collect();
        for predecessor in predecessors {
            if !self.enqueue(predecessor) {
                return None;
            }
        }
        Some(Some(index))
    }

    pub(in crate::recover) fn jump_discriminant(
        &mut self,
        from: usize,
        value: &crate::recover::state::AbstractValue,
    ) -> Option<Option<Discriminant>> {
        let origin = self.origins[from];
        let existing = self.states[from]
            .as_ref()
            .and_then(|state| state.dispatch)
            .map(|(id, _)| id);
        if let Some(discriminant) = self.discriminants[origin] {
            return Some(
                existing
                    .is_none_or(|id| id == discriminant.id || id >= self.discriminant_base)
                    .then_some(discriminant),
            );
        }
        let anchor = self.producer_id(origin, 0);
        if existing.is_some_and(|id| id != anchor) {
            return Some(None);
        }
        if let Some((id, true)) = self.context_producers[from] {
            return Some((id == anchor).then_some(Discriminant { id: anchor }));
        }
        let Some(expression) = value.expression() else {
            return Some(None);
        };
        Some(
            self.register_producer(origin, expression, existing.is_some())?
                .filter(|index| *index == 0)
                .map(|_| Discriminant { id: anchor }),
        )
    }

    pub(in crate::recover) fn jump_producer_phase(
        &mut self,
        from: usize,
        value: &crate::recover::state::AbstractValue,
    ) -> Option<Option<(usize, bool)>> {
        let origin = self.origins[from];
        if self.discriminants[origin].is_some() {
            return Some(None);
        }
        let existing = self.states[from]
            .as_ref()
            .and_then(|state| state.dispatch)
            .map(|(id, _)| id);
        if existing.is_some_and(|id| id != self.producer_id(origin, 0)) {
            return Some(None);
        }
        if let Some(known @ (_, true)) = self.context_producers[from] {
            return Some(Some(known));
        }
        if self.dynamic_discriminants[origin].is_empty() {
            return Some(None);
        }
        if let Some(expression) = value.expression() {
            for (index, registered) in self.dynamic_discriminants[origin].iter().enumerate() {
                if !self.owner.pay(registered.comparison_work(expression)) {
                    return None;
                }
                if registered == expression {
                    return Some(Some((self.producer_id(origin, index), true)));
                }
            }
        }
        Some(Some((
            self.producer_id(origin, self.dynamic_discriminants[origin].len()),
            false,
        )))
    }

    pub(in crate::recover) fn producer_class(
        &mut self,
        origin: usize,
        state: &crate::recover::state::State,
    ) -> Option<Option<(usize, bool)>> {
        if self.discriminants[origin].is_some() || self.dynamic_discriminants[origin].is_empty() {
            return Some(None);
        }
        if state
            .dispatch
            .is_none_or(|(id, _)| id != self.producer_id(origin, 0))
        {
            return Some(None);
        }
        let Some(template) = &self.discriminant_templates[origin] else {
            return Some(None);
        };
        let expression = template.resolve(state, self.owner)?;
        if let Some(expression) = expression
            && let Some(index) = self.register_producer(origin, &expression, true)?
        {
            return Some(Some((self.producer_id(origin, index), true)));
        }
        Some(Some((
            self.producer_id(origin, self.dynamic_discriminants[origin].len()),
            false,
        )))
    }

    pub(in crate::recover) fn retained_producer_phase(
        &self,
        state: &crate::recover::state::State,
    ) -> Option<(usize, bool)> {
        let (anchor, _) = state.dispatch?;
        if anchor < self.discriminant_base {
            return None;
        }
        state
            .producer_phase
            .filter(|(id, _)| anchor <= *id && *id <= anchor + MAX_PRODUCERS)
    }
}

pub(in crate::recover) fn compute(
    program: &Program,
    owner: &mut Builder<impl FnMut(Progress)>,
) -> Option<Plans> {
    let producers = super::producer::compute(program, owner)?;
    let mut result = Vec::new();
    let mut identities = BTreeMap::new();
    for producer in &producers {
        let selected = producer.as_ref().map(|producer| &producer.expression);
        result.push(
            if let Some(expression) = selected.filter(|expression| immutable_word(expression)) {
                if !owner.pay(
                    expression
                        .work_size()
                        .saturating_mul(
                            analysis_kernel::cost::tree_work(identities.len()).saturating_add(2),
                        )
                        .saturating_mul(8),
                ) {
                    return None;
                }
                let next = identities.len();
                let id = *identities.entry(expression.clone()).or_insert(next);
                Some(Discriminant { id })
            } else {
                None
            },
        );
    }
    Some((result, producers))
}
