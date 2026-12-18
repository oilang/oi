use crate::helpers::*;

const FILE: &str = indoc! {r#"
	File :: struct { fd: int }
	File : Drop < { drop :: fn(mut self) { print("drop", self.fd) } }
"#};

#[test]
fn reverse_drop_order() {
	check(
		[FILE, "a :: File.{fd = 1}", "b :: File.{fd = 2}"],
		["File.{fd = 2}", "drop 2", "drop 1"],
	);
}

#[test]
fn bind_move_kills_source() {
	let out = fail([FILE, "f :: File.{fd = 1}", "g :: f", "print(f)"], "`f` was moved");
	assert!(out.contains("moved here"), "{out}");
	fail(
		[FILE, "f :: File.{fd = 1}", "if true { g :: f }", "print(f)"],
		"`f` was moved",
	);
}

#[test]
fn arg_borrows_and_drops_once() {
	check(
		[
			FILE,
			"look :: fn(f: File) {}",
			"f :: File.{fd = 1}",
			"look(f)",
			r#"print("marker")"#,
		],
		["marker", "drop 1"],
	);
}

#[test]
fn callee_cannot_steal_a_borrowed_arg() {
	fail(
		[
			FILE,
			"steal :: fn(f: File) { g :: f }",
			"f :: File.{fd = 1}",
			"steal(f)",
		],
		"it is borrowed here",
	);
}

#[test]
fn returned_tuple_and_unbound_resources_drop_once() {
	check(
		[
			FILE,
			"open :: fn(n: int) File { File.{fd = n} }",
			"f :: open(3)",
			"t :: (File.{fd = 1}, 2)",
			"File.{fd = 5}",
			"print(open(4).fd)",
			r#"print("end")"#,
		],
		["drop 5", "4", "drop 4", "end", "drop 1", "drop 3"],
	);
}

#[test]
fn fixed_array_passed_as_slice_moves_once() {
	let src = [
		FILE,
		"count :: fn(fs: []File) { print(fs.len()) }",
		"fs : [2]File : .[File.{fd = 1}, File.{fd = 2}]",
		"count(fs)",
	];
	check(src, ["2", "drop 1", "drop 2"]);
	assert_clean(src);

	let spread = [src[0], src[1], src[2], "xs := [..fs, File.{fd = 3}]", "count([..xs])"];
	check(spread, ["3", "drop 1", "drop 2", "drop 3"]);
	assert_clean(spread);

	let held = "S :: struct { arr: [2]File }; s := S.{arr = .[File.{fd = 1}, File.{fd = 2}]}";
	fail([FILE, src[1], held, "count(s.arr)"], "cannot move [2]File out");
	fail([FILE, held, "xs := [..s.arr]"], "cannot move [2]File out");
}

#[test]
fn returned_fixed_array_literal_moves_out() {
	let src = [
		FILE,
		"mk :: fn() [2]File { .[File.{fd = 1}, File.{fd = 2}] }",
		"fs :: mk()",
		r#"print("end")"#,
	];
	check(src, ["end", "drop 1", "drop 2"]);
	assert_clean(src);
}

#[test]
fn block_tail_moves_its_local_out() {
	check(
		[
			FILE,
			"g :: fn() File { f := File.{fd = 1}; { f } }",
			"x :: g()",
			"y :: { f := File.{fd = 2}; f }",
			"print(x.fd, y.fd)",
		],
		["1 2", "drop 2", "drop 1"],
	);
}

#[test]
fn resource_field_makes_its_owner_one() {
	let owner = "Handle :: struct { file: File }";
	check(
		[FILE, owner, "h :: Handle.{file = File.{fd = 1}}", r#"print("built")"#],
		["built", "drop 1"],
	);
	fail(
		[FILE, owner, "h :: Handle.{file = File.{fd = 1}}", "g :: h", "print(h)"],
		"was moved",
	);
	fail(
		[FILE, owner, "f :: File.{fd = 1}", "h :: Handle.{file = f}", "print(f)"],
		"was moved",
	);
}

#[test]
fn array_elements_drop_with_their_last_owner() {
	check(
		[
			FILE,
			"a :: [File.{fd = 1}, File.{fd = 2}]",
			"b :: a",
			r#"print("built")"#,
		],
		["built", "drop 1", "drop 2"],
	);
	fail([FILE, "f :: File.{fd = 1}", "a :: [f]", "print(f)"], "was moved");
}

#[test]
fn a_projected_resource_is_a_borrow() {
	let a = "a :: [File.{fd = 1}]";
	check(
		[FILE, a, "look :: fn(f: File) {}", "look(a[0])", "print(a[0].fd)"],
		["1", "drop 1"],
	);
	fail([FILE, a, "g :: a[0]"], "cannot move File out of its container");
}

#[test]
fn a_variant_path_is_a_fresh_value() {
	check(
		[FILE, "E :: enum { A(File), B }", "e := E.B", "f := e", r#"print("ok")"#],
		"ok",
	);
}

#[test]
fn map_values_drop_with_their_last_owner() {
	let f = "f :: File.{fd = 1}";
	check([FILE, f, r#"m :: ["a" = f]"#, r#"print("built")"#], ["built", "drop 1"]);
	check(
		[FILE, "m: [string]File", f, r#"m["a"] = f"#, r#"print("set")"#],
		["set", "drop 1"],
	);
}

#[test]
fn map_miss_and_count_drop_once() {
	let src = [
		FILE,
		"m: [int]File = .[1 = File.{fd = 5}]",
		"print(m[1].fd, m[2].fd, [File.{fd = 1}].count())",
		"if r := m[1] do print(r.fd)",
	];
	check(src, ["5 0 1", "drop 1", "5", "drop 0", "drop 5"]);
}

#[test]
fn index_and_field_stores_move_and_drop_the_old_value() {
	check(
		[
			FILE,
			"Box :: struct { f: File }",
			"a := [File.{fd = 1}]",
			"b := Box.{f = File.{fd = 2}}",
			"f :: File.{fd = 3}",
			"g :: File.{fd = 4}",
			"a[0] = f",
			"b.f = g",
			r#"print("set")"#,
		],
		["drop 1", "drop 2", "set", "drop 4", "drop 3"],
	);
}

#[test]
fn overwrite_drops_the_old_value_and_moves_the_new() {
	check(
		[
			FILE,
			"f := File.{fd = 1}",
			"g :: File.{fd = 2}",
			"f = g",
			r#"print("set")"#,
		],
		["drop 1", "set", "drop 2"],
	);
	fail(
		[FILE, "f := File.{fd = 1}", "g :: File.{fd = 2}", "f = g", "print(g)"],
		"was moved",
	);
}

#[test]
fn a_move_arg_transfers_ownership() {
	let eat = r#"eat :: fn(move f: File) { print("ate", f.fd) }"#;
	let f = "f :: File.{fd = 1}";
	check(
		[FILE, eat, f, "eat(move f)", r#"print("after")"#],
		["ate 1", "drop 1", "after"],
	);
	fail([FILE, eat, f, "eat(move f)", "print(f.fd)"], "was moved");
	fail([FILE, eat, f, "eat(f)"], "missing `move` at the callsite");
	check([FILE, eat, "eat(File.{fd = 2})"], ["ate 2", "drop 2"]);
	let close = r#"File :< { close :: fn(move self) { print("closed", self.fd) } }"#;
	check([FILE, close, "File.{fd = 3}.close()"], ["closed 3", "drop 3"]);
	fail(["look :: fn(n: int) {}", "look(move 1)"], "not `move`");
}

#[test]
fn a_plain_value_copies_into_a_move_param() {
	check(
		oi! {
			eat :: fn(move n: int) do print(n)
			n := 1
			eat(n)
			print(n)
		},
		["1", "1"],
	);
}

#[test]
fn a_mutable_copy_of_a_resource_is_owned() {
	let f = "f :: fn(x: ?File = none) int { x = File.{fd = 9}; 1 }";
	let g = "g :: File.{fd = 1}";
	check(
		[FILE, f, g, "print(f())", "print(f(move g))"],
		["drop 9", "1", "drop 1", "drop 9", "1"],
	);
	fail([FILE, f, g, "f(g)"], "missing `move` at the callsite");
	let t = "t[T] :: fn(x: ?T = none) int { 1 }";
	check(
		[FILE, t, g, "print(t[File]())", "print(t(move g))", "print(t(3))"],
		["1", "drop 1", "1", "1"],
	);
}

#[test]
fn a_branch_move_drops_at_scope_exit() {
	let go = indoc! {r#"
		eat :: fn(move f: File) { print("ate", f.fd) }
		go :: fn(n: int) {
			f :: File.{fd = n}
			if n == 1 { eat(move f) }
			print("end", n)
		}
	"#};
	check(
		[FILE, go, "go(1)", "go(3)"],
		["ate 1", "drop 1", "end 1", "end 3", "drop 3"],
	);
	fail(
		[FILE, go, "f :: File.{fd = 1}", "if true { eat(move f) }", "print(f.fd)"],
		"was moved",
	);
}

#[test]
fn move_self_consumes_the_receiver() {
	let close = r#"File :< { close :: fn(move self) { print("closing", self.fd) } }"#;
	check(
		[FILE, close, "f :: File.{fd = 1}", "f.close()", r#"print("after")"#],
		["closing 1", "drop 1", "after"],
	);
	fail(
		[FILE, close, "f :: File.{fd = 1}", "f.close()", "print(f)"],
		"was moved",
	);
}

#[test]
fn an_object_cannot_hand_over_what_it_borrows() {
	let sink = "Sink :: trait { swallow : fn(move self) }";
	let claim = "File : Sink < { swallow :: fn(move self) {} }";
	let d = "d : Sink : File.{fd = 1}";
	fail([FILE, sink, claim, d, "d.swallow()"], "only borrows its data");
	fail([FILE, "Sink :: trait { swallow : fn(self) }", claim], "wrong signature");
}

#[test]
fn fixed_array_elements_drop_with_their_last_owner() {
	let a = "a : [2]File : .[File.{fd = 1}, File.{fd = 2}]";
	check([FILE, a, "b :: a", r#"print("built")"#], ["built", "drop 1", "drop 2"]);
	fail([FILE, a, "b :: a", "print(a[0].fd)"], "was moved");
}

#[test]
fn boxed_payloads_drop_with_their_box() {
	let v = "V :: enum { Empty, Held(File) }";
	check(
		[
			FILE,
			v,
			"o: ?File = File.{fd = 1}",
			"h :: V.Held.(File.{fd = 2})",
			r#"print("built")"#,
		],
		["built", "drop 2", "drop 1"],
	);
	assert_clean([FILE, v, "o: ?File = File.{fd = 1}", "h :: V.Held.(File.{fd = 2})"]);
	fail(
		[FILE, v, "f :: File.{fd = 1}", "h :: V.Held.(f)", "print(f)"],
		"was moved",
	);
}

#[test]
fn a_generic_claim_drops_each_instance() {
	check(
		[
			"Box[T] :: struct { val: T }",
			r#"Box[T] : Drop < { drop :: fn(mut self) { print("drop", self.val) } }"#,
			"a :: Box[int].{val = 1}",
			r#"b :: Box[string].{val = "two"}"#,
			r#"print("built")"#,
		],
		["built", "drop two", "drop 1"],
	);
}

const REF: &str = indoc! {r#"
	Ref :: struct { id: int }
	Ref : Drop, Copy < {
		drop :: fn(mut self) { print("drop", self.id) }
		copy :: fn(mut self) { print("copy", self.id) }
	}
"#};

#[test]
fn a_copy_claim_binds_a_duplicate() {
	check(
		[REF, "a :: Ref.{id = 1}", "b :: a", r#"print("bound", a.id, b.id)"#],
		["copy 1", "bound 1 1", "drop 1", "drop 1"],
	);
}

#[test]
fn a_move_skips_the_copy_hook() {
	check(
		[
			REF,
			"eat :: fn(move r: Ref) {}",
			"r :: Ref.{id = 1}",
			"eat(move r)",
			r#"print("after")"#,
		],
		["drop 1", "after"],
	);
}

#[test]
fn a_container_copies_what_it_owns() {
	let owner = ["Box :: struct { r: Ref }", "b :: Box.{r = Ref.{id = 1}}", "c :: b"].join("\n");
	check(
		[REF, &owner, r#"print("held", c.r.id)"#],
		["copy 1", "held 1", "drop 1", "drop 1"],
	);
	check(
		[REF, "a :: [Ref.{id = 2}]", "g :: a[0]", r#"print("held", g.id)"#],
		["copy 2", "held 2", "drop 2", "drop 2"],
	);
}

#[test]
fn a_generic_claim_copies_each_instance() {
	check(
		[
			"Box[T] :: struct { val: T }",
			indoc! {r#"
				Box[T] : Drop, Copy < {
					drop :: fn(mut self) { print("drop", self.val) }
					copy :: fn(mut self) { print("copy", self.val) }
				}
			"#},
			"a :: Box[int].{val = 1}",
			"b :: a",
			r#"print("built", b.val)"#,
		],
		["copy 1", "built 1", "drop 1", "drop 1"],
	);
}

#[test]
fn copy_without_drop_is_rejected() {
	fail(
		[
			"Plain :: struct { n: int }",
			"Plain : Copy < { copy :: fn(mut self) {} }",
		],
		"claims `Copy` without `Drop`",
	);
}

#[test]
fn moved_capture_drops_with_the_last_closure_copy() {
	check(
		[
			FILE,
			"mk :: fn(n: int) fn() int {",
			"	f :: File.{fd = n}",
			"	return fn [move f] () int { f.fd }",
			"}",
			"g :: mk(4)",
			"h :: g",
			"print(g(), h())",
		],
		["4 4", "drop 4"],
	);
}

#[test]
fn refs_and_envs_cant_cross_threads() {
	fail(
		indoc! {"
			use sync
			ch := sync.Chan[^int].{}
		"},
		"`^int` does not claim `Isolated`",
	);
	fail(
		indoc! {"
			use sync
			n := 1
			add := fn (x: int) int { x + n }
			t := sync.spawn! add(1)
		"},
		"`fn(int) int` can't cross threads",
	);
	fail(
		indoc! {"
			use sync
			n := 1
			f := fn () int { n }
			t := sync.start[int](move f)
		"},
		"`fn() int` can't cross threads",
	);
	fail(
		["r := &1", "f := @isolated fn () int { r^ }"],
		"`^int` can't cross threads",
	);
}

#[test]
fn a_move_loop_owns_each_element() {
	let close = "File :< { close :: fn(move self) int { self.fd } }";
	let mk = "fs := loop i in 0..3 do File.{fd = i}";
	check(
		[FILE, close, mk, "print(loop move f in fs do f.close())"],
		["drop 0", "drop 1", "drop 2", "[0, 1, 2]"],
	);
	check(
		[FILE, mk, "loop move f in fs { if f.fd == 0 do break }"],
		["drop 0", "drop 1", "drop 2"],
	);
	check([FILE, mk, "loop move _ in fs {}"], ["drop 0", "drop 1", "drop 2"]);
	fail(
		[FILE, close, mk, "loop f in move fs { f.close() }"],
		"`loop move x` bind owns",
	);
	let map = [
		FILE,
		close,
		"m := [1 = File.{fd = 1}, 2 = File.{fd = 2}]",
		"loop f, k in m do print(f.fd + k)",
		"print(loop move f, k in m do f.close() + k)",
	];
	check(map, ["2", "4", "drop 1", "drop 2", "[2, 4]"]);
	assert_clean(map);
	let fixed = "fs: [3]File = .[File.{fd = 0}, File.{fd = 1}, File.{fd = 2}]";
	check(
		[FILE, fixed, "loop move f in fs { if f.fd == 0 do break }"],
		["drop 0", "drop 1", "drop 2"],
	);
	let wide = "Pair :: struct { fd: int, tag: int }; Pair : Drop < { drop :: fn(mut self) {} }";
	assert_clean([wide, "ps := loop i in 0..3 do Pair.{i, i}", "loop move p in ps do p.fd"]);
}

#[test]
fn send_takes_ownership_with_move() {
	let send = |arg: &str| {
		indoc::formatdoc! {r#"
			use sync
			ch := sync.Chan[File].{{}}
			f := File.{{fd = 3}}
			ch <- {arg}f or panic!("closed")
			print("sent")
		"#}
	};
	check([FILE, &send("move ")], ["sent", "drop 3"]);
	fail([FILE, &send("")], "missing `move` at the callsite");
}

#[test]
fn a_cast_out_of_any_moves_the_payload() {
	let src = indoc! {"
		use sync
		t := sync.spawn! File.{fd = 1}
		f := t.wait()
		print(f.fd)
	"};
	check([FILE, src], ["1", "drop 1"]);
	assert_clean([FILE, src]);
}

#[test]
fn a_thread_collects_its_cycles_as_it_exits() {
	assert_clean(oi! {
		use sync
		Node :: struct { next: ?^Node }
		t := sync.spawn! {
			n := &Node.{}
			n.next = ?^Node.(n)
			1
		}
		t.wait()
	});
}

#[test]
fn or_moves_the_payload_out_of_a_named_option() {
	check(
		[FILE, "o: ?File = File.{fd = 1}", "x := o or panic!()", "print(x.fd)"],
		["1", "drop 1"],
	);
}

#[test]
fn unwrapping_a_drop_payload_drops_it_once() {
	let src = indoc! {r#"
		open :: fn(fd: int) ?File {
			if fd > 0 do File.{ fd } else do none
		}
		if f := open(1) { print(f.fd) }
		match open(2) {
			.some.(f) => print(f.fd),
			.none => print(0)
		}
		match o := open(3) {
			.some.(f) => print(f.fd),
			.none => print(0)
		}
	"#};
	check([FILE, src], ["1", "drop 1", "2", "drop 2", "3", "drop 3"]);
	assert_clean([FILE, src]);
}

#[test]
fn a_guarded_or_borrowed_payload_drops_once() {
	let src = indoc! {r#"
		open :: fn(fd: int) ?File { if fd > 0 do File.{ fd } else do none }
		Box :: struct { o: ?File }
		match open(1) { .some.(f) if f.fd > 5 => print("big"), .some.(f) => print(f.fd), .none => {} }
		b := Box.{ o = open(2) }
		match b.o { .some.(f) => print(f.fd), .none => {} }
		if f := b.o { print(f.fd) }
		print("end")
	"#};
	check([FILE, src], ["1", "drop 1", "2", "2", "end", "drop 2"]);
}

#[test]
fn a_drop_claim_overrides_inferred_copy() {
	let handle = indoc! {"
		Handle :: struct { r: Ref }
		Handle : Drop < { drop :: fn(mut self) {} }
		h := Handle.{ r = Ref.{id = 1} }
		g := h
		print(h)
	"};
	fail([REF, handle], "was moved");
}

#[test]
fn a_thread_cant_be_copied_out_of_its_array() {
	let src = indoc! {"
		use sync
		ts := [sync.spawn! 1]
		t := ts[0]
		t.wait()
		ts.wait()
	"};
	fail(src, "cannot move sync::Thread[int] out of its container");
}

#[test]
fn destructuring_a_drop_field_consumes_its_owner() {
	let take = indoc! {"
		Pair :: struct { f: File, n: int }
		Pair.{ f } := Pair.{ f = File.{fd = 1}, n = 2 }
		print(f.fd)
	"};
	check([FILE, take], ["1", "drop 1"]);
	fail(
		[FILE, "Pair : Drop < { drop :: fn(mut self) {} }", take],
		"which claims Drop",
	);
}

const TX: &str = indoc! {r#"
	Tx :: struct { id: int }
	Tx : Linear < {}
	Tx :< {
		commit :: fn(move self) {
			print("commit", self.id)
			discard self
		}
	}
"#};

#[test]
fn linear_values_end_only_through_a_consumer() {
	check([TX, "main :: fn() { t := Tx.{id = 1}; t.commit() }"], "commit 1");
	let early = "f :: fn(b: bool) { t := Tx.{id = 1}; if b { return }; t.commit() }";
	fail([TX, early, "f(false)"], "`t` is linear and must be consumed");
	let guard = "f :: fn(b: bool) { t := Tx.{id = 1}; defer t.commit(); if b { return }; print(\"tail\") }";
	check(
		[TX, guard, "main :: fn() { f(true); f(false) }"],
		["commit 1", "tail", "commit 1"],
	);
	fail(
		[TX, "main :: fn() { discard Tx.{id = 1} }"],
		"only `Tx`'s own methods can discard it",
	);
}

#[test]
fn block_bind_of_a_drop_value_fails() {
	fail(
		[FILE, "a := b := File.{fd = 1}"],
		"`File` is move-only, so `a` can't copy it",
	);
}

#[test]
fn tuple_destructure_of_a_resource_as_last_statement() {
	check(
		[FILE, "two :: fn() (File, int) { (File.{fd = 1}, 2) }", "p, n := two()"],
		["drop 1"],
	);
}

#[test]
fn name_list_of_resources_drops_each_once() {
	check(
		[FILE, "a, b: File = File.{fd = 1}, File.{fd = 2}"],
		["drop 2", "drop 1"],
	);
}

#[test]
fn a_pattern_taking_a_resource_drops_the_rest_after_binding() {
	let two = r#"two :: fn(n: int) (File, string) { (File.{fd = n}, "s{n}") }"#;
	let bind = "f, s := two(1)\nprint(s, f.fd)";
	let src = [FILE, two, bind, "loop (_, s) in (0..1).map(two) do print(s)"];
	check(src, ["s1 1", "s0", "drop 0", "drop 1"]);
	assert_clean(src);
}

#[test]
fn ptr_write_and_read_move_a_resource() {
	let src = indoc! {r#"
		calloc : fn(n: usize, size: usize) ptr : foreign
		free : fn(p: ptr) : foreign
		p := unsafe calloc(1, 8)
		f := File.{fd = 1}
		unsafe p.write(move f)
		print("written")
		g := unsafe p.read[File]()
		unsafe free(p)
	"#};
	let src = [FILE, src].concat();
	let src = src.as_str();
	check(src, ["written", "drop 1"]);
	assert_clean(src);
	fail(src.replace("move f", "f").as_str(), "missing `move` at the callsite");
}

#[test]
fn assigning_a_moved_binding_reinits_it() {
	let src = indoc! {r#"
		step :: fn(move f: File) File { File.{fd = f.fd + 1} }
		eat :: fn(move f: File) {}
		main :: fn() {
			buf := File.{fd = 1}
			loop i in 0..2 do buf = step(move buf)
			maybe := File.{fd = 10}
			if buf.fd > 1 do eat(move maybe)
			maybe = File.{fd = 11}
			print("end", buf.fd)
		}
	"#};
	check(
		[FILE, src],
		["drop 1", "drop 2", "drop 10", "end 3", "drop 11", "drop 3"],
	);
}

#[test]
fn anon_struct_literal_is_owned() {
	assert_clean([
		r#"p := .{s = "a" + "b", xs = [1 2]}"#,
		r#"print(p.s, .{s = "c" + "d"}.s)"#,
	]);
}

#[test]
fn append_moves_resources_in() {
	let src = [
		FILE,
		"xs := [File.{fd = 1}]",
		"ys := [File.{fd = 2}]",
		"f := File.{fd = 3}",
		"xs << ys << f",
		"print(xs.len())",
	];
	check(src, ["3", "drop 1", "drop 2", "drop 3"]);
	assert_clean(src);
	fail(
		[src[0], src[1], src[2], "xs << ys", "print(ys.len())"],
		"`ys` was moved",
	);
}
