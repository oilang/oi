use crate::common::{Run, oi, stderr, trim};

fn repl(input: &str) -> String {
	let out = oi(&["repl"]).run(Some(input));
	assert!(out.status.success(), "repl failed:\n{}", stderr(&out));
	trim(&out.stdout)
}

#[test]
fn only_definitions_replay() {
	assert_eq!(repl("x := { print(\"hi\"); 1 }\nprint x\ny := 2\n"), "hi\n1\n1\n2");
}

#[test]
fn raw_macro_body_replays() {
	let src = indoc::indoc! {r#"
		r! :: fn(body: Tokens) Ast { `%{body.items.len()}` }
		n := r! { a "}" b }
		print(n)
	"#};
	assert_eq!(repl(src), "3\n3");
}

#[test]
fn clear_resets_the_session() {
	assert_eq!(repl("x := 1\n:c\nprint x\n"), "1");
}

#[test]
fn help_topic_prints_docs_and_signature() {
	let err = stderr(&oi(&["repl"]).run(Some(":h math.sqrt\n:h string.first\n")));
	assert!(
		err.contains("## Square root.\npub sqrt[T] :: fn(n: T) float {"),
		"{err}"
	);
	assert!(err.contains("## First n characters.\nfirst :: fn(self"), "{err}");
}

#[test]
fn session_outlives_new_types_and_failed_lines() {
	let src = "print 1\nprint \"s\"\nx := :ok\nf :: fn() int { nope() }; print f()\nprint x == :ok\n";
	assert_eq!(repl(src), "1\ns\n:ok\ntrue");
}

#[test]
fn refutable_binds_outlive_the_line() {
	let src = indoc::indoc! {r#"
		"{a},{b: int}" := "x,3" else do return
		print(a, b)
		y := 1
		"no{y}" := "q" else do return
		print(y)
	"#};
	assert_eq!(repl(src), "3\nx 3\n1\n1");
}
