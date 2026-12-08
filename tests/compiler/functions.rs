use crate::helpers::*;

#[test]
fn fn_calls() {
	let src = indoc! {"
		a :: fn() int { b() + 1 }
		b :: fn() int { 41 }
		area :: fn() int {
			width :: 12
			height :: 5
			width * height
		}
		add :: fn(x: int, y: int,) int { x + y }
		add3 :: fn(a: int, b: int, c: int) int { add(add(a, b), c) }
		scale :: fn(x: f64) f64 { x * 2.0 }
		fact :: fn(n: int) int { if n <= 1 { 1 } else { n * fact(n - 1) } }
		double :: fn(x: int) int do x * 2
		print(a(), area(), add(40, 2,), add3(1, 2, 3), scale(2.5), fact(5), double(3))
	"};
	check(src, "42 60 42 6 5.0 120 6");
}

#[test]
fn deep_recursion() {
	check(
		oi! {
			f :: fn(n: int) int {
				if n == 0 do 0 else { 1 + f(n - 1) }
			}
			print(f(1000000))
		},
		"1000000",
	);
}

#[test]
fn fn_return() {
	let src = indoc! {"
		add :: fn(x: int, y: int) int {
			return x + y
		}
		five :: fn() int {
			return 5
			10
		}
		z :: fn() int { return }
		print(add(3, 4), five(), z())
	"};
	check(src, "7 5 0");
}

#[test]
fn fn_arg_wrong_type() {
	let src = indoc! {"
		i :: fn(x: int) int { x }
		i(2.4)
	"};
	fail(src, "truncated");
}

#[test]
fn fn_return_ends_the_line() {
	let src = indoc! {"
		go :: fn() {
			if true do return
			print(2)
		}
		go()
		print(9)
	"};
	check(src, "9");
}

#[test]
fn named_result() {
	let src = indoc! {r#"
		User :: struct { name: string = "" }
		rename :: fn(who: string) u: User {
			assert!(u.name == "")
			u.name = who
			return
		}
		first :: fn(xs: []int) n: int {
			loop x in xs {
				n = x
				return
			}
			return
		}
		three :: fn() r := 2 {
			r += 1
			return
		}
		divmod :: fn(a: int, b: int) out: (int, int) {
			out.0 = a / b
			out.1 = a % b
			return
		}
		split :: fn(a, b: int) (q, r: int; tag := "x") {
			q = a / b
			r = a % b
			return
		}
		one :: fn() (n: int) { n = 4; return }
		print(first([7, 8]))
		print(three())
		print(divmod(10, 3))
		print(split(7, 2))
		print(one() + 1)
		rename("me").name
	"#};
	check(src, ["7", "3", "(3, 1)", r#"(q = 3, r = 1, tag = "x")"#, "5", "me"]);
}

#[test]
fn named_result_payload() {
	let src = indoc! {r#"
		P :: struct { x: int }
		evens :: fn(n: int) out: string![]int {
			if n < 0 { return error("negative") }
			loop i in ..n { out << i * 2 }
			return
		}
		pick :: fn(xs: []int) out: ?P {
			loop x in xs { if x > 3 { out.x = x } }
			return
		}
		print(evens(3), evens(-1))
		print(pick([1, 5]), pick([1]))
	"#};
	check(src, [r#"ok.([0, 2, 4]) err.("negative")"#, "some.(P.{x = 5}) none"]);
}

#[test]
fn default_param() {
	let src = indoc! {"
		add :: fn(x: int, y: int = 10, z := 100, w := [-1]) int { x + y + z + w[0] }
		print(add(1))
		print(add(1, 2, 3))
	"};
	check(src, ["110", "5"]);
}

#[test]
fn immutable_default_param() {
	let src = indoc! {"
		add :: fn(x: int, y: int : 10, z :: 100) int { x + y + z }
		print(add(1))
	"};
	check(src, ["111"]);
	let src = indoc! {"
		f :: fn(a :: 2) { a = 3 }
		f()
	"};
	fail(src, "immutably bound");
}

#[test]
fn mutable_default_param() {
	let src = indoc! {"
		f :: fn(a := 2) int { a = a + 1; a }
		print(f())
	"};
	check(src, "3");
	let src = indoc! {"
		g :: fn(xs: []int = [0]) { xs[0] = 9 }
		a := [1]
		g(a)
		print(a)
	"};
	check(src, "[1]");
}

#[test]
fn default_param_refs_earlier_param() {
	let src = indoc! {r#"
		Wrapper :: struct { s: string }
		Wrapper :< {
			wrap :: fn(self; left: string, right: string = left) string { left + self.s + right }
		}
		Wrapper.{"hi"}.wrap("|")
	"#};
	check(src, "|hi|");
}

#[test]
fn default_param_names_do_not_shadow_the_caller() {
	let src = indoc! {r#"
		f :: fn(a: int, b: int, c: int = 3) int { a * 100 + b * 10 + c }
		a := 9
		print("{f(a, 1)} {f(1, a)}")
	"#};
	check(src, "913 193");
}

#[test]
fn grouped_params() {
	let src = indoc! {r#"
		area :: fn(w, h: int) int { w * h }
		pad :: fn(s: string, left, right := "-") string { left + s + right }
		Point :: struct { x: int, y: int }
		Point :< { scale :: fn(self; x, y: int) int { self.x * x + self.y * y } }
		Op :: fn(a, b: int) int
		print(area(6, 7), pad("x"), pad("x", "<"), Point.{ 1, 2 }.scale(3, 4), Op.(area)(1, 2))
	"#};
	check(src, "42 -x- <x- 11 2");
}

#[test]
fn default_param_not_trailing() {
	let src = indoc! {"
		add :: fn(x: int = 1, y: int) int { x + y }
		add(1)
	"};
	fail(src, "defaults must be trailing");
}

#[test]
fn named_args() {
	let src = indoc! {r#"
		win :: fn(title: string, x := 0, w := 854, h := 480) string { "{title} {x} {w}x{h}" }
		first[T] :: fn(a: T, b: T) T { a }
		Options :: struct { foo: int, bar: bool }
		opts :: fn(o: Options) { print(o) }
		print(win(w = 640, title = "a"))
		print(win("b", h = 360))
		print(first(b = 2, a = 9))
		opts(bar = true, foo = 4)
	"#};
	check(
		src,
		["a 0 640x480", "b 0 854x360", "9", "Options.{foo = 4, bar = true}"],
	);
}

#[test]
fn named_args_on_fn_value() {
	let src = indoc! {r#"
		win :: fn(title: string, x := 0, w := 854) string { "{title} {x} {w}" }
		apply :: fn(f: fn(n: int) int, x: int) int { f(n = x) }
		f := win
		print(f(w = 640, title = "a"))
		print(f("b"))
		print(apply(fn(n: int) int { n * 3 }, 4))
	"#};
	check(src, ["a 0 640", "b 0 854", "12"]);
}

#[test]
fn redefinition_shadows() {
	let src = indoc! {r#"
		call :: fn() { f() }
		f :: fn() { print("one") }
		f :: fn() { print("two") }
		call()
	"#};
	check(src, "two");
}

#[test]
fn duplicate_definition_reports() {
	let src = indoc! {r"
		def! :: fn() Ast { `t :: fn() int { 7 }` }
		def!()
		def!()
	"};
	fail(src, "duplicate fn `t`");
}

#[test]
fn unreached_fn_is_never_compiled() {
	let src = indoc! {r#"
		dead :: fn() { no_such_fn() }
		live :: fn() { print("alive") }
		live()
	"#};
	check(src, "alive");
}

#[test]
fn nozero_named_result() {
	let src = indoc! {r#"
		@nozero
		Handle :: struct { fd: int }
		open :: fn(ok: bool) h: Handle {
			if ok { h = Handle.{ fd = 1 } } else { h = Handle.{ fd = 2 } }
			return
		}
		print(open(false).fd)
	"#};
	check(src, "2");
	let partial = src.replace(" else { h = Handle.{ fd = 2 } }", "");
	fail(&partial, "`h` is not assigned on every path");
}

#[test]
fn named_result_cannot_shadow_a_param() {
	let src = indoc! {"
		f :: fn(n: int) n: int { return }
		f(1)
	"};
	fail(src, "duplicate argument `n`");
}

#[test]
fn user_fn_shadows_builtin() {
	let src = indoc! {"
		error :: fn(code: int) int { code + 1 }
		type[T] :: fn(x: T) T { x }
		(error(41), type(7))
	"};
	check(src, "(42, 7)");
}
