use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use oi::Reported;
use oi::driver::{DebugOpts, build_source, fail, run_source};
use oi::loader::{Entry, read_src};
use oi::manifest::Manifest;

/// Resolve the entry file.
pub fn entry(file: Option<PathBuf>) -> PathBuf {
	if let Some(file) = file {
		return file;
	}
	let cwd_path = PathBuf::from("main.oi");
	if cwd_path.exists() {
		cwd_path
	} else {
		PathBuf::from("src/main.oi")
	}
}

/// Run a source file, or a directory's Oi files.
pub fn run(file: &Path, mut args: Vec<String>, opts: DebugOpts) -> Result<(), Reported> {
	args.insert(0, file.display().to_string());
	run_source(files(file)?, root(file), &args, opts)
}

/// Compile a source file to a native executable or shared library.
pub fn build(file: &Path, out: Option<&Path>, lib: bool, target: Option<&str>, timings: bool) -> Result<(), Reported> {
	let stem = stem(file);
	let default = match lib {
		true => format!("{}{stem}{}", std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX).into(),
		false => PathBuf::from(&stem),
	};
	let opts = DebugOpts { timings, ..Default::default() };
	let out = out.unwrap_or(&default);
	build_source(files(file)?, root(file), &stem, out, lib, target, opts)
}

/// Test each unit under a path, or under the entry and `tests/`.
pub fn test(mut file: Option<PathBuf>, mut patterns: Vec<String>, skip: &[String], list: bool) -> Result<(), Reported> {
	if let Some(pattern) = file.take_if(|path| !path.exists()) {
		patterns.insert(0, pattern.to_string_lossy().into_owned());
	}
	let found = Manifest::find(file.as_deref().unwrap_or(Path::new(".")))?;
	let mut defaults = found.map(|(_, manifest)| manifest.test.skip).unwrap_or_default();

	defaults.retain(|pattern| !patterns.contains(pattern));
	patterns.extend(skip.iter().chain(&defaults).map(|pattern| format!("!{pattern}")));
	patterns.extend(list.then(|| "--list".into()));

	let roots = file.map_or_else(|| vec![entry(None), "tests".into()], |file| vec![file]);
	let units: Vec<_> = roots.iter().filter(|root| root.exists()).flat_map(|root| units(root)).collect();
	let exe = std::env::current_exe().map_err(|e| fail(format!("cannot find oi: {e}")))?;

	let failed = match &units[..] {
		[] => return Err(fail("no tests found")),
		[unit] => return run(unit, patterns, DebugOpts { test: true, ..Default::default() }),
		_ => units
			.iter()
			.map(|unit| {
				Command::new(&exe)
					.arg("test")
					.arg(unit)
					.args(&patterns)
					.stdout(Stdio::piped())
					.stderr(Stdio::piped())
					.spawn()
			})
			.collect::<Vec<_>>()
			.into_iter()
			.zip(&units)
			.map(|(child, unit)| {
				println!("running {}", unit.display());
				child.and_then(Child::wait_with_output).is_ok_and(|output| {
					print!("{}", String::from_utf8_lossy(&output.stdout));
					eprint!("{}", String::from_utf8_lossy(&output.stderr));
					output.status.success()
				})
			})
			.filter(|passed| !passed),
	};

	match failed.count() {
		0 => Ok(()),
		failed => Err(fail(format!("{failed} of {} units failed", units.len()))),
	}
}

/// Lists a path's files, or its topmost dirs of `.oi` files outside nested packages.
fn units(path: &Path) -> Vec<PathBuf> {
	let Ok(read) = path.read_dir() else {
		return vec![path.into()];
	};

	let mut children: Vec<PathBuf> = read.flatten().map(|entry| entry.path()).collect();
	if children.iter().any(|child| child.extension().is_some_and(|ext| ext == "oi")) {
		return vec![path.into()];
	}

	children.sort();
	children
		.iter()
		.filter(|child| child.is_dir() && !child.join("oi.toml").exists())
		.flat_map(|child| units(child))
		.collect()
}

pub fn files(file: &Path) -> Result<Entry, Reported> {
	if !file.is_dir() {
		return Ok(vec![read_src(file)?]);
	}

	let mut paths: Vec<PathBuf> = std::fs::read_dir(file)
		.map_err(|e| fail(format!("cannot read {}: {e}", file.display())))?
		.flatten()
		.map(|e| e.path())
		.filter(|p| p.extension().is_some_and(|x| x == "oi"))
		.collect();
	paths.sort();

	// if a dir has main.oi, treat it as a program rather than a module
	if let Some(main) = paths.iter().find(|p| p.file_name().is_some_and(|n| n == "main.oi")) {
		return Ok(vec![read_src(main)?]);
	}

	paths.iter().map(|p| read_src(p)).collect()
}

pub fn root(file: &Path) -> &Path {
	if file.is_dir() {
		return file;
	}
	file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// The file's name or dirname.
pub fn stem(file: &Path) -> String {
	let full = file.canonicalize().unwrap_or_default();
	full.file_stem().and_then(|s| s.to_str()).unwrap_or("main").into()
}
