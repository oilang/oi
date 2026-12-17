use crate::helpers::*;

#[test]
fn int_ops() {
	check(
		oi! {
			print(2 + 3, 10 - 4, 3 * 4, 10 / 3, 10 % 7)
			print(-10 % 7, 10 % -7, 1 + 10 % 7)
			print(1.5 + 2.0, -5)
		},
		["5 6 12 3 3", "-3 3 4", "3.5 -5"],
	);
}

#[test]
fn floored_mod() {
	let src = oi! { x := -7; x %%= 3; print(x, 7 %% -3, -6 %% 3, u64.(7) %% 3) };
	check(src, "2 -2 0 1");
}

#[test]
fn mod_float_unsupported() {
	fail("10.0 % 3.0", "not yet supported on floats");
}

#[test]
fn div_by_zero() {
	fail_rt("a := 0; 1 / a", "division by zero");
	fail_rt("a: u8 = 0; 1 % a", "division by zero");
	fail_rt("use math.{BigInt}; BigInt.from(1) % BigInt.from(0)", "division by zero");
	fail_rt("a := int.min; b := -1; a / b", "division overflow");
}

#[test]
fn pow() {
	check("print(2 ** 10, 2 ** 3 ** 2, -2 ** 2, 2.0 ** -1.0)", "1024 512 -4 0.5");
	fail_rt("2 ** -1", "negative exponent");
}

#[test]
fn const_folding() {
	check(
		oi! {
			A :: int.min
			B :: u8.max
			C :: "a" + "b"
			D := 2 ** 62
			print(A, B, C, D)
		},
		"-9223372036854775808 255 ab 4611686018427387904",
	);
}

#[test]
fn overflow_traps() {
	for src in [
		"x : u8 = 255; x + 1",
		"x : u128 = 0; x - 1",
		"x : i32 = 65536; x * x",
		"x : i128 = 9223372036854775807; x * x * x",
		"x : i8 = 2; x ** 7",
		"x : u128 = 2; x ** 128",
		"x : i7 = -64; -x",
	] {
		fail_rt(src, "integer overflow");
	}
}

#[test]
fn wrapping() {
	let src = oi! {
		big := int.max
		big +%= 1
		print(u8.(255) +% 1, u8.(0) -% 1, i8.(64) *% 2, big)
	};
	check(src, "0 255 -128 -9223372036854775808");
}

#[test]
fn saturating() {
	let src = oi! {
		x, n := i8.(-1), 256
		x <<|= 8
		print(x, u8.(1) <<| n, u8.(3) -| 5, i7.(60) +| 10, 2 +| 3 *| 4, 0 -| int.min, u64.max *| u64.max, u8.(2) **| 9)
	};
	check(src, "-128 255 0 63 14 9223372036854775807 18446744073709551615 255");
	fail("1.5 +| 2.0", "only ints up to 64 bits");
	fail("1 <<| -1", "negative shift count");
	fail_rt("a := -1; 1 <<| a", "negative shift count");
}
