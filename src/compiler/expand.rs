// User-defined comptime macros.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::ast::{
	Access, Capture, Child, Claim, EnumDef, EnumVariant, Expr, Func, MatchArm, Param, Span, Spanned, StructDef,
	TraitDef, TypeExpr, bind, int_word,
};
use crate::diagnostics::{Diagnostic, arity_err, fail};
use crate::loader::{Landing, Module, Program, Publics, Scope, module_of, wrapped_def};
use crate::runtime;

use super::comp::{flat, fold, is_def};
use super::{Compiler, comp::MAP, display_name, lower::place_key};

use Child::{List, One};

const BUILTINS: [&str; 6] = ["dbg", "assert", "panic", "todo", "unreachable", "src"];
const MAX_DEPTH: usize = 64;
const MAX_PARAMS: usize = 4;

pub(crate) const RT_QUOTE: &str = "oi_rt_quote";
pub(crate) const RT_AST_LIT: &str = "oi_rt_ast_lit";
pub(crate) const RT_AST_METHOD: &str = "oi_rt_ast_method";
pub(crate) const RT_QUOTE_MATCH: &str = "oi_rt_quote_match";

// A copy of `program` minus dead fns, with each module's items filtered by `keep`.
pub(super) fn lend(
	program: &Program,
	dead: &FxHashSet<String>,
	mut keep: impl FnMut(&str, &mut Vec<Spanned<Expr>>),
) -> Program {
	let live = |e: &Spanned<Expr>| fn_name(e).is_none_or(|n| !dead.contains(&simple(n)));
	let modules = (program.modules.iter())
		.map(|m| {
			// rebuilt so dead fills are never cloned
			let mut items: Vec<_> = (m.items.iter().chain(&m.comptime).filter(|e| live(e)))
				.map(|(e, span)| match e {
					Expr::Claim(claim) => (
						Expr::Claim(Box::new(Claim {
							typ: claim.typ.clone(),
							type_params: claim.type_params.clone(),
							recv: claim.recv.clone(),
							traits: claim.traits.clone(),
							via: claim.via.clone(),
							fills: claim.fills.iter().filter(|e| live(e)).cloned().collect(),
							fields: claim.fields.clone(),
						})),
						*span,
					),
					_ => (e.clone(), *span),
				})
				.collect();
			keep(&m.name, &mut items);
			Module {
				name: m.name.clone(),
				items,
				scope: m.scope.clone(),
				comptime: vec![],
			}
		})
		.collect();
	Program {
		map: program.map.clone(),
		modules,
		publics: program.publics.clone(),
		reexports: program.reexports.clone(),
		consts: program.consts.clone(),
		const_types: program.const_types.clone(),
		annotations: program.annotations.clone(),
		roots: program.roots.clone(),
		core_origin: program.core_origin.clone(),
		held: program.held.clone(),
		..Program::default()
	}
}

fn fn_name(e: &Spanned<Expr>) -> Option<&String> {
	match Expr::peel_meta(e) {
		([], _, (Expr::Fn(Func { name, .. }), _)) => Some(name),
		_ => None,
	}
}

fn simple(name: &str) -> String {
	name.rsplit([':', '.']).next().unwrap_or_default().to_string()
}

// Collects the dead library functions.
fn dead_fns(program: &mut Program, roots: &[String], pin: bool, extra: &mut [Spanned<Expr>]) -> [FxHashSet<String>; 2] {
	let (mut queue, mut fns, mut named) = (vec![], FxHashMap::<_, Vec<_>>::default(), FxHashSet::default());
	for m in &mut program.modules {
		let pinned = pin || m.name == "main" || program.core_origin.contains(&m.name);
		for item in &mut m.items {
			let items = if let (Expr::Claim(Claim { traits: [], fills, fields, .. }), _) = item {
				queue.extend(fields.iter_mut().filter_map(|f| f.default.as_mut()).map(|d| &mut d.0));
				fills.as_mut_slice()
			} else {
				std::slice::from_mut(item)
			};
			for e in items {
				match fn_name(e).filter(|&n| !pinned && !program.annotations.contains_key(n) && !roots.contains(n)) {
					Some(name) => fns.entry(simple(name)).or_default().push(&mut e.0),
					None => queue.push(&mut e.0),
				}
			}
		}
	}

	let seeds = program.consts.values_mut().chain(program.annotations.values_mut().flatten());
	queue.extend(seeds.map(|(e, _)| e));
	queue.extend(extra.iter_mut().map(|(e, _)| e));

	// queued fns name themselves, so whatever stays in `fns` is dead
	while let Some(item) = queue.pop() {
		let mut mention = |n: &str| {
			queue.extend(fns.remove(&simple(n)).into_iter().flatten());
			named.insert(simple(n));
		};
		item.walk(&mut |e| {
			if let Expr::Ident(n)
			| Expr::Fn(Func { name: n, .. })
			| Expr::Call { name: n, .. }
			| Expr::MethodCall { method: n, .. }
			| Expr::Field { field: n, .. }
			| Expr::StructLit { name: n, .. }
			| Expr::EnumShorthand { variant: n, .. }
			| Expr::Resolved(n, _) = e
			{
				mention(n);
			}
			for t in e.types() {
				t.walk_mut(&mut |t| {
					if let TypeExpr::Name(n)
					| TypeExpr::Generic(n, _)
					| TypeExpr::Resolved(n)
					| TypeExpr::ResolvedGeneric(n, _) = t
					{
						mention(n);
					}
				});
			}
		});
	}

	[fns.into_keys().collect(), named]
}

// Drops library fns not named by any kept code.
pub(super) fn prune(program: &mut Program, roots: &[String], check: bool) -> Result<bool, Diagnostic> {
	let [dead, named] = dead_fns(program, roots, check, &mut []);
	program.needed.extend(named);
	if program.fill()? {
		return prune(program, roots, check).map(|_| true);
	}
	let live = |e: &Spanned<Expr>| fn_name(e).is_none_or(|n| !dead.contains(&simple(n)));
	for m in &mut program.modules {
		m.items.retain_mut(|item| {
			if let Expr::Claim(Claim { fills, .. }) = &mut item.0 {
				fills.retain(live);
			}
			live(item)
		});
	}
	Ok(false)
}

#[derive(Default)]
struct Expander {
	// stage-0 fns, in definition order
	defs: Vec<Spanned<Expr>>,
	// name -> (arity, stage-0 fn pointer)
	macros: HashMap<String, (usize, *const u8)>,
	// qualified names visible outside their own module
	publics: Publics,
	// keeps the stage-0 JIT and its code alive for every call this pass makes
	stage0: Option<Compiler>,
	hoisted: Vec<Spanned<Expr>>,
	// mangled names of local defs
	locals: Vec<String>,
	generic_fns: FxHashSet<String>,
	// item depth
	nest: usize,
	attrs: bool,
}

// Every name a pattern binds.
pub(super) fn pat_names(pat: &mut Spanned<Expr>) -> Vec<&mut String> {
	let elems: Vec<&mut Spanned<Expr>> = match &mut pat.0 {
		Expr::Ident(n) => return vec![n],
		Expr::ArgMod(_, name) => return pat_names(name),
		Expr::Tuple(fields) | Expr::StructLit { fields, .. } => fields.iter_mut().map(|(_, e)| e).collect(),
		Expr::Array(elems) => elems.iter_mut().collect(),
		_ => return vec![],
	};
	elems
		.into_iter()
		.filter_map(|(e, _)| if let Expr::Ident(n) = e { Some(n) } else { None })
		.collect()
}

// Visit every name-binding site in expr, skipping deliberate `%name` captures.
fn for_binders(e: &mut Expr, f: &mut impl FnMut(&mut String)) {
	match e {
		Expr::Bind { name, .. } if !name.starts_with('%') => f(name),
		Expr::PatBind { pat, mutable: Some(_), .. } => {
			pat_names(pat).into_iter().filter(|n| !n.starts_with('%')).for_each(f)
		}
		Expr::Gen { pat, key, .. } => (std::iter::once(pat).chain(key))
			.flat_map(|pat| pat_names(pat))
			.filter(|n| !n.starts_with('%'))
			.for_each(f),
		Expr::AnonFn { params, .. } => params
			.iter_mut()
			.filter(|p| !p.name.is_empty() && !p.name.starts_with('%'))
			.for_each(|p| f(&mut p.name)),
		_ => {}
	}
}

// The name a `%name` can take.
fn name_slot(e: &mut Expr) -> Option<&mut String> {
	match e {
		Expr::Field { field, .. } | Expr::FieldAssign { field, .. } | Expr::IndexAssign { field: Some(field), .. } => {
			Some(field)
		}
		Expr::MethodCall { method, .. } => Some(method),
		Expr::Ident(name)
		| Expr::Bind { name, .. }
		| Expr::Fn(Func { name, .. })
		| Expr::StructDef(StructDef { name, .. })
		| Expr::EnumDef(EnumDef { name, .. })
		| Expr::TypeAlias { name, .. }
		| Expr::StructLit { name, .. }
		| Expr::Use { name: Some((name, _)), .. }
		| Expr::Claim(Claim { typ: name, .. }) => Some(name),
		Expr::Gen { pat, .. } => match &mut pat.0 {
			Expr::Ident(name) => Some(name),
			_ => None,
		},
		_ => None,
	}
}

