// Compile-time evaluation.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::ast::{
	Annotation, BinOp, Child, Claim, EnumDef, Expr, Func, MatchArm, Param, Span, Spanned, StructDef, TypeExpr,
	TypeParam,
};
use crate::diagnostics::{Diagnostic, SourceMap};
use crate::loader::{Program, Scope, fold_const, module_of};
use crate::runtime;

use super::expand::Slot;
use super::lower::generic::Infer;
use super::{Compiler, Typ, TypeCtx, builtin_claim, role, type_expr, typeid};

pub(crate) const RT_COMP_YIELD: &str = "oi_rt_comp_yield";
pub(crate) const RT_COMP_STRUCT: &str = "oi_rt_comp_struct";
pub(crate) const RT_COMP_PANIC: &str = "oi_rt_comp_panic";
pub(crate) const RT_COMP_ARRAY: &str = "oi_rt_comp_array";
pub(crate) const RT_COMP_LIFT: &str = "oi_rt_comp_lift";
pub(crate) const UNREIFIABLE: &str = "can't use this type in `comp` yet";

pub(crate) const TAG_INT: i64 = 0;
pub(crate) const TAG_FLOAT: i64 = 1;
pub(crate) const TAG_BOOL: i64 = 2;
pub(crate) const TAG_STR: i64 = 3;
pub(crate) const TAG_UNIT: i64 = 4;
pub(crate) const TAG_ARRAY: i64 = 5;
pub(crate) const TAG_AST: i64 = 6;
pub(crate) const TAG_AST_SEQ: i64 = 7;
pub(crate) const TAG_ATOM: i64 = 8;
pub(crate) const TAG_TYPE: i64 = 9;
pub(crate) const TAG_ANON: i64 = 10;

enum Entry {
	Scalar(i64, i64),
	Struct(String, usize),
}

static SITE: AtomicUsize = AtomicUsize::new(0);
static DEPTH: AtomicUsize = AtomicUsize::new(0);

thread_local! {
	static STACK: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
	pub(super) static MAP: RefCell<SourceMap> = RefCell::default();
	static TYPES: RefCell<Vec<Typ>> = const { RefCell::new(Vec::new()) };
	static INSTANCES: RefCell<HashMap<String, Vec<Typ>>> = RefCell::default();
	static CALLS: RefCell<HashMap<String, Option<Expr>>> = RefCell::default();
}

// Key a call by its qualified fn and args.
fn call_key(scope: &Scope, call: &Spanned<Expr>) -> Option<String> {
	fn unspan(e: &mut Spanned<Expr>) {
		e.1 = Span::default();
		e.0.for_children(|c| match c {
			Child::List(list) => list.iter_mut().for_each(unspan),
			Child::One(one) => unspan(one),
		});
	}
	let mut call = call.clone();
	let Expr::Call { name, .. } = &mut call.0 else {
		return None;
	};
	*name = scope.qualify_name(name);
	unspan(&mut call);
	Some(format!("{call:?}"))
}

// Whether a def's signature names a type fn call that's still folding.
fn names_in_flight(scope: &Scope, item: &Spanned<Expr>) -> bool {
	let mut hit = false;
	for t in Expr::peel_meta(item).2.0.clone().types() {
		t.walk_mut(&mut |t| {
			hit |= matches!(t, TypeExpr::Value(call) if CALLS.with_borrow(|calls|
				matches!(call_key(scope, call).and_then(|k| calls.get(&k).cloned()), Some(None))));
		});
	}
	hit
}

pub(crate) extern "C" fn rt_comp_yield(tag: i64, val: i64) {
	STACK.with_borrow_mut(|s| s.push(Entry::Scalar(tag, val)));
}

pub(crate) extern "C" fn rt_comp_struct(name: *const runtime::StrHeader, nfields: i64) {
	// SAFETY: `name` is a str constant the JIT just built
	let name = unsafe { runtime::str_string(name) };
	STACK.with_borrow_mut(|s| s.push(Entry::Struct(name, nfields as usize)));
}

pub(crate) extern "C" fn rt_comp_array(len: i64, elem: i64) -> i64 {
	TYPES.with_borrow_mut(|types| {
		let elem = Box::new(types.iter().find(|t| typeid(t) == elem).expect("a known elem type").clone());
		let typ = match usize::try_from(len) {
			Ok(n) => Typ::FixedArray(elem, n),
			Err(_) => Typ::Array(elem),
		};
		let id = typeid(&typ);
		types.push(typ);
		id
	})
}

