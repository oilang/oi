use crate::helpers::*;

#[test]
fn tuple_bind() {
	let src = indoc! {r#"
		pair :: fn() (int, int) { (10, 20) }
		(foo, bar) :: ("food", "bard")
		(c, d) :: pair()
		(a, b) := (1, 2)
		a = a + b
		print(foo, bar, c + d, a)
		(a, b) = (b, a)
		print(a)
		(e, _) :: (1, 2)
		[_ f] :: [1 2]
		print(e, f)
		(a, b)
	"#};
	check(src, ["food bard 30 3", "2", "1 2", "(2, 3)"]);
}

#[test]
fn fail_tuple_bind() {
	fail("(a, b, c) :: (1, 2)", "fields");
	fail("(a, b) :: 5", "cannot destructure");
	fail(["(a, b) :: (1, 2)", "(a, b) = (3, 4)"], "immutably bound");
}

#[test]
fn name_binds_once() {
	fail("(n, n) := (1, 2)", "`n` is bound twice");
	fail("if \"{x} {x}\" := \"a a\" do print(x)", "`x` is bound twice");
	fail("f :: fn(a: int, a: int) { }", "duplicate argument `a`");
	check(
		r#"print(("{x} {(x)}" := "a a"), ("{x} {(x)}" := "a b"))"#,
		r#"some.("a") none"#,
	);

	let pins = "print(match (1, 5) { (_, (n)) => 1, _ => 0 }, ((a, (a)) := (1, 1)), ((a, (a)) := (1, 2)))";
	check(["n := 5", pins], "1 some.(1) none");
	fail(r#"print(("{(y)} {y}" := "a a"))"#, "undefined variable `y`");
}

#[test]
fn tuple_reassign_struct_in_loop() {
	let src = indoc! {r#"
		Box :: struct { words: []string }
		make :: fn(text: string) (Box, int) {
			(Box.{ text.split(" ") }, 1)
		}
		(box, n) := make("a b")
		loop i in 0..3 { (box, n) = make("c d") }
		print(box.words[1], n)
	"#};
	check(src, "d 1");
}

#[test]
fn loose_commas() {
	let src = indoc! {r#"
		get_coords :: fn() (int, int) { (7, 2) }
		(lat long) :: get_coords()
		(a, b) := (lat long)
		(a b) = (b a)
		loop (x y) in [(1 2)] { print(x + y) }
		match (a b) { (l r) => print(l - r), }
	"#};
	check(src, ["3", "-5"]);
}

#[test]
fn struct_bind() {
	let src = indoc! {"
		Point :: struct { x: int, y: int }
		Point.{ x, y = b } :: Point.{ 1, 2 }
		Point.{ y = _, x = c } :: Point.{ 1, 2 }
		x + b + c
	"};
	check(src, "4");
	let src = indoc! {"
		Point :: struct { x: int, y: int }
		Point.{ x } := Point.{ 1, 2 }
		x = x + 1
		x
	"};
	check(src, "2");
}

#[test]
fn fail_struct_bind() {
	fail(
		["Point :: struct { x: int }", "Point.{ z } :: Point.{ 1 }"],
		"no field `z`",
	);
	fail(["Point :: struct { x: int }", "Point.{ x } :: 5"], "cannot destructure");
}

#[test]
fn array_bind() {
	let src = indoc! {"
		[a b] :: [1 2 3]
		a + b
	"};
	check(src, "3");
	let src = indoc! {"
		[x] := int.[7]
		x = x + 1
		x
	"};
	check(src, "8");
}

#[test]
fn rest_patterns() {
	let src = oi! {
		[first, ..rest] := [1 2 3]
		[f .. l] := [1 2 3]
		[a, .., y, z] :: ["a" "b" "c" "d"]
		(t, .., u) :: (1, "x", 2.0, 'c')
		print(first, rest, f, l, a, y, z, t, u)
		print(match [1 2 3] { [f .. l] => l, _ => 0 })
	};
	check(src, ["1 [2, 3] 1 3 a c d 1 c", "3"]);
}

#[test]
fn assign_through_pattern() {
	let src = indoc! {"
		Point :: struct { x: int, y: int }
		x := 0
		Point.{ x } = Point.{ 1, 2 }
		x
	"};
	check(src, "1");
}

#[test]
fn fail_array_bind() {
	fail_rt("[a b] :: [1]", "out of range");
	fail("[a b] :: 5", "cannot destructure");
}

#[test]
fn param_patterns() {
	let src = indoc! {"
		f :: fn((a, b): (int, int), k: int) int { (a + b) * k }
		print(f((1, 2), 10))
	"};
	check(src, "30");
}

#[test]
fn multi_assign_places() {
	let src = indoc! {"
		P :: struct { x: int, y: int }
		p := P.{1, 2}
		xs := [0 0]
		p.x, p.y = p.y, p.x
		n := 0
		n, xs[1] = 5, 6
		print(p.x, p.y, n, xs)
		pair :: fn() (int, int) { (7, 8) }
		p.x, xs[0] = pair()
		print(p.x, xs)
		x : f32 = 0
		buf : [2]u8 = .[]
		n, x, buf[1] = 2, 1.5, 7
		x, n = 2.5, n + 1
		print(n, x, buf)
	"};
	check(src, ["2 1 5 [0, 6]", "7 [8, 6]", "3 2.5 [0, 7]"]);
}