fn resolve_bare(name: &str, scope: &Scope) -> String {
	let key = format!("{name}!");
	scope.lookup(&key).cloned().unwrap_or(key)
}

// Get a fn's defining module, encoded in its qualified name.
fn owner(e: &Spanned<Expr>) -> &str {
	match &e.0 {
		Expr::Fn(Func { name, .. }) => module_of(name).unwrap_or("main"),
		_ => "main",
	}
}

// Rewrite direct macro calls in stage-0 bodies to their compiled fns, quoted ones expand once spliced.
fn direct_calls(e: &mut Expr, macros: &HashMap<String, (usize, *const u8)>, scope: &Scope, in_quote: bool) {
	if !in_quote && let Expr::MacroCall { name, args } = e {
		let resolved = resolve_bare(name, scope);
		if macros.contains_key(&resolved) {
			let args = std::mem::take(args);
			*e = Expr::Call { name: resolved, type_args: vec![], args };
		}
	}
	if in_quote {
		def_site(e, scope);
	}
	let child_in_quote = match e {
		Expr::Quote(_) => true,
		Expr::UnquoteExpr(_) | Expr::UnquoteSplat(_) => false,
		_ => in_quote,
	};
	e.for_children(|c| match c {
		List(list) => list
			.iter_mut()
			.for_each(|(e, _)| direct_calls(e, macros, scope, child_in_quote)),
		One((e, _)) => direct_calls(e, macros, scope, child_in_quote),
	});
}

// Resolve a template's module paths where the macro is defined.
fn def_site(e: &mut Expr, scope: &Scope) {
	let key = |path: &str| {
		let (m, rest) = path.rsplit_once('.')?;
		match scope.visible.contains_key(m) {
			true => Some(scope.qualify_name(path)),
			false => (scope.module.rsplit('.').next() == Some(m)).then(|| scope.qualify_name(rest)),
		}
	};
	let qualify = |n: &mut String| _ = key(n).map(|k| *n = k);
	for t in e.types() {
		t.walk_mut(&mut |t| {
			if let TypeExpr::Name(n) | TypeExpr::Generic(n, _) = t {
				qualify(n)
			}
		});
	}
	match e {
		Expr::Annotated(anns, _) => *anns = super::qualify_anns(scope, anns),
		Expr::StructLit { name, .. } => qualify(name),
		Expr::Field { tuple, field }
			if let Expr::Ident(m) = &tuple.0
				&& let Some(k) = key(&format!("{m}.{field}")) =>
		{
			*e = Expr::Ident(k)
		}
		Expr::MethodCall {
			recv: (Expr::Ident(m), _),
			method,
			type_args,
			args,
		} if let Some(name) = key(&format!("{m}.{method}")) => {
			let (type_args, args) = (std::mem::take(type_args), std::mem::take(args));
			*e = Expr::Call { name, type_args, args }
		}
		_ => {}
	}
}

impl Expander {
	fn define(&mut self, mut func: Box<Func>, span: Span) -> Result<(), Diagnostic> {
		let Func { name, params, ret, .. } = &mut *func;
		let ast = |te: &TypeExpr| matches!(te, TypeExpr::Name("Ast"));
		let param = |te: &TypeExpr| matches!(te, TypeExpr::Name("Ast" | "Tokens"));
		let bare = name.rsplit("::").next().unwrap_or(name);
		if BUILTINS.contains(&bare.trim_end_matches('!')) {
			return fail(format!("`{name}` is a builtin macro"), span, "reserved name");
		}
		if self.macros.contains_key(&*name) {
			return fail(format!("`{name}` is already defined"), span, "duplicate macro");
		}
		if let Some(p) = params.iter().find(|p| !param(&p.typ)) {
			return fail("macro params must be `Ast` or `Tokens`", p.span, "not Ast");
		}
		params.iter_mut().for_each(|p| p.typ = TypeExpr::Name("Ast".into()));
		if params.len() > MAX_PARAMS {
			return fail("macros take at most 4 arguments for now", span, "too many parameters");
		}
		if let Some((te, rspan)) = ret.as_deref()
			&& !ast(te)
		{
			return fail("macros return `Ast`", *rspan, "not Ast");
		}
		self.macros.insert(name.clone(), (params.len(), std::ptr::null()));
		func.params_tuple = func.params.len() != 1;
		func.ret = Some(Box::new((TypeExpr::Name("Ast".into()), Span::default())));
		self.defs.push((Expr::Fn(func), span));
		Ok(())
	}

	// Compile every macro body as a real fn, in one synthetic program, and grab their pointers.
	fn compile_stage0(&mut self, program: &mut Program, roots: Vec<String>) -> Result<(), Diagnostic> {
		let [mut dead, named] = dead_fns(program, &roots, false, &mut self.defs);
		if program.held.values().any(|f| f.fires(&named)) {
			dead.clear();
		}

		let scopes: HashMap<&str, &Scope> = program.modules.iter().map(|m| (m.name.as_str(), &m.scope)).collect();
		let defs = std::mem::take(&mut self.defs);
		let main_macros = defs.iter().any(|d| owner(d) == "main");
		let mut synthetic = lend(program, &dead, |module, items| {
			let scope = &scopes[module];
			items.retain_mut(|(e, span)| {
				let lent = match e {
					Expr::MacroDef(_) => false,
					_ if module != "main" => true,
					_ if !main_macros => false,
					Expr::Fn(Func { name, .. }) => name != "main",
					Expr::Bind { .. } => false,
					_ => super::comp::is_def(e),
				};
				lent && !self.calls_macro(e, scope.at(*span))
			});
			items.extend(defs.iter().filter(|d| owner(d) == module).cloned());

			for (e, span) in items {
				direct_calls(e, &self.macros, scope.at(*span), false);
			}
		});
		synthetic.annotations.retain(|k, _| k.contains("::"));

		let compiler = self.stage0.get_or_insert_with(Compiler::default);
		compiler.run_stage0(synthetic, roots.clone())?;

		super::comp::seen(compiler);
		for name in roots {
			self.macros.get_mut(&name).unwrap().1 = compiler.finalized(&name);
		}

		Ok(())
	}

	// Checks whether item calls a user macro.
	fn calls_macro(&self, e: &mut Expr, scope: &Scope) -> bool {
		let mut found = false;
		e.walk(&mut |x| {
			if let Expr::MacroCall { name, .. } = x {
				let key = self.resolve(name, scope, Span::default()).unwrap_or_default();
				found |= self.macros.contains_key(&key);
			}
			x.types()
				.into_iter()
				.for_each(|t| t.walk_mut(&mut |t| found |= self.type_call(t, scope).is_some()));
		});
		found
	}

	// Lift a local definition to a module under a mangled name, binding the local name to it.
	fn hoist(&mut self, stmt: &mut Spanned<Expr>, scope: &Scope) {
		let span = stmt.1;
		let def = &Expr::peel_meta(stmt).2.0;
		let generic = matches!(def, Expr::Fn(f) if !f.type_params.is_empty());
		let lifts = generic || !matches!(def, Expr::Fn(_) | Expr::Bind { .. });

		if let Expr::Claim(claim) = &mut stmt.0 {
			for name in std::iter::once(&mut claim.typ).chain(claim.traits.iter_mut().map(|t| &mut t.0)) {
				if let Some(mangled) = self.locals.iter().rev().find(|mangled| display_name(mangled) == name) {
					name.clone_from(mangled);
				}
			}
		} else if lifts && let Some((_, name)) = wrapped_def(&mut stmt.0) {
			let mangled = scope.qualify_name(&format!("{name}~{}", span.start));
			let local = std::mem::replace(name, mangled.clone());
			if generic {
				// recursion
				stmt.0.walk(&mut |e| match e {
					Expr::Call { name, .. } if *name == local => name.clone_from(&mangled),
					_ => {}
				});
				self.generic_fns.insert(mangled.clone());
			} else {
				self.hoisted.push(stmt.clone());
				*stmt = bind(&local, stmt.clone());
			}
			self.locals.push(mangled);
		} else if !self.generic_fns.is_empty()
			&& let Expr::Bind { name, .. } | Expr::Fn(Func { name, .. }) = &stmt.0
		{
			// shadows a generic fn
			self.locals.push(name.clone());
		}

		if generic || matches!(stmt.0, Expr::Claim(_)) {
			self.hoisted.push(std::mem::replace(stmt, (Expr::Tuple(vec![]), span)));
		}
	}

