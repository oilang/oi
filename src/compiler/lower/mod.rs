use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use cranelift::codegen;
use cranelift::codegen::ir::immediates::{Ieee16, Ieee128};
use cranelift::codegen::ir::{StackSlotData, StackSlotKind};
use cranelift::module::{DataDescription, DataId, FuncId, Linkage, Module, ModuleError};
use cranelift::prelude::*;

use super::{
	Artifacts, CTX, Field, FieldDef, FnParam, FnSig, GenericEnumDef, GenericFnDef, GenericStructDef, Generics, Layout,
	Local, LoopFrame, Typ, TypeCtx, VariantInfo, World, abi_returns, access_of, access_peel, access_wrap, ann_names,
	builtin_claim, c_layout, check_ann_typ, check_c_sig, check_reserved, cl_type, display_name, elem_size, embeds,
	enum_boxed, enum_slots, escapes, has_ann, has_slot, is_c_struct, is_range, lead_typ, mentions, object_safe,
	oi_symbol, role, scatter_read, self_option, sugar, sum_remap, trait_fns, type_expr, typeid, word_slot,
};
use crate::ast::{
	Access, BinOp, Bounds, Claim, Expr, Func, MatchArm, Span, Spanned, TypeExpr, When, dot_fn, int_word, op_fn, place,
	rebind_dollar,
};
use crate::diagnostics::{Diagnostic, arity_err, fail, unknown_member};
use crate::loader::{Scope, module_of};
use crate::runtime;

mod anon;
mod array;
mod builtin;
mod call;
mod control;
mod core;
mod expr;
mod ffi;
pub(crate) mod generic;
mod helpers;
mod macros;
mod op;
mod pipe;
mod print;
mod rc;
pub(crate) use control::place_key;
pub(crate) use rc::base_name;
mod stmt;
pub(crate) mod value;

use self::anon::AnonSig;
use self::call::Callee;
use self::helpers::*;

pub(super) struct Translator<'a, M: Module> {
	pub int: types::Type,
	pub b: FunctionBuilder<'a>,
	pub vars: Vars,
	pub params: Vec<Local>,
	pub dollar: Option<TypedVal>,
	pub tapped: Option<(Span, Spanned<Expr>)>,
	pub place: Option<Spanned<Expr>>,
	pub catch: Option<control::Catch>,
	pub module: &'a mut M,
	pub funcs: &'a HashMap<String, FnSig>,
	pub types: TypeCtx<'a>,
	pub world: &'a World,
	pub out: &'a mut Artifacts,
	pub c_callback: bool,
	pub c_abi: bool,
	pub comptime: bool,
	pub ret: Option<(Typ, Span)>,
	pub loops: Vec<LoopFrame>,
	pub collect: Option<Value>,
	pub discard: bool,
	pub unsafely: usize,
	pub scopes: Vec<Vec<(Variable, Rc<Typ>)>>,
	pub defers: Vec<Vec<rc::Defer>>,
	pub deferring: Option<usize>,
	pub temps: HashMap<Value, Variable>,
	pub self_type: Option<String>,
	pub default: bool,
	pub is_main: bool,
	pub script: bool,
	pub self_name: Option<String>,
	pub pure: bool,
	pub isolated: bool,
	pub ctx_used: bool,
	pub anon_ctx: Option<String>,
	pub slots: Vec<String>,
	pub addressed: HashSet<String>,
	pub kept: HashSet<String>,
	pub keeping: Option<Typ>,
	pub tested: HashSet<String>,
	pub aliases: Vec<Variable>,
	pub flagged: Vec<Variable>,
	pub linear: Vec<(Variable, Spanned<String>)>,
	pub withs: Vec<(String, Option<(Expr, Typ)>)>,
	pub pack_call: Option<Span>,
	pub appending: Option<Span>,
	pub reinit: Option<Variable>,
	pub eq_path: Vec<Typ>,
	pub statics: Vec<Local>,
	pub probes: HashMap<Span, Option<Typ>>,
}

// Bindings in scope, with an undo log so `scoped` restores what a child scope changed.
#[derive(Default)]
pub(super) struct Vars {
	map: HashMap<String, Local>,
	log: Vec<(String, Option<Local>)>,
	marks: Vec<usize>,
	moved: HashMap<String, (Range<usize>, Local, Option<usize>)>,
}

impl std::ops::Deref for Vars {
	type Target = HashMap<String, Local>;
	fn deref(&self) -> &Self::Target {
		&self.map
	}
}

impl From<HashMap<String, Local>> for Vars {
	fn from(map: HashMap<String, Local>) -> Self {
		Vars { map, ..Default::default() }
	}
}

impl Vars {
	fn mark(&mut self) {
		self.marks.push(self.log.len());
	}

	fn undo(&mut self) {
		let mark = self.marks.pop().expect("an open mark");
		for (name, old) in self.log.drain(mark..).rev() {
			match old {
				Some(local) => self.map.insert(name, local),
				None => {
					self.moved.remove(&name);
					self.map.remove(&name)
				}
			};
		}
	}

	// Counts the scopes open where `name` was last bound.
	pub(super) fn depth(&self, name: &str) -> usize {
		let at = self.log.iter().rposition(|(n, _)| n == name);
		at.map_or(0, |i| self.marks.partition_point(|&mark| mark <= i))
	}

	pub(super) fn insert(&mut self, name: String, local: Local) -> Option<Local> {
		self.forget(&name);
		let old = self.map.insert(name.clone(), local);
		self.log(name, &old);
		old
	}

	fn remove(&mut self, name: &str) -> Option<Local> {
		self.forget(name);
		let old = self.map.remove(name);
		self.log(name.to_string(), &old);
		old
	}

	// Unbinds `name`, remembering where it moved.
	pub(super) fn move_out(&mut self, name: &str, span: Range<usize>, depth: Option<usize>) {
		if let Some(local) = self.remove(name) {
			self.moved.insert(name.to_string(), (span, local, depth));
		}
	}

	// Ends every unwrap below `path`.
	pub(super) fn forget(&mut self, path: &str) {
		let below = |n: &String| n.strip_prefix(path).is_some_and(|rest| rest.starts_with('.'));
		self.map.retain(|n, _| !below(n));
		self.log.iter_mut().filter(|(n, _)| below(n)).for_each(|(_, old)| *old = None);
	}

	fn retain(&mut self, keep: impl Fn(&String, &Local) -> bool) {
		let gone: Vec<_> = self.map.iter().filter(|&(n, l)| !keep(n, l)).map(|(n, _)| n.clone()).collect();
		gone.iter().for_each(|n| _ = self.remove(n));
	}

	fn log(&mut self, name: String, old: &Option<Local>) {
		if !self.marks.is_empty() {
			self.log.push((name, old.clone()));
		}
	}
}

// A statement that writes through an existing, mutable binding.
#[derive(Clone, Copy)]
enum Mutation {
	Assign,      // `x = v`
	IndexAssign, // `x[i] = v`
	Append,      // `x << v`
	FieldAssign, // `x.f = v`
	DerefAssign, // `x^ = v`
}

// A destructured binding.
// `(name, type, offset)`
type Bind = (String, Typ, i32);
pub(super) type TypedVal = (Value, Typ);
