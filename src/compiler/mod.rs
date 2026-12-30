use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::ffi::CString;
use std::ops::Range;
use std::path::{MAIN_SEPARATOR, Path};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cranelift::codegen;
use cranelift::codegen::isa::TargetIsa;
use cranelift::jit::{ArenaMemoryProvider, JITBuilder, JITModule};
use cranelift::module::{DataDescription, DataId, FuncId, FuncOrDataId, Linkage, Module, ModuleReloc};
use cranelift::object::{ObjectBuilder, ObjectModule, object::SymbolScope};
use cranelift::prelude::*;
use target_lexicon::{BinaryFormat, Triple};

use crate::ast::{
	Access, Annotation, Capture, Claim, EnumDef, EnumVariant, Expr, Func, Param, Span, Spanned, StructDef, TraitDef,
	TraitRef, TypeExpr, TypeParam, TypeSlot, int_word,
};
use crate::diagnostics::{Diagnostic, SourceMap, arity_err, fail, unknown_member};
use crate::loader::{Program, Publics, Scope, fold_const, is_hook_trait, is_literal, module_of};
use crate::runtime;

pub(crate) mod cache;
mod comp;
mod expand;
mod inline;
mod lower;
mod resolve;
pub(crate) mod role;
mod traits;
mod typ;

use expand::expand;
pub(crate) use expand::imports;
use lower::Translator;
pub(crate) use lower::place_key;
use lower::value::{define_data, define_once, define_ptr_data, define_str};
pub(crate) use resolve::*;
pub(crate) use traits::*;
pub(crate) use typ::*;

// The implicit context and the type it binds to.
pub(crate) const CTX: &str = "ctx";
const CONTEXT: &str = "core::Context";
// The core fn `oi test` enters.
const TEST_RUNNER: &str = "core::run_tests";

// The fields every `Ast` has.
pub(crate) const AST_FIELDS: &[&str] = &[
	"name",
	"typ",
	"kind",
	"len",
	"doc",
	"src",
	"span",
	"items",
	"notes",
	"fills",
	"claims",
	"embeds",
	"claimants",
	"embedders",
];

struct FnItem<'a> {
	key: String,
	scope: &'a Scope,
	params: Vec<Param>,
	params_tuple: bool,
	ret: TypeSlot,
	body: &'a [Spanned<Expr>],
	wheres: &'a [(TypeExpr, TraitRef)],
	default: bool,
	span: Span,
}

impl<'a> FnItem<'a> {
	fn new(key: String, scope: &'a Scope, sig: FillSig, (body, span): Spanned<&'a [Spanned<Expr>]>) -> Self {
		let (params, params_tuple, ret) = sig;
		FnItem {
			key,
			scope,
			params,
			params_tuple,
			ret,
			body,
			wheres: &[],
			default: false,
			span,
		}
	}
}

type EnumItem<'a> = (&'a str, Option<&'a Spanned<TypeExpr>>, &'a [EnumVariant]);

// A claim's fill types.
#[derive(Default, Clone, Copy)]
struct Fills<'a, 'b> {
	decls: &'b [&'a Func],
	generic: &'b [&'a Func],
	targs: &'b [(String, TypeExpr)],
	ext: bool,
	recv: Option<&'a TypeExpr>,
	default: bool,
}

#[derive(Clone)]
pub(crate) struct FnSig {
	pub id: FuncId,
	pub params: Vec<FnParam>,
	pub access: Vec<Access>,
	pub ret: Typ,
	pub foreign: bool,
	pub ctx: Option<String>,
	pub unsafe_call: bool,
	pub pure: bool,
	pub default: bool,
	pub span: Span,
	pub wheres: Vec<(Typ, String)>,
}

impl FnSig {
	// Params as a fn value sees them, the access mods folded back in.
	pub(crate) fn value_params(&self) -> Vec<FnParam> {
		let fold = |(p, &a): (&FnParam, &Access)| FnParam {
			typ: access_wrap(a, p.typ.clone()),
			..p.clone()
		};
		self.params.iter().zip(&self.access).map(fold).collect()
	}

	pub(crate) fn value_typ(&self) -> Typ {
		self.ctx_marked(Typ::Fn(self.value_params(), Box::new(self.ret.clone())))
	}

	pub(crate) fn ctx_marked(&self, typ: Typ) -> Typ {
		match self.ctx.as_deref() {
			Some(CONTEXT) => typ,
			None if self.foreign => Typ::Annotated(vec![role::C.path().into()], typ.into()),
			t => Typ::Annotated(vec![ctx_name(t)], Box::new(typ)),
		}
	}
}

// Only a shadow may rebind the implicit context.
pub(crate) fn check_reserved(name: &str, span: Span) -> Result<(), Diagnostic> {
	match name == CTX {
		true => {
			let msg = "`ctx` is reserved";
			fail(msg, span, "shadow it with `ctx :: .{ ..ctx, .. }` instead")
		}
		false => Ok(()),
	}
}

// Enforce default param rules.
fn check_params(name: &str, params: &[Param]) -> Result<(), Diagnostic> {
	if let Some(p) = params.iter().find(|p| p.access == Access::Mut && p.default.is_some()) {
		let msg = format!("`{}` is `mut` so it can't have a default value", p.name);
		let hint = "`mut` lends the caller's binding, there is none when the arg is omitted";
		return fail(msg, p.span, hint);
	}
	let tail = params.iter().skip_while(|p| p.default.is_none());
	if let Some(p) = tail.skip(1).find(|p| p.default.is_none()) {
		let msg = format!("`{}` needs a default value", p.name);
		return fail(msg, p.span, "defaults must be trailing");
	}
	let mut varargs = params.iter().filter(|p| matches!(p.typ, TypeExpr::Variadic(_)));
	let Some(p) = varargs.nth(1) else { return Ok(()) };
	let msg = format!("`{}` has more than one vararg", display_name(name));
	fail(msg, p.span, "second vararg")
}

// Check that every param and return are C friendly.
pub(crate) fn check_c_sig(types: TypeCtx, name: &str, ps: &[FnParam], ret: &Typ, span: Span) -> Result<(), Diagnostic> {
	match (ps.iter().map(|p| &p.typ))
		.chain((!ret.is_unit()).then_some(ret))
		.find(|t| !t.is_c_param(&types))
	{
		Some(t) => {
			let msg = format!("`{name}` can't cross the C ABI");
			fail(msg, span, format!("`{t}` has no C representation"))
		}
		None => Ok(()),
	}
}

// Handle annotated types.
pub(crate) fn check_ann_typ(types: TypeCtx, names: &[String], typ: &Typ, span: Span) -> Result<(), Diagnostic> {
	let c = |n: &String| n == role::C.path();
	match (names, typ) {
		([n], Typ::Fn(params, ret)) if c(n) => check_c_sig(types, "@c fn", params, ret, span),
		([n], Typ::Closure(..)) if c(n) => fail("`@c` fns can't capture", span, "C has nowhere to keep an environment"),
		([n], Typ::Fn(..)) if matches!(role::key(n), Some(role::PURE | role::ISOLATED)) => Ok(()),
		([n], Typ::Fn(..)) if n.starts_with(role::CTX) => Ok(()),
		_ => {
			let msg = format!("`{}{typ}` isn't a type", marks(names));
			fail(msg, span, "only `@c`, `@pure`, `@isolated`, or `@ctx` on a fn, so far")
		}
	}
}

// A generic free function, monomorphized per callsite.
#[derive(Clone)]
pub(crate) struct GenericFnDef {
	pub params: Vec<Param>,
	pub params_tuple: bool,
	pub ret: TypeSlot,
	pub body: Vec<Spanned<Expr>>,
	pub type_params: Vec<TypeParam>,
	pub wheres: Vec<(TypeExpr, TraitRef)>,
	pub captures: Vec<(String, Typ, bool)>,
	pub self_name: Option<String>,
	pub self_typ: Option<TypeExpr>,
	pub module: String,
	pub span: Span,
	pub pure: bool,
	pub default: bool,
	pub ctx: Option<String>,
}

impl GenericFnDef {
	// A top-level generic fn, with the default ctx and no captures.
	fn new(
		(params, params_tuple, ret): FillSig,
		func: &Func,
		type_params: Vec<TypeParam>,
		module: &str,
		span: Span,
	) -> Self {
		GenericFnDef {
			params,
			params_tuple,
			ret,
			body: func.body.clone(),
			type_params,
			wheres: func.wheres.clone(),
			captures: vec![],
			self_name: None,
			self_typ: None,
			module: module.into(),
			span,
			pure: false,
			default: false,
			ctx: Some(CONTEXT.into()),
		}
	}
}

// A monomorphized instance whose sig is declared but body not yet compiled.
pub(crate) type Pending = (String, GenericFnDef, HashMap<String, Typ>);

// A resolved fn.
#[derive(Default)]
struct FnDef<'a> {
	params: &'a [(String, Typ, Access)],
	decls: &'a [Param],
	params_tuple: bool,
	ret: Option<(Typ, Span)>,
	body: &'a [Spanned<Expr>],
	self_type: Option<&'a str>,
	default: bool,
	is_main: bool,
	script: bool,
	is_test: bool,
	captures: &'a [(String, Typ, bool)],
	self_fn: Option<(&'a str, &'a FnSig)>,
	foreign: bool,
	pure: bool,
	ctx: Option<String>,
	ctxless: Option<Span>,
	root_ctx: bool,
}

#[derive(Clone)]
pub(crate) struct GenericStructDef {
	pub type_params: Vec<TypeParam>,
	pub fields: Vec<Param>,
	pub comps: Vec<Spanned<Expr>>,
	pub scope: Scope,
}

#[derive(Clone)]
pub(crate) struct GenericEnumDef {
	pub type_params: Vec<TypeParam>,
	pub variants: Vec<EnumVariant>,
	pub scope: Scope,
}

// Generic type definitions.
#[derive(Default)]
pub(crate) struct Generics {
	pub structs: HashMap<String, GenericStructDef>,
	pub enums: HashMap<String, GenericEnumDef>,
	pub aliases: HashMap<String, (Vec<TypeParam>, TypeExpr)>,
	pub instance_args: RefCell<HashMap<String, Vec<Typ>>>,
	pub yielded: RefCell<HashMap<String, Vec<Param>>>,
}

impl Generics {
	// The concrete type args an instance was built from, if it is one.
	pub fn instance_args(&self, key: &str) -> Option<Vec<Typ>> {
		self.instance_args.borrow().get(key).cloned()
	}
}

// Whether a type ref mentions the named type.
fn mentions(te: &TypeExpr, name: &str) -> bool {
	let mut hit = false;
	te.clone().walk_mut(&mut |t| hit |= matches!(t, TypeExpr::Name(n) if n == name));
	hit
}

// The names an expr stores or returns.
fn stored(e: &Expr) -> impl Iterator<Item = &String> {
	let values: Vec<&Spanned<Expr>> = match e {
		Expr::Return(Some(v))
		| Expr::Assign { value: v, .. }
		| Expr::FieldAssign { value: v, .. }
		| Expr::IndexAssign { value: v, .. }
		| Expr::Append { value: v, .. }
		| Expr::DerefAssign { value: v, .. } => vec![v],
		Expr::Array(es) | Expr::DotArray(_, es) | Expr::DotTuple(es) => es.iter().collect(),
		Expr::Tuple(fs) | Expr::StructLit { fields: fs, .. } => fs.iter().map(|(_, v)| v).collect(),
		Expr::Map(es) | Expr::Record(es) => es.iter().map(|(_, v)| v).collect(),
		_ => vec![],
	};

	values.into_iter().filter_map(|v| match &v.0 {
		Expr::Ident(n) => Some(n),
		_ => None,
	})
}

// Whether a fn body stores or returns `name`, or passes it to a callee that does.
pub(crate) fn escapes(
	name: &str,
	typ: &Typ,
	body: &[Spanned<Expr>],
	funcs: &HashMap<String, FnSig>,
	scope: &Scope,
) -> bool {
	if !matches!(access_peel(typ), Typ::Fn(..) | Typ::Closure(..)) {
		return false;
	}

	let is = |names: &[String], e: &Spanned<Expr>| matches!(&e.0, Expr::Ident(n) if names.contains(n));
	let mut names = vec![name.to_string()];
	let mut hit = false;

	Expr::Block(body.to_vec()).walk(&mut |e| {
		let is = |v: &Spanned<Expr>| is(&names, v);
		hit |= stored(e).any(|n| names.contains(n))
			|| match e {
				Expr::AnonFn { captures: Some(cs), .. } => {
					cs.iter().any(|c| matches!(c, Capture::Move(n) if names.contains(n)))
				}
				Expr::Call { name: callee, args, .. } if args.iter().any(is) => {
					let sig = funcs.get(&scope.qualify_name(callee));
					sig.is_some_and(|sig| args.iter().zip(&sig.params).any(|(a, p)| p.escapes && is(a)))
				}
				_ => false,
			};

		// track a local alias `g := f` as `f`
		if let Expr::Bind { name: alias, value: Some(v), .. } = e
			&& is(v)
		{
			names.push(alias.clone());
		}
	});
	hit || body.last().is_some_and(|e| is(&names, e))
}

// Qualify each type param's trait bound through its defining scope.
fn qualify_bounds(scope: &Scope, params: &mut [TypeParam]) {
	for bound in params.iter_mut().filter_map(|p| p.bound.as_mut()) {
		*bound = scope.qualify_trait(bound);
	}
}

// Qualify a value annotation's name through its defining scope.
fn qualify_anns(scope: &Scope, anns: &[Annotation]) -> Vec<Annotation> {
	let mut anns = anns.to_vec();
	for a in &mut anns {
		match &mut a.0 {
			Expr::Call { name, .. } if name == "ctx" => *name = role::CTX.into(),
			Expr::Call { name, .. } if !name.contains("::") => *name = scope.qualify_name(name),
			Expr::StructLit { name, .. } | Expr::Ident(name)
				if name != "unsafe" && name != "comp" && !name.contains("::") =>
			{
				// skip a bare name's fn or var binding to core
				let qualified = scope.qualify_name(name);
				let value = !name.contains('.') && scope.values.contains(&qualified);
				*name = if value { format!("core::{name}") } else { qualified }
			}
			_ => {}
		}
	}
	anns
}

