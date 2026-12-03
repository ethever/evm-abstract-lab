//! Certification checks the typed semantic projection against its raw witness.
use super::{Kind, Projection, project_with_source_facts, remap_program};
use crate::{Cancellation, ValidationCheck};
use crate::{EntityId, Ir};

pub(crate) fn certify(ir: &Ir, cancel: &Cancellation) -> ValidationCheck {
    let fail = |message: String| ValidationCheck {
        name: "lifted_semantic_projection".to_owned(),
        passed: false,
        message,
    };
    let Some(program) = &ir.lifted else {
        return fail("Lifted stage has no semantic projection".to_owned());
    };
    if ir.structured.is_none() {
        return fail("Lifted stage has no source structured topology".to_owned());
    }
    if let Err(error) = program.validate() {
        return fail(error.to_string());
    }
    let Some(facts) = super::payloads::SourceFacts::new(ir, &mut |_| !cancel.is_cancelled()) else {
        return fail("source-memory relation replay cancelled or refused".to_owned());
    };
    if super::payloads::verify_with_source_facts(
        ir,
        program,
        &mut |_| !cancel.is_cancelled(),
        Some(&facts),
    ) != Some(true)
    {
        return fail(
            "code/memory payload, byte replay or lazy construction certificate failed".to_owned(),
        );
    }
    if super::guards::verify(ir, program, &mut |_| !cancel.is_cancelled()) != Some(true) {
        return fail(
            "exact-payload failure rank, source route or fallthrough certificate failed".to_owned(),
        );
    }
    // Rebuild the scoped normal form from primitive definitions. Only arena IDs
    // are alpha-renamed; source references, operand order and every semantic
    // record remain in the comparison. This checks reconstruction of the same
    // normal form and joint parameter/edge projection, not an independent proof
    // of the rewrite algebra. Rule equivalences and differential high-expression
    // tests supply that separate semantic evidence.
    let Some(expected) = project_with_source_facts(ir, |_| !cancel.is_cancelled(), Some(&facts))
    else {
        return fail(
            "projection certification cancelled or witness operands unavailable".to_owned(),
        );
    };
    // Unlike normal-form equality, these assertions inspect actual leaf
    // bindings and primitive positions. Model-level arena scope alone cannot
    // prove that a foreign raw definition exists at the consumer's entry, or
    // that an inlined pure result has a retained materialization.
    if expected
        .proof
        .check_program(ir, program, &mut |_| !cancel.is_cancelled())
        != Some(true)
    {
        return fail(
            "raw semantic binding, primitive order or entry availability proof failed".to_owned(),
        );
    }
    let mut canonical = program.clone();
    canonical.procedures.clear();
    canonical.invocations.clear();
    let ids = canonical
        .entity_ids()
        .enumerate()
        .map(|(i, id)| (id, EntityId(i as u64 + 1)))
        .collect();
    remap_program(&mut canonical, &ids);
    // Candidate selection is intentionally excluded from base normal-form
    // reconstruction; direct sharing admission follows this base proof.
    canonical.procedures.clear();
    canonical.invocations.clear();
    let mut expected_program = expected.program;
    expected_program.procedures.clear();
    expected_program.invocations.clear();
    if canonical != expected_program || cancel.is_cancelled() {
        return fail(
            "semantic projection differs from the certified normal form of its primitive witness"
                .to_owned(),
        );
    }
    // Sharing composes with the already checked base, guard and byte proofs.
    // This validates supplied source maps directly, without rediscovery.
    if let Err(error) = program.validate_shared_sources(ir, |_| !cancel.is_cancelled()) {
        return fail(error.to_string());
    }
    let passed = !cancel.is_cancelled();
    ValidationCheck { name: "lifted_semantic_projection".to_owned(), passed,
        message: if passed { "checked typed scoped normal forms, anchored identity-copy equations, strict raw entry availability, retained primitive bindings, simultaneous live transfers, independent constant and symbolic byte replay, versioned source slices and exact-payload rank/source/fallthrough certificates against raw witness" } else { "semantic projection differs from the certified normal form of its primitive witness" }.to_owned() }
}

/// Publication has no independent wire proof record: validate these direct
/// source correspondences before passing parents to Builder's occurrence checks.
/// Keep ancestry local to a retained transfer rather than expanding alias chains.
pub(super) fn source_correspondences(
    projection: &Projection<'_>,
    ir: &Ir,
    pay: &mut impl FnMut(usize) -> bool,
) -> Option<bool> {
    for expression in &projection.program.expressions {
        if !pay(1) {
            return None;
        }
        if let Kind::Value(value) = expression.kind
            && !projection
                .parents
                .get(&expression.id)
                .is_some_and(|parents| parents.contains(&value))
        {
            return Some(false);
        }
    }
    for (transfer, edge) in projection.program.transfers.iter().zip(&ir.edges) {
        if !pay(edge.arguments.len().saturating_add(1)) {
            return None;
        }
        let parents = projection.parents.get(&transfer.id)?;
        if !parents.contains(&edge.id) {
            return Some(false);
        }
        let target = &ir.blocks[projection.proof.blocks[&edge.to]];
        for (parameter, argument) in target.parameters.iter().zip(&edge.arguments) {
            if projection.proof.aliases.contains_key(parameter)
                && (!parents.contains(parameter)
                    || !parents.contains(argument)
                    || !parents.contains(&projection.proof.canonical(*parameter)))
            {
                return Some(false);
            }
        }
    }
    for data in &projection.program.revert_data {
        if !pay(data.source_references().count().saturating_add(1)) {
            return None;
        }
        let parents = projection.parents.get(&data.id)?;
        if !data.source_references().all(|id| parents.contains(&id)) {
            return Some(false);
        }
    }
    for control in &projection.program.controls {
        if let Some(guard) = &control.guard {
            if !pay(8) {
                return None;
            }
            let parents = projection.parents.get(&control.id)?;
            if !guard.source_references().all(|id| parents.contains(&id)) {
                return Some(false);
            }
        }
    }
    Some(true)
}
