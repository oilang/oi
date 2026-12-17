use indoc::indoc;

use crate::common::Project;
use crate::helpers::{check, fail};

#[test]
fn module_decl() {
	check(["module main", r#"print("ok")"#], "ok");
	check(["module other", r#"print("ok")"#], "ok");
	fail(["x :: 1", "module main"], "`module` must come first");
}

#[test]
fn import_missing() {
	fail("use nope", "cannot find module `nope`");
	fail("use a.b.c", "cannot find module `a.b`");
	fail("x :: use a.b.{ c }", "cannot find module `a.b`");
}

#[test]
fn import_trait() {
	check(["use core.{ Cmp }", "print(int is Cmp)"], "true");
	check(["use core.{ Order :: Cmp }", "print(int is Order)"], "true");
}

#[test]
fn core_is_bound() {
	check(["f :: fn(a: core.Alloc) { print(core.inf) }", "f(core.arena())"], "inf");
	check(["core :: 3", "print(core)"], "3");
}

#[test]
fn rt_is_internal_to_core() {
	fail(["use rt"], "internal to core");
}

const MEMSET: &str = "pub memset : fn(p: ptr, c: int, n: usize) : foreign";
const QSORT: &str = "pub qsort : fn(base: ptr, n: usize, size: usize, cmp: fn(a: ptr, b: ptr) i32) : foreign";

#[test]
fn foreign_resolves_process_symbols() {
	Project::foreign(["print(unsafe cext.abs(-5))"], ["pub abs : fn(x: i32) i32 : foreign"]).check("5");
}

#[test]
fn list_static_compiles_in_a_module() {
	Project::new()
		.file("main.oi", ["use seenmod", "main :: fn() { print(seenmod.seen.len()) }"])
		.file("seenmod.oi", ["module seenmod", r#"pub seen: []string = [""]"#])
		.check("1");
}

#[test]
fn foreign_cstr_param_calls_strlen() {
	Project::foreign(
		[r#"print(unsafe cext.strlen("hi!".cstr()))"#],
		["pub strlen : fn(s: cstr) usize : foreign"],
	)
	.check("3");
}

#[test]
fn foreign_ptr_roundtrips() {
	Project::foreign(
		["p := unsafe cext.malloc(16)", "unsafe cext.free(p)", ":done"],
		[
			"pub malloc : fn(size: usize) ptr : foreign",
			"pub free : fn(p: ptr) : foreign",
		],
	)
	.check(":done");
}

#[test]
fn foreign_typed_read_copies_out() {
	Project::foreign(
		[
			"buf: []i32 = .[7, 8, 9]",
			"unsafe cext.memset(buf.ptr, 0, 4)",
			"print(unsafe buf.ptr.array[i32](3))",
		],
		MEMSET,
	)
	.check("[0, 8, 9]");
}

#[test]
fn fn_type_alias_casts_a_ptr() {
	Project::foreign(
		[
			"Abs :: fn(n: i32) i32",
			r#"abs := unsafe { Abs.(cext.dlsym(ptr.(0), "abs")) }"#,
			"print(abs(-5))",
		],
		["pub dlsym : fn(handle: ptr, name: cstr) ptr : foreign"],
	)
	.check("5");
}

#[test]
fn a_c_fn_sheds_its_cell_and_takes_it_back() {
	Project::foreign(
		[
			"Abs :: @c fn(n: i32) i32",
			"on_init :: fn(get: Abs) i32 { get(-21) * 2 }",
			r#"run :: fn(init: @c fn(get: Abs) i32) i32 { init(unsafe Abs.(cext.dlsym(ptr.(0), "abs"))) }"#,
			"print(run(on_init))",
			r#"boxed: fn(n: i32) i32 = unsafe Abs.(cext.dlsym(ptr.(0), "abs"))"#,
			"print(boxed(-5))",
		],
		["pub dlsym : fn(handle: ptr, name: cstr) ptr : foreign"],
	)
	.check(["42", "5"]);
}

#[test]
fn foreign_takes_an_oi_fn_as_a_callback() {
	Project::foreign(
		[
			"cmp :: fn(a: ptr, b: ptr) i32 { unsafe { a.array[i32](1)[0] - b.array[i32](1)[0] } }",
			"buf: []i32 = .[3, 1, 2]",
			"unsafe cext.qsort(buf.ptr, 3, 4, cmp)",
			"print(buf)",
			"inline: []i32 = .[6, 5, 4]",
			"unsafe cext.qsort(inline.ptr, 3, 4, fn(a: ptr, b: ptr) i32 { unsafe { a.array[i32](1)[0] - b.array[i32](1)[0] } })",
			"print(inline)",
		],
		QSORT,
	)
	.check(["[1, 2, 3]", "[4, 5, 6]"]);
}

#[test]
fn foreign_callback_rejects_a_closure() {
	Project::foreign(
		[
			"k := 1",
			"bad := fn(s: i32) () { print(k) }",
			"unsafe cext.signal(2, bad)",
		],
		["pub signal : fn(sig: i32, handler: fn(s: i32)) ptr : foreign"],
	)
	.fail_with("`@c` fns can't capture");
}

#[test]
fn raw_memory_needs_unsafe() {
	fail(
		["buf: []u8 = .[1]", "buf.ptr.array[u8](1)"],
		"`ptr.array` needs `unsafe`",
	);
	fail(
		["abs : fn(x: i32) i32 : foreign", "print(abs(-5))"],
		"`abs` needs `unsafe`",
	);
	fail(["@unsafe peek :: fn() {}", "peek()"], "`peek` needs `unsafe`");
}

#[test]
fn unsafe_fn_value_needs_unsafe() {
	fail(["@unsafe peek :: fn() {}", "f := peek", "f()"], "`peek` needs `unsafe`");
	check(
		["@unsafe peek :: fn() int { 1 }", "f := unsafe peek", "print(f())"],
		"1",
	);
}

#[test]
fn fn_ptr_cast_needs_a_c_signature() {
	fail(
		["Bad :: fn(s: string) int", "f := unsafe Bad.(ptr.(0))"],
		"can't cross the C ABI",
	);
}

#[test]
fn foreign_unknown_symbol_fails() {
	Project::foreign(["unsafe cext.dne()"], ["pub dne : fn() int : foreign"]).fail_with("unknown foreign symbol");
}

#[test]
fn link_dlopens_named_library() {
	Project::foreign(
		["print(unsafe { cext.zlibVersion().str() }[0..1])"],
		[r#"@link.{"z"}"#, "pub zlibVersion : fn() cstr : foreign"],
	)
	.check("1");
}

#[test]
fn link_renames_the_symbol() {
	Project::foreign(
		["print(unsafe cext.magnitude(-5))"],
		[r#"@link.{name = "abs"}"#, "pub magnitude : fn(x: i32) i32 : foreign"],
	)
	.check("5");
}

#[test]
fn foreign_bool_reads_only_its_byte() {
	Project::foreign(
		["print(unsafe cext.nonzero(-257))"],
		[r#"@link.{name = "abs"}"#, "pub nonzero : fn(x: i32) bool : foreign"],
	)
	.check("true");
}

#[test]
fn c_struct_writes_at_c_offsets() {
	let src = indoc! {"
		@c
		S :: struct { a: u8, ok: bool, b: u32 }
		buf: []u8 = .[9, 9, 9, 9, 9, 9, 9, 9]
		unsafe { buf.ptr.write(S.{ a = 1, ok = true, b = 2 }) }
		print(buf)
	"};
	check(src, "[1, 1, 9, 9, 2, 0, 0, 0]");
}

#[test]
fn c_struct_roundtrips_nested() {
	let src = indoc! {"
		@c Inner :: struct { x: u16, y: u16 }
		@c Outer :: struct { tag: u8, on: bool, inner: Inner }
		buf: []u8 = .[0, 0, 0, 0, 0, 0]
		unsafe { buf.ptr.write(Outer.{ tag = 7, on = true, inner = Inner.{ x = 1, y = 2 } }) }
		print(buf)
		o := unsafe { buf.ptr.read[Outer]() }
		print(o.on)
		print(o.inner.y)
	"};
	check(src, ["[7, 1, 1, 0, 2, 0]", "true", "2"]);
}

#[test]
fn c_struct_sizes_enums_by_backing() {
	let src = indoc! {"
		Mode : i8 : enum { a = -2, b = 100 }
		@c S :: struct { m: Mode, n: Mode }
		buf: []u8 = .[0, 0]
		unsafe { buf.ptr.write(S.{ m = .a, n = .b }) }
		s := unsafe { buf.ptr.read[S]() }
		print(buf, S.size, s.m == .a, s.n == .b)
	"};
	check(src, "[254, 100] 2 true true");
}

#[test]
fn c_struct_roundtrips_fixed_array() {
	let src = indoc! {"
		@c Xform :: struct { m: [4]f32, id: i32 }
		buf: []u8 = .[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
		unsafe { buf.ptr.write(Xform.{ m = .[1.5, 2.5, 3.5, 4.5], id = 7 }) }
		print(unsafe { buf.ptr.offset(16).array[i32](1) })
		x := unsafe { buf.ptr.read[Xform]() }
		print(x.m)
		print(Xform.size)
		print(comp Xform.size)
		sized: [Xform.size]u8
		print(sized.len())
	"};
	check(src, ["[7]", "[1.5, 2.5, 3.5, 4.5]", "20", "20", "20"]);
}

#[test]
fn c_struct_rejects_missing_c_repr() {
	fail(["@c Bad :: struct { s: string }"], "`Bad.s` has no C representation");
	// 1 vs. 8 bytes
	fail(
		["@c Wide :: struct { flags: [4]bool }"],
		"`Wide.flags` has no C representation",
	);
	fail(["@c Bad :: struct { cb: fn(s: string) }"], "has no C representation");
	let src = indoc! {r#"
		buf: []u8 = .[0]
		unsafe { buf.ptr.write("hi") }
	"#};
	fail(src, "`string` has no C layout");
}

#[test]
fn c_struct_roundtrips_fn_field() {
	// TODO: revisit buf with a repeat fn or something sane
	let src = indoc! {"
		@c Init :: struct { level: i32, cb: fn(n: i32) i32 }
		double :: fn(n: i32) i32 { n * 2 }
		buf: []u8 = .[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
		unsafe { buf.ptr.write(Init.{ level = 1, cb = double }) }
		i := unsafe { buf.ptr.read[Init]() }
		f := i.cb
		print(f(21))
	"};
	check(src, "42");
}

#[test]
fn c_struct_fn_field_rejects_a_closure() {
	let src = indoc! {"
		@c Init :: struct { cb: fn(n: i32) i32 }
		k := 2
		Init.{ cb = fn [move k] (n: i32) i32 { n * k } }
	"};
	fail(src, "`@c` fns can't capture");
}

#[test]
fn qualified_static_access() {
	Project::new()
		.file(
			"main.oi",
			indoc! {"
				use shapes
				f :: fn(p: shapes.Point) int { p.x + p.y }
				print(f(shapes.Point.of(1, 2)))
				print(shapes.Kind.circle.str())
				print(shapes.Point.ORIGIN.x)
			"},
		)
		.file(
			"shapes.oi",
			indoc! {"
				module shapes
				pub Point :: struct { pub x: int, pub y: int }
				Point :< {
					pub of :: fn(x: int, y: int) Point { Point.{ x = x, y = y } }
					pub ORIGIN :: Point.{ x = 0, y = 0 }
				}
				pub Kind :: enum { circle, square }
			"},
		)
		.check(["3", "circle", "0"]);
}

#[test]
fn const_exprs() {
	Project::new()
		.main(["use util", "print(util.half)", "print(util.low)"])
		.lib("util", ["pub half :: 10 / 2", "pub low :: -2147483647 - 1"])
		.check(["5", "-2147483648"]);
}

#[test]
fn consts_resolve_types_in_their_module() {
	Project::new()
		.main(["use m", "print(m.a, m.b)"])
		.lib("m", ["pub E :: enum { n }", "pub a : [E]() : .[.n]", "pub b :: [E.n]"])
		.check("{.n} [n]");
}

#[test]
fn memo_wraps_a_pub_module_fn() {
	Project::new()
		.main(["use m", "print(m.fib(50))"])
		.lib(
			"m",
			[
				"@memo! pub fib :: fn(n: int) int {
					if n < 2 do n else {
						fib(n - 1) + fib(n - 2)
					}
				}",
			],
		)
		.check("12586269025");
}

#[test]
fn imported_alias_body_resolves_in_its_module() {
	Project::new()
		.file("main.oi", ["use m", "print(m.get())"])
		.file(
			"m.oi",
			[
				"module m",
				"B :: bool",
				"pub J :: :null | B",
				"pub get :: fn() J { true }",
			],
		)
		.check("true");
}

#[test]
fn generic_struct_fields_resolve_in_their_module() {
	Project::new()
		.file("main.oi", ["use m", "g := m.G[int].{}", "print(g.t)"])
		.file(
			"m.oi",
			[
				"module m",
				"Foo :: struct { v: int }",
				"pub G[T] :: struct { pub c: Foo, pub t: T }",
			],
		)
		.check("0");
}

#[test]
fn reflected_defs_resolve_in_the_callers_module() {
	Project::new()
		.main([
			"use m",
			"P :: struct { x: int }",
			"main :: fn() { print(m.copy(P.{x = 3})) }",
		])
		.lib(
			"m",
			[
				"P :: struct { s: string }",
				"pub copy[T] :: fn(v: T) T {
					T.{
						comp loop f in def(T).items { %{f.name} = v.%{f.name} }
					}
				}",
			],
		)
		.check("P.{x = 3}");
}

#[test]
fn trait_defaults_reflect_their_claimant() {
	Project::new()
		.main(["use foo", "foo.make().show()", "foo.Box.{ 2.5 }.show()"])
		.lib(
			"show",
			[r#"pub Show :: trait {
				show :: fn(self) {
					comp loop f in def(Self).items {
						print("{f.name} = {self.(f.name)}")
					}
				}
			}"#],
		)
		.lib(
			"foo",
			[
				"use show",
				"pub P :: struct { x: int, pub y: int }",
				"P :< show.Show",
				"pub Box[T] :: struct { pub v: T }",
				"Box[T] :< show.Show",
				"pub make :: fn() P { P.{ x = 1, y = 2 } }",
			],
		)
		.check(["x = 1", "y = 2", "v = 2.5"]);
}

#[test]
fn trait_fields_resolve_in_their_defining_module() {
	Project::new()
		.file(
			"main.oi",
			[
				"use shapes",
				"use shapes.{ Has Kind }",
				"Own :: trait { size: shapes.Size }",
				"A :: struct { size: shapes.Size }",
				"A : Own < {}",
				"B :: struct { kind: Kind }",
				"B : Has < {}",
				"C :: struct { kind: Kind }",
				"C : shapes.Has < {}",
				"main :: fn() { print(1) }",
			],
		)
		.file(
			"shapes/mod.oi",
			[
				"module shapes",
				"pub Kind :: enum { a b }",
				"pub Size :: struct { w: int }",
				"pub Has :: trait { kind: Kind }",
			],
		)
		.check("1");
}

#[test]
fn comp_selects_a_module() {
	Project::new()
		.main([
			"use posix",
			"use win32",
			"os :: comp if BUILD_OS == :windows do win32 else do posix",
			"main :: fn() { print(os.name()); with os do print(name()) }",
		])
		.lib("posix", [r#"pub name :: fn() string do "posix""#])
		.lib("win32", [r#"pub name :: fn() string do "win32""#])
		.check(["posix", "posix"]);
}

#[test]
fn comp_if_lands_its_imports_in_the_block() {
	Project::new()
		.main(indoc! {r#"
			main :: fn() {
				comp if BUILD_OS == :windows { use win32 } else { use posix.{ name } }
				os :: comp if BUILD_OS == :windows { use win32 } else { use posix }
				print(name(), os.name())
			}
		"#})
		.lib("posix", [r#"pub name :: fn() string do "posix""#])
		.check("posix posix");
}

#[test]
fn use_scopes_to_its_block() {
	let posix = [r#"pub name :: fn() string do "posix""#];
	Project::new()
		.main(indoc! {r#"
			label :: fn() string do "mine"
			main :: fn() {
				use posix
				if true { os :: use posix.{ name }; print(os.name()) }
				{ with use posix; print(name()) }
				{ comp if true { use posix.{ label :: name }; print(label()) } }
				show := fn() string do posix.name()
				print(show(), label())
			}
		"#})
		.lib("posix", posix)
		.check(["posix", "posix", "posix", "posix mine"]);
	Project::new()
		.main("main :: fn() { if true { use posix }; print(posix.name()) }")
		.lib("posix", posix)
		.fail_with("undefined variable `posix`");
}

#[test]
fn orphan_claims_scope_to_the_package() {
	let main = [
		"use shapes",
		"use show",
		"shapes.P : show.Show < { show :: fn(self) int do 1 }",
		"print(shapes.P.{ x = 2 }.show())",
	];
	Project::new()
		.main(main)
		.lib("shapes", ["pub P :: struct { pub x: int }"])
		.lib("show", ["pub Show :: trait { show: fn(self) int }"])
		.check("1");
	Project::new()
		.main(main)
		.file("lib/shapes/lib.oi", ["pub P :: struct { pub x: int }"])
		.file("lib/show/lib.oi", ["pub Show :: trait { show: fn(self) int }"])
		.fail_with("`P : Show` is an orphan claim");
}

#[test]
fn unnamed_lib_fns_are_never_checked() {
	Project::new()
		.main(["use util", "print(util.half())"])
		.lib(
			"util",
			[
				"pub half :: fn() int do 5",
				"pub stale :: fn(m: Missing) int do 0",
				"pub P :: struct { pub x: int }",
				"P :< { pub gone :: fn(self, m: Missing) {} }",
			],
		)
		.check("5");
}

#[test]
fn lib_files_parse_once_named() {
	Project::new()
		.main(["use util", "print(util.seven())"])
		.lib(
			"util",
			[
				r#"get! :: fn(n: Ast) Ast do `%{ident("val_" + n.str())}()`"#,
				"pub seven :: fn() int do get!(seven)",
			],
		)
		.file(
			"util/val.oi",
			[
				"module util",
				"link :: fn() int do 7",
				"val_seven :: fn() int do link()",
			],
		)
		.file(
			"util/stale.oi",
			[
				"module util",
				"pub Stale :: struct { m: Missing }",
				"Stale : Eq < {}",
				"int : From[Stale] < { from :: fn(s: Stale) int do 0 }",
			],
		)
		.check("7");
}

#[test]
fn held_file_reaches_core_submodules() {
	Project::new()
		.main(["use util", "print(util.seven())"])
		.lib(
			"util",
			[
				r#"get! :: fn(n: Ast) Ast do `%{ident("val_" + n.str())}()`"#,
				"pub seven :: fn() int do get!(seven)",
			],
		)
		.file(
			"util/val.oi",
			["module util", "val_seven :: fn() int do int.(core.math.floor(7.5))"],
		)
		.check("7");
}

#[test]
fn held_claim_reached_through_its_methods() {
	Project::new()
		.main(["use util", "print(util.seven())"])
		.lib("util", ["pub seven :: fn() int do 5.bump() + 2"])
		.file(
			"util/bumpy.oi",
			[
				"module util",
				"pub Bumpy :: trait { bump: fn(self) int }",
				"int : Bumpy < { bump :: fn(self) int do self }",
			],
		)
		.check("7");
}

#[test]
fn comp_fills_held_files() {
	Project::new()
		.main(["use util", "print(util.seven())"])
		.lib(
			"util",
			[
				r#"get! :: fn(n: Ast) Ast do `%{ident("val_" + n.str())}()`"#,
				"pub seven :: fn() int do comp get!(seven)",
			],
		)
		.file("util/val.oi", ["module util", "val_seven :: fn() int do 7"])
		.check("7");
}