// The literal fields of a `@name` annotation.
pub(crate) fn ann<'a>(a: &'a Annotation, name: &str) -> Option<&'a [(Option<String>, Spanned<Expr>)]> {
	match &a.0 {
		Expr::StructLit { name: n, fields, .. } if n == name => Some(fields),
		Expr::Ident(n) if n == name => Some(&[]),
		_ => None,
	}
}

// The qualified type of a `@ctx` annotation.
fn ctx_ann(scope: &Scope, a: &Annotation) -> Option<Option<String>> {
	let Expr::Call { name, args, .. } = &a.0 else {
		return None;
	};
	let [(Expr::Ident(t), _)] = &args[..] else { return None };
	(name == role::CTX).then(|| (t != "none").then(|| scope.qualify_name(t)))
}

// Context type as a fn type's annotation name.
fn ctx_name(t: Option<&str>) -> String {
	format!("{}({})", role::CTX, t.unwrap_or("none"))
}

// Annotation names, qualified through the scope that wrote them.
pub(crate) fn ann_names(scope: &Scope, anns: &[Annotation]) -> Vec<String> {
	let name = |a: &Annotation| match (&a.0, ctx_ann(scope, a)) {
		(_, Some(t)) => Some(ctx_name(t.as_deref())),
		(Expr::StructLit { name, .. } | Expr::Ident(name) | Expr::Call { name, .. }, _) => Some(name.clone()),
		_ => None,
	};
	qualify_anns(scope, anns).iter().filter_map(name).collect()
}

// Whether a type is marked with a given annotation.
pub(crate) fn has_ann(anns: &HashMap<String, Vec<Annotation>>, name: &str, role: &str) -> bool {
	anns.get(name).into_iter().flatten().any(|a| ann(a, role).is_some())
}

pub(crate) fn is_c_struct(anns: &HashMap<String, Vec<Annotation>>, name: &str) -> bool {
	has_ann(anns, name, role::C.path())
}

const BARE_ANN: &str = "a bare annotation names a unit or struct const";

impl<'a> TypeCtx<'a> {
	// Check that every struct marked `@c` has a C layout.
	fn check_c_structs(self) -> Result<(), Diagnostic> {
		let c = role::C.path();
		for (name, fields) in self.structs.iter().filter(|(name, _)| self.is_c(name)) {
			let Some(bad) = fields.iter().find(|f| f.typ.c_size_align(&self).is_none()) else {
				continue;
			};
			let span = self.consts.anns[name].iter().find(|a| ann(a, c).is_some()).unwrap().1;
			let msg = format!("`{}.{}` has no C representation", display_name(name), bad.name);
			return fail(msg, span, format!("`{}` is not a type with a known C layout", bad.typ));
		}
		Ok(())
	}

	// Check that annotations name a struct value and pass literal args.
	fn check_annotations(self, scope_of: impl Fn(&str) -> &'a Scope) -> Result<(), Diagnostic> {
		let generic_field_anns: Vec<_> = (self.generics.structs.iter())
			.flat_map(|(name, def)| def.fields.iter().flat_map(|p| qualify_anns(scope_of(name), &p.annotations)))
			.collect();
		let field_anns = self.structs.values().flatten().flat_map(|f| f.annotations.iter());
		for a in self.consts.anns.values().flatten().chain(field_anns).chain(&generic_field_anns) {
			match &a.0 {
				Expr::StructLit { name, fields, .. } => self.check_struct_lit(name, fields, a.1)?,
				Expr::Ident("unsafe" | "comp") => {}
				Expr::Ident(name) => match self.consts.map.get(name) {
					Some((Expr::StructLit { name, fields, .. }, _)) => self.check_struct_lit(name, fields, a.1)?,
					Some((Expr::Tuple([]), _)) => {}
					Some(_) => return fail(format!("`{name}` is not an annotation value"), a.1, BARE_ANN),
					// a bare struct type denotes its zero value
					None if self.structs.contains_key(name) || self.generics.structs.contains_key(name) => {
						self.check_struct_lit(name, &[], a.1)?
					}
					None => return fail(format!("`{name}` is not a constant"), a.1, BARE_ANN),
				},
				Expr::Call { name, args: [(Expr::Ident(_), _)], .. } if name == role::CTX => {}
				Expr::Call { .. } => {
					let msg = "annotation fns aren't supported here yet";
					return fail(msg, a.1, "only main-file items take fn annotations");
				}
				_ => {}
			}
		}
		Ok(())
	}

	fn check_struct_lit(
		self,
		name: &str,
		fields: &[(Option<String>, Spanned<Expr>)],
		span: Span,
	) -> Result<(), Diagnostic> {
		if name.is_empty() {
			return fields.iter().try_for_each(|(_, v)| check_lit(&v.0, None, v.1));
		}
		let Some(field_defs) = self.structs.get(name) else {
			if self.generics.structs.contains_key(name) {
				let msg = "a generic struct can't be an annotation";
				return fail(msg, span, "pick a concrete struct");
			}
			let msg = format!("`{name}` is not a struct");
			return fail(msg, span, "an annotation is a struct value");
		};
		let mut prefix = 0;
		for (i, (key, value)) in fields.iter().enumerate() {
			let idx = match key {
				None if i != prefix => {
					let msg = "positional fields go before named fields";
					return fail(msg, value.1, "positional field after a named one");
				}
				None if i >= field_defs.len() => {
					let given = fields.iter().filter(|(k, _)| k.is_none()).count();
					let msg = format!(
						"`{name}` has {} fields but {given} values were provided",
						field_defs.len()
					);
					return fail(msg, value.1, "wrong number of fields");
				}
				None => {
					prefix += 1;
					i
				}
				Some(key) => match field_defs.iter().position(|f| &f.name == key) {
					None => return Err(unknown_member(format!("`{name}`"), "field", key, value.1)),
					Some(idx) if idx < prefix => {
						return fail(format!("`{key}` was already set positionally"), value.1, "set twice");
					}
					Some(idx) => idx,
				},
			};
			let typ = &field_defs[idx].typ;
			match self.option_inner(typ) {
				Some(_) if matches!(&value.0, Expr::Ident("none")) => {}
				inner => check_lit(&value.0, Some(inner.as_ref().unwrap_or(typ)), value.1)?,
			}
		}
		Ok(())
	}
}

fn check_lit(e: &Expr, typ: Option<&Typ>, span: Span) -> Result<(), Diagnostic> {
	match (e, typ) {
		(Expr::Array(items), None) => return items.iter().try_for_each(|(item, span)| check_lit(item, None, *span)),
		(Expr::Array(items), Some(Typ::Array(elem))) => {
			return items.iter().try_for_each(|(item, span)| check_lit(item, Some(elem), *span));
		}
		_ => {}
	}
	if !is_literal(e) && !matches!(e, Expr::EnumShorthand { args: [], .. }) {
		let msg = "annotation arguments must be literal values";
		return fail(msg, span, "not a literal");
	}
	match typ {
		Some(typ) if !lit_matches(e, typ) => fail(format!("expected {typ}"), span, "type mismatch"),
		_ => Ok(()),
	}
}

// Whether a literal expression agrees with a field's type.
fn lit_matches(e: &Expr, typ: &Typ) -> bool {
	match e {
		Expr::Negative(inner) => lit_matches(&inner.0, typ),
		Expr::Bool(_) => matches!(typ, Typ::Bool),
		Expr::Int(_) | Expr::Rune(_) => matches!(
			typ,
			Typ::Int(_) | Typ::UInt(_) | Typ::ISize | Typ::USize | Typ::Float(_) | Typ::Rune
		),
		Expr::Float(_) => matches!(typ, Typ::Float(_)),
		Expr::String(_) => matches!(typ, Typ::Str),
		Expr::Atom(_) | Expr::EnumShorthand { args: [], .. } => typ.is_enumish() || matches!(typ, Typ::Atom),
		Expr::StructLit { name, .. } => matches!(typ, Typ::Struct(n, _) if name.is_empty() || n == name),
		_ => false,
	}
}

// Check a const literal against its type, widening ints to floats and atoms to enums.
fn typed_lit(
	types: TypeCtx,
	lit: Spanned<Expr>,
	want: &Typ,
	msg: impl FnOnce() -> String,
) -> Result<Spanned<Expr>, Diagnostic> {
	if matches!(&lit.0, Expr::Atom(a) if types.unit_disc(want, a).is_none()) || !lit_matches(&lit.0, want) {
		return fail(msg(), lit.1, "wrong kind of literal");
	}
	let span = lit.1;
	Ok(match (&lit.0, want) {
		(Expr::Int(n), Typ::Float(_)) => (Expr::Float(*n as f64), span),
		(Expr::Atom(_), Typ::Enum(n)) => {
			let target = Box::new((TypeExpr::Name(n.clone()), span));
			(Expr::Cast { target, args: vec![lit] }, span)
		}
		_ => lit,
	})
}

// Guard against placeholder structs outside their allowed contexts.
fn ref_guarded(typ: &Typ, placeholders: &HashSet<String>, enums: Option<&HashMap<String, Vec<VariantInfo>>>) -> bool {
	let payloads = |vs: &[VariantInfo]| vs.iter().all(|v| v.payload.iter().all(|t| ref_guarded(t, placeholders, None)));
	match typ {
		Typ::Ref(_) | Typ::Array(_) | Typ::Map(..) => true,
		Typ::Struct(n, fs) => !placeholders.contains(n) && fs.iter().all(|f| ref_guarded(&f.typ, placeholders, enums)),
		Typ::FixedArray(i, _) => ref_guarded(i, placeholders, enums),
		Typ::Tuple(fs) | Typ::TupleStruct(_, fs) => fs.iter().all(|(_, t)| ref_guarded(t, placeholders, enums)),
		Typ::Sum(_, vs) => payloads(vs),
		Typ::Enum(n) => enums.and_then(|es| es.get(n)).is_none_or(|vs| payloads(vs)),
		_ => true,
	}
}

// Rewrite the type names standing in for something else, like `Self`.
pub(crate) fn subst(te: &TypeExpr, by: &[(String, TypeExpr)]) -> TypeExpr {
	let mut te = te.clone();
	te.walk_mut(&mut |t| {
		if let TypeExpr::Name(n) = t
			&& let Some((_, to)) = by.iter().find(|(from, _)| from == n)
		{
			*t = to.clone();
		}
	});
	te
}

// `subst` over a whole fn signature.
fn subst_sig(params: &[Param], ret: &TypeSlot, by: &[(String, TypeExpr)]) -> (Vec<Param>, TypeSlot) {
	let params = params.iter().map(|p| Param { typ: subst(&p.typ, by), ..p.clone() }).collect();
	(params, ret.as_ref().map(|(te, span)| Box::new((subst(te, by), *span))))
}

#[derive(Clone)]
pub(crate) struct Local {
	pub var: Variable,
	pub typ: Typ,
	pub mutable: bool,
	pub boxed: bool,
	pub stat: bool,
}

impl Local {
	pub fn plain(var: Variable, typ: Typ, mutable: bool) -> Self {
		Local {
			var,
			typ,
			mutable,
			boxed: false,
			stat: false,
		}
	}
}

pub(crate) struct LoopFrame {
	pub label: Option<String>,
	pub top: Option<Block>,
	pub exit: Option<Block>,
	pub depth: usize,
	pub result: Option<(Variable, Typ)>,
	pub fallthrough: Option<Block>,
	pub collect: Option<(Value, Typ)>,
	pub discard: bool,
}

#[derive(Default)]
struct World {
	generic_fns: HashMap<String, GenericFnDef>,
	trait_impls: HashSet<(String, String)>,
	generic_claims: HashMap<(String, String), Vec<TypeParam>>,
	fn_claims: Vec<(String, TypeExpr, Vec<TypeParam>)>,
	blankets: Vec<(Option<String>, TraitRef)>,
	claim_args: HashMap<(String, String), Vec<Spanned<TypeExpr>>>,
	module_scopes: HashMap<String, Scope>,
	map: SourceMap,
	publics: Publics,
	core_origin: HashSet<String>,
	privates: HashMap<String, HashSet<String>>,
	reexports: HashMap<String, String>,
	statics: HashMap<String, (String, Typ)>,
	extensions: HashMap<String, Vec<(String, bool, Span)>>,
	repeated: HashSet<String>,
	hovers: Option<RefCell<HashMap<Range<usize>, String>>>,
	funcs: HashMap<String, FnSig>,
}

#[derive(Default)]
struct Artifacts {
	mono: HashMap<String, FnSig>,
	pending: Vec<Pending>,
	depths: HashMap<String, usize>,
	lowering: String,
	wanted: Vec<FuncId>,
	vtables: Vec<(String, String)>,
	claim_slots: HashMap<String, FnSig>,
	unreached: Vec<FuncId>,
	roots: Vec<String>,
	c_shims: HashMap<String, FuncId>,
	printers: Vec<(String, Typ, bool, runtime::Sink)>,
	env_drops: Vec<(String, Typ)>,
	eqs: Vec<(String, Typ)>,
	any_types: Vec<Typ>,
	instances: HashMap<String, Vec<Typ>>,
	descs: HashMap<String, DataId>,
	string_idx: usize,
	atoms: HashSet<String>,
	memos: HashSet<usize>,
	repl: Option<Vec<(String, i64, Typ)>>,
	cells: HashMap<String, i64>,
	entries: usize,
	anys: Vec<(String, Typ, bool, runtime::Sink)>,
	retargets: Vec<(i64, FuncId)>,
}

