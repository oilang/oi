use crate::helpers::*;
use indoc::indoc;

#[test]
fn instantiations() {
	let src = indoc! {"
		max[T] :: fn(a: T, b: T) T {
			if a > b { a } else { b }
		}
		fact[T] :: fn(n: T) T {
			if n <= 1 { 1 } else { n * fact(n - 1) }
		}
		is_even[T] :: fn(n: T) bool {
			if n == 0 { true } else { is_odd(n - 1) }
		}
		is_odd[T] :: fn(n: T) bool {
			if n == 0 { false } else { is_even(n - 1) }
		}
		print(max(3, 7), max(3.5, 1.2), max[int](3, 7), fact(5), is_even(10))
	"};
	check(src, "7 3.5 7 120 true");
}

#[test]
fn first_of_array() {
	let src = indoc! {"
		first[T] :: fn(xs: []T) ?T {
			if xs.len() == 0 { ?T.(none) } else { ?T.(xs[0]) }
		}
		first([1, 2, 3])
	"};
	check(src, "some.(1)");
}

#[test]
fn infer_from_map() {
	let src = indoc! {r#"
		pick[K, V] :: fn(m: [K]V, key: K) V { m[key] }
		size[K, V] :: fn(m: [K]V) int { m.len() }
		m := ["a" = 1.5, "b" = 2.5]
		(pick(m, "b"), size(m), size([1 = true]))
	"#};
	check(src, "(2.5, 2, 1)");
}

#[test]
fn omitted_return_type_is_unit() {
	let src = indoc! {r#"
		show[T] :: fn(x: T) { print("{x}") }
		show(1)
		show(2.5)
		show((1, "a"))
		show((true, false))
	"#};
	check(src, ["1", "2.5", r#"(1, "a")"#, "(true, false)"]);
}

#[test]
fn rejections() {
	fail(
		indoc! {r#"
			max[T] :: fn(a: T, b: T) T { if a > b { a } else { b } }
			max(1, "a")
		"#},
		"bound to both",
	);
	fail(["noret[T] :: fn(x: T) { x }", "noret(1)"], "expected ()");
	fail(
		[
			"max[T] :: fn(a: T, b: T) T { if a > b { a } else { b } }",
			"max[int, string](3, 7)",
		],
		"expects 1 type argument",
	);
	fail(
		["add :: fn(a: int, b: int) int { a + b }", "add[int](3, 7)"],
		"is not generic",
	);
}

#[test]
fn explicit_and_default_args() {
	let src = indoc! {r#"
		none_of[T] :: fn() ?T { ?T.(none) }
		dnone_of[T :: int] :: fn() ?T { ?T.(none) }
		id[T :: int] :: fn(x: T) T { x }
		print(none_of[int](), dnone_of(), id("a"), dnone_of[string]())
	"#};
	check(src, "none none a none");
}

#[test]
fn expected_type_fills_type_params() {
	let src = indoc! {"
		one[T :: int] :: fn() T do 1
		some_zero[T] :: fn() ?T { ?T.(T.{}) }
		id[T] :: fn(x: T) T do x
		Money :: struct { cents: int }
		Money : From[int] < {
			from :: fn(n: int) Self { Money.{ n * 100 } }
		}
		v: float = one()
		w: ?int = some_zero()
		m: Money = id(5)
		print(v / 2, one() / 2, w, m.cents)
	"};
	check(src, "0.5 0 some.(0) 500");
}

#[test]
fn grouped_type_params() {
	let src = indoc! {"
		Grid[R, C: int] :: struct { cells: [R][C]float }
		pair[A, B :: int] :: fn() (?A, ?B) { (?A.(none), ?B.(none)) }
		print(Grid[2, 3].{}.cells[0].len(), pair())
	"};
	check(src, "3 (none, none)");
}

#[test]
fn default_value_args() {
	let src = indoc! {"
		g[T] :: fn(x: ?T = none) bool { x == none }
		h[T] :: fn(a: T, b: T = a) T { b }
		print(g[int](), g(5), h(4))
	"};
	check(src, "true false 4");
}

#[test]
fn bounds() {
	let src = indoc! {"
		biggest[T: Cmp] :: fn(a: T, b: T) T {
			if a > b { a } else { b }
		}
		biggest(3, 7)
	"};
	check(src, "7");
	check(["Cmp :: trait {}", "int :< Cmp", src], "7");
	fail(["Cmp :: trait {}", src], "does not claim");
	fail(src.replace("Cmp", "Cpm").as_str(), "unknown trait");
	check(src.replace("3, 7", r#"(1, "b"), (1, "a")"#).as_str(), r#"(1, "b")"#);
}

#[test]
fn local_bounded_generic() {
	let src = oi! {
		f :: fn() {
			fact[T: Integer] :: fn(n: T) T { if n <= 1 do 1 else do n * fact(n - 1) }
			if true {
				print(fact(5), fact(u8.(3)))
				fact := fn(n: int) int { n + 100 }
				print(fact(1))
			}
			print(fact(1))
		}
		f()
	};
	check(src, ["120 6", "101", "1"]);
}

#[test]
fn static_call_through_a_bound() {
	let src = indoc! {r#"
		Maker :: trait {
			make: fn() Self
			tag :: fn() string { "made" }
		}
		A :: struct { n: int }
		A : Maker < { make :: fn() Self { .{ n = 1 } } }
		build[T: Maker] :: fn() T { print T.tag(); T.make() }
		print(build[A]().n)
	"#};
	check(src, ["made", "1"]);
}

#[test]
fn static_call_on_an_array_bound_param() {
	let src = indoc! {r#"
		empty[T] :: fn(xs: T) bool { T.is_empty(xs) }
		print(empty([1, 2]))
	"#};
	check(src, "false");
}