	// A `name!(T)` call.
	fn type_call(&self, t: &TypeExpr, scope: &Scope) -> Option<Spanned<Expr>> {
		if let TypeExpr::Annotated([(Expr::Ident(name), span)], inner) = t
			&& self.macros.contains_key(&resolve_bare(name, scope))
		{
			let (name, args) = (name.clone(), vec![(type_ast(inner), *span)]);
			return Some((Expr::MacroCall { name, args }, *span));
		}
		None
	}

	// Swap each `@name T` type for the one `name!(T)` defines, hoisting its definitions.
	fn expand_types(&mut self, e: &mut Expr, scope: &Scope, depth: usize) -> Result<(), Diagnostic> {
		let mut res = Ok(());
		for t in e.types() {
			t.walk_mut(&mut |t| {
				if res.is_ok()
					&& let Some(call) = self.type_call(t, scope)
				{
					let nest = std::mem::take(&mut self.nest);
					res = self.call(&call, scope, depth).map(|defs| {
						let mut defs = defs.unwrap_or_default();
						defs.iter_mut()
							.filter_map(|d| name_slot(&mut d.0))
							.for_each(|n| *n = scope.qualify_name(n));
						let name = defs.first().and_then(|d| d.0.def_name()).unwrap_or_default().to_string();
						if !self.hoisted.iter().any(|h| h.0.def_name() == Some(&name)) {
							self.hoisted.extend(defs);
						}
						*t = TypeExpr::Name(name);
					});
					self.nest = nest;
				}
			});
		}
		res
	}

	// Resolve a macro call against scope, enforcing privacy.
	fn resolve(&self, name: &str, scope: &Scope, span: Span) -> Result<String, Diagnostic> {
		let Some((module, rest)) = name.split_once('.') else {
			return Ok(resolve_bare(name, scope));
		};
		let Some(vis) = scope.visible.get(module) else {
			return fail(format!("cannot find module `{module}`"), span, "no such module");
		};
		let key = format!("{}::{rest}!", vis.module);
		if !self.publics.is_visible(&key, &scope.module) {
			return fail(format!("`{rest}` is private to module `{module}`"), span, "not public");
		}
		Ok(key)
	}

	// Instantiate expr if it calls a user macro.
	fn call(
		&mut self,
		e: &Spanned<Expr>,
		scope: &Scope,
		depth: usize,
	) -> Result<Option<Vec<Spanned<Expr>>>, Diagnostic> {
		let Expr::MacroCall { name, args } = &e.0 else {
			return Ok(None);
		};
		let key = self.resolve(name, scope, e.1)?;
		let Some(&(arity, ptr)) = self.macros.get(&key) else {
			return Ok(None);
		};
		if args.len() != arity {
			return arity_err(&format!("`{name}!`"), arity, args.len(), "argument", e.1);
		}
		if depth >= MAX_DEPTH {
			return fail("macro expansion is too deep", e.1, "recursion limit");
		}
		type Ptr = *mut Spanned<Expr>;
		let boxed: Vec<Ptr> = args
			.iter()
			.map(|a| match &a.0 {
				Expr::Quote(q) => one(q.clone(), Span::default()),
				_ => a.clone(),
			})
			.map(leak)
			.collect();
		let arg = |i: usize| boxed.get(i).copied().unwrap_or(std::ptr::null_mut());
		// SAFETY: stage-0 fns take at most MAX_PARAMS pointer args, all in registers on the ABIs cranelift targets, so a fixed-shape call just leaves the extras unread.
		let f = unsafe { std::mem::transmute::<*const u8, fn(Ptr, Ptr, Ptr, Ptr) -> Ptr>(ptr) };
		DEFS.with_borrow_mut(|d| (d.0, d.1) = (scope.clone(), module_of(&key).unwrap_or_default().into()));
		let (e0, span) = unsafe { *Box::from_raw(f(arg(0), arg(1), arg(2), arg(3))) };
		if let Some(msg) = ERROR.take() {
			return fail(msg, e.1, format!("while running `{name}!`"));
		}
		let mut body = stmts_of((e0, span));
		body.iter_mut().for_each(|s| pin(s, e.1));
		if !self.attrs {
			self.expand(List(&mut body), scope, depth + 1)?;
		}
		Ok(Some(body))
	}

	// Walk the tree, expanding macro calls.
	fn expand(&mut self, c: Child, scope: &Scope, depth: usize) -> Result<(), Diagnostic> {
		match c {
			List(body) => {
				let mark = self.locals.len();
				let mut i = 0;
				while i < body.len() {
					let (file, span) = (scope.at(body[i].1), body[i].1);
					match self.call(&body[i], file, depth)? {
						Some(mut stmts) => {
							if !scope.files.is_empty() {
								stmts.iter_mut().for_each(|s| s.1 = span);
							}
							let n = stmts.len();
							body.splice(i..i + 1, stmts);
							i += n;
						}
						None => {
							self.expand(One(&mut body[i]), file, depth)?;
							if self.nest > 0 {
								self.hoist(&mut body[i], file);
							}
							i += 1;
						}
					}
				}
				self.locals.truncate(mark);
				Ok(())
			}
			One(e) => {
				if let Some(stmts) = self.call(e, scope, depth)? {
					e.0 = one(stmts, e.1).0;
					return Ok(());
				}

				// calls take the hoisted names of generic fns
				if let Expr::Call { name, .. } = &mut e.0
					&& let Some(mangled) = self.locals.iter().rev().find(|mangled| display_name(mangled) == name)
					&& self.generic_fns.contains(mangled)
				{
					name.clone_from(mangled);
				}
				self.expand_types(&mut e.0, scope, depth)?;

				match &e.0 {
					Expr::Fn(f) if f.name.contains('!') => Ok(()),
					Expr::Quote(_) => Ok(()),
					Expr::MacroDef(_) => fail("macros can only be defined at the top level", e.1, "nested macro def"),
					Expr::Use { .. } if depth == 0 => Ok(()),
					Expr::Use { .. } => fail("a macro can only import from a top-level call", e.1, "`use` lands here"),
					_ => {
						let outer = self.nest;
						let member = matches!(
							e.0,
							Expr::StructDef(_) | Expr::EnumDef(_) | Expr::TraitDef(_) | Expr::Claim(_)
						);
						self.nest = if member { 0 } else { outer + 1 };

						let res = e.0.try_children(|c| self.expand(c, scope, depth));
						self.nest = outer;
						res.map(|()| stack_notes(&mut e.0))
					}
				}
			}
		}
	}
}

// Fold each block-level comp that imports.
fn fold_blocks(
	expr: &mut Expr,
	fold: &mut dyn FnMut(Spanned<Expr>, Span) -> Result<Vec<Spanned<Expr>>, Diagnostic>,
) -> Result<bool, Diagnostic> {
	let mut found = false;
	expr.try_children(|child| {
		let stmts = match child {
			One((Expr::Quote(_), _)) => return Ok(()),
			One(inner) => return fold_blocks(&mut inner.0, fold).map(|stood| found |= stood),
			List(stmts) => stmts,
		};

		for mut stmt in std::mem::take(stmts) {
			let mut imports = false;
			if let Expr::Comp(site) = &mut stmt.0 {
				site.0.walk(&mut |x| imports |= matches!(x, Expr::Use { .. }));
			}
			found |= imports || fold_blocks(&mut stmt.0, fold)?;
			stmts.extend(match stmt {
				(Expr::Comp(site), span) if imports => fold(*site, span)?,
				stmt => vec![stmt],
			});
		}
		Ok(())
	})?;
	Ok(found)
}