pub struct Compiler<M: Module = JITModule> {
	builder_ctx: FunctionBuilderContext,
	ctx: codegen::Context,
	module: M,
	world: World,
	out: Artifacts,
	defined: HashSet<FuncId>,
	consts: HashMap<String, Spanned<Expr>>,
	static_inits: Vec<(String, Span, Option<Spanned<Expr>>)>,
	annotations: HashMap<String, Vec<Annotation>>,
	lib: bool,
	aot: bool,
	pub(crate) emit_clif: bool,
	pub(crate) include_tests: bool,
	pub(crate) check: bool,
	pub(crate) stage0: bool,
	link_libs: Vec<String>,
	exports: HashMap<String, String>,
	cache: Option<cache::Store>,
	inlinable: HashMap<FuncId, codegen::ir::Function>,
	queued: BTreeMap<FuncId, codegen::ir::Function>,
	pub timings: Vec<(&'static str, Duration)>,
}

const NO_STATIC_TYPE: &str = "cannot tell what type this static is";

fn static_typ(e: &Expr, types: &TypeCtx, span: Span) -> Result<Typ, Diagnostic> {
	match e {
		Expr::Negative(v) => static_typ(&v.0, types, span),
		Expr::Int(_) => Ok(Typ::Int(64)),
		Expr::Rune(_) => Ok(Typ::Rune),
		Expr::Float(_) => Ok(Typ::Float(64)),
		Expr::Bool(_) => Ok(Typ::Bool),
		Expr::String(_) => Ok(Typ::Str),
		Expr::Array(elems) => {
			let non_spread = elems.iter().filter(|(e, _)| !matches!(e, Expr::Spread(_))).collect::<Vec<_>>();
			if non_spread.is_empty() {
				let hint = if elems.is_empty() {
					"an empty array needs a type annotation"
				} else {
					"annotate it, or give the array a literal element"
				};
				return fail(NO_STATIC_TYPE, span, hint);
			}
			let elem = static_typ(&non_spread[0].0, types, span)?;
			for (e, espan) in non_spread.iter().skip(1) {
				if let Ok(other) = static_typ(e, types, *espan)
					&& other != elem
				{
					let msg = format!("array elements are {elem} and {other}");
					return fail(msg, *espan, "mixed element types");
				}
			}
			Ok(Typ::Array(Box::new(elem)))
		}
		Expr::StructLit { name, .. } if !name.is_empty() => types.resolve(&TypeExpr::Name(name.clone()), span),
		Expr::Cast { target, args } => {
			let typ = types.resolve(&target.0, span)?;
			match &args[..] {
				[(Expr::Map(entries), _)] => Ok(types.keyed_array(&typ, entries).unwrap_or(typ)),
				_ => Ok(typ),
			}
		}
		Expr::DotArray(Some((te, te_span)), elems) => Ok(match types.resolve(te, *te_span)? {
			typ @ (Typ::Array(_) | Typ::FixedArray(..) | Typ::Map(..)) => typ,
			typ => Typ::FixedArray(Box::new(typ), elems.len()),
		}),
		Expr::Ident(n) if let Some((te, s)) = types.consts.binds.get(&types.scope.qualify_name(n)) => {
			types.nested(n, span, "types itself")?.resolve(te, *s)
		}
		Expr::Binary(..) | Expr::Not(_) if let Some(lit) = fold_const(e, types.consts.map, types.scope) => {
			static_typ(&lit, types, span)
		}
		_ => fail(NO_STATIC_TYPE, span, "annotate it, or initialize it with a literal"),
	}
}

fn comptime_only(e: &Expr) -> bool {
	match e {
		Expr::Pub(_, inner) | Expr::Annotated(_, inner) => comptime_only(&inner.0),
		Expr::Fn(Func { params, ret, .. }) => {
			params.iter().any(|p| mentions(&p.typ, "Ast")) || ret.as_ref().is_some_and(|r| mentions(&r.0, "Ast"))
		}
		Expr::Bind { typ: Some((t @ TypeExpr::Fn(..), _)), .. } => mentions(t, "Ast"),
		Expr::Claim(Claim { typ, .. }) => typ == "Ast",
		_ => false,
	}
}

// Whether `name` resolves in the running process (libc/libm etc).
fn process_symbol_exists(name: &str) -> bool {
	let Ok(cname) = CString::new(name) else { return false };
	!unsafe { libc::dlsym(libc::RTLD_DEFAULT, cname.as_ptr()) }.is_null()
}

// dlopen a shared lib by name or path.
fn load_library(name: &str) -> bool {
	let file = match Path::new(name).is_absolute() {
		true => name.to_string(),
		false => format!("{DLL_PREFIX}{name}{DLL_SUFFIX}"),
	};
	let Ok(cname) = CString::new(file) else { return false };
	!unsafe { libc::dlopen(cname.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) }.is_null()
}

// Enable position-independent code for AOT/JIT compilation, on the host or `target`.
fn isa(pic: bool, target: Option<Triple>) -> Result<Arc<dyn TargetIsa>, String> {
	let mut flag_builder = settings::builder();
	flag_builder.set("use_colocated_libcalls", "false").unwrap();
	flag_builder.set("is_pic", if pic { "true" } else { "false" }).unwrap();
	flag_builder.set("enable_llvm_abi_extensions", "true").unwrap();
	flag_builder.set("enable_multi_ret_implicit_sret", "true").unwrap();
	flag_builder.set("opt_level", "speed").unwrap();
	let builder = match target {
		Some(triple) => codegen::isa::lookup(triple).map_err(|e| e.to_string())?,
		None => cranelift::native::builder()?,
	};
	builder.finish(settings::Flags::new(flag_builder)).map_err(|e| e.to_string())
}

impl Default for Compiler<JITModule> {
	fn default() -> Self {
		let isa = isa(false, None).unwrap_or_else(|e| panic!("unsupported host: {e}"));
		let mut builder = JITBuilder::with_isa(isa, cranelift::module::default_libcall_names());

		// fix for android
		if cfg!(target_arch = "aarch64") {
			let arena = ArenaMemoryProvider::new_with_size(1 << 30).expect("reserve jit arena");
			builder.memory_provider(Box::new(arena));
		}

		builder.symbol(expand::RT_QUOTE, expand::rt_quote as *const u8);
		builder.symbol(expand::RT_AST_LIT, expand::rt_ast_lit as *const u8);
		builder.symbol(expand::RT_AST_METHOD, expand::rt_ast_method as *const u8);
		builder.symbol(expand::RT_QUOTE_MATCH, expand::rt_quote_match as *const u8);
		builder.symbol(comp::RT_COMP_YIELD, comp::rt_comp_yield as *const u8);
		builder.symbol(comp::RT_COMP_STRUCT, comp::rt_comp_struct as *const u8);
		builder.symbol(comp::RT_COMP_PANIC, comp::rt_comp_panic as *const u8);
		builder.symbol(comp::RT_COMP_ARRAY, comp::rt_comp_array as *const u8);
		builder.symbol(comp::RT_COMP_LIFT, comp::rt_comp_lift as *const u8);

		Self::new(JITModule::new(builder))
	}
}

impl Compiler<ObjectModule> {
	pub fn object(name: &str, lib: bool, target: Option<Triple>) -> Result<Self, String> {
		let builder = ObjectBuilder::new(isa(true, target)?, name, cranelift::module::default_libcall_names()).unwrap();
		let mut compiler = Self::new(ObjectModule::new(builder));
		compiler.lib = lib;
		compiler.aot = true;
		Ok(compiler)
	}

	pub fn compile_object(mut self, program: Program, timings: bool) -> Result<(Vec<u8>, Vec<String>), Diagnostic> {
		let (t, n) = (Instant::now(), self.timings.len());
		let entry = self.build(program)?;
		self.time_codegen(t, n);
		self.emit_entry(entry);

		if timings {
			self.report_timings();
		}

		let mut product = self.module.finish();
		for id in self.out.unreached {
			// unreached fns
			if let Some((sym, false)) = product.functions[id] {
				let sym = product.object.symbol_mut(sym);
				(sym.scope, sym.weak) = (SymbolScope::Linkage, true);
			}
		}

		Ok((product.emit().expect("emit object"), self.link_libs))
	}

	fn emit_entry(&mut self, entry: FuncId) {
		if self.lib {
			// seed statics because libs don't have a `main` fn entrypoint
			let mut desc = DataDescription::new();
			desc.set_align(8);
			desc.set_custom_section(match self.module.isa().triple().binary_format {
				BinaryFormat::Macho => "__DATA,__mod_init_func,mod_init_funcs",
				BinaryFormat::Coff => ".CRT$XCU",
				_ => ".init_array",
			});
			desc.define(vec![0; 8].into_boxed_slice());

			let f = self.module.declare_func_in_data(entry, &mut desc);
			desc.write_function_addr(0, f);

			let arr = self.module.declare_data("oi_init_array", Linkage::Local, true, false).unwrap();
			self.module.define_data(arr, &desc).unwrap();
			return;
		}

		// main(argc, argv) = oi_main(argc, argv, entry)

		let ptr = self.module.target_config().pointer_type();
		let sig = &mut self.ctx.func.signature;
		sig.params = vec![AbiParam::new(types::I32), AbiParam::new(ptr)];
		sig.returns = vec![AbiParam::new(types::I32)];

		let mut run_sig = sig.clone();
		run_sig.params.push(AbiParam::new(ptr));

		let run = self.module.declare_function("oi_main", Linkage::Import, &run_sig).unwrap();
		let mut b = FunctionBuilder::new(&mut self.ctx.func, &mut self.builder_ctx);
		let block = b.create_block();
		b.append_block_params_for_function_params(block);
		b.switch_to_block(block);
		b.seal_block(block);

		let run = self.module.declare_func_in_func(run, b.func);
		let entry = self.module.declare_func_in_func(entry, b.func);
		let entry = b.ins().func_addr(ptr, entry);
		let args = [b.block_params(block), &[entry]].concat();
		let call = b.ins().call(run, &args);
		let code = b.inst_results(call).to_vec();
		b.ins().return_(&code);
		b.finalize(self.module.target_config());

		let id = self
			.module
			.declare_function("main", Linkage::Export, &self.ctx.func.signature)
			.unwrap();
		self.define_function(id);
	}
}

impl<M: Module> Compiler<M> {
	fn new(module: M) -> Self {
		Self {
			builder_ctx: FunctionBuilderContext::new(),
			ctx: module.make_context(),
			module,
			world: World::default(),
			out: Artifacts::default(),
			defined: HashSet::new(),
			consts: HashMap::new(),
			static_inits: vec![],
			annotations: HashMap::new(),
			lib: false,
			aot: false,
			emit_clif: false,
			include_tests: false,
			check: false,
			stage0: false,
			link_libs: Vec::new(),
			exports: HashMap::new(),
			cache: None,
			inlinable: HashMap::new(),
			queued: BTreeMap::new(),
			timings: Vec::new(),
		}
	}

	fn time_codegen(&mut self, t: Instant, n: usize) {
		let inner: Duration = self.timings[n..].iter().map(|(_, d)| *d).sum();
		self.timings.push(("codegen", t.elapsed().saturating_sub(inner)));
	}

	pub fn report_timings(&self) {
		for (phase, dur) in &self.timings {
			eprintln!("{phase}  {dur:.1?}");
		}
	}

	// Register a type's fills as `Type.method` fns.
	fn register_fills<'a>(
		&mut self,
		typ: &str,
		type_params: &[TypeParam],
		fills: &'a [Spanned<Expr>],
		scope: &'a Scope,
		others: &mut Vec<FnItem<'a>>,
		claim: Fills,
	) -> Result<(), Diagnostic> {
		for m in fills {
			let (anns, public, m) = Expr::peel_meta(m);
			let Expr::Fn(fill) = &m.0 else { continue };
			let name = &fill.name;
			let plain = format!("{typ}.{name}");
			let generic = claim.generic.iter().any(|d| d.name == *name);

			// key claims by type+name to handle generics
			let mut key = match generic && type_params.is_empty() {
				true => format!("{plain}#{}", m.1.start),
				// blanket claims
				false if type_params.iter().any(|p| p.name == typ) => match generic {
					true => format!("[{typ}].{name}#{}", m.1.start),
					false => format!("[{typ}].{name}"),
				},
				false if claim.ext => {
					let entry = (scope.module.clone(), public, m.1);
					self.world.extensions.entry(plain.clone()).or_default().push(entry);
					format!("{plain}${}", scope.module.replace('.', "$"))
				}
				// repeated claims
				false if (generic || claim.recv.is_some()) && self.world.generic_fns.contains_key(&plain) => {
					format!("{plain}#{}", self.world.generic_fns.len())
				}
				// bare claims take the keys from args claims
				false if !claim.default && self.world.repeated.remove(&plain) => {
					self.move_fill(&plain, format!("{plain}#{}", self.world.generic_fns.len()));
					plain
				}
				false => {
					if generic {
						self.world.repeated.insert(plain.clone());
					}
					plain
				}
			};

			// type method shadow trait defaults
			let own = others.iter().any(|f| f.key == key);
			match self.world.generic_fns.get(&key).map(|def| def.default) {
				None if !own => {}
				None if claim.default => continue,
				// pick between generic methods and defaults based on signature
				Some(false) if claim.default => key += "#default",
				Some(true) if !claim.default => self.move_fill(&key, format!("{key}#default")),
				_ => return fail(format!("duplicate fill `{key}`"), m.1, "one fill per name"),
			}

			self.annotations
				.entry(key.clone())
				.or_default()
				.extend(qualify_anns(scope, anns));

			// visibility
			if !public && claim.decls.is_empty() && typ.starts_with(&format!("{}::", scope.module)) {
				self.world.privates.entry(typ.to_string()).or_default().insert(name.clone());
			}
			let (mut params, params_tuple, ret) = match claim.decls.iter().find(|d| d.name == *name) {
				// trait args name the trait's params, not the fill's
				Some(decl) => {
					let (dps, dret) = subst_sig(&decl.params, &decl.ret, claim.targs);
					fill_from_decl(fill, &dps, &dret, m.1)?
				}
				None if fill.params.is_empty() && !fill.params_tuple => {
					let msg = format!("no trait method `{name}` supplies a signature");
					return fail(msg, m.1, "write the `fn` header out");
				}
				None => (fill.params.clone(), fill.params_tuple, fill.ret.clone()),
			};
			Param::type_receiver(&mut params);

			if type_params.is_empty() && fill.type_params.is_empty() && claim.recv.is_none() {
				let item = FnItem::new(key, scope, (params, params_tuple, ret), (&fill.body, m.1));
				others.push(FnItem { wheres: &fill.wheres, ..item });
				continue;
			}

			let named = |param: &TypeParam| TypeExpr::Name(param.name.clone());
			let self_typ = match (typ, type_params) {
				_ if let Some(recv) = claim.recv => recv.clone(),
				("array", [elem, ..]) => TypeExpr::Array(Box::new(named(elem))),
				("map", [key, value, ..]) => TypeExpr::Map(Box::new(named(key)), Box::new(named(value))),
				("map", [key]) => TypeExpr::Map(Box::new(named(key)), Box::new(TypeExpr::Name("()".into()))),
				_ if type_params.iter().all(|p| p.name != typ) && !type_params.is_empty() => {
					TypeExpr::Generic(typ.to_string(), type_params.iter().map(named).collect())
				}
				_ if type_params.is_empty() => TypeExpr::Resolved(typ.to_string()),
				_ => TypeExpr::Name(typ.to_string()),
			};
			let mut all_params = [type_params, &fill.type_params].concat();

			// generic claims
			let targs: Vec<_> = (claim.targs.iter())
				.filter(|(n, _)| all_params.iter().all(|p| p.name != *n))
				.cloned()
				.collect();

			let (params, ret) = subst_sig(&params, &ret, &targs);
			let (params, ret) = subst_sig(&params, &ret, &[("Self".to_string(), self_typ.clone())]);
			qualify_bounds(scope, &mut all_params);

			let def = GenericFnDef {
				self_typ: Some(self_typ),
				default: claim.default,
				..GenericFnDef::new((params, params_tuple, ret), fill, all_params, &scope.module, m.1)
			};
			self.world.generic_fns.insert(key, def);
		}
		Ok(())
	}