// Reify the value just yielded as an Ast.
pub(crate) extern "C" fn rt_comp_lift() -> *mut Spanned<Expr> {
	let lit = INSTANCES.with_borrow(|instances| reify(Span::default(), instances));
	Box::into_raw(Box::new((lit, Span::default())))
}

// Record the types a stage-0 run can yield.
pub(crate) fn seen<M: cranelift::module::Module>(compiler: &Compiler<M>) {
	TYPES.set(compiler.out.any_types.clone());
	INSTANCES.set(compiler.out.instances.clone());
}

// Stage 0 report and exit.
pub(crate) extern "C" fn rt_comp_panic(assert: i64, msg: *const runtime::StrHeader, at: i64, end: i64) {
	let what = if assert != 0 { "assertion failed" } else { "panic" };
	// SAFETY: `msg` is a str handle the JIT just built
	let msg = format!("{what}: {}", unsafe { runtime::str_string(msg) });
	MAP.with_borrow(|map| Diagnostic::new(msg, at as usize..end as usize).report_mapped(map));
	std::process::exit(1);
}

// Visit comp sites.
fn sites(items: &mut [Spanned<Expr>], f: &mut impl FnMut(&mut Expr)) {
	for (e, _) in items {
		match e {
			Expr::Fn(Func { type_params, .. })
			| Expr::StructDef(StructDef { type_params, .. })
			| Expr::Claim(Claim { type_params, .. })
				if !type_params.is_empty() => {}
			Expr::TraitDef(_) => {}
			Expr::Comp(_) => f(e),
			Expr::Array(list) => {
				let comps: Vec<_> = list
					.iter()
					.map(|elem| matches!(&elem.0, Expr::Comp(site) if matches!(site.0, Expr::Loop { .. })))
					.collect();
				sites(list, f);
				let elems = std::mem::take(list).into_iter().zip(comps);
				*list = elems
					.flat_map(|(elem, comp)| match elem.0 {
						Expr::Block(items) if comp => items,
						_ => vec![elem],
					})
					.collect();
			}
			e => e.for_children(|c| match c {
				Child::List(list) => sites(list, f),
				Child::One(one) => sites(std::slice::from_mut(one), f),
			}),
		}
	}
}

// Find the first unevaluated comp site.
fn first_comp(items: &mut [Spanned<Expr>]) -> Option<Spanned<Expr>> {
	let mut found = None;
	sites(items, &mut |x| {
		if found.is_none()
			&& let Expr::Comp(inner) = x
		{
			found = Some((**inner).clone());
		}
	});
	found
}

// Swap comp site for its folded literal.
fn patch_first(items: &mut [Spanned<Expr>], lit: Expr) {
	let mut lit = Some(lit);
	sites(items, &mut |x| {
		if let Some(lit) = lit.take() {
			*x = lit;
		}
	});

	for (e, _) in items {
		e.walk(&mut |e| {
			if let Expr::Match { arms, .. } = e {
				super::expand::spread_arms(arms)
			}
			// comptime field inits
			if let Expr::StructLit { fields, .. } = e {
				let skipped = |i: &Spanned<Expr>| matches!(&i.0, Expr::Block([]));
				*fields = (std::mem::take(fields).into_iter())
					.flat_map(|field| match field {
						(None, (Expr::Block(inits), _))
							if inits.iter().all(|i| matches!(i.0, Expr::Assign { .. }) || skipped(i)) =>
						{
							inits.into_iter().filter(|i| !skipped(i)).map(|init| (None, init)).collect()
						}
						field => vec![field],
					})
					.map(|field| match (field.1.0.assign_name().cloned(), field) {
						(Some(name), (None, (Expr::Assign { value, .. }, _))) => (Some(name), *value),
						(_, field) => field,
					})
					.collect();
			}
		});
	}
}

