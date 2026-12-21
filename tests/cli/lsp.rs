use std::io::{BufRead, BufReader, Read, Write};
use std::process::Stdio;

use crate::common::oi;

/// Run `msgs` through an `oi lsp` session, returning its stdout.
fn session(msgs: &[&str]) -> String {
	session_until(msgs, "")
}

/// Starts a session and shuts down only once stdout mentions `until`.
fn session_until(msgs: &[&str], until: &str) -> String {
	session_with(&[(msgs, until)], &[])
}

/// Starts a session with extra environment variables.
fn session_with(steps: &[(&[&str], &str)], env: &[(&str, &str)]) -> String {
	let frame = |msgs: &[&str]| -> String {
		let frame = |msg: &&str| format!("Content-Length: {}\r\n\r\n{msg}", msg.len());
		msgs.iter().map(frame).collect()
	};
	let init = [
		r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#,
		r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#,
	];
	let exit = [
		r#"{"jsonrpc":"2.0","id":3,"method":"shutdown"}"#,
		r#"{"jsonrpc":"2.0","method":"exit"}"#,
	];

	let mut lsp = oi(&["lsp"])
		.envs(env.iter().copied())
		.stdin(Stdio::piped())
		.stderr(Stdio::inherit())
		.spawn()
		.unwrap();
	let mut stdin = lsp.stdin.take().unwrap();
	let mut stdout = BufReader::new(lsp.stdout.take().unwrap());
	stdin.write_all(frame(&init).as_bytes()).unwrap();

	let mut seen = vec![];
	for (msgs, until) in steps {
		stdin.write_all(frame(msgs).as_bytes()).unwrap();
		while !String::from_utf8_lossy(&seen).contains(until) {
			let read = stdout.read_until(b'}', &mut seen).unwrap();
			assert_ne!(read, 0, "{}", String::from_utf8_lossy(&seen));
		}
	}

	stdin.write_all(frame(&exit).as_bytes()).unwrap();
	drop(stdin);
	stdout.read_to_end(&mut seen).unwrap();
	assert!(lsp.wait().unwrap().success());
	String::from_utf8_lossy(&seen).into()
}

#[test]
fn document_symbols_list_top_level_decls() {
	let stdout = session(&[
		r#"{
			"jsonrpc":"2.0",
			"method":"textDocument/didOpen",
			"params":{"textDocument":{"uri":"file:///a.oi","text":"pub sqrt[T] :: fn() {\n\tx :: 1\n}\nCAP : int : 1"}}
		}"#,
		r#"{
			"jsonrpc":"2.0",
			"id":2,
			"method":"textDocument/documentSymbol",
			"params":{"textDocument":{"uri":"file:///a.oi"}}
		}"#,
	]);

	let sqrt = r#"{"kind":12,"name":"sqrt","range":{"end":{"character":8,"line":0},"start":{"character":4,"line":0}}"#;
	let cap = r#"{"kind":14,"name":"CAP","range":{"end":{"character":3,"line":3},"start":{"character":0,"line":3}}"#;
	let top_level = stdout.contains(sqrt) && stdout.contains(cap) && !stdout.contains(r#""name":"x""#);
	assert!(top_level, "{stdout}");
}

#[test]
fn hover_under_cursor() {
	let stdout = session(&[
		r#"{
			"jsonrpc":"2.0",
			"method":"textDocument/didOpen",
			"params":{"textDocument":{"uri":"file:///a.oi","text":"use math\nmain :: fn() { math.sqrt(2.0) }"}}
		}"#,
		r#"{
			"jsonrpc":"2.0",
			"id":2,
			"method":"textDocument/hover",
			"params":{"textDocument":{"uri":"file:///a.oi"},"position":{"line":1,"character":21}}
		}"#,
		r#"{
			"jsonrpc":"2.0",
			"id":4,
			"method":"textDocument/definition",
			"params":{"textDocument":{"uri":"file:///a.oi"},"position":{"line":1,"character":2}}
		}"#,
	]);

	let sqrt = r#""value":"```oi\n## Square root.\npub sqrt[T] :: fn(n: T) float {\n```""#;
	let main = r#"{"range":{"end":{"character":31,"line":1},"start":{"character":0,"line":1}},"uri":"file:///a.oi"}"#;
	assert!(stdout.contains(sqrt) && stdout.contains(main), "{stdout}");
}

