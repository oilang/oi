use std::borrow::Cow;
use std::collections::HashMap;

use cranelift::codegen::Context;
use cranelift::codegen::inline::{Inline, InlineCommand};
use cranelift::codegen::ir::{ExternalName, FuncRef, Function, Inst, Opcode, Value};
use cranelift::module::FuncId;

const MAX_INSTS: usize = 192;

struct Inliner<'a>(&'a HashMap<FuncId, Function>);

impl Inline for Inliner<'_> {
	fn inline(&mut self, caller: &Function, _: Inst, _: Opcode, callee: FuncRef, _: &[Value]) -> InlineCommand<'_> {
		match func_id(caller, callee).and_then(|id| self.0.get(&id)).map(Cow::Borrowed) {
			Some(callee) => InlineCommand::Inline { callee, visit_callee: false },
			None => InlineCommand::KeepCall,
		}
	}
}

// Inlines calls to `bodies`, then adds fn `id` itself when small.
pub fn inline(ctx: &mut Context, bodies: &mut HashMap<FuncId, Function>, id: FuncId) {
	ctx.inline(Inliner(bodies)).expect("inlining is infallible");

	// uncompiled, so a cache hit inlines the same body
	if ctx.func.dfg.num_insts() <= MAX_INSTS {
		bodies.insert(id, ctx.func.clone());
	}
}

pub fn callees(func: &Function) -> impl Iterator<Item = FuncId> {
	func.dfg.ext_funcs.keys().filter_map(|callee| func_id(func, callee))
}

fn func_id(func: &Function, callee: FuncRef) -> Option<FuncId> {
	let ExternalName::User(name) = func.dfg.ext_funcs[callee].name else {
		return None;
	};
	Some(FuncId::from_u32(func.params.user_named_funcs()[name].index))
}
