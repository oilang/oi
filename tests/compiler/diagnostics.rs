use expect_test::{Expect, expect};

use crate::helpers::*;

#[test]
fn undefined() {
	fail("foo", "undefined variable");
	fail("bar()", "undefined function");
}

#[test]
fn wrong_arg_count() {
	let src = indoc! {"
		add :: fn(x: int, y: int) int { x + y }
		add(1)
	"};
	fail(src, "expects 2 argument");
}

#[test]
fn wrong_arg_type() {
	let src = indoc! {r#"
		double :: fn(x: int) int { x + x }
		double("nope")
	"#};
	fail(src, "expected int argument");
}

#[test]
fn wrong_return_type() {
	let src = indoc! {r#"
		bad :: fn() int { "nope" }
		bad()
	"#};
	fail(src, "expected int return value");
	fail("bad :: fn() int { return 2.5 }; bad()", "truncated");
}

#[test]
fn unknown_return_type() {
	let src = indoc! {"
		bad :: fn() blob { 1 }
		bad()
	"};
	fail(src, "unknown type `blob`");
}

#[test]
fn type_mismatch() {
	fail(r#"1 + "x""#, "cannot apply `+`");
}

#[test]
fn unexpected_token() {
	fail("2 +", "expected");
	fail(r"\", r"unexpected character `\`");
	fail(r#"print("{")"#, "write `{{` or `}}` for a literal brace");
}

#[test]
fn every_broken_item() {
	let err = fail("foo :: fn() {\n\t]\n}\nbar :: fn() {\n\t)\n}", "<stdin>:2:");
	assert!(err.contains("<stdin>:5:"), "{err}");
	assert_eq!(err.matches("Error:").count(), 2, "{err}");
}

#[test]
fn bad_assign() {
	fail("x = 5", "cannot assign to undefined variable");
	fail(["x := 1", "x = 2.5"], "truncated");
}

#[test]
fn annotation_space_after_at() {
	fail(
		["@ c", "f :: fn() int { 42 }"],
		"must immediately follow, with no space",
	);
}

#[test]
fn parse_error_names_its_file() {
	crate::common::Project::new()
		.file("main.oi", ["module main", "use foo", "print(foo.hi(), foo.bad())"])
		.file("foo/a.oi", ["module foo", "pub bad :: fn() int { ) }"])
		.file("foo/b.oi", ["module foo", "pub hi :: fn() int { 1 }"])
		.fail_with("foo/a.oi:2");
}

#[test]
fn top_level_stmt_with_main() {
	let src = indoc! {"
		main :: fn() {
			1
		}
		2
	"};
	fail(src, "top-level statements");
}

/// Assert the rendered diagnostic (without ariadne's trailing padding).
fn snapshot(rendered: &str, expected: Expect) {
	let lines: Vec<_> = rendered.lines().map(str::trim_end).collect();
	expected.assert_eq(&lines.join("\n"));
}

#[test]
fn snapshot_note() {
	snapshot(
		&fail(["x :: 1", "x = 2"], ""),
		expect![[r#"
Error: cannot assign to immutable `x`
   ╭─[ <stdin>:2:1 ]
   │
 2 │ x = 2
   │ ──┬──
   │   ╰──── immutably bound
   │
   │ Note: use `x := ...` to allow assignment
───╯"#]],
	);
}

#[test]
fn snapshot_secondary_label() {
	let src = indoc! {r#"
		File :: struct { fd: int }
		File : Drop < { drop :: fn(mut self) { print("drop", self.fd) } }
		f :: File.{fd = 1}
		g :: f
		print(f)
	"#};
	snapshot(
		&fail(src, ""),
		expect![[r#"
Error: `f` was moved
   ╭─[ <stdin>:5:7 ]
   │
 4 │ g :: f
   │      ┬
   │      ╰── moved here
 5 │ print(f)
   │       ┬
   │       ╰── used after move
───╯"#]],
	);
}

#[test]
fn snapshot_multi_file_rebases_spans() {
	let project = crate::common::Project::new()
		.main(["use foo", "print(foo.hi())"])
		.file("foo/a.oi", ["module foo", "pub two :: fn() int { 2 }"])
		.file("foo/b.oi", ["module foo", "pub hi :: fn() int {", "\t\"s\"", "}"]);
	let out = crate::common::err(project.run());
	let dir = project.as_ref().to_str().unwrap();
	snapshot(
		&out.replace(dir, "<dir>"),
		expect![[r#"
Error: expected int return value, got string
   ╭─[ <dir>/foo/b.oi:3:2 ]
   │
 3 │     "s"
   │     ─┬─
   │      ╰─── wrong return type
───╯"#]],
	);
}