pub(crate) fn instantiate(
	body: &mut [Spanned<Expr>],
	types: &TypeCtx,
	target: &str,
	consts: &HashMap<String, Spanned<Expr>>,
) -> Result<HashMap<String, Typ>, Diagnostic> {
	let mut bound = HashMap::new();
	let (program, stage0) = types.consts.comp.expect("lowering always has a stage 0 host");
	let as_type = |(e, span): &Spanned<Expr>| match e {
		Expr::Tuple([]) => Some(Typ::unit()),
		e => types.resolve(&TypeExpr::from_expr(e)?, *span).ok(),
	};
	while let Some(mut inner) = first_comp(body) {
		if let Expr::If { cond, then, els, .. } = &inner.0
			&& let Expr::PatBind { pat, value, .. } = &cond.0
			&& as_type(value).is_some_and(|typ| !matches!(typ, Typ::Const(_)))
		{
			inner.0 = Expr::Match {
				subject: value.clone(),
				arms: vec![MatchArm {
					patterns: vec![(**pat).clone()],
					body: then.clone(),
					..Default::default()
				}],
				else_body: Some(match els.as_deref() {
					Some([elif @ (Expr::If { .. }, span)]) => vec![(Expr::Comp(Box::new(elif.clone())), *span)],
					els => els.unwrap_or_default().to_vec(),
				}),
			};
		}

		if let Expr::Match { subject, arms, else_body } = &mut inner.0
			&& let Some(typ) = as_type(subject).filter(|typ| !matches!(typ, Typ::Const(_)))
		{
			let mut kept = None;
			for mut arm in arms.drain(..) {
				if let [(Expr::Is { typ, .. }, span)] = &arm.patterns[..]
					&& let TypeExpr::Name(tn) = typ
					&& types.traits.contains_key(types.scope.qualify_trait(tn).as_str())
				{
					let (subject, typ, negated) = (subject.clone(), typ.clone(), false);
					let claim = Box::new((Expr::Is { subject, typ, negated }, *span));
					arm.guard = Some(match arm.guard {
						Some(guard) => Box::new((Expr::Binary(BinOp::And, claim, guard), *span)),
						None => claim,
					});
					arm.patterns = vec![(Expr::Ident("_".into()), *span)];
				}

				let Some(binds) = arm.patterns.iter().find_map(|pat| type_pattern(types, pat, &typ)) else {
					continue;
				};

				if let Some(guard) = arm.guard {
					let span = guard.1;
					let subst = types.type_params.clone().into_iter().chain(binds.clone()).collect();
					let mut cond = [(Expr::Comp(guard), span)];
					instantiate(&mut cond, &types.with_type_params(&subst), target, consts)?;
					match cond[0].0 {
						Expr::Bool(true) => {}
						Expr::Bool(false) => continue,
						_ => return Err(Diagnostic::new("a match guard needs a bool", span.into_range())),
					}
				}
				kept = Some((binds, arm.body));
				break;
			}

			let Some((binds, arm)) = kept.or_else(|| Some((HashMap::new(), else_body.take()?))) else {
				return Err(Diagnostic::new("no `comp match` arm matches", subject.1.into_range()));
			};

			bound.extend(binds);
			patch_first(body, super::expand::one(arm, inner.1).0);
			continue;
		}
		inner.0.walk(&mut |e| {
			if let Expr::Binary(op @ (BinOp::Eq | BinOp::Ne), l, r) = e
				&& let (Some(lt), Some(rt)) = (as_type(l), as_type(r))
			{
				*e = Expr::Bool((lt == rt) == (*op == BinOp::Eq));
			} else if let Expr::Is { subject, typ, negated } = e
				&& let (Some(of), TypeExpr::Name(tn)) = (as_type(subject), typ)
				&& let tn = types.scope.lookup(tn).unwrap_or(tn)
				&& let Some(holds) = (types.world)
					.map(|w| w.claims(types, &of, tn))
					.or(builtin_claim(&of, tn).then_some(true))
			{
				*e = Expr::Bool(holds != *negated);
			} else if let Expr::Ident(n) = e
				&& let Some(Typ::Const(lit)) = types.type_params.get(n)
			{
				*e = (**lit).clone();
			} else if let Expr::Ident(n) = e
				&& let Some(t @ (TypeExpr::Resolved(_) | TypeExpr::ResolvedGeneric(..) | TypeExpr::Tuple(_))) = types
					.type_params
					.get(n)
					.map(|t| spell(t, &types.generics.instance_args.borrow()))
			{
				*e = super::expand::type_ast(&t);
			} else if let Expr::Ident(n) | Expr::Bind { name: n, value: None, .. } = e
				&& let Some(TypeExpr::Name(to)) = types.type_params.get(n).and_then(type_expr)
			{
				*n = to;
			} else if let Expr::Bind {
				name,
				typ: Some((claim, span)),
				value: None,
				..
			} = e
				&& let Some(te) = types.type_params.get(name).and_then(type_expr)
			{
				let subject = Box::new((Expr::TypePat(te), *span));
				*e = Expr::Is {
					subject,
					typ: claim.clone(),
					negated: false,
				};
			}
		});
		let lit = fold(inner, target, consts, program, &mut stage0.borrow_mut())?;
		patch_first(body, lit);
	}
	Ok(bound)
}

