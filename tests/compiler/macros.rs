use crate::common::{Project, Run, oi, trim};
use crate::helpers::*;

#[test]
fn dbg_passes_value_through() {
	let (out, err) = run_streams(r#"print(dbg!(1 + 2), dbg!("hi"))"#);
	assert_eq!(out, "3 hi");
	assert_eq!(
		err.lines().collect::<Vec<_>>(),
		["[<stdin>:1:7] 1 + 2 = 3", r#"[<stdin>:1:20] "hi" = "hi""#]
	);
}

#[test]
fn src_captures_the_call_site() {
	let src = indoc! {r#"
		here := src!()
		print(here.file, here.line)
		print(src!())
	"#};
	check(src, ["<stdin> 1", "<stdin>:3"]);
}

#[test]
fn assert_statement_form() {
	check("assert! 1 + 1 == 2", "");
	check(["x: u64 = 3", "assert! u64.(x) == 3"], "");
	fail_rt(
		"assert! 1 == 1 && 1 + 1 == 3",
		"assertion failed: 1 + 1 == 3\n  left: 2\n  right: 3",
	);
}

#[test]
fn macro_rejections() {
	fail_rt("todo!()", "not yet implemented");
	fail_rt("unreachable!()", "entered unreachable code");
	fail(r#"todo!("idk")"#, "idk");
	fail("nope!(1)", "no macro named");
	fail("assert(true)", "write `assert!(...)`");
	fail("q := `1 + 2`", "quotes only exist at comptime");
	fail(
		["twice! :: fn(x: Ast) Ast { `%x + %x` }", "twice!(1, 2)"],
		"expects 1 argument(s), got 2",
	);
	fail(["bad! :: fn(x: Ast) int { 1 }", "bad!(1)"], "macros return `Ast`");
}

#[test]
fn panic_flushes_stdout_and_exits() {
	let out = oi(&["exec"]).run(Some(r#"print("before"); panic!("boom")"#));
	assert_eq!(out.status.code(), Some(101));
	assert_eq!(trim(&out.stdout), "before");
}

#[test]
fn macro_shares_a_name_with_a_value() {
	check(
		[
			"test :: struct { n: int }",
			"test! :: fn() Ast { `1` }",
			"print(test.{ n = 1 }.n + test!())",
		],
		"2",
	);
}

#[test]
fn macro_run_error_is_a_diagnostic() {
	let src = indoc! {r"
		grow! :: fn(n: Ast) Ast { `%{n.int() + 1}` }
		print(grow!(true))
	"};
	fail(src, "while running `grow!`");
	fail(r#"m! :: fn(e: Ast) Ast { panic!("x") }; m!(1)"#, "panic: x");
}

#[test]
fn template_macros() {
	let src = indoc! {"
		twice! :: fn(x: Ast) Ast { `%x + %x` }
		incr! :: fn(n: Ast) Ast { `%n + 1` }
		setup! :: fn(n: Ast) Ast { `%n := 42` }
		shape! :: fn() Ast {
			`Point :: struct { x: int, y: int }`
		}
		shape!()
		setup!(x)
		p := Point.{ x = 1, y = 2 }
		print(twice!(4), x, p.x + p.y)
		incr! 4
	"};
	check(src, ["8 42 3", "5"]);
}

#[test]
fn template_macro_is_hygienic() {
	let src = indoc! {"
		set_and_add! :: fn(n: Ast) Ast {
			`tmp := 100
			tmp + %n`
		}
		tmp := 5
		result := set_and_add!(tmp)
		tmp + result
	"};
	check(src, "110");
}

#[test]
fn comptime_loop_builds_ast() {
	check(
		indoc! {r"
			unroll! :: fn(n: Ast, body: Ast) Ast {
				acc := `0`
				i := 0
				loop i < n.int() {
					acc = `%acc + %body`
					i = i + 1
				}
				acc
			}
			tri! :: fn(n: Ast) Ast {
				m := n.int()
				if m <= 1 { `1` } else {
					k := m - 1
					`%n + tri!(%k)`
				}
			}
			one! :: fn() Ast { `1` }
			wrap! :: fn(x: Ast) Ast {
				y := one!()
				`%x + %y`
			}
			print(unroll!(3, 5), tri!(4), wrap!(4))
		"},
		"15 10 5",
	);
}

#[test]
fn quotes_in_comp() {
	check(
		indoc! {"
			use math
			double :: fn(x: Ast) Ast { `%x * 2` }
			dub! :: fn(x: Ast) Ast { double(x) }
			five! :: fn() Ast {
				v := math.abs(0 - 5)
				`%v`
			}
			print(dub!(3), five!())
		"},
		"6 5",
	);
	check(
		indoc! {"
			P :: struct { x: int }
			getx :: fn(p: P) int { p.x }
			twice! :: fn(e: Ast) Ast { `%e * 2` }
			main :: fn() { print(twice!(getx(P.{ 3 }))) }
		"},
		"6",
	);
}

#[test]
fn unquote_lifts_primitives() {
	check(
		indoc! {r#"
			mk! :: fn() Ast {
				s := "hi"
				b := true
				f := 2.5
				`if %b {
					print(%s)
					print(%f)
				}`
			}
			xten! :: fn(x: Ast) Ast { `%x + %{x.int() * 10}` }
			dub! :: fn(x: Ast) Ast { `1 + %{`%x * 2`}` }
			mk!()
			print(xten!(4), dub!(3))
		"#},
		["hi", "2.5", "44 7"],
	);
}

#[test]
fn splat_positions() {
	check(
		indoc! {r#"
			add3 :: fn(a: int, b: int, c: int) int { a + b + c }
			sum! :: fn(xs: Ast) Ast { `add3(%{..xs.items})` }
			noisy! :: fn() Ast {
				xs := [`print(1)`, `print(2)`]
				`%{..xs}`
			}
			def! :: fn(t: Ast) Ast {
				ps := [`%{ident("a")}: %t`, `%{ident("b")}: %t`]
				`%{ident("add")} :: fn(%{..ps}) %t { a + b }`
			}
			pair! :: fn() Ast {
				fs := [`x: int`, `y: int`]
				`P :: struct { %{..fs} }`
			}
			noisy!()
			def!(int)
			pair!()
			print(sum!([1, 2, 3]), add(1, 2), P.{ 1, 2 }.y)
		"#},
		["1", "2", "6 3 2"],
	);
}

#[test]
fn splat_spreads_into_a_claim_body() {
	check(
		indoc! {r"
			mk! :: fn() Ast {
				defs := [`show :: fn(self) int { self.x }`, `bump :: fn(self) int { self.x + 1 }`]
				`Point : Show < { %{..defs} }`
			}
			Point :: struct { x: int }
			Show :: trait {
				show : fn(self) int
				bump : fn(self) int
			}
			mk!()
			p := Point.{ x = 3 }
			print(p.show())
			print(p.bump())
		"},
		["3", "4"],
	);
}

#[test]
fn spliced_params_keep_access() {
	let src = oi!(r#"
		twin! :: fn(f: Ast) Ast { `bump :: fn(%{..f.items}) { n += 1 }` }
		@twin!
		bump :: fn(mut n: int) {}
		count := 1
		bump(mut count)
		print(count)
	"#);
	check(src, "2");
}

#[test]
fn reads_docs() {
	check(
		indoc! {r#"
			docs! :: fn(input: Ast) Ast {
				s := input.doc
				loop it in input.items { s += "|{it.doc}" }
				`%input
				print(%s)`
			}
			## Detached.

			## A point.
			@docs!
			pub Pt :: struct {
				## The x.
				##
				## Twice.
				x: int,
				y: int,
			}
			## Hue.
			@docs!
			Hue :: enum {
				## Warm.
				red
				blue
			}
			## Flat.
			@docs!
			Flat :: struct { z: int }
			@docs!
			Pt :< {
				## Says hi.
				hi :: fn(self) int do 1
			}
		"#},
		["A point.|The x.", "", "Twice.|", "Hue.|Warm.|", "Flat.|", "|Says hi."],
	);
}

#[test]
fn reads_block_docs() {
	check(
		indoc! {r#"
			docs! :: fn(input: Ast) Ast {
				s := input.doc
				loop it in input.items { s += "|{it.doc}" }
				`%input
				print(%s)`
			}
			@docs!
			##{ Compass. }## Dir :: enum { ##{ Up. }## n, s }
			@docs!
			##{
				Adds.
				#{ nested }#
			}##
			add :: fn(##{ Left. }## a: int, b: int) int do a + b
		"#},
		["Compass.|Up.|", "Adds.", "#{ nested }#|Left.|"],
	);
}

#[test]
fn introspects_names_and_items() {
	check(
		indoc! {r#"
			pick! :: fn(t: Ast) Ast { if t == "Hash" { `1` } else { `2` } }
			shape! :: fn() Ast {
				s := `Pt :: struct { x: int, y: int, z: int }`
				fs := s.items
				if s.name == "Pt" { `%{fs.len()}` } else { `0` }
			}
			print(pick!(Hash), pick!(Debug), shape!())
		"#},
		"1 2 3",
	);
}

#[test]
fn ast_str_reads_names_and_literals() {
	check(
		indoc! {r#"
			def! :: fn(x: Ast, s: Ast, n: Ast) Ast {
				`%{ident("get_{x}")} :: fn() string { %{s.str() + n.str()} }`
			}
			def!(foo, "hi", 42)
			print(get_foo())
		"#},
		"hi42",
	);
}

#[test]
fn qualified_macros() {
	Project::new()
		.file(
			"main.oi",
			[
				"module main",
				"use util",
				"print(util.answer!(), util.f())",
				"util.say! 6",
			],
		)
		.file(
			"util/lib.oi",
			[
				"module util",
				"helper :: fn() int { 40 }",
				"pub say! :: fn(n: Ast) Ast { `print(%n)` }",
				"pub twice! :: fn(n: Ast) Ast { `%n * 2` }",
				"pub f :: fn() int { twice!(21) }",
				"pub answer! :: fn() Ast {",
				"v := helper() + 2",
				"`%v`",
				"}",
			],
		)
		.check(["42 42", "6"]);
}

#[test]
fn nested_module_macro() {
	Project::new()
		.file(
			"main.oi",
			["module main", "use util", "print(util.thunk!(util.thunk!(1) + 1))"],
		)
		.file(
			"util/lib.oi",
			[
				"module util",
				"pub call :: fn(f: fn() int) int { f() }",
				"pub thunk! :: fn(e: Ast) Ast { `util.call(fn () int { %e })` }",
			],
		)
		.check("2");
}

#[test]
fn quote_reaches_own_submodule() {
	Project::new()
		.main(["use m", "print(m.one!())"])
		.lib("m", "pub one! :: fn() Ast { `m.sub.one()` }")
		.file("m/sub/lib.oi", "pub one :: fn() int { 1 }")
		.check("1");
}

#[test]
fn helper_quote_resolves_at_def_site() {
	Project::new()
		.main(["mm :: use m", "mm.go!()", "print(g())"])
		.lib(
			"m",
			[
				"pub f :: fn(x: int) int { x + 1 }",
				"pub go! :: fn() Ast { v := wrap(`2`); `g :: fn() int { %v }` }",
				"wrap :: fn(v: Ast) Ast { `m.f(%v)` }",
			],
		)
		.check("3");
}

#[test]
fn core_attr_macros_leave_main_defs_alone() {
	let src = oi! {
		use math
		Score :: int
		double :: fn(s: Score) Score { s * 2 }
		print(double(21), math.Vec2.{ 1, 2 })
	};
	check(src, "42 (1, 2)");
}

#[test]
fn imported_macro_called_bare() {
	Project::new()
		.file("main.oi", ["module main", "use util.{ answer }", "print(answer!())"])
		.file("util/lib.oi", ["module util", "pub answer! :: fn() Ast { `42` }"])
		.check("42");
}

#[test]
fn quoted_foreign_decl_keeps_link() {
	let ext =
		r#"pub ext! :: fn() Ast { f := ident("magnitude"); `@link.{ name = "abs" } %f : fn(x: i32) i32 : foreign` }"#;
	Project::foreign(["cext.ext!()", "print(unsafe magnitude(-5))"], ext).check("5");
}

#[test]
fn quote_pattern_matches_and_captures() {
	check(
		indoc! {r"
			sub :: fn(a: int, b: int) int { a - b }
			flip! :: fn(e: Ast) Ast {
				match e {
					`sub(%x, %y)` => `sub(%y, %x)`,
					_ => e,
				}
			}
			print(flip!(sub(10, 4)))
			print(flip!(42))
		"},
		["-6", "42"],
	);
}

#[test]
fn quote_holes_in_positions() {
	check(
		indoc! {r"
			value! :: fn(e: Ast) Ast {
				match e {
					`%n := %v` => v,
					_ => e,
				}
			}
			named! :: fn(name: Ast, p: Ast) Ast { `%{name} :: fn(%{p}: int) int { %{p} + 1 }` }
			typed! :: fn(t: Ast) Ast { `f :: fn(x: ?%t) []%t { [x or 0] }` }
			given! :: fn(p: Ast) Ast { `g :: fn(%p) int { n * 2 }` }
			summed! :: fn() Ast {
				ps := [`a: int`, `b: int`]
				`sum :: fn(%{..ps}) int { $.0 + $.1 }`
			}
			named!(inc, n)
			typed!(int)
			given!(`n: int`)
			summed!()
			print(value!(x := 6 * 7), inc(41), f(5), g(21), sum(1, 2))
		"},
		"42 42 [5] 42 3",
	);
}

#[test]
fn back_to_back_quote_pushes_parse() {
	check(
		indoc! {r#"
			same :: fn(a: Ast) Ast { a }
			ten! :: fn() Ast {
				xs: []Ast
				xs << `1`
				xs << `2`
				xs << `3`
				xs << `4`
				xs << `5`
				xs << `6`
				xs << `7`
				xs << `8`
				xs << `9`
				xs << `10`
				eleven := same `11`
				xs << eleven
				`print(%{..xs})`
			}
			ten!()
		"#},
		"1 2 3 4 5 6 7 8 9 10 11",
	);
}

#[test]
fn stamped_fns_keep_their_own_body() {
	check(
		indoc! {r#"
			def! :: fn() Ast {
				fns := [`x := 0`]
				i := 1
				loop i < 4 {
					fns << `%{ident("f" + i.str())} :: fn() int { %{i} }`
					i = i + 1
				}
				`%{..fns}`
			}
			def!()
			print(f1(), f2(), f3())
		"#},
		"1 2 3",
	);
}

#[test]
fn splat_spreads_match_patterns_and_arms() {
	check(
		indoc! {r#"
			rank! :: fn() Ast {
				low := [`1`, `2`]
				mid := [`3 => "mid"`]
				`rank :: fn(n: int) string { match n { %{..low} => "low", %{..mid} _ => "high" } }`
			}
			rank!()
			print(rank(1), rank(2), rank(3), rank(4))
		"#},
		"low low mid high",
	);
}

#[test]
fn ident_names_generated_defs_and_literals() {
	check(
		indoc! {r#"
			def! :: fn() Ast {
				s := ident("P")
				e := ident("E")
				`%s :: struct { o: int }
				%e :: enum { x, y }
				%s :< { m :: fn(self) %s { %s.{ self.o + 1 } } }`
			}
			def!()
			print(P.{ 1 }.m().o, E.y)
		"#},
		"2 y",
	);
}

#[test]
fn quoted_def_can_be_public() {
	check(
		indoc! {r"
			def! :: fn() Ast { `pub P :: struct { o: int }` }
			def!()
			print(P.{ 1 }.o)
		"},
		"1",
	);
}

#[test]
fn quoted_item_can_be_annotated() {
	let dir = Project::new().file(
		"main.oi",
		indoc! {r#"
			mktest! :: fn() Ast {
				n := ident("t1")
				`@test %n :: fn() { assert!(true) }`
			}
			mktest!()
		"#},
	);
	let out = dir.ok(&["test"]);
	assert!(out.contains("t1") && out.contains("1 passed"), "stdout:\n{out}");
}

#[test]
fn attr_macro_wraps_a_public_module_def() {
	Project::new()
		.file(
			"main.oi",
			["module main", "use util", "use util.{api}", "print(util.api() + api())"],
		)
		.file(
			"util/lib.oi",
			[
				"module util",
				"pub keep! :: fn(item: Ast, args: Ast) Ast { item }",
				"@keep!(Node)",
				"pub api :: fn() int { 1 }",
			],
		)
		.check("2");
}

#[test]
fn gensym_names() {
	check(
		indoc! {r#"
			m! :: fn() Ast {
				n := gensym("t")
				`%n :: fn() int { 7 }`
			}
			loops! :: fn() Ast {
				j := gensym("j")
				`loop %j in 0..3 { print(%j) }`
			}
			assign! :: fn() Ast {
				r := gensym("r")
				`{
					%r := 1
					%r = 5
					%r += 2
					print(%r)
				}`
			}
			m!()
			m!()
			loops!()
			assign!()
		"#},
		["0", "1", "2", "7"],
	);
}

#[test]
fn attr_macro_sees_fills() {
	check(
		indoc! {r#"
			mark! :: fn(input: Ast, args: Ast) Ast {
				loop f in input.fills { print(f.name) }
				print(input.items.len())
				input
			}
			@mark!(Node)
			P :: struct { x: int, f :: fn(self) int { 2 } }
			@mark!(Node)
			P :< { pub g :: fn(self) int { 3 } }
		"#},
		["f", "1", "g", "1"],
	);

	// a note before the macro keeps the def visible
	check(
		oi! {
			probe! :: fn(input: Ast) Ast {
				print(def(input.name).items.len())
				input
			}
			mark :: ()
			@mark @probe! P :: struct { x: int }
			@probe! P :< { g :: fn(self) int do 3 }
		},
		["1", "1"],
	);
}

#[test]
fn raw_body_escapes_back_to_oi() {
	check(
		indoc! {r#"
			sum! :: fn(body: Tokens) Ast {
				out := `0`
				loop t in body.items { if t.kind != "string" { out = `%out + %t` } }
				out
			}
			id := 7
			print(sum! { a %id b % 2 c %{id * 2} })
		"#},
		"21",
	);
}

#[test]
fn parse_reads_source_into_an_ast() {
	check(
		indoc! {r#"
			gen! :: fn(src: Ast) Ast { parse(src.str()) }
			print(gen!("a := 40
			a + 2"))
		"#},
		"42",
	);
}

#[test]
fn parse_reports_a_bad_fragment_at_the_call_site() {
	fail(
		indoc! {r#"
			gen! :: fn() Ast { parse("40 +") }
			print(gen!())
		"#},
		"while running `gen!`",
	);
}

#[test]
fn parse_fragment_errors_render_in_the_fragment() {
	fail(
		indoc! {r#"
			gen! :: fn() Ast { parse("1 + nope") }
			print(gen!())
		"#},
		"<parse>:1:5",
	);
}

#[test]
fn tokens_param_takes_a_raw_body() {
	check(
		indoc! {r#"
			sql! :: fn(body: Tokens) Ast {
				out := ""
				loop t in body.items { out = out + t.str() + "|" }
				`%out`
			}
			print(sql! { SELECT * FROM users WHERE id = 7 })
		"#},
		"SELECT|*|FROM|users|WHERE|id|=|7|",
	);
}

#[test]
fn raw_body_crosses_a_module() {
	Project::new()
		.file(
			"dsl/mod.oi",
			indoc! {r"
				module dsl
				pub words! :: fn(body: Tokens) Ast { `%{body.items.len()}` }
			"},
		)
		.file("main.oi", "use dsl\nprint(dsl.words! { a b { c } })")
		.check("5");
}

#[test]
fn raw_body_must_close() {
	fail(
		indoc! {r"
			sql! :: fn(body: Tokens) Ast { `0` }
			sql! { SELECT
		"},
		"unterminated raw macro body",
	);
}

#[test]
fn def_reads_another_types_fields() {
	check(
		indoc! {r#"
			cols! :: fn(t: Ast) Ast {
				fs: []Ast = []
				loop f in def(t).items { fs << `%{f.name}: []%{f.typ}` }
				n := ident(t.str() + "Cols")
				`%n :: struct { %{..fs} }`
			}
			Point :: struct { x: int, y: float }
			cols!(Point)
			print(PointCols.{x = [3], y = [1.5]}.y)
		"#},
		"[1.5]",
	);
}

#[test]
fn unquote_in_method_position() {
	check(
		indoc! {r"
			S :: struct { n: int }
			S :< { get :: fn(self) int { self.n } }
			call! :: fn(x: Ast, m: Ast) Ast { `%x.%m()` }
			braced! :: fn(x: Ast, m: Ast) Ast { `%x.%{m}()` }
			field! :: fn(x: Ast, f: Ast) Ast { `%x.%{f.name}` }
			main :: fn() {
				s := S.{n = 4}
				print(call!(s, get), braced!(s, get), field!(s, n))
			}
		"},
		"4 4 4",
	);
}

#[test]
fn unquote_field_assign() {
	check(
		indoc! {r"
			S :: struct { n: int }
			set! :: fn(x: Ast, f: Ast, v: Ast) Ast { `%x.%f = %v` }
			main :: fn() {
				s := S.{}
				set!(s, n, 7)
				print(s.n)
			}
		"},
		"7",
	);
}

#[test]
fn brace_body_takes_arms() {
	check(
		indoc! {r#"
			arms! :: fn(arms: Ast) Ast {
				out: []Ast
				loop a in arms.items {
					lhs := a.items[0]
					if lhs.kind == "bind" do lhs = lhs.items[0]
					out << `print(%{lhs.kind.str()}, %{a.items[1]})`
				}
				`{ %{..out} }`
			}
			arms! {
				n := 1 + 1 => 1,
				<-ch => { 2 }
				_ => 3,
			}
		"#},
		["binary 1", "recv 2", "ident 3"],
	);
}

#[test]
fn macro_paths_resolve_where_defined() {
	check(["use sync.{ spawn! }", "print(spawn!(1 + 2).wait())"], "3");
}

#[test]
fn module_top_level_macro_call() {
	let mk = ["mk! :: fn() Ast { `pub answer :: fn() int { 42 }` }", "mk!()"];
	Project::new()
		.main(["use geo", "print(geo.answer())"])
		.lib("geo", mk)
		.check("42");
	Project::new()
		.main(["use geo.{ answer }", "print(answer())"])
		.lib("geo", mk)
		.check("42");
}

#[test]
fn quote_pattern_spread_captures() {
	check(
		indoc! {r"
			rest! :: fn(e: Ast) Ast {
				match e {
					`f(%a, %{..rest})` => `[%{..rest}]`,
					_ => e,
				}
			}
			print(rest!(f(1, 2, 3)), rest!(5))
			comp match `P :: struct { x: int, y: int }` { `%n :: struct { %{..fs} }` => print(n.str(), fs.len()) }
			comp match `f(1)` { `%{..xs}` => print(xs.len()) }
		"},
		["[2, 3] 5", "P 2", "1"],
	);
}

#[test]
fn def() {
	// takes type name
	check(
		indoc! {r#"
			P :: struct { x: int, y: int }
			comp match def(P) { `%n :: struct { %{..fs} }` => print(n.str(), fs.len()) }
			f[T] :: fn() { comp match def(T) { `%n :: struct { %{..fs} }` => print(fs.len()), _ => print("no") } }
			f[P]()
			f[int]()
		"#},
		["P 2", "2", "no"],
	);

	// sees wrapped/annotated things
	check(
		indoc! {r"
			keep! :: fn(input: Ast) Ast { `%input` }
			mark :: struct {}
			@keep! P :: struct { x: int, y: int }
			@mark Q :: struct {}
			comp print(def(P).items.len(), def(Q).notes.len())
		"},
		"2 1",
	);

	// filters by note
	check(
		indoc! {r#"
			mark :: ()
			@mark A :: struct {}
			B :: struct {}
			@mark C :: struct {}
			comp loop d in defs(ident("mark")) { print(d.name) }
			comp print(defs().len() > 3)
		"#},
		["true", "A", "C"],
	);

	// kinds
	check(
		indoc! {r"
			P :: struct { x: int }
			E :: enum { a, b }
			T :: trait {}
			A :: int | string
			f :: fn() {}
			comp print(def(P).kind, def(E).kind, def(T).kind, def(A).kind, def(f).kind)
		"},
		"struct enum trait alias fn",
	);
}

#[test]
fn attribute_macros_run_first() {
	check(
		indoc! {r#"
			mark! :: fn(input: Ast) Ast { n := ident(input.name.str() + "Mark"); `%input
			%n :: struct {}` }
			report! :: fn(t: Ast) Ast { n := def(t).name.str(); `print(%n)` }
			report!(PMark)
			@mark! P :: struct {}
		"#},
		"PMark",
	);

	// across files, and module paths name defs
	Project::new()
		.main([
			"use geo",
			"geo.count!()",
			"@geo.tag! C :: struct {}",
			"comp print(def(geo.A).notes.contains(geo.mark))",
		])
		.lib(
			"geo",
			[
				"pub mark :: ()",
				"pub tag! :: fn(input: Ast) Ast { `@mark %input` }",
				"pub count! :: fn() Ast { n := defs(mark).len(); `print(%n)` }",
			],
		)
		.file(
			"geo/b.oi",
			["module geo", "@tag! pub A :: struct {}", "@tag! B :: struct {}"],
		)
		.check(["true", "3"]);
}

#[test]
fn notes() {
	Project::new()
		.main([
			"use godot",
			"@godot.hidden A :: struct {}",
			"@godot.shown B :: struct {}",
			"godot.probe!(A)",
			"godot.probe!(B)",
		])
		.lib(
			"godot",
			[
				"pub hidden :: ()",
				"pub shown :: ()",
				indoc! {"
					pub probe! :: fn(e: Ast) Ast {
						n := def(e).notes
						a := n.contains(hidden)
						s := n[0].str()
						`print(%a, %s)`
					}
				"},
			],
		)
		.check(["true godot.hidden", "false godot.shown"]);

	// private defs
	Project::new()
		.main([
			"use godot",
			"@godot.class A :: struct {}",
			"B :: struct {}",
			"godot.list!()",
		])
		.lib(
			"godot",
			[
				"pub class :: ()",
				indoc! {r#"
					pub list! :: fn() Ast {
						s := ""
						loop d in defs() {
							if d.name.str().len() == 1 do s += d.name.str()
						}
						`print(%s)`
					}
				"#},
			],
		)
		.check("A");

	Project::new()
		.main([
			"use godot",
			"@godot.tag! A :: struct {}",
			"comp print(defs(godot.class).len())",
		])
		.lib(
			"godot",
			["pub class :: ()", "pub tag! :: fn(e: Ast) Ast { `@c @class %e` }"],
		)
		.check("1");
}

#[test]
fn typed_notes() {
	Project::new()
		.main([
			"use geo",
			indoc! {r#"
				P :: struct {
					a: int @geo.prop.{"x", 2}
					b: int @geo.prop.{step = 3}
					c: int @geo.prop
					d: int
				}
			"#},
			"geo.show!(P)",
		])
		.lib(
			"geo",
			[
				r#"pub prop :: struct {
					range: string = "r",
					step: int = 1,
					on: bool,
				}"#,
				indoc! {r#"
					pub show! :: fn(t: Ast) Ast {
						out := loop f in def(t).items {
							s := "none"
							if p := f.note[prop]() do s = "{p.range} {p.step} {p.on}"
							`print(%s)`
						}
						`%{..out}`
					}
				"#},
			],
		)
		.check(["x 2 false", "r 3 false", "r 1 false", "none"]);

	// splices as a literal
	check(
		indoc! {r#"
			prop :: struct { range: string = "r" }
			P :: struct { a: int @prop.{"x"}, b: int }
			comp loop f in def(P).items { print(f.note[prop]()) }
		"#},
		[r#"some.(prop.{range = "x"})"#, "none"],
	);
}

#[test]
fn named_entries() {
	check(
		indoc! {r#"
			P :: struct { a: int, s: string }
			g :: fn(a: int, s: string = "") { print(a, s) }
			m! :: fn(call: Ast) Ast {
				print(call.items[1])
				`{
					g(%{..call.items})
					print(P.{ %{..call.items} })
				}`
			}
			m!(f(1, s = "hi"))
		"#},
		[r#"s = "hi""#, "1 hi", r#"P.{a = 1, s = "hi"}"#],
	);
}

#[test]
fn values_read_back() {
	check(
		indoc! {"
			Color :: enum { red, green }
			prop :: struct { c: Color, scale: float }
			P :: struct { a: int @prop.{:green, 2.5}, b: int @prop.{.red, 1.0} }
			comp loop f in def(P).items { print(f.note[prop]()) }
			comp print(`[1, 2]`.value[[]int](), `none`.value[?int](), `3`.value[?int]())
		"},
		[
			"[1, 2] none some.(3)",
			"some.(prop.{c = green, scale = 2.5})",
			"some.(prop.{c = red, scale = 1.0})",
		],
	);
}

#[test]
fn negative_literals_read_back() {
	check(
		indoc! {"
			prop :: struct { step: int, scale: float }
			P :: struct { a: int @prop.{-1, -1.5} }
			comp loop f in def(P).items { print(f.note[prop]()) }
			comp print(`-2`.str(), `-2.5`.value[float]())
		"},
		["-2 -2.5", "some.(prop.{step = -1, scale = -1.5})"],
	);
}

#[test]
fn note_arrays_and_none() {
	check(
		indoc! {r#"
			prop :: struct { names: []string, n: ?int }
			P :: struct {
				a: int @prop.{["x", "y"], none},
				b: int @prop.{[], 3},
			}
			comp loop f in def(P).items { print(f.note[prop]()) }
		"#},
		[
			r#"some.(prop.{names = ["x", "y"], n = none})"#,
			"some.(prop.{names = [], n = some.(3)})",
		],
	);
}

#[test]
fn relations() {
	check(
		indoc! {"
			Component :: trait {}
			Base :: struct { x: int }
			P :: struct { Base }
			Q :: struct { Base }
			P :< Component
			Q :< Component
			comp loop T in def(Component).claimants { print(T.name.str()) }
			comp print(def(Base).embedders.len(), def(P).embeds.contains(Base), def(Q).claims.contains(Component))
		"},
		["2 true true", "P", "Q"],
	);

	// a lib sees only the claimants it can name
	Project::new()
		.main([
			"use ecs",
			"pub P :: struct {}",
			"Q :: struct {}",
			"P :< ecs.Component",
			"Q :< ecs.Component",
			"ecs.names!()",
		])
		.lib(
			"ecs",
			[
				"pub Component :: trait {}",
				indoc! {r#"
					pub names! :: fn() Ast {
						s := "claimants:"
						loop T in def(Component).claimants {
							s = "{s} {T.name}"
						}
						`print(%s)`
					}
				"#},
			],
		)
		.check(["claimants: P"]);
}

#[test]
fn comp_loop_splices_defs_as_types() {
	Project::new()
		.main([
			"use geo",
			"@geo.mark A :: struct { x: int }",
			r#"A :< { hi :: fn() do print("A") }"#,
			"@geo.mark pub B :: struct {}",
			r#"B :< { pub hi :: fn() do print("B") }"#,
			"geo.each()",
		])
		.lib(
			"geo",
			[
				"pub mark :: ()",
				indoc! {"
					pub each :: fn() {
						comp loop T in defs(mark) {
							T.hi()
							xs: []T = [T.{}]
							print(T.name.str(), xs[0])
						}
					}
				"},
			],
		)
		.check(["A", "A A.{x = 0}", "B", "B B.{}"]);

	check(
		indoc! {"
			mark :: ()
			@mark E :: enum { a, b, c }
			comp loop T in defs(mark) { print(T.name.str(), T.count, T.b) }
		"},
		"E 3 b",
	);
}

#[test]
fn comp_loop_selects_by_shape() {
	check(
		indoc! {r"
			mark :: ()
			@mark A :: struct { x: int, y: int }
			@mark E :: enum { a, b }
			@mark pub B :: struct { x: string }
			comp loop `%T :: struct { %{..fs} }` in defs(mark) {
				print(T.str(), fs.len(), T.{})
			}
			comp loop `%T :: struct { x: %t, %{..rest} }` in defs(mark) {
				v: t = .{}
				print(T.str(), v, rest.len())
			}
			each! :: fn(body: Ast) Ast { `comp loop `%T :: struct { %{..fs} }` in defs(mark) { %body }` }
			each!(print(fs.len()))
		"},
		["A 2 A.{x = 0, y = 0}", r#"B 1 B.{x = ""}"#, "A 0 1", "B  0", "2", "1"],
	);
}

#[test]
fn map_entries_are_items() {
	check(
		indoc! {r#"
			m! :: fn(lit: Ast) Ast {
				loop entry in lit.items { print(entry) }
				`[%{..lit.items}]`
			}
			k := "one"
			print(m!([k = 1, "two" = 2]))
		"#},
		["k = 1", r#""two" = 2"#, r#"["one" = 1, "two" = 2]"#],
	);
}

#[test]
fn spliced_place_is_assignable() {
	let src = indoc! {"
		set! :: fn(place: Ast, v: Ast) Ast { `%place = %v` }
		xs := [1 2]
		set!(xs[1], 7)
		print(xs)
	"};
	check(src, "[1, 7]");

	let src = oi!(r#"
		set! :: fn(place: Ast, v: Ast) Ast { `%{place} = %v` }
		P :: struct { x: int }
		p := P.{ 1 }
		set!(p.x, 7)
		print(p.x)
	"#);
	check(src, "7");

	fail(
		"set! :: fn(v: Ast) Ast { `%{v} = 1` }\nset!(1 + 2)",
		"only a name can be assigned",
	);
}

#[test]
fn use_lands_from_a_top_level_call() {
	let imports = "imports! :: fn() Ast { `use math\nup :: fn() float { math.ceil(0.5) }` }";
	check([imports, "imports!()", "print(up() + math.floor(1.5))"], "2.0");

	let imports = "imports! :: fn() Ast { `use math.{ ceil :: floor }` }";
	fail(["use math.{ ceil }", imports, "imports!()"], "`ceil` is already");
}

#[test]
fn const_lands_from_a_top_level_call() {
	let consts = "consts! :: fn(v: Ast) Ast { `n :: 5\nm :: %v\ntwice :: fn() int { n * 2 }` }";
	check([consts, "consts!(7)", "main :: fn() { print(m + twice()) }"], "17");
}

#[test]
fn const_lands_in_a_library_module() {
	let lib = [
		"mk! :: fn() Ast { `pub x :: 3` }",
		"mk!()",
		"pub get :: fn() int { a : [x]int = .[]; a.len() }",
	];
	Project::new().main(["use m", "print(m.x, m.get())"]).lib("m", lib).check("3 3");
}

#[test]
fn use_takes_unquoted_names() {
	let uses = "uses! :: fn(alias: Ast, m: Ast) Ast { fs := [`ceil`]; `%alias :: use %m\nuse math.{ %{..fs} }` }";
	check([uses, "uses!(mm, core.math)", "print(mm.floor(ceil(1.5)))"], "2.0");
}

#[test]
fn macro_built_type() {
	// as a field
	let src = oi! {
		use math.Vec2
		Body :: struct { pos: Vec2 }
		height :: fn(body: Body) float { body.pos.y }
		print(height(Body.{ pos = .{ 1.0, 2.0 } }))
	};
	check(src, "2.0");

	// in method sig
	let src = oi! {
		use math.Vec2
		use json
		Body :: struct { pos: Vec2[int] }
		Body :< { moved :: fn(self) Body { self } }
		print(Body.{ pos = .{ 1, 2 } }.moved().pos.y)
		print((1 2).to_json())
	};
	check(src, ["2", "[1,2]"]);
}

#[test]
fn quoted_index_assign_keeps_rhs_writes() {
	let src = oi!(r#"
		m: [int]int
		put :: fn() int { m[1] = 1; 2 }
		set! :: fn(map: Ast) Ast { `%map[0] = put()` }
		main :: fn() { set!(m); print(m) }
	"#);
	check(src, "[1 = 1, 0 = 2]");
}