	// Move a generic fill and its annotations to another key.
	fn move_fill(&mut self, from: &str, to: String) {
		let def = self.world.generic_fns.remove(from).expect("a generic fill");
		self.world.generic_fns.insert(to.clone(), def);

		let anns = self.annotations.remove(from).unwrap_or_default();
		self.annotations.insert(to, anns);
	}

	// An 8-byte vtable cell holding a trait const's value.
	fn const_cell(&mut self, sym: &str, lit: &Expr, want: &Typ) -> DataId {
		let m = &mut self.module;
		let bytes = match lit {
			Expr::String(s) => {
				let hdr = define_str(m, &format!("{sym}_bytes"), s);
				return define_ptr_data(m, sym, hdr, &[]);
			}
			Expr::Float(v) if matches!(want, Typ::Float(32)) => (f32::to_bits(*v as f32) as i64).to_le_bytes(),
			Expr::Float(v) => v.to_bits().to_le_bytes(),
			Expr::Bool(b) => (*b as i64).to_le_bytes(),
			Expr::Int(n) => int_word(*n).expect("checked against the trait").to_le_bytes(),
			_ => unreachable!("trait consts are literals"),
		};
		define_data(m, sym, bytes.to_vec())
	}

	fn build(&mut self, program: Program) -> Result<FuncId, Diagnostic> {
		let mut struct_items: Vec<(&str, &[Param])> = vec![];
		let mut generics = Generics::default();
		let mut enum_items: Vec<EnumItem> = vec![];
		let mut alias_items: Vec<(&str, TypeExpr)> = vec![];
		let mut soft_aliases: Vec<(String, TypeExpr)> = vec![];
		let mut slot_defaults: Vec<(String, TypeExpr)> = vec![];
		let mut main_body: Option<(&[Spanned<Expr>], &Scope)> = None;
		let mut main_ret: Option<&Spanned<TypeExpr>> = None;
		let mut others: Vec<FnItem> = vec![];
		let mut loose_refs: Vec<&Spanned<Expr>> = vec![];
		let mut trait_bodies: Vec<TraitBody> = vec![];
		let mut foreign_items: Vec<(String, TypeExpr, Span, &Scope)> = vec![];
		let mut static_items = vec![];

		// stage 0 cleanup
		self.world = World::default();
		self.out.printers.append(&mut self.out.anys);
		self.static_inits.clear();
		self.out.wanted.clear();
		self.out.vtables.clear();
		self.out.pending.clear();
		self.module.clear_context(&mut self.ctx);
		self.builder_ctx = FunctionBuilderContext::new();

		self.out.roots.extend(self.include_tests.then(|| TEST_RUNNER.into()));
		self.cache = cache::Store::open(&program.roots[0], "cache").filter(|_| !self.stage0);
		if let Some(store) = &self.cache {
			store.sweep();
		}

		self.world.core_origin = program.core_origin.clone();
		self.world.reexports = program.reexports.clone();
		self.world.map = program.map.clone();
		self.world.hovers = self.check.then(Default::default);

		let scopes: HashMap<&str, &Scope> = program.modules.iter().map(|m| (m.name.as_str(), &m.scope)).collect();
		let defs: HashMap<&str, &Scope> = program.items().filter_map(|(s, i)| Some((i.0.def_name()?, s))).collect();
		let scope_of = |key: &str| {
			defs.get(key)
				.copied()
				.unwrap_or_else(|| scopes[module_of(key).unwrap_or("main")])
		};
		self.annotations = program
			.annotations
			.iter()
			.map(|(k, anns)| (k.clone(), qualify_anns(scope_of(k), anns)))
			.collect();

		// expand user macros to AST
		let t = Instant::now();
		let (mut program, mut stage0) = expand(program)?;
		self.consts = program.consts.clone();
		self.timings.push(("expand", t.elapsed()));
		for m in &mut program.modules {
			for item in &mut m.items {
				let (anns, public, inner) = Expr::peel_meta(item);
				if anns.is_empty() && !public {
					continue;
				}

				let name = match &inner.0 {
					Expr::Bind {
						name, value: Some((Expr::Foreign, _)), ..
					} => Some(name.as_str()),
					e => e.def_name(),
				};

				if let Some(name) = name
					&& !anns.is_empty()
				{
					let anns = qualify_anns(m.scope.at(inner.1), anns);
					program.annotations.entry(name.into()).or_default().extend(anns.clone());
					self.annotations.entry(name.into()).or_default().extend(anns);
				}

				*item = (inner.0.clone(), item.1);
			}
		}

		// fold `comp` expressions to literals
		let t = Instant::now();
		if !self.stage0 {
			comp::eval(&mut program, &mut self.annotations, &mut self.consts, &mut stage0)?;
		}
		self.timings.push(("comp", t.elapsed()));
		if self.aot {
			(program.modules.iter_mut())
				.for_each(|m| m.comptime = m.items.extract_if(.., |(e, _)| comptime_only(e)).collect());
		}
		let filled = expand::prune(&mut program, &self.out.roots, self.check)?;
		self.world.publics = program.publics.clone();
		self.world.module_scopes = (program.modules.iter()).map(|m| (m.name.clone(), m.scope.clone())).collect();
		if filled {
			for (key, value) in &program.consts {
				self.consts.entry(key.clone()).or_insert_with(|| value.clone());
			}
			for (key, anns) in &program.annotations {
				let scope = &self.world.module_scopes[module_of(key).unwrap_or("main")];
				self.annotations.entry(key.clone()).or_insert_with(|| qualify_anns(scope, anns));
			}
		}
		// field amendments
		let mut added: HashMap<String, Vec<Param>> = HashMap::new();
		let packages = &program.publics.packages;
		for (scope, (e, span)) in program.items() {
			let Expr::Claim(Claim { typ, fields, .. }) = e else {
				continue;
			};

			let open = has_ann(&self.annotations, typ, role::OPEN.path());
			if !fields.is_empty() && !open {
				let msg = format!("`{typ}` can't gain fields");
				return fail(msg, *span, "only `@open` structs gain fields");
			}
			if !fields.is_empty() && packages.get(module_of(typ).unwrap_or_default()) != packages.get(&scope.module) {
				let msg = format!("`{typ}` gains fields only inside its package");
				return fail(msg, *span, "amended from another package");
			}
			if let Some(f) = fields.iter().find(|f| f.default.is_none()) {
				let msg = format!("field `{}` needs a default", f.name);
				return fail(msg, f.span, "the defining module has to fill it");
			}

			added
				.entry(typ.clone())
				.or_default()
				.extend(fields.iter().cloned().map(|f| Param { public: true, ..f }));
		}

		for (e, _) in program.modules.iter_mut().flat_map(|m| &mut m.items) {
			if let Expr::StructDef(StructDef { name, fields, .. }) = e
				&& let Some(extra) = added.remove(name.as_str())
			{
				fields.extend(extra);
			}
		}

		// comp module aliases
		let scopes: HashMap<&str, &Scope> = program.modules.iter().map(|m| (m.name.as_str(), &m.scope)).collect();
		let defs: HashMap<&str, &Scope> = program.items().filter_map(|(s, i)| Some((i.0.def_name()?, s))).collect();
		let scope_of = |key: &str| {
			defs.get(key)
				.copied()
				.unwrap_or_else(|| scopes[module_of(key).unwrap_or("main")])
		};

		let has_main = program.items().any(|(_, i)| matches!(&i.0, Expr::Fn(f) if f.name == "main"));

		let mut traits: HashMap<&str, TraitItem> = HashMap::new();
		for (scope, (e, span)) in program.items() {
			let Expr::TraitDef(def) = e else { continue };
			let supers = def.supers.iter().map(|s| scope.qualify_trait(s)).collect();
			if traits.insert(def.name.as_str(), (supers, &**def, scope)).is_some() {
				let msg = format!("duplicate trait `{}`", def.name);
				return fail(msg, *span, "already defined");
			}

			// generic trait defaults
			let runs = |m: &&Spanned<Expr>| {
				matches!(&m.0, Expr::Fn(Func { name, body, .. })
					if !body.is_empty() && (!def.type_params.is_empty() || !has_slot(&def.methods, name)))
			};
			for m in def.methods.iter().filter(runs) {
				let m = std::slice::from_ref(m);
				self.register_fills(&def.name, &def.type_params, m, scope, &mut others, Fills::default())?;
			}
		}

		// static binds
		let script = !has_main && self.out.repl.is_none();
		let mut fn_named = HashSet::new();
		for (_, (item, _)) in program.items().filter(|(scope, _)| script && scope.module.is_empty()) {
			if let Expr::Fn(func) = item {
				let mut used = HashSet::new();
				item.idents(&mut used);
				fn_named.extend(used.into_iter().filter(|name| func.params.iter().all(|p| p.name != *name)));
			}
		}

		for (scope, item) in program.items() {
			match &item.0 {
				Expr::StructDef(StructDef { name, type_params, fields, fills }) => {
					if type_params.is_empty() {
						struct_items.push((name.as_str(), fields.as_slice()));
					} else {
						let mut bounds = type_params.clone();
						qualify_bounds(scope, &mut bounds);
						let def = GenericStructDef {
							type_params: bounds,
							fields: fields.clone(),
							comps: fills.iter().filter(|f| matches!(f.0, Expr::Comp(_))).cloned().collect(),
							scope: scope.clone(),
						};
						generics.structs.insert(name.clone(), def);
					}
					if name.contains("::") {
						let hidden = fields.iter().filter(|f| !f.public).map(|f| f.name.clone());
						self.world.privates.entry(name.to_string()).or_default().extend(hidden);
					}
					self.register_fills(name, type_params, fills, scope, &mut others, Fills::default())?;
				}
				Expr::EnumDef(EnumDef {
					name,
					type_params,
					backing,
					variants,
					fills,
				}) => {
					if type_params.is_empty() {
						enum_items.push((name.as_str(), backing.as_ref(), variants.as_slice()));
					} else {
						let def = GenericEnumDef {
							type_params: type_params.clone(),
							variants: variants.clone(),
							scope: scope.clone(),
						};
						generics.enums.insert(name.clone(), def);
					}
					self.register_fills(name, type_params, fills, scope, &mut others, Fills::default())?;
				}
				Expr::TypeAlias { name, type_params, typ } => {
					if matches!(typ, TypeExpr::TupleStruct(..)) && TypeCtx::builtin_type(name) {
						let msg = format!("`{name}` is a builtin type");
						return fail(msg, item.1, "pick another struct name");
					}
					let mut typ = (**typ).clone();
					typ.walk_mut(&mut |t| {
						if let TypeExpr::Name(n) = t
							&& !TypeCtx::builtin_type(n)
							&& let Some(q) = scope.lookup(n)
						{
							n.clone_from(q);
						}
					});
					match type_params.is_empty() {
						true => alias_items.push((name.as_str(), typ)),
						false => _ = generics.aliases.insert(name.clone(), (type_params.clone(), typ)),
					}
				}
				Expr::TraitDef(_) => {}
				Expr::Claim(Claim {
					typ,
					type_params: [],
					traits: [(tn, [])],
					via: None,
					fills: [],
					..
				}) if !typ.contains("::") && !traits.contains_key(scope.qualify_trait(tn).as_str()) => loose_refs.push(item),
				Expr::Claim(Claim {
					typ,
					type_params,
					recv,
					traits: claimed,
					via,
					fills,
					..
				}) => {
					let mut claimed: Vec<(String, &[Spanned<TypeExpr>])> = (claimed.iter())
						.map(|(tn, args)| (scope.qualify_trait(tn), pin_args(args, scope)))
						.collect();

					let recv = &recv.as_ref().map(|r| pin_args(&[(r.clone(), item.1)], scope)[0].0.clone());
					let in_core = self.world.core_origin.contains(&scope.module);
					let in_module = |n: &str| module_of(n).unwrap_or_default() == scope.module;
					let packages = &self.world.publics.packages;
					let ours = |n: &str| packages.get(module_of(n).unwrap_or_default()) == packages.get(&scope.module);
					let param = |n: &str| type_params.iter().any(|p| p.name == n);
					let foreign = TypeCtx::builtin_type(typ) || !ours(typ);
					let blanket = param(typ);

					// REF: [Rust RFC 2451](https://rust-lang.github.io/rfcs/2451-re-rebalancing-coherence.html)
					let covered = |args: &[Spanned<TypeExpr>]| {
						args.iter().any(|(te, _)| matches!(te, TypeExpr::Resolved(n) if ours(n)))
					};
					if let Some((tn, _)) = (claimed.iter()).find(|(tn, args)| {
						!in_core && (blanket || foreign) && !covered(args) && !is_hook_trait(tn) && !ours(tn)
					}) {
						let msg = format!("`{} : {}` is an orphan claim", display_name(typ), display_name(tn));
						let home = if blanket { "a trait arg" } else { "the type" };
						return fail(msg, item.1, format!("claim it in the package of the trait or {home}"));
					}

					// a claim implies each supertrait its defaults cover
					let given = |m: &Spanned<Expr>| !matches!(&m.0, Expr::Fn(Func { body: [], .. }));
					for i in 0..claimed.len() {
						let Some((supers, def, _)) = traits.get(claimed[i].0.as_str()) else {
							continue;
						};

						let by = |m: &Spanned<Expr>| {
							given(m) || def.methods.iter().any(|d| given(d) && d.0.def_name() == m.0.def_name())
						};
						for sup in supers {
							let covered = |(_, t, _): &TraitItem| {
								t.fields.iter().all(|f| f.default.is_some()) && t.methods.iter().all(by)
							};
							if traits.get(sup.as_str()).is_some_and(covered) && claimed.iter().all(|(c, _)| c != sup) {
								claimed.push((sup.clone(), &[]));
							}
						}
					}

					let ext = claimed.is_empty() && (TypeCtx::builtin_type(typ) || !in_module(typ)) && !in_core;
					let claimed_traits =
						|| claimed.iter().filter_map(|(tn, args)| Some((traits.get(tn.as_str())?, *args)));
					let assoc = |t: &TraitDef, args| claim_assoc(fills, &t.fields, &trait_args(&t.type_params, args));
					let targs: Vec<_> = claimed_traits()
						.flat_map(|(t, args)| trait_args(&t.1.type_params, args))
						.chain(claimed_traits().flat_map(|(t, args)| assoc(t.1, args)))
						.collect();
					let mut bounds = type_params.clone();
					qualify_bounds(scope, &mut bounds);

					let generic_self = recv.is_some() || !type_params.is_empty();
					for (tn, args) in &claimed {
						self.world.claim_args.insert((typ.clone(), tn.clone()), args.to_vec());
						let assoc = traits.get(tn.as_str()).map_or(vec![], |t| assoc(t.1, args));
						if let Some(shape) = recv {
							self.world.fn_claims.push((tn.clone(), shape.clone(), bounds.clone()));
						} else if type_params.is_empty() {
							self.world.trait_impls.insert((typ.clone(), tn.clone()));
							let me = [("Self".to_string(), TypeExpr::Name(typ.clone()))];
							for (slot, te) in assoc {
								slot_defaults.push((format!("{typ}::{slot}"), subst(&te, &me)));
							}
						} else {
							for (slot, te) in assoc.into_iter().filter(|_| !blanket) {
								generics.aliases.insert(format!("{typ}::{slot}"), (type_params.clone(), te));
							}
							if let Some(p) = bounds.iter().find(|p| p.name == *typ) {
								if args.is_empty() && self.world.blankets.iter().any(|(_, (t, _))| t == tn) {
									return fail(format!("`{tn}` has two blanket claims"), item.1, "one per trait");
								}
								self.world.blankets.push((p.bound.clone(), (tn.clone(), args.to_vec())));
							} else {
								self.world.generic_claims.insert((typ.clone(), tn.clone()), bounds.clone());
							}
						}

						// generic fills
						if !is_hook_trait(tn) {
							// unfilled defaults
							let (tps, ms, home) = match traits.get(tn.as_str()) {
								Some((_, t, home)) => (&t.type_params[..], &t.methods[..], *home),
								None => (&[][..], &[][..], scope),
							};
							let decls: Vec<_> = trait_fns(ms).collect();
							let filled = |n: &str| {
								(fills.iter()).any(|f| matches!(&Expr::peel_meta(f).2.0, Expr::Fn(f) if f.name == n))
							};
							for d in ms {
								if matches!(&d.0, Expr::Fn(Func { name, body, type_params: mtp, .. })
									if !body.is_empty() && !filled(name) && (generic_self || !mtp.is_empty()))
								{
									let claim = Fills {
										decls: &decls,
										targs: &targs,
										recv: recv.as_ref(),
										default: true,
										..Fills::default()
									};
									let d = std::slice::from_ref(bind_trait_args(d, tps, args));
									self.register_fills(typ, &bounds, d, home, &mut others, claim)?;
								}
							}
							let open = |p: &TypeParam| args.iter().any(|(te, _)| mentions(te, &p.name));
							if generic_self || trait_fns(fills).flat_map(|f| &f.type_params).any(open) {
								continue;
							}
						}

						trait_bodies.push(TraitBody {
							span: item.1,
							typ,
							trait_name: tn.clone(),
							args,
							via: via.as_deref(),
							methods: fills,
							scope,
						});
					}

					let decls: Vec<_> = claimed_traits().flat_map(|(t, _)| trait_fns(&t.1.methods)).collect();
					let with_args = claimed_traits().filter(|(_, args)| !args.is_empty());
					let generic: Vec<_> = with_args.flat_map(|(t, _)| trait_fns(&t.1.methods)).collect();
					let claim = Fills {
						decls: &decls,
						generic: &generic,
						targs: &targs,
						ext,
						recv: recv.as_ref(),
						..Fills::default()
					};
					self.register_fills(typ, type_params, fills, scope, &mut others, claim)?;
				}
				Expr::Fn(Func { name: "main", body, ret, .. }) => {
					main_body = Some((if self.lib { &[] } else { body }, scope));
					main_ret = ret.as_deref();
				}
				Expr::Fn(func) if !func.type_params.is_empty() => {
					let mut type_params = func.type_params.clone();
					qualify_bounds(scope, &mut type_params);
					let sig = (func.params.clone(), func.params_tuple, func.ret.clone());
					let def = GenericFnDef::new(sig, func, type_params, &scope.module, item.1);
					self.world.generic_fns.insert(func.name.clone(), def);
				}
				Expr::Fn(func) => {
					let Func { name, params, ret, .. } = &**func;
					// `@test`
					if (self.annotations.get(name).into_iter().flatten())
						.filter(|_| !program.core_origin.contains(&scope.module))
						.any(|a| ann(a, role::TEST.path()).is_some())
					{
						if !self.include_tests {
							continue;
						}

						let fallible = matches!(
							ret,
							Some((TypeExpr::Generic("Option" | "Result", [TypeExpr::Tuple([]), ..]), _))
						);
						if !params.is_empty() || ret.is_some() && !fallible {
							let msg = format!("test `{name}` must be `fn()`");
							return fail(msg, item.1, "tests take no params and return nothing, `?()` or `!()`");
						}
					}

					if others.iter().any(|f| f.key == *name) {
						let msg = format!("duplicate fn `{}`", display_name(name));
						return fail(msg, item.1, "already defined");
					}

					let sig = (params.clone(), func.params_tuple, ret.clone());
					let fn_item = FnItem::new(name.clone(), scope, sig, (&func.body, item.1));
					others.push(FnItem { wheres: &func.wheres, ..fn_item })
				}
				Expr::Doc(_) => {}
				Expr::Bind {
					name,
					typ: Some((t, _)),
					value: Some((Expr::Foreign, _)),
					..
				} => {
					foreign_items.push((name.clone(), t.clone(), item.1, scope));
				}
				// statics
				Expr::Bind { mutable: true, name, typ, value }
					if has_main || !scope.module.is_empty() || fn_named.contains(name) =>
				{
					let init = value.as_ref().map(|v| (**v).clone());
					if script && scope.module.is_empty() {
						loose_refs.push(item);
					}
					static_items.push((name.clone(), typ.clone(), init, scope, item.1));
				}
				Expr::Bind { mutable: false, name, value: Some(_), .. }
					if (has_main || !scope.module.is_empty()) && self.consts.contains_key(name) => {}
				Expr::Bind {
					mutable: false,
					name,
					typ: None,
					value: Some(v),
				} => {
					if let Some(te) = TypeExpr::from_expr(&v.0) {
						soft_aliases.push((name.clone(), te));
						if has_main || !scope.module.is_empty() {
							continue;
						}
					}
					if has_main {
						return fail("cannot evaluate this at compile time", v.1, "not a const expression");
					}

					loose_refs.push(item);
				}
				_ => loose_refs.push(item),
			}
		}

		let mut aliases: HashMap<String, TypeExpr> =
			alias_items.iter().map(|(name, te)| (name.to_string(), te.clone())).collect();
		aliases.extend(soft_aliases);
		for (name, te) in slot_defaults {
			aliases.entry(name).or_insert(te);
		}
		for (name, te) in &mut aliases {
			if let TypeExpr::TupleStruct(n, _) = te {
				n.clone_from(name);
			}
		}

		// name-only registry
		let enums: RefCell<HashMap<String, Vec<VariantInfo>>> =
			RefCell::new(enum_items.iter().map(|(name, ..)| (name.to_string(), Vec::new())).collect());

		let (const_map, const_anns) = (self.consts.clone(), self.annotations.clone());
		let binds: HashMap<String, Spanned<TypeExpr>> = (program.items())
			.filter_map(|(_, (e, span))| match e {
				Expr::Bind { name, typ, value, .. } => {
					let te = typ
						.as_deref()
						.cloned()
						.or_else(|| Some((TypeExpr::Infer(value.clone()?), *span)))?;
					Some((name.clone(), te))
				}
				_ => None,
			})
			.collect();
		let stage0 = RefCell::new(stage0);
		let consts = Consts {
			map: &const_map,
			anns: &const_anns,
			binds: &binds,
			comp: Some((&program, &stage0)),
		};

		let no_structs = HashMap::new();
		let proto = TypeCtx::new(&no_structs, &enums, &aliases, &generics, &traits).with_consts(consts);
		let build_enum = |types: TypeCtx, &(name, backing, variants): &EnumItem| {
			let types = types.with_scope(scope_of(name));
			let mut vs = build_variants(variants, types)?;
			if let Some(bt) = backing {
				apply_backing(bt, &mut vs, variants, types)?;
			}
			enums.borrow_mut().insert(name.to_string(), vs);
			Ok::<_, Diagnostic>(())
		};
		// payload-free enums first, for ABI stability
		let (plain, boxed): (Vec<_>, Vec<_>) =
			enum_items.iter().partition(|(.., vs)| vs.iter().all(|v| v.payload.is_empty()));
		plain.into_iter().try_for_each(|e| build_enum(proto, e))?;

		let mut structs: HashMap<String, Vec<FieldDef>> = HashMap::new();
		let mut pending = struct_items.clone();
		let mut placeholders: HashSet<String> = HashSet::new();
		let field = |types: &TypeCtx, p: &Param| {
			let f = types.field(p)?;
			if matches!(f.typ, Typ::Ref(_)) && p.default.is_none() {
				let msg = "a reference field must be optional (`?^T`) or have a default";
				return fail(msg, p.span, "no zero value for `^T`");
			}
			Ok(f)
		};

		while !pending.is_empty() {
			let (mut done, mut errs) = (vec![], vec![]);
			pending.retain(|(name, fields)| {
				let types = proto.with_structs(&structs).with_scope(scope_of(name));

				let resolve = || {
					let mut fs: Vec<FieldDef> = fields.iter().map(|p| field(&types, p)).collect::<Result<_, _>>()?;
					if is_c_struct(&self.annotations, name) {
						for f in fs.iter_mut().filter(|f| matches!(f.typ, Typ::Fn(..))) {
							f.typ = Typ::Annotated(vec![role::C.path().into()], Box::new(f.typ.clone()));
						}
					}

					let guarded = |t: &Typ| ref_guarded(t, &placeholders, Some(&enums.borrow()));
					if let Some((p, _)) = fields.iter().zip(&fs).find(|(_, f)| !guarded(&f.typ)) {
						// `^` goes before each part that holds the struct inline
						let mut fix = p.typ.clone();
						fix.walk_mut(&mut |t| {
							if types.resolve(t, p.span).is_ok_and(|r| !guarded(&r)) {
								*t = TypeExpr::Ref(Box::new(t.clone()));
							}
						});

						let msg = format!("recursive field `{}` has infinite size", p.name);
						return fail(msg, p.span, format!("use `{}`", types.resolve(&fix, p.span)?));
					}

					Ok(fs)
				};

				match resolve() {
					Ok(fs) => {
						done.push((name.to_string(), fs));
						false
					}
					Err(e) => {
						errs.push((fields.iter().any(|p| field(&types, p).is_err()), e));
						true
					}
				}
			});

			if done.is_empty() {
				// allow macro-built types
				if !placeholders.is_empty() && self.stage0 {
					break;
				}

				if !placeholders.is_empty() {
					return Err(errs.into_iter().max_by_key(|(unresolved, _)| *unresolved).unwrap().1);
				}

				placeholders.extend(pending.iter().map(|(n, _)| n.to_string()));
				structs.extend(placeholders.iter().map(|n| (n.clone(), vec![])));
			}
			structs.extend(done);
		}

		// stage0 placeholders for types macros haven't built yet
		let unbuilt: HashSet<String> = pending.iter().map(|(n, _)| n.to_string()).collect();

		let base = proto.with_structs(&structs);
		base.check_annotations(scope_of)?;
		base.check_c_structs()?;
		for (key, (te, sp)) in &program.const_types {
			let owner = key.rsplit_once("::").map_or(key.as_str(), |(t, _)| t);
			let want = base.with_scope(scope_of(owner)).resolve(te, *sp)?;
			let msg = || format!("`{key}` must be a `{want}` literal");
			let lit = typed_lit(base, self.consts[key].clone(), &want, msg)?;
			self.consts.insert(key.clone(), lit);
		}

		// implicit traits
		for (tn, anns) in &self.annotations {
			if !traits.contains_key(tn.as_str()) || !anns.iter().any(|a| ann(a, role::IMPLICIT.path()).is_some()) {
				continue;
			}

			for typ in structs.keys() {
				let pair = (typ.clone(), tn.clone());
				if self.world.trait_impls.contains(&pair) {
					continue;
				}

				let mark = others.len();
				let body = TraitBody {
					span: Span::default(),
					typ,
					trait_name: tn.clone(),
					args: &[],
					via: None,
					methods: &[],
					scope: scope_of(typ),
				};
				match check_impls(vec![body], &self.world, base, &mut others, &mut self.consts) {
					Ok(()) => {
						self.world.trait_impls.insert(pair);
					}
					Err(_) => others.truncate(mark),
				}
			}
		}

		for b in &trait_bodies {
			let resolve = |args: &[Spanned<TypeExpr>]| {
				args.iter()
					.map(|(te, sp)| base.with_scope(b.scope).resolve(te, *sp).ok())
					.collect::<Vec<_>>()
			};

			if let Some(bound) = (self.world.blankets.iter())
				.filter(|(_, (tn, args))| *tn == b.trait_name && resolve(args) == resolve(b.args))
				.filter_map(|(bound, _)| bound.as_ref())
				.find(|bound| self.world.trait_impls.contains(&(b.typ.to_string(), bound.to_string())))
			{
				let msg = format!("`{}` claims `{}` twice", b.typ, b.trait_name);
				return fail(msg, b.span, format!("the blanket over `{bound}` covers it"));
			}
		}

		for b in trait_bodies.iter().filter(|b| b.trait_name == "Copy") {
			let drops = (b.typ.to_string(), "Drop".to_string());
			if self.world.trait_impls.contains(&drops) || self.world.generic_claims.contains_key(&drops) {
				continue;
			}
			let msg = format!("`{}` claims `Copy` without `Drop`, so nothing runs the hook", b.typ);
			return fail(msg, b.span, "claim `Drop` too");
		}

		let promoted = promote_embeds(base, &mut self.world, &trait_bodies, scope_of);
		trait_bodies.extend(promoted);

		// generic claims
		for b in trait_bodies.iter().filter(|b| !b.args.is_empty()) {
			let inst = base.with_scope(b.scope).trait_key(&b.trait_name, b.args, b.span)?;
			self.world.trait_impls.insert((b.typ.to_string(), inst));
		}

		check_impls(trait_bodies, &self.world, base, &mut others, &mut self.consts)?;

		let claimed = base.with_world(&self.world);
		boxed.into_iter().try_for_each(|e| build_enum(claimed, e))?;

		// recheck fields whose variants were eagerly resolved on trust and good vibes
		for (name, fields) in struct_items.iter().filter(|(name, _)| !unbuilt.contains(*name)) {
			let types = base.with_scope(scope_of(name));
			fields.iter().try_for_each(|p| types.resolve(&p.typ, p.span).map(drop))?;
		}

		// an extension can't hide the type's own members
		for (k, exts) in &self.world.extensions {
			let (t, n) = k.rsplit_once('.').unwrap_or_default();
			let builtin: &[&str] = match t {
				"string" | "array" => &["len", "ptr"],
				"map" => &["len", "keys", "values"],
				"Ast" => AST_FIELDS,
				_ => &[],
			};
			if builtin.contains(&n)
				|| TypeCtx::builtin_type(t) && matches!(n, "str" | "repr" | "fmt" | "debug")
				|| structs.get(t).is_some_and(|fs| fs.iter().any(|f| f.name == n))
				|| self.world.generic_fns.contains_key(k)
				|| others.iter().any(|f| f.key.split('#').next() == Some(k))
			{
				let msg = format!("extension `{n}` clashes with `{}`'s own `{n}`", display_name(t));
				return fail(msg, exts[0].2, "already a member");
			}
		}

		// hoist fns
		for item in &others {
			let self_type = item.key.rsplit_once('.').map(|(t, _)| t);
			let types = base.with_self(self_type).with_scope(item.scope);
			let (resolved, ret) = types.with_world(&self.world).resolve_params_ret(&item.params, &item.ret)?;
			let ret = ret.map_or_else(Typ::unit, |(typ, _)| typ);

			// skip fns over unbuilt types because any layout is a guess
			if !resolved
				.iter()
				.map(|(_, t, _)| t)
				.chain([&ret])
				.all(|t| ref_guarded(t, &unbuilt, None))
			{
				continue;
			}

			let params: Vec<FnParam> = (item.params.iter().zip(&resolved))
				.map(|(p, (_, t, _))| FnParam::of(p, t.clone()))
				.collect();
			let access: Vec<Access> = item.params.iter().map(|p| p.access).collect();
			check_params(&item.key, &item.params)?;
			// `@export`
			let anns = self.annotations.get(&item.key);
			let ann_span = |target| anns.into_iter().flatten().find_map(|a| Some((ann(a, target)?, a.1)));
			let is_unsafe = ann_span("unsafe").is_some();
			let pure = ann_span(role::PURE.path()).map(|(_, s)| s);
			if let Some(span) = pure
				&& access.contains(&Access::Mut)
			{
				let msg = "a `@pure` fn can't take `mut` params";
				return fail(msg, span, "mutation is a side effect");
			}
			if let Some((_, span)) = ann_span(role::C.path()) {
				let msg = "`@c` marks a C layout, not a fn";
				return fail(msg, span, "drop it, or `@export` the fn for a C symbol");
			}
			if let Some((fields, span)) = ann_span(role::EXPORT.path()) {
				check_c_sig(types, &item.key, &params, &ret, span)?;
				let sym = match fields.first() {
					Some((_, (Expr::String(s), _))) if !s.is_empty() => s.clone(),
					_ => display_name(&item.key).replace('.', "_"),
				};
				self.exports.insert(item.key.clone(), sym);
			}
			let (sym, linkage) = self.symbol(&item.key);
			// context-less fns
			let foreign = self.exports.contains_key(&item.key) || self.out.roots.contains(&item.key);
			let ctx = anns.into_iter().flatten().find_map(|a| ctx_ann(item.scope, a));
			let ctx = ctx.unwrap_or(Some(CONTEXT.into())).filter(|_| !foreign);
			let mut sig = self.declare_fn((&sym, linkage, foreign), params, access, ret, ctx, types);
			sig.unsafe_call = is_unsafe;
			sig.pure = pure.is_some();
			sig.default = item.default;
			sig.span = item.span;
			sig.wheres = (item.wheres.iter())
				.map(|pred| types.where_pred(pred, item.span))
				.collect::<Result<_, Diagnostic>>()?;
			self.world.funcs.insert(item.key.clone(), sig);
		}

		// flag kept params until none changes
		let (mut changed, funcs) = (true, &mut self.world.funcs);
		while std::mem::take(&mut changed) {
			for item in &others {
				for (i, p) in item.params.iter().enumerate() {
					let kept = funcs.get(&item.key).map(|sig| &sig.params[i]).is_some_and(|param| {
						!param.escapes && escapes(&p.name, &param.typ, item.body, funcs, item.scope)
					});
					if kept {
						funcs.get_mut(&item.key).expect("a hoisted fn").params[i].escapes = true;
						changed = true;
					}
				}
			}
		}

		for (name, fn_type, span, scope) in &foreign_items {
			let (span, scope) = (*span, *scope);
			let TypeExpr::Fn(param_types, ret) = fn_type else {
				unreachable!("loader validated foreign fn type")
			};
			let types = base.with_scope(scope);
			let params: Vec<FnParam> = param_types
				.iter()
				.map(|(n, _, t)| {
					Ok(FnParam {
						name: n.clone(),
						variadic: matches!(t, TypeExpr::Variadic(_)),
						..FnParam::new(types.param(t, span)?)
					})
				})
				.collect::<Result<_, Diagnostic>>()?;

			let access: Vec<Access> = param_types.iter().map(|(_, a, _)| *a).collect();
			let ret = types.resolve(ret, span)?;
			let mut bare = display_name(name).to_string();
			let mut unloaded = *self.module.isa().triple() != Triple::host();

			// `@link`
			let link = role::LINK.path();
			for a in self.annotations.get(name).into_iter().flatten() {
				let Some(fields) = ann(a, link) else { continue };

				let mut lib = None;
				for (label, (v, _)) in fields {
					match (label.as_deref(), v) {
						(Some("name"), Expr::String(s)) => bare = s.clone(),
						(None, Expr::String(s)) => lib = Some(s),
						_ => {}
					}
				}
				let Some(lib) = lib else { continue };

				// search the declaring file's dir, then each root
				let explicit = lib.contains(MAIN_SEPARATOR) || lib.contains(DLL_SUFFIX);
				let file = if explicit {
					lib.clone()
				} else {
					format!("{DLL_PREFIX}{lib}{DLL_SUFFIX}")
				};

				let here = Path::new(program.map.locate_span(span.into_range()).0).parent();
				let dirs = here.into_iter().chain(program.roots.iter().map(|r| r.as_path()));
				let files = [&file, &format!("lib{lib}.a")];
				let found = dirs.flat_map(|d| files.map(|f| d.join(f))).find(|p| p.is_file());
				let lib = match found.or_else(|| explicit.then(|| lib.into())) {
					Some(path) => match std::fs::canonicalize(path) {
						Ok(path) => path.to_string_lossy().into_owned(),
						Err(e) => return fail(format!("cannot open library `{lib}`: {e}"), a.1, "no such file"),
					},
					None => lib.clone(),
				};

				if lib.ends_with(".a") && !self.aot && !self.stage0 {
					return fail(format!("`{lib}` needs `oi build`"), a.1, "cannot load a static library");
				}

				unloaded |= lib.ends_with(".a");
				if !self.link_libs.contains(&lib) {
					if !unloaded && !load_library(&lib) {
						return fail(format!("unknown library `{lib}`"), a.1, "dlopen failed");
					}
					self.link_libs.push(lib);
				}
			}

			let bare = bare.as_str();
			if !unloaded && !process_symbol_exists(bare) {
				let msg = format!("unknown foreign symbol `{bare}`");
				return fail(msg, span, "no such symbol");
			}

			for p in &params {
				if let Typ::Fn(ps, r) = &p.typ {
					check_c_sig(types, bare, ps, r, span)?;
				}
			}

			let sig = self.declare_fn((bare, Linkage::Import, true), params, access, ret, None, types);
			self.world.funcs.insert(name.clone(), sig);
		}

		// lower bodies
		others.retain(|item| self.world.funcs.contains_key(&item.key));
		let mut unlowered: HashMap<FuncId, usize> = others
			.iter()
			.enumerate()
			.map(|(i, item)| (self.world.funcs[&item.key].id, i))
			.filter(|(id, _)| !self.defined.contains(id))
			.collect();
		let checked = |item: &&FnItem| self.check && !self.world.core_origin.contains(&item.scope.module);
		self.out.wanted.extend(
			(self.exports.keys())
				.filter(|_| !self.stage0)
				.chain(self.out.roots.iter())
				.chain(others.iter().filter(checked).map(|item| &item.key))
				.filter_map(|key| self.world.funcs.get(key).map(|sig| sig.id)),
		);

		// one zeroed cell per static
		for (name, annot, init, scope, span) in static_items {
			let (types, script) = (base.with_scope(scope), script && scope.module.is_empty());
			let funcs = &self.world.funcs;
			let typ = match (&annot, &init) {
				(Some((t, s)), _) => types.resolve(t, *s)?,
				(None, Some((Expr::Call { name, .. }, _))) if let Some(sig) = funcs.get(&scope.qualify_name(name)) => {
					sig.ret.clone()
				}
				(None, Some(init)) => match static_typ(&init.0, &types, span) {
					Err(_) if script => continue,
					typ => typ?,
				},
				(None, None) => {
					let msg = format!("static `{}` needs a type annotation", display_name(&name));
					return fail(msg, span, "cannot infer a type without an initializer");
				}
			};

			if script && self.world.statics.contains_key(&name) {
				continue;
			}

			let sym = oi_symbol(&format!("static_{name}"));
			self.module
				.declare_data(&sym, Linkage::Local, true, false)
				.expect("declare static");
			define_data(&mut self.module, &sym, vec![0; 8]);
			self.world.statics.insert(name.clone(), (sym, typ));

			if !script {
				self.static_inits.push((name, span, init));
			}
		}

		// gather loose top-level statements
		let loose: Vec<Spanned<Expr>>;
		let (entry, scope): (&[Spanned<Expr>], _) = match main_body {
			Some((body, scope)) => {
				if let Some(first) = loose_refs.first() {
					return Err(Diagnostic::new(
						"top-level statements are not allowed alongside `fn main`",
						first.1.into_range(),
					)
					.with_label("move this inside a function")
					.with_note("`fn main` is the entrypoint, so loose statements have nowhere to run"));
				}
				(body, scope)
			}
			None => {
				loose = loose_refs.into_iter().cloned().collect();
				let first = loose.first().map_or_else(Span::default, |e| e.1);
				(&loose, scopes["main"].at(first))
			}
		};

		let types = base.with_scope(scope);
		let ret = match main_ret {
			Some((te, span)) => Some((types.resolve(te, *span)?, *span)),
			None => None,
		};
		if let Some((typ, span)) = &ret
			&& !types.fallible(typ)
		{
			let msg = format!("`main` cannot return `{typ}`");
			return fail(msg, *span, "`main` returns nothing, `!` or `?`");
		}

		let typ = self.translate(
			FnDef {
				params_tuple: true,
				body: entry,
				is_main: true,
				script: main_body.is_none(),
				ret,
				..FnDef::default()
			},
			types,
		)?;

		self.out.entries += 1;
		let entry_id = self.finish_fn(&format!("oi_main#{}", self.out.entries));
		self.compile_entry(entry_id, typ, types);

		let id = self.finish_fn(&format!("__oi_main#{}", self.out.entries));

		let mut render = HashMap::new();
		loop {
			// define the vtables code references, and their `str` wrappers
			let claims = std::mem::take(&mut self.out.vtables);
			self.world.funcs.extend(self.out.claim_slots.drain());

			for (name, _) in claims.clone() {
				if render.contains_key(&name) {
					continue;
				}

				let styp = base.named(&name, Span::default())?;
				let cell = styp.slots().is_none();
				let recv = if cell { Typ::ISize } else { styp.clone() };
				let param = [("self".into(), recv, Access::Read)];
				let def = FnDef { params: &param, ..FnDef::default() };

				let (mut trans, block) = self.translator(&def, base);
				let mut val = trans.b.block_params(block)[0];
				if cell {
					val = trans.b.ins().load(cl_type(&styp, trans.int), MemFlagsData::new(), val, 0);
				}

				let s = trans.derived_str(val, &styp, false);
				trans.emit_return(s, Typ::Str, Span::default())?;
				trans.b.finalize(trans.module.target_config());
				render.insert(name.clone(), self.finish_fn(&oi_symbol(&format!("{name}#str"))));
			}

			for (typ, tn) in claims {
				if is_hook_trait(&tn) {
					continue;
				}

				let ((_, def, home), sub) = base.trait_instance(&tn);
				if sub.is_empty() && def.type_params.iter().any(|p| p.default.is_none()) {
					continue;
				}

				// an instance picks the claim whose sig fits
				let types = base.with_type_params(&sub).with_scope(home);
				let funcs = &self.world.funcs;
				let fill = |Func { name, params, ret, .. }: &Func| {
					let key = format!("{typ}.{name}");
					if !has_slot(&def.methods, name) {
						return Some(None);
					}
					if sub.is_empty() {
						return funcs.contains_key(&key).then_some(Some(key));
					}

					let ret = ret.as_ref().map_or(Ok(Typ::unit()), |(te, sp)| types.resolve(te, *sp));
					let want = (params.iter().skip(1).map(|p| types.param(&p.typ, p.span)).chain([ret]))
						.collect::<Result<Vec<_>, _>>()
						.ok()?;
					let fits =
						|s: &FnSig| s.params.iter().skip(1).map(|p| access_peel(&p.typ)).chain([&s.ret]).eq(&want);
					(funcs.iter().find(|(k, s)| k.split('#').next() == Some(&key) && fits(s)))
						.map(|(k, _)| Some(k.clone()))
				};

				let Some(methods) = trait_fns(&def.methods).map(fill).collect::<Option<Vec<_>>>() else {
					continue;
				};

				let mut bytes = vec![0u8; (methods.len() + def.fields.len() + 1) * 8];
				let mut const_slots = Vec::new();
				// associated types have no runtime slot, so they leave a hole
				for (i, tf) in def.fields.iter().enumerate().filter(|(_, tf)| !is_assoc_type(tf)) {
					let at = (methods.len() + i) * 8;
					match field_slot(&base, &typ, &tf.name) {
						Some((enc, _)) => bytes[at..at + 8].copy_from_slice(&enc.to_le_bytes()),
						None => {
							let want = base.resolve(&tf.typ, tf.span)?;
							let (mut lit, span) = self.consts[&format!("{typ}::{}", tf.name)].clone();

							if matches!(lit, Expr::StructLit { .. }) {
								return fail("struct trait consts can't be read through `dyn` yet", span, "a struct");
							}

							if let Expr::Cast { args: [(Expr::Atom(a), _)], .. } = &lit {
								lit = Expr::Int(base.unit_disc(&want, a).expect("checked against the trait").into());
							}
							let sym = oi_symbol(&format!("const_{typ}_{tn}_{}", tf.name));
							const_slots.push((at, self.const_cell(&sym, &lit, &want)));
						}
					}
				}

				let mut desc = DataDescription::new();
				desc.define(bytes.into_boxed_slice());
				for (off, cell) in const_slots {
					let gv = self.module.declare_data_in_data(cell, &mut desc);
					desc.write_data_addr(off as u32, gv, 2);
				}

				let cell = base.named(&typ, Span::default())?.slots().is_none();
				for (i, (key, Func { ret, .. })) in methods.iter().zip(trait_fns(&def.methods)).enumerate() {
					let Some(key) = key else { continue };
					let sig = &self.world.funcs[key];
					self.out.wanted.push(sig.id);

					let name = format!("{typ}_{tn}#{i}");
					let spread = base.spread_words(base.ret_pack(&sig.ret).as_ref().unwrap_or(&sig.ret));
					let bare = matches!(ret, Some((TypeExpr::Name("Self"), _)));
					let elems = matches!(ret, Some((TypeExpr::Array(TypeExpr::Name("Self")), _)));
					let id = match cell && sig.access[0] != Access::Mut {
						true => self.cell_thunk(sig.id, &name),
						false if elems || spread.is_some() && (bare || self_option(ret)) => {
							self.rebox_thunk(key, &name, base)
						}
						false => sig.id,
					};

					let fref = self.module.declare_func_in_data(id, &mut desc);
					desc.write_function_addr((i * 8) as u32, fref);
				}

				let fref = self.module.declare_func_in_data(render[typ.as_str()], &mut desc);
				desc.write_function_addr(((methods.len() + def.fields.len()) * 8) as u32, fref);

				let sym = oi_symbol(&format!("vtable_{typ}_{tn}"));
				let id = self
					.module
					.declare_data(&sym, Linkage::Local, false, false)
					.expect("declare vtable");
				define_once(&mut self.module, id, &desc);
			}

			while let Some(id) = self.out.wanted.pop() {
				let Some(i) = unlowered.remove(&id) else { continue };

				let item = &others[i];
				let self_type = item.key.rsplit_once('.').map(|(t, _)| t);
				let types = base.with_self(self_type).with_scope(item.scope);
				let sig = &self.world.funcs[&item.key];
				let mut body = std::borrow::Cow::Borrowed(item.body);

				if let Some(typ) = self_type.filter(|_| item.default) {
					let me = HashMap::from([("Self".to_string(), base.named(typ, Span::default())?)]);
					let module = Some(item.scope.module.as_str()).filter(|m| !m.is_empty()).unwrap_or("main");
					comp::instantiate(
						body.to_mut(),
						&types.with_type_params(&me).with_world(&self.world),
						module,
						&self.consts,
					)?;
				}

				let def = FnDef {
					params_tuple: item.params_tuple,
					body: &body,
					self_type,
					default: item.default,
					foreign: sig.foreign,
					ret: item.ret.is_none().then(|| (sig.ret.clone(), Span::default())),
					ctx: sig.ctx.clone(),
					pure: sig.pure,
					ctxless: (self.annotations.get(&item.key).into_iter().flatten())
						.find(|a| ctx_ann(item.scope, a) == Some(None))
						.map(|a| a.1),
					is_test: item.key == TEST_RUNNER,
					root_ctx: self.out.roots.contains(&item.key),
					..FnDef::default()
				};
				let sym = self.symbol(&item.key).0;
				self.out.lowering.clone_from(&sym);
				self.lower_fn(&sym, sig.id, (&item.params, &item.ret), def, types)?;
			}

			let Some((sym, mut def, mut subst)) = self.out.pending.pop().or_else(|| self.compile_printers(types))
			else {
				if self.out.wanted.is_empty() && self.out.vtables.is_empty() {
					break;
				}
				continue;
			};

			let module = if def.module.is_empty() { "main" } else { &def.module };
			let home = scopes[module].at(def.span);
			let types = base.with_type_params(&subst).with_scope(home);
			let me = (def.self_typ.as_ref()).map(|te| types.resolve(te, def.span)).transpose()?;
			let self_key = me.as_ref().map(Typ::key);
			subst.extend(me.map(|t| ("Self".to_string(), t)));

			let types = base.with_type_params(&subst).with_scope(home);
			let bound = comp::instantiate(&mut def.body, &types.with_world(&self.world), module, &self.consts)?;
			subst.extend(bound);

			let types = base.with_type_params(&subst).with_scope(home);
			let sig = self.out.mono[&sym].clone();
			self.out.lowering.clone_from(&sym);

			let fn_def = FnDef {
				self_type: self_key.as_deref(),
				params_tuple: def.params_tuple,
				body: &def.body,
				captures: &def.captures,
				ctxless: sig.ctx.is_none().then(|| def.body.first().map_or(Span::default(), |s| s.1)),
				self_fn: def.self_name.as_deref().map(|n| (n, &sig)),
				foreign: sig.foreign,
				ret: def.ret.is_none().then(|| (sig.ret.clone(), Span::default())),
				ctx: sig.ctx.clone(),
				pure: sig.pure,
				root_ctx: self.out.roots.contains(&sym),
				default: def.default,
				..FnDef::default()
			};
			self.lower_fn(&sym, sig.id, (&def.params, &def.ret), fn_def, types)?;
		}

		while let Some((&id, _)) = self.queued.first_key_value() {
			self.define_queued(id);
		}

		self.out.unreached = unlowered.into_keys().collect();
		self.out.instances = generics.instance_args.take();

		Ok(match self.include_tests {
			true => self.world.funcs[TEST_RUNNER].id,
			false => id,
		})
	}