// Bind a type pattern's free names against a given type.
fn type_pattern(types: &TypeCtx, (pat, span): &Spanned<Expr>, typ: &Typ) -> Option<HashMap<String, Typ>> {
	if let Expr::Not(ok) = pat {
		return type_pattern(types, ok, &types.result_parts(typ)?.0);
	}

	let (mut te, mut free) = (TypeExpr::from_expr(pat)?, vec![]);
	te.walk_mut(&mut |t| {
		let name = match &*t {
			TypeExpr::FixedArray(_, (Expr::Ident(name), _)) | TypeExpr::Name(name) => name,
			_ => return,
		};
		if types.named(name, *span).is_err() {
			free.push(TypeParam {
				name: name.clone(),
				..TypeParam::default()
			});
		}
	});
	let mut infer = Infer::new(&free, types.generics);
	infer.unify(&te, typ).ok()?;
	let mut subst = types.type_params.clone();
	subst.extend(infer.subst.clone());
	(types.with_type_params(&subst).resolve(&te, *span).ok()? == *typ).then_some(())?;
	infer.subst.remove("_");
	Some(infer.subst)
}

// Whether an expression uses the Ast var as the type it names.
fn as_type(e: &Expr, var: &str) -> bool {
	match e {
		Expr::StructLit { name, .. } | Expr::Call { name, .. } => name == var,
		Expr::MethodCall { recv, method, .. } => {
			matches!(&recv.0, Expr::Ident(n) if n == var)
				&& !matches!(method.as_str(), "str" | "repr" | "int" | "note" | "value")
		}
		Expr::Field { tuple, field } => {
			matches!(&tuple.0, Expr::Ident(n) if n == var) && !super::AST_FIELDS.contains(&field.as_str())
		}
		_ => false,
	}
}

// Quote a comp loop's body, binding the loop vars it names and spreading in nested comp loops.
fn quote_loop(inner: &mut Spanned<Expr>) -> bool {
	let span = inner.1;
	if let Expr::Loop { cond: Some(cond), body, .. } = &mut inner.0
		&& let Expr::Gen { pat, key, .. } = &mut cond.0
	{
		let captures = match &pat.0 {
			Expr::Quote(q) => super::expand::register(q).1,
			_ => vec![],
		};

		let vars: Vec<_> = std::iter::once(pat)
			.chain(key)
			.flat_map(|pat| super::expand::pat_names(pat))
			.map(|name| (name.as_str(), true))
			.chain(captures.iter().filter_map(Slot::capture))
			.collect();

		if !vars.is_empty() {
			for (stmt, _) in body.iter_mut() {
				stmt.walk(&mut |e| {
					if let Expr::Comp(nested) = e
						&& quote_loop(nested)
					{
						*e = Expr::UnquoteSplat(nested.clone());
					}
				});
			}

			// var used as a type, bound immutably
			let splice = |var: &str| (Expr::UnquoteExpr(Box::new((Expr::Ident(var.into()), span))), span);
			let named: Vec<_> = (vars.into_iter())
				.filter(|&(var, ast)| body.iter_mut().fold(false, |named, e| unquote(e, var, ast) | named))
				.map(|(var, _)| {
					let (name, value) = (var.into(), Some(Box::new(splice(var))));
					(Expr::Bind { mutable: false, name, typ: None, value }, span)
				})
				.collect();

			*body = vec![(Expr::Quote([named, std::mem::take(body)].concat()), span)];
			return true;
		}
	}

	false
}

// Unquote every path rooted at `var`.
fn unquote(e: &mut Spanned<Expr>, var: &str, ast: bool) -> bool {
	fn rooted(e: &Expr, var: &str, ast: bool) -> bool {
		match e {
			Expr::Ident(n) => n == var,
			_ if ast && as_type(e, var) => false,
			Expr::Field { tuple: r, .. } | Expr::MethodCall { recv: r, .. } | Expr::Index { collection: r, .. } => {
				rooted(&r.0, var, ast)
			}
			_ => false,
		}
	}
	if rooted(&e.0, var, ast) {
		e.0 = Expr::UnquoteExpr(Box::new(e.clone()));
		return false;
	}
	let typed = ast && as_type(&e.0, var);
	let mut named = typed || e.0.types().iter().any(|t| super::mentions(t, var));
	match &mut e.0 {
		Expr::UnquoteExpr(_) | Expr::UnquoteSplat(_) | Expr::UnquoteBind(..) => {}
		Expr::Field { .. } if typed => {}
		Expr::MethodCall { args, .. } if typed => args.iter_mut().for_each(|a| named |= unquote(a, var, ast)),
		_ => e.0.for_children(|c| match c {
			Child::List(list) => list.iter_mut().for_each(|e| named |= unquote(e, var, ast)),
			Child::One(e) => named |= unquote(e, var, ast),
		}),
	}
	named
}

