//! Human-readable output is a view of typed syntax, never the semantic owner.
use crate::budget::{count, work_budget};
use crate::{
    Artifact, Block, Cancellation, Edge, EntityId, ExitKind, LiftedBlock, LiftedBranchLayouts,
    LiftedControl, LiftedIfPlan, LiftedProgram, LiftedRenderError, LiftedRenderIndex,
    LiftedTransfer, Operation, StageKind, StructuredKind, StructuredNode, Terminator, Value,
    ValueKind,
};
use evm_resource::{ResourceError, WorkBudget};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

#[cfg(test)]
mod tests;

/// Completion of one text export, independently of bytecode recovery coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextExportStatus {
    /// Every represented region was printed.
    Complete,
    /// The owner cancelled before export completed.
    Cancelled,
    /// Resource bounds or invalid source metadata prevented complete export.
    Limited,
}
/// Typed text export result; consumers need not interpret interruption comments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextExport {
    /// Complete or retained partial pseudocode.
    pub text: String,
    /// Export completion, separate from Artifact::completion.
    pub status: TextExportStatus,
    /// Work successfully reserved by this independent export.
    pub work: u64,
}

/// Export with cancellation and the artifact's configured independent allowance.
pub fn export_text(artifact: &Artifact, cancel: &Cancellation) -> TextExport {
    export_text_with_observer(artifact, cancel, artifact.config.limits.max_work, |_| {})
}
/// Render the last validated stage, preserving explicit partial/cancel states.
pub fn render_text(artifact: &Artifact) -> String {
    render_text_with_cancel(artifact, &Cancellation::default())
}
/// Cancellable text export; already rendered regions survive cancellation.
pub fn render_text_with_cancel(artifact: &Artifact, cancel: &Cancellation) -> String {
    render_text_with_observer(artifact, cancel, artifact.config.limits.max_work, |_| {})
}
/// Render with an explicit independent work allowance and monotone paid-work
/// observations. An observer may request cancellation during primitive export.
pub fn render_text_with_observer(
    artifact: &Artifact,
    cancel: &Cancellation,
    max_work: u64,
    observer: impl FnMut(u64),
) -> String {
    export_text_with_observer(artifact, cancel, max_work, observer).text
}
/// Export typed status/work with an explicit allowance and static work observer.
pub fn export_text_with_observer(
    artifact: &Artifact,
    cancel: &Cancellation,
    max_work: u64,
    observer: impl FnMut(u64),
) -> TextExport {
    analysis_control::with_cancellation(cancel, || export_scoped(artifact, max_work, observer))
}

