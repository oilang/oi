use std::fs;
use std::io;
use std::path::Path;

use oi::Reported;
use oi::driver::fail;
use oi::loader::{home, walk_oi};
use oi::manifest::{self, Manifest};

use crate::commands::run;

/// Install a binary, module, or shared library into OI_HOME.
pub fn install(path: Option<&Path>, prefix: Option<&Path>, link: bool) -> Result<(), Reported> {
	let url = path
		.and_then(Path::to_str)
		.filter(|s| s.contains("://") || s.starts_with("git@"));
	let home = prefix.map_or_else(home, Path::to_path_buf);
	let cloned = url.map(|url| manifest::fetch(url, None, &home)).transpose()?;
	let path = cloned.as_deref().or(path).unwrap_or(Path::new("."));
	let src = path.canonicalize().map_err(at(path))?;
	let manifest = Manifest::read(&src)?.unwrap_or_default();
	let name = manifest.name(&src);
	let main = ["src/main.oi", "main.oi"].into_iter().find(|main| src.join(main).exists());

	let mut bins = manifest.bins;
	if bins.is_empty() {
		bins.extend(main.map(|main| (name.clone(), main.into())));
	}

	let bin_dir = home.join("bin");
	for (bin, main) in &bins {
		fs::create_dir_all(&bin_dir).map_err(at(&bin_dir))?;
		run::build(&src.join(main), Some(&bin_dir.join(bin)), false, None, false)?;
		println!("oi: installed {}", bin_dir.join(bin).display());
	}

	// a root holding a bin is a program
	let lib = src.join(manifest.root);
	let lib = lib.canonicalize().unwrap_or(lib);
	if bins.values().any(|main| src.join(main).starts_with(&lib)) {
		return Ok(());
	}

	let dir = home.join("lib");
	fs::create_dir_all(&dir).map_err(at(&dir))?;

	let dest = dir.join(src.file_name().filter(|_| src.is_file()).unwrap_or(name.as_ref()));
	let marker = dest.join(".source");

	if dest.is_dir() && !manifest::installed(&dest).is_ok_and(|source| source == lib) {
		return Err(fail(format!("{} is taken by another package", dest.display())));
	}
	if src.is_dir() && walk_oi(&lib).is_empty() {
		return Err(fail(format!("{}: no Oi files, set `root` in oi.toml", lib.display())));
	}

	if dest.is_symlink() {
		fs::remove_file(&dest).map_err(at(&dest))?;
	} else if link && dest.is_dir() {
		fs::remove_dir_all(&dest).map_err(at(&dest))?;
	}

	if src.is_file() {
		fs::copy(&src, &dest).map_err(at(&src))?;
	} else if link {
		std::os::unix::fs::symlink(&lib, &dest).map_err(at(&dest))?;
	} else {
		copy(&lib, &dest).map_err(at(&lib))?;
		fs::write(&marker, lib.to_string_lossy().as_bytes()).map_err(at(&marker))?;
	}

	println!("oi: installed {}", dest.display());
	Ok(())
}

// Recursively copy Oi files and shared libs.
fn copy(src: &Path, dst: &Path) -> io::Result<()> {
	for entry in fs::read_dir(src)?.flatten() {
		let (from, to) = (entry.path(), dst.join(entry.file_name()));
		let lib = from.to_str().is_some_and(|s| s.ends_with(std::env::consts::DLL_SUFFIX));
		if from.is_dir() {
			copy(&from, &to)?;
		} else if lib || from.extension().is_some_and(|e| e == "oi") {
			fs::create_dir_all(dst)?;
			fs::copy(&from, &to)?;
		}
	}
	Ok(())
}

fn at(path: &Path) -> impl Fn(io::Error) -> Reported {
	let path = path.display().to_string();
	move |e| fail(format!("{path}: {e}"))
}
