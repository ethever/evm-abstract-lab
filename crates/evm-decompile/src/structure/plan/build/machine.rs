//! Heap-owned continuations keep CFG traversal independent of the host stack.
//!
//! Each region still owns its proposal checkpoint. A failed child unwinds the
//! explicit continuations to that checkpoint before compact fallback is tried.
use super::{
    Admission, Assessment, BTreeSet, Builder, Checkpoint, Completion, DiagnosticCode, EntityId,
    IndirectArm, Loop, MAX_PLAN_SLOTS, PlanId, Planner, Progress, ReadabilityReason, RegionKey,
    Strategy, StructurePreference, StructuredKind, Terminator, count,
};
use std::rc::Rc;

#[derive(Clone)]
struct Scope<'a> {
    stop: Option<EntityId>,
    lp: Option<&'a Loop>,
    depth: usize,
    path: Rc<BTreeSet<EntityId>>,
}
impl Scope<'_> {
    fn key(&self, start: EntityId) -> RegionKey {
        RegionKey {
            entry: start,
            continuation: self.stop,
            loop_header: self.lp.map(|info| info.header),
        }
    }
    fn descend(&self) -> Self {
        Self {
            depth: self.depth.saturating_add(1),
            ..self.clone()
        }
    }
}

struct Branch<'a> {
    start: EntityId,
    condition: EntityId,
    else_edge: Option<EntityId>,
    join: Option<EntityId>,
    flatten: bool,
    scope: Scope<'a>,
}
struct Indirect<'a> {
    block: EntityId,
    edges: std::vec::IntoIter<EntityId>,
    arms: Vec<IndirectArm<PlanId>>,
    unresolved: bool,
    scope: Scope<'a>,
}
struct LoopBody<'a> {
    info: &'a Loop,
    outer: Scope<'a>,
    header: PlanId,
    condition: Option<EntityId>,
    condition_nonzero: bool,
    exit_edge: Option<EntityId>,
}
enum Work<'a> {
    Build(EntityId, Scope<'a>),
    Natural(EntityId, Scope<'a>),
    Core(EntityId, Scope<'a>),
    Region(RegionKey, StructurePreference, Checkpoint),
    Prefix(PlanId),
    Follow(EntityId, Scope<'a>),
    Edge(EntityId, Scope<'a>),
    Arm(Indirect<'a>, usize),
    Then(Branch<'a>),
    Else(Branch<'a>, PlanId),
    Loop(LoopBody<'a>),
}
enum Outcome {
    Value(PlanId),
    Pending,
}
struct WorkStack<'a> {
    pending: Vec<Work<'a>>,
    limit: usize,
}
impl<'a> WorkStack<'a> {
    fn push<const N: usize>(
        &mut self,
        work: [Work<'a>; N],
        owner: &mut Builder<impl FnMut(Progress)>,
    ) -> Option<Outcome> {
        if !owner.pay(N) {
            return None;
        }
        if N > self.limit.saturating_sub(self.pending.len()) {
            owner.stop(
                Completion::Limited,
                DiagnosticCode::Limit,
                "structure planning work stack admission refused; prior validated CFG retained",
            );
            return None;
        }
        if self.pending.try_reserve(N).is_err() {
            owner.stop(
                Completion::Limited,
                DiagnosticCode::Limit,
                "structure planning work stack allocation refused; prior validated CFG retained",
            );
            return None;
        }
        self.pending.extend(work);
        Some(Outcome::Pending)
    }
}

impl<'a, P: FnMut(Progress)> Planner<'a, P> {
    pub(super) fn build(
        &mut self,
        start: EntityId,
        stop: Option<EntityId>,
        lp: Option<&'a Loop>,
        depth: usize,
        path: &BTreeSet<EntityId>,
    ) -> Option<PlanId> {
        self.build_with_work_limit(start, stop, lp, depth, path, MAX_PLAN_SLOTS)
    }

    pub(super) fn build_with_work_limit(
        &mut self,
        start: EntityId,
        stop: Option<EntityId>,
        lp: Option<&'a Loop>,
        depth: usize,
        path: &BTreeSet<EntityId>,
        limit: usize,
    ) -> Option<PlanId> {
        let mut stack = WorkStack {
            pending: Vec::new(),
            limit,
        };
        stack.push(
            [Work::Build(
                start,
                Scope {
                    stop,
                    lp,
                    depth,
                    path: Rc::new(path.clone()),
                },
            )],
            self.owner,
        )?;
        let mut returned = None;
        while let Some(work) = stack.pending.pop() {
            returned = match self.step(work, returned, &mut stack) {
                Some(Outcome::Value(value)) => Some(value),
                Some(Outcome::Pending) | None => None,
            };
        }
        returned
    }

    fn step(
        &mut self,
        work: Work<'a>,
        returned: Option<PlanId>,
        stack: &mut WorkStack<'a>,
    ) -> Option<Outcome> {
        match work {
            Work::Build(start, scope) => {
                if !self.owner.pay(8) {
                    return None;
                }
                let key = scope.key(start);
                // Cache entries never survive rollback of their owning arena.
                if let Some(id) = self.cache.get(&key) {
                    return Some(Outcome::Value(*id));
                }
                let preference = self.preferences.get(&key).copied().unwrap_or_default();
                let checkpoint = self.checkpoint();
                if preference == StructurePreference::Dispatcher
                    && self.owner.artifact.config.strategy == Strategy::Dispatcher
                    && Some(start) != scope.stop
                {
                    let proposed = self
                        .dispatch(
                            start,
                            scope.stop,
                            scope.lp,
                            ReadabilityReason::UserPreference,
                        )
                        .map(|body| {
                            let mut metrics = self.metrics[body.0];
                            metrics.entry_values =
                                count(self.block(start).map_or(0, |block| block.parameters.len()));
                            Admission::Keep(
                                body,
                                Assessment {
                                    natural: None,
                                    dispatcher: Some(metrics),
                                    reason: ReadabilityReason::UserPreference,
                                },
                            )
                        });
                    self.finish_region(key, preference, checkpoint, proposed)
                        .map(Outcome::Value)
                } else {
                    stack.push(
                        [
                            Work::Region(key, preference, checkpoint),
                            Work::Natural(start, scope),
                        ],
                        self.owner,
                    )
                }
            }
            Work::Region(key, preference, checkpoint) => {
                let lp = key.loop_header.and_then(|header| self.loops.get(&header));
                let proposed = returned
                    .and_then(|body| self.admit(key.entry, key.continuation, lp, body, preference));
                self.finish_region(key, preference, checkpoint, proposed)
                    .map(Outcome::Value)
            }
            Work::Natural(start, scope) => self.natural(start, scope, stack),
            Work::Core(start, scope) => self.core(start, scope, stack),
            Work::Prefix(prefix) => self.sequence(vec![prefix, returned?]).map(Outcome::Value),
            Work::Follow(start, scope) => {
                let prefix = returned?;
                stack.push(
                    [Work::Prefix(prefix), Work::Build(start, scope)],
                    self.owner,
                )
            }
            Work::Edge(id, scope) => {
                let edge = self.edge(id)?.clone();
                let transfer = self.node(StructuredKind::Transfer { edge: id }, vec![id])?;
                let local = if let Some(info) = scope.lp {
                    if edge.to == info.header {
                        Some(StructuredKind::Continue)
                    } else if !info.nodes.contains(&edge.to) {
                        Some(StructuredKind::Break)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(kind) = local {
                    let follow = self.node(kind, vec![edge.from, edge.to])?;
                    self.sequence(vec![transfer, follow]).map(Outcome::Value)
                } else {
                    stack.push(
                        [Work::Prefix(transfer), Work::Build(edge.to, scope)],
                        self.owner,
                    )
                }
            }
            Work::Arm(mut indirect, target_pc) => {
                indirect.arms.push(IndirectArm {
                    target_pc,
                    body: returned?,
                });
                self.indirect(indirect, stack)
            }
            Work::Then(branch) => {
                let then_branch = returned?;
                if let Some(edge) = branch.else_edge
                    && !branch.flatten
                {
                    let mut scope = branch.scope.clone();
                    scope.stop = branch.join.or(scope.stop);
                    return stack.push(
                        [Work::Else(branch, then_branch), Work::Edge(edge, scope)],
                        self.owner,
                    );
                }
                let else_branch = if let Some(edge) = branch.else_edge {
                    self.node(StructuredKind::Transfer { edge }, vec![edge])?
                } else {
                    self.node(
                        StructuredKind::Exit {
                            block: branch.start,
                        },
                        vec![branch.start],
                    )?
                };
                self.branch(branch, then_branch, else_branch, stack)
            }
            Work::Else(branch, then_branch) => self.branch(branch, then_branch, returned?, stack),
            Work::Loop(loop_body) => {
                let body = returned?;
                let node = self.node(
                    StructuredKind::While {
                        header: Box::new(loop_body.header),
                        condition: loop_body.condition,
                        condition_nonzero: loop_body.condition_nonzero,
                        body: Box::new(body),
                        exit_edge: loop_body.exit_edge,
                    },
                    vec![loop_body.info.header],
                )?;
                if let Some(exit) = loop_body
                    .info
                    .exit
                    .filter(|e| Some(*e) != loop_body.outer.stop)
                {
                    if loop_body
                        .outer
                        .lp
                        .is_some_and(|lp| !lp.nodes.contains(&exit))
                    {
                        let follow = self.node(StructuredKind::Break, vec![exit])?;
                        self.sequence(vec![node, follow]).map(Outcome::Value)
                    } else {
                        stack.push(
                            [
                                Work::Prefix(node),
                                Work::Build(exit, loop_body.outer.descend()),
                            ],
                            self.owner,
                        )
                    }
                } else {
                    Some(Outcome::Value(node))
                }
            }
        }
    }

    fn natural(
        &mut self,
        start: EntityId,
        scope: Scope<'a>,
        stack: &mut WorkStack<'a>,
    ) -> Option<Outcome> {
        if Some(start) == scope.stop {
            return self.sequence(Vec::new()).map(Outcome::Value);
        }
        if self.expanded_sources.contains(&start)
            && self.owner.artifact.config.strategy == Strategy::Dispatcher
            && self.preferences.get(&scope.key(start)) != Some(&StructurePreference::Natural)
        {
            return self
                .dispatch(start, scope.stop, scope.lp, ReadabilityReason::Expansion)
                .map(Outcome::Value);
        }
        if self.compact_pressure || self.natural_attempts >= self.natural_limit {
            if self.owner.artifact.config.strategy == Strategy::Dispatcher {
                self.compact_pressure = true;
                return self
                    .dispatch(
                        start,
                        scope.stop,
                        scope.lp,
                        ReadabilityReason::PlanningFallback,
                    )
                    .map(Outcome::Value);
            }
            self.owner.stop(Completion::Limited, DiagnosticCode::Limit,
                "cumulative natural region attempt admission requires a dispatcher; selected strategy retains prior CFG");
            return None;
        }
        self.natural_attempts += 1;
        if count(scope.depth) > self.owner.limits().max_structuring_depth {
            if self.owner.artifact.config.strategy == Strategy::Dispatcher {
                return self
                    .dispatch(
                        start,
                        scope.stop,
                        scope.lp,
                        ReadabilityReason::DepthFallback,
                    )
                    .map(Outcome::Value);
            }
            self.owner.stop(Completion::Limited, DiagnosticCode::Limit,
                "structuring depth admission requires a dispatcher; selected strategy retains prior CFG");
            return None;
        }
        if scope.path.contains(&start) {
            return self
                .dispatch(
                    start,
                    scope.stop,
                    scope.lp,
                    ReadabilityReason::ControlReentry,
                )
                .map(Outcome::Value);
        }
        if let Some(info) = self
            .loops
            .get(&start)
            .filter(|info| scope.lp.is_none_or(|outer| info.header != outer.header))
        {
            return self.loop_region(info, scope, stack);
        }
        self.core(start, scope, stack)
    }

    fn core(
        &mut self,
        start: EntityId,
        scope: Scope<'a>,
        stack: &mut WorkStack<'a>,
    ) -> Option<Outcome> {
        if !self.owner.pay(
            self.ir
                .blocks
                .len()
                .saturating_mul(self.ir.edges.len().saturating_add(1)),
        ) {
            return None;
        }
        let block = self.block(start)?.clone();
        // Check before emitting the first body: residual dispatch must not
        // execute that body's effects a second time through its entry case.
        if self.residual_cycle(start, scope.lp).ok()? {
            if scope.lp.is_none()
                && scope.stop.is_none()
                && let Some(follow) =
                    self.facts
                        .residual_continuation(self.ir, start, &mut |work| self.owner.pay(work))?
            {
                let suffix = scope.descend();
                let mut compact = suffix.clone();
                compact.stop = Some(follow);
                return stack.push(
                    [Work::Follow(follow, suffix), Work::Build(start, compact)],
                    self.owner,
                );
            }
            return self
                .dispatch(
                    start,
                    scope.stop,
                    scope.lp,
                    ReadabilityReason::ResidualCycle,
                )
                .map(Outcome::Value);
        }
        let body = self.node(StructuredKind::Block { block: start }, vec![start])?;
        stack.push([Work::Prefix(body)], self.owner)?;
        let mut child = scope.descend();
        let mut visited = (*scope.path).clone();
        visited.insert(start);
        child.path = Rc::new(visited);
        match block.terminator {
            Terminator::Fallthrough { edge } => stack.push([Work::Edge(edge, child)], self.owner),
            Terminator::Jump {
                edges,
                unresolved,
                invalid_targets,
                invalid_fallback,
                ..
            } => {
                if edges.len() == 1
                    && !unresolved
                    && !invalid_fallback
                    && invalid_targets.is_empty()
                {
                    stack.push([Work::Edge(edges[0], child)], self.owner)
                } else {
                    self.indirect(
                        Indirect {
                            block: start,
                            edges: edges.into_iter(),
                            arms: Vec::new(),
                            unresolved,
                            scope: child,
                        },
                        stack,
                    )
                }
            }
            Terminator::Branch {
                condition,
                then_edges,
                else_edge,
                unresolved,
                invalid_targets,
                invalid_fallback,
                ..
            } => {
                let simple = then_edges.len() == 1
                    && !unresolved
                    && !invalid_fallback
                    && invalid_targets.is_empty();
                let join = if simple && let Some(other) = else_edge {
                    self.common_join(
                        self.edge(then_edges[0])?.to,
                        self.edge(other)?.to,
                        scope.stop,
                        scope.lp,
                    )
                    .ok()?
                } else {
                    None
                };
                let branch = Branch {
                    start,
                    condition,
                    else_edge,
                    join,
                    flatten: join.is_none() && scope.stop.is_none() && scope.lp.is_none(),
                    scope: child.clone(),
                };
                child.stop = join.or(scope.stop);
                stack.push([Work::Then(branch)], self.owner)?;
                if simple {
                    stack.push([Work::Edge(then_edges[0], child)], self.owner)
                } else {
                    self.indirect(
                        Indirect {
                            block: start,
                            edges: then_edges.into_iter(),
                            arms: Vec::new(),
                            unresolved,
                            scope: child,
                        },
                        stack,
                    )
                }
            }
            Terminator::Pending => self
                .node(StructuredKind::PartialExit { block: start }, vec![start])
                .map(Outcome::Value),
            _ => self
                .node(StructuredKind::Exit { block: start }, vec![start])
                .map(Outcome::Value),
        }
    }

    fn indirect(
        &mut self,
        mut indirect: Indirect<'a>,
        stack: &mut WorkStack<'a>,
    ) -> Option<Outcome> {
        if let Some(edge) = indirect.edges.next() {
            let target_pc = self.block(self.edge(edge)?.to)?.source?.pc;
            let scope = indirect.scope.clone();
            stack.push(
                [Work::Arm(indirect, target_pc), Work::Edge(edge, scope)],
                self.owner,
            )
        } else {
            let kind = if indirect.arms.is_empty() {
                if indirect.unresolved {
                    StructuredKind::PartialExit {
                        block: indirect.block,
                    }
                } else {
                    StructuredKind::Exit {
                        block: indirect.block,
                    }
                }
            } else {
                StructuredKind::Indirect {
                    block: indirect.block,
                    arms: indirect.arms,
                    unresolved: indirect.unresolved,
                }
            };
            self.node(kind, vec![indirect.block]).map(Outcome::Value)
        }
    }

    fn branch(
        &mut self,
        branch: Branch<'a>,
        then_branch: PlanId,
        else_branch: PlanId,
        stack: &mut WorkStack<'a>,
    ) -> Option<Outcome> {
        let node = self.node(
            StructuredKind::If {
                condition: branch.condition,
                then_branch: Box::new(then_branch),
                else_branch: Box::new(else_branch),
            },
            vec![branch.start, branch.condition],
        )?;
        let follow = if branch.flatten {
            match branch.else_edge {
                Some(edge) => Some(self.edge(edge)?.to),
                None => None,
            }
        } else {
            branch.join.filter(|join| Some(*join) != branch.scope.stop)
        };
        if let Some(follow) = follow {
            stack.push(
                [Work::Prefix(node), Work::Build(follow, branch.scope)],
                self.owner,
            )
        } else {
            Some(Outcome::Value(node))
        }
    }

    fn loop_region(
        &mut self,
        info: &'a Loop,
        outer: Scope<'a>,
        stack: &mut WorkStack<'a>,
    ) -> Option<Outcome> {
        let block = self.block(info.header)?.clone();
        let mut simple = None;
        if let Terminator::Branch {
            condition,
            then_edges,
            else_edge: Some(other),
            unresolved: false,
            invalid_targets,
            invalid_fallback: false,
            ..
        } = &block.terminator
            && then_edges.len() == 1
            && invalid_targets.is_empty()
        {
            let first = self.edge(then_edges[0])?;
            let second = self.edge(*other)?;
            if info.nodes.contains(&first.to) != info.nodes.contains(&second.to) {
                let nonzero = info.nodes.contains(&first.to);
                simple = Some((
                    *condition,
                    nonzero,
                    if nonzero { first.id } else { second.id },
                    if nonzero { second.id } else { first.id },
                ));
            }
        }
        let mut inner = outer.descend();
        inner.stop = Some(info.header);
        inner.lp = Some(info);
        let (header, condition, condition_nonzero, exit_edge, body) =
            if let Some((condition, nonzero, inside, outside)) = simple {
                let header = self.node(
                    StructuredKind::Block { block: info.header },
                    vec![info.header],
                )?;
                let mut visited = (*inner.path).clone();
                visited.insert(info.header);
                inner.path = Rc::new(visited);
                (
                    header,
                    Some(condition),
                    nonzero,
                    Some(outside),
                    Work::Edge(inside, inner),
                )
            } else {
                let header = self.sequence(Vec::new())?;
                (header, None, true, None, Work::Core(info.header, inner))
            };
        stack.push(
            [
                Work::Loop(LoopBody {
                    info,
                    outer,
                    header,
                    condition,
                    condition_nonzero,
                    exit_edge,
                }),
                body,
            ],
            self.owner,
        )
    }
}
