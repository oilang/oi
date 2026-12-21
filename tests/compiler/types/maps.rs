use crate::helpers::*;
use indoc::indoc;

#[test]
fn set_get() {
	check(
		indoc! {r#"
			m: [string]int
			e: [string]int = []
			n: [int]string
			m["one"] = 1
			m["two"] = 2
			m["one"] = 10
			e["one"] = 1
			n[1] = "a"
			print(m["one"] + m["two"], e["one"], n[1])
		"#},
		"12 1 a",
	);
}

#[test]
fn set_through_field() {
	let src = indoc! {r#"
		S :: struct { m: [string]int }
		S :< { put :: fn(mut self; k: string) { self.m[k] = 1 } }
		s := S.{ m = [] }
		s.m["a"] = 2
		t := s
		s.put("b")
		print(s.m, t.m)
	"#};
	check(src, r#"["a" = 2, "b" = 1] ["a" = 2]"#);
	assert_clean(src);
}

#[test]
fn generic_fn_type_param_as_map_key() {
	check(
		indoc! {r#"
			get[K] :: fn(m: [K]int, k: K) int { m[k] }
			m: [string]int
			m["a"] = 5
			get(m, "a")
		"#},
		"5",
	);
}

#[test]
fn dot_brace_map_syntax_is_gone() {
	fail("Map.{ one = 1 }", "unknown struct");
	fail(r#"Map[string, int].{"x"}"#, "unknown type `Map`");
}

#[test]
fn len_keys_values() {
	check(
		indoc! {r#"
			m: [string]int
			m["a"] = 1
			m["b"] = 2
			m["c"] = 3
			(m.len(), m.keys.len(), m.values.len(), m.keys.contains("b"), m.values.contains(2))
		"#},
		"(3, 3, 3, true, true)",
	);
}

#[test]
fn prints_literal_shaped() {
	let src = indoc! {r#"
		m := ["a" = ["b"]]
		s: [string]() = .["c"]
		spans: [int]() = .[1..3, 7..=9]
		print(m, s, m.str(), spans)
	"#};
	check(src, r#"["a" = ["b"]] {"c"} ["a" = ["b"]] {1 2 7 8 9}"#);
	assert_eq!(leaks(src), 0);
}

#[test]
fn rune_keys() {
	check("m: [rune]int = .{}; m['☃'] = 2; (m['☃'], 'a' in m)", "(2, false)");
	check("m: [rune]int = .{}; assert! 'a' !in m", "");
}

#[test]
fn compound_keys() {
	let src = oi! {
		E :: enum { a(int) b(string) }
		S :: struct { name: string, at: (int, int) }
		m: [(string, int)]int
		m[("a", 1)] = 5
		m[("a", 1)] += 1
		m[("b", 2)] = 7
		n := m
		m.delete[("b", 2)]
		s: [S]E
		s[S.{name = "x", at = (1, 2)}] = E.b.("y")
		e: [E]int
		e[E.a.(1)] = 3
		visited: [(int, int)]()
		visited << (1, 2) << (1, 2)
		print(m, n.len(), s, e[E.a.(1)], visited, (1, 2) in visited, (2, 1) in visited)

		arrays: [[]int]int
		k := [1, 2]
		arrays[k] = 1
		k[0] = 9
		arrays[[]] += 2
		seen: [[2][]u8]()
		seen << .[[1], []] << .[[1], []]
		maps: [[string]?string]any
		maps[["a" = none]] = 1
		maps[["a" = "b"]] = "c"
		print(arrays, seen, maps, maps[["a" = none]])
	};
	check(
		src,
		[
			r#"[("a", 1) = 6] 2 [S.{name = "x", at = (1, 2)} = b.("y")] 3 {(1, 2)} true false"#,
			r#"[[1, 2] = 1, [] = 2] {[[1], []]} [["a" = none] = 1, ["a" = some.("b")] = "c"] 1"#,
		],
	);
	assert_clean(src);
}

#[test]
fn custom_eq_key_fails() {
	let src = oi! {
		P :: struct { x: int }
		P : Eq < { eq :: fn(self, other: Self) bool { true } }
		[P.{x = 1} = 2]
	};
	fail(src, "a custom `Eq` has no hash to match");
}

#[test]
fn wrong_key_or_value_type() {
	fail(["m: [string]int", "m[1]"], "expected string key");
	fail(["m: [string]int", r#"m["a"] = "b""#], "type mismatch");
}

#[test]
fn bracket_literals() {
	check(
		indoc! {r#"
			f :: fn(m: [string]int) int { m["one"] }
			m :: [
				"one" = 1
				"two" = 2
			]
			t: [string]f64 : ["a" = 1.5]
			print(m["one"] + m["two"], t["a"], [1 = "one", 2 = "two"][1], [:ok = 200, :not_found = 404][:ok])
			print(f(["one" = 1]))
		"#},
		["3 1.5 one 200", "1"],
	);
}

#[test]
fn empty_array_against_array_target() {
	check(["a: []int = []", "a.len()"], "0");
}

#[test]
fn bracket_lit_var_key_uses_value_not_name() {
	check(
		indoc! {r#"
			k :: "one"
			m := [k = 1, "two" = 2]
			m["one"]
		"#},
		"1",
	);
}

#[test]
fn bracket_lit_undefined_ident_key_fails() {
	fail("[one = 1]", "undefined variable `one`");
}

#[test]
fn bracket_lit_mixed_value_types_fail() {
	fail(r#"m :: ["a" = 1, "b" = "two"]"#, "expected int, got string");
}

#[test]
fn delete_key() {
	check(
		indoc! {r#"
			m: [string]int
			m["one"] = 1
			m["two"] = 2
			m.delete["one"]
			m.delete["missing"]
			(m.len(), m["two"])
		"#},
		"(1, 2)",
	);
}

#[test]
fn append_inserts() {
	let src = oi! {
		seen: [int]()
		seen << 3 << 1 << 3
		groups: [int][]int
		loop i in 0..4 { groups[i % 2] << i }
		print(seen, groups)
	};
	check(src, "{3 1} [0 = [0, 2], 1 = [1, 3]]");
}

#[test]
fn insertion_order() {
	let src = indoc! {r#"
		m := ["e" = 1, "b" = 2, "d" = 3]
		m["b"] = 20
		m.delete["d"]
		m["c"] = 5
		loop v, k in m do print(k, v)
	"#};
	check(src, ["e 1", "b 20", "c 5"]);
}

#[test]
fn keyed_bound() {
	let src = indoc! {r#"
		Dir :: enum { north east south }
		entries[S: Keyed[K, V], K, V] :: fn(c: S) out: []string {
			after: ?S.Cursor = none
			loop pair := c.pairs(after) {
				out << "{c.key(pair.1)}={pair.0}"
				after = pair.1
			}
			out
		}
		wind: [Dir]string
		wind[.east] = "gust"
		print(entries(["b" = [1], "a" = [2, 3]]), entries([3 = 1.5]), entries(wind), entries("hé"))
	"#};
	check(
		src,
		r#"["b=[1]", "a=[2, 3]"] ["3=1.5"] ["north=", "east=gust", "south="] ["0=h", "1=é"]"#,
	);
	assert_clean(src);
}

#[test]
fn deleted_key_then_lookup_reads_zero() {
	check(
		indoc! {r#"
			m: [string]int
			m["one"] = 1
			m.delete["one"]
			m["one"]
		"#},
		"0",
	);
}

#[test]
fn delete_on_immutable_map_fails() {
	fail(
		indoc! {r#"
			f :: fn(m: [string]int) int {
				m.delete["one"]
				m["one"]
			}
			n: [string]int
			n["one"] = 1
			f(n)
		"#},
		"immutable",
	);
}

// value semantics (COW)

#[test]
fn index_assign_copy() {
	check(
		indoc! {r#"
			m: [string]int
			m["a"] = 1
			b :: m
			m["a"] = 99
			b["a"]
		"#},
		"1",
	);
	check(
		indoc! {r#"
			m: [string]int
			m["a"] = 1
			b := m
			b["a"] = 99
			m["a"]
		"#},
		"1",
	);
}

#[test]
fn independent_copies() {
	// delete copy
	check(
		indoc! {r#"
			m: [string]int
			m["a"] = 1
			m["b"] = 2
			n := m
			n.delete["a"]
			m["a"]
		"#},
		"1",
	);
	// chain of copies
	check(
		indoc! {r#"
			m: [string]int
			m["a"] = 1
			n :: m
			o := n
			o["a"] = 99
			n["a"]
		"#},
		"1",
	);
	// returned param vs arg
	check(
		indoc! {r#"
			id :: fn(m: [string]int) [string]int { m }
			a: [string]int
			a["a"] = 1
			r := id(a)
			r["a"] = 99
			a["a"]
		"#},
		"1",
	);
	// stored array value
	check(
		indoc! {r#"
			m: [string][]int
			arr := [1]
			m["a"] = arr
			arr << 2
			m["a"]
		"#},
		"[1]",
	);
}

#[test]
fn equality_is_order_independent() {
	check(
		indoc! {r#"
			a := ["x" = [1, 2], "y" = [3]]
			print a == ["y" = [3], "x" = [1, 2]]
			print a == ["x" = [1, 2]]
			print a == ["x" = [1, 2], "y" = [4]]
			print a == ["z" = [3], "x" = [1, 2]]
			print a != ["y" = [3], "x" = [1, 2]]
		"#},
		["true", "false", "false", "false", "false"],
	);
}

#[test]
fn equality_rejects_a_missing_key() {
	check(
		oi! {
			a := ["p" = "v", "q" = "v", "r" = "v", "s" = "v"]
			print a == ["p" = "v", "q" = "v", "r" = "v", "z" = "v"]
			print a == ["p" = "v", "q" = "v", "r" = "v", "s" = "v"]
		},
		["false", "true"],
	);
}

#[test]
fn dot_literals() {
	check(
		oi! {
			M :: [string]int
			a: M = .["a" = 1]
			b :: M.["b" = 2]
			e: M = .[]
			a["a"] + b["b"] + e.len()
		},
		"3",
	);
}

#[test]
fn generic_from_fills_on_a_concrete_type() {
	let src = oi! {
		Color :: enum { red green blue }
		Mask :: struct { word: u64 }
		[E] Mask : From[Bits[E]] < {
			from :: fn(b: Bits[E]) Mask { Mask.{ b.words[0] } }
		}
		s: [Color]() = .[.red .blue]
		print(Mask.from(s).word, Mask.(s).word)
	};
	check(src, "5 5");
}

#[test]
fn nested_writes_keep_aliases() {
	let src = oi! {
		m: [int][int][int]int = .{}
		m[1][2][3] = 1
		(n, inner) := (m, m[1][2])
		m[1][2][3] += 5
		print(m[1][2][3], n[1][2][3], inner[3])
	};
	check(src, "6 1 1");
	assert_eq!(leaks(src), 0);
}