#[test]
fn hover_shows_local_and_method_types() {
	let open = r#"{
		"jsonrpc":"2.0",
		"method":"textDocument/didOpen",
		"params":{"textDocument":{"uri":"file:///a.oi","text":"main :: fn() {\n\tn := [2].map { $ }\n\tprint(n)\n\tx: int = \"s\"\n}"}}
	}"#;
	let hover = r#"{
		"jsonrpc":"2.0",
		"id":2,
		"method":"textDocument/hover",
		"params":{"textDocument":{"uri":"file:///a.oi"},"position":{"line":2,"character":7}}
	}"#;
	let method = r#"{
		"jsonrpc":"2.0",
		"id":4,
		"method":"textDocument/hover",
		"params":{"textDocument":{"uri":"file:///a.oi"},"position":{"line":1,"character":12}}
	}"#;
	let stdout = session_with(&[(&[open], "publishDiagnostics"), (&[hover, method], r#""id":4"#)], &[]);
	let map = r#"map[U] :: fn(self; f: fn(T) U) []U {\nmap: fn([]int, fn(int) int) []int"#;
	assert!(stdout.contains(r#""value":"```oi\nn: []int\n```""#), "{stdout}");
	assert!(stdout.contains(map), "{stdout}");
}

#[test]
fn hover_shows_builtin_methods_and_loop_binds() {
	let open = r#"{
		"jsonrpc":"2.0",
		"method":"textDocument/didOpen",
		"params":{"textDocument":{"uri":"file:///a.oi","text":"E :: enum { a(int) b(int) }\nmain :: fn() {\n\txs := [1, 2]\n\tn := xs.len()\n\tloop x, i in xs do print(x + i + n)\n\tloop mut v in xs do v += 1\n\tmatch E.b.(3) { .a.(m) | .b.(m) => print(m) }\n\tbad: int = \"s\"\n}"}}
	}"#;
	let hover = |id: u32, line: u32, character: u32| {
		format!(
			r#"{{"jsonrpc":"2.0","id":{id},"method":"textDocument/hover","params":{{"textDocument":{{"uri":"file:///a.oi"}},"position":{{"line":{line},"character":{character}}}}}}}"#
		)
	};
	let hovers = [hover(4, 3, 10), hover(5, 4, 6), hover(6, 5, 10), hover(7, 6, 42)];
	let hovers = hovers.each_ref().map(String::as_str);
	let stdout = session_with(&[(&[open], "publishDiagnostics"), (&hovers, r#""id":7"#)], &[]);
	assert!(stdout.contains(r#"len: fn([]int) int"#), "{stdout}");

	for bind in ["x", "v", "m"] {
		assert!(stdout.contains(&format!(r"```oi\n{bind}: int\n```")), "{stdout}");
	}
}

#[test]
fn semantic_tokens_come_from_the_lexer_parser_and_scope() {
	let stdout = session(&[
		r#"{
			"jsonrpc":"2.0",
			"method":"textDocument/didOpen",
			"params":{"textDocument":{"uri":"file:///a.oi","text":"use math\n@test\nf :: fn(p: P) { # é\n\tn := math.sqrt(p.x)\n\tcomp if n { :ok }\n}\nP :: struct { x: int }\nx! \"a{1}b\"\n# a `fn`"}}
		}"#,
		r#"{
			"jsonrpc":"2.0",
			"id":2,
			"method":"textDocument/semanticTokens/full",
			"params":{"textDocument":{"uri":"file:///a.oi"}}
		}"#,
	]);

	// TODO: come up with a better way to convey this. it was fine when I had a few symbols but now it's really hard to work with
	// namespace `math`, decorator `@test`, declared fn `f` and param `p`, struct `P`, utf-16 comment `# é`, mutable `n`,
	// imported fn `sqrt`, property `.x`, comptime `if n` but not its body, atom `:ok`, declared field `x`, type `int`,
	// macro `x!`, interpolated `1`, backticked `fn`
	let data = "[0,0,3,1,0,0,4,4,17,0,1,0,1,6,0,0,1,4,6,0,1,0,1,9,1,0,2,2,4,0,0,3,2,1,0,0,3,1,7,1,0,3,1,14,0,0,5,3,0,0,1,1,1,10,5,0,2,2,4,0,0,3,4,17,0,0,5,4,9,0,0,5,1,7,0,0,2,1,11,0,1,1,4,1,0,0,5,2,1,8,0,3,1,10,12,0,4,3,5,0,2,0,1,14,1,0,2,2,4,0,0,3,6,1,0,0,9,1,11,1,0,3,3,13,0,1,0,2,8,0,0,3,3,2,0,0,3,1,3,0,0,1,3,2,0,1,0,5,0,0,0,5,2,1,0,0,2,1,0,0]";
	assert!(stdout.contains(data), "{stdout}");
}

#[test]
fn diagnostics_publish_on_open() {
	// never saved, so the check reads the overlay
	let stdout = session_until(
		&[r#"{
			"jsonrpc":"2.0",
			"method":"textDocument/didOpen",
			"params":{"textDocument":{"uri":"file:///a.oi","text":"main :: fn() {\n\tx: int = \"s\"\n}"}}
		}"#],
		"publishDiagnostics",
	);

	let diag = r#"{"diagnostics":[{"message":"expected int, got string\ndoes not match the declared type","range":{"end":{"character":13,"line":1},"start":{"character":10,"line":1}},"severity":1,"source":"oi"}],"uri":"file:///a.oi"}"#;
	assert!(stdout.contains(diag), "{stdout}");
}

#[test]
fn diagnostics_publish_a_timeout() {
	let open = r#"{
		"jsonrpc":"2.0",
		"method":"textDocument/didOpen",
		"params":{"textDocument":{"uri":"file:///a.oi","text":"x :: comp { n := 0; loop { if n < 0 { break } }; n }"}}
	}"#;
	let stdout = session_with(&[(&[open], "publishDiagnostics")], &[("OI_CHECK_TIMEOUT", "0")]);
	assert!(stdout.contains(r#""message":"check timed out""#), "{stdout}");
}