fn export_scoped(artifact: &Artifact, max_work: u64, observer: impl FnMut(u64)) -> TextExport {
    let mut out = format!(
        "// fork={} strategy={:?} recovery={:?}\n",
        artifact.input.fork, artifact.config.strategy, artifact.completion
    );
    if artifact.config.execution_domain == crate::ExecutionDomain::EthereumTransactions {
        out.push_str(
            "// Execution scope: valid included Ethereum transactions and their contract calls.\n",
        );
    }
    let budget = match work_budget(max_work) {
        Ok(budget) => budget,
        Err(error) => {
            let _ = writeln!(out, "// export work allowance refused: {error}");
            return TextExport {
                text: out,
                status: TextExportStatus::Limited,
                work: 0,
            };
        }
    };
    let mut index = RenderIndex {
        values: BTreeMap::new(),
        blocks: BTreeMap::new(),
        edges: BTreeMap::new(),
        budget,
        observer,
        stopped: false,
        status: TextExportStatus::Complete,
        loops: Vec::new(),
        next_block: None,
        boundary: EntityId(0),
        lifted: None,
        lifted_renderer: None,
        branch_layouts: None,
    };
    // Scope admission touches every retained snapshot and its certificate
    // markers. Reserve that history before reading any of those records.
    if !index.pay(artifact.stages.len()) {
        return index.finish(out);
    }
    for stage in &artifact.stages {
        let records = stage
            .ir
            .lifted
            .as_ref()
            .map_or(1, |program| {
                program
                    .reverts
                    .len()
                    .saturating_add(program.procedures.len())
                    .saturating_add(if artifact.schema_version == 2 {
                        program.controls.len()
                    } else {
                        0
                    })
                    .saturating_add(1)
            })
            .saturating_add(stage.ir.blocks.len());
        if !index.pay(records) {
            return index.finish(out);
        }
    }
    if !index.checkpoint() {
        return index.finish(out);
    }
    let admitted = artifact.admits_schema();
    if !index.checkpoint() {
        return index.finish(out);
    }
    if !admitted {
        out.push_str("// invalid artifact schema or execution scope\n");
        return TextExport {
            text: out,
            status: TextExportStatus::Limited,
            work: count(index.budget.used()),
        };
    }
    let stage = artifact.current();
    if stage.is_none() {
        out.push_str("// no validated stage; local recovery unavailable\n");
    }
    diagnostics(&mut out, artifact, &mut index);
    let Some(stage) = stage else {
        return index.finish(out);
    };
    if index.stopped {
        return index.finish(out);
    }
    if !index.pay(crate::transform::ir_size(&stage.ir).saturating_mul(4)) {
        return index.finish(out);
    }
    if stage.kind == StageKind::Decoded {
        source_disassembly(
            &mut out,
            &stage.ir.blocks,
            &artifact.input.runtime_bytecode,
            &mut index,
        );
        return index.finish(out);
    }
    index.values = stage.ir.values.iter().map(|v| (v.id, v)).collect();
    index.blocks = stage.ir.blocks.iter().map(|b| (b.id, b)).collect();
    index.edges = stage.ir.edges.iter().map(|e| (e.id, e)).collect();
    index.lifted = stage.ir.lifted.as_ref();
    index.boundary = stage
        .ir
        .structured
        .as_ref()
        .map_or(EntityId(0), |s| s.root.id);
    index.lifted_renderer = stage
        .ir
        .lifted
        .as_ref()
        .map(|p| p.render_index_with_budget(&stage.ir, |work| index.pay(work)));
    if index.stopped {
        return index.finish(out);
    }
    if let Some(error) = index
        .lifted_renderer
        .as_ref()
        .and_then(|renderer| renderer.validate_guard_sources().err())
    {
        let _ = writeln!(out, "// invalid lifted guard source topology: {error}");
        // A malformed source overlay is distinct from exhausting the export
        // ledger; finish() appends the latter's refusal/cancellation marker.
        return TextExport {
            text: out,
            status: TextExportStatus::Limited,
            work: count(index.budget.used()),
        };
    }
    if index.lifted_renderer.is_some() && stage.ir.structured.is_some() {
        let boundary = index.boundary;
        let Some(layouts) = index.semantic(|renderer, owner| {
            renderer.plan_branch_layouts(
                boundary,
                |source| renderer.shared_invocation(source).is_some(),
                |work| owner.pay(work),
            )
        }) else {
            return index.finish(out);
        };
        index.branch_layouts = Some(layouts);
    }
    let procedures: Vec<_> = index
        .lifted_renderer
        .as_ref()
        .into_iter()
        .flat_map(|r| r.procedures())
        .collect();
    for procedure in procedures {
        let Some(header) =
            index.semantic(|r, owner| r.render_procedure_header(procedure, true, |n| owner.pay(n)))
        else {
            return index.finish(out);
        };
        let _ = writeln!(out, "{header}");
        let Some(rows) =
            index.semantic(|r, owner| r.render_procedure_body(procedure, true, |n| owner.pay(n)))
        else {
            return index.finish(out);
        };
        for row in rows {
            if row.is_structure_annotation {
                continue;
            }
            if !index.pay(
                row.text
                    .len()
                    .saturating_add(row.depth.saturating_mul(4))
                    .saturating_add(5),
            ) {
                return index.finish(out);
            }
            indent(&mut out, row.depth + 1);
            let _ = writeln!(out, "{}", row.text);
        }
        out.push_str("}\n\n");
    }
    if let Some(s) = &stage.ir.structured {
        syntax(&mut out, &s.root, &mut index, 0);
    } else {
        for block in &stage.ir.blocks {
            if !index.pay(1) {
                break;
            }
            let _ = writeln!(out, "block b{}:", block.id.0);
            body(&mut out, block, &mut index, 1);
            if index.stopped {
                break;
            }
            control(&mut out, block, &mut index, 1, None);
        }
    }
    index.finish(out)
}

fn diagnostics(
    out: &mut String,
    artifact: &Artifact,
    index: &mut RenderIndex<'_, impl FnMut(u64)>,
) {
    for diagnostic in &artifact.diagnostics {
        if !index.pay(diagnostic.message.len().saturating_mul(2).saturating_add(1)) {
            return;
        }
        let _ = write!(out, "// {:?} {:?}", diagnostic.severity, diagnostic.code);
        if let Some(source) = diagnostic.source {
            let _ = write!(out, " at 0x{:04x}", source.pc);
        }
        out.push_str(":\n");
        for line in diagnostic.message.lines() {
            let _ = writeln!(out, "//   {line}");
        }
    }
}

