use crate::helpers::*;

#[test]
fn ranges() {
	let src = oi! {
		grade :: fn(n: int) string {
			match n { ..18 => "minor", 18..=64 => "adult", 65.. => "elder" }
		}
		xs :: [1, 2, 3, 4]
		print(1..3, [..3], [..xs, 5])
		print(grade(2), grade(64), grade(65))
		print(xs[1..=2], xs[2..], xs[..])
		loop i in 2..=3 { print(i) }
	};
	check(
		src,
		[
			"1..3 [0, 1, 2] [1, 2, 3, 4, 5]",
			"minor adult elder",
			"[2, 3] [3, 4] [1, 2, 3, 4]",
			"2",
			"3",
		],
	);
}

#[test]
fn stepped_ranges() {
	let src = oi! {
		loop i in 0..2..=4 { print(i) }
		loop i in 3.. {
			if i == 5 { break }
			print(i)
		}
		loop i in 9..7.. {
			if i < 5 { break }
			print(i)
		}
	};
	check(src, ["0", "2", "4", "3", "4", "9", "7", "5"]);
}

#[test]
fn reversed_literal_span_warns() {
	assert!(run_streams("[..(4..2)]").1.contains("write `4..3..2`"));
	fail(["x := 4..2", "print(y)"], "undefined");
}

#[test]
fn stepped_pattern_and_membership() {
	check(
		[
			"print(4 in 0..2..10, 5 in 0..2..10)",
			r#"match 4 { 0..2..=4 => print("hit") }"#,
		],
		["true false", "hit"],
	);
}

#[test]
fn spreads_into_an_array() {
	check("[..(0..3), 7]", "[0, 1, 2, 7]");
	check("[..(10..8..0)]", "[10, 8, 6, 4, 2]");
}

#[test]
fn spreads_into_a_vararg() {
	let src = oi! {
		sum :: fn(xs: ..int) int {
			t := 0
			loop x in xs { t += x }
			t
		}
		print(sum(..(1..=4)))
	};
	check(src, "10");
}

#[test]
fn subscripts_with_a_range_value() {
	check(
		["xs :: [1 2 3 4]", "r := 1..-1", "print(xs[r], xs[1..], xs[..=1])"],
		"[2, 3] [2, 3, 4] [1, 2]",
	);
}

#[test]
fn spread_rejections() {
	fail_rt("[..(3..)]", "open span");
	fail_rt(["xs :: [1 2 3 4]", "r := 0..2..4", "print(xs[r])"], "strided");
	fail_rt("loop x in 0.0..1.0 do print(x)", "unstepped span");
}

#[test]
fn range_values() {
	let src = oi! {
		make :: fn(lo: int, hi: int) Span { lo..hi }
		r :: 0..4
		sum := 0
		loop i in r {
			sum = sum + i
		}
		loop i in r do sum += i
		print(-4..4, (1 + 1)..(2 + 3), make(3, 7), sum)
	};
	check(src, "-4..4 2..5 3..7 12");
}

#[test]
fn span_glue_and_precedence() {
	let src = oi! {
		xs :: [2, 3]
		print([1 ..xs], -2..2 ** 2, [1 2 3 4][1..])
	};
	check(src, "[1, 2, 3] -2..4 [2, 3, 4]");
	fail("print(2 ..= 5)", "`2..=5`");
	fail(["x := 1", "..", "print(x)"], "nowhere to spread");
	fail("r := ..true", "cannot spread bool");
	fail("print(0..2 + 1..3)", "a union is `|`");
	fail("print(0..2..10 | 3..5)", "stepped");
	fail("print(0.0..=1.0 - 0.5..2.0)", "inclusive float end");
	fail("print((..0)..3)", "never advances");
}

#[test]
fn prefix_spread_is_a_span() {
	let src = oi! {
		show :: fn(xs: ..int) { print(xs) }
		wide :: fn(r: Span) { print(r) }
		xs :: [1, 2]
		show(..=3, ..1)
		wide(..=2)
		span := ..(2..10)
		copy := ..xs
		print([..1..4], span, copy, (..2)..10, [..'c'].len())
	};
	check(src, ["[0, 1, 2, 3, 0]", "0..=2", "[1, 2, 3] 2..10 [1, 2] 0..2..10 99"]);
}

#[test]
fn range_bound_must_be_int() {
	fail("0..true", "must share a type");
}

#[test]
fn range_operators_stop_at_newline() {
	check(["x :: 1", "y :: 5", "print(x)", "..y", "print(x)"], ["1", "1"]);
}

#[test]
fn inclusive_ranges_keep_their_end() {
	let src = oi! {
		xs :: [1 2 3 4]
		r := 1..=-1
		lo, hi := 1, 2
		print(r, xs[r], 3 in 1..=3, 3 in 1..3, (3..2..=-1).collect(), xs[lo..=hi])
	};
	check(src, "1..=-1 [2, 3, 4] true false [3, 2, 1, 0, -1] [2, 3]");
}

