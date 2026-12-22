use std::path::PathBuf;

use clap::{Parser, Subcommand};
use oi::diagnostics::{ColorMode, ErrorFormat};
use oi::driver::DebugOpts;

pub const VERSION: &str = concat!(
	"v",
	env!("CARGO_PKG_VERSION"),
	" (",
	env!("OI_GIT_SHA"),
	" ",
	env!("OI_TARGET"),
	")"
);

/// The Oi CLI.
#[derive(Parser)]
#[command(name = "oi", version = VERSION, about)]
pub struct Cli {
	/// Colorize diagnostics.
	#[arg(long, global = true, value_enum, default_value = "auto")]
	pub color: ColorMode,

	/// Render diagnostics for humans or as JSON lines.
	#[arg(long, global = true, value_enum, default_value = "human")]
	pub error_format: ErrorFormat,

	/// Read unsaved sources over disk from stdin, as JSON `{path: text}`.
	#[arg(long, global = true)]
	pub overlay: bool,

	/// Define `name` as `value` (default `true`) at compile time, read back with `config(name)`.
	#[arg(short = 'D', global = true, value_name = "NAME[=VALUE]")]
	pub define: Vec<String>,

	#[command(subcommand)]
	pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
	/// Scaffold a project in the current directory.
	Init,

	/// Scaffold a project in a new directory.
	New {
		/// Directory to create.
		name: String,
	},

	/// Compile and run an Oi file.
	Run {
		/// Path to the .oi source file, then arguments for the program, read back with `os.args()`.
		/// `oi run -- ARGS` passes them to the default entry.
		#[arg(value_name = "FILE", trailing_var_arg = true)]
		args: Vec<String>,

		#[command(flatten)]
		opts: DebugOpts,
	},

	/// Parse and type-check an Oi file without running it.
	Check {
		/// Path to the .oi source file.
		file: Option<PathBuf>,
	},

	/// Compile an Oi file to a native executable.
	Build {
		/// Path to the source file.
		file: Option<PathBuf>,

		/// Output path.
		/// Defaults to the file stem in the current directory.
		#[arg(short, long)]
		out: Option<PathBuf>,

		/// Build a shared library instead of an executable.
		#[arg(long)]
		lib: bool,

		/// Cross-compile for a target triple.
		/// ex: `aarch64-linux-gnu`
		#[arg(long)]
		target: Option<String>,

		/// Print phase timings to stderr.
		#[arg(long)]
		timings: bool,
	},

	/// Compile and run an Oi script.
	Exec {
		/// Source to run, appended to piped stdin if any. If omitted, read from stdin.
		#[arg(allow_hyphen_values = true)]
		source: Option<String>,

		#[command(flatten)]
		opts: DebugOpts,
	},

	/// Compile and run a file's `@test` fns.
	Test {
		/// Path to a .oi file or dir. Taken as a pattern if no such path exists.
		file: Option<PathBuf>,

		/// Only run tests whose name matches any pattern, or carry a `:tag`.
		patterns: Vec<String>,

		/// Skip tests matching a pattern. Repeatable.
		#[arg(long)]
		skip: Vec<String>,

		/// Print the selected test names without running them.
		#[arg(long)]
		list: bool,
	},

	/// Start an interactive Oi REPL.
	Repl,

	/// Serve the language server over stdio.
	Lsp,

	/// Install a binary or module into OI_HOME.
	Install {
		/// Path to install. Defaults to the current directory.
		path: Option<PathBuf>,

		/// Override OI_HOME.
		#[arg(long)]
		prefix: Option<PathBuf>,
	},

	/// Symlink a module into OI_HOME instead of copying it.
	Link {
		/// Path to link. Defaults to the current directory.
		path: Option<PathBuf>,

		/// Override OI_HOME.
		#[arg(long)]
		prefix: Option<PathBuf>,
	},

	/// Fetch git deps, pinning unpinned ones in oi.toml.
	Fetch,
}
