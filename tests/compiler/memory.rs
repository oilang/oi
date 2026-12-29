//! Leak checks.
//! Every allocation a program makes is freed by exit.

use crate::helpers::*;

#[test]
fn copies_and_cow() {
	assert_clean(indoc! {"
		a := [1, 2, 3]
		b :: a
		c :: b
		a << 4
		print(a)
		print(c)
	"});
}

#[test]
fn slices() {
	assert_clean([
		"a :: [1, 2, 3, 4]",
		"b :: a[1..3]",
		"print(b)",
		r#"s :: "hello""#,
		"print(s[1..3])",
	]);
}

#[test]
fn fn_call_and_return() {
	assert_clean(indoc! {"
		make :: fn() []int { [1, 2] }
		id :: fn(a: []int) []int { a }
		x :: id(make())
		print(x)
	"});
}

#[test]
fn loop_temps_and_binds() {
	assert_clean(indoc! {"
		i := 0
		loop i < 100 {
			t :: [i, i]
			i = t[1] + 1
		}
		total := 0
		loop e in [10, 20, 30] {
			total = total + e
		}
		print(i, total)
	"});
}

#[test]
fn logical_short_circuit_skips_allocating_rhs() {
	assert_clean(indoc! {r#"
		names :: fn() []string { ["a", "b"] }
		i := 0
		loop i < 5 {
			x :: i > 2
			if !x && ("q" in names()) { }
			i = i + 1
		}
	"#});
}

#[test]
fn early_return() {
	assert_clean(indoc! {"
		f :: fn(n: int) int {
			a :: [1, 2, 3]
			if n > 1 { return a[0] }
			a[1]
		}
		print(f(5))
	"});
}

#[test]
fn break_and_continue() {
	assert_clean(indoc! {"
		i := 0
		loop {
			i = i + 1
			if i == 3 { continue }
			xs :: [i]
			if xs[0] > 5 { break }
		}
		print(i)
	"});
}

#[test]
fn map_set_delete_copy() {
	assert_clean(indoc! {r#"
		m := ["a" = [1]]
		n :: m
		m["b"] = [2]
		m["b"] = [3]
		m.delete["a"]
		print(n["a"])
	"#});
}

#[test]
fn reassign_and_shadow() {
	assert_clean(indoc! {"
		a := [1]
		a = [2, 3]
		b :: [4]
		b :: [5]
		print(a)
		print(b)
	"});
}

#[test]
fn branch_merges() {
	assert_clean(indoc! {"
		x :: if true { [1] } else { [2] }
		y :: match 2 { 1 => [9], 2 => [4, 5], _ => [0] }
		print(x)
		print(y)
	"});
}

#[test]
fn buffer_owns_its_elements() {
	assert_clean(indoc! {"
		P :: struct { a: int }
		p :: [P.{a = 1}]
		a := [[1]]
		b := a
		b << [2]
		print(p[0].a, a, b)
	"});
}

#[test]
fn defer_releases_after_the_body_runs() {
	assert_clean(indoc! {"
		f :: fn(early: bool) int {
			xs :: [ 1 2 3 ]
			defer print(xs[0])
			if early { return 0 }
			xs[1]
		}
		print(f(true))
		print(f(false))
	"});
}

#[test]
fn struct_literal_owns_its_field_handles() {
	assert_clean(indoc! {"
		Bag :: struct { items: []int }
		s :: Bag.{ items = [ 1 2 ] }
		print(s.items[0])
	"});
	let plain = "Bag :: struct { n: int }\nmk :: fn() Bag { Bag.{ n = 1 } }\nprint(mk().n)";
	let held = "Bag :: struct { items: []int }\nmk :: fn() Bag { Bag.{ items = [ 1 2 ] } }\nprint(mk().items[0])";
	assert_clean(plain);
	assert_clean(held);
}

#[test]
fn struct_owns_its_nested_structs() {
	assert_clean(indoc! {"
		I :: struct { n: int }
		B :: struct { i: I, j: I }
		f :: fn() {
			b := B.{ i = I.{ 1 }, j = I.{ 2 } }
			b.j = I.{ 3 }
			print(b.i.n)
		}
		f()
	"});
}

#[test]
fn tuple_frees_its_struct_elements() {
	let held = indoc! {"
		File :: struct { fd: int }
		File : Drop < { drop :: fn(mut self) {} }
		P :: struct { n: int }
		t :: (File.{fd = 1}, P.{n = 2})
	"};
	assert_clean(held);
	assert_clean(["t := ([1], 2)", "u := t", "u.0 = [3]", "print(t)"]);
	assert_clean(indoc! {r#"
		mk :: fn() (string, []int) { ("a" + "b", [1]) }
		t := mk()
		t = mk()
		xs :: [t]
		f :: fn[move t]() () { print(t.0) }
		f()
		print(xs[0].1)
	"#});
}

#[test]
fn omitted_handle_field_has_one_owner() {
	assert_clean(["Bag :: struct { items: []int }", "b := Bag.{}", "print(b.items.len())"]);
}

#[test]
fn closure_env_releases_moved_captures() {
	assert_clean([
		"ys :: [4]",
		"g :: fn [move ys] () int { ys[0] }",
		"h :: g",
		"print(h())",
	]);
}

#[test]
fn boxed_enums_free_their_box() {
	assert_clean(indoc! {"
		E :: enum { a, b([]int) }
		e := E.b.([1 2])
		f := e
		o: ?int = 3
		S :: struct { o: ?int }
		s := S.{ o = 4 }
		t := s
		r :: fn() !int { 4 }
		x := r()
		P :: struct { n: int }
		p: ?P = P.{ n = 1 }
		print(f, o, t, x)
	"});
}

#[test]
fn fixed_arrays_in_slots_are_freed() {
	assert_clean(indoc! {"
		S :: struct { a: [3]int }
		s := S.{ a = .[1, 2, 3] }
		z: S
		r := s
		t: ([3]int, int) = (.[1, 2, 3], 4)
		E :: enum { A([3]int), B }
		e: E = E.A.(.[1, 2, 3])
		V :: struct { x: int }
		ps: [4]V
		ps[1] = V.{ x = 1 }
		f :: fn() [2][]int { .[[1], [2]] }
		q := f()
		print(r.a, z.a, t, e, ps[1].x, q)
	"});
}

#[test]
fn iterator_items_and_fallible_tails() {
	assert_clean(indoc! {r#"
		Gen :: struct { n: int }
		Gen : Iterator[string] < {
			next :: fn(mut self) ?string {
				if self.n == 0 { return none }
				self.n -= 1
				"x{self.n}"
			}
		}
		loop d in Gen.{n = 2} { print(d) }
		f :: fn(fail: bool) !() { if fail { return error("x") } }
		f(false)
	"#});
}

#[test]
fn zeros_returns_and_any_casts_are_freed() {
	assert_clean(indoc! {"
		D :: struct { n: int }
		D : Drop < { drop :: fn(mut self) {} }
		w :: fn() out: []int { out }
		st :: fn() (D, int) { (D.{}, 1) }
		x := w()
		t := st()
		a: any = D.{}
		d := D.(a)
		S :: struct { a: []int, m: [string]int }
		s: [2]S
		g: [int][]int = .{}
		g[0] = [1]
	"});
}

#[test]
fn ranges_newtype_prints_and_ast_items_are_freed() {
	assert_clean(indoc! {"
		loop i in ..2 {}
		print(ptr.(0))
		m! :: fn(a: Ast) Ast { [x y] := a.items; x }
		print(m! { 1; 2 })
	"});
}

#[test]
fn soa_expansion_and_keyed_loop_are_freed() {
	assert_clean(indoc! {"
		P :: struct { a: int }
		rows: @soa []P
		rows << P.{1}
		loop row, i in rows do print(row.a + i)
	"});
}

#[test]
fn keyed_items_drop_without_a_copy() {
	let src = oi! {
		live := 0
		D :: struct { n: int }
		D : Drop, Copy < {
			drop :: fn(mut self) { live -= 1 }
			copy :: fn(mut self) { live += 100 }
		}
		L :: struct { n: int }
		L : Keyed[int, D] < {
			pairs :: fn(self; after: ?int) ?(D, int) {
				i := (after or -1) + 1
				if i >= self.n do return none
				live += 1
				(D.{ i }, i)
			}
		}
		main :: fn() {
			loop d in L.{ 2 } do print(d.n, live)
			print(live)
		}
	};
	check(src, ["0 1", "1 1", "0"]);
	assert_clean(src);
}

#[test]
fn unwrapped_drop_payloads_drop_once() {
	let src = indoc! {r#"
		Res :: struct { fd: int }
		Res : Drop < {
			drop :: fn(mut self) do print("drop", self.fd)
		}
		open :: fn(k: int) ?Res {
			if k > 0 do Res.{ fd = k } else do none
		}
		must :: fn(k: int) !Res {
			if k > 0 do Res.{ fd = k } else do error("no")
		}
		opens :: fn(k: int) ?[]Res {
			if k > 0 do .[Res.{ fd = k }] else do none
		}
		fwd :: fn(k: int) !Res { r := must(k)?; r }
		pass :: fn(k: int) ?[]Res { o := opens(k); o }
		a, ok := open(1)
		f := fwd(2) or Res.{ fd = 9 }
		xs := opens(3) or .[]
		ys, some := pass(4)
		b, no := open(0)
		open(0)
		if c := open(5) do print("if", c.fd)
		match opens(5) { .some.(rs) => print(rs.len()), .none => print(0) }
		print("end", b.fd, no)
	"#};
	check(
		src,
		[
			"if 5",
			"drop 5",
			"1",
			"drop 5",
			"end 0 false",
			"drop 0",
			"drop 4",
			"drop 3",
			"drop 2",
			"drop 1",
		],
	);
	assert_clean(src);
}

#[test]
fn lent_payload_pins_its_place() {
	let defs = oi! {
		F :: struct { fd: int }
		F : Drop < { drop :: fn(mut self) {} }
		B :: struct { o: ?F }
		b := B.{ o = F.{ fd = 3 } }
	};
	for body in [
		"match b.o {
			.some.(f) => { b.o = none; print(f.fd) },
			.none => {}
		}",
		"if f := b.o { b.o = none; print(f.fd) }",
	] {
		fail([defs, body], "cannot write `b` while a bind borrows from it");
	}
}

#[test]
fn string_views_outlive_their_parents() {
	let src = indoc! {r#"
		Named :: struct { name: string }
		tail :: fn(n: int) string {
			whole := "ab" + n.str()
			whole[1..]
		}
		greet :: fn() string do "hi"
		view := tail(42)
		named := Named.{ name = tail(7) }
		names := [view named.name greet()]
		print(view, named.name, names)
	"#};
	check(src, r#"b42 b7 ["b42", "b7", "hi"]"#);
	assert_clean(src);
}

#[test]
fn ranges_allocate_nothing_for_their_end() {
	let src = indoc! {r#"
		count := 0
		counting :: fn(data: ptr, mode: AllocMode, size: int, align: int, old: ptr, old_size: int) ptr {
			if mode == .alloc do count += 1
			sys :: system_allocator()
			sys.proc(sys.data, mode, size, align, old, old_size)
		}
		main :: fn() {
			ctx :: Context.{ ..ctx, alloc = Alloc.{ proc = counting, data = ptr.(0) } }
			sum := 0
			r := ..3
			loop i in r do sum += i
			loop i in r do sum += i
			print(sum, count)
		}
	"#};
	check(src, "6 0");
}

#[test]
fn nullable_pointers() {
	let src = indoc! {r#"
		S :: struct { s: ?string, xs: ?[]string, m: ?[string]int }
		i := 1
		m: [string]int
		m["k{i}"] = i
		s := S.{ s = "a{i}", xs = ["x{i}"], m = m }
		t := s
		t.xs = none
		print(s == t, s.s == t.s, t.m == s.m, S.{} == S.{})
		match t.s { .some.(v) => print(v), .none => {} }
		print(t)
	"#};
	check(
		src,
		[
			"false true true true",
			"a1",
			r#"S.{s = some.("a1"), xs = none, m = some.(["k1" = 1])}"#,
		],
	);
	assert_clean(src);
}

#[test]
fn element_append_respects_shared_buffer() {
	let src = indoc! {r#"
		xs := ["a" "b"]
		ys := xs
		e := xs[1]
		loop i in 0..3 {
			xs[0] += "z"
			xs[1] += "y"
		}
		print(xs, ys, e)
	"#};
	check(src, r#"["azzz", "byyy"] ["a", "b"] b"#);
	assert_clean(src);
}

#[test]
fn printed_display_strings_are_freed() {
	assert_clean(indoc! {r#"
		Tag :: struct { t: int }
		Tag : Display < { str :: fn(self) string { "tag {self.t}" } }
		print(Tag.{7}, [Tag.{8}, Tag.{9}])
	"#});
}

#[test]
fn comp_frees_what_it_yields() {
	assert_clean(oi!(r#"print(comp ["a" "b"].map { "{$}{$}" })"#));
}

#[test]
fn block_values_have_one_owner() {
	assert_clean(oi! {
		x := { t := [1, 2]; t }
		print(x, { "a{1 + 1}" })
	});
}

#[test]
fn shift_keeps_aliases() {
	let src = oi! {
		xs := ["a", "b"]
		ys := xs
		_ := xs.shift()
		xs << "c"
		print(xs, ys)
	};
	check(src, r#"["b", "c"] ["a", "b"]"#);
	assert_clean(src);
}

#[test]
fn leak_report_names_boxes() {
	let src = oi! {
		Node :: struct { other: ?any }
		n := &Node.{}
		n.other = ?any.(n)
		print(0)
	};
	assert_eq!(leaks(src), "leaked allocations: 2\n  Node 1\n  any ^Node 1\n");
}
