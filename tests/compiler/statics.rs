use indoc::indoc;

use crate::common::Project;
use crate::helpers::{assert_clean, check, fail, oi};

#[test]
fn static_is_shared_by_every_fn() {
	let src = oi! {
		counter := 0
		foo: []int
		idk := [ "foo" "bar" ]

		bump :: fn() { counter = counter + 1 }
		peek :: fn() { print(idk) }

		main :: fn() {
			bump()
			bump()
			peek()
			idk << "baz"
			print(counter, foo.len(), idk.len())
		}
	};
	check(src, [r#"["foo", "bar"]"#, "2 0 3"]);
}

#[test]
fn script_static_is_shared_by_every_fn() {
	let src = oi! {
		total := 0
		bump :: fn() do total += 1
		total = 10
		bump()
		print(total)
	};
	check(src, "11");
}

#[test]
fn struct_static_is_assignable_whole_and_by_field() {
	let src = oi! {
		Godot :: struct { ptr: int, name: string }

		handle := Godot.{}

		boot :: fn() { handle = Godot.{ 7, "godot" } }

		main :: fn() {
			print(handle.ptr)
			boot()
			print("{handle.ptr} {handle.name}")
			handle.ptr = 9
			print(handle.ptr)
		}
	};
	check(src, ["0", "7 godot", "9"]);
}

#[test]
fn pub_static_crosses_modules() {
	Project::new()
		.file(
			"main.oi",
			[
				"use mem",
				"main :: fn() { mem.track(3); mem.track(4); print(mem.used, mem.RED == mem.E.green) }",
			],
		)
		.file(
			"mem.oi",
			[
				"module mem",
				"pub used := 0",
				"pub track :: fn(n: int) { used = used + n }",
				"pub E :: enum { red green }",
				"pub RED :: E.green",
			],
		)
		.check("7 true");
}

#[test]
fn static_is_read_only_outside_its_module() {
	Project::new()
		.file("main.oi", ["use mem", "main :: fn() { mem.used = 9 }"])
		.file("mem.oi", ["module mem", "pub used := 0"])
		.fail_with("cannot assign to `mem.used` outside module");
}

#[test]
fn static_needs_a_comptime_initializer() {
	Project::new()
		.file("main.oi", ["use thing", "main :: fn() { print(thing.n) }"])
		.file(
			"thing.oi",
			["module thing", "pub n := compute()", "compute :: fn() int { 5 }"],
		)
		.fail_with("a static needs a comptime initializer");
}

#[test]
fn pure_fns_cannot_touch_statics() {
	let src = indoc! {"
		total := 42

		@pure
		peek :: fn() int { total }

		main :: fn() { print(peek()) }
	"};
	fail(src, "`total` isn't allowed in a `@pure` fn");
}

#[test]
fn top_level_const_works_alongside_main() {
	let src = indoc! {r#"
		N :: 3
		A :: 1 + 2
		GREETING :: "hi"
		E :: enum { red green }
		RED :: E.green

		main :: fn() {
			buf : [N]int
			print("{GREETING} {buf.len()} {A}")
			print(match RED {
				E.red => "r",
				E.green => "g",
			})
		}
	"#};
	check(src, ["hi 3 3", "g"]);
}

#[test]
fn local_consts_size_arrays_in_scope() {
	check(
		oi! {
			N :: 5
			main :: fn() {
				N :: 3
				{
					N :: 2
					ys : [N]int
					print(ys.len())
				}
				zs : [N]int
				print(zs.len())
			}
		},
		["2", "3"],
	);
	fail(
		oi! {
			N :: 3
			main :: fn() {
				N :: [1].len()
				xs : [N]int
			}
		},
		"an array length must be a constant",
	);
}

#[test]
fn nested_struct_literal_const() {
	let src = indoc! {"
		P :: struct { x: int }
		L :: struct { a: P, b: P }
		K :: L.{ P.{ 1 }, P.{ 2 } }
		main :: fn() { print(K.b.x) }
	"};
	check(src, "2");
}

#[test]
fn typed_const_types_its_anon_literals() {
	let src = oi! {
		Dir :: enum { n e s w }
		tiles : [](rune, [Dir](), int) : [('#', .[], 0) ('|', .[.n .s], 2)]
		main :: fn() { print(tiles[1]) }
	};
	check(src, "(|, {.n .s}, 2)");
	fail(["x :: [1].len()", "main :: fn() {}"], "cannot evaluate this");
}

#[test]
fn array_static_rejects_mixed_element_types() {
	let src = indoc! {r#"
		idk := [ "foo" 3 ]
		main :: fn() { print(idk) }
	"#};
	fail(src, "array elements are string and int");
}

#[test]
fn empty_array_static_needs_an_annotation() {
	let src = indoc! {"
		idk := []
		main :: fn() { print(idk) }
	"};
	fail(src, "an empty array needs a type annotation");
}

#[test]
fn bind_groups_split_into_statics_and_consts() {
	let src = indoc! {r#"
		a :: b :: 4
		pub x := y := 2
		m : int = n : int = 3

		main :: fn() {
			m = 10
			print(a, b, x, y, m, n)
		}
	"#};
	check(src, "4 4 2 2 10 3");
}

#[test]
fn static_takes_its_type_from_a_call() {
	check(
		oi! {
			f :: fn() int do 3
			x := f()
			main :: fn() do print(x)
		},
		"3",
	);
}

#[test]
fn statics_own_their_values_until_exit() {
	let src = oi! {
		P :: struct { xs: []int }
		p: P
		m: [string]int = ["a" = 1]
		copy := m
		File :: struct { fd: int }
		File : Drop < {
			drop :: fn(mut self) { print("drop", self.fd) }
		}
		log := File.{ fd = 3 }

		main :: fn() {
			copy["b"] = 2
			print(m, copy, log.fd)
		}
	};

	check(src, r#"["a" = 1] ["a" = 1, "b" = 2] 3"#);
	assert_clean(src);
}