	// Lower a hoisted fn.
	fn lower_fn(
		&mut self,
		sym: &str,
		id: FuncId,
		(decls, ret): (&[Param], &TypeSlot),
		def: FnDef,
		types: TypeCtx,
	) -> Result<(), Diagnostic> {
		let (params, ret) = types.resolve_params_ret(decls, ret)?;
		let def = FnDef {
			params: &params,
			decls,
			ret: ret.or(def.ret),
			..def
		};

		if def.foreign {
			self.ctx.func.signature = self.module.declarations().get_function_decl(id).signature.clone();
		}
		self.translate(def, types)?;
		self.finish_fn(sym);
		Ok(())
	}

	fn compile_entry(&mut self, entry: FuncId, typ: Typ, types: TypeCtx) {
		let (mut trans, _) = self.translator(&FnDef::default(), types);

		let callee = trans.module.declare_func_in_func(entry, trans.b.func);
		let call = trans.b.ins().call(callee, &[]);
		if let Some(val) = trans.b.inst_results(call).first().copied() {
			trans.emit_fail(val, &typ);
		}
		trans.b.ins().return_(&[]);
		trans.b.finalize(trans.module.target_config());
	}

	// Queued printer bodies, and whatever they queued in turn.
	fn compile_printers(&mut self, types: TypeCtx) -> Option<Pending> {
		while let Some((sym, typ)) = self.out.env_drops.pop() {
			let params = [(String::new(), Typ::ISize, Access::Read)];
			let def = FnDef { params: &params, ..FnDef::default() };
			let (mut trans, block) = self.translator(&def, types);
			let env = trans.b.block_params(block)[0];

			if sym.ends_with("#unshare") {
				trans.unshare(env, &typ);
			} else if sym.ends_with("#hash") || sym.ends_with("#eq") {
				trans.key_hook(env, &typ, sym.ends_with("#hash"));
			} else {
				trans.release_box(env, &typ, sym.ends_with("#copy"));
			}

			trans.b.ins().return_(&[]);
			trans.b.finalize(trans.module.target_config());
			self.finish_fn(&sym);
		}

		while let Some(i) = (self.out.printers.iter().rposition(|p| !matches!(p.1, Typ::Any | Typ::TypeId))).or(self
			.out
			.printers
			.len()
			.checked_sub(1))
		{
			// the `any` printer waits for every fn that might coerce a new type
			let settled = self.out.wanted.is_empty() && self.out.vtables.is_empty();
			if matches!(self.out.printers[i].1, Typ::Any | Typ::TypeId) && !settled {
				return self.out.pending.pop();
			}

			let (sym, typ, quote, sink) = self.out.printers.remove(i);
			let params = [(String::new(), typ.clone(), Access::Read)];
			let def = FnDef { params: &params, ..FnDef::default() };
			let (mut trans, block) = self.translator(&def, types);
			let val = trans.b.block_params(block)[0];
			trans.emit_variant(&typ, val, quote, sink);
			trans.b.ins().return_(&[]);
			trans.b.finalize(trans.module.target_config());

			if self.dispatch(&sym, &typ) {
				self.out.anys.push((sym, typ, quote, sink));
			}
		}

		// once every type coerced into `any` is known
		let sym = oi_symbol("eq_any");

		// a repl refreshes its cell every line
		let stale =
			self.out.cells.contains_key(&sym) && self.module.get_name(&format!("{sym}#{}", self.out.entries)).is_none();
		let declared = self.module.declarations().get_name(&sym);
		if stale || matches!(declared, Some(FuncOrDataId::Func(id)) if !self.defined.contains(&id)) {
			self.out.eqs.push((sym, Typ::Any));
		}

		while let Some((sym, typ)) = self.out.eqs.pop() {
			let params = vec![(String::new(), typ.clone(), Access::Read); 2];
			let def = FnDef { params: &params, ..FnDef::default() };
			let (mut trans, block) = self.translator(&def, types);
			trans.b.func.signature.returns.push(AbiParam::new(types::I8));

			let [a, b]: [Value; 2] = trans.b.block_params(block).try_into().unwrap();
			let eq = trans.emit_eq_body(a, b, &typ);
			trans.b.ins().return_(&[eq]);
			trans.b.finalize(trans.module.target_config());

			self.dispatch(&sym, &typ);
		}

		self.out.pending.pop()
	}

