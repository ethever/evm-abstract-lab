//! Thin CLI adapter for the independent local decompiler library.

mod target_proof;
use crate::{Input, error::CliError};
pub(crate) use target_proof::batch_target_failure;
#[derive(Clone, Copy, ValueEnum)]
enum DecompileFormat {
    Text,
    Json,
    TargetProof,
}
use clap::{Args, ValueEnum};
use evm_abstract::analysis::control::Control;

#[derive(Clone, Copy, ValueEnum)]
enum ReadingProfile {
    Balanced,
    Linear,
    Compact,
}

#[derive(Clone, Copy, ValueEnum)]
enum Procedures {
    Auto,
    Inline,
    Shared,
}

#[derive(Clone, Copy, Default, ValueEnum)]
enum Strategy {
    #[default]
    Dispatcher,
    CodeDuplication,
}

#[derive(Clone, Copy, Default, ValueEnum)]
enum ExecutionDomain {
    #[default]
    Generic,
    EthereumTransactions,
}

#[derive(Args)]
pub(crate) struct DecompileArgs {
    #[command(flatten)]
    input: Input,
    /// Text renders structured code; JSON retains IR; target-proof audits exact jump destinations with REVM.
    #[arg(long, value_enum, default_value = "text")]
    format: DecompileFormat,
    /// JSON cases for target-proof: calldata (hex), caller, and optional transaction value.
    #[arg(long, value_name = "FILE")]
    target_witnesses: Option<std::path::PathBuf>,
    /// Strategy for known irreducible control flow, independent of unknown jumps.
    #[arg(long, value_enum, default_value = "dispatcher")]
    strategy: Strategy,
    /// Executions covered by the analysis. Ethereum transactions assumes valid
    /// included transactions and their descendant contract calls.
    #[arg(long, value_enum, default_value = "generic")]
    execution_domain: ExecutionDomain,
    /// Reading priorities for verified structure choices.
    #[arg(long, value_enum)]
    readability: Option<ReadingProfile>,
    /// Optional source-certified procedure extraction.
    #[arg(long, value_enum)]
    procedures: Option<Procedures>,
    /// JSON reading preferences, including source-bound region overrides.
    #[arg(long)]
    readability_config: Option<std::path::PathBuf>,
    /// Cumulative recovery and transformation work.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_work)]
    max_work: u64,
    /// Maximum input code bytes, checked before local recovery.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_bytecode_bytes)]
    max_bytecode_bytes: u64,
    /// Maximum local recovery blocks, including distinct stack contexts.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_blocks)]
    max_blocks: u64,
    /// Maximum instruction operations retained in one stage.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_operations)]
    max_operations: u64,
    /// Maximum SSA word/effect definitions.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_values)]
    max_values: u64,
    /// Maximum local block evaluations before retaining an incomplete result.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_iterations)]
    max_iterations: u64,
    /// Finite candidate capacity; exceeding it produces an unknown fact.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_constant_set)]
    max_constants: u64,
    /// Maximum blocks introduced by the code-duplication strategy.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_cloned_blocks)]
    max_cloned_blocks: u64,
    /// Maximum recursive structured-region depth.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_structuring_depth)]
    max_structuring_depth: u64,
    /// Maximum entity occurrences retained across immutable history stages.
    #[arg(long, default_value_t = evm_decompile::Limits::default().max_history_entities)]
    max_history_entities: u64,
}

pub(crate) fn run(args: DecompileArgs, control: &Control) -> Result<(String, bool), CliError> {
    if args.target_witnesses.is_some() && !matches!(args.format, DecompileFormat::TargetProof) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "--target-witnesses requires --format target-proof",
        )
        .into());
    }
    let (text, fork) = args.input.load_text()?;
    let input = evm_decompile::Input::new(evm_bytecode::parse_hex(&text)?, fork);
    let mut readability = if let Some(path) = &args.readability_config {
        serde_json::from_slice::<evm_decompile::ReadabilityConfig>(&std::fs::read(path)?)?
    } else {
        evm_decompile::ReadabilityConfig::default()
    };
    if let Some(profile) = args.readability {
        readability.profile = match profile {
            ReadingProfile::Balanced => evm_decompile::ReadabilityProfile::Balanced,
            ReadingProfile::Linear => evm_decompile::ReadabilityProfile::Linear,
            ReadingProfile::Compact => evm_decompile::ReadabilityProfile::Compact,
        };
    }
    if let Some(procedures) = args.procedures {
        readability.procedures = match procedures {
            Procedures::Auto => evm_decompile::ProcedurePreference::Auto,
            Procedures::Inline => evm_decompile::ProcedurePreference::Inline,
            Procedures::Shared => evm_decompile::ProcedurePreference::Shared,
        };
    }
    let config = evm_decompile::Config {
        execution_domain: match args.execution_domain {
            ExecutionDomain::Generic => evm_decompile::ExecutionDomain::Generic,
            ExecutionDomain::EthereumTransactions => {
                evm_decompile::ExecutionDomain::EthereumTransactions
            }
        },
        readability,
        strategy: match args.strategy {
            Strategy::Dispatcher => evm_decompile::Strategy::Dispatcher,
            Strategy::CodeDuplication => evm_decompile::Strategy::CodeDuplication,
        },
        limits: evm_decompile::Limits {
            max_bytecode_bytes: args.max_bytecode_bytes,
            max_blocks: args.max_blocks,
            max_operations: args.max_operations,
            max_values: args.max_values,
            max_work: args.max_work,
            max_iterations: args.max_iterations,
            max_constant_set: args.max_constants,
            max_cloned_blocks: args.max_cloned_blocks,
            max_structuring_depth: args.max_structuring_depth,
            max_history_entities: args.max_history_entities,
        },
    };
    let artifact = evm_decompile::decompile_with_cancel(&input, &config, control.cancellation());
    let complete = artifact.completion == evm_decompile::Completion::Complete;
    let (output, exported) = match args.format {
        DecompileFormat::Text => {
            let export = evm_decompile::export_text(&artifact, control.cancellation());
            (
                export.text,
                export.status == evm_decompile::TextExportStatus::Complete,
            )
        }
        DecompileFormat::Json => (serde_json::to_string_pretty(&artifact)?, true),
        DecompileFormat::TargetProof => {
            let cases = match args.target_witnesses {
                Some(path) => {
                    serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(path)?))?
                }
                None => target_proof::proposals(&input),
            };
            let export = evm_decompile::export_text(&artifact, control.cancellation());
            let proof = target_proof::Report::check(
                &artifact,
                export.status == evm_decompile::TextExportStatus::Complete,
                &cases,
            );
            (serde_json::to_string_pretty(&proof)?, proof.exact_complete)
        }
    };
    Ok((output, complete && exported))
}