fn source_disassembly(
    out: &mut String,
    blocks: &[Block],
    bytes: &[u8],
    index: &mut RenderIndex<'_, impl FnMut(u64)>,
) {
    // Decoded definitions are stable source placeholders. Their missing inputs
    // and Bottom facts must never be presented as recovered SSA computations.
    out.push_str("// decoded source only; stack/value recovery unavailable\ndisassembly:\n");
    for block in blocks {
        for op in &block.operations {
            let raw = op
                .source
                .and_then(|span| bytes.get(span.pc..span.end_pc))
                .unwrap_or_default();
            if !index.pay(
                raw.len()
                    .saturating_mul(4)
                    .saturating_add(op.name.len())
                    .saturating_add(1),
            ) {
                return;
            }
            if let Some(source) = op.source {
                let _ = write!(out, "0x{:04x}: ", source.pc);
            } else {
                out.push_str("<unlocated>: ");
            }
            out.push_str(&op.name);
            if (0x60..=0x7f).contains(&op.opcode) && raw.len() > 1 {
                out.push_str(" 0x");
                for byte in &raw[1..] {
                    let _ = write!(out, "{byte:02x}");
                }
            }
            out.push_str(" // bytes ");
            for byte in raw {
                let _ = write!(out, "{byte:02x}");
            }
            let _ = writeln!(out, "; unrecovered; op{}", op.id.0);
        }
    }
}
// One export owns its own work ledger. Indexed lookups keep a large recovered
// graph from turning each rendered operand into another whole-value scan.
struct RenderIndex<'a, P: FnMut(u64)> {
    values: BTreeMap<EntityId, &'a Value>,
    blocks: BTreeMap<EntityId, &'a Block>,
    edges: BTreeMap<EntityId, &'a Edge>,
    budget: WorkBudget,
    observer: P,
    stopped: bool,
    status: TextExportStatus,
    loops: Vec<LoopControl>,
    next_block: Option<EntityId>,
    boundary: EntityId,
    lifted: Option<&'a LiftedProgram>,
    lifted_renderer: Option<LiftedRenderIndex<'a>>,
    branch_layouts: Option<LiftedBranchLayouts>,
}
#[derive(Clone, Copy)]
struct LoopControl {
    node: EntityId,
    entry: Option<EntityId>,
}
struct DispatchControl {
    node: EntityId,
    cases: BTreeSet<EntityId>,
    continuation: Option<EntityId>,
    outer: Option<LoopControl>,
}
impl<'a, P: FnMut(u64)> RenderIndex<'a, P> {
    fn semantic<T>(
        &mut self,
        render: impl FnOnce(&LiftedRenderIndex<'a>, &mut Self) -> Result<T, LiftedRenderError>,
    ) -> Option<T> {
        let renderer = self.lifted_renderer.take()?;
        let result = render(&renderer, self);
        self.lifted_renderer = Some(renderer);
        match result {
            Ok(value) => Some(value),
            Err(_) => {
                self.stopped = true;
                if self.status == TextExportStatus::Complete {
                    self.status = TextExportStatus::Limited;
                }
                None
            }
        }
    }
    fn lifted_block(&self, source: EntityId) -> Option<&'a LiftedBlock> {
        self.lifted_renderer.as_ref()?.block(source)
    }
    fn lifted_transfer(&self, source: EntityId) -> Option<&'a LiftedTransfer> {
        self.lifted_renderer.as_ref()?.transfer(source)
    }
    fn lifted_control(&self, source: EntityId) -> Option<&'a LiftedControl> {
        self.lifted_renderer.as_ref()?.control(source)
    }
    fn high_expression(&mut self, id: EntityId) -> String {
        self.semantic(|renderer, owner| renderer.render_expression(id, |work| owner.pay(work)))
            .unwrap_or_else(|| format!("expression_limit(e{})", id.0))
    }
    fn high_condition(&mut self, id: EntityId, invert: bool) -> String {
        self.semantic(|renderer, owner| {
            renderer.render_condition(id, invert, |work| owner.pay(work))
        })
        .unwrap_or_else(|| format!("expression_limit(e{})", id.0))
    }
    fn high_exit(&mut self, kind: ExitKind, arguments: &[EntityId]) -> Option<String> {
        self.semantic(|renderer, owner| {
            renderer.render_exit(kind, arguments, |work| owner.pay(work))
        })
    }
    fn high_transfer(&mut self, transfer: &LiftedTransfer) -> Option<String> {
        self.semantic(|renderer, owner| renderer.render_transfer(transfer, |work| owner.pay(work)))
            .flatten()
    }
    fn pay(&mut self, work: usize) -> bool {
        if self.stopped {
            return false;
        }
        if let Err(error) = evm_resource::pay(&mut self.budget, work) {
            self.stopped = true;
            self.status = match error {
                ResourceError::Cancelled => TextExportStatus::Cancelled,
                ResourceError::Work => TextExportStatus::Limited,
            };
            return false;
        }
        (self.observer)(count(self.budget.used()));
        true
    }
    fn checkpoint(&mut self) -> bool {
        if self.stopped {
            return false;
        }
        if let Err(error) = evm_resource::checkpoint(&self.budget) {
            self.stopped = true;
            self.status = match error {
                ResourceError::Cancelled => TextExportStatus::Cancelled,
                ResourceError::Work => TextExportStatus::Limited,
            };
            return false;
        }
        true
    }
    fn finish(mut self, mut text: String) -> TextExport {
        if self.status == TextExportStatus::Complete
            && let Err(error) = evm_resource::checkpoint(&self.budget)
        {
            self.status = match error {
                ResourceError::Cancelled => TextExportStatus::Cancelled,
                ResourceError::Work => TextExportStatus::Limited,
            };
        }
        if self.status != TextExportStatus::Complete {
            text.push_str("// export cancelled or work limit exhausted\n");
        }
        TextExport {
            text,
            status: self.status,
            work: count(self.budget.used()),
        }
    }
    fn value(&self, id: EntityId) -> Option<&'a Value> {
        self.values.get(&id).copied()
    }
    fn block(&self, id: EntityId) -> Option<&'a Block> {
        self.blocks.get(&id).copied()
    }
    fn edge(&self, id: EntityId) -> Option<&'a Edge> {
        self.edges.get(&id).copied()
    }
    fn first_block(&self, node: &StructuredNode) -> Option<EntityId> {
        node.entry_block_with(|edge| self.edge(edge).map(|edge| edge.from))
    }
}
fn indent(out: &mut String, depth: usize) {
    out.push_str(&"    ".repeat(depth));
}
fn expression(ir: &RenderIndex<'_, impl FnMut(u64)>, id: EntityId) -> String {
    match ir.value(id).map(|v| &v.kind) {
        Some(ValueKind::Constant(word)) => format!("0x{word:x}"),
        _ => format!("v{}", id.0),
    }
}
fn body(out: &mut String, block: &Block, ir: &mut RenderIndex<'_, impl FnMut(u64)>, depth: usize) {
    if let Some(high) = ir.lifted_block(block.id) {
        for statement in &high.statements {
            if !ir.pay(1 + statement.inputs.len() + statement.outputs.len()) {
                return;
            }
            // The last faulting primitive remains inspectable in the semantic
            // model, while the control line reports its exceptional completion.
            if matches!(block.terminator, Terminator::Trap { .. })
                && block
                    .operations
                    .last()
                    .is_some_and(|o| o.id == statement.operation)
            {
                continue;
            }
            let Some(row) = ir.semantic(|renderer, owner| {
                renderer
                    .render_statement_row_with_dependencies(statement, true, |work| owner.pay(work))
            }) else {
                return;
            };
            if let Some(text) = row {
                indent(out, depth);
                let _ = writeln!(out, "{text} // op{}", statement.operation.0);
            }
        }
        return;
    }
    for (position, op) in block.operations.iter().enumerate() {
        if !ir.pay(1 + op.inputs.len() + op.outputs.len()) {
            return;
        }
        if position + 1 == block.operations.len()
            && matches!(block.terminator, Terminator::Trap { .. })
        {
            break;
        }
        if matches!(op.opcode, 0x50 | 0x56 | 0x57 | 0x5b | 0x80..=0x9f) {
            continue;
        }
        indent(out, depth);
        if !op.outputs.is_empty() {
            for (i, id) in op.outputs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "v{}", id.0);
            }
            out.push_str(" = ");
        }
        if let Some(word) = op.replacement.or_else(|| {
            if (0x5f..=0x7f).contains(&op.opcode) {
                op.outputs
                    .first()
                    .and_then(|id| ir.value(*id))
                    .and_then(|v| match v.kind {
                        ValueKind::Constant(word) => Some(word),
                        _ => v.fact.singleton(),
                    })
            } else {
                None
            }
        }) {
            let _ = write!(out, "0x{word:x}");
        } else if evm_bytecode::word::arity(op.opcode) == Some(2) && op.inputs.len() == 2 {
            let symbol = match op.opcode {
                0x01 => Some("+"),
                0x02 => Some("*"),
                0x03 => Some("-"),
                0x04 => Some("/"),
                0x06 => Some("%"),
                0x10 => Some("<"),
                0x11 => Some(">"),
                0x14 => Some("=="),
                0x16 => Some("&"),
                0x17 => Some("|"),
                0x18 => Some("^"),
                _ => None,
            };
            if let Some(symbol) = symbol {
                let _ = write!(
                    out,
                    "{} {symbol} {}",
                    expression(ir, op.inputs[0]),
                    expression(ir, op.inputs[1])
                );
            } else {
                primitive_text(out, op, ir);
            }
        } else {
            primitive_text(out, op, ir);
        }
        let _ = writeln!(out, "; // op{}", op.id.0);
    }
}
fn primitive_text(out: &mut String, op: &Operation, ir: &RenderIndex<'_, impl FnMut(u64)>) {
    let _ = write!(
        out,
        "evm.{}({})",
        op.name.to_lowercase(),
        op.inputs
            .iter()
            .map(|id| expression(ir, *id))
            .collect::<Vec<_>>()
            .join(", ")
    );
}
fn transfer(
    out: &mut String,
    id: EntityId,
    ir: &mut RenderIndex<'_, impl FnMut(u64)>,
    depth: usize,
) {
    if let Some(transfer) = ir.lifted_transfer(id) {
        if !ir.pay(transfer.arguments.len().saturating_add(1)) {
            return;
        }
        if let Some(text) = ir.high_transfer(transfer) {
            indent(out, depth);
            let _ = writeln!(out, "{text}");
        }
        return;
    }
    if let Some(edge) = ir.edge(id)
        && let Some(target) = ir.block(edge.to)
        && !target.parameters.is_empty()
    {
        if !ir.pay(edge.arguments.len().saturating_add(1)) {
            return;
        }
        indent(out, depth);
        let _ = writeln!(
            out,
            "({}) = ({});",
            target
                .parameters
                .iter()
                .map(|id| format!("v{}", id.0))
                .collect::<Vec<_>>()
                .join(", "),
            edge.arguments
                .iter()
                .map(|id| expression(ir, *id))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}
fn syntax(
    out: &mut String,
    n: &StructuredNode,
    ir: &mut RenderIndex<'_, impl FnMut(u64)>,
    depth: usize,
) {
    if !ir.pay(1) {
        return;
    }
    if let Some(invocation) = ir
        .lifted_renderer
        .as_ref()
        .and_then(|r| r.shared_invocation(n.id))
    {
        let Some(text) =
            ir.semantic(|r, owner| r.render_shared_invocation(invocation, true, |n| owner.pay(n)))
        else {
            return;
        };
        indent(out, depth);
        let _ = writeln!(out, "{text}");
        return;
    }
    match &n.kind {
        StructuredKind::Sequence(v) => {
            syntax_sequence(out, n.id, v, 0..v.len(), ir, depth);
        }
        StructuredKind::Block { block } => {
            if let Some(b) = ir.block(*block) {
                body(out, b, ir, depth);
            }
        }
        StructuredKind::Transfer { edge } => {
            transfer(out, *edge, ir, depth);
        }
        StructuredKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            let (require, failure_first) = ir
                .lifted_renderer
                .as_ref()
                .map(|renderer| match renderer.if_plan(n.id, ir.boundary) {
                    LiftedIfPlan::Require(plan) => (Some(plan.clone()), None),
                    LiftedIfPlan::FailureFirst(plan) => (None, Some(plan.clone())),
                    LiftedIfPlan::Original => (None, None),
                })
                .unwrap_or_default();
            if let Some(plan) = require {
                let Some(text) = ir.semantic(|renderer, owner| {
                    renderer.render_require(&plan, |work| owner.pay(work))
                }) else {
                    return;
                };
                let success = ir
                    .lifted_renderer
                    .as_ref()
                    .and_then(|renderer| renderer.node(plan.success_node()));
                let Some(success) = success else {
                    ir.stopped = true;
                    ir.status = TextExportStatus::Limited;
                    return;
                };
                indent(out, depth);
                let _ = writeln!(out, "{text}");
                syntax(out, success, ir, depth);
                return;
            }
            if let Some(plan) = failure_first {
                let Some(condition) = ir.semantic(|renderer, owner| {
                    renderer.render_failure_first_condition(&plan, |work| owner.pay(work))
                }) else {
                    return;
                };
                indent(out, depth);
                let _ = writeln!(out, "if ({condition}) {{");
                let failure = ir
                    .lifted_renderer
                    .as_ref()
                    .and_then(|renderer| renderer.node(plan.failure_node()));
                let success = ir
                    .lifted_renderer
                    .as_ref()
                    .and_then(|renderer| renderer.node(plan.success_node()));
                let (Some(failure), Some(success)) = (failure, success) else {
                    ir.stopped = true;
                    ir.status = TextExportStatus::Limited;
                    return;
                };
                syntax(out, failure, ir, depth + 1);
                let suffix = ir
                    .lifted_renderer
                    .as_ref()
                    .and_then(|renderer| renderer.failure_first_suffix_range(&plan))
                    .and_then(|(sequence, range)| {
                        let node = ir.lifted_renderer.as_ref()?.node(sequence)?;
                        let StructuredKind::Sequence(children) = &node.kind else {
                            return None;
                        };
                        Some((sequence, children.as_slice(), range))
                    });
                if let Some((sequence, children, range)) = suffix {
                    syntax_sequence(out, sequence, children, range, ir, depth + 1);
                    if ir.stopped {
                        return;
                    }
                }
                indent(out, depth);
                out.push_str("}\n");
                syntax(out, success, ir, depth);
                return;
            }
            // The shared high projection chose source arms and polarity before
            // any rows were emitted. Raw structured export keeps its own shape.
            let layout = ir
                .branch_layouts
                .as_ref()
                .and_then(|layouts| layouts.get(n.id))
                .map(|layout| (layout.invert, layout.then_node, layout.else_node));
            let (invert, then_branch, else_branch) =
                if let Some((invert, then_id, else_id)) = layout {
                    let renderer = ir.lifted_renderer.as_ref().unwrap();
                    let Some(then_node) = renderer.node(then_id) else {
                        ir.stopped = true;
                        ir.status = TextExportStatus::Limited;
                        return;
                    };
                    let else_node = match else_id {
                        Some(id) => {
                            let Some(node) = renderer.node(id) else {
                                ir.stopped = true;
                                ir.status = TextExportStatus::Limited;
                                return;
                            };
                            Some(node)
                        }
                        None => None,
                    };
                    (invert, then_node, else_node)
                } else {
                    (false, &**then_branch, Some(&**else_branch))
                };
            indent(out, depth);
            let condition = ir
                .lifted_control(n.id)
                .map(|c| ir.high_condition(c.condition, invert))
                .unwrap_or_else(|| {
                    format!(
                        "{} {} 0",
                        expression(ir, *condition),
                        if invert { "==" } else { "!=" }
                    )
                });
            let _ = writeln!(out, "if ({condition}) {{");
            syntax(out, then_branch, ir, depth + 1);
            if let Some(else_branch) = else_branch
                && (ir.lifted.is_some() || visible(else_branch, ir))
            {
                indent(out, depth);
                out.push_str("} else {\n");
                syntax(out, else_branch, ir, depth + 1);
            }
            indent(out, depth);
            out.push_str("}\n");
        }
        StructuredKind::While {
            header,
            condition,
            condition_nonzero,
            body,
            exit_edge,
        } => {
            indent(out, depth);
            let _ = writeln!(out, "'loop{}: while (true) {{", n.id.0);
            syntax(out, header, ir, depth + 1);
            if let Some(condition) = condition {
                indent(out, depth + 1);
                if let Some(control) = ir.lifted_control(n.id) {
                    let condition = ir.high_condition(control.condition, *condition_nonzero);
                    let _ = writeln!(out, "if ({condition}) {{");
                } else {
                    let _ = writeln!(
                        out,
                        "if ({} {} 0) {{",
                        expression(ir, *condition),
                        if *condition_nonzero { "==" } else { "!=" }
                    );
                }
                if let Some(edge) = exit_edge {
                    transfer(out, *edge, ir, depth + 2);
                }
                indent(out, depth + 2);
                out.push_str("break;\n");
                indent(out, depth + 1);
                out.push_str("}\n");
            }
            let outer_next = ir.next_block.take();
            let entry = ir.first_block(header).or_else(|| ir.first_block(body));
            ir.loops.push(LoopControl { node: n.id, entry });
            syntax(out, body, ir, depth + 1);
            ir.loops.pop();
            ir.next_block = outer_next;
            indent(out, depth);
            out.push_str("}\n");
        }
        StructuredKind::Break => {
            indent(out, depth);
            out.push_str("break;\n");
        }
        StructuredKind::Continue => {
            indent(out, depth);
            out.push_str("continue;\n");
        }
        StructuredKind::Exit { block } => {
            if let Some(b) = ir.block(*block) {
                control(out, b, ir, depth, None);
            }
        }
        StructuredKind::PartialExit { block } => {
            if let Some(b) = ir.block(*block) {
                match &b.terminator {
                    Terminator::Jump {
                        target,
                        edges,
                        unresolved,
                        ..
                    } => jump_control(out, b, *target, (edges, *unresolved), ir, depth, None),
                    Terminator::Branch {
                        target,
                        then_edges,
                        unresolved,
                        ..
                    } => jump_control(out, b, *target, (then_edges, *unresolved), ir, depth, None),
                    _ => control(out, b, ir, depth, None),
                }
            } else {
                indent(out, depth);
                let _ = writeln!(out, "partial_indirect_exit(b{});", block.0);
            }
        }
        StructuredKind::Indirect {
            block,
            arms,
            unresolved,
        } => {
            indent(out, depth);
            let value = ir
                .lifted_block(*block)
                .and_then(|b| b.target)
                .map(|target| ir.high_expression(target))
                .unwrap_or_else(|| format!("jump_target(b{})", block.0));
            let _ = writeln!(out, "match {value} {{");
            for a in arms {
                if !ir.pay(1) {
                    break;
                }
                indent(out, depth + 1);
                let _ = writeln!(out, "0x{:x} => {{", a.target_pc);
                syntax(out, &a.body, ir, depth + 2);
                indent(out, depth + 1);
                out.push_str("}\n");
            }
            if *unresolved && let Some(b) = ir.block(*block) {
                invalid_jump_cases(out, b, &value, ir, depth + 1);
            }
            indent(out, depth + 1);
            let _ = writeln!(
                out,
                "_ => {}",
                if *unresolved {
                    "partial_indirect_exit;"
                } else {
                    "invalid_jump;"
                }
            );
            indent(out, depth);
            out.push_str("}\n");
        }
        StructuredKind::Dispatcher { entry, cases } => {
            if !ir.pay(cases.len().saturating_mul(2)) {
                return;
            }
            let dispatch = DispatchControl {
                node: n.id,
                cases: cases.iter().map(|case| case.block).collect(),
                continuation: ir.next_block,
                outer: ir.loops.last().copied(),
            };
            indent(out, depth);
            let _ = writeln!(out, "state_d{} = b{};", n.id.0, entry.0);
            indent(out, depth);
            let _ = writeln!(out, "'dispatch{}: while (true) {{", n.id.0);
            indent(out, depth + 1);
            let _ = writeln!(out, "match state_d{} {{", n.id.0);
            for c in cases {
                if !ir.pay(1 + c.transitions.len()) {
                    break;
                }
                indent(out, depth + 2);
                let _ = writeln!(out, "b{} => {{", c.block.0);
                if let Some(b) = ir.block(c.block) {
                    body(out, b, ir, depth + 3);
                    control(out, b, ir, depth + 3, Some(&dispatch));
                }
                indent(out, depth + 2);
                out.push_str("}\n");
            }
            indent(out, depth + 1);
            out.push_str("}\n");
            indent(out, depth);
            out.push_str("}\n");
        }
    }
}

fn syntax_sequence(
    out: &mut String,
    sequence: EntityId,
    children: &[StructuredNode],
    range: std::ops::Range<usize>,
    ir: &mut RenderIndex<'_, impl FnMut(u64)>,
    depth: usize,
) {
    let outer_next = ir.next_block;
    let mut position = range.start;
    while position < range.end {
        if position > range.start
            && let Some(end) = ir
                .lifted_renderer
                .as_ref()
                .and_then(|r| r.selected_sequence_end(sequence, position, ir.boundary))
        {
            if !ir.pay(1) {
                break;
            }
            position = end;
            continue;
        }
        let Some(node) = children.get(position) else {
            break;
        };
        ir.next_block = children
            .get(position + 1)
            .map(|next| ir.first_block(next))
            .unwrap_or(outer_next);
        syntax(out, node, ir, depth);
        if ir.stopped {
            break;
        }
        position += 1;
    }
    ir.next_block = outer_next;
}

fn visible(node: &StructuredNode, ir: &RenderIndex<'_, impl FnMut(u64)>) -> bool {
    match &node.kind {
        StructuredKind::Sequence(nodes) => nodes.iter().any(|n| visible(n, ir)),
        StructuredKind::Transfer { edge } if ir.lifted.is_some() => ir
            .lifted_transfer(*edge)
            .is_some_and(|t| !t.arguments.is_empty()),
        StructuredKind::Transfer { edge } => ir
            .edge(*edge)
            .and_then(|e| ir.block(e.to))
            .is_some_and(|b| !b.parameters.is_empty()),
        _ => true,
    }
}

fn edge_control(
    out: &mut String,
    id: EntityId,
    ir: &mut RenderIndex<'_, impl FnMut(u64)>,
    depth: usize,
    dispatch: Option<&DispatchControl>,
) {
    transfer(out, id, ir, depth);
    if let Some(edge) = ir.edge(id) {
        indent(out, depth);
        if let Some(dispatch) = dispatch {
            // An external target yields Flow::Escaped in the AST runner. Keep
            // its phi transfer, then resume a following region or natural loop.
            let action = if dispatch.cases.contains(&edge.to) {
                format!("continue 'dispatch{};", dispatch.node.0)
            } else if Some(edge.to) == dispatch.continuation {
                format!("break 'dispatch{};", dispatch.node.0)
            } else if let Some(outer) = dispatch.outer {
                format!(
                    "{} 'loop{};",
                    if Some(edge.to) == outer.entry {
                        "continue"
                    } else {
                        "break"
                    },
                    outer.node.0
                )
            } else {
                format!("break 'dispatch{};", dispatch.node.0)
            };
            let _ = writeln!(
                out,
                "state_d{} = b{}; {action} // edge{}",
                dispatch.node.0, edge.to.0, id.0
            );
        } else {
            let _ = writeln!(out, "goto b{}; // edge{}", edge.to.0, id.0);
        }
    }
}

fn jump_control(
    out: &mut String,
    block: &Block,
    target: EntityId,
    jump: (&[EntityId], bool),
    ir: &mut RenderIndex<'_, impl FnMut(u64)>,
    depth: usize,
    dispatch: Option<&DispatchControl>,
) {
    let (edges, unresolved) = jump;
    if ir.lifted.is_some() && edges.len() == 1 && !unresolved {
        let invalid = block.terminator.has_invalid_jump();
        if !invalid {
            edge_control(out, edges[0], ir, depth, dispatch);
            return;
        }
    }
    indent(out, depth);
    let value = ir
        .lifted_block(block.id)
        .and_then(|b| b.target)
        .map(|id| ir.high_expression(id))
        .unwrap_or_else(|| expression(ir, target));
    let invalid_targets = match &block.terminator {
        Terminator::Jump {
            invalid_targets, ..
        }
        | Terminator::Branch {
            invalid_targets, ..
        } => invalid_targets.as_slice(),
        _ => &[],
    };
    if edges.is_empty() && (!unresolved || invalid_targets.is_empty()) {
        let _ = writeln!(
            out,
            "{}({value});",
            if unresolved {
                "partial_indirect_exit"
            } else {
                "invalid_jump"
            }
        );
        return;
    }
    let _ = writeln!(out, "match {value} {{");
    for id in edges {
        if !ir.pay(1) {
            return;
        }
        if let Some(edge) = ir.edge(*id)
            && let Some(span) = ir.block(edge.to).and_then(|b| b.source)
        {
            indent(out, depth + 1);
            let _ = writeln!(out, "0x{:x} => {{", span.pc);
            edge_control(out, *id, ir, depth + 2, dispatch);
            indent(out, depth + 1);
            out.push_str("}\n");
        }
    }
    if unresolved {
        invalid_jump_cases(out, block, &value, ir, depth + 1);
    }
    indent(out, depth + 1);
    let _ = writeln!(
        out,
        "_ => {}({value});",
        if unresolved {
            "partial_indirect_exit"
        } else {
            "invalid_jump"
        }
    );
    indent(out, depth);
    out.push_str("}\n");
}

fn invalid_jump_cases(
    out: &mut String,
    block: &Block,
    value: &str,
    ir: &mut RenderIndex<'_, impl FnMut(u64)>,
    depth: usize,
) {
    let invalid_targets = match &block.terminator {
        Terminator::Jump {
            invalid_targets, ..
        }
        | Terminator::Branch {
            invalid_targets, ..
        } => invalid_targets,
        _ => return,
    };
    for target in invalid_targets {
        if !ir.pay(1) {
            return;
        }
        indent(out, depth);
        let _ = writeln!(out, "{target:#x} => invalid_jump({value});");
    }
}

fn control(
    out: &mut String,
    block: &Block,
    ir: &mut RenderIndex<'_, impl FnMut(u64)>,
    depth: usize,
    dispatch: Option<&DispatchControl>,
) {
    if !ir.pay(1) {
        return;
    }
    match &block.terminator {
        Terminator::Exit { kind, values } => {
            // The terminal operation body already prints its EVM primitive.
            if block
                .operations
                .last()
                .is_some_and(|op| matches!(op.opcode, 0x00 | 0xf3 | 0xfd | 0xff))
            {
                return;
            }
            if let Some(semantic) = ir.lifted_block(block.id) {
                let Some(text) = ir.high_exit(*kind, &semantic.exit_values) else {
                    return;
                };
                indent(out, depth);
                let _ = writeln!(out, "{text}");
            } else if *kind == ExitKind::EndOfCode {
                indent(out, depth);
                out.push_str("evm.stop(); // end of runtime\n");
            } else {
                let primitive = match kind {
                    ExitKind::Stop => "stop",
                    ExitKind::Return => "return",
                    ExitKind::Revert => "revert",
                    ExitKind::SelfDestruct => "selfdestruct",
                    ExitKind::EndOfCode => unreachable!(),
                };
                let args = values
                    .iter()
                    .map(|v| expression(ir, *v))
                    .collect::<Vec<_>>()
                    .join(", ");
                indent(out, depth);
                let _ = writeln!(out, "evm.{primitive}({args});");
            }
        }
        Terminator::Trap { reason } => {
            indent(out, depth);
            if let Some(text) = crate::render_explicit_invalid(block) {
                out.push_str(text);
            } else {
                let _ = write!(out, "trap({reason:?});");
            }
            if let Some(op) = block.operations.last() {
                let _ = write!(out, " // fault op{}", op.id.0);
            }
            out.push('\n');
        }
        Terminator::Pending => {
            indent(out, depth);
            let _ = writeln!(out, "partial_recovery(b{});", block.id.0);
        }
        Terminator::Fallthrough { edge } => edge_control(out, *edge, ir, depth, dispatch),
        Terminator::Jump {
            target,
            edges,
            unresolved,
            ..
        } => jump_control(
            out,
            block,
            *target,
            (edges, *unresolved),
            ir,
            depth,
            dispatch,
        ),
        Terminator::Branch {
            condition,
            target,
            then_edges,
            else_edge,
            unresolved,
            ..
        } => {
            indent(out, depth);
            let condition = ir
                .lifted_block(block.id)
                .and_then(|b| b.condition)
                .map(|c| ir.high_expression(c))
                .unwrap_or_else(|| format!("{} != 0", expression(ir, *condition)));
            let _ = writeln!(out, "if ({condition}) {{");
            jump_control(
                out,
                block,
                *target,
                (then_edges, *unresolved),
                ir,
                depth + 1,
                dispatch,
            );
            indent(out, depth);
            out.push_str("} else {\n");
            if let Some(edge) = else_edge {
                edge_control(out, *edge, ir, depth + 1, dispatch);
            } else {
                indent(out, depth + 1);
                out.push_str("stop(); // end of runtime\n");
            }
            indent(out, depth);
            out.push_str("}\n");
        }
    }
}
