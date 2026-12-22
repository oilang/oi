pub mod exec;
pub mod fetch;
pub mod init;
pub mod install;
pub mod lsp;
pub mod repl;
pub mod run;

use oi::Reported;
use oi::driver::DebugOpts;

use crate::cli::Command;

/// Route a parsed command to its handler.
pub fn dispatch(cmd: Command) -> Result<(), Reported> {
	match cmd {
		Command::Init => init::init(),
		Command::New { name } => init::new(&name),
		Command::Run { mut args, opts } => {
			// clap eats a leading `--`, so check argv just before the trailing args
			let escaped = std::env::args().rev().nth(args.len()).is_some_and(|arg| arg == "--");
			let file = (!args.is_empty() && !escaped).then(|| args.remove(0).into());
			if file.is_some() && args.first().is_some_and(|arg| arg == "--") {
				args.remove(0);
			}
			run::run(&run::entry(file), args, opts)
		}
		Command::Check { file } => run::run(
			&run::entry(file),
			vec![],
			DebugOpts { check: true, ..Default::default() },
		),
		Command::Build { file, out, lib, target, timings } => {
			run::build(&run::entry(file), out.as_deref(), lib, target.as_deref(), timings)
		}
		Command::Exec { source, opts } => exec::run(source, opts),
		Command::Test { file, patterns, skip, list } => run::test(file, patterns, &skip, list),
		Command::Repl => repl::run(),
		Command::Lsp => lsp::serve(),
		Command::Install { path, prefix } => install::install(path.as_deref(), prefix.as_deref(), false),
		Command::Link { path, prefix } => install::install(path.as_deref(), prefix.as_deref(), true),
		Command::Fetch => fetch::fetch(),
	}
}
