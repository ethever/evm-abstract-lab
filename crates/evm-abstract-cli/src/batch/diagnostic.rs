//! Compress repeated occurrences while retaining a representative for each
//! distinct diagnostic code and failed validation predicate.
use evm_corpus_runner::worker::{Metrics, Outcome, Protocol};
use evm_decompile::{
    Artifact, Cancellation, Completion, Config, Diagnostic, Input, StageKind, TextExportStatus,
    ValidationStatus, decompile_with_cancel, export_text,
};
use serde_json::{Value, json};

pub(super) enum Assessment {
    Rendered { target_gap: Option<Value> },
    Failed(Value),
}

impl Assessment {
    pub(super) fn outcome(self, protocol: Protocol) -> Outcome {
        match self {
            Self::Failed(reason) => Outcome::Failed(reason),
            Self::Rendered { target_gap } => match protocol {
                Protocol::V1 => {
                    target_gap.map_or_else(|| Outcome::Completed(Metrics::new()), Outcome::Failed)
                }
                Protocol::V2 => {
                    let exact = target_gap.is_none();
                    let mut metrics = Metrics::from([
                        ("rendered_contracts".into(), 1),
                        ("exact_target_contracts".into(), u64::from(exact)),
                        ("unproved_target_contracts".into(), u64::from(!exact)),
                    ]);
                    if let Some(gap) = target_gap {
                        let kind = gap["kind"].as_str().expect("typed target proof reason");
                        metrics.insert(format!("{kind}_contracts"), 1);
                    }
                    Outcome::Completed(metrics)
                }
            },
        }
    }
}

pub(super) fn assess(input: &Input, config: &Config) -> Assessment {
    let cancel = Cancellation::default();
    let artifact = decompile_with_cancel(input, config, &cancel);
    let stage = artifact.current();
    let kind = match artifact.completion {
        Completion::Complete
            if stage.is_some_and(|s| {
                s.kind == StageKind::Lifted
                    && s.ir.lifted.is_some()
                    && s.validation.status == ValidationStatus::Passed
            }) =>
        {
            let text_status = export_text(&artifact, &cancel).status;
            match text_status {
                TextExportStatus::Complete => {
                    return Assessment::Rendered {
                        target_gap: crate::decompile::batch_target_failure(&artifact),
                    };
                }
                TextExportStatus::Limited => "text_export_limited",
                TextExportStatus::Cancelled => "text_export_cancelled",
            }
        }
        Completion::Complete => "missing_lifted",
        Completion::Partial => "partial",
        Completion::Cancelled => "cancelled",
        Completion::Limited => "limited",
        Completion::Failed => "failed",
    };
    Assessment::Failed(reason(&artifact, kind))
}

fn clipped(text: &str) -> (&str, bool) {
    let size = text.floor_char_boundary(text.len().min(1024));
    (&text[..size], size < text.len())
}

fn reason(artifact: &Artifact, kind: &str) -> Value {
    // Always preserve examples for every diagnostic code. Validation and limit
    // diagnostics can carry several different messages under the same code.
    const PER_CODE: usize = 4;
    let mut samples: Vec<(&Diagnostic, u64)> = Vec::new();
    let mut unreported = 0u64;
    for d in &artifact.diagnostics {
        let mut same_code = 0;
        let found = samples.iter_mut().find(|(example, _)| {
            if example.code != d.code {
                return false;
            }
            same_code += 1;
            example.message == d.message
        });
        if let Some((_, occurrences)) = found {
            *occurrences += 1;
        } else if same_code < PER_CODE {
            samples.push((d, 1));
        } else {
            unreported += 1;
        }
    }
    let diagnostics: Vec<_> = samples
        .into_iter()
        .map(|(d, occurrences)| {
            let (message, truncated) = clipped(&d.message);
            json!({
                "code": d.code, "occurrences": occurrences, "severity": d.severity,
                "stage_id": d.stage, "entity": d.entity, "source": d.source,
                "message": message, "message_truncated": truncated,
            })
        })
        .collect();
    let mut checks = Vec::new();
    let mut checks_omitted = 0u64;
    for stage in &artifact.stages {
        for check in stage.validation.checks.iter().filter(|check| !check.passed) {
            if checks.len() == 64 {
                checks_omitted += 1;
                continue;
            }
            let (message, truncated) = clipped(&check.message);
            checks.push(json!({
                "stage": stage.kind, "stage_id": stage.id, "check": check.name,
                "message": message, "message_truncated": truncated,
            }));
        }
    }
    json!({
        "kind": kind, "completion": artifact.completion, "current_stage": artifact.current().map(|s| s.kind),
        "diagnostics": diagnostics, "diagnostic_occurrences_omitted": unreported,
        "failed_validation": checks, "failed_checks_omitted": checks_omitted,
        "text_export": kind.strip_prefix("text_export_"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm_decompile::Fork;

    #[test]
    fn complete_pipeline_without_a_reachable_target_witness_is_a_batch_failure() {
        // CALLVALUE branches to PC 5; the default zero-value transaction only follows the fallthrough.
        let code = vec![0x34, 0x60, 0x05, 0x57, 0x00, 0x5b, 0x00];
        let input = Input::new(code, Fork::Osaka);
        let Outcome::Failed(reason) = assess(&input, &Config::default()).outcome(Protocol::V1)
        else {
            panic!("strict audit accepted an unwitnessed target")
        };
        assert_eq!(reason["kind"], "missing_reachability_witness");
        assert_eq!(reason["missing_target_pc"], 5);
        let Outcome::Completed(metrics) = assess(&input, &Config::default()).outcome(Protocol::V2)
        else {
            panic!("the complete text export should have a quality observation")
        };
        assert_eq!(metrics["unproved_target_contracts"], 1);
    }

    #[test]
    fn complete_text_is_discarded_and_partial_retains_location() {
        let config = Config::default();
        assert!(matches!(
            assess(&Input::new(vec![0x00], Fork::Osaka), &config),
            Assessment::Rendered { target_gap: None }
        ));
        // JUMP to CALLDATALOAD(0) has an unresolved destination.
        let input = Input::new(vec![0x5f, 0x35, 0x56, 0x5b, 0], Fork::Osaka);
        let Assessment::Failed(reason) = assess(&input, &config) else {
            panic!("expected a partial product")
        };
        assert_eq!(reason["kind"], "partial");
        assert!(
            reason["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| { d["code"] == "unknown_jump" && d["source"]["pc"].is_number() })
        );
    }
}