// Run each top-level call to a macro whose quotes write `use`.
pub fn imports(program: &mut Program, depth: usize) -> Result<Vec<Landing>, Diagnostic> {
	let (mut ex, mut importers, mut landings) = (Expander::default(), vec![], vec![]);
	(ex.publics, ex.attrs) = (program.publics.clone(), true);

	for (e, span) in program.modules.iter_mut().flat_map(|m| &mut m.items) {
		let Expr::MacroDef(func) = e else { continue };

		let mut writes = false;
		(func.body.iter_mut()).for_each(|s| s.0.walk(&mut |x| writes |= matches!(x, Expr::Use { .. })));
		importers.extend(writes.then(|| func.name.clone()));
		ex.define(func.clone(), *span)?;
	}

	for (module, m) in program.modules.iter_mut().enumerate() {
		for (item, (e, span)) in m.items.iter_mut().enumerate() {
			let mut lands = false;
			if let Expr::MacroCall { name, .. } = e {
				lands = importers.contains(&ex.resolve(name, m.scope.at(*span), *span).unwrap_or_default());
			} else if let Expr::Comp(site) = e {
				// comp imports
				let mut imported = HashSet::new();
				site.0.walk(&mut |x| {
					lands |= matches!(x, Expr::Use { .. } | Expr::MacroCall { .. }) || is_def(x);
					if let Expr::Use { name, .. } = x {
						imported.extend(name.iter().map(|n| n.0.clone()));
						x.walk(&mut |p| imported.extend(place_key(p)));
					}
				});
				let scope = m.scope.at(*span);
				imported.retain(|n: &String| scope.lookup(n).is_none() && !scope.visible.contains_key(n));
				let mut arm = Some(&mut **site);
				while let Some((Expr::If { cond, els, .. }, _)) = arm {
					let mut reads = vec![];
					cond.0.walk(&mut |x| reads.extend(place_key(x)));
					if let Some(n) = reads.iter().find(|n| imported.contains(*n)) {
						let msg = format!("import cycle: `comp if` reads `{n}`, which its branch imports");
						return fail(msg, cond.1, "closes a cycle");
					}
					arm = els.as_mut().and_then(|e| e.first_mut());
				}
			} else {
				lands = fold_blocks(e, &mut |site, span| Ok(vec![(Expr::Comp(Box::new(site)), span)]))?;
			}
			landings.extend(lands.then_some(Landing { module, item, body: vec![] }));
		}
	}

	if landings.is_empty() {
		return Ok(landings);
	}

	MAP.set(program.map.clone());
	DEFS.take();
	if !importers.is_empty() {
		ex.compile_stage0(program, importers)?;
	}

	for landing in &mut landings {
		let m = &program.modules[landing.module];
		let call = &m.items[landing.item];
		let mut land = |site: Spanned<Expr>, span: Span| -> Result<_, Diagnostic> {
			Ok(flat((
				fold(site, &m.name, &program.consts, program, &mut ex.stage0)?,
				span,
			)))
		};
		landing.body = match &call.0 {
			Expr::Comp(site) => land(*site.clone(), call.1)?,
			Expr::MacroCall { .. } => ex.call(call, m.scope.at(call.1), depth)?.unwrap_or_default(),
			_ => {
				let mut item = call.clone();
				fold_blocks(&mut item.0, &mut land)?;
				vec![item]
			}
		};
		landing.body.iter_mut().for_each(|s| s.1 = call.1);
	}

	Ok(landings)
}

// Expand all macro calls across a program's modules, keeping the stage-0 JIT that ran them.
pub fn expand(mut out: Program) -> Result<(Program, Option<Compiler>), Diagnostic> {
	let mut ex = Expander {
		publics: out.publics.clone(),
		..Default::default()
	};

	MAP.set(out.map.clone());
	let selected = std::mem::take(&mut out.selected);

	for m in &mut out.modules {
		for item in std::mem::take(&mut m.items) {
			match item.0 {
				Expr::MacroDef(func) => ex.define(func, item.1)?,
				_ => m.items.push(item),
			}
		}
	}
	let called =
		(out.modules.iter_mut()).any(|m| m.items.iter_mut().any(|it| ex.calls_macro(&mut it.0, m.scope.at(it.1))));
	if called {
		ex.compile_stage0(&mut out, ex.macros.keys().cloned().collect())?;
	}

	// attribute macros
	for attrs in [true, false] {
		ex.attrs = attrs;
		let defs = out.items().filter_map(|(scope, item)| {
			let (call_notes, _, item) = Expr::peel_meta(item);
			let item = match &item.0 {
				Expr::MacroCall { args, .. } => args.first()?,
				_ => item,
			};
			let (notes, _, def) = Expr::peel_meta(item);
			let name = def.0.def_name()?.to_string();
			let mut notes = [call_notes, notes, out.annotations.get(&name).map_or(&[], Vec::as_slice)].concat();
			notes.iter_mut().for_each(|note| resolve(note, scope));
			let def = if notes.is_empty() {
				def.clone()
			} else {
				(Expr::Annotated(notes, Box::new(def.clone())), def.1)
			};
			Some((name, def, scope))
		});

		let mut defs: Vec<_> = defs.collect();

		// find type name defs, across modules
		let keys: HashSet<_> = defs.iter().map(|d| d.0.clone()).collect();
		for (name, def, scope) in &mut defs {
			def.0.walk(&mut |e| {
				if let Expr::StructDef(StructDef { fields, .. }) = e {
					let notes = fields.iter_mut().flat_map(|f| &mut f.annotations);
					notes.for_each(|note| resolve(note, scope));
					for default in fields.iter_mut().filter_map(|f| f.default.as_mut()) {
						*default = (Expr::Resolved(name.clone(), Box::new(default.clone())), default.1);
					}
				}

				for t in e.types() {
					t.walk_mut(&mut |t| match t {
						TypeExpr::Name(n) if let Some(key) = keys.get(&scope.qualify_name(n)) => {
							*t = TypeExpr::Resolved(key.clone())
						}
						TypeExpr::Generic(n, args) if let Some(key) = keys.get(&scope.qualify_name(n)) => {
							*t = TypeExpr::ResolvedGeneric(key.clone(), std::mem::take(args))
						}
						_ => {}
					});
				}
			});
		}
		let defs = defs.into_iter().map(|(name, def, _)| (name, def));
		let claims = out.items().flat_map(|(scope, item)| match &Expr::peel_meta(item).2.0 {
			Expr::Claim(Claim { typ, traits, .. }) => (traits.iter())
				.map(|t| (scope.qualify_name(typ), scope.qualify_name(&t.0)))
				.collect(),
			_ => vec![],
		});
		CLAIMS.set(claims.collect());

		DEFS.set((Scope::default(), String::new(), defs.collect(), ex.publics.clone()));

		for m in &mut out.modules {
			for item in std::mem::take(&mut m.items) {
				let def = |a: &Spanned<Expr>| Expr::peel_meta(a).2.0.def_name().is_some();
				let bare = &Expr::peel_meta(&item).2.0;
				if attrs && !matches!(bare, Expr::MacroCall { args, .. } if args.first().is_some_and(def)) {
					m.items.push(item);
					continue;
				}

				let macro_call = matches!(item.0, Expr::MacroCall { .. });
				let call = macro_call && m.name != "main";
				let mut expanded = vec![item];
				ex.expand(List(&mut expanded), &m.scope, 0)?;

				// shed hygiene from top-level binds
				let shed: HashSet<_> = (expanded.iter().filter(|_| macro_call))
					.filter_map(|it| match &Expr::peel_meta(it).2.0 {
						Expr::Bind { mutable: false, name, .. } if name.contains('#') => Some(name.clone()),
						_ => None,
					})
					.collect();
				for (e, _) in expanded.iter_mut().filter(|_| macro_call) {
					e.walk(&mut |x| match x {
						Expr::Ident(n) | Expr::Bind { name: n, .. } if shed.contains(n) => {
							n.truncate(n.find('#').unwrap())
						}
						_ => {}
					});
				}

				// add module prefixes
				let defs = expanded.iter_mut().filter(|_| call).filter_map(|it| wrapped_def(&mut it.0));
				for (public, name) in defs.filter(|(_, name)| module_of(name).is_none()) {
					let bare = std::mem::replace(name, format!("{}::{name}", m.name));
					m.scope
						.files
						.iter_mut()
						.for_each(|(_, file)| _ = file.env.insert(bare.clone(), name.clone()));
					if let Some(vis) = public {
						ex.publics.vis.insert(name.clone(), vis);
					}
				}

				// the loader keyed claims before expansion
				for it in expanded.iter_mut().filter(|_| call) {
					m.scope.key_claim(it);
				}
				for it in expanded.iter().filter(|_| macro_call) {
					out.consts.extend(m.scope.const_bind(&Expr::peel_meta(it).2.0, &out.consts));
				}

				m.items.append(&mut expanded);
			}
			m.items.append(&mut ex.hoisted);
		}
	}

	out.publics = ex.publics;
	out.check_selected(&selected, |q| ex.macros.contains_key(q))?;
	Ok((out, ex.stage0))
}

// Resolve a note's name through the scope that wrote it.
fn resolve(note: &mut Spanned<Expr>, scope: &Scope) {
	if let Some(key) = super::ann_names(scope, std::slice::from_ref(note)).pop() {
		*note = (Expr::Resolved(key, Box::new(note.clone())), note.1);
	}
}

// A quote template.
struct Template {
	stmts: Vec<Spanned<Expr>>,
	names: Vec<String>,
	bound: HashSet<String>,
}

static HYGIENE: AtomicUsize = AtomicUsize::new(0);

