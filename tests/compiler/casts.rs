use crate::helpers::*;

#[test]
fn to_int() {
	// float -> int truncates toward zero
	check("print(int.(2.9), int.(-2.9), u8.(f32.(3.7)))", "2 -2 3");

	// bool -> int is one or zero
	check("yes := 1 > 0; print(int.(yes), u8.(!yes))", "1 0");
}

#[test]
fn struct_casts() {
	check(
		indoc! {"
			Point :: struct { x: int, y: int }
			p :: Point.{x = 1, y = 2}
			print(Point.(p).y)
		"},
		"2",
	);
	check(
		indoc! {"
			Money :: struct (int)
			m :: Money.(5)
			print(Money.(500).0, Money.(m).0)
		"},
		"500 5",
	);
	check(
		indoc! {"
			Pair :: struct (x: float, y: float)
			print(Pair.(1.0, 2.0).y)
		"},
		"2.0",
	);
	check(
		indoc! {"
			P :: struct { x: int, y: float }
			t := (3, 4.5)
			print(P.(1, 2), P.((1, 2.5)), P.(t), P.((y = 2.5, x = 1)).x)
		"},
		"P.{x = 1, y = 2.0} P.{x = 1, y = 2.5} P.{x = 3, y = 4.5} 1",
	);
}

#[test]
fn widening_casts() {
	check("?int.(42)", "some.(42)");
	check(["Handle :: int | string", "print(Handle.(5))"], "5");
	check(
		indoc! {"
			Shape :: trait { area : fn(self) int }
			Sq :: struct { s: int }
			Sq : Shape < { area :: fn(self) int { self.s * self.s } }
			d :: Shape.(Sq.{s = 3})
			print(d.area())
		"},
		"9",
	);
}

#[test]
fn assertion_casts() {
	let src = indoc! {r#"
		Animal :: trait {}
		Dog :: struct {}
		Dog :< Animal
		Cat :: struct {}
		Cat :< Animal
		a := Animal.(Dog.{})
		print(match Dog.(a) { d => "dog", _ => "?" })
		print(match Cat.(a) { c => "cat", _ => "?" })
	"#};
	check(src, ["dog", "?"]);
}

#[test]
fn result_casts() {
	check(
		r#"print(!int.(7), !int.(error("oops")), string!int.("oops"))"#,
		r#"ok.(7) err.("oops") err.("oops")"#,
	);
	fail("?int(42)", "");
}

#[test]
fn alias_cast() {
	check(
		indoc! {"
			Operation :: fn(int) int
			double :: fn(n: int) int { n * 2 }
			f :: Operation.(double)
			print(f(21))
		"},
		"42",
	);
}

#[test]
fn from_claim_converts() {
	check(
		indoc! {"
			Celsius :: struct (float)
			Fahrenheit :: struct (float)
			Celsius : From[Fahrenheit] < { from :: fn(f: Fahrenheit) Self { Celsius.((f.0 - 32.0) / 1.8) } }
			c := Celsius.(Fahrenheit.(212.0))
			print(c.0)
		"},
		"100.0",
	);
}

#[test]
fn string_to_bytes_copies() {
	check(
		indoc! {r#"
			s :: "hi"
			b := []u8.(s)
			b << 33
			print(s, b)
		"#},
		"hi [104, 105, 33]",
	);
}

#[test]
fn strings_do_not_parse() {
	fail("string.(42)", "`.str()` formats a value");
	fail(r#"int.("42")"#, "cannot cast string to int");
	fail(r#"float.("2.5")"#, "`float.try_from(...)` parses strings");
}

#[test]
fn string_literal_drops_cast_parens() {
	check(r#"print([]u8."ab".len(), []u8.r"ab\".len())"#, r"2 3");
}

#[test]
fn rune_to_string() {
	check(oi! { print(string.('é'), string.(['a', '\u{2603}'])) }, ["é a\u{2603}"]);
	fail("string.(65)", "cannot cast int to string");
}
