//! Render actual dispatcher decisions and scoped edge transfers. Labels are
//! qualified by their AST owner, not frontend-created semantic entities.
use super::{
    Line, Scope, StageIndex, body, emit, exit_owner, projected_condition, projected_target,
    projected_terminator, transfer, value,
};
use evm_abstract_protocol::decompile_model::{
    DispatchCase, DispatchTransition, EntityId, Ir, Terminator, U256,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
pub(super) struct Context<'a> {
    pub ir: &'a Ir,
    pub index: &'a StageIndex,
    pub scope: Scope<'a>,
}

pub(super) fn show(
    node: EntityId,
    entry: EntityId,
    cases: &[DispatchCase],
    context: Context<'_>,
    indent: usize,
    output: &mut Vec<Line>,
) {
    let dispatch = Dispatch {
        node,
        members: cases.iter().map(|case| case.block).collect(),
        context,
    };
    emit(
        output,
        node,
        indent,
        format!("dispatch_state_{} = b{};", node.0, entry.0),
    );
    emit(
        output,
        node,
        indent,
        format!("'dispatch{}: while (true) {{", node.0),
    );
    emit(
        output,
        node,
        indent + 1,
        format!("switch (dispatch_state_{}) {{", node.0),
    );
    for case in cases {
        emit(
            output,
            case.block,
            indent + 2,
            format!("case b{}: {{", case.block.0),
        );
        body(
            node,
            case.block,
            context.ir,
            context.index,
            context.scope,
            indent + 3,
            output,
        );
        let transitions = case
            .transitions
            .iter()
            .map(|transition| (transition.edge, transition))
            .collect();
        if let Some(block) = context.index.block(context.ir, case.block) {
            dispatch.control(
                case.block,
                &block.terminator,
                &transitions,
                indent + 3,
                output,
            );
        }
        emit(output, case.block, indent + 2, "}");
    }
    emit(output, node, indent + 1, "}");
    emit(output, node, indent, "}");
}

struct Dispatch<'a> {
    node: EntityId,
    members: BTreeSet<EntityId>,
    context: Context<'a>,
}

