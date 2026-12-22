use crate::common::{Run, oi, stderr, trim};

/// Runs the `@test` fns in `tests/core/`.
#[test]
fn run_core_tests() {
	let out = oi(&["test", "tests/core"]).run(None);
	assert!(out.status.success(), "{}\n{}", trim(&out.stdout), stderr(&out));
}