pub(super) fn is_def(e: &Expr) -> bool {
	matches!(
		e,
		Expr::Fn(_)
			| Expr::StructDef(_)
			| Expr::EnumDef(_)
			| Expr::TraitDef(_)
			| Expr::TypeAlias { .. }
			| Expr::Claim(_)
			| Expr::Bind { .. }
	)
}

pub(crate) fn scalar(tag: i64, v: i64) -> Expr {
	match tag {
		TAG_INT => Expr::Int(v.into()),
		TAG_FLOAT => Expr::Float(f64::from_bits(v as u64)),
		TAG_BOOL => Expr::Bool(v != 0),
		// SAFETY: `v` is a str handle the runtime just produced
		TAG_STR => Expr::String(unsafe { runtime::str_string(v as *const _) }),
		// SAFETY: `v` is an interned `:name` str handle
		TAG_ATOM => Expr::Atom(unsafe { runtime::str_string(v as *const _) }[1..].into()),
		// SAFETY: `v` is an Ast handle, a box the quote runtime leaked
		TAG_AST => unsafe { (*(v as *mut Spanned<Expr>)).0.clone() },
		_ => Expr::Tuple(vec![]),
	}
}

// Spell a yielded type.
fn spell(typ: &Typ, instances: &HashMap<String, Vec<Typ>>) -> TypeExpr {
	match typ.nominal().and_then(|n| Some((n.split_once('[')?.0, instances.get(n)?))) {
		Some((base, args)) => {
			TypeExpr::ResolvedGeneric(base.into(), args.iter().map(|a| spell(a, instances)).collect())
		}
		None if let Typ::Tuple(fs) = typ => {
			TypeExpr::Tuple(fs.iter().map(|(n, t)| (n.clone(), spell(t, instances))).collect())
		}
		None => type_expr(typ).unwrap_or_else(|| TypeExpr::Name(typ.to_string())),
	}
}

fn reify(span: Span, instances: &HashMap<String, Vec<Typ>>) -> Expr {
	let of = |id| {
		TYPES
			.with_borrow(|ts| ts.iter().find(|t| typeid(t) == id).cloned())
			.expect("a yielded type has an id")
	};
	STACK
		.with_borrow_mut(|stack| {
			let mut exprs: Vec<Expr> = Vec::new();
			for entry in stack.drain(..) {
				let e = match entry {
					Entry::Scalar(TAG_ARRAY, n) => {
						let at = exprs.len() - n as usize;
						Expr::Array(exprs.split_off(at).into_iter().map(|e| (e, span)).collect())
					}
					Entry::Scalar(TAG_AST_SEQ, n) => {
						let at = exprs.len() - n as usize;
						super::expand::one(exprs.split_off(at).into_iter().map(|e| (e, span)).collect(), span).0
					}
					Entry::Scalar(TAG_TYPE, id) => Expr::TypePat(spell(&of(id), instances)),
					Entry::Scalar(TAG_ANON, id) => {
						let Some(Expr::StructLit { name, fields, .. }) = exprs.pop() else {
							unreachable!("fields come first")
						};
						let args = fields.into_iter().map(|(_, f)| f).collect();
						let anon = match name.is_empty() {
							true => Expr::DotTuple(args),
							false => Expr::EnumShorthand { variant: name, args },
						};
						let target = Box::new((spell(&of(id), instances), span));
						Expr::Cast { target, args: vec![(anon, span)] }
					}
					Entry::Scalar(tag, v) => scalar(tag, v),
					Entry::Struct(name, nfields) => {
						let at = exprs.len() - nfields;
						let fields = exprs.split_off(at).into_iter().map(|e| (None, (e, span))).collect();
						Expr::StructLit { name, type_args: vec![], fields }
					}
				};
				exprs.push(e);
			}
			exprs.pop()
		})
		.expect("a comp site always yields exactly one value")
}