impl Dispatch<'_> {
    fn edge(
        &self,
        edge: EntityId,
        transitions: &BTreeMap<EntityId, &DispatchTransition>,
        indent: usize,
        output: &mut Vec<Line>,
    ) {
        let Some(transition) = transitions.get(&edge) else {
            emit(
                output,
                self.node,
                indent,
                format!("unavailable_transition(e{});", edge.0),
            );
            return;
        };
        if self.context.scope.show_structure_annotations() {
            emit(output, transition.id, indent, format!("// on e{}", edge.0));
        }
        transfer(
            transition.id,
            edge,
            self.context.ir,
            self.context.index,
            self.context.scope,
            indent,
            output,
        );
        let target = transition.target;
        let action = if self.members.contains(&target) {
            format!("continue 'dispatch{};", self.node.0)
        } else if Some(target) == self.context.scope.following {
            format!("break 'dispatch{}; // resume b{}", self.node.0, target.0)
        } else if let Some(outer) = self.context.scope.outer_loop {
            format!(
                "{} 'loop{}; // resume b{}",
                if Some(target) == outer.entry {
                    "continue"
                } else {
                    "break"
                },
                outer.node.0,
                target.0
            )
        } else {
            format!(
                "break 'dispatch{}; // region exit to b{}",
                self.node.0, target.0
            )
        };
        emit(
            output,
            transition.id,
            indent,
            format!("dispatch_state_{} = b{}; {action}", self.node.0, target.0),
        );
    }

    fn jump(
        &self,
        target: String,
        jump: (&[EntityId], bool, &[U256]),
        transitions: &BTreeMap<EntityId, &DispatchTransition>,
        indent: usize,
        output: &mut Vec<Line>,
    ) {
        let (edges, unresolved, invalid_targets) = jump;
        emit(output, self.node, indent, format!("match {target} {{"));
        for edge in edges {
            let pc = self
                .context
                .index
                .edge(self.context.ir, *edge)
                .and_then(|edge| self.context.index.block(self.context.ir, edge.to))
                .and_then(|block| block.source);
            let label = pc.map_or_else(
                || format!("target_of(e{})", edge.0),
                |span| format!("0x{:x}", span.pc),
            );
            let owner = transitions
                .get(edge)
                .map_or(self.node, |transition| transition.id);
            emit(output, owner, indent + 1, format!("{label}: {{"));
            self.edge(*edge, transitions, indent + 2, output);
            emit(output, owner, indent + 1, "}");
        }
        if unresolved {
            for target in invalid_targets {
                emit(
                    output,
                    self.node,
                    indent + 1,
                    format!("{target:#x}: exception(\"invalid jump destination\");"),
                );
            }
        }
        emit(
            output,
            self.node,
            indent + 1,
            if unresolved {
                "otherwise: partial_exit(\"unresolved jump target\");"
            } else {
                "otherwise: exception(\"invalid jump destination\");"
            },
        );
        emit(output, self.node, indent, "}");
    }

    fn control(
        &self,
        block: EntityId,
        term: &Terminator,
        transitions: &BTreeMap<EntityId, &DispatchTransition>,
        indent: usize,
        output: &mut Vec<Line>,
    ) {
        match term {
            Terminator::Fallthrough { edge } => self.edge(*edge, transitions, indent, output),
            Terminator::Jump {
                target,
                edges,
                unresolved,
                invalid_targets,
                invalid_fallback,
            } => {
                if self.context.scope.lifted.is_some()
                    && edges.len() == 1
                    && !unresolved
                    && !invalid_fallback
                    && invalid_targets.is_empty()
                {
                    self.edge(edges[0], transitions, indent, output);
                } else {
                    let target = if self.context.scope.lifted.is_some() {
                        projected_target(
                            block,
                            self.context.ir,
                            self.context.index,
                            self.context.scope,
                        )
                    } else {
                        value(*target)
                    };
                    self.jump(
                        target,
                        (edges, *unresolved, invalid_targets),
                        transitions,
                        indent,
                        output,
                    );
                }
            }
            Terminator::Branch {
                condition,
                target,
                then_edges,
                else_edge,
                unresolved,
                invalid_targets,
                invalid_fallback,
            } => {
                let (owner, condition) = if self.context.scope.lifted.is_some() {
                    let semantic = self.context.index.source_block(self.context.ir, block);
                    let condition = semantic
                        .and_then(|block| block.condition)
                        .and_then(|id| {
                            self.context.scope.lifted.map(|_| {
                                projected_condition(
                                    id,
                                    false,
                                    self.context.index,
                                    self.context.scope,
                                )
                                .unwrap_or_else(|error| {
                                    format!("unavailable_predicate(b{}: {error})", block.0)
                                })
                            })
                        })
                        .unwrap_or_else(|| format!("unavailable_predicate(b{})", block.0));
                    (semantic.map_or(block, |block| block.id), condition)
                } else {
                    (block, format!("{} != 0", value(*condition)))
                };
                emit(output, owner, indent, format!("if ({condition}) {{"));
                if self.context.scope.lifted.is_some()
                    && then_edges.len() == 1
                    && !unresolved
                    && !invalid_fallback
                    && invalid_targets.is_empty()
                {
                    self.edge(then_edges[0], transitions, indent + 1, output);
                } else {
                    let target = if self.context.scope.lifted.is_some() {
                        projected_target(
                            block,
                            self.context.ir,
                            self.context.index,
                            self.context.scope,
                        )
                    } else {
                        value(*target)
                    };
                    self.jump(
                        target,
                        (then_edges, *unresolved, invalid_targets),
                        transitions,
                        indent + 1,
                        output,
                    );
                }
                emit(output, owner, indent, "} else {");
                if let Some(edge) = else_edge {
                    self.edge(*edge, transitions, indent + 1, output);
                } else {
                    emit(
                        output,
                        owner,
                        indent + 1,
                        "evm.stop(); // JUMPI false continuation: end of code",
                    );
                }
                emit(output, owner, indent, "}");
            }
            _ => {
                let owner = exit_owner(
                    block,
                    block,
                    self.context.ir,
                    self.context.index,
                    self.context.scope.lifted,
                );
                emit(
                    output,
                    owner,
                    indent,
                    projected_terminator(
                        block,
                        term,
                        self.context.ir,
                        self.context.index,
                        self.context.scope,
                    ),
                );
            }
        }
    }
}