thread_local! {
	static ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
	pub(crate) static DEFS: RefCell<(Scope, String, Vec<Def>, Publics)> = RefCell::default();
	static CLAIMS: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

// name, def
type Def = (String, Spanned<Expr>);

// Record a macro-run failure, carrying on with `stand_in`.
fn flag<T>(msg: &str, stand_in: T) -> T {
	ERROR.with_borrow_mut(|e| {
		e.get_or_insert_with(|| msg.to_string());
	});
	stand_in
}

// One unquote site in a template.
pub(crate) enum Slot {
	Name(String),
	Expr(Spanned<Expr>),
	Splat(Spanned<Expr>),
}

impl Slot {
	// Names a pattern capture, and whether it holds one Ast as opposed to an array of them.
	pub(crate) fn capture(&self) -> Option<(&str, bool)> {
		match self {
			Slot::Name(name) => Some((name, true)),
			Slot::Splat((Expr::Ident(name), _)) => Some((name, false)),
			_ => None,
		}
	}
}

// An instantiation argument.
// One Ast, or a splat's `[]Ast` elements.
enum Arg<'a> {
	Ast(&'a Spanned<Expr>),
	Seq(Vec<Spanned<Expr>>),
}

fn push_name(slots: &mut Vec<Slot>, n: &str) {
	if !slots.iter().any(|s| matches!(s, Slot::Name(m) if m == n)) {
		slots.push(Slot::Name(n.to_string()));
	}
}

// Collect a template's unquote slots and binders, pulling unquote expressions out into slots.
fn scan(e: &mut Expr, slots: &mut Vec<Slot>, bound: &mut HashSet<String>) {
	match e {
		Expr::Quote(_) => return,
		Expr::Unquote(n) => push_name(slots, n),
		Expr::UnquoteExpr(inner) | Expr::UnquoteSplat(inner) => {
			let taken = std::mem::replace(inner.as_mut(), (Expr::Unquote(String::new()), Span::default()));
			let (key, slot) = match e {
				Expr::UnquoteSplat(_) => (format!("...{}", slots.len()), Slot::Splat(taken)),
				_ => (slots.len().to_string(), Slot::Expr(taken)),
			};
			slots.push(slot);
			*e = Expr::Unquote(key);
		}
		Expr::UnquoteBind(binder, bind) => {
			let placeholder = (Expr::Unquote(String::new()), Span::default());
			if let Some(name) = name_slot(&mut bind.0) {
				*name = format!("%{}", slots.len());
			}
			slots.push(Slot::Expr(std::mem::replace(binder.as_mut(), placeholder)));
			*e = std::mem::replace(&mut bind.0, Expr::Unquote(String::new()));
		}
		_ => {
			if let Some(n) = name_slot(e).and_then(|n| n.strip_prefix('%')) {
				push_name(slots, n);
			}
			if let Expr::Fn(Func { params, .. }) | Expr::AnonFn { params, .. } = e {
				params
					.iter()
					.filter_map(|p| p.name.strip_prefix('%'))
					.for_each(|n| push_name(slots, n));
			}
		}
	}
	for_binders(e, &mut |n| {
		bound.insert(n.clone());
	});
	e.for_children(|c| match c {
		List(list) => list.iter_mut().for_each(|(e, _)| scan(e, slots, bound)),
		One((e, _)) => scan(e, slots, bound),
	});
}

// Leak a quote as a template.
pub(crate) fn register(stmts: &[Spanned<Expr>]) -> (usize, Vec<Slot>) {
	let mut stmts = stmts.to_vec();
	let (mut slots, mut bound) = (Vec::new(), HashSet::new());
	for (e, _) in &mut stmts {
		scan(e, &mut slots, &mut bound);
	}

	bound.remove("_");

	let names = slots
		.iter()
		.enumerate()
		.map(|(i, s)| match s {
			Slot::Name(n) => n.clone(),
			Slot::Expr(_) => i.to_string(),
			Slot::Splat(_) => format!("...{i}"),
		})
		.collect();

	let tpl = Template { names, stmts, bound };
	(leak(tpl) as usize, slots)
}

// Fill a template copy, suffixing its own binders for good hygiene (see what I did there?).
fn fill(e: &mut Spanned<Expr>, bound: &HashSet<String>, args: &HashMap<&str, Arg>, suffix: usize) {
	if let Expr::Unquote(name) = &e.0 {
		match &args[name.as_str()] {
			Arg::Ast((v, span)) => *e = (v.clone(), if *span == Span::default() { e.1 } else { *span }),
			Arg::Seq(_) => e.0 = flag("%{..} spread needs a sequence position", Expr::Tuple(vec![])),
		}
		return;
	}

	let rename = &mut |n: &mut String| {
		if bound.contains(n.as_str()) {
			*n = format!("{n}#{suffix}");
		}
	};

	for_binders(&mut e.0, rename);
	for t in e.0.types() {
		t.walk_mut(&mut |t| {
			if let TypeExpr::Name(n) = t {
				rename(n)
			}
		});
	}

	match &mut e.0 {
		Expr::Ident(n)
		| Expr::StructLit { name: n, .. }
		| Expr::Call { name: n, .. }
		| Expr::FieldAssign { name: n, .. }
		| Expr::DerefAssign { name: n, .. }
		| Expr::IndexAssign { name: n, .. }
		| Expr::Append { name: n, .. }
		| Expr::MapDelete { name: n, .. } => rename(n),
		Expr::PatBind { pat, mutable: None, .. } => pat_names(pat).into_iter().for_each(&mut *rename),
		Expr::AnonFn { captures: Some(list), .. } => {
			for c in list {
				let (Capture::ReadOnly(n) | Capture::Mut(n) | Capture::Move(n)) = c;
				rename(n);
			}
		}
		_ => {}
	}

	if let Some(name) = name_slot(&mut e.0)
		&& let Some(param) = name.strip_prefix('%')
	{
		match &args[param] {
			Arg::Ast((Expr::Ident(n), _)) => *name = n.clone(),
			_ => flag("a `%name` binder needs a plain name argument", ()),
		}
	}

	match &mut e.0 {
		Expr::Fn(Func { params, params_tuple, ret, .. }) | Expr::AnonFn { params, params_tuple, ret, .. } => {
			fill_sig(params, ret.as_deref_mut(), args);
			*params_tuple |= params.len() != 1;
		}
		Expr::StructDef(StructDef { fields, .. }) => fill_sig(fields, None, args),
		_ => e.0.types().into_iter().for_each(|t| fill_type(t, args)),
	}

	match &mut e.0 {
		Expr::Call { args: list, .. }
		| Expr::MacroCall { args: list, .. }
		| Expr::EnumShorthand { args: list, .. }
		| Expr::Array(list)
		| Expr::DotArray(_, list)
		| Expr::DotTuple(list) => splice(list, bound, args, suffix),
		Expr::MethodCall { recv, args: list, .. } | Expr::Apply { callee: recv, args: list } => {
			fill(recv, bound, args, suffix);
			splice(list, bound, args, suffix);
		}
		Expr::StructLit { fields, .. } | Expr::Tuple(fields) if fields.iter().all(|(n, _)| n.is_none()) => {
			let mut list = fields.drain(..).map(|(_, v)| v).collect();
			splice(&mut list, bound, args, suffix);
			*fields = (list.into_iter())
				.map(|v| match (v.0.assign_name().cloned(), v.0) {
					(Some(name), Expr::Assign { value, .. }) => (Some(name), *value),
					(_, e) => (None, (e, v.1)),
				})
				.collect();
		}
		Expr::Quote(stmts) => stmts.iter_mut().for_each(|(s, _)| rename_nested(s, 1, rename)),
		_ => e.0.for_children(|c| match c {
			List(list) => splice(list, bound, args, suffix),
			One(one) => fill(one, bound, args, suffix),
		}),
	}

	if let Expr::Match { arms, .. } = &mut e.0 {
		spread_arms(arms);
	}

	// spliced `name = value` args join the named-args record
	if let Expr::Call { args: list, .. } | Expr::MacroCall { args: list, .. } | Expr::MethodCall { args: list, .. } =
		&mut e.0
		&& let Some(at) = list.iter().position(|a| matches!(a.0, Expr::Assign { .. }))
	{
		let span = list[at].1;
		let named = list.split_off(at).into_iter().flat_map(|arg| match arg.0 {
			Expr::Assign { key, value } => vec![(*key, *value)],
			Expr::Record(entries) => entries,
			_ => flag("positional args go before named args", vec![]),
		});
		list.push((Expr::Record(named.collect()), span));
	}

	// spliced entries make an array a map
	if let Expr::Array(list) = &mut e.0
		&& let Some((Expr::Assign { .. }, _)) = list.first()
	{
		let entries = list.drain(..).flat_map(|(item, _)| match item {
			Expr::Assign { key, value } => Some((*key, *value)),
			_ => flag("every map entry needs a key", None),
		});
		e.0 = Expr::Map(entries.collect());
	}

	stack_notes(&mut e.0);
	splice_variants(&mut e.0);
}

// Rename the template's binders unquoted by a nested quote.
fn rename_nested(e: &mut Expr, depth: usize, rename: &mut impl FnMut(&mut String)) {
	let depth = match e {
		Expr::Ident(n) if depth == 0 => return rename(n),
		Expr::Unquote(n) if depth == 1 => return rename(n),
		Expr::UnquoteExpr(_) | Expr::UnquoteSplat(_) if depth > 0 => depth - 1,
		Expr::Quote(_) => depth + 1,
		_ => depth,
	};
	e.for_children(|c| match c {
		List(list) => list.iter_mut().for_each(|(e, _)| rename_nested(e, depth, rename)),
		One((e, _)) => rename_nested(e, depth, rename),
	});
}

// Merge notes stacked on an already annotated def into one list.
fn stack_notes(e: &mut Expr) {
	if let Expr::Annotated(anns, inner) = e
		&& let Expr::Annotated(more, def) = &mut inner.0
	{
		anns.append(more);
		**inner = std::mem::replace(def, empty());
	}
}

// Splice arm spreads.
pub(super) fn spread_arms(arms: &mut Vec<MatchArm>) {
	*arms = std::mem::take(arms)
		.into_iter()
		.flat_map(|a| match a.patterns.is_empty() {
			false => vec![a],
			true => (a.body.into_iter())
				.flat_map(|e| if let Expr::Block(v) = e.0 { v } else { vec![e] })
				.filter_map(|(e, _)| match e {
					Expr::Arm(arm) => Some(arm),
					_ => flag("a match arm spread needs `pattern => body` Asts", None),
				})
				.collect(),
		})
		.collect();
}

// A `name: Type` param Ast.
fn to_param(hole: &Param, a: &Spanned<Expr>) -> Param {
	let mut p = hole.clone();
	let (notes, _, mut e) = Expr::peel_meta(a);

	if let Expr::ArgMod(access, inner) = &e.0 {
		(p.access, e) = (*access, inner);
	}

	if let Expr::Bind { name, typ: Some(t), value, .. } = &e.0 {
		p.name = name.split('#').next().unwrap_or(name).into();
		(p.typ, p.default) = (t.0.clone(), value.as_deref().cloned());
		p.annotations.extend_from_slice(notes);
	} else {
		flag("a param hole needs a `name: Type` Ast", ());
	}

	p
}

// The slot a type hole names.
fn hole_key(t: &TypeExpr) -> Option<&str> {
	match t {
		TypeExpr::Unquote((Expr::Unquote(k), _)) => Some(k),
		_ => None,
	}
}

// Fill every type hole with the type named by its argument.
fn fill_type(t: &mut TypeExpr, args: &HashMap<&str, Arg>) {
	t.walk_mut(&mut |t| {
		let Some(k) = hole_key(t) else { return };
		match &args[k] {
			Arg::Ast(a) if let Some(named) = TypeExpr::from_expr(&a.0) => *t = named,
			_ => flag("a type hole needs an Ast naming a type", ()),
		}
	});
}

// Fill a signature.
fn fill_sig(params: &mut Vec<Param>, ret: Option<&mut Spanned<TypeExpr>>, args: &HashMap<&str, Arg>) {
	let mut out = Vec::with_capacity(params.len());
	for mut p in params.drain(..) {
		match hole_key(&p.typ).filter(|_| p.name.is_empty()) {
			Some(k) => match &args[k] {
				Arg::Ast(a) => out.push(to_param(&p, a)),
				Arg::Seq(v) => out.extend(v.iter().map(|a| to_param(&p, a))),
			},
			None => {
				if let Some(k) = p.name.strip_prefix('%') {
					match &args[k] {
						Arg::Ast((Expr::Ident(n), _)) => p.name = n.clone(),
						_ => flag("a param name hole needs a plain name argument", ()),
					}
				}
				fill_type(&mut p.typ, args);
				out.push(p);
			}
		}
	}
	*params = out;
	ret.into_iter().for_each(|(t, _)| fill_type(t, args));
}

// Promote enum fills to variants.
pub(super) fn splice_variants(e: &mut Expr) {
	if let Expr::EnumDef(EnumDef { variants, fills, .. }) = e {
		let spliced = fills.extract_if(.., |f| {
			matches!(f.0, Expr::Ident(_) | Expr::Call { .. } | Expr::Apply { .. })
		});
		variants.extend(spliced.map(to_variant));
	}
}

// A `Name` or `Name(Type)` Ast spliced into an enum body.
fn to_variant((e, span): Spanned<Expr>) -> EnumVariant {
	let (name, args) = match e {
		Expr::Call { name, args, .. } => (name, args),
		Expr::Ident(name) => (name, vec![]),
		Expr::Apply { callee, args } => (to_variant(*callee).name, args),
		_ => unreachable!(),
	};
	let payload: Vec<_> = args.iter().filter_map(|a| Some((TypeExpr::from_expr(&a.0)?, a.1))).collect();
	if payload.len() != args.len() {
		flag("an enum variant payload needs Asts naming types", ());
	}
	EnumVariant {
		name,
		span,
		payload,
		..Default::default()
	}
}

// Walk a sequence position, splicing `%{..expr}` slots in verbatim and filling everything else.
fn splice(list: &mut Vec<Spanned<Expr>>, bound: &HashSet<String>, args: &HashMap<&str, Arg>, suffix: usize) {
	let mut i = 0;
	while i < list.len() {
		if let Expr::Unquote(n) = &list[i].0
			&& let Arg::Seq(items) = &args[n.as_str()]
		{
			let items = items.clone();
			let n = items.len();
			list.splice(i..i + 1, items);
			i += n;
		} else {
			fill(&mut list[i], bound, args, suffix);
			i += 1;
		}
	}
}

// Instantiate the template at `tpl` with borrowed `args`, by position against its unquote names.
pub(crate) extern "C" fn rt_quote(tpl: usize, args: *const *mut Spanned<Expr>, len: usize) -> *mut Spanned<Expr> {
	// SAFETY: `tpl` was leaked by `register`.
	let tpl = unsafe { &*(tpl as *const Template) };
	let args = if len == 0 {
		&[]
	} else {
		unsafe { std::slice::from_raw_parts(args, len) }
	};
	let suffix = HYGIENE.fetch_add(1, Ordering::Relaxed) + 1;
	let map: HashMap<&str, Arg> = tpl
		.names
		.iter()
		.zip(args)
		.map(|(n, &p)| {
			let arg = if n.starts_with("...") {
				// SAFETY: the lowerer passes a `[]Ast` header for splat slots
				let elems = unsafe { runtime::array_elems(p.cast()) };
				let quotes = elems.iter().map(|&q| unsafe { (*(q as *mut Spanned<Expr>)).clone() });
				Arg::Seq(quotes.flat_map(stmts_of).collect())
			} else {
				Arg::Ast(unsafe { &*p })
			};
			(n.as_str(), arg)
		})
		.collect();
	let mut stmts = tpl.stmts.clone();
	splice(&mut stmts, &tpl.bound, &map, suffix);
	leak(one(stmts, Span::default()))
}

// Move template fn literals to the call site.
fn pin(e: &mut Spanned<Expr>, call: Span) {
	if matches!(e.0, Expr::AnonFn { .. }) && (e.1.start < call.start || e.1.end > call.end) {
		e.1 = call;
	}
	e.0.for_children(|c| match c {
		List(list) => list.iter_mut().for_each(|e| pin(e, call)),
		One(e) => pin(e, call),
	});
}

// The unit Ast handed back by a failed macro op.
fn empty() -> Spanned<Expr> {
	(Expr::Tuple(vec![]), Span::default())
}

// Box a value for compiled code to hold.
fn leak<T>(v: T) -> *mut T {
	Box::into_raw(Box::new(v))
}

// Wrap loose stmts into a block when more than one.
pub(crate) fn one(mut stmts: Vec<Spanned<Expr>>, span: Span) -> Spanned<Expr> {
	match stmts.len() {
		1 => stmts.pop().unwrap(),
		_ => (Expr::Block(stmts), span),
	}
}

fn stmts_of(quote: Spanned<Expr>) -> Vec<Spanned<Expr>> {
	match quote {
		(Expr::Block(stmts), span) if span == Span::default() => stmts,
		lone => vec![lone],
	}
}

// Match a template's pattern against `subject`, leaking each `%name` capture into `outs`.
pub(crate) extern "C" fn rt_quote_match(tpl: usize, subject: *mut Spanned<Expr>, outs: *mut *mut Spanned<Expr>) -> i64 {
	// SAFETY: `tpl` was leaked by `register`, `subject` by the caller's Ast value.
	let (tpl, subj) = unsafe { (&*(tpl as *const Template), &*subject) };

	let subj = match tpl.stmts[0].0 {
		Expr::Annotated(..) | Expr::Pub(..) => subj,
		_ => Expr::peel_meta(subj).2,
	};

	let mut binds = Vec::new();
	if !unify(&tpl.stmts[0], subj, &mut binds) {
		return 0;
	}

	for (i, (bind, name)) in binds.into_iter().zip(&tpl.names).enumerate() {
		let ptr = match bind {
			bind if name.starts_with("...") => {
				let elems: Vec<i64> = stmts_of(bind).into_iter().map(|e| leak(e) as i64).collect();
				runtime::array_of(&elems, 8).cast_mut().cast()
			}
			bind => leak(bind),
		};
		unsafe { *outs.add(i) = ptr };
	}

	1
}

// Take child subtrees of an expression, leaving placeholders.
fn split(mut e: Expr) -> (String, Vec<Vec<Spanned<Expr>>>) {
	let mut kids = match &mut e {
		Expr::StructDef(StructDef { fields, .. }) => vec![fields.drain(..).map(|f| (field_ast(&f), f.span)).collect()],
		Expr::Fn(func) => {
			func.params_tuple = false;
			let ret = func.ret.take().map(|t| match hole_key(&t.0) {
				Some(key) => (Expr::Unquote(key.into()), t.1),
				None => (Expr::TypePat(t.0), t.1),
			});
			let params = func.params.drain(..).map(|f| (field_ast(&f), f.span)).collect();
			vec![params, ret.into_iter().collect()]
		}
		Expr::Call { args, .. } | Expr::MacroCall { args, .. } | Expr::Array(args) | Expr::DotTuple(args) => {
			vec![std::mem::take(args)]
		}
		_ => vec![],
	};
	e.for_children(|c| match c {
		List(list) => kids.push(std::mem::take(list)),
		One(one) => kids.push(vec![std::mem::replace(one, empty())]),
	});
	(format!("{e:?}"), kids)
}

// Unify a sequence.
fn unify_seq(pats: &[Spanned<Expr>], subjs: &[Spanned<Expr>], binds: &mut Vec<Spanned<Expr>>) -> bool {
	let mut subjs = subjs.to_vec();
	if let Some((Expr::Unquote(key), _)) = pats.last()
		&& key.starts_with("...")
		&& pats.len() <= subjs.len() + 1
	{
		let rest = subjs.split_off(pats.len() - 1);
		subjs.push((Expr::Block(rest), Span::default()));
	}
	pats.len() == subjs.len() && pats.iter().zip(&subjs).all(|(p, s)| unify(p, s, binds))
}

// Structurally unify a quote pattern against a runtime Ast, capturing `%name` holes.
fn unify(pat: &Spanned<Expr>, subj: &Spanned<Expr>, binds: &mut Vec<Spanned<Expr>>) -> bool {
	if matches!(pat.0, Expr::Unquote(_)) {
		binds.push(subj.clone());
		return true;
	}
	let (mut pat_expr, mut subj_expr) = (pat.0.clone(), subj.0.clone());
	if let Some(hole) = name_slot(&mut pat_expr).filter(|n| n.starts_with('%'))
		&& let Some(name) = name_slot(&mut subj_expr)
	{
		binds.push((Expr::Ident(std::mem::take(name)), subj.1));
		hole.clear();
	}
	if let (Expr::Bind { typ: Some(hole), .. }, Expr::Bind { typ: Some(typ), .. }) = (&mut pat_expr, &subj_expr)
		&& hole_key(&hole.0).is_some()
	{
		binds.push((Expr::TypePat(typ.0.clone()), typ.1));
		*hole = typ.clone();
	}
	let ((ph, pk), (sh, sk)) = (split(pat_expr), split(subj_expr));
	ph == sh && pk.iter().zip(&sk).all(|(p, s)| unify_seq(p, s, binds))
}

pub(crate) extern "C" fn rt_ast_lit(tag: i64, bits: i64) -> *mut Spanned<Expr> {
	leak((super::comp::scalar(tag, bits), Span::default()))
}

#[unsafe(export_name = "oi_ast_ident")]
pub(crate) extern "C" fn rt_ast_ident(s: *const runtime::StrHeader) -> *mut Spanned<Expr> {
	let name = unsafe { runtime::str_string(s) };
	leak((Expr::Ident(name), Span::default()))
}
#[unsafe(export_name = "oi_ast_gensym")]
pub(crate) extern "C" fn rt_ast_gensym(s: *const runtime::StrHeader) -> *mut Spanned<Expr> {
	let prefix = unsafe { runtime::str_string(s) };
	let n = HYGIENE.fetch_add(1, Ordering::Relaxed) + 1;
	leak((Expr::Ident(format!("{prefix}#{n}")), Span::default()))
}
#[unsafe(export_name = "oi_ast_parse")]
pub(crate) extern "C" fn rt_ast_parse(s: *const runtime::StrHeader) -> *mut Spanned<Expr> {
	let src = unsafe { runtime::str_string(s) };
	let base = crate::diagnostics::push_fragment(src.clone());
	let node = match crate::loader::parse_file("", &src, base, &HashSet::new()) {
		Ok(stmts) => one(stmts, Span::default()),
		Err(ds) => flag(ds.first().map_or("parse failed", Diagnostic::message), empty()),
	};
	leak(node)
}
#[unsafe(export_name = "oi_ast_def")]
pub(crate) extern "C" fn rt_ast_def(a: *mut Spanned<Expr>) -> *mut Spanned<Expr> {
	let def = DEFS.with_borrow(|(scope, _, defs, _)| {
		let (name, args) = match unsafe { &(*a).0 } {
			Expr::TypePat(TypeExpr::Tuple(_)) => return Some(unsafe { (*a).clone() }),
			Expr::Resolved(q, _) => (q.clone(), &[][..]),
			Expr::TypePat(TypeExpr::Generic(q, args) | TypeExpr::ResolvedGeneric(q, args)) => (q.clone(), &args[..]),
			e => (scope.qualify_name(&place_key(e).unwrap_or_default()), &[][..]),
		};
		let mut def = defs.iter().find(|d| d.0 == name)?.1.clone();
		def.0.walk(&mut |e| {
			if let Expr::StructDef(StructDef { type_params, .. }) = e
				&& !args.is_empty()
			{
				let params = std::mem::take(type_params).into_iter().map(|p| p.name);
				let by: Vec<_> = params.zip(args.iter().cloned()).collect();
				e.types().into_iter().for_each(|t| *t = super::subst(t, &by));
			}
		});
		Some(def)
	});
	leak(def.unwrap_or_else(|| flag("`def` needs the name of a definition", empty())))
}
#[unsafe(export_name = "oi_ast_defs")]
pub(crate) extern "C" fn rt_ast_defs(note: *mut Spanned<Expr>) -> *const runtime::Header {
	let defs = DEFS.with_borrow(|(scope, module, defs, publics)| {
		let note = match unsafe { &(*note).0 } {
			Expr::Resolved(q, _) => Some(q.clone()),
			e => place_key(e)
				.filter(|n| !n.is_empty())
				.map(|n| super::ann_names(scope, &[(Expr::Ident(n), Span::default())]).concat()),
		};
		let noted = (defs.iter().filter(|d| sees(module, publics, d)))
			.filter(|(_, def)| note.as_ref().is_none_or(|n| note_keys(def).any(|q| q == n)));
		noted.map(|d| leak(d.1.clone()) as i64).collect::<Vec<_>>()
	});
	runtime::array_of(&defs, 8)
}

// Whether `module` can name a def or defines it or one of its notes.
fn sees(module: &str, publics: &Publics, (key, def): &Def) -> bool {
	let owned = |q: &String| module_of(q).unwrap_or_default() == module;
	publics.is_visible(key, module) || note_keys(def).chain([key]).any(owned)
}

// Return the keys of a def's resolved notes.
fn note_keys(def: &Spanned<Expr>) -> impl Iterator<Item = &String> {
	Expr::peel_meta(def).0.iter().filter_map(|n| match &n.0 {
		Expr::Resolved(q, _) => Some(q),
		_ => None,
	})
}

#[unsafe(export_name = "oi_ast_int")]
pub(crate) extern "C" fn rt_ast_int(a: *mut Spanned<Expr>) -> i64 {
	let (sign, e) = match unsafe { &(*a).0 } {
		Expr::Negative(v) => (-1, &v.0),
		e => (1, e),
	};
	match e {
		Expr::Int(n) if let Some(n) = int_word(sign * n) => n,
		_ => flag("`.int()` needs an Ast holding an Int literal", 0),
	}
}

// A type as an Ast.
pub(super) fn type_ast(t: &TypeExpr) -> Expr {
	match t {
		TypeExpr::Name(n) => Expr::Ident(n.clone()),
		TypeExpr::Resolved(q) => Expr::Resolved(
			q.clone(),
			Box::new((Expr::Ident(display_name(q).into()), Span::default())),
		),
		t => Expr::TypePat(t.clone()),
	}
}

// A field as the Ast a param hole takes.
fn field_ast(f: &Param) -> Expr {
	if let Some(key) = hole_key(&f.typ).filter(|_| f.name.is_empty()) {
		return Expr::Unquote(key.to_string());
	}

	let bind = Expr::Bind {
		mutable: false,
		name: f.name.clone(),
		typ: Some(Box::new((f.typ.clone(), f.span))),
		value: f.default.clone().map(Box::new),
	};
	let bind = match f.access {
		Access::Read => bind,
		access => Expr::ArgMod(access, Box::new((bind, f.span))),
	};

	match f.annotations.is_empty() {
		true => bind,
		false => Expr::Annotated(f.annotations.clone(), Box::new((bind, f.span))),
	}
}

// Ast dispatch for the lowerer.
pub(crate) extern "C" fn rt_ast_method(a: *mut Spanned<Expr>, m: *const runtime::StrHeader, arg: i64) -> i64 {
	let at = |e: Expr, span: Span| leak((e, span)) as i64;
	let ast = |e: Expr| at(e, Span::default());
	let list = |ptrs: Vec<i64>| runtime::array_of(&ptrs, 8) as i64;
	let text = |s: &str| runtime::str_new(runtime::system_allocator(), s.as_bytes()) as i64;
	let asts = |es: &mut dyn Iterator<Item = &Spanned<Expr>>| list(es.map(|e| leak(e.clone()) as i64).collect());
	let pair = |(key, value): &(Spanned<Expr>, Spanned<Expr>)| {
		let (key, value) = (Box::new(key.clone()), Box::new(value.clone()));
		ast(Expr::Assign { key, value })
	};

	let m = unsafe { runtime::str_bytes(m) };
	let (notes, _, (subject, span)) = Expr::peel_meta(unsafe { &*a });
	let subject = match subject {
		Expr::Resolved(_, inner) | Expr::ArgMod(_, inner) => &inner.0,
		subject => subject,
	};

	match (m, subject) {
		(b"notes", _) => asts(&mut notes.iter()),
		(b"start", _) => MAP.with_borrow(|map| map.before(span.start).len() as i64),
		(b"end", _) => MAP.with_borrow(|map| (map.before(span.start).len() + span.end - span.start) as i64),
		(b"doc", _) => MAP.with_borrow(|map| text(&map.docs(span.start).join("\n"))),
		(b"src", _) => MAP.with_borrow(|map| text(map.locate_span(span.into_range()).3)),
		(b"typ", Expr::Bind { typ: Some((t, _)), .. } | Expr::Fn(Func { ret: Some((t, _)), .. })) => ast(type_ast(t)),
		(b"typ", Expr::TypePat(TypeExpr::Array(t) | TypeExpr::FixedArray(t, _))) => ast(type_ast(t)),
		(b"typ", Expr::Fn(Func { ret: None, .. })) => ast(Expr::TypePat(TypeExpr::Tuple(vec![]))),
		(b"typ", _) => flag("this Ast has no type", leak(empty()) as i64),
		(b"len", Expr::TypePat(TypeExpr::FixedArray(_, n))) => ast(n.0.clone()),
		(b"kind", e) => {
			let name = match e {
				Expr::StructDef(_) => "struct".into(),
				Expr::EnumDef(_) => "enum".into(),
				Expr::TraitDef(_) => "trait".into(),
				Expr::TypeAlias { .. } => "alias".into(),
				Expr::TypePat(t) => format!("{t:?}"),
				e => format!("{e:?}"),
			};
			ast(Expr::Ident(name.split(['(', ' ']).next().unwrap().to_lowercase()))
		}
		(b"str", e) => {
			let lit = |e: &Expr, quoted: bool| match e {
				Expr::String(s) if quoted => format!("{s:?}"),
				Expr::Ident(s) | Expr::String(s) | Expr::Atom(s) => s.clone(),
				Expr::EnumShorthand { variant, args: [] } => variant.clone(),
				Expr::Int(n) => n.to_string(),
				Expr::Float(n) => n.to_string(),
				Expr::Bool(b) => b.to_string(),
				Expr::Negative(v) if let Expr::Int(n) = v.0 => (-n).to_string(),
				Expr::Negative(v) if let Expr::Float(n) = v.0 => (-n).to_string(),
				_ => flag("`.str()` needs an Ast holding a name or literal", String::new()),
			};
			text(&match e {
				Expr::Assign { key, value } => format!("{} = {}", lit(&key.0, true), lit(&value.0, true)),
				e => lit(e, false),
			})
		}
		(
			b"name",
			Expr::StructDef(StructDef { name, .. })
			| Expr::EnumDef(EnumDef { name, .. })
			| Expr::TypeAlias { name, .. }
			| Expr::TraitDef(TraitDef { name, .. })
			| Expr::Call { name, .. }
			| Expr::MacroCall { name, .. }
			| Expr::Bind { name, .. }
			| Expr::Fn(Func { name, .. })
			| Expr::Claim(Claim { typ: name, .. })
			| Expr::StructLit { name, .. },
		) => ast(Expr::Ident(name.clone())),
		(b"name", ident @ Expr::Ident(_)) => ast(ident.clone()),
		(b"name", Expr::Atom(variant) | Expr::EnumShorthand { variant, .. }) => ast(Expr::Ident(variant.clone())),
		(b"name", _) => flag("this Ast has no name", leak(empty()) as i64),
		(b"items", Expr::Array(v) | Expr::DotArray(_, v) | Expr::Block(v) | Expr::Claim(Claim { fills: v, .. })) => {
			asts(&mut v.iter())
		}
		(b"items", Expr::Map(named)) => list(named.iter().map(pair).collect()),
		(b"items", Expr::Call { args, .. } | Expr::MacroCall { args, .. }) => {
			let entries = args.iter().flat_map(|arg| match &arg.0 {
				Expr::Record(named) => named.iter().map(pair).collect(),
				_ => vec![leak(arg.clone()) as i64],
			});
			list(entries.collect())
		}
		(b"items", Expr::StructDef(StructDef { fields, .. }) | Expr::Fn(Func { params: fields, .. })) => {
			list(fields.iter().map(|f| at(field_ast(f), f.span)).collect())
		}
		(b"items", Expr::TypePat(TypeExpr::Tuple(slots))) => {
			let field =
				|(i, (_, typ)): (usize, &(_, TypeExpr))| field_ast(&Param::new(i.to_string(), typ.clone(), *span));
			list((slots.iter().enumerate()).map(|slot| at(field(slot), *span)).collect())
		}
		(b"items", Expr::StructLit { fields, .. }) => {
			let entries = (fields.iter().cloned()).map(|(name, value)| match (name, Box::new(value)) {
				(Some(name), value) => pair(&((Expr::Ident(name), value.1), *value)),
				(None, value) => Box::into_raw(value) as i64,
			});
			list(entries.collect())
		}
		(b"items", Expr::Bind { value, .. }) => asts(&mut value.iter().map(|v| &**v)),
		(b"items", Expr::Arm(arm)) => list(vec![
			leak(arm.patterns[0].clone()) as i64,
			leak((Expr::Block(arm.body.clone()), *span)) as i64,
		]),
		(b"items", Expr::EnumDef(EnumDef { variants, .. })) => {
			list(variants.iter().map(|v| at(Expr::Ident(v.name.clone()), v.span)).collect())
		}
		(b"items", _) => flag("this Ast has no items", list(vec![])),
		(
			b"fills",
			Expr::StructDef(StructDef { fills, .. })
			| Expr::EnumDef(EnumDef { fills, .. })
			| Expr::Claim(Claim { fills, .. }),
		) => asts(&mut fills.iter()),
		(b"fills", _) => flag("this Ast has no fills", list(vec![])),
		(b"claims" | b"embeds" | b"claimants" | b"embedders", e) => DEFS.with_borrow(|(_, module, defs, publics)| {
			let key = e.def_name().unwrap_or_default();
			let embeds = |def: &Expr, key: &str| {
				let field =
					|f: &Param| f.name == display_name(key) && matches!(&f.typ, TypeExpr::Resolved(k) if k == key);
				matches!(def, Expr::StructDef(s) if s.fields.iter().any(field))
			};
			CLAIMS.with_borrow(|claims| {
				let related = |(name, def): &&Def| match m {
					b"claims" => claims.contains(&(key.into(), name.clone())),
					b"embeds" => embeds(e, name),
					b"claimants" => claims.contains(&(name.clone(), key.into())),
					_ => embeds(&Expr::peel_meta(def).2.0, key),
				};
				let seen = defs.iter().filter(|d| sees(module, publics, d)).filter(related);
				list(seen.map(|d| ast(type_ast(&TypeExpr::Resolved(d.0.clone())))).collect())
			})
		}),
		(b"==", Expr::Ident(n)) => {
			let bytes = unsafe { runtime::str_bytes(arg as *const runtime::StrHeader) };
			(n.as_bytes() == bytes) as i64
		}
		(b"==", _) => 0,
		(b"eq", _) => {
			let key = |a: *mut Spanned<Expr>| match &Expr::peel_meta(unsafe { &*a }).2.0 {
				Expr::Resolved(q, _) => Some(q.as_str()),
				e => e.def_name(),
			};
			key(a).is_some_and(|k| key(arg as _) == Some(k)) as i64
		}
		_ => flag("unknown Ast method", leak(empty()) as i64),
	}
}
