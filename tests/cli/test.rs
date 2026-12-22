use indoc::indoc;

use crate::common::{Project, stderr};

fn project(src: &str) -> Project {
	Project::new().file("main.oi", src)
}

#[test]
fn run_strips_tests_before_typecheck() {
	let dir = project(indoc! {r#"
		@test bad :: fn() { 1 < "x" }
		main :: fn() { print("fine") }
	"#});
	assert_eq!(dir.ok(&["run"]), "fine");
}

#[test]
fn test_macro_runs_under_test_and_drops_under_run() {
	let dir = project(indoc! {r#"
		test! "leading literal" { assert! true }
		main :: fn() { print("fine") }
	"#});
	let out = dir.ok(&["test"]);
	assert!(out.contains("leading literal ... ok") && out.contains("1 passed"));
	assert_eq!(dir.ok(&["run"]), "fine");
}

#[test]
fn test_payload_renames_and_skips() {
	let dir = project(indoc! {r#"
		@test.{"alt name"} first :: fn() { assert! true }
		@test.{skip = true} second :: fn() { assert! false }
	"#});
	let out = dir.ok(&["test"]);
	assert!(out.contains("alt name ... ok") && out.contains("second ... skipped"));
	assert!(out.contains("1 passed; 1 skipped"));
}

#[test]
fn test_atom_pattern_selects_tagged_tests() {
	let dir = project(indoc! {r#"
		@test.{"tagged"} @:slow @:gpu first :: fn() { assert! true }
		@test second :: fn() { assert! false }
	"#})
	.file("oi.toml", "[test]\nskip = [\":gpu\"]");
	let out = dir.ok(&["test", ":gpu"]);
	assert!(out.contains("tagged ... ok") && !out.contains("second"));
	assert!(out.contains("1 passed; 1 filtered out"));
	assert_eq!(dir.ok(&["test", "--list"]), "second");
}

#[test]
fn each_test_starts_from_the_declared_statics() {
	let dir = project(indoc! {r#"
		main :: fn() {}
		n := 0
		@test first :: fn() { n = n + 1; assert!(n == 1) }
		@test second :: fn() { n = n + 1; assert!(n == 1) }
	"#});
	assert!(dir.ok(&["test"]).contains("2 passed"));
}

#[test]
fn module_tests_are_qualified_and_filterable() {
	let dir = Project::new()
		.file("main.oi", ["use greeter", "@test main_test :: fn() { assert! true }"])
		.file(
			"greeter.oi",
			["module greeter", "@test warmup :: fn() { assert! true }"],
		);
	let out = dir.ok(&["test"]);
	assert!(
		out.contains("greeter.warmup ... ok") && out.contains("2 passed"),
		"{out}"
	);
	let out = dir.ok(&["test", "main.oi", "warmup"]);
	assert!(
		!out.contains("main_test") && out.contains("1 passed; 1 filtered out"),
		"{out}"
	);
}

#[test]
fn test_takes_several_patterns() {
	let dir = project(indoc! {r#"
		@test alpha :: fn() { assert! true }
		@test beta :: fn() { assert! true }
		@test gamma :: fn() { assert! true }
	"#});

	let out = dir.ok(&["test", "main.oi", "alpha", "gamma"]);
	assert!(
		!out.contains("beta") && out.contains("2 passed; 1 filtered out"),
		"{out}"
	);

	let out = dir.ok(&["test", "main.oi", "alpha", "gamma", "--skip", "gamma"]);
	assert!(out.contains("1 passed; 2 filtered out"), "{out}");
}

#[test]
fn failing_test_is_isolated() {
	let dir = project(indoc! {r#"
		@test first :: fn() { assert! false }
		@test second :: fn() { assert! true }
	"#});
	let out = dir.oi(&["test"]);
	let stdout = String::from_utf8_lossy(&out.stdout);
	assert!(!out.status.success());
	assert!(stdout.find("first ... FAILED").unwrap() < stdout.find("second ... ok").unwrap());
	assert!(stdout.contains("1 passed; 1 failed"));
	assert!(stderr(&out).contains("assertion failed"));
}

#[test]
fn fallible_test_fails_on_none_or_error() {
	let dir = project(indoc! {r#"
		load :: fn() !int do error("disk on fire")
		test! "loads" { assert! load()? == 1 }
		@test finds :: fn() ?() do none
	"#});
	let out = dir.oi(&["test"]);
	let stdout = String::from_utf8_lossy(&out.stdout);
	assert!(stdout.contains("loads ... FAILED") && stdout.contains("finds ... FAILED"));
	assert!(stderr(&out).contains("error: disk on fire"));
}

#[test]
fn require_fails_with_the_source_and_its_error() {
	let dir = project(indoc! {r#"
		load :: fn() !int do error("disk on fire")
		test! "err" { n := require! load() }
		test! "none" { n := require! ?int.(none) }
	"#});
	let out = dir.oi(&["test"]);
	let stderr = stderr(&out);
	assert!(stderr.contains("panic: require! load(): disk on fire"));
	assert!(stderr.contains("panic: require! ?int.(none) was none"));
}

#[test]
fn test_dir_with_main_treats_siblings_as_modules() {
	let dir = project(indoc! {r#"
		use rex
		@test uses_sibling :: fn() { assert! rex.one() == 1 }
	"#})
	.file("rex.oi", "pub one :: fn() int { 1 }");
	assert!(dir.ok(&["test", "."]).contains("1 passed"));
}

#[test]
fn tests_dir_joins_the_manifest_package() {
	let dir = Project::new()
		.file("oi.toml", [r#"name = "dodge""#, r#"root = "src""#])
		.file("src/foo/lib.oi", ["pub(package) hidden :: fn() int do 5"])
		.file(
			"tests/foo.oi",
			["use dodge.foo", "@test reaches :: fn() { assert! foo.hidden() == 5 }"],
		);
	assert!(dir.ok(&["test", "tests/foo.oi"]).contains("1 passed"));
}

#[test]
fn test_without_args_runs_every_unit_under_tests() {
	let same = ["@test same :: fn() { assert! true }"];
	let dir = (Project::new().file("tests/a/one.oi", same).file("tests/a/two.oi", same)).file("tests/b/one.oi", same);
	let out = dir.ok(&["test"]);
	assert!(
		out.contains("running tests/b") && out.matches("same ... ok").count() == 3,
		"{out}"
	);
}
