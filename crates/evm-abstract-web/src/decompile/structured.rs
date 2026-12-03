//! Readable, selectable presentation of the server's actual structured AST.
//! Formatting does not recover control flow or create transformation history.

use super::index::StageIndex;

use evm_abstract_protocol::decompile_model::{
    Block, EntityId, ExitKind, Ir, LiftedBranchLayouts, LiftedIfPlan, LiftedRenderError,
    LiftedRenderIndex, Operation, Stage, StructuredKind, StructuredNode, Terminator, ValueKind,
    render_explicit_invalid,
};
use std::{cell::Cell, collections::BTreeSet};

mod dispatch;

/// Presentation preferences for high code; raw Structured always shows detail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct HighDisplayOptions {
    pub show_state_dependencies: bool,
    pub show_structure_annotations: bool,
}

#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    following: Option<EntityId>,
    outer_loop: Option<LoopScope>,
    lifted: Option<&'a LiftedRenderIndex<'a>>,
    work: Option<&'a super::lifted::work::Work>,
    shared: bool,
    expanded: Option<&'a BTreeSet<EntityId>>,
    prepared: Option<&'a super::lifted::shared::Prepared>,
    boundary: Option<EntityId>,
    branch_layouts: Option<&'a LiftedBranchLayouts>,
    aborted: Option<&'a Cell<bool>>,
    display: HighDisplayOptions,
}
impl Scope<'_> {
    fn show_structure_annotations(self) -> bool {
        self.lifted.is_none() || self.display.show_structure_annotations
    }
}
#[derive(Clone, Copy)]
struct LoopScope {
    node: EntityId,
    entry: Option<EntityId>,
}

pub(super) struct Line {
    pub entity: EntityId,
    pub indent: usize,
    pub text: String,
}

