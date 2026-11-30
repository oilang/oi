use crate::helpers::*;

#[test]
fn unit_literal() {
	check(
		["print(() == (), () != (), ((), ()))", "x :: ()", "x"],
		"true false ((), ())",
	);
}

#[test]
fn unit_fns() {
	let src = indoc! {"
		nada :: fn() {}
		nope :: fn() { () }
		no_way :: fn() { return () }
		nuh_uh :: fn() { return }
		zilch :: fn() () {}
		print(nada(), nope(), no_way(), nuh_uh(), zilch())
		print(nada() == zilch())
		nada()
	"};
	check(src, ["() () () () ()", "true"]);
}

#[test]
fn unit_fn_tail_assigns_through_view() {
	let src = oi! {
		S :: struct { a: int }
		set :: fn(p: ptr) { unsafe { S.(p).a = 7 } }
		buf: []int = .[0]
		set(buf.ptr)
		print(unsafe S.(buf.ptr).a)
	};
	check(src, "7");
}

#[test]
fn main_discards_its_tail_value() {
	let src = indoc! {"
		main :: fn() {
			print(1)
			2 + 3
		}
	"};
	check(src, "1");
}
