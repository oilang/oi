use crate::helpers::*;

#[test]
fn unwraps_or_falls_back() {
	let src = indoc! {r#"
		print(?int.(none) or { -1 })
		print(!int.(error("oops")) or { -1 })
		print(?int.(42) or { -1 })
		x :: !int.(42) or {
			print("ran")
			9
		}
		x
	"#};
	check(src, ["-1", "-1", "42", "42"]);
}

#[test]
fn dollar_is_error_message() {
	let src = indoc! {r#"
		!int.(error("boom")) or {
			print($)
			9
		}
	"#};
	check(src, ["boom", "9"]);
}

#[test]
fn fallback_can_diverge() {
	let src = indoc! {"
		unwrap_or_bail :: fn(o: ?int) int {
			v :: o or { return -1 }
			v
		}
		f :: fn(o: ?int) int {
			y := o or return 0
			z := match o { .none => return 0, .some.(v) => v }
			y + z
		}
		print(unwrap_or_bail(?int.(none)))
		print(unwrap_or_bail(?int.(42)))
		f(?int.(none)) + f(?int.(2))
	"};
	check(src, ["-1", "42", "4"]);
}

#[test]
fn diverging_fallback_ends_at_semicolon() {
	let src = indoc! {"
		f :: fn(o: ?int) {
			loop { y := o or break; print(y); break }
			y := o or return; print(y)
		}
		f(?int.(1))
		f(?int.(none))
	"};
	check(src, ["1", "1"]);
}

#[test]
fn bare_return_in_result_fn_is_ok() {
	let src = indoc! {"
		f :: fn(o: ?int) !() {
			v :: o or return
			print(v)
		}
		f(?int.(1)) or {}
		f(?int.(none)) or { print(0) }
	"};
	check(src, "1");
}

#[test]
fn or_none_flattens_to_option() {
	let src = indoc! {r#"
		half :: fn(n: int) !int { if n % 2 == 0 { return n / 2 }; error("odd") }
		print(half(4) or none, half(3) or none)
		o: ?int = 3
		print(o or none, none == o)
	"#};
	check(src, ["some.(2) none", "some.(3) false"]);
}

#[test]
fn or_custom_error_body_flattens() {
	let src = indoc! {r#"
		Bad :: struct { line: int }
		Bad : Error < { message :: fn(self) string do "bad at {self.line}" }
		half :: fn(n: int) !int { if n % 2 == 0 do return n / 2; error("odd") }
		r := half(3) or Bad.{ line = 1 }
		print(r)
	"#};
	check(src, r#"err.("bad at 1")"#);
}

#[test]
fn fallback_can_panic() {
	check(r#"!string.("hi") or { panic!("boom") }"#, "hi");
	fail_rt(r#"!string.(error("boom")) or { panic!("boom") }"#, "panic: boom");
	fail_rt(r#"!string.(error("boom")) or panic!("boom")"#, "panic: boom");
}

#[test]
fn type_errors() {
	fail(
		r#"?int.(42) or { "wrong" }"#,
		"or` branches have mismatched types: int and str",
	);
	fail("42 or { 0 }", "needs a `?T`/`!T` value");
}

#[test]
fn and_maps_the_happy_path() {
	let src = indoc! {r#"
		half :: fn(n: int) ?int { if n % 2 == 0 { return n / 2 }; none }
		print(?int.(4) and $ * 10 or -1)
		print(?int.(4) and half($) and half($) or -1)
		print(?int.(6) and half($) and half($) or -1)
		print(!int.(error("boom")) and "{$}" or { $.message() })
	"#};
	check(src, ["40", "1", "-1", "boom"]);

	let src = indoc! {"
		NetError :: enum { timeout refused }
		fetch :: fn() Result[int, NetError] { 1 }
		load :: fn() !int { fetch() and !int.($) }
		load()
	"};
	fail(src, "does not claim Error");
	fail("?int.(1) and !int.($)", "cannot mix `?T` and `!T`");
}

#[test]
fn bool_flows() {
	let src = oi! {
		loop i in ..9 {
			i % 2 == 0 or continue
			i > 4 and break
			i > 2 and print(i)
		}
		print(true and 3, false and 3)
	};
	check(src, ["4", "some.(3) none"]);
	fail("1 > 0 and 2 > 1", "use `&&`");
	fail("1 > 0 or (2 > 1)", "use `||`");
}

#[test]
fn pipeline_is_a_try_scope() {
	let src = indoc! {r#"
		E1 :: enum { a }
		E1 :< Error
		f :: fn(x: int) E1!int { if x > 0 do return E1.a; x }
		h :: fn(x: int) !int { if x > 2 do return error("h"); x }
		print(5 |> h? |> f? or { print($.message()); 0 })
		print(1 |> h? |> f? or { print($.message()); 0 })
	"#};
	check(src, ["h", "0", "a", "0"]);

	let src = indoc! {"
		o :: fn(x: int) ?int { x }
		h :: fn(x: int) !int { x }
		0 |> o? |> h? or -1
	"};
	fail(src, "cannot catch both `?T` and `!T`");
}

#[test]
fn chains_through_fallible_bodies() {
	let src = indoc! {r#"
		find :: fn(id: int) ?int { if id == 1 { return 10 }; none }
		print(find(2) or find(1) or 3)
		print(find(1) or error("missing") or -1)
		find(2) or error("missing") or { print($); -1 }
	"#};
	check(src, ["10", "10", "missing", "-1"]);
}

#[test]
fn bare_name_is_a_value() {
	let src = oi! {
		x: ?int = none
		y: ?int = 2
		name := 3
		print(x or name, y and name)
	};
	check(src, ["3 some.(3)"]);
}
