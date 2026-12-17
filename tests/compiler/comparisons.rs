use crate::helpers::*;

#[test]
fn compares() {
	check(
		oi! {
			print(2 == 2, 2 != 3, 2 < 3, 2 > 3, 3 <= 3, 2 >= 3)
			print(1.5 < 2.0, true == true, 1.0 == 1, 1 == 1.0, 1 < 2.0)
			print(1 + 2 < 2 + 2, 1 < 2 == 3 < 4, (1 < 2) == (3 < 4))
			print((1, 2) < (1, 3), (2, 0) <= (1, 9), ("a", 2) > ("a", 1), (1, (2, "x")) >= (1, (2, "y")))
		},
		[
			"true true true false true false",
			"true true true true true",
			"true false true",
			"true false true false",
		],
	);
}

#[test]
fn mismatched_types() {
	fail(r#"1 < "x""#, "cannot compare");
}

#[test]
fn option_against_none_skips_payload_eq() {
	check(
		indoc! {"
			J :: :null | int | []J
			B :: struct { j: J }
			o: ?B = none
			p: ?B = B.{j = 1}
			print(o == none, o != none, p == none, p != none)
		"},
		["true false false true"],
	);
}

#[test]
fn recursive_types_compare() {
	check(
		oi! {
			J :: :null | int | []J
			a: J = [1 [2 :null], [[3]]]
			b: J = [1 [2 :null], [[3]]]
			c: J = [1 [2 :null], [[4]]]
			seen := [J]int.{}
			seen[a] = 1
			print(a == b, a == c, a != c, seen[b])
		},
		["true false true 1"],
	);
}

#[test]
fn comparisons_chain() {
	check(
		oi! {
			Mid :: struct { at: int }
			mid :: fn(at: int) Mid { print("mid"); Mid.{ at } }
			x, y := true, false
			print(
				1 < mid(2).at <= 2,
				3 < mid(2).at < 1,
				0 <= 1 < 2 == 2,
				x == y == false,
			)
		},
		["mid", "mid", "true false true false"],
	);
}