	// Finishes a fn, or in a repl a fresh `any` dispatch that `sym` jumps to through a leaked cell.
	fn dispatch(&mut self, sym: &str, typ: &Typ) -> bool {
		if !matches!(typ, Typ::Any | Typ::TypeId) || self.out.repl.is_none() {
			self.finish_fn(sym);
			return false;
		}

		let sig = self.ctx.func.signature.clone();
		let target = self.finish_fn(&format!("{sym}#{}", self.out.entries));
		let cell = *self
			.out
			.cells
			.entry(sym.into())
			.or_insert_with(|| Box::into_raw(Box::new(0i64)) as i64);
		self.out.retargets.push((cell, target));

		self.ctx.func.signature = sig.clone();
		let ptr = self.module.target_config().pointer_type();
		let mut b = FunctionBuilder::new(&mut self.ctx.func, &mut self.builder_ctx);
		let block = b.create_block();
		b.append_block_params_for_function_params(block);
		b.switch_to_block(block);
		b.seal_block(block);

		let args = b.block_params(block).to_vec();
		let addr = b.ins().iconst(ptr, cell);
		let callee = b.ins().load(ptr, MemFlagsData::trusted(), addr, 0);
		let sig = b.import_signature(sig);
		let call = b.ins().call_indirect(sig, callee, &args);
		let rets = b.inst_results(call).to_vec();
		b.ins().return_(&rets);
		b.finalize(self.module.target_config());
		self.finish_fn(sym);

		true
	}

