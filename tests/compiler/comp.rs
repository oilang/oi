use crate::common::Project;
use crate::helpers::*;

#[test]
fn comp_folds() {
	let src = indoc! {r#"
		use math
		f :: fn() int { 40 + 2 }
		grow :: fn() []u8 {
			out: []u8
			loop i in 0..976 do out << 97
			out
		}
		PI :: comp 22.0 / 7.0
		V :: comp f()
		X :: comp {
			a := 10
			a * 2
		}
		S :: comp "hi" + " there"
		A :: comp math.abs(0 - 5)
		B :: comp string.(grow())
		print(PI, V, X, S, A, B.len())
	"#};
	check(src, "3.142857142857143 42 20 hi there 5 976");
}

#[test]
fn comp_folds_aggregates() {
	let src = indoc! {r#"
		Point :: struct { x: int, y: int }
		Config :: struct { name: string, origin: Point }
		Method :: struct { name: string, argc: int }
		mk :: fn() Config { Config.{ "grid", Point.{ 3, 4 } } }
		methods :: fn() []Method { [Method.{ "add", 2 }, Method.{ "neg", 1 }] }
		C :: comp mk()
		MS :: comp methods()
		print("{C.name} {C.origin.x} {C.origin.y}")
		print("{MS.len()} {MS[1].name} {MS[1].argc}")
	"#};
	check(src, ["grid 3 4", "2 neg 1"]);
	assert_clean(src);
}

#[test]
fn comp_is_actually_comptime() {
	let src = indoc! {r#"
		print("run")
		V :: comp { print("fold"); 7 }
		print(V)
	"#};
	check(src, ["fold", "run", "7"]);
}

#[test]
fn comp_fold_that_diverges() {
	fail(["X :: comp { loop {}; 1 }", "print(X)"], "never produces a value");
}

#[test]
fn comp_if_is_conditional_compilation() {
	let src = indoc! {r#"
		log :: fn(msg: string) {
			comp if 1 == 1 { print(msg) } else { missing() }
		}
		comp if 2 < 1 { missing() }
		log("hi")
		print(comp if 1 == 2 { missing() } else if 2 == 2 { 42 })
	"#};
	check(src, ["hi", "42"]);
}

#[test]
fn file_scope_comp_lands_items() {
	let main = indoc! {r#"
		comp if BUILD_OS == :plan9 {
			use nope
			greet :: fn() string do nope.name()
		} else if !DEBUG {
			use posix
			pub greet :: fn() string do "hi {posix.name()}"
		}
		comp loop (en, es) in [(`one` `uno`), (`two` `dos`)] {
			%{en} :: fn() int do 1
			%{es} :: fn() int do 2
		}
		with os :: comp if DEBUG { use nope } else { use posix }
		DEBUG :: false
		main :: fn() { print(greet(), one(), dos(), os.name(), name()) }
	"#};
	Project::new()
		.main(main)
		.lib("posix", [r#"pub name :: fn() string do "posix""#])
		.check("hi posix 1 2 posix posix");

	fail("comp if math.pi > 3.0 { use math }", "import cycle");

	let src = oi! {
		comp if true { a :: b :: 1 }
		main :: fn() { print(a, b) }
	};
	check(src, "1 1");
}

#[test]
fn comp_match() {
	// comp match on a type param
	let src = indoc! {r#"
		f[T] :: fn() {
			comp match T {
				[]E => { first: E = 7; print("slice {first}") },
				[N]E => print("{N} {E == bool}"),
				string => print("str"),
				!V => print("result {V}"),
				_ => print("other"),
			}
		}
		f[string]()
		f[[]int]()
		f[[3]bool]()
		f[int]()
		f[ParseError!bool]()
	"#};
	check(src, ["str", "slice 7", "3 true", "other", "result bool"]);

	// comp match arm takes the return type
	let src = indoc! {r#"
		f[T] :: fn(b: bool) ?int {
			comp match T { int => if b do 5, _ => none }
		}
		g[T] :: fn(n: int) !?int {
			comp match T { int => match n { 1 => none, 2 => error("two"), _ => n }, _ => 0 }
		}
		print(f[int](false), f[int](true), g[int](1), g[int](2), g[int](3))
	"#};
	check(src, r#"none some.(5) ok.(none) err.("two") ok.(some.(3))"#);

	// comp match keeps the matching arm
	let src = indoc! {r#"
		C :: enum { red, green }
		OS :: :linux
		K :: comp C.green
		comp match OS { :windows => missing(), :linux => print("tux") }
		comp match K { .red => missing(), _ => print("green") }
		print(comp match 2 { 1 => missing(), 2, 3 => 5, _ => missing() })
	"#};
	check(src, ["tux", "green", "5"]);
	fail("comp match 3 { 1 => 0 }", "no `comp match` arm matches");
}

#[test]
fn comp_if() {
	// type params
	let src = indoc! {r#"
		B[E] :: struct { e: E }
		B[E] :< { g :: fn(self) { comp if E == () { print("unit") } else { print(self.e + 1) } } }
		B.{ e = 1 }.g()
		B.{ e = () }.g()
	"#};
	check(src, ["2", "unit"]);

	// claims
	let src = indoc! {r#"
		P :: struct {}
		f[T] :: fn() { comp if T : Eq { print("eq") } else { print("no") } }
		f[int]()
		f[P]()
		f[[]int]()
	"#};
	check(src, ["eq", "no", "no"]);

	// bool ops over type tests
	let src = oi! {
		kind[T] :: fn() int {
			comp if T == float || !(T != bool) { 1 } else { 2 }
		}
		total :: comp fn() int {
			kind[float]() + kind[bool]() + kind[int]()
		}
		print(total(), kind[int]())
	};
	check(src, "4 2");

	// type patterns
	let src = indoc! {r#"
		f[T] :: fn() {
			comp if [N]E := T do print("{N} {E == int}")
			else if []E := T do print("slice")
			else if ?E := T do print("opt {E == int}")
			else do print("no")
		}
		f[[3]int]()
		f[[]int]()
		f[?int]()
		f[int]()
	"#};
	check(src, ["3 true", "slice", "opt true", "no"]);

	// comp if type pattern that returns
	let src = indoc! {r#"
		f[T] :: fn(m: [string]int) ?int {
			v :: m["k"] or {
				comp if ?E := T { return none } else { return 0 }
			}
			v + 1
		}
		m: [string]int = []
		print(f[?int](m), f[int](m))
	"#};
	check(src, "none some.(0)");
}

#[test]
fn comp_site_in_a_fn_the_program_calls() {
	let src = indoc! {"
		f :: fn(x: int) {
			n :: comp { 1 + 1 }
			print(n + x)
		}
		main :: fn() { f(3) }
	"};
	check(src, "5");
}

#[test]
fn comp_yields_an_ast() {
	let src = indoc! {r#"
		comp { `print("spliced")` }
		comp {
			out: []Ast = []
			loop i in 1..4 { out << `print(%i)` }
			out
		}
	"#};
	check(src, ["spliced", "1", "2", "3"]);
}

#[test]
fn comp_rejects_unreifiable_type() {
	fail(r#"A :: comp ["a" = 1]"#, "can't use this type in `comp` yet");
}

#[test]
fn comp_const_folds_once_for_macros() {
	Project::new()
		.main([
			"use index",
			"print(index.size!(Node))",
			"print(index.size!(Sprite))",
			"print(index.kinds)",
		])
		.lib(
			"index",
			[
				"Api :: struct { sizes: [string]int }",
				r#"load :: fn() Api { print("load"); Api.{ sizes = ["Node" = 1, "Sprite" = 3] } }"#,
				"api :: comp load()",
				r#"pub kinds :: comp ["Node", "Sprite"]"#,
				"find :: fn(class: string) int { api.sizes[class] or kinds.len() }",
				"pub size! :: fn(class: Ast) Ast { n := find(class.str()); `%n` }",
			],
		)
		.check(["load", "1", "3", r#"["Node", "Sprite"]"#]);
}

#[test]
fn comp_const_cannot_query() {
	fail(
		["m :: ()", "n :: comp defs(m).len()", "print(n)"],
		"a `comp` const can't query the program",
	);
}

#[test]
fn comp_assert_is_a_compile_error() {
	fail(["N :: 3", "comp assert! N > 5"], "assertion failed: N > 5");
}

#[test]
fn comp_consts_in_a_module() {
	Project::new()
		.file("main.oi", ["module main", "use util", "print(util.BEST)"])
		.file(
			"util/lib.oi",
			[
				"module util",
				"pick :: fn() int { 40 + 2 }",
				"pub BEST :: comp SEED * 21",
				"pub SEED :: comp pick() / 21",
			],
		)
		.check("42");
}

#[test]
fn comp_folds_in_an_imported_module() {
	Project::new()
		.file("main.oi", ["module main", "use util", "print(util.f())"])
		.file(
			"util/lib.oi",
			["module util", r#"pub f :: fn() int { comp { print("fold"); 40 + 2 } }"#],
		)
		.check(["fold", "42"]);
}

#[test]
fn comp_cannot_write_module_statics() {
	Project::new()
		.file(
			"main.oi",
			[
				"use seenmod",
				r#"V :: comp { seenmod.bump("k"); seenmod.seen }"#,
				"print(V)",
			],
		)
		.file(
			"seenmod.oi",
			[
				"module seenmod",
				r#"pub seen := """#,
				"pub bump :: fn(k: string) { seen = seen + k }",
			],
		)
		.fail_with("stage 0 cannot write static `seen`");
}

#[test]
fn struct_fields_are_typed_asts() {
	check(
		indoc! {r#"
			mirror! :: fn(s: Ast) Ast {
				f := s.items[0]
				line := "{f.name} {f.typ} {f.notes.len()}"
				`
					print(%line)
					show :: fn(%{..s.items}) { print(speed) }
					show(3.5)
				`
			}
			mirror!(`Ship :: struct { speed: float @required }`)
		"#},
		["speed float 1", "3.5"],
	);
}

#[test]
fn fns_claims_and_notes_are_typed_asts() {
	check(
		indoc! {r#"
			export :: struct { hint: string = "" }
			note! :: fn(s: Ast) Ast {
				n := s.items[0].notes[0]
				line := "{n.name} {n.items[0]}"
				`
					print(%line)
					%s
				`
			}
			api! :: fn(c: Ast) Ast {
				m := c.items[0]
				line := "{c.name} {m.name} {m.items.len()} {m.typ}"
				`
					print(%line)
					%c
				`
			}
			@note!
			Foo :: struct { speed: float @export.{"spd"} }
			@api!
			Foo :< { ready :: fn(self) int { 1 } }
			print(Foo.{speed = 3.5}.ready())
		"#},
		["export spd", "Foo ready 1 int", "1"],
	);
}

#[test]
fn def_reflects_a_definition() {
	check(
		indoc! {r#"
			Point :: struct { x: int, y: []float @required }
			Color :: enum { red, green, blue }
			comp {
				t := def(Point)
				print(t.name.str(), t.items[0].name.str(), t.items[0].typ.str(), t.items[1].notes.len())
				print(def(Color).items[2].str())
			}
		"#},
		["Point x int 1", "blue"],
	);
}

#[test]
fn macros_and_comp_share_one_stage0() {
	let src = indoc! {"
		twice! :: fn(e: Ast) Ast { `%e+%e` }
		SEED :: 21
		print(twice!(SEED))
		print(comp SEED * 2)
		print(comp SEED - 1)
	"};
	check(src, ["42", "42", "20"]);
}

#[test]
fn comp_loops() {
	let src = oi! {
		Point :: struct { x: int, y: string }
		show :: fn(p: Point) {
			comp loop field in def(Point).items { print("{field.name} = {p.(field.name)}") }
		}
		show(Point.{ 3, "hi" })
	};
	check(src, ["x = 3", "y = hi"]);

	let src = oi! {
		Point :: struct { x: int }
		comp loop f in def(Point).items { print(f.name) }
	};
	fail(src, "use `f.name.str()`");

	let src = oi! {
		PointCols :: struct { comp loop f in def(Point).items { %{f.name}: []%{f.typ} } }
		Point :: struct { x: int, y: float }
		print(PointCols.{x = [3], y = [1.5]}.y)
	};
	check(src, "[1.5]");

	let src = oi! {
		Shape :: enum {
			comp loop f in def(Point).items do %{f.name}(%{f.typ})
		}
		Point :: struct { x: int, y: float }
		print(Shape.y.(1.5))
	};
	check(src, "y.(1.5)");

	let src = oi! {
		Color :: enum { red, green }
		name :: fn(c: Color) string {
			match c {
				comp loop v in def(Color).items {
					Color.%{v} => "{v}!"
				}
			}
		}
		print(name(Color.green))
	};
	check(src, "green!");

	let src = oi! {
		P :: struct { x: int, y: int }
		p := P.{x = 1}
		comp loop f in def(P).items { p.%{f.name} += 2 }
		print(p)
	};
	check(src, "P.{x = 3, y = 2}");

	let src = oi! {
		P :: struct { x: int, y: int }
		print(P.{ comp loop f in def(P).items { %{f.name} = 1 } })
	};
	check(src, "P.{x = 1, y = 1}");

	let src = oi! {
		Dir :: enum { n e s w }
		print([comp loop v in def(Dir).items { Dir.%{v} }])
	};
	check(src, "[n, e, s, w]");

	let src = oi! {
		P :: struct { x: int, y: int }
		Q :: struct { z: int }
		comp loop t in [def(P), def(Q)] {
			comp loop f in t.items { print(%{t.name.str()}, %{f.name.str()}) }
		}
	};
	check(src, ["P x", "P y", "Q z"]);

	let src = oi! {
		print([comp if true { a := 1
			a + 1 }, 5])
	};
	check(src, "[2, 5]");

	let src = oi! {
		Cols[T] :: struct {
			comp loop f in def(T).items { %{f.name}: []%{f.typ} }
		}
		Cols[T] :< {
			push :: fn(mut self; v: T) {
				comp loop f in def(T).items {
					self.%{f.name} << v.%{f.name}
				}
			}
		}
		Point :: struct { x: int, y: float }
		c: Cols[Point]
		c.push(Point.{x = 3, y = 1.5})
		print(c)
	};
	check(src, "Cols[Point].{x = [3], y = [1.5]}");

	let src = oi! {
		Tag :: trait {}
		A :: struct { x: int }
		A : Tag < {}
		Box[T] :: struct {
			comp if T is Tag { tagged: bool } else { plain: int },
		}
		a: Box[A]
		b: Box[int]
		print(a, b)
	};
	check(src, "Box[A].{tagged = false} Box[int].{plain = 0}");

	let src = oi! {
		Tag :: trait {}
		A :: struct { x: int }
		A : Tag < {}
		Box[T] :: struct {
			comp if T is Tag { tagged: bool } else { plain: int },
		}
		Show :: trait {
			show : fn(self, b: Box[A]) string,
		}
		A : Show < { show :: fn(self, b: Box[A]) string { "{b}" } }
		E :: enum { one(Box[A]) }
		a: A
		print(a.show(.{}), E.one.(Box[A].{}))
	};
	check(src, "Box[A].{tagged = false} one.(Box[A].{tagged = false})");
}

#[test]
fn json_decode_runs_a_default_only_for_a_missing_key() {
	let src = oi! {
		use json
		ids := 0
		Counted :: struct { id: int = { ids += 1; ids } }
		main :: fn() {
			seen :: json.decode[Counted](r"""{"id": 9}""") or panic!($.message())
			missing :: json.decode[Counted]("{{}}") or panic!($.message())
			print(seen.id, missing.id, ids)
		}
	};
	check(src, "9 1 1");
}

#[test]
fn comp_folds_per_generic_instance() {
	let src = indoc! {r#"
		debug_print[T] :: fn(value: T) {
			comp loop field in def(T).items {
				print("{field.name} = {value.(field.name)}")
			}
		}
		Point :: struct { x: int }
		Pair :: struct { on: bool }
		debug_print(Point.{ 3 })
		debug_print(Pair.{ true })
	"#};
	check(src, ["x = 3", "on = true"]);
}

#[test]
fn comp_loop_unquotes_a_struct() {
	let src = indoc! {r#"
		Pt :: struct { x: int }
		Box :: struct { at: Pt, tag: string }
		f :: fn(a: int) {
			comp loop b in [Box.{ Pt.{ 1 }, "one" } Box.{ Pt.{ 2 }, "two" }] { print(b.at.x + a, b.tag, b.at) }
		}
		f(10)
	"#};
	check(src, ["11 one Pt.{x = 1}", "12 two Pt.{x = 2}"]);
}

#[test]
fn comp_loop_with_destructuring_bind() {
	let src = indoc! {"
		f :: fn(a: int) { comp loop (k, v) in [(1, 2) (3, 4)] { print(k + v + a) } }
		f(10)
	"};
	check(src, ["13", "17"]);
}

#[test]
fn comp_folds_generic_instances_called_from_comptime() {
	let src = indoc! {r#"
		Pt :: struct { x: int, y: int }
		Pt :< { show[T] :: fn(self; v: T) { comp loop f in def(T).items { print("{f.name} = {v.(f.name)}") } } }
		g[T] :: fn(v: T) { comp loop f in def(T).items { print("{f.name}") } }
		h :: fn() int { comp { g(Pt.{ 1, 2 }); Pt.{ 1, 2 }.show(Pt.{ 3, 4 }); 5 } }
		print(h())
	"#};
	check(src, ["x", "y", "x = 3", "y = 4", "5"]);

	let src = oi! {
		big :: comp fn(n: int) bool do n > 3
		f[N: int] :: fn() int {
			comp if big(N) do 1 else do 2
		}
		pick :: comp fn() int do f[5]() + f[1]()
		print(pick(), f[4]())
	};
	check(src, "3 1");
}

#[test]
fn type_fns() {
	let src = indoc! {"
		Int :: fn(bits: int) type { if bits <= 8 { u8 } else { u16 } }
		Buf[T] :: struct { items: []T }
		x: Int(8) = 3
		main :: fn() {
			t :: Int(9)
			print(x, type(x), t, type(Buf[Int(16)].{}))
		}
	"};
	check(src, "3 u8 u16 Buf[u16]");
}

#[test]
fn type_fns_return_instances() {
	let src = indoc! {"
		Buf[T] :: struct { x: T }
		V[N: int] :: struct { xs: [N]int }
		B :: fn() type { Buf[V[2]] }
		show :: fn(b: Buf[V[2]]) { print(b) }
		b: B() = .{}
		show(b)
	"};
	check(src, "Buf[V[2]].{x = V[2].{xs = [0, 0]}}");
}

#[test]
fn type_fns_memoize_calls() {
	let src = indoc! {"
		Box :: comp fn(T: type) type { [1]T }
		a: Box(int) = .[3]
		f :: fn(b: Box(int)) int { b[0] }
		main :: fn() {
			b: Box(int) = .[4]
			print(f(a), f(b), type(a) == type(b))
		}
	"};
	check(src, "3 4 true");
}

#[test]
fn type_fns_return_anon_structs() {
	let src = indoc! {"
		Box :: comp fn(T: type) type { struct { v: T } }
		b: Box(int) = .{ v = 3 }
		print(b, type(b))
	"};
	check(src, ".{v = 3} struct{v: int}");
}

#[test]
fn type_fns_take_bracket_args() {
	let src = indoc! {"
		Arr[N: int] :: fn() type { [N]int }
		x: Arr[3]() = .[1, 2, 3]
		print(x.len())
	"};
	check(src, "3");
}

#[test]
fn comp_consts_are_constants() {
	let src = indoc! {"
		sq :: comp fn(n: int) int { n * n }
		N :: comp 1 + 1
		M :: N * 2
		main :: fn() {
			x: [N]int = .[1, 2]
			print(x, sq(N), comp N * 3, M)
		}
	"};
	check(src, "[1, 2] 4 6 4");
}

#[test]
fn comp_fns() {
	let src = indoc! {"
		Tag :: struct {}
		Arr :: comp fn(t: type, n: int) type { [n]t }
		@Tag fib :: comp fn(n: int) int { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }
		@Tag N :: comp fib(3)
		x: Arr(int, 2) = .[1, 2]
		print(x, fib(20), N)
	"};
	check(src, "[1, 2] 6765 2");

	// nesting
	let src = indoc! {"
		Nest :: comp fn(n: int) type { comp if n == 0 { int } else { [1]Nest(n - 1) } }
		V :: comp fn(t: type) type { []t }
		x: Nest(12) = .{}
		print(type(x), V(V(int)))
	"};
	check(src, "[1][1][1][1][1][1][1][1][1][1][1][1]int [][]int");
	fail(
		[
			"Nest :: comp fn(n: int) type { if n == 0 { int } else { [1]Nest(n - 1) } }",
			"x: Nest(1) = .{}",
		],
		"`Nest` recurses without end",
	);

	// asts
	let src = indoc! {"
		gen :: comp fn(n: int) Ast { `print(%n)` }
		m! :: fn() Ast { gen(3) }
		m!()
		comp { gen(4) }
	"};
	check(src, ["3", "4"]);
}

#[test]
fn comp_match_guard_on_a_claim() {
	let src = indoc! {r#"
		P :: struct {}
		f[T] :: fn() {
			comp match T {
				[]E if E : Eq => print("eq"),
				[]E => print("slice"),
				is Eq => print("claim"),
				_ => print("other"),
			}
		}
		f[[]int]()
		f[[]P]()
		f[int]()
		f[P]()
	"#};
	check(src, ["eq", "slice", "claim", "other"]);
}

#[test]
fn comp_reuses_a_generic_a_macro_instantiated() {
	let src = indoc! {r#"
		P :: struct { a: int }
		get[T] :: fn(n: int) ?T {
			if n > 0 do return T.{}
			none
		}
		m! :: fn() Ast {
			p := get[P](1) or P.{5}
			a := p.a
			`print(%a)`
		}
		m!()
		print(comp (get[P](0) or P.{7}).a)
	"#};
	check(src, ["0", "7"]);
}
