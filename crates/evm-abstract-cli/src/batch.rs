//! Rust decompiler options and assessment for the shared corpus runner.
mod diagnostic;

use clap::{Args, ValueEnum};
use evm_corpus_runner::worker::{self, Outcome, Protocol};
use evm_decompile::{Config, ExecutionDomain, Fork, Input};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;

#[derive(Clone, Copy, Default, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum Domain {
    Generic,
    #[default]
    #[serde(alias = "ethereum-transactions")]
    EthereumTransactions,
}

#[derive(Args, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct EngineOptions {
    #[arg(long, default_value_t = Fork::default())]
    fork: Fork,
    #[arg(long, value_enum, default_value = "ethereum-transactions")]
    execution_domain: Domain,
}

impl EngineOptions {
    fn config(&self) -> Config {
        Config {
            execution_domain: match self.execution_domain {
                Domain::Generic => ExecutionDomain::Generic,
                Domain::EthereumTransactions => ExecutionDomain::EthereumTransactions,
            },
            ..Config::default()
        }
    }
}

#[derive(Args)]
pub(crate) struct StrictBatchArgs {
    #[command(flatten)]
    runner: evm_corpus_runner::BatchArgs,
    #[command(flatten)]
    engine: EngineOptions,
}

pub(crate) fn run(args: StrictBatchArgs) -> io::Result<String> {
    let setup = json!({"fork": args.engine.fork, "config": args.engine.config()});
    evm_corpus_runner::run_legacy(args.runner, setup)
}

#[derive(Deserialize)]
struct LegacySetup {
    fork: Fork,
    config: Config,
}

pub(crate) fn serve() -> io::Result<()> {
    worker::serve(|protocol, settings: Value| {
        let setup = match protocol {
            Protocol::V1 => serde_json::from_value::<LegacySetup>(settings)?,
            Protocol::V2 => {
                let options: EngineOptions = serde_json::from_value(settings)?;
                LegacySetup {
                    fork: options.fork,
                    config: options.config(),
                }
            }
        };
        let mut input = Input::new(Vec::new(), setup.fork);
        Ok(move |bytes: &mut Vec<u8>| -> io::Result<Outcome> {
            std::mem::swap(bytes, &mut input.runtime_bytecode);
            let result = diagnostic::assess(&input, &setup.config).outcome(protocol);
            std::mem::swap(bytes, &mut input.runtime_bytecode);
            Ok(result)
        })
    })
}
