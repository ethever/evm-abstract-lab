//! Standalone corpus supervisor and resource-limited worker launcher.
use clap::Parser;
use evm_corpus_runner::BatchArgs;

#[derive(Parser)]
#[command(
    about = "Run isolated persistent workers over a bytecode corpus",
    version
)]
struct Cli {
    #[command(flatten)]
    args: BatchArgs,
}

#[cfg(target_os = "linux")]
#[derive(Parser)]
struct Launcher {
    #[command(flatten)]
    args: evm_corpus_runner::worker::LaunchArgs,
}

fn run() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("batch-launcher")) {
        // The launcher has its own parser because corpus arguments such as
        // --output are required only for the public scan entry point.
        let args = Launcher::parse_from(std::env::args_os().skip(1)).args;
        return evm_corpus_runner::worker::launch(args).map(|never| match never {});
    }
    let cli = Cli::parse();
    println!("{}", evm_corpus_runner::run(cli.args)?);
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