// Copy a comp fn to take its type params.
fn bracket_copy((e, span): &Spanned<Expr>, anns: &HashMap<String, Vec<Annotation>>) -> Option<Spanned<Expr>> {
	let Expr::Fn(func) = e else { return None };
	super::has_ann(anns, &func.name, "comp").then_some(())?;

	let type_params = (func.params.iter())
		.map(|p| TypeParam {
			name: p.name.clone(),
			value_type: (!matches!(&p.typ, TypeExpr::Name("type"))).then(|| p.typ.clone()),
			..TypeParam::default()
		})
		.collect();

	let copy = Expr::Fn(Box::new(Func {
		name: format!("{}#comp", func.name),
		type_params,
		params: vec![],
		params_tuple: true,
		..Func::clone(func)
	}));
	Some((copy, *span))
}

// Point a comp fn call at its type param copy.
pub(crate) fn to_copy(call: &mut Expr, key: &str) {
	let Expr::Call { name, type_args, args } = call else {
		return;
	};
	*type_args = std::mem::take(args)
		.into_iter()
		.map(|(arg, span)| (TypeExpr::Value(Box::new((arg, span))), span))
		.collect();
	*name = format!("{key}#comp");
}

// Compile and run a single comp site, folding it to its reified literal.
pub(crate) fn fold(
	mut inner: Spanned<Expr>,
	target: &str,
	consts: &HashMap<String, Spanned<Expr>>,
	program: &Program,
	stage0: &mut Option<Compiler>,
) -> Result<Expr, Diagnostic> {
	// claim check
	if let Expr::Bind {
		name, typ: Some((typ, _)), value: None, ..
	} = inner.0
	{
		let subject = Box::new((Expr::Ident(name), inner.1));
		inner.0 = Expr::Is { subject, typ, negated: false };
	}

	// conditional compilation
	while let Expr::If { cond, then, els, .. } = inner.0 {
		let span = cond.1;
		let arm = match fold(*cond, target, consts, program, stage0)? {
			Expr::Bool(true) => then,
			Expr::Bool(false) if matches!(&els, Some([(Expr::If { .. }, _)])) => {
				inner = els.expect("guard matched").remove(0);
				continue;
			}
			Expr::Bool(false) => els.unwrap_or_default(),
			_ => return Err(Diagnostic::new("`comp if` needs a bool condition", span.into_range())),
		};
		return Ok(super::expand::one(arm, span).0);
	}

	// comp match
	if let Expr::Match { subject, arms, else_body } = &mut inner.0 {
		let span = subject.1;
		let at = |i: i128| vec![(Expr::Quote(vec![(Expr::Int(i), span)]), span)];

		// quote arms
		let probe_arm = |arm: &MatchArm, i| match arm.patterns.first() {
			Some((Expr::Quote(q), _)) => {
				let mut body = (Expr::Block(arm.body.clone()), span);
				for (var, ast) in super::expand::register(q).1.iter().filter_map(Slot::capture) {
					unquote(&mut body, var, ast);
				}
				vec![(Expr::Quote(vec![body]), span)]
			}
			_ => at(i),
		};

		let probe = Expr::Match {
			subject: subject.clone(),
			arms: (arms.iter().zip(0..))
				.map(|(arm, i)| MatchArm { body: probe_arm(arm, i), ..arm.clone() })
				.collect(),
			else_body: Some(at(-1)),
		};
		let probe = (Expr::Block(vec![(probe, span)]), span);
		let hit = match fold(probe, target, consts, program, stage0)? {
			Expr::Int(hit) => hit,
			Expr::Block(body) => return Ok(super::expand::one(body, span).0),
			_ => unreachable!(),
		};
		let body = usize::try_from(hit)
			.ok()
			.map(|i| std::mem::take(&mut arms[i].body))
			.or(else_body.take());
		let body = body.ok_or_else(|| Diagnostic::new("no `comp match` arm matches", span.into_range()))?;
		return Ok(super::expand::one(body, span).0);
	}

	let span = inner.1;
	let scope = program.modules.iter().find(|m| m.name == target).map(|m| m.scope.at(span));
	if let Some(lit) = scope.and_then(|s| fold_const(&inner.0, consts, s)) {
		return Ok(lit);
	}

	let key = scope.and_then(|s| call_key(s, &inner));
	if let Some(k) = &key {
		if let Some(Some(lit)) = CALLS.with_borrow(|calls| calls.get(k).cloned()) {
			return Ok(lit);
		}
		CALLS.with_borrow_mut(|calls| calls.insert(k.clone(), None));
	}

	quote_loop(&mut inner);
	if let Expr::Call { name, .. } = &inner.0
		&& let Some(key) = scope.map(|s| s.qualify_name(name))
		&& super::has_ann(&program.annotations, &key, "comp")
	{
		to_copy(&mut inner.0, &key);
	}

	// functions
	let name = format!("__comp{}", SITE.fetch_add(1, Ordering::Relaxed));
	let thunk = (
		Expr::Fn(Box::new(Func {
			name: name.clone(),
			params_tuple: true,
			body: vec![(
				Expr::Call {
					name: "core::__comp_yield".into(),
					type_args: vec![],
					args: vec![inner],
				},
				span,
			)],
			..Func::default()
		})),
		span,
	);

	// imports
	let mut synthetic = super::expand::lend(program, &Default::default(), |module, items| {
		let has_main = items.iter().any(|it| matches!(&it.0, Expr::Fn(f) if f.name == "main"));
		let at = program.modules.iter().find(|m| m.name == module).map(|m| &m.scope);
		items.retain_mut(|item| match &item.0 {
			_ if at.is_some_and(|s| names_in_flight(s.at(item.1), item)) => false,
			Expr::Fn(Func { name, .. }) => name != "main" && !name.ends_with("#comp"),
			Expr::Bind { mutable: true, .. } => has_main || module != "main",
			Expr::Bind { name, value: Some(v), .. }
				if !has_main
					&& module == "main"
					&& !consts.contains_key(name)
					&& TypeExpr::from_expr(&v.0).is_none() =>
			{
				false
			}
			e => is_def(e) && first_comp(std::slice::from_mut(item)).is_none(),
		});
		if module == target {
			items.push(thunk.clone());
		}
		let copies: Vec<_> = items.iter().filter_map(|i| bracket_copy(i, &program.annotations)).collect();
		items.extend(copies);
	});
	(synthetic.annotations.values_mut()).for_each(|v| v.retain(|a| !matches!(a.0, Expr::Call { .. })));
	synthetic.consts = consts.clone();

	let mut compiler = stage0.take().unwrap_or_default();
	let ran = match DEPTH.fetch_add(1, Ordering::Relaxed) {
		..8 => compiler.run_stage0(synthetic, vec![name.clone()]),
		_ => Err(Diagnostic::new("`comp` recurses without end", span.into_range())),
	};

	DEPTH.fetch_sub(1, Ordering::Relaxed);
	key.iter().for_each(|k| _ = CALLS.with_borrow_mut(|calls| calls.remove(k)));
	ran?;
	seen(&compiler);
	if let Some(scope) = scope {
		super::expand::DEFS.with_borrow_mut(|d| (d.0, d.1) = (scope.clone(), scope.module.clone()));
	}
	// SAFETY: fn takes no args and returns unit
	unsafe { std::mem::transmute::<*const u8, fn()>(compiler.finalized(&name))() };
	let lit = reify(span, &compiler.out.instances);
	*stage0 = Some(compiler);
	if let (Some(k), Expr::TypePat(_)) = (key, &lit) {
		CALLS.with_borrow_mut(|calls| calls.insert(k, Some(lit.clone())));
	}
	Ok(lit)
}

