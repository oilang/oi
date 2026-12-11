use crate::helpers::*;

#[test]
fn members() {
	let src = indoc! {"
		P :: struct { x: int, y: int }
		P :< {
			sum :: fn(self) int { self.x + self.y }
			bump :: fn(with mut self) { x += y }
		}
		print(with P.{ 3, 4 } { x * y })
		print(with P.{ 5, 6 } do sum())
		with p := P.{ 1, 2 }
		x = 10
		p.bump()
		y := 7
		print(p.x)
		print(y)
	"};
	check(src, ["12", "11", "12", "7"]);
}

#[test]
fn ambiguous() {
	let src = indoc! {"
		A :: struct { x: int }
		B :: struct { x: int }
		a := A.{ 1 }
		b := B.{ 2 }
		with a, b { print(x) }
	"};
	fail(src, "`x` is ambiguous");
}

#[test]
fn control_binds() {
	let src = indoc! {"
		P :: struct { x: int, y: int }
		loop with p in .[P.{ 1, 2 }, P.{ 3, 4 }] { print(x + y) }
		o: ?P = P.{ 5, 6 }
		if with p := o do print(x * y)
		f :: fn(v: P | int) int { match v { with is P => x - y, is int => 0 } }
		print(f(P.{ 9, 1 }))
	"};
	check(src, ["3", "7", "30", "8"]);
}

#[test]
fn pattern_binds() {
	let src = oi! {
		P :: struct { x, y: int }
		o: ?P = P.{ 5, 6 }
		with .some.(q) := o or return
		print(x * y)
	};
	check(src, ["30"]);
}

#[test]
fn multi_generator_headers() {
	let src = indoc! {"
		P :: struct { x: int }
		Q :: struct { y: int }
		loop with p in [P.{ 1 }], q in [Q.{ 2 }] do print(x + y)
		loop with p in [P.{ 3 }]; q in [Q.{ 4 }] do print(x * y)
	"};
	check(src, ["3", "12"]);
}

#[test]
fn item_subjects() {
	let src = indoc! {"
		use math
		P :: struct { x: int }
		P :< { origin :: fn() P { P.{ 4 } } of[T] :: fn(v: T) P { P.{ 5 } } }
		with math { print(max(2, 7)) }
		with P { print(origin().x + of(true).x) }
	"};
	check(src, ["7", "9"]);
}

#[test]
fn enum_variants() {
	let src = indoc! {"
		Color :: enum { red, green }
		with Color {
			c := green
			print(match c { red => 1, green => 2 })
		}
	"};
	check(src, "2");
}

#[test]
fn glob_import() {
	let src = oi! {
		with use math
		f :: fn() int { max(1, 9) }
		print(max(2, 7))
		print(f())
	};
	check(src, ["7", "9"]);

	let src = oi! {
		with t :: use time.{ Time }
		with use sync
		with use json
		@Time.{ 1 } P :: struct { Time, at: Time }
		p := P.{ Time.{ 2 }, Time.{ 3 } }
		print(p.ns + p.at.ns + spawn!(4).wait())
		print(parse("[1, 2]") or panic!())
	};
	check(src, ["9", "[1,2]"]);
	check(["with s :: use sync.{ spawn }", "print(spawn!(4).wait())"], "4");
	check("main :: fn() { with use math; print(max(1, 9)) }", "9");

	fail("with use math.{ max }", "`with` needs a module import");
	fail(
		["with use json", "with use encoding.base64", "f :: fn(d: decode) {}"],
		"both `json` and `base64` supply it",
	);
}

#[test]
fn scoped_override() {
	let src = indoc! {"
		Cfg :: struct { depth: int }
		cfg := Cfg.{ 1 }
		print(with cfg.depth = 2 { cfg.depth * 10 })
		print(cfg.depth)
		with cfg = Cfg.{ 7 } do print(depth)
		with cfg.depth = 3
		print(cfg.depth)
		Outer :: struct { cfg: Cfg }
		outer := Outer.{ Cfg.{ 4 } }
		with outer.cfg = Cfg.{ 5 } do print(depth)
		print(outer.cfg.depth)
	"};
	check(src, ["20", "1", "7", "3", "5", "4"]);
}

#[test]
fn place_subject() {
	let src = indoc! {"
		Sub :: struct { d: int }
		Cfg :: struct { sub: Sub }
		cfg := Cfg.{ sub = Sub.{ d = 1 } }
		with cfg.sub { d = 7 }
		print(cfg.sub.d)
	"};
	check(src, "7");
	fail(
		["S :: struct { d: int }", "with S.{ 1 } { d = 7 }"],
		"temporary `with` subject",
	);
}