#[test]
fn span_op_assign() {
	let src = oi! {
		xs := [1, 2, 3, 4]
		xs[..] += 1
		xs[1..] += xs[..3]
		g := [[1, 2], [3, 4]]
		g[1][..] *= 10
		i := 0
		at :: fn(mut i: int) int {
			i += 1
			i
		}
		xs[at(mut i)..] -= 1
		fs: [3]int = .[1, 2, 3]
		fs[1..] *= 2
		fs[..1] = [9]
		print(xs, g, i, fs)
		fs[..] = 0
	};
	check(src, "[2, 4, 6, 8] [[1, 2], [30, 40]] 1 [9, 4, 6]");
	assert_clean(src);
	fail_rt("xs := [1, 2, 3]; xs[1..] *= [2]", "lengths differ");
}

#[test]
fn scatter_writes() {
	let src = oi! {
		xs := [1 2 3 4 5 6]
		xs[0..2 | 4..5] = [7 8 9]
		xs[..[1, 3]] += 10
		xs[5.. | -6..1] = 0
		print(xs)
	};
	check(src, "[0, 18, 3, 14, 9, 0]");
	fail("xs := [1, 2, 3]; print(xs[0..1 | 2..3])", "xs.slices(spans)");
	fail("xs := [1, 2, 3]; print(xs[..[0, 2]])", "idx.map");
}

#[test]
fn spans_of_any_bound() {
	let src = oi! {
		lo: u8 = 250
		top: f64 = 2.0
		sum := 0
		loop x in lo..255 do sum += int.(x)
		loop c in 'a'..'d' do print(c)
		grid: Span[f64] = 0.0..top
		print(sum, grid, 1.0 in grid, 2.0 in grid, 3 in 0..2..8, 'b' in 'a'..='c')
	};
	check(src, ["a", "b", "c", "1260 0.0..2.0 true false false true"]);
	fail(["x: ?int = 1", "print(x..x)"], "cannot make a span of ?int");
}

#[test]
fn spans_take_their_type_from_context() {
	let src = oi! {
		size :: fn(n: u8) string {
			match n {
				..5 => "low",
				5..100 => "mid",
				_ => "high"
			}
		}
		u: u8 = 200
		r := ..
		print(
			u in 100..250,
			u in ..100,
			'b' in ..='z',
			2.0 in ..=1.0,
			size(3),
			size(50),
			size(200),
		)
		print(r, 3 in r, [1 2 3][..])
	};
	check(src, ["true false true false low mid high", "0.. true [1, 2, 3]"]);
}

#[test]
fn split_at() {
	let src = oi! {
		xs :: [10 20 30 40 50]
		left, right := xs[..2..]
		print(left, right, "hello"[..2..])
		print(..3.., [..3..])
	};
	check(src, [r#"[10, 20] [30, 40, 50] ("he", "llo")"#, "0..3 3.. [0..3, 3..]"]);
}

#[test]
fn spans_of_a_type() {
	let src = oi! {
		r: Span[u8] = 3..9
		low: Span[u8] = ..5
		full: Span[i8] = ..
		bytes := ..u8
		n: u8 = 7
		big := 300

		print(
			r,
			low,
			full,
			bytes,
			[..u8].len(),
			n in ..u8,
			big in ..u8,
			big.clamp(..u8),
			300 in ..u8,
		)
	};
	check(src, "3..9 0..5 -128..=127 0..=255 256 true false 255 false");
	fail("r := ..f64", "cannot spread float");
}

#[test]
fn uninit_bindings() {
	let src = oi! {
		n: int = ..
		x: f32 = ..
		buf: [65536]u8 = ..
		n = 2
		x = 1.5
		buf[3] = 7
		print(n, x, buf[3])
	};
	check(src, "2 1.5 7");
	fail("ok: bool = ..", "expected bool");
}

#[test]
fn spans_fill_arrays() {
	let src = oi! {
		bytes: []u8 = ..u8
		print([]int.(1..4), []rune.('a'..'c'), []u8.(..=2), bytes.len(), int.[1, ..2])
		print([]f64.(0..2), [0.5, ..2])
	};
	check(
		src,
		["[1, 2, 3] [a, b] [0, 1, 2] 256 [1, 0, 1]", "[0.0, 1.0] [0.5, 0.0, 1.0]"],
	);
}

#[test]
fn spans_into_names() {
	let src = oi! {
		a, b, c := ..
		d, e := 5..
		f, g: u8 = ..
		h, i: u8 = 3..9
		r := 7..
		j, k: int = r
		print(a, b, c, d, e, f + g, h, i, j, k)
	};
	check(src, "0 1 2 5 6 1 3 4 7 8");
	fail("a, b, c := 3..5", "3 names cannot destructure this span");
	fail_rt(["r := 0..2", "a, b, c := r"], "3 names cannot destructure 0..2");
}
