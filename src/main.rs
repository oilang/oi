#![feature(deref_patterns)]

mod cli;
mod commands;

use std::process::ExitCode;

use clap::Parser as _;

use crate::cli::Cli;

fn main() -> ExitCode {
	let cli = Cli::parse();
	let _ = oi::diagnostics::COLOR.set(cli.color);
	let _ = oi::diagnostics::ERROR_FORMAT.set(cli.error_format);

	for define in &cli.define {
		let (name, value) = define.split_once('=').unwrap_or((define, "true"));
		// SAFETY: no other thread exists yet
		unsafe { std::env::set_var(format!("OI_DEFINE_{name}"), value) };
	}

	if cli.overlay {
		let overlay = serde_json::from_reader(std::io::stdin()).map_err(|e| oi::driver::fail(format!("overlay: {e}")));
		let Ok(overlay) = overlay else { return ExitCode::FAILURE };
		let _ = oi::loader::OVERLAY.set(overlay);
	}

	// run on a big stack so deep recursion doesn't overflow
	let command = cli.command.unwrap_or(cli::Command::Repl);
	let worker = std::thread::Builder::new().name("main".into()).stack_size(1 << 30);
	match worker.spawn(|| commands::dispatch(command)).expect("spawn").join() {
		Ok(Ok(())) => ExitCode::SUCCESS,
		Ok(Err(_)) => ExitCode::FAILURE,
		Err(panic) => std::panic::resume_unwind(panic),
	}
}
