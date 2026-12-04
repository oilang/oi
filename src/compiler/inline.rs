use std::borrow::Cow;
use std::collections::HashMap;
use std::iter::repeat_n;

use cranelift::codegen::Context;
use cranelift::codegen::inline::{Inline, InlineCommand};
use cranelift::codegen::ir::{ExternalName, FuncRef, Function, GlobalValueData, Inst, Opcode, Value};
use cranelift_module::FuncId;

const MAX_INSTS: usize = 192;

struct Inliner<'a> {
	bodies: &'a HashMap<FuncId, Function>,
	owners: Vec<&'a Function>,
}

impl Inline for Inliner<'_> {
	fn inline(&mut self, caller: &Function, _: Inst, _: Opcode, callee: FuncRef, _: &[Value]) -> InlineCommand<'_> {
		let Some(body) = func_id(caller, callee).and_then(|id| self.bodies.get(&id)) else {
			return InlineCommand::KeepCall;
		};

		self.owners.extend(repeat_n(body, body.global_values.len()));
		let (callee, visit_callee) = (Cow::Borrowed(body), false);
		InlineCommand::Inline { callee, visit_callee }
	}
}

// Inlines calls to `bodies`, then adds fn `id` itself when small.
pub fn inline(ctx: &mut Context, bodies: &mut HashMap<FuncId, Function>, id: FuncId) {
	let at = ctx.func.global_values.len();
	let mut inliner = Inliner { bodies, owners: vec![] };
	ctx.inline(&mut inliner).expect("inlining is infallible");

	// NOTE: cranelift copies callee symbols without renaming them
	let Function { stencil, params, .. } = &mut ctx.func;
	for (gv, callee) in stencil.global_values.values_mut().skip(at).zip(inliner.owners) {
		if let GlobalValueData::Symbol { name: ExternalName::User(name), .. } = gv {
			*name = params.ensure_user_func_name(callee.params.user_named_funcs()[*name].clone());
		}
	}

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
