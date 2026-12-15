use crate::helpers::*;

#[test]
fn match_literals() {
	let src = indoc! {r#"
		os :: fn(s: string) string {
			match s {
				"darwin", "macos" => "Apple",
				"linux" => "Linux",
				_ => "other",
			}
		}
		print(os("linux"))
		print(os("macos"))
		print(os("darwin"))
		print(os("plan9"))
		label :: match 2 {
			1 => "one",
			2 => "two",
			_ => "other",
		}
		print(label)
		match "linux" {
			"linux" => "penguin",
		}
	"#};
	check(src, ["Linux", "Apple", "Apple", "other", "two", "penguin"]);
}

#[test]
fn match_else_tail() {
	let src = indoc! {r#"
		name :: fn(n: int, dim: bool) string {
			match n { 0 => "none", 1 => "one" }
			else if dim { "dim" }
			else do "many"
		}
		print(name(1, false), name(5, true), name(5, false))
		print(if true do match 3 { 1 => 1 } else do 3)
	"#};
	check(src, ["one dim many", "3"]);
}

#[test]
fn match_no_else_miss() {
	check("match 5 { 1 => 10, }", "0");
	check(r#"match "x" { "y" => "yes", }"#, "");
}

#[test]
fn match_true_as_if_chain() {
	let src = indoc! {r#"
		x :: 7
		match true {
			x < 5 => "small",
			x < 10 => "medium",
			_ => "large",
		}
	"#};
	check(src, "medium");
}

#[test]
fn match_wildcard() {
	check(r#"match 5 { 1 => "one", _ => "other" }"#, "other");
	let src = indoc! {r#"
		Color :: enum { red green blue }
		match Color.blue {
			.red => 1,
			_ => 9,
		}
	"#};
	check(src, "9");
}

#[test]
fn match_range() {
	let src = indoc! {r#"
		age :: 18
		print(match age {
			0..18 => "minor",
			18..65 => "adult",
			_ => "senior",
		})
		print(('5' is '0'..='9', '9' is '0'..'9'))
		match n := 15 { 0..18 => n, _ => 0 }
	"#};
	check(src, ["adult", "(true, false)", "15"]);
}

#[test]
fn match_range_unsigned() {
	let src = indoc! {r#"
		x: u8 = 200
		match x {
			..3 => print("lo"),
			128..=255 => print("hi"),
			_ => print("mid")
		}
		big: u64 = 9223372036854775808
		print(match big {
			5..=100 => "mid",
			101.. => "hi",
			_ => "none",
		})
	"#};
	check(src, ["hi", "hi"]);
}

#[test]
fn match_destructure() {
	let src = oi! {
		Point :: struct { x: int, y: int }
		print(match (3, 4) { (x, y) => x + y, })
		print(match Point.{ x = 3, y = 4 } { Point.{ y = b, x } => x + b, })
		print(match Point.{ x = 3, y = 4 } { .{ y = b, x } => x * b, })
		print(match [3, 4] { [x, y] => x + y, })

		f :: fn(xs: []int) string {
			match xs {
				[x] => "{x}",
				[x, ..mid, y] => "{x} {mid} {y}",
				_ => "none"
			}
		}
		print(f([]), f([1 2]), f([1 2 3 4]))

		match [1, 2, 3] {
			[x, y] => 0,
			_ => 99,
		}
	};
	check(src, ["7", "7", "12", "7", "none 1 [] 2 1 [2, 3] 4", "99"]);
}

#[test]
fn match_sub_patterns() {
	let src = indoc! {r#"
		print(match 1, 0 {
			(0, 0) => "both",
			(_, 0) => "b",
			_ => "none"
		})
		o: ?(int, int) = .some.((7, 2))
		match o {
			.some.((0, y)) => print(y),
			.some.((x, 1..3)) => print("near", x),
			_ => print("other")
		}
	"#};
	check(src, ["b", "near 7"]);
	check(
		oi! {
			o: ?(?int, int) = .some.((.none, 4))
			match o {
				.some.((.some.(a), b)) => a + b,
				.some.((.none, b)) => b,
				.none => 0,
			}
		},
		"4",
	);
	fail(
		"n: ?int = .none; match n { .some.(0) => 1, .none => 2 }",
		"missing: some",
	);

	let src = indoc! {r#"
		User :: struct { name: string, age: int }
		greet :: fn(u: User) string do match u {
			User.{ age = 0..18 } => "minor: {u.name}",
			_ => "adult"
		}
		print(greet(User.{ name = "kid", age = 9 }), greet(User.{ name = "old", age = 40 }))
		Shape :: enum {
			circle { radius: int }
			point
		}
		match Shape.circle.{ radius = 0 } {
			.circle.{ radius = 0 } => "dot",
			.circle.{ radius } => "{radius}",
			.point => ""
		}
	"#};
	check(src, ["minor: kid adult", "dot"]);
}

#[test]
fn match_errors() {
	fail(
		r#"match "s" { 0..5 => 1, _ => 2 }"#,
		"cannot search string in core::Span",
	);
	fail("match (1, 2) { (a, b, c) => a, }", "pattern binds 3 names");
	fail(
		["x: ?int = 1", "match .some.(n) := x { _ => print(1) }"],
		"a `match` header can't refute",
	);
	fail(
		[
			"Point :: struct { x: int, y: int }",
			"match Point.{ x = 1, y = 2 } { Point.{ z } => z, }",
		],
		"no field `z`",
	);
	fail(
		[
			"Color :: enum { red green blue }",
			"match Color.red { .red => 1, .green => 2, }",
		],
		"non-exhaustive match, missing: blue",
	);
	fail(r#"match 1 { 1 => "str", _ => 2 }"#, "mismatched types");
	fail(r#"match 1 { "str" => 1, }"#, "type mismatch");
	fail("match 1 { 1 => 2, else => 3 }", "`else =>` isn't an arm");
}

#[test]
fn match_arm_chain_across_lines() {
	let src = indoc! {"
		C :: struct { r: int }
		C :< { area :: fn(self) int { self.r * self.r } }
		c :: C.{r = 3}
		match true {
			true => c
				.area(),
			_ => 0
		}
	"};
	check(src, "9");
}

#[test]
fn payload_bind_is_independent_copy() {
	let src = indoc! {"
		Box :: enum { empty has([]int) }
		b :: Box.has.([1])
		v := match b {
			.has.(x) => x,
			.empty => [0],
		}
		v << 99
		match b {
			.has.(x) => x,
			.empty => [0],
		}
	"};
	check(src, "[1]");
}

#[test]
fn bare_name_binds_propagator_payloads() {
	let src = indoc! {"
		o :: ?int.(42)
		match o { n => n, _ => -1 }
	"};
	check(src, "42");
	check(["o :: ?int.(none)", "match o { n => n, _ => -1 }"], "-1");

	let src = indoc! {"
		r :: !int.(42)
		match r { v => v, _ => -1 }
	"};
	check(src, "42");
}

#[test]
fn fallthrough() {
	let src = indoc! {r#"
		f :: fn(n: int) {
			match n {
				1 => { print("one"); fallthrough },
				2 => print("two"),
				3 => { print("three"); fallthrough },
				_ => print("other"),
			}
		}
		f(1)
		f(2)
		f(3)
	"#};
	check(src, ["one", "two", "two", "three", "other"]);

	fail("match 1 { 1 => { fallthrough; 2 } _ => 3 }", "last statement");
	fail("match 1 { 1 => fallthrough }", "last arm");
	fail("match (1, 2) { _ => fallthrough, (a, b) => a }", "binds names");
}

#[test]
fn match_bind_header() {
	let src = indoc! {"
		count :: fn() int { 3 }
		match n := count() { 0 => print(0), _ => print(n + 1) }
		match n := 0 { 0 => print(n), _ => () }
	"};
	check(src, ["4", "0"]);
	fail(["match n := 2 { _ => () }", "print(n)"], "undefined variable `n`");
}

#[test]
fn match_arm_guard() {
	let src = indoc! {r#"
		loop i in 2..5 {
			x: ?int = i
			print(match x { .some.(n) if n > 3 => "big", .some.(n) => "small {n}", .none => "none" })
		}
	"#};
	check(src, ["small 2", "small 3", "big"]);
	fail(
		r#"x: ?int = 4; match x { .some.(n) if n > 3 => (), .none => () }"#,
		"missing: some",
	);
}

#[test]
fn match_comma_subject_is_tuple() {
	let src = indoc! {r#"
		a :: 3
		b :: 4
		match a, b {
			(x, y) => x * y,
		}
	"#};
	check(src, "12");
}

#[test]
fn match_without_subject() {
	let src = indoc! {r#"
		x :: 7
		match {
			x < 5 => "small",
			x < 10 => "medium",
			_ => "large",
		}
	"#};
	check(src, "medium");
}

#[test]
fn match_nested_binds_cover_variants() {
	let src = indoc! {r#"
		P :: struct { x: (int, int), y: int }
		pair: ?(int, int) = .some.((1, 2))
		print(match pair {
			.some.((x, y)) => x + y,
			.none => 0
		})
		point: ?P = .some.(P.{ x = (3, 4), y = 5 })
		print(match point {
			.some.(P.{ x = (a, b), y }) => a + b + y,
			.none => 0
		})
	"#};
	check(src, ["3", "12"]);
}

#[test]
fn is_pattern() {
	let src = r#"
		x := 3
		o: ?int = 3
		c: :a | :b = :b
		a: any = "s"
		print(
			x is 1..5 && x !is 3,
			o is .some.(3),
			(x, 2) is (3, _),
			x is _,
			c is :b && c !is :a,
			x is 3 | 4 && o is .none | .some && c is :a | :b && a is int | string,
			o is .some.(1 | 3) && ((1, 2), x) is ((1, 0) | (1, 2), 3) && x is 7..9 | 2..=3,
			match c {
				is :a | :b => match x {
					1 | 2 => 1,
					_ => 2
				},
			},
		)
	"#;
	check(src, "false true true true true true true 2");
}

#[test]
fn alternatives_bind() {
	let src = oi! {
		E :: enum { a(int) b(int) c }
		swap :: fn(p: (int, int)) int do match p {
			(x, 0) | (0, x) => x,
			_ => -1
		}
		pick :: fn(o: ?E) int do match o {
			.some.(.a.(n) | .b.(n)) => n,
			_ => -1
		}
		print(swap((3, 0)), swap((0, 4)), swap((1, 1)), pick(.some.(E.b.(7))))
	};
	check(src, "3 4 -1 7");
	fail(
		"match (1, 2) { (x, 0) | (0, y) => 1, _ => 2 }",
		"`y` isn't bound in every alternative",
	);
}

#[test]
fn is_pattern_ignores_names() {
	fail(
		["o: ?int = .none", "o is .some.(a)", "print(a)"],
		"to bind `a`, use `P := x`",
	);
}

#[test]
fn covered_match_needs_no_zero() {
	let src = indoc! {r#"
		P :: struct { a: int }
		f :: fn(n: int) !?P {
			match n { 0 => return none, _ => P.{ a = n } }
		}
		g :: fn(o: ?int) !?P {
			match o { .none => return none, .some => P.{} }
		}
		print(f(2), g(none))
	"#};
	check(src, "ok.(some.(P.{a = 2})) ok.(none)");
}

#[test]
fn string_patterns() {
	let src = oi! {
		if "{noun} is {adj}" := "dog is fast" do print(adj, noun)
	};
	check(src, "fast dog");

	let src = oi! {
		n :: 2
		lines: []?string = ["p=2,3", none, "p=1,3", "p=1"]
		loop line in lines {
			match line {
				.some.("p={(n)},{y}") => print("two then", y),
				.some.("p={x},{_}") => print("p", x),
				_ => print("miss"),
			}
		}
		loop "{k}={v}" in ["a=1", "b", "c=3"] do print(k + v)
		if "{a}-{(a)}-{b}" := "3-3-x" do print(a, b)
	};
	check(src, ["two then 3", "miss", "p 1", "miss", "a1", "c3", "3 x"]);
	fail(r#"match "ab" { "{x}{y}" => 1, _ => 2 }"#, "adjacent holes");
}

#[test]
fn typed_holes() {
	let src = oi! {
		P :: struct { x: int, y: int }
		Cmp : rune : enum { lt = '<', gt = '>' }
		P : TryFrom[string] < {
			try_from :: fn(s: string) !Self {
				"{x: int},{y: int}" := s or return error("not a point")
				P.{ x, y }
			}
		}
		say :: fn(line: string) string {
			match line {
				"add {n: int}" => (n * 2).str(),
				"at {p: P}" => (p.x + p.y).str(),
				"at {s: string}" => s,
				"{a: int}-{b: int}{unit}" => "{a - b}{unit}",
				"{a: int} {op: rune} {b: int}" => "{op}{a + b}",
				"{a: int}{cmp: Cmp}{b: int}" => "{cmp}",
				_ => "miss",
			}
		}
		print(say("add 21"), say("add x"), say("at 3,4"), say("at 3,x"), say("-1-2kg"), say("1 + 2"), say("1<2"), say("1=2"))
	};
	check(src, ["42 miss 7 3,x -3kg +3 lt miss"]);
}
