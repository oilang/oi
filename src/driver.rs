use std::ffi::{CString, c_char};
use std::io::Write as _;
use std::path::Path;
use std::time::Instant;

use target_lexicon::Triple;

use crate::Reported;
use crate::compiler::Compiler;
use crate::lexer::lex_at;
use crate::loader::{self, Entry, Program};

/// A compilation stage to dump to stderr instead of running.
#[derive(clap::ValueEnum, Clone, Copy, PartialEq, Eq)]
pub enum Emit {
	Tokens,
	Ast,
	Clif,
}

/// Flags that toggle introspection.
#[derive(clap::Args, Default, Clone, Copy)]
pub struct DebugOpts {
	/// Print measured timings to stderr.
	#[arg(long)]
	pub timings: bool,

	/// Dump a compilation stage to stderr.
	#[arg(long, value_enum)]
	pub emit: Option<Emit>,

	/// Parse and type-check without running.
	#[arg(long)]
	pub check: bool,

	/// Run the `@test` fns in place of `main`.
	#[arg(skip)]
	pub test: bool,
}

fn load<M: cranelift::module::Module>(
	compiler: &mut Compiler<M>,
	entry: Entry,
	root: &Path,
) -> Result<loader::Program, Reported> {
	let t = Instant::now();
	let program = loader::load(entry, root, compiler.include_tests)?;
	compiler.timings.push(("load", t.elapsed()));
	Ok(program)
}

/// Compile and run a snippet.
pub fn run_snippet(name: &str, src: String, opts: DebugOpts) -> Result<(), Reported> {
	run_source(vec![(name.into(), src)], Path::new("."), &[], opts)
}

/// Compile and run a program from its entry files.
pub fn run_source(entry: Entry, root: &Path, args: &[String], opts: DebugOpts) -> Result<(), Reported> {
	let mut compiler = Compiler::default();
	compiler.emit_clif = opts.emit == Some(Emit::Clif);
	compiler.include_tests = opts.test;
	compiler.check = opts.check;

	if opts.emit == Some(Emit::Tokens) {
		for (name, src) in &entry {
			eprintln!("-- {name} --");
			for (tok, span) in lex_at(src, 0) {
				eprintln!("{span:?} {tok:?}");
			}
		}
	}

	let program = load(&mut compiler, entry, root)?;
	run_in(&mut compiler, program, args, opts)
}

/// Compile and run a loaded program on a compiler that may have run earlier ones.
pub fn run_in(compiler: &mut Compiler, program: Program, args: &[String], opts: DebugOpts) -> Result<(), Reported> {
	if opts.emit == Some(Emit::Ast) {
		for m in program.modules.iter().filter(|m| m.name == "main") {
			eprintln!("{:#?}", m.items);
		}
	}

	let map = program.map.clone();
	if opts.check {
		map.report_files();
	}

	let code = compiler.compile(program).map_err(|e| e.report_mapped(&map))?;
	if opts.check {
		return Ok(());
	}

	// setup
	let t = Instant::now();
	let cstrs: Vec<CString> = args.iter().filter_map(|a| CString::new(a.as_str()).ok()).collect();
	let argv: Vec<*const c_char> = cstrs.iter().map(|a| a.as_ptr()).collect();
	// SAFETY: `argv` holds `cstrs`'s pointers, alive for the call.
	unsafe { crate::runtime::set_args(argv.len() as i32, argv.as_ptr()) };
	// SAFETY: `code` is the finalized `__oi_main` entrypoint emitted by `compile`.
	let f = unsafe { std::mem::transmute::<*const u8, fn()>(code) };
	crate::runtime::LIVE.store(0, std::sync::atomic::Ordering::Relaxed);

	// run
	f();
	compiler.timings.push(("run", t.elapsed()));
	if opts.timings {
		compiler.report_timings();
	}
	crate::runtime::epilogue();
	Ok(())
}

/// The static runtime, embedded so the compiler is a single self-contained binary.
static RUNTIME: &[u8] = include_bytes!(env!("CARGO_STATICLIB_FILE_OI_RUNTIME_oi_runtime"));

// What the runtime staticlib needs linked in.
// `rustc --print native-static-libs`.
#[cfg(target_os = "linux")]
const LIBS: &[&str] = &["-lgcc_s", "-lutil", "-lrt", "-lpthread", "-lm", "-ldl"];
#[cfg(target_os = "android")]
const LIBS: &[&str] = &["-ldl", "-lm"];
#[cfg(target_os = "macos")]
const LIBS: &[&str] = &["-lSystem", "-lc", "-lm"];
#[cfg(windows)]
const LIBS: &[&str] = &[
	"-lkernel32",
	"-ladvapi32",
	"-lbcrypt",
	"-lntdll",
	"-luserenv",
	"-lws2_32",
];

/// Compile a program to a native executable at `out`, linked against the static runtime.
pub fn build_source(
	entry: Entry,
	root: &Path,
	stem: &str,
	out: &Path,
	lib: bool,
	target: Option<&str>,
	opts: DebugOpts,
) -> Result<(), Reported> {
	let triple = target.map(str::parse::<Triple>).transpose().map_err(fail)?;
	let mut compiler = Compiler::object(stem, lib, triple.clone()).map_err(fail)?;
	let program = load(&mut compiler, entry, root)?;
	let map = program.map.clone();
	let (obj, link_libs) = compiler
		.compile_object(program, opts.timings)
		.map_err(|e| e.report_mapped(&map))?;
	let tmp = std::env::temp_dir().join(format!("oi_{}", std::process::id()));
	let write = |ext: &str, bytes: &[u8]| {
		let path = tmp.with_extension(ext);
		std::fs::write(&path, bytes)
			.map(|_| path)
			.map_err(|e| fail(format!("cannot write {}: {e}", tmp.display())))
	};
	let libs = link_libs.iter().flat_map(|l| match Path::new(l).is_absolute() {
		true if l.ends_with(".a") => vec![l.clone()],
		true => vec![
			l.clone(),
			format!("-Wl,-rpath,{}", Path::new(l).parent().unwrap().display()),
		],
		false => vec![format!("-l{l}")],
	});

	let runtime = match triple {
		None => write("a", RUNTIME)?,
		Some(triple) => {
			let exe = std::env::current_exe().map_err(fail)?;
			let profile = exe.parent().unwrap();
			let cross = profile.with_file_name(triple.to_string());
			cross.join(profile.file_name().unwrap()).join("liboi_runtime.a")
		}
	};

	let linker = target.map_or("cc".into(), |t| std::env::var("CC").unwrap_or(format!("{t}-gcc")));
	let cc = std::process::Command::new(&linker)
		.args([write("o", &obj)?, runtime])
		.args(if lib { &["-shared"][..] } else { &[] })
		.args(LIBS)
		.args(libs)
		.arg("-o")
		.arg(out)
		.output();
	for ext in ["o", "a"] {
		std::fs::remove_file(tmp.with_extension(ext)).ok();
	}

	let cc = cc.map_err(|e| fail(format!("{linker}: {e}")))?;
	if !cc.status.success() {
		std::io::stderr().write_all(&cc.stderr).ok();
		return Err(Reported);
	}

	Ok(())
}

/// Report a CLI-level error.
pub fn fail(msg: impl std::fmt::Display) -> Reported {
	eprintln!("oi: {msg}");
	Reported
}
