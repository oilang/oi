use indoc::indoc;

use crate::common::{Project, Run, oi, ok, stderr, trim};

#[test]
fn version_reports_pkg_version_sha_and_target() {
	let out = ok(oi(&["--version"]).run(None));
	assert!(out.starts_with("oi v"), "version was:\n{out}");
}

#[test]
fn missing_file_errors() {
	let out = oi(&["run", "definitely-missing.oi"]).run(None);
	assert!(!out.status.success());

	let stderr = stderr(&out);
	assert!(stderr.contains("cannot read"), "stderr was:\n{stderr}");
}

#[test]
fn default_file_is_main_oi_in_cwd() {
	let dir = Project::new().file("main.oi", "1 + 2");
	assert_eq!(dir.ok(&["run"]), "3");
}

#[test]
fn failing_main_reports_where_the_error_came_from() {
	let src = indoc! {r#"
		main :: fn() ! {
			return error("boom")
		}
	"#};
	let dir = Project::new().file("main.oi", src);
	let out = dir.oi(&["run"]);
	assert_eq!(trim(&out.stderr), "error: boom  at main.oi:2");
}

#[test]
fn timings_prints_phases_to_stderr() {
	let dir = Project::new().file("main.oi", "1 + 2");
	let out = dir.oi(&["run", "--timings"]);
	assert!(out.status.success());

	let stderr = stderr(&out);
	assert!(stderr.contains("codegen"), "stderr was:\n{stderr}");
	assert!(stderr.contains("run"), "stderr was:\n{stderr}");
}

#[test]
fn directory_entry_runs_all_its_files_as_one_main() {
	let dir = Project::new()
		.file("src/a.oi", "f :: fn() int { 42 }")
		.file("src/b.oi", "print(f())");
	assert_eq!(dir.ok(&["run", "src"]), "42");
}

#[test]
fn moved_here_label_names_its_own_file() {
	let moved = [
		"File :: struct { fd: int }",
		"File : Drop < { drop :: fn(mut self) {} }",
		"f :: File.{fd = 1}",
		"g :: f",
	];
	let dir = Project::new().file("src/a.oi", moved).file("src/b.oi", "print(f)");
	let stderr = stderr(&dir.oi(&["run", "src"]));
	assert!(stderr.contains("src/a.oi:4:6"), "stderr was:\n{stderr}");
}

#[test]
fn emit_dumps_each_stage_to_stderr() {
	let dir = Project::new().file("main.oi", "1 + 2");
	for (stage, expected) in [("tokens", "Plus"), ("ast", "Binary"), ("clif", "function u0:0")] {
		let out = dir.oi(&["run", "--emit", stage]);
		assert!(out.status.success());
		let stderr = stderr(&out);
		assert!(stderr.contains(expected), "{stage} stderr was:\n{stderr}");
		assert_eq!(trim(&out.stdout), "3");
	}
}

#[test]
fn check_type_checks_without_running() {
	let dir = Project::new().file("main.oi", r#"print("should not run")"#);
	assert_eq!(dir.ok(&["run", "--check"]), "");
	assert_eq!(dir.ok(&["check"]), "");

	// nothing calls `m.f`
	let dir = Project::new().file("main.oi", "use m").file("m.oi", "f :: fn() { x + 1 }");
	let out = dir.oi(&["run", "--check"]);
	assert!(!out.status.success());

	let stderr = stderr(&out);
	assert!(stderr.contains("undefined variable"), "stderr was:\n{stderr}");
}

#[test]
fn trailing_args_reach_os_args() {
	let src = indoc! {"
		use os
		print(os.args()[1..])
	"};
	let dir = Project::new().file("main.oi", src);
	let out = dir.oi(&["run", "main.oi", "-D", "a", "-b"]);
	assert_eq!(ok(out), r#"["-D", "a", "-b"]"#);
}

#[test]
fn defines_reach_importer_macros() {
	let src = indoc! {r#"
		pick! :: fn() Ast {
			name :: config("lib") or panic!("pass -D lib=NAME")
			`use os
			%{parse("lib :: use {name}")}`
		}
		pick!()
		print(lib.hi(), comp config("flag") or "")
	"#};
	let dir = Project::new()
		.file("main.oi", src)
		.file("b.oi", r#"pub hi :: fn() string { "b" }"#);
	assert_eq!(dir.ok(&["run", "-D", "lib=b", "-Dflag", "main.oi"]), "b true");

	let stderr = stderr(&dir.oi(&["run", "main.oi"]));
	assert!(stderr.contains("pass -D lib=NAME"), "stderr was:\n{stderr}");
}

#[test]
fn args_after_dashdash_reach_default_entry() {
	let src = indoc! {"
		use os
		print(os.args()[1..])
	"};
	let dir = Project::new().file("main.oi", src);
	assert_eq!(dir.ok(&["run", "--", "a", "-b"]), r#"["a", "-b"]"#);
	assert_eq!(dir.ok(&["run", "main.oi", "--", "a"]), r#"["a"]"#);
}