	// A fn's object symbol, an import until lowering defines it.
	fn symbol(&self, key: &str) -> (String, Linkage) {
		match self.exports.get(key) {
			Some(sym) => (sym.clone(), Linkage::Export),
			None => (oi_symbol(key), Linkage::Import),
		}
	}

	// Declare a hoisted fn's signature ahead of its body.
	fn declare_fn(
		&mut self,
		(symbol, linkage, foreign): (&str, Linkage, bool),
		params: Vec<FnParam>,
		access: Vec<Access>,
		ret: Typ,
		ctx: Option<String>,
		types: TypeCtx,
	) -> FnSig {
		let int = self.module.target_config().pointer_type();
		let mut sig = self.module.make_signature();
		let typed = params.iter().zip(&access).map(|(p, a)| (&p.typ, *a));
		if foreign {
			let arch = self.module.isa().triple().architecture;
			c_abi_sig(&mut sig, typed, &ret, &types, arch, int);
		} else {
			sig.params.extend(abi_params(typed, ctx.is_some() as usize, int));
			sig.returns.extend(abi_returns(&ret, &types, int));
		}
		let id = self.module.declare_function(symbol, linkage, &sig).expect("declare function");
		FnSig {
			id,
			params,
			access,
			ret,
			foreign,
			ctx,
			unsafe_call: linkage == Linkage::Import,
			pure: false,
			default: false,
			span: Span::default(),
			wheres: vec![],
		}
	}

