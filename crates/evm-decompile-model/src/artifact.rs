//! Immutable stages, complete occurrence origins and transactional adoption.

use crate::{
    ArtifactId, Block, Config, DispatchTransition, Edge, EntityId, EntityRef, Input, Ir, Operation,
    SourceSpan, StageId, StructuredKind, StructuredNode, Value,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Overall result; structural strategy does not determine recovery completeness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Completion {
    /// All local recovery obligations and adopted checks completed.
    Complete,
    /// An explicit recovery or transformation gap remains.
    Partial,
    /// The operation owner requested cancellation.
    Cancelled,
    /// A configured resource bound refused more work.
    Limited,
    /// Input or internal validation failed.
    Failed,
}
/// Independently inspectable immutable phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKind {
    /// Original fork-aware instruction decoding.
    Decoded,
    /// Stable local semantic recovery.
    Baseline,
    /// Validated pure simplification.
    Simplified,
    /// Control normalization and optional node splitting.
    ControlFlow,
    /// Executable structured syntax.
    Structured,
    /// Certified typed high-level semantic expressions and logical bindings.
    Lifted,
}
strict_record! {
/// One owned historical snapshot. Failed candidates never replace current.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage {
    /// Stable artifact-local stage ID.
    pub id: StageId,
    /// Prior adopted stage, if present.
    pub parent: Option<StageId>,
    /// Phase boundary.
    pub kind: StageKind,
    /// Complete semantic representation at this boundary.
    pub ir: Ir,
    /// Actual invariant-check results.
    pub validation: Validation,
}
}
/// Whether advertised invariant checks were executed and passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationStatus {
    /// All advertised checks executed successfully.
    Passed,
    /// Input or internal validation failed.
    Failed,
    /// Checks were interrupted or not executed.
    NotRun,
}
strict_record! {
/// An individual executable invariant check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationCheck {
    /// Stable check name.
    pub name: String,
    /// Actual predicate result.
    pub passed: bool,
    /// Concrete explanation or failure context.
    pub message: String,
}
}
strict_record! {
/// Validation is evidence about specified invariants, not a universal proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Validation {
    /// Aggregate result.
    pub status: ValidationStatus,
    /// Checks run at this snapshot.
    pub checks: Vec<ValidationCheck>,
}
}
/// Diagnostic severity, independent of partial recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Informational observation.
    Info,
    /// Partial coverage or refusal details.
    Warning,
    /// Invalid input or representation.
    Error,
}
/// Stable diagnostic classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticCode {
    /// Input decoding failed.
    Decode,
    /// An indirect target or frontier remains unresolved.
    UnknownJump,
    /// A known target exceptionally halts.
    InvalidJump,
    /// An instruction lacks required operands.
    StackUnderflow,
    /// An instruction exceeds the EVM stack bound.
    StackOverflow,
    /// Incompatible stack contexts require separate coverage.
    StackHeightMismatch,
    /// A configured resource bound refused work.
    Limit,
    /// An optional representation optimization was skipped; validated coverage is retained.
    OptimizationRefused,
    /// The operation owner requested cancellation.
    Cancelled,
    /// A representation invariant failed.
    Validation,
    /// The requested operation is unsupported.
    Unsupported,
}
strict_record! {
/// Located, machine-inspectable explanation retained on partial results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// Severity for presentation.
    pub severity: Severity,
    /// Typed reason.
    pub code: DiagnosticCode,
    /// Relevant immutable stage.
    pub stage: Option<StageId>,
    /// Relevant entity, if known.
    pub entity: Option<EntityId>,
    /// Original instruction span, never a fabricated PC.
    pub source: Option<SourceSpan>,
    /// Human-readable details.
    pub message: String,
}
}
strict_record! {
/// One real entity copy, with independent IDs for operations/results/edges too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloneRelation {
    /// Original occurrence.
    pub original: EntityRef,
    /// New copied occurrence.
    pub copy: EntityRef,
}
}
strict_record! {
/// A control-flow redirection, including the old and new destinations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeRedirect {
    /// Identity of the changed edge.
    pub edge: EntityId,
    /// Previous target.
    pub before: EntityId,
    /// New target.
    pub after: EntityId,
}
}
strict_record! {
/// Complete record of a phase rewrite and its validation outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransformEvent {
    /// Artifact-local event identity.
    pub id: u64,
    /// Previous adopted snapshot.
    pub from_stage: Option<StageId>,
    /// Candidate snapshot, including failed candidates.
    pub to_stage: StageId,
    /// Machine-stable rule name.
    pub rule: String,
    /// Why this rewrite was introduced.
    pub reason: String,
    /// Consumed/consulted prior occurrences.
    pub inputs: Vec<EntityRef>,
    /// Produced candidate occurrences.
    pub outputs: Vec<EntityRef>,
    /// Independently allocated entities.
    pub created: Vec<EntityId>,
    /// Removed entities; their historical origins remain inspectable.
    pub deleted: Vec<EntityId>,
    /// Actual copies across the stage boundary.
    pub clones: Vec<CloneRelation>,
    /// All redirected retained edges.
    pub redirects: Vec<EdgeRedirect>,
    /// Candidate validation, including non-adoption on failure.
    pub validation: Validation,
}
}
strict_record! {
/// One entity occurrence's ancestry, materialized by core at transformation time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    /// Entity occurrence.
    pub entity: EntityRef,
    /// Original spans reached by this occurrence's ancestry.
    pub source: Vec<SourceSpan>,
    /// Prior immutable occurrences; no synthetic PC is invented.
    pub parents: Vec<EntityRef>,
    /// Responsible event.
    pub introduced_by: u64,
    /// Specific introduction or carry-forward rule.
    pub reason: String,
}
}
strict_record! {
/// Materialized bidirectional ancestry database; helpers never parse text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceMappings {
    /// Origins for every retained historical occurrence.
    pub origins: Vec<Origin>,
}
}
strict_record! {
/// Differences of actual entities, not rendered strings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StageDiff {
    /// IDs newly introduced.
    pub added: Vec<EntityId>,
    /// IDs absent from the candidate.
    pub removed: Vec<EntityId>,
    /// Retained IDs whose typed contents changed.
    pub changed: Vec<EntityId>,
}
}
strict_record! {
/// Work and final retained sizes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Statistics {
    /// Successful logical-work reservation.
    pub work: u64,
    /// Number of stable block transfer evaluations.
    pub evaluations: u64,
    /// Retained blocks in current IR.
    pub blocks: u64,
    /// Retained instructions in current IR.
    pub operations: u64,
    /// Retained value identities.
    pub values: u64,
    /// Retained known edges.
    pub edges: u64,
    /// Real copied blocks, excluding synthetic dispatcher controls.
    pub cloned_blocks: u64,
    /// Retained history entities, references and provenance payload units.
    pub history_entities: u64,
}
}
strict_record! {
/// Complete offline result, including interrupted and failed attempts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    /// Wire schema version.
    pub schema_version: u32,
    /// Bytecode, fork, configuration and schema identity namespace.
    pub id: ArtifactId,
    /// Captured original input.
    pub input: Input,
    /// Captured frozen configuration.
    pub config: Config,
    /// Recovery and transformation outcome.
    pub completion: Completion,
    /// All diagnosed partial paths/refusals.
    pub diagnostics: Vec<Diagnostic>,
    /// Owned immutable historical stages.
    pub stages: Vec<Stage>,
    /// Complete transformation history.
    pub events: Vec<TransformEvent>,
    /// Core-owned forward/reverse origins.
    pub mappings: SourceMappings,
    /// Last validated adopted stage.
    pub current_stage: Option<StageId>,
    /// Actual paid work and retained sizes.
    pub statistics: Statistics,
    /// Source-scoped structural choices retained by a verified publication.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub readability: Vec<crate::RegionDecision> = Vec::new(),
}
}
impl Artifact {
    /// Lightweight version admission. Full source/proof certification belongs
    /// to core; older advertised schemas cannot opt in to newer semantic fields.
    pub fn admits_schema(&self) -> bool {
        if self.stages.iter().any(|stage| {
            stage.ir.blocks.iter().any(|block| {
                matches!(
                    block.terminator,
                    crate::Terminator::Jump {
                        invalid_fallback: true,
                        unresolved,
                        ..
                    } | crate::Terminator::Branch {
                        invalid_fallback: true,
                        unresolved,
                        ..
                    } if unresolved || self.schema_version < 13
                )
            })
        }) {
            return false;
        }
        if self.schema_version < 12
            && self.stages.iter().any(|s| {
                s.ir.lifted
                    .as_ref()
                    .is_some_and(|p| p.constructions.iter().any(|c| !c.kind.is_constructor()))
            })
        {
            return false;
        }
        if self.schema_version < 11
            && self.stages.iter().any(|stage| {
                stage.ir.lifted.as_ref().is_some_and(|p| {
                    !p.revert_data.is_empty()
                        || p.failures
                            .iter()
                            .any(|f| matches!(f.payload, crate::LiftedGuardPayload::Data(_)))
                        || p.controls
                            .iter()
                            .filter_map(|c| c.guard.as_ref())
                            .any(|g| matches!(g.payload, crate::LiftedGuardPayload::Data(_)))
                })
            })
        {
            return false;
        }
        let has_code_source = self.stages.iter().any(|s| {
            s.ir.runtime_bytecode.is_some()
                || s.ir
                    .lifted
                    .as_ref()
                    .is_some_and(|p| p.reverts.iter().any(|r| r.code_hash.is_some()))
                || s.ir
                    .lifted
                    .as_ref()
                    .is_some_and(|p| p.revert_data.iter().any(|r| r.code_hash.is_some()))
        });
        if self.schema_version < 10 && has_code_source {
            return false;
        }
        let code_hash =
            has_code_source.then(|| alloy_primitives::keccak256(&self.input.runtime_bytecode));
        if self.stages.iter().any(|s| {
            !s.ir.has_valid_execution_scope()
                || s.ir.runtime_bytecode.as_ref().is_some_and(|code| {
                    code.len() != s.ir.bytecode_len || *code != self.input.runtime_bytecode
                })
                || s.ir.execution_domain != self.config.execution_domain
                || s.ir
                    .execution_fork
                    .is_some_and(|fork| fork != self.input.fork)
                || s.ir.lifted.as_ref().is_some_and(|p| {
                    p.reverts.iter().any(|r| {
                        r.execution_domain != s.ir.execution_domain
                            || r.execution_fork != s.ir.execution_fork
                            || r.code_hash.is_some_and(|hash| {
                                s.ir.runtime_bytecode.is_none() || Some(hash) != code_hash
                            })
                    }) || p.revert_data.iter().any(|r| {
                        r.execution_domain != s.ir.execution_domain
                            || r.execution_fork != s.ir.execution_fork
                            || r.code_hash.is_some_and(|hash| {
                                s.ir.runtime_bytecode.is_none() || Some(hash) != code_hash
                            })
                    })
                })
        }) {
            return false;
        }
        if self.schema_version < 8 && !self.config.execution_domain.is_generic() {
            return false;
        }
        if self.schema_version < 7
            && (!self.config.readability.is_default() || !self.readability.is_empty())
        {
            return false;
        }
        if self
            .readability
            .iter()
            .any(|decision| !decision.reason.admits_schema(self.schema_version))
        {
            return false;
        }
        match self.schema_version {
            crate::SCHEMA_VERSION => true,
            12 => true,
            11 => true,
            10 => true,
            9 => true,
            8 => true,
            7 => true,
            6 => true,
            5 => self.stages.iter().all(|s| {
                s.ir.lifted
                    .as_ref()
                    .is_none_or(|p| p.procedures.iter().all(|p| p.kind.is_legacy()))
            }),
            4 => self
                .stages
                .iter()
                .all(|s| s.ir.lifted.as_ref().is_none_or(|p| !p.has_procedures())),
            3 => self.stages.iter().all(|s| {
                s.ir.lifted
                    .as_ref()
                    .is_none_or(|p| !p.has_payloads() && !p.has_procedures())
            }),
            2 => self.stages.iter().all(|s| {
                s.ir.lifted
                    .as_ref()
                    .is_none_or(|p| !p.has_guards() && !p.has_payloads() && !p.has_procedures())
            }),
            1 => self
                .stages
                .iter()
                .all(|s| s.kind != StageKind::Lifted && s.ir.lifted.is_none()),
            _ => false,
        }
    }
    /// Retrieve a historical snapshot.
    pub fn stage(&self, id: StageId) -> Option<&Stage> {
        self.stages.iter().find(|s| s.id == id)
    }
    /// Last validated snapshot, which survives later transform failures.
    pub fn current(&self) -> Option<&Stage> {
        self.current_stage.and_then(|id| self.stage(id))
    }
    /// Trace a stage entity to exact original spans and parents.
    pub fn origin(&self, entity: EntityRef) -> Option<&Origin> {
        self.mappings.origins.iter().find(|o| o.entity == entity)
    }
    /// Every occurrence derived from an original PC, including copied entities.
    pub fn descendants(&self, source_pc: usize) -> Vec<EntityRef> {
        self.mappings
            .origins
            .iter()
            .filter(|o| {
                o.source
                    .iter()
                    .any(|s| s.pc <= source_pc && source_pc < s.end_pc)
            })
            .map(|o| o.entity)
            .collect()
    }
    /// All later occurrences transitively descended from an entity occurrence.
    pub fn derived_from(&self, original: EntityRef) -> Vec<EntityRef> {
        let mut found = BTreeSet::from([original]);
        for origin in &self.mappings.origins {
            if origin.parents.iter().any(|p| found.contains(p)) {
                found.insert(origin.entity);
            }
        }
        found.remove(&original);
        found.into_iter().collect()
    }
    /// Compare typed snapshots before and after a transformation.
    pub fn diff(&self, before: StageId, after: StageId) -> Option<StageDiff> {
        Some(diff_ir(&self.stage(before)?.ir, &self.stage(after)?.ir))
    }
}