// Fold every `comp` site, and every call in annotation position, to a literal.
pub(crate) fn eval(
	program: &mut Program,
	annotations: &mut HashMap<String, Vec<Annotation>>,
	consts: &mut HashMap<String, Spanned<Expr>>,
	stage0: &mut Option<Compiler>,
) -> Result<(), Diagnostic> {
	CALLS.take();

	// consts reading from comp
	for m in program.modules.iter_mut().rev() {
		for (item, span) in &mut m.items {
			let Expr::Bind {
				mutable: false,
				typ: None,
				name,
				value: Some(v),
			} = item
			else {
				continue;
			};
			let mut reads = false;
			v.0.clone().walk(&mut |e| {
				let path = match e {
					Expr::Field { tuple: (Expr::Ident(module), _), field } => format!("{module}.{field}"),
					Expr::Ident(n) => n.clone(),
					_ => return,
				};
				let key = m.scope.at(*span).qualify_name(&path);
				reads |= matches!(consts.get(&key), Some((Expr::Comp(_), _)));
			});
			if reads && !consts.contains_key(name.as_str()) {
				**v = (Expr::Comp(v.clone()), v.1);
				consts.insert(name.clone(), (**v).clone());
			}
		}
	}

	let memos = stage0.as_ref().map(|jit| jit.out.memos.clone()).unwrap_or_default();
	// push order is importer-first, so folding in reverse handles dependencies first
	for i in (0..program.modules.len()).rev() {
		let module = program.modules[i].name.clone();
		let mut comps: Vec<String> = consts
			.iter()
			.filter(|(k, v)| module_of(k).unwrap_or("main") == module && matches!(v.0, Expr::Comp(_)))
			.map(|(k, _)| k.clone())
			.collect();
		// comp expressions may reference siblings, so retry until a pass gets stuck
		while !comps.is_empty() {
			let (n, mut err) = (comps.len(), None);
			comps.retain(|k| {
				let (Expr::Comp(inner), span) = consts[k].clone() else {
					unreachable!()
				};

				let site = match inner.0 {
					Expr::If { .. } | Expr::Match { .. } | Expr::Loop { .. } => *inner,
					_ if memos.contains(&span.start) => return false,
					_ => consts[k].clone(),
				};
				match fold(site, &module, consts, program, stage0) {
					Ok(lit) => {
						consts.insert(k.clone(), (lit, span));
						false
					}
					Err(d) => {
						err = Some(d);
						true
					}
				}
			});
			if comps.len() == n {
				return Err(err.expect("a stuck pass saw an error"));
			}
		}

		// const binds
		let m = &mut program.modules[i];
		m.items.retain_mut(|(item, span)| {
			let Expr::Bind { name, value: Some(v), .. } = item else {
				return true;
			};
			let (Expr::Comp(_), Some(lit)) = (&v.0, consts.get(name.as_str())) else {
				return true;
			};
			if let Expr::Comp(_) = lit.0 {
				return false;
			}
			if let Expr::Ident(target) = &lit.0
				&& let Some(vis) = m.scope.at(*span).visible.get(target).cloned()
			{
				let local = name.rsplit_once("::").map_or(name.as_str(), |(_, bare)| bare);
				(m.scope.files.iter_mut()).for_each(|(_, f)| _ = f.visible.insert(local.into(), vis.clone()));
				(m.scope.files.iter_mut()).for_each(|(_, f)| f.widen());
				consts.remove(name.as_str());
				return false;
			}
			**v = lit.clone();
			true
		});

		for j in 0..program.modules[i].items.len() {
			// comp fn
			let comp_fn = program.modules[i].items[j]
				.0
				.def_name()
				.is_some_and(|n| super::has_ann(annotations, n, "comp"));
			while !comp_fn && let Some(inner) = first_comp(std::slice::from_mut(&mut program.modules[i].items[j])) {
				let lit = fold(inner, &module, consts, program, stage0)?;
				patch_first(std::slice::from_mut(&mut program.modules[i].items[j]), lit);
			}

			// members yielded in comp
			let def = &mut program.modules[i].items[j].0;
			match def {
				Expr::StructDef(StructDef { fields, fills, .. }) => splice_fields(fills, Some(fields)),
				Expr::EnumDef(EnumDef { fills, .. }) => splice_fields(fills, None),
				_ => {}
			}
			super::expand::splice_variants(def);
		}
	}

	// an annotation call is implicitly comptime
	for a in annotations.iter_mut().filter(|(k, _)| !k.contains("::")).flat_map(|(_, v)| v) {
		if matches!(&a.0, Expr::Call { name, .. } if name != role::CTX) {
			a.0 = fold(a.clone(), "main", consts, program, stage0)?;
		}
	}
	Ok(())
}

// Flatten nested blocks into their statements.
pub(super) fn flat(e: Spanned<Expr>) -> Vec<Spanned<Expr>> {
	match e.0 {
		Expr::Block(body) => body.into_iter().flat_map(flat).collect(),
		_ => vec![e],
	}
}

// Flatten yielded blocks in a type body, moving typed binds into `fields`.
pub(super) fn splice_fields(fills: &mut Vec<Spanned<Expr>>, mut fields: Option<&mut Vec<Param>>) {
	for (e, span) in std::mem::take(fills).into_iter().flat_map(flat) {
		match (e, &mut fields) {
			(Expr::Bind { name, typ: Some(t), value: None, .. }, Some(fields)) => {
				fields.push(Param::new(name, t.0, t.1))
			}
			(e, _) => fills.push((e, span)),
		}
	}
}