	// Dump `self.ctx.func`'s IR to stderr, then panic! at the disco.
	fn die(&self, err: impl std::fmt::Debug) -> ! {
		eprintln!("{}", self.ctx.func.display());
		panic!("define function: {err:?}");
	}

	// Define a queued fn.
	fn define_queued(&mut self, id: FuncId) {
		let Some(func) = self.queued.remove(&id) else { return };
		inline::callees(&func).for_each(|callee| self.define_queued(callee));
		self.ctx.func = func;
		self.define_function(id);
	}

	// Commit a fn's body from `self.ctx` and clear it.
	fn define_function(&mut self, id: FuncId) {
		inline::inline(&mut self.ctx, &mut self.inlinable, id);
		if self.emit_clif {
			eprintln!("{}", self.ctx.func.display());
		}
		let defined = match &mut self.cache {
			None => self.module.define_function(id, &mut self.ctx),
			Some(store) => match self.ctx.compile_with_cache(self.module.isa(), store, &mut Default::default()) {
				Err(e) => Err(e.into()),
				Ok(_) => {
					let code = self.ctx.compiled_code().expect("just compiled");
					let relocs = code.buffer.relocs().iter();
					let relocs: Vec<_> = relocs.map(|r| ModuleReloc::from_mach_reloc(r, &self.ctx.func, id)).collect();
					let (align, bytes) = (code.buffer.min_alignment as u64, code.code_buffer());
					self.module.define_function_bytes(id, align, bytes, &relocs)
				}
			},
		};
		if let Err(e) = defined {
			self.die(e);
		}
		self.module.clear_context(&mut self.ctx);
	}

	// Load the receiver out of its cell, then call `target`.
	fn cell_thunk(&mut self, target: FuncId, name: &str) -> FuncId {
		let int = self.module.target_config().pointer_type();
		self.ctx.func.signature = self.module.declarations().get_function_decl(target).signature.clone();
		let recv = std::mem::replace(&mut self.ctx.func.signature.params[0], AbiParam::new(int)).value_type;
		let mut b = FunctionBuilder::new(&mut self.ctx.func, &mut self.builder_ctx);
		let block = b.create_block();
		b.append_block_params_for_function_params(block);
		b.switch_to_block(block);
		b.seal_block(block);
		let mut args = b.block_params(block).to_vec();
		args[0] = b.ins().load(recv, MemFlagsData::new(), args[0], 0);
		let callee = self.module.declare_func_in_func(target, b.func);
		let call = b.ins().call(callee, &args);
		let rets = b.inst_results(call).to_vec();
		b.ins().return_(&rets);
		b.finalize(self.module.target_config());
		self.finish_fn(&oi_symbol(&format!("{name}#cell")))
	}

	// Call a method on Self, moving its structs to the heap or an unshared buffer.
	fn rebox_thunk(&mut self, key: &str, name: &str, types: TypeCtx) -> FuncId {
		let id = self.world.funcs[key].id;
		self.ctx.func.signature = self.module.declarations().get_function_decl(id).signature.clone();

		let (mut trans, block) = self.translator(&FnDef::default(), types);
		let ret = &trans.funcs[key].ret;
		let args = trans.b.block_params(block).to_vec();
		let callee = trans.module.declare_func_in_func(id, trans.b.func);
		let call = trans.b.ins().call(callee, &args);

		let rets = trans.gather(call, ret);
		let rets = match trans.types.option_inner(ret) {
			Some(ok) => vec![trans.unframe(rets[0], &ok), rets[1]],
			None if let Typ::Array(elem) = ret => {
				trans.cow_array(rets[0], elem);
				rets
			}
			None => vec![trans.heap_slots(&rets)],
		};

		trans.b.func.signature.returns = rets.iter().map(|&v| AbiParam::new(trans.b.func.dfg.value_type(v))).collect();
		trans.b.ins().return_(&rets);
		trans.b.finalize(trans.module.target_config());
		self.finish_fn(&oi_symbol(&format!("{name}#rebox")))
	}

	fn finish_fn(&mut self, name: &str) -> FuncId {
		let id = self
			.module
			.declare_function(name, Linkage::Local, &self.ctx.func.signature)
			.expect("declare function");
		if self.defined.insert(id) {
			let func = std::mem::replace(&mut self.ctx.func, codegen::ir::Function::new());
			self.queued.insert(id, func);
		}
		self.module.clear_context(&mut self.ctx);
		id
	}

	fn translator<'a>(&'a mut self, def: &FnDef, types: TypeCtx<'a>) -> (Translator<'a, M>, Block) {
		let int = self.module.target_config().pointer_type();
		let mut b = FunctionBuilder::new(&mut self.ctx.func, &mut self.builder_ctx);
		let typed = def.params.iter().map(|(_, t, a)| (t, *a));
		let ptrs = def.ctx.is_some() as usize + !def.captures.is_empty() as usize;
		if !def.foreign {
			b.func.signature.params.extend(abi_params(typed, ptrs, int));
		}
		let block = b.create_block();
		b.append_block_params_for_function_params(block);
		b.switch_to_block(block);
		b.seal_block(block);

		let trans = Translator {
			int,
			b,
			vars: Default::default(),
			params: vec![],
			dollar: None,
			tapped: None,
			place: None,
			catch: None,
			module: &mut self.module,
			funcs: &self.world.funcs,
			types: types.with_world(&self.world).with_consts(Consts {
				map: &self.consts,
				anns: &self.annotations,
				..types.consts
			}),
			world: &self.world,
			out: &mut self.out,
			c_callback: false,
			c_abi: def.foreign,
			comptime: self.stage0,
			ret: def.ret.clone().map(|(t, s)| (types.ret_pack(&t).unwrap_or(t), s)),
			loops: vec![],
			collect: None,
			discard: false,
			unsafely: 0,
			scopes: vec![vec![]],
			defers: vec![vec![]],
			deferring: None,
			temps: HashMap::new(),
			self_type: def.self_type.map(str::to_owned),
			default: def.default,
			is_main: def.is_main,
			script: def.script,
			pure: def.pure,
			isolated: false,
			ctx_used: false,
			anon_ctx: None,
			self_name: None,
			slots: vec![],
			addressed: HashSet::new(),
			kept: HashSet::new(),
			keeping: None,
			tested: HashSet::new(),
			aliases: vec![],
			flagged: vec![],
			linear: vec![],
			withs: types.scope.withs.iter().map(|name| (name.clone(), None)).collect(),
			pack_call: None,
			appending: None,
			reinit: None,
			eq_path: vec![],
			statics: vec![],
			probes: HashMap::new(),
		};

		(trans, block)
	}

	fn translate(&mut self, def: FnDef, types: TypeCtx) -> Result<Typ, Diagnostic> {
		let decl_span = def.ret.as_ref().map(|(_, s)| *s);
		let inits = match def.is_main || def.is_test {
			true => self.static_inits.clone(),
			false => vec![],
		};
		let lib = self.lib;
		let (mut trans, block) = self.translator(&def, types);

		trans.seed_statics(&inits)?;
		trans.statics.retain(|_| !lib);

		let mut param_vals: Vec<Value> = trans.b.block_params(block).to_vec();
		if def.foreign {
			param_vals = trans.c_params(def.params, &param_vals);
		}
		for (i, ((name, typ, access), &val)) in def.params.iter().zip(param_vals.iter()).enumerate() {
			// a C fn pointer param is the bare address C passed
			let typ = &match typ {
				Typ::Fn(..) if def.foreign => Typ::Annotated(vec![role::C.path().into()], typ.clone().into()),
				typ => typ.clone(),
			};
			let cl = trans.b.func.dfg.value_type(val);
			let var = trans.b.declare_var(cl);
			trans.b.def_var(var, val);

			// `@c` structs are fresh copies
			let owned = *access == Access::Move || def.foreign && matches!(typ, Typ::Struct(..));
			if owned || (def.decls.get(i).is_some_and(|p| p.mutable) && trans.is_affine(typ)) {
				trans.own_local(var, typ);
				if let Some(p) = def.decls.get(i).filter(|_| trans.is_linear(typ)) {
					trans.linear.push((var, (name.clone(), p.span)));
				}
			}

			if let Some(p) = def.decls.get(i) {
				trans.hover(p.span.into_range(), name, |name| format!("{name}: {typ}"));
			}

			let mutable = *access == Access::Mut;
			let local = Local {
				boxed: mutable && !(i == 0 && def.self_type == Some(typ.key().as_str()) && typ.slots().is_some()),
				..Local::plain(var, typ.clone(), mutable)
			};
			trans.vars.insert(name.clone(), local.clone());
			trans.params.push(local);
		}

		// only build the params tuple for a body that reads `$`
		let (mut dollar, mut writes) = (false, false);
		if let Some((Expr::Ident(n), _)) = def.body.last().filter(|_| !def.is_main) {
			trans.kept.insert(n.clone());
		}
		Expr::Block(def.body.to_vec()).walk(&mut |e| match e {
			Expr::Dollar => dollar = true,
			Expr::Ref((Expr::Ident(n), _)) => _ = trans.addressed.insert(n.clone()),
			Expr::FieldAssign { name, .. } if name == CTX => writes = true,
			e if e.assign_name().is_some_and(|name| name == CTX) => writes = true,
			e => trans.kept.extend(stored(e).cloned()),
		});
		if dollar {
			trans.bind_dollar(def.params_tuple);
		}

		if def.ctxless.is_none() {
			let typ = trans.types.named(def.ctx.as_deref().unwrap_or(CONTEXT), Span::default())?;
			let ctx = match def.ctx.is_some() && !def.root_ctx {
				true => param_vals[def.params.len()],
				false => trans.root_ctx(&typ)?,
			};
			// context is CoW
			let ctx = match writes {
				true => trans.copy_bind(ctx, &typ),
				false => ctx,
			};
			let var = trans.b.declare_var(trans.int);
			trans.b.def_var(var, ctx);
			if writes {
				trans.own_local(var, &typ);
			}
			trans.vars.insert(CTX.into(), Local::plain(var, typ, writes));
		}

		if !def.captures.is_empty() {
			let (env, mut off) = (param_vals[def.params.len() + def.ctx.is_some() as usize], 8);
			for (name, typ, boxed) in def.captures {
				let cl = if *boxed { trans.int } else { cl_type(typ, trans.int) };
				let val = trans.b.ins().load(cl, MemFlagsData::new(), env, off);
				off += cl.bytes().max(8) as i32;

				let var = trans.b.declare_var(cl);
				trans.b.def_var(var, val);

				let local = Local {
					boxed: *boxed,
					..Local::plain(var, typ.clone(), *boxed)
				};
				trans.vars.insert(name.clone(), local);
			}
		}

		// fn literal is bound in its own body and so it can refer to itself
		if let Some((name, sig)) = def.self_fn {
			let val = match def.captures.is_empty() {
				true => trans.fn_object(sig.id),
				false => param_vals[def.params.len() + def.ctx.is_some() as usize],
			};
			trans.hidden_local(name.into(), val, sig.value_typ());
		}

		let tail_target = trans.ret.as_ref().map(|(t, _)| t.clone());
		if let Some((val, typ)) = trans.block_tail(def.body, tail_target.as_ref())? {
			let span = def.body.last().map(|s| s.1).or(decl_span).unwrap_or_default();
			trans.emit_return(val, typ, span)?;
		} else if trans.b.func.signature.returns.is_empty()
			&& let Some((ret, _)) = &trans.ret
		{
			trans.b.func.signature.returns.extend(abi_returns(ret, &trans.types, trans.int));
		}
		if let Some(span) = def.ctxless
			&& trans.ctx_used
		{
			let msg = "a `@ctx(none)` fn has no `ctx`";
			return fail(msg, span, "but its body allocates or calls a fn that takes one");
		}
		trans.b.finalize(trans.module.target_config());

		Ok(trans.ret.map_or(Typ::unit(), |(t, _)| trans.types.pack_ret(&t).unwrap_or(t)))
	}
}

impl Compiler {
	/// A compiler that keeps a repl's top-level binds across lines.
	pub fn repl() -> Self {
		let mut compiler = Self::default();
		compiler.out.repl = Some(vec![]);
		compiler
	}

	pub fn compile(&mut self, program: Program) -> Result<*const u8, Diagnostic> {
		let (t, n) = (Instant::now(), self.timings.len());
		if let Some(repl) = self.out.repl.as_mut() {
			// SAFETY: repl cells are leaked
			repl.retain(|(_, cell, _)| unsafe { *(*cell as *const i64) } != *cell);
		}
		let kept = (self.out.repl.clone(), self.out.anys.clone());
		let built = self.build(program);
		if let Some(hovers) = &self.world.hovers {
			self.world.map.report_hovers(&hovers.borrow());
		}

		let id = built.inspect_err(|_| {
			// a failed build half defines the JIT, so a repl moves to a fresh one
			if kept.0.is_some() {
				let old = std::mem::take(self);
				(self.out.repl, self.out.anys) = kept;
				(self.out.cells, self.out.any_types) = (old.out.cells, old.out.any_types);
				// earlier lines' code still runs
				std::mem::forget(old.module);
			}
		})?;
		self.module.finalize_definitions().expect("finalize definitions");
		for (cell, target) in std::mem::take(&mut self.out.retargets) {
			// SAFETY: `dispatch` leaked the cell to hold only its fn
			unsafe { *(cell as *mut *const u8) = self.module.get_finalized_function(target) };
		}
		self.time_codegen(t, n);
		Ok(self.module.get_finalized_function(id))
	}

	pub(crate) fn finalized(&self, name: &str) -> *const u8 {
		self.module.get_finalized_function(self.world.funcs[name].id)
	}

	// Compile and run a stage-0 program, leaving `roots` callable.
	pub(crate) fn run_stage0(&mut self, program: Program, roots: Vec<String>) -> Result<(), Diagnostic> {
		self.stage0 = true;
		self.out.roots = roots;
		let entry = self.compile(program)?;
		// seed the statics stage-0 bodies may touch
		unsafe { std::mem::transmute::<*const u8, fn()>(entry)() };
		Ok(())
	}
}
