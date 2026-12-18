use crate::helpers::*;

#[test]
fn annotation_forms() {
	check(
		indoc! {r#"
			opt :: ()
			deprecated :: struct { reason: string }
			warn :: deprecated.{reason = "old"}
			@:awesome
			@deprecated.{reason = "use speak()"}
			pub yell :: fn() string { "AAA" }
			@warn
			speak :: fn() string { "hi" }
			@deprecated
			thing :: fn() string { "ok" }
			User :: struct { name: string @opt, id: string @required, tag: string @:required }
			u := User.{ name = "Todd", id = "1", tag = "t" }
			print("{yell()} {speak()} {thing()} {u.name}")
		"#},
		"AAA hi ok Todd",
	);
}

#[test]
fn annotation_fn_call_is_folded() {
	check(
		indoc! {r#"
			deprecated :: struct { reason: string }
			warn :: deprecated.{ reason = "old" }
			mark :: fn(who: string) deprecated { deprecated.{ "use " + who } }
			@mark("speak")
			yell :: fn() string { "AAA" }
			print(yell())
		"#},
		"AAA",
	);
}

#[test]
fn marker_lives_outside_the_value_namespace() {
	check(
		indoc! {r#"
			c :: fn() int { 7 }
			@c
			Pt :: struct { x: int, y: int }
			print(c())
		"#},
		"7",
	);
}

#[test]
fn annotation_rejections() {
	fail(["@bogus.{}", "thing :: fn() int { 1 }"], "`bogus` is not a struct");
	fail(
		[
			"deprecated :: struct { reason: string }",
			r#"x :: "hi""#,
			"@deprecated.{x}",
			"thing :: fn() int { 1 }",
		],
		"annotation arguments must be literal values",
	);
	fail(
		[
			"deprecated :: struct { reason: string }",
			r#"@deprecated.{"a", reason = "b"}"#,
			"thing :: fn() int { 1 }",
		],
		"`reason` was already set positionally",
	);
	fail(
		["Foo :: struct {}", "@:awesome", "Foo :< Eq"],
		"annotations only attach to definitions",
	);
	fail(
		[
			"Settings :: struct { idk: int = 7 }",
			"take :: fn(settings: Settings) {}",
			"take()",
		],
		"expects 1 argument",
	);
	fail(["@nope!", "f :: fn() int { 1 }"], "no macro named");
	fail(
		["@export", "greet :: fn(name: string) int { 1 }"],
		"has no C representation",
	);
}

#[test]
fn required_field_omitted() {
	fail(
		indoc! {"
			Foo :: struct { n: int @required }
			f := Foo.{}
		"},
		"`Foo.n` is required",
	);
	fail(
		indoc! {"
			Box[T] :: struct { v: T, n: int @required }
			b := Box.{v = 1}
		"},
		"is required",
	);
	fail(
		indoc! {"
			@params
			Settings :: struct { idk: int @required }
			take :: fn(settings: Settings) { print(settings.idk) }
			take()
		"},
		"is required",
	);
}

#[test]
fn required_field_provided() {
	check(
		indoc! {r#"
			Foo :: struct { n: int @required }
			a := Foo.{n = 1}
			b := Foo.{2}
			c := Foo.{..a}
			print("{a.n} {b.n} {c.n}")
		"#},
		"1 2 1",
	);
}

#[test]
fn params_omits_trailing_struct() {
	check(
		indoc! {"
			@params
			Settings :: struct { idk: int = 7 }
			User :: struct {}
			User :< {
				with_settings :: fn(self; settings: Settings) { print(settings.idk) }
			}
			take :: fn(settings: Settings) { print(settings.idk) }
			u := User.{}
			u.with_settings()
			take()
			take(.{idk = 1})
		"},
		["7", "7", "1"],
	);
}

#[test]
fn attr_macro_over_annotated_def() {
	check(
		indoc! {"
			deprecated :: struct { reason: string }
			keep! :: fn(input: Ast) Ast {
				print(input.notes[0].str())
				`%input`
			}
			@keep!
			@deprecated
			f :: fn() int { 42 }
			print(f())
		"},
		["deprecated", "42"],
	);
}

#[test]
fn notes_reach_the_def_a_macro_call_expands_to() {
	let src = oi! {
		mark :: ()
		@mark @:slow test! "x" {}
		comp loop d in defs(mark) { print(d.notes.len()) }
	};
	check(src, "3");
}

#[test]
fn quoted_notes_unquote() {
	let src = indoc! {"
		mark :: ()
		noted! :: fn(note: Ast) Ast {
			tags := [`:slow`, `:live`]
			`@%note @%{..tags} foo :: fn() int { 1 }`
		}
		noted!(mark)
		comp loop d in defs(mark) { print(d.notes.len()) }
	"};
	check(src, "3");
}

#[test]
fn core_test_note_reads_back() {
	let src = oi! {
		@test.{ skip = true } foo :: fn() {}
		comp loop d in defs(test) do print(d.note[test]())
	};
	check(src, r#"some.(test.{name = "", skip = true})"#);
}

#[test]
fn notes_before_an_attr_macro_reach_its_def() {
	let src = oi! {
		keep! :: fn(input: Ast) Ast do input
		mark :: ()
		@mark @keep! A :: struct { x: int }
		A :< {
			@mark @keep! f :: fn(self) int do self.x
		}
		comp loop d in defs(mark) { print(d.name) }
		print(A.{ 2 }.f())
	};
	check(src, "A\n2");
}

// binds, struct fills and claim fills
#[test]
fn attr_macro_positions() {
	check(
		indoc! {"
			keep! :: fn(input: Ast) Ast { `%input` }
			Show :: trait { show : fn(self) int }
			Point :: struct {
				x: int
				@keep! double :: fn(self) int { self.x * 2 }
			}
			Point : Show < {
				@keep! show :: fn(self) int { self.x }
			}
			@keep! answer :: 5
			print(Point.{ x = 7 }.show() + Point.{ x = 1 }.double() + answer)
		"},
		"14",
	);
}

#[test]
fn attr_macro_args_arrive_as_one_list() {
	check(
		indoc! {"
			def! :: fn(input: Ast, args: Ast) Ast {
				a := args.items
				name := a[0]
				`
				%name :: %{a[1]}
				%input
				`
			}
			@def!(VERSION, 3)
			compute :: fn() int { 39 }
			print(VERSION + compute())
		"},
		"42",
	);
}

#[test]
fn qualified_attr_macro() {
	crate::common::Project::new()
		.file(
			"main.oi",
			[
				"module main",
				"use util",
				"@util.keep!",
				"f :: fn() int { 42 }",
				"print(f())",
			],
		)
		.file(
			"util/lib.oi",
			["module util", "pub keep! :: fn(input: Ast) Ast { `%input` }"],
		)
		.check("42");
}

#[test]
fn qualified_field_annotation() {
	crate::common::Project::new()
		.file(
			"main.oi",
			[
				"module main",
				"use idk",
				"read_export! :: fn(input: Ast) Ast {",
				"	n := input.items[0].notes[0]",
				"	print(n.items[0])",
				"	print(n.items[1])",
				"	print(input.items[1].notes[0].items[1])",
				"	`%input`",
				"}",
				"@read_export!",
				"Thing :: struct { x: int @idk.export.{ 0, 10 }, idk.export @idk.export.{ 1, 2 } }",
			],
		)
		.file(
			"idk/lib.oi",
			["module idk", "pub export :: struct { lo: int, hi: int }"],
		)
		.check(["0", "10", "2"]);
}

#[test]
fn oi_fn_crosses_the_c_abi_without_a_symbol() {
	check(
		indoc! {r#"
			@export
			call_with_getter_cb :: fn(cb: fn(get: fn() i32) i32) i32 { 42 }
			my_cb :: fn(get: fn() i32) i32 { get() }
			print(call_with_getter_cb(my_cb))
		"#},
		"42",
	);
}

#[test]
fn c_fn_types() {
	check(
		indoc! {"
			GetProc :: @c fn(name: cstr) ptr
			@c
			Iface :: struct { init: @c fn() bool, tick: @c fn(dt: f32) }
			print(Iface.size)
			print(@c fn (n: i32) bool { n > 0 })
		"},
		["16", "<fn>"],
	);
	check(
		indoc! {"
			C :: @c fn(i32) i32
			f: C = @c fn(n) { n + 1 }
			print(f(1))
		"},
		"2",
	);
}

#[test]
fn c_fns_take_plain_enums() {
	check(
		indoc! {"
			Mode :: enum { a, b, c = 3 }
			S :: struct { f: @c fn(m: Mode) int }
			pick :: fn(m: Mode) int {
				match m { .a => 1, .c => 3, _ => 0 }
			}
			print(S.{ f = pick }.f(.c))
		"},
		"3",
	);
	fail(["@c", "f :: fn() {}"], "`@c` marks a C layout, not a fn");
}

#[test]
fn annotated_types_are_checked() {
	fail(["f :: fn(cb: @c fn(s: string)) {}"], "`@c fn` can't cross the C ABI");
	fail(
		["n := 3", "h := @c fn (x: i32) i32 { x + n }"],
		"`@c` fns can't capture",
	);
	fail(
		["f :: fn(cb: @stdcall fn(x: i32)) {}"],
		"`@stdcall fn(i32) ()` isn't a type",
	);
	fail(["x := @c 5"], "`@c int` isn't a type");
}

#[test]
fn pure_fn_rejects_impure_calls() {
	fail(
		["@pure", "f :: fn() { print(1) }", "f()"],
		"isn't allowed in a `@pure` fn",
	);
	fail(
		["g :: fn() int { 1 }", "@pure", "f :: fn() int { g() }", "f()"],
		"isn't allowed in a `@pure` fn",
	);
}

#[test]
fn pure_fn_values() {
	check(
		indoc! {"
			apply :: fn(f: @pure fn(int) int, x: int) int { f(x) }
			@pure
			square :: fn(x: int) int { x * x }
			@pure
			twice :: fn(x: int) int {
				step := fn(y: int) int { y + 1 }
				step(step(square(x)))
			}
			print(apply(@pure fn(x: int) int { x * x }, 4))
			print(twice(2))
		"},
		["16", "6"],
	);
	// the nested literal inherits purity, and a marked one can't capture
	fail(
		[
			"@pure",
			"f :: fn(x: int) int { g := fn(y: int) int { print(y); y }; g(x) }",
			"f(1)",
		],
		"isn't allowed in a `@pure` fn",
	);
	fail(
		["k := 3", "sq := @pure fn(x: int) int { x * k }", "sq(2)"],
		"can't capture",
	);
}

#[test]
fn glob_import_shadows_a_core_marker() {
	crate::common::Project::new()
		.file(
			"main.oi",
			["with use m", "@export.{ 1 }", "f :: fn() int do 2", "print(f())"],
		)
		.file("m.oi", ["module m", "pub export :: struct { lo: int }"])
		.check("2");
}

#[test]
fn local_type_shadows_a_core_marker() {
	let greet = "greet :: fn(name: string) int { 1 }";
	check(["export :: struct {}", "@export", greet, r#"print(greet("hi"))"#], "1");
	fail(
		["export :: struct {}", "@core.export", greet],
		"has no C representation",
	);
}

#[test]
fn memo_caches_by_args() {
	let src = oi! {
		@memo!
		paths :: fn(x, y: int, tag: string) int {
			if x == 0 || y == 0 do return 1
			paths(x - 1, y, tag) + paths(x, y - 1, tag)
		}
		print(paths(30, 30, "a"))
	};
	check(src, "118264581564861424");
	assert_clean(src);
}