#[derive(PartialEq, Eq)]
#[doc(hidden)]
pub enum Record<'a> {
    Block(&'a Block),
    Operation(&'a Operation),
    Value(&'a Value),
    Edge(&'a Edge),
    Node(&'a StructuredNode),
    Transition(&'a DispatchTransition),
    LiftedExpression(&'a crate::LiftedExpression),
    LiftedBlock(&'a crate::LiftedBlock),
    LiftedStatement(&'a crate::LiftedStatement),
    LiftedTransfer(&'a crate::LiftedTransfer),
    LiftedControl(&'a crate::LiftedControl),
    LiftedPayload(&'a crate::LiftedErrorPayload),
    LiftedRevert(&'a crate::LiftedRevert),
    LiftedRevertData(&'a crate::LiftedRevertData),
    LiftedConstruction(&'a crate::LiftedConstruction),
    SharedProcedure(&'a crate::SharedProcedure),
    SharedInvocation(&'a crate::SharedInvocation),
}
#[doc(hidden)]
pub fn records(ir: &Ir) -> BTreeMap<EntityId, Record<'_>> {
    let mut map = BTreeMap::new();
    for b in &ir.blocks {
        map.insert(b.id, Record::Block(b));
        for o in &b.operations {
            map.insert(o.id, Record::Operation(o));
        }
    }
    for v in &ir.values {
        map.insert(v.id, Record::Value(v));
    }
    for e in &ir.edges {
        map.insert(e.id, Record::Edge(e));
    }
    if let Some(s) = &ir.structured {
        node_records(&s.root, &mut map);
    }
    if let Some(lifted) = &ir.lifted {
        for expression in &lifted.expressions {
            map.insert(expression.id, Record::LiftedExpression(expression));
        }
        for block in &lifted.blocks {
            map.insert(block.id, Record::LiftedBlock(block));
            for statement in &block.statements {
                map.insert(statement.id, Record::LiftedStatement(statement));
            }
        }
        for transfer in &lifted.transfers {
            map.insert(transfer.id, Record::LiftedTransfer(transfer));
        }
        for payload in &lifted.payloads {
            map.insert(payload.id, Record::LiftedPayload(payload));
        }
        for revert in &lifted.reverts {
            map.insert(revert.id, Record::LiftedRevert(revert));
        }
        for data in &lifted.revert_data {
            map.insert(data.id, Record::LiftedRevertData(data));
        }
        for construction in &lifted.constructions {
            map.insert(construction.id, Record::LiftedConstruction(construction));
        }
        for p in &lifted.procedures {
            map.insert(p.id, Record::SharedProcedure(p));
        }
        for i in &lifted.invocations {
            map.insert(i.id, Record::SharedInvocation(i));
        }
        for control in &lifted.controls {
            map.insert(control.id, Record::LiftedControl(control));
        }
    }
    map
}
fn node_records<'a>(node: &'a StructuredNode, map: &mut BTreeMap<EntityId, Record<'a>>) {
    map.insert(node.id, Record::Node(node));
    match &node.kind {
        StructuredKind::Sequence(nodes) => {
            for n in nodes {
                node_records(n, map);
            }
        }
        StructuredKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            node_records(then_branch, map);
            node_records(else_branch, map);
        }
        StructuredKind::While { header, body, .. } => {
            node_records(header, map);
            node_records(body, map);
        }
        StructuredKind::Indirect { arms, .. } => {
            for a in arms {
                node_records(&a.body, map);
            }
        }
        StructuredKind::Dispatcher { cases, .. } => {
            for c in cases {
                for t in &c.transitions {
                    map.insert(t.id, Record::Transition(t));
                }
            }
        }
        _ => {}
    }
}
#[doc(hidden)]
pub fn diff_ir(old: &Ir, new: &Ir) -> StageDiff {
    IndexedRecords::new(new).diff_from(&IndexedRecords::new(old))
}

/// Borrowed, ordered records of one immutable IR. Stage publication uses the
/// same index for the diff, origins and occurrence validation.
#[doc(hidden)]
pub struct IndexedRecords<'a> {
    ir: &'a Ir,
    pub by_id: BTreeMap<EntityId, Record<'a>>,
}
impl<'a> IndexedRecords<'a> {
    pub fn new(ir: &'a Ir) -> Self {
        Self {
            ir,
            by_id: records(ir),
        }
    }
    pub fn diff_from(&self, before: &Self) -> StageDiff {
        let (old, new) = (before.ir, self.ir);
        // Shared facts have no duplicate record identity. Attribute fact changes to
        // their existing high block entity so stage diffs still expose metadata
        // changes without inventing a second occurrence for the source block.
        let old_facts: BTreeMap<_, _> = old
            .lifted
            .iter()
            .flat_map(|p| &p.failures)
            .map(|f| (f.block, (f.rank, f.payload)))
            .collect();
        let new_facts: BTreeMap<_, _> = new
            .lifted
            .iter()
            .flat_map(|p| &p.failures)
            .map(|f| (f.block, (f.rank, f.payload)))
            .collect();
        let fact_changes: BTreeSet<_> = new
            .lifted
            .iter()
            .flat_map(|p| &p.blocks)
            .filter(|b| old_facts.get(&b.block) != new_facts.get(&b.block))
            .map(|b| b.id)
            .collect();
        let mut old = before.by_id.iter().peekable();
        let mut new = self.by_id.iter().peekable();
        let mut diff = StageDiff::default();
        while let (Some(&(old_id, old_record)), Some(&(new_id, new_record))) =
            (old.peek(), new.peek())
        {
            match old_id.cmp(new_id) {
                std::cmp::Ordering::Less => {
                    diff.removed.push(*old_id);
                    old.next();
                }
                std::cmp::Ordering::Greater => {
                    diff.added.push(*new_id);
                    new.next();
                }
                std::cmp::Ordering::Equal => {
                    if old_record != new_record || fact_changes.contains(new_id) {
                        diff.changed.push(*new_id);
                    }
                    old.next();
                    new.next();
                }
            }
        }
        diff.removed.extend(old.map(|(id, _)| *id));
        diff.added.extend(new.map(|(id, _)| *id));
        diff
    }
}