pub(super) fn visit(node: &StructuredNode, visitor: &mut impl FnMut(&StructuredNode)) {
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        visitor(node);
        match &node.kind {
            StructuredKind::Sequence(nodes) => {
                pending.extend(nodes.iter().rev());
            }
            StructuredKind::If {
                then_branch,
                else_branch,
                ..
            } => {
                pending.push(else_branch);
                pending.push(then_branch);
            }
            StructuredKind::While { header, body, .. } => {
                pending.push(body);
                pending.push(header);
            }
            StructuredKind::Indirect { arms, .. } => {
                pending.extend(arms.iter().rev().map(|arm| &arm.body));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
pub(super) fn lines(stage: &Stage) -> Vec<Line> {
    lines_indexed(stage, &StageIndex::new(&stage.ir))
}

pub(super) fn lines_indexed(stage: &Stage, index: &StageIndex) -> Vec<Line> {
    render_lines(stage, index, false, HighDisplayOptions::default(), None)
}

#[cfg(test)]
pub(super) fn lifted_lines_indexed(
    stage: &Stage,
    index: &StageIndex,
    display: HighDisplayOptions,
) -> Vec<Line> {
    render_lines(stage, index, true, display, None)
}

/// Expansion only reveals the already retained, source-certified occurrence.
/// It never substitutes canonical procedure parameters into another caller.
pub(super) fn lifted_lines_expanded(
    stage: &Stage,
    index: &StageIndex,
    display: HighDisplayOptions,
    expanded: &BTreeSet<EntityId>,
) -> Vec<Line> {
    render_lines(stage, index, true, display, Some(expanded))
}

fn render_lines(
    stage: &Stage,
    index: &StageIndex,
    lifted: bool,
    display: HighDisplayOptions,
    expanded: Option<&BTreeSet<EntityId>>,
) -> Vec<Line> {
    let work = index.render_work();
    let expanded_sources: BTreeSet<_> = stage
        .ir
        .lifted
        .as_ref()
        .into_iter()
        .flat_map(|program| &program.invocations)
        .filter(|call| expanded.is_some_and(|expanded| expanded.contains(&call.id)))
        .map(|call| call.source)
        .collect();
    let expanded_prepared = (!expanded_sources.is_empty()).then(|| {
        super::lifted::shared::Prepared::with_expanded(&stage.ir, &work, &expanded_sources)
    });
    let prepared = expanded_prepared.as_ref().unwrap_or(&index.shared);
    // Shared proof and formatting are already cached on this immutable stage.
    // This lightweight index cannot authorize procedure omissions on its own.
    let mut renderer = lifted
        .then(|| {
            stage.ir.lifted.as_ref().map(|program| {
                program.render_base_index_with_budget(&stage.ir, |amount| work.reserve(amount))
            })
        })
        .flatten()
        .filter(|renderer| renderer.validate_shared_sources() != Err(LiftedRenderError::Limit));
    // Prepare complete definitions before allowing any call to replace its
    // source occurrence. A formatting failure retains the full source tree.
    let mut definitions = renderer
        .as_ref()
        .filter(|_| prepared.error().is_none())
        .and_then(|_| shared_definitions(prepared, display, &work));
    // A named buffer is usable only when this actual view emits its call's
    // declaration. Cached definitions and expanded callers choose that policy.
    if let Some(index) = renderer.as_mut()
        && index
            .set_call_result_projection(
                |source| definitions.is_some() && prepared.invocation(source, false).is_some(),
                |amount| work.reserve(amount),
            )
            .is_err()
    {
        renderer = None;
        definitions = None;
    }
    // Decide arm order and omitted metadata-only arms before emitting any row.
    // The predicate describes calls actually admitted by this display attempt,
    // including an expanded invocation's original source subtree.
    let branch_layouts = if let Some(renderer) = renderer.as_ref()
        && let Some(program) = &stage.ir.structured
    {
        renderer
            .plan_branch_layouts(
                program.root.id,
                |source| definitions.is_some() && prepared.invocation(source, false).is_some(),
                |amount| work.reserve(amount),
            )
            .ok()
    } else {
        None
    };
    if renderer.is_some() && branch_layouts.is_none() {
        renderer = None;
        definitions = None;
    }
    let shared = definitions.is_some();
    let mut output = Vec::new();
    if let Some(program) = &stage.ir.structured
        && let Some(comment) = super::domain::source_comment(stage.ir.execution_domain)
    {
        emit(&mut output, program.root.id, 0, comment);
    }
    output.extend(definitions.unwrap_or_default());
    let aborted = Cell::new(false);
    if let Some(program) = &stage.ir.structured {
        render(
            &program.root,
            &stage.ir,
            index,
            Scope {
                lifted: renderer.as_ref(),
                work: Some(&work),
                shared,
                expanded,
                prepared: Some(prepared),
                boundary: Some(program.root.id),
                branch_layouts: branch_layouts.as_ref(),
                aborted: Some(&aborted),
                display,
                ..Scope::default()
            },
            0,
            &mut output,
        );
    }
    output
}

fn shared<'a>(index: &'a StageIndex, scope: Scope<'a>) -> &'a super::lifted::shared::Prepared {
    scope.prepared.unwrap_or(&index.shared)
}

fn shared_definitions(
    prepared: &super::lifted::shared::Prepared,
    display: HighDisplayOptions,
    work: &super::lifted::work::Work,
) -> Option<Vec<Line>> {
    let mut output = Vec::new();
    for procedure in prepared.definitions() {
        let header = procedure.header(display.show_state_dependencies);
        if !work.reserve(header.len().saturating_add(1)) {
            return None;
        }
        emit(&mut output, procedure.id, 0, header.to_owned());
        for row in procedure.body(display.show_state_dependencies) {
            if row.is_structure_annotation && !display.show_structure_annotations {
                continue;
            }
            if !work.reserve(row.text.len().saturating_add(1)) {
                return None;
            }
            emit(
                &mut output,
                prepared.control_owner(row.entity).unwrap_or(row.entity),
                row.depth + 1,
                row.text.clone(),
            );
        }
        emit(&mut output, procedure.id, 0, "}");
    }
    Some(output)
}

fn emit(output: &mut Vec<Line>, entity: EntityId, indent: usize, text: impl Into<String>) {
    output.push(Line {
        entity,
        indent,
        text: text.into(),
    });
}

fn render(
    node: &StructuredNode,
    ir: &Ir,
    index: &StageIndex,
    scope: Scope<'_>,
    indent: usize,
    output: &mut Vec<Line>,
) {
    if scope.aborted.is_some_and(Cell::get) {
        return;
    }
    if scope.shared
        && let Some((entity, text)) = index
            .shared
            .invocation(node.id, scope.display.show_state_dependencies)
        && scope.work.is_some_and(|work| work.reserve(text.len()))
    {
        if scope
            .expanded
            .is_some_and(|expanded| expanded.contains(&entity))
        {
            emit(output, entity, indent, format!("// Expanded: {text}"));
        } else {
            emit(output, entity, indent, text.to_owned());
            return;
        }
    }
    match &node.kind {
        StructuredKind::Sequence(nodes) => {
            if scope.show_structure_annotations() {
                emit(
                    output,
                    node.id,
                    indent,
                    format!("// sequence ast{} · {} children", node.id.0, nodes.len()),
                );
            }
            let mut position = 0;
            while let Some(child) = nodes.get(position) {
                if scope.aborted.is_some_and(Cell::get) {
                    break;
                }
                if let Some(end) = scope.lifted.and_then(|renderer| {
                    renderer.selected_sequence_end(node.id, position, scope.boundary?)
                }) {
                    // One selected plan owns suffix absorption or movement.
                    position = end;
                    continue;
                }
                let following = nodes
                    .get(position + 1)
                    .map(|next| index.first_block(ir, next))
                    .unwrap_or(scope.following);
                render(
                    child,
                    ir,
                    index,
                    Scope { following, ..scope },
                    indent,
                    output,
                );
                position += 1;
            }
        }
        StructuredKind::Block { block } => {
            body(node.id, *block, ir, index, scope, indent, output);
        }
        StructuredKind::Transfer { edge } => {
            transfer(node.id, *edge, ir, index, scope, indent, output);
        }
        StructuredKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            let selected = scope
                .lifted
                .zip(scope.boundary)
                .map_or(LiftedIfPlan::Original, |(renderer, boundary)| {
                    renderer.if_plan(node.id, boundary)
                });
            if let Some(renderer) = scope.lifted
                && let LiftedIfPlan::Require(plan) = &selected
                && let Some(success) = renderer.node(plan.success_node())
            {
                let owner = renderer
                    .control(node.id)
                    .map_or(node.id, |control| control.id);
                match shared(index, scope)
                    .require_header(node.id)
                    .filter(|_| scope.shared)
                    .map_or_else(
                        || renderer.render_require(plan, |_| true),
                        |text| Ok(text.to_owned()),
                    ) {
                    Ok(text) => emit(output, owner, indent, text),
                    Err(error) => {
                        if let Some(aborted) = scope.aborted {
                            aborted.set(true);
                        }
                        emit(
                            output,
                            owner,
                            indent,
                            format!("unavailable_require(ast{}: {error});", node.id.0),
                        );
                        return;
                    }
                }
                render(success, ir, index, scope, indent, output);
                return;
            }
            if let Some(renderer) = scope.lifted
                && let Some(boundary) = scope.boundary
                && let LiftedIfPlan::FailureFirst(plan) = &selected
                && let Some(failure) = renderer.node(plan.failure_node())
                && let Some(success) = renderer.node(plan.success_node())
            {
                let owner = renderer
                    .control(node.id)
                    .map_or(node.id, |control| control.id);
                // The suffix skip and this layout are one admitted decision.
                // A formatting refusal must keep every planned source row.
                let condition = match shared(index, scope)
                    .failure_condition(node.id)
                    .filter(|_| scope.shared)
                    .map_or_else(
                        || renderer.render_failure_first_condition(plan, |_| true),
                        |text| Ok(text.to_owned()),
                    ) {
                    Ok(condition) => condition,
                    Err(error) => {
                        if let Some(aborted) = scope.aborted {
                            aborted.set(true);
                        }
                        emit(
                            output,
                            owner,
                            indent,
                            format!("unavailable_predicate(ast{}: {error});", node.id.0),
                        );
                        return;
                    }
                };
                emit(output, owner, indent, format!("if ({condition}) {{"));
                let suffix = renderer.failure_first_suffix(plan).unwrap_or_default();
                render(
                    failure,
                    ir,
                    index,
                    Scope {
                        following: suffix.first().and_then(|next| index.first_block(ir, next)),
                        ..scope
                    },
                    indent + 1,
                    output,
                );
                let suffix_range = renderer.failure_first_suffix_range(plan);
                let mut position = 0;
                while let Some(child) = suffix.get(position) {
                    if position > 0
                        && let Some((sequence, range)) = &suffix_range
                        && let Some(end) = renderer.selected_sequence_end(
                            *sequence,
                            range.start + position,
                            boundary,
                        )
                    {
                        position = end - range.start;
                        continue;
                    }
                    render(
                        child,
                        ir,
                        index,
                        Scope {
                            following: suffix
                                .get(position + 1)
                                .and_then(|next| index.first_block(ir, next)),
                            ..scope
                        },
                        indent + 1,
                        output,
                    );
                    position += 1;
                }
                emit(output, owner, indent, "}");
                // The success arm retains its original simultaneous bindings
                // and continues at the failed If's indentation.
                render(success, ir, index, scope, indent, output);
                return;
            }
            let layout = scope
                .branch_layouts
                .and_then(|layouts| layouts.get(node.id));
            let arm = |id| {
                if id == then_branch.id {
                    Some(&**then_branch)
                } else if id == else_branch.id {
                    Some(&**else_branch)
                } else {
                    None
                }
            };
            let shown_then = layout
                .and_then(|layout| arm(layout.then_node))
                .unwrap_or(then_branch);
            let shown_else = layout.map_or(Some(&**else_branch), |layout| {
                layout.else_node.and_then(arm)
            });
            let (owner, predicate) = predicate(
                node.id,
                *condition,
                layout.is_some_and(|layout| layout.invert),
                ir,
                index,
                scope,
            );
            emit(output, owner, indent, format!("if ({predicate}) {{"));
            render(shown_then, ir, index, scope, indent + 1, output);
            if let Some(shown_else) = shown_else {
                emit(output, owner, indent, "} else {");
                render(shown_else, ir, index, scope, indent + 1, output);
            }
            emit(output, owner, indent, "}");
        }
        StructuredKind::While {
            header,
            condition,
            condition_nonzero,
            body,
            exit_edge,
        } => {
            let owner = if scope.lifted.is_some() {
                index
                    .source_control(ir, node.id)
                    .map_or(node.id, |control| control.id)
            } else {
                node.id
            };
            emit(
                output,
                owner,
                indent,
                format!("'loop{}: while (true) {{", node.id.0),
            );
            render(header, ir, index, scope, indent + 1, output);
            if let Some(condition) = condition {
                let condition = if scope.lifted.is_some() {
                    predicate(node.id, *condition, *condition_nonzero, ir, index, scope).1
                } else {
                    format!(
                        "{} {} 0",
                        value(*condition),
                        if *condition_nonzero { "==" } else { "!=" }
                    )
                };
                emit(output, owner, indent + 1, format!("if ({condition}) {{"));
                if let Some(edge) = exit_edge {
                    transfer(owner, *edge, ir, index, scope, indent + 2, output);
                }
                emit(output, owner, indent + 2, "break;");
                emit(output, owner, indent + 1, "}");
            }
            let outer_loop = Some(LoopScope {
                node: node.id,
                entry: index
                    .first_block(ir, header)
                    .or_else(|| index.first_block(ir, body)),
            });
            render(
                body,
                ir,
                index,
                Scope {
                    following: None,
                    outer_loop,
                    ..scope
                },
                indent + 1,
                output,
            );
            emit(output, owner, indent, "}");
        }
        StructuredKind::Break => emit(output, node.id, indent, "break;"),
        StructuredKind::Continue => emit(output, node.id, indent, "continue;"),
        StructuredKind::Exit { block } | StructuredKind::PartialExit { block } => {
            if let Some(block) = index.block(ir, *block) {
                let text = match &block.terminator {
                    // The surrounding If has already selected the arm. Only
                    // its false arm falls off the terminal JUMPI; the true
                    // arm must retain its target and partial/invalid boundary.
                    Terminator::Branch {
                        else_edge: None, ..
                    } if index.branch_arm(ir, node.id) == Some(false) => {
                        "evm.stop(); // JUMPI false continuation: end of code".into()
                    }
                    Terminator::Branch {
                        target,
                        then_edges,
                        else_edge: None,
                        unresolved,
                        invalid_targets,
                        invalid_fallback,
                        ..
                    } if index.branch_arm(ir, node.id) == Some(true) => jump_boundary(
                        if scope.lifted.is_some() {
                            projected_target(block.id, ir, index, scope)
                        } else {
                            value(*target)
                        },
                        then_edges,
                        *unresolved,
                        *invalid_fallback || !invalid_targets.is_empty(),
                    ),
                    term => projected_terminator(block.id, term, ir, index, scope),
                };
                let owner = exit_owner(block.id, node.id, ir, index, scope.lifted);
                emit(output, owner, indent, text);
            } else {
                emit(
                    output,
                    node.id,
                    indent,
                    format!("unavailable_exit(b{});", block.0),
                );
            }
        }
        StructuredKind::Indirect {
            block,
            arms,
            unresolved,
        } => {
            emit(
                output,
                node.id,
                indent,
                if scope.lifted.is_some() {
                    format!(
                        "indirect_jump {} {{",
                        projected_target(*block, ir, index, scope)
                    )
                } else {
                    format!("indirect_jump b{} {{", block.0)
                },
            );
            for arm in arms {
                emit(
                    output,
                    node.id,
                    indent + 1,
                    format!("target 0x{:x}: {{", arm.target_pc),
                );
                render(&arm.body, ir, index, scope, indent + 2, output);
                emit(output, node.id, indent + 1, "}");
            }
            if *unresolved {
                if let Some(raw) = index.block(ir, *block) {
                    let invalid_targets = match &raw.terminator {
                        Terminator::Jump {
                            invalid_targets, ..
                        }
                        | Terminator::Branch {
                            invalid_targets, ..
                        } => invalid_targets.as_slice(),
                        _ => &[],
                    };
                    for target in invalid_targets {
                        emit(
                            output,
                            node.id,
                            indent + 1,
                            format!("target {target:#x}: exception(\"invalid jump destination\");"),
                        );
                    }
                }
                emit(
                    output,
                    node.id,
                    indent + 1,
                    "unresolved_target: partial_exit;",
                );
            } else {
                emit(
                    output,
                    node.id,
                    indent + 1,
                    "otherwise: exception(\"invalid jump destination\");",
                );
            }
            emit(output, node.id, indent, "}");
        }
        StructuredKind::Dispatcher { entry, cases } => {
            dispatch::show(
                node.id,
                *entry,
                cases,
                dispatch::Context { ir, index, scope },
                indent,
                output,
            );
        }
    }
}

fn body(
    node: EntityId,
    block: EntityId,
    ir: &Ir,
    index: &StageIndex,
    scope: Scope<'_>,
    indent: usize,
    output: &mut Vec<Line>,
) {
    let Some(block) = index.block(ir, block) else {
        return;
    };
    let semantic = scope.lifted.and_then(|_| index.source_block(ir, block.id));
    let owner = semantic.map_or(node, |block| block.id);
    if scope.show_structure_annotations() {
        emit(
            output,
            owner,
            indent,
            format!(
                "// b{}{}",
                block.id.0,
                block.source.map_or_else(String::new, |source| format!(
                    " · source 0x{:04x}",
                    source.pc
                ))
            ),
        );
    }
    if let Some(renderer) = scope.lifted {
        let Some(semantic) = semantic else {
            emit(
                output,
                owner,
                indent,
                format!("unavailable_high_block(b{});", block.id.0),
            );
            return;
        };
        // Payload certificates describe the original memory operations. Keep
        // those operations in their source arm instead of replacing them with
        // an eagerly evaluated error argument or a compact terminal.
        for statement in &semantic.statements {
            if let Some(op) = index.operation(ir, statement.operation) {
                if let Some(reason) = fault_reason(op, ir, index) {
                    emit(
                        output,
                        statement.id,
                        indent,
                        format!("// {}", fault_marker(op, reason)),
                    );
                    continue;
                }
                if op.effects.terminate {
                    continue;
                }
            }
            let row = shared(index, scope)
                .statement(statement.id, scope.display.show_state_dependencies)
                .filter(|_| scope.shared)
                .map(|row| row.map(str::to_owned))
                .unwrap_or_else(|| {
                    super::lifted::statement_row_with_dependencies(
                        renderer,
                        statement,
                        scope.display.show_state_dependencies,
                    )
                });
            if let Some(text) = row {
                emit(output, statement.id, indent, text);
            }
        }
        return;
    }
    for op in &block.operations {
        if let Some(reason) = fault_reason(op, ir, index) {
            emit(
                output,
                op.id,
                indent,
                format!("// {}", fault_marker(op, reason)),
            );
            continue;
        }
        // The typed AST owns control transfers and termination. Their original
        // instructions remain in the IR view and provenance index.
        if op.effects.terminate || matches!(op.opcode, 0x50 | 0x56 | 0x57 | 0x5b | 0x80..=0x9f) {
            continue;
        }
        emit(output, op.id, indent, operation(op, ir, index));
    }
}

fn transfer(
    node: EntityId,
    edge: EntityId,
    ir: &Ir,
    index: &StageIndex,
    scope: Scope<'_>,
    indent: usize,
    output: &mut Vec<Line>,
) {
    let Some(edge) = index.edge(ir, edge) else {
        return;
    };
    let Some(target) = index.block(ir, edge.to) else {
        return;
    };
    let semantic = scope
        .lifted
        .and_then(|_| index.source_transfer(ir, edge.id));
    let owner = semantic.map_or(node, |transfer| transfer.id);
    if let Some(renderer) = scope.lifted {
        if let Some(transfer) = semantic {
            if let Some(text) = shared(index, scope)
                .transfer(transfer.edge)
                .filter(|_| scope.shared)
                .map(|text| text.map(str::to_owned))
                .unwrap_or_else(|| super::lifted::transfer(renderer, transfer))
            {
                emit(output, owner, indent, text);
            }
        } else {
            emit(
                output,
                owner,
                indent,
                format!("unavailable_live_transfer(e{});", edge.id.0),
            );
        }
    } else if !target.parameters.is_empty() {
        emit(
            output,
            node,
            indent,
            format!(
                "({}) = ({}); // parallel assignment on e{}",
                values(&target.parameters),
                values(&edge.arguments),
                edge.id.0
            ),
        );
    }
    if scope.lifted.is_some() && !scope.display.show_state_dependencies {
        return;
    }
    emit(
        output,
        owner,
        indent,
        format!(
            "m{} = m{}; // memory token on e{}",
            target.memory_parameter.0, edge.memory.0, edge.id.0
        ),
    );
    emit(
        output,
        owner,
        indent,
        format!(
            "q{} = q{}; // effect token on e{}",
            target.effect_parameter.0, edge.effect.0, edge.id.0
        ),
    );
}

fn predicate(
    node: EntityId,
    raw: EntityId,
    invert: bool,
    ir: &Ir,
    index: &StageIndex,
    scope: Scope<'_>,
) -> (EntityId, String) {
    let lifted = scope.lifted;
    if lifted.is_none() {
        return (
            node,
            format!("{} {} 0", value(raw), if invert { "==" } else { "!=" }),
        );
    }
    match (lifted, index.source_control(ir, node)) {
        (Some(_), Some(control)) => (
            control.id,
            projected_condition(control.condition, invert, index, scope)
                .unwrap_or_else(|error| format!("unavailable_predicate(ast{}: {error})", node.0)),
        ),
        _ => (node, format!("unavailable_predicate(ast{})", node.0)),
    }
}

fn projected_condition(
    expression: EntityId,
    invert: bool,
    index: &StageIndex,
    scope: Scope<'_>,
) -> Result<String, LiftedRenderError> {
    if let Some(text) = shared(index, scope)
        .condition(expression, invert)
        .filter(|_| scope.shared)
    {
        return Ok(text.to_owned());
    }
    scope
        .lifted
        .ok_or(LiftedRenderError::MissingExpression(expression))?
        .render_condition(expression, invert, |_| true)
}

fn projected_target(block: EntityId, ir: &Ir, index: &StageIndex, scope: Scope<'_>) -> String {
    match (
        scope.lifted,
        index.source_block(ir, block).and_then(|block| block.target),
    ) {
        (Some(renderer), Some(target)) => shared(index, scope)
            .expression(target)
            .filter(|_| scope.shared)
            .map(str::to_owned)
            .unwrap_or_else(|| super::lifted::expression(renderer, target)),
        _ => format!("unavailable_target(b{})", block.0),
    }
}

fn exit_owner(
    block: EntityId,
    fallback: EntityId,
    ir: &Ir,
    index: &StageIndex,
    lifted: Option<&LiftedRenderIndex<'_>>,
) -> EntityId {
    if lifted.is_some() {
        index.source_block(ir, block).map_or(fallback, |block| {
            block
                .statements
                .iter()
                .find(|statement| {
                    index
                        .operation(ir, statement.operation)
                        .is_some_and(|operation| operation.effects.terminate)
                })
                .map_or(block.id, |statement| statement.id)
        })
    } else {
        fallback
    }
}

fn projected_terminator(
    block: EntityId,
    term: &Terminator,
    ir: &Ir,
    index: &StageIndex,
    scope: Scope<'_>,
) -> String {
    let lifted = scope.lifted;
    if let Some(text) = index.block(ir, block).and_then(render_explicit_invalid) {
        return text.into();
    }
    let Some(renderer) = lifted else {
        return terminator(term);
    };
    let Some(semantic) = index.source_block(ir, block) else {
        return format!("unavailable_exit(b{});", block.0);
    };
    let edges = |ids: &[EntityId]| {
        ids.iter()
            .map(|id| format!("e{}", id.0))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match term {
        Terminator::Jump {
            edges: known,
            unresolved,
            invalid_targets,
            invalid_fallback,
            ..
        } => jump_boundary(
            projected_target(block, ir, index, scope),
            known,
            *unresolved,
            *invalid_fallback || !invalid_targets.is_empty(),
        ),
        Terminator::Branch {
            then_edges,
            else_edge,
            unresolved,
            invalid_targets,
            invalid_fallback,
            ..
        } => {
            let condition = semantic
                .condition
                .map(|id| {
                    projected_condition(id, false, index, scope).unwrap_or_else(|error| {
                        format!("unavailable_predicate(b{}: {error})", block.0)
                    })
                })
                .unwrap_or_else(|| format!("unavailable_predicate(b{})", block.0));
            format!(
                "branch {condition}: jump {} via [{}]; else {};{}{}",
                projected_target(block, ir, index, scope),
                edges(then_edges),
                else_edge.map_or_else(
                    || "evm.stop() (end of code)".into(),
                    |edge| format!("e{}", edge.0)
                ),
                if *unresolved {
                    " unresolved_target (partial);"
                } else {
                    ""
                },
                if !invalid_fallback && invalid_targets.is_empty() {
                    ""
                } else {
                    " exceptional_invalid_target;"
                },
            )
        }
        Terminator::Exit { kind, .. } => shared(index, scope)
            .exit(block)
            .filter(|_| scope.shared)
            .map_or_else(
                || {
                    if *kind == ExitKind::Revert
                        && let Some(text) = renderer.render_data_revert(block, |_| true)?
                    {
                        return Ok(text);
                    }
                    renderer.render_exit(*kind, &semantic.exit_values, |_| true)
                },
                |text| Ok(text.to_owned()),
            )
            .unwrap_or_else(|error| format!("unavailable_exit(b{}: {error});", block.0)),
        Terminator::Pending => "partial_exit(\"recovery pending\");".into(),
        Terminator::Fallthrough { edge } => format!("follow e{};", edge.0),
        Terminator::Trap { reason } => format!("exception({reason:?});"),
    }
}

fn jump_boundary(target: String, edges: &[EntityId], unresolved: bool, invalid: bool) -> String {
    let edges = edges
        .iter()
        .map(|edge| format!("e{}", edge.0))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "jump {target} via [{edges}]{}{};",
        if unresolved {
            " + unresolved_target (partial)"
        } else {
            ""
        },
        if invalid {
            " + exceptional_invalid_target"
        } else {
            ""
        },
    )
}

pub(super) fn value(id: EntityId) -> String {
    format!("v{}", id.0)
}

pub(super) fn decoded_operation(op: &Operation, bytecode: &[u8]) -> String {
    let Some(span) = op.source else {
        return format!(
            "Original {} · source location unavailable; unrecovered",
            op.name
        );
    };
    let bytes = bytecode
        .get(span.pc..span.end_pc)
        .unwrap_or_default()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!(
        "Source 0x{:04x}: {} {bytes} · unrecovered operands/results",
        span.pc, op.name
    )
}
pub(super) fn values(ids: &[EntityId]) -> String {
    ids.iter()
        .map(|id| value(*id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A fault belongs to the indexed occurrence's owning block, never its PC.
pub(super) fn fault_reason<'a>(op: &Operation, ir: &'a Ir, index: &StageIndex) -> Option<&'a str> {
    let block = ir.blocks.get(index.containing_block(op.id)?)?;
    if block.operations.last().is_none_or(|last| last.id != op.id) {
        return None;
    }
    match &block.terminator {
        Terminator::Trap { reason } => Some(reason),
        _ => None,
    }
}

fn fault_marker(op: &Operation, reason: &str) -> String {
    let location = op.source.map_or_else(
        || "generated instruction".into(),
        |span| format!("source 0x{:04x}", span.pc),
    );
    format!(
        "fault o{} {} at {location}: {reason} (not completed)",
        op.id.0, op.name
    )
}

pub(super) fn operation(op: &Operation, ir: &Ir, index: &StageIndex) -> String {
    if let Some(text) = index
        .containing_block(op.id)
        .and_then(|position| ir.blocks.get(position))
        .filter(|block| block.operations.last().is_some_and(|last| last.id == op.id))
        .and_then(render_explicit_invalid)
    {
        return text.into();
    }
    if let Some(reason) = fault_reason(op, ir, index) {
        return format!(
            "{}; raw opcode 0x{:02x}; inputs ({}) outputs ({})",
            fault_marker(op, reason),
            op.opcode,
            values(&op.inputs),
            values(&op.outputs)
        );
    }
    let expression = if let Some(replacement) = op.replacement {
        format!("{replacement:#x}")
    } else if op.opcode == 0x5f || (0x60..=0x7f).contains(&op.opcode) {
        op.outputs
            .first()
            .and_then(|id| index.value(ir, *id))
            .and_then(|value| match value.kind {
                ValueKind::Constant(word) => Some(format!("{word:#x}")),
                _ => None,
            })
            .unwrap_or_else(|| format!("evm.{}()", op.name.to_ascii_lowercase()))
    } else {
        format!(
            "evm.{}({})",
            op.name.to_ascii_lowercase(),
            values(&op.inputs)
        )
    };
    let assignment = if op.outputs.is_empty() {
        expression
    } else {
        format!("{} = {expression}", values(&op.outputs))
    };
    let memory = match (op.memory_input, op.memory_output) {
        (Some(input), Some(output)) => format!(" // m{} → m{}", input.0, output.0),
        (Some(input), None) => format!(" // reads m{}", input.0),
        _ => String::new(),
    };
    let effect = match (op.effect_input, op.effect_output) {
        (Some(input), Some(output)) => format!(" // effect q{} → q{}", input.0, output.0),
        (Some(input), None) => format!(" // effect input q{}", input.0),
        _ => String::new(),
    };
    format!("{assignment};{memory}{effect}")
}

pub(super) fn block_terminator(block: &Block) -> String {
    render_explicit_invalid(block)
        .map(str::to_owned)
        .unwrap_or_else(|| terminator(&block.terminator))
}

pub(super) fn terminator(term: &Terminator) -> String {
    match term {
        Terminator::Pending => "partial_exit(\"recovery pending\");".into(),
        Terminator::Fallthrough { edge } => format!("follow e{};", edge.0),
        Terminator::Jump {
            target,
            edges,
            unresolved,
            invalid_targets,
            invalid_fallback,
        } => format!(
            "jump {} via [{}]{}{};",
            value(*target),
            edges
                .iter()
                .map(|edge| format!("e{}", edge.0))
                .collect::<Vec<_>>()
                .join(", "),
            if *unresolved {
                " + unresolved_target (partial)"
            } else {
                ""
            },
            if !invalid_fallback && invalid_targets.is_empty() {
                ""
            } else {
                " + exceptional_invalid_target"
            }
        ),
        Terminator::Branch {
            condition,
            target,
            then_edges,
            else_edge,
            unresolved,
            invalid_targets,
            invalid_fallback,
        } => format!(
            "branch {} != 0: jump {} via [{}]; else {};{}{}",
            value(*condition),
            value(*target),
            then_edges
                .iter()
                .map(|edge| format!("e{}", edge.0))
                .collect::<Vec<_>>()
                .join(", "),
            else_edge.map_or_else(
                || "evm.stop() (end of code)".into(),
                |edge| format!("e{}", edge.0)
            ),
            if *unresolved {
                " unresolved_target (partial);"
            } else {
                ""
            },
            if !invalid_fallback && invalid_targets.is_empty() {
                ""
            } else {
                " exceptional_invalid_target;"
            }
        ),
        Terminator::Exit { kind, values: args } => {
            let name = match kind {
                ExitKind::Stop => "stop",
                ExitKind::Return => "return",
                ExitKind::Revert => "revert",
                ExitKind::SelfDestruct => "selfdestruct",
                ExitKind::EndOfCode => return "evm.stop(); // end of code".into(),
            };
            format!("evm.{name}({});", values(args))
        }
        Terminator::Trap { reason } => format!("exception({reason:?});"),
    }
}
