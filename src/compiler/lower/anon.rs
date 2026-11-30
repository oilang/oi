use super::*;
use crate::ast::{Capture, Param, rebind_dollar};
use crate::compiler::CONTEXT;

// An anon fn's signature.
pub(super) enum AnonSig<'a> {
	Explicit(&'a Spanned<TypeExpr>),
	Inferred(Typ),
}

impl<'a, M: Module> Translator<'a, M> {
	// Type a returnless fn literal against `params`, inferring its return from the body.
	pub(super) fn anon_hint(&mut self, lit: &Spanned<Expr>, params: Vec<FnParam>) -> Result<Option<Typ>, Diagnostic> {
		if let Some(dot) = dot_fn(lit) {
			return self.anon_hint(&dot, params);
		}
		if let Some(sig) = self.type_method(lit) {
			return Ok(Some(Typ::Fn(params, Box::new(sig.ret))));
		}

		let (names, body) = match &lit.0 {
			Expr::AnonFn { ret: None, params, body, .. } => (&params[..], body),
			Expr::Block(body) => (&[][..], body),
			_ => return Ok(None),
		};

		let ret = self.dead_typ(|s| {
			let locals: Vec<_> = (params.iter())
				.map(|p| Local::plain(s.b.declare_var(cl_type(&p.typ, s.int)), p.typ.clone(), false))
				.collect();
			for (n, local) in names.iter().zip(&locals) {
				s.vars.insert(n.name.clone(), local.clone());
			}
			let outer = std::mem::replace(&mut s.params, locals);
			s.bind_dollar(params.len() != 1);
			s.params = outer;
			s.expr(&(Expr::Block(body.clone()), lit.1))
		})?;
		Ok(Some(Typ::Fn(params, Box::new(ret))))
	}

	// The method that `T.m` names on type `T`.
	pub(super) fn type_method(&mut self, expr: &Spanned<Expr>) -> Option<FnSig> {
		let Expr::Field { tuple, field } = &expr.0 else {
			return None;
		};
		let Expr::Ident(name) = &tuple.0 else { return None };

		let recv = (!self.vars.contains_key(name)).then(|| self.types.named(name, tuple.1).ok())??;
		self.resolve_method(&recv, field)
	}

	// Declare an anon fn literal, with the FuncId of its code.
	pub(super) fn declare_anon_fn(
		&mut self,
		captures: &Option<Vec<Capture>>,
		params: &[Param],
		params_tuple: bool,
		sig: AnonSig,
		body: &[Spanned<Expr>],
		span: Span,
	) -> Result<(TypedVal, FuncId), Diagnostic> {
		if let Some(p) = params.iter().find(|p| p.default.is_some()) {
			let msg = "default params are only supported on named fns";
			return fail(msg, p.span, "remove the default");
		}
		let self_name = self.self_name.take();
		let inferred;
		let captures: &[Capture] = match captures {
			Some(list) => list,
			None => {
				let mut used = HashSet::new();
				body.iter().for_each(|(stmt, _)| stmt.idents(&mut used));
				let mut names: Vec<_> = (used.into_iter())
					.filter(|n| n != CTX && self.vars.contains_key(n) && !params.iter().any(|p| &p.name == n))
					.collect();
				names.sort();
				inferred = names.into_iter().map(Capture::ReadOnly).collect::<Vec<_>>();
				&inferred
			}
		};
		if self.pure && !captures.is_empty() {
			let msg = "a `@pure` fn can't capture";
			return fail(msg, span, "it only sees its params");
		}

		let isolated = std::mem::take(&mut self.isolated);
		let owned = |c: &Capture| matches!(c, Capture::Move(_)) || (isolated && matches!(c, Capture::ReadOnly(_)));
		let (mut resolved, mut depth) = (Vec::with_capacity(captures.len()), None);
		for c in captures {
			let (name, boxed) = match c {
				Capture::Mut(name) => (name, true),
				Capture::ReadOnly(name) | Capture::Move(name) => (name, false),
			};
			check_reserved(name, span)?;
			if !owned(c) {
				depth = depth.max(Some(self.vars.depth(name)));
			}

			let local = self.local(name, span.into_range())?;
			if isolated && boxed {
				let msg = format!("`mut {name}` can't cross threads");
				return fail(msg, span, "it shares the binding");
			}
			if isolated && let Some(t) = self.types.unisolated(&local.typ, &mut Vec::new()) {
				return fail(format!("`{t}` can't cross threads"), span, format!("captures `{name}`"));
			}
			let val = match c {
				Capture::Mut(_) => self.box_local(name, &local, span.into_range())?,
				Capture::Move(_) => {
					// a moved inline value leaves the frame with the env
					let val = self.move_local(name, &local, span.into_range())?;
					self.heap_move(val, &local.typ)
				}
				Capture::ReadOnly(_) if isolated => {
					let val = self.read_local(&local);
					self.copy_in(val, &local.typ)
				}
				Capture::ReadOnly(_) => self.read_local(&local),
			};
			let val = if isolated { self.unshare(val, &local.typ) } else { val };
			resolved.push((name.clone(), local.typ, boxed, val));
		}

		let (params, params_tuple, ret_te, subst) = match sig {
			AnonSig::Explicit(te) => (params.to_vec(), params_tuple, te.clone(), HashMap::new()),
			AnonSig::Inferred(Typ::Fn(ptyps, ret) | Typ::Closure(ptyps, ret, _)) => {
				let name = |i: usize| format!("${i}");
				if !params.is_empty() && params.len() != ptyps.len() {
					return arity_err("this fn literal", ptyps.len(), params.len(), "param", span);
				}

				// a fn header keeps its names and fills its omitted types from the type sig
				let (params, tuple) = match params.is_empty() {
					true => (
						(ptyps.iter().enumerate())
							.map(|(i, p)| Param {
								access: access_of(&p.typ),
								..Param::new(name(i), TypeExpr::Name(name(i)), span)
							})
							.collect(),
						ptyps.len() != 1,
					),
					false => (
						(params.iter().enumerate())
							.map(|(i, p)| match &p.typ {
								TypeExpr::Name("$?") => Param {
									typ: TypeExpr::Name(name(i)),
									..p.clone()
								},
								_ => p.clone(),
							})
							.collect(),
						params_tuple,
					),
				};

				let subst = (ptyps.iter().enumerate().map(|(i, p)| (name(i), access_peel(&p.typ).clone())))
					.chain([("$ret".into(), *ret)])
					.collect();
				(params, tuple, (TypeExpr::Name("$ret".into()), span), subst)
			}
			AnonSig::Inferred(_) => unreachable!("a fn literal is only inferred against a fn target"),
		};

		// bind a header-less literal's `$` to its `mut` param
		let mut body = body.to_vec();
		if let [param] = &params[..]
			&& param.name == "$0"
			&& param.access == Access::Mut
		{
			body.iter_mut()
				.for_each(|(e, _)| _ = rebind_dollar(e, &Expr::Ident(param.name.clone())));
		}

		// context of the scope
		let base = self.types.named(CONTEXT, span)?;
		let mut needs = false;
		Expr::Block(body.clone()).walk(&mut |e| {
			needs |= match e {
				Expr::Field { tuple, field } => {
					matches!(&tuple.0, Expr::Ident(n) if n == CTX)
						&& !matches!(&base, Typ::Struct(_, fs) if fs.iter().any(|f| f.name == *field))
				}
				Expr::Call { name, .. } => (self.funcs.get(self.qualify(name).as_ref()))
					.is_some_and(|s| s.ctx.as_deref().is_some_and(|c| c != CONTEXT)),
				_ => false,
			}
		});
		let ctx = match (self.anon_ctx.take(), self.vars.get(CTX)) {
			(Some(t), _) => (t != "none").then_some(t),
			(None, Some(l)) if needs => Some(l.typ.key()),
			_ => Some(CONTEXT.into()),
		};

		let def = GenericFnDef {
			params,
			params_tuple,
			ret: Some(Box::new(ret_te)),
			body,
			type_params: vec![],
			captures: resolved.iter().map(|(n, t, boxed, _)| (n.clone(), t.clone(), *boxed)).collect(),
			self_name,
			self_typ: None,
			module: self.types.scope.module.clone(),
			span,
			pure: self.pure,
			default: false,
			ctx,
		};
		let sym = format!("anon${}_{}", span.start, self.out.mono.len());
		if self.c_callback && resolved.is_empty() {
			self.out.roots.push(oi_symbol(&sym));
		}
		let sig = self.declare_instance(&sym, &def, subst)?;
		let params = sig.value_params();
		if resolved.is_empty() {
			let typ = Typ::Fn(params, Box::new(sig.ret.clone()));
			let typ = match self.pure {
				true => Typ::Annotated(vec![role::PURE.path().into()], typ.into()),
				false => sig.ctx_marked(typ),
			};
			return Ok(((self.fn_object(sig.id), typ), sig.id));
		}

		self.out.wanted.push(sig.id);
		let func_ref = self.module.declare_func_in_func(sig.id, self.b.func);
		let addr = self.b.ins().func_addr(self.int, func_ref);
		let slots: Vec<_> = std::iter::once(addr).chain(resolved.iter().map(|r| r.3)).collect();

		let drops: Vec<_> = (captures.iter().zip(&resolved))
			.map(|(c, r)| (r, owned(c) || !r.2 && elem_size(&r.1) > 8))
			.map(|(r, typed)| if typed { r.1.clone() } else { Typ::ISize })
			.collect();
		let thunk = match drops.iter().any(|t| self.slot_owns(t)) {
			false => self.b.ins().iconst(self.int, 0),
			true => {
				let drop = oi_symbol(&format!("{sym}#drop"));
				let slots = std::iter::once(Typ::ISize).chain(drops).map(|t| (None, t)).collect();
				self.out.env_drops.push((drop.clone(), Typ::Tuple(slots)));
				let f = self.import_fn(&drop, &[self.int], None);
				self.b.ins().func_addr(self.int, f)
			}
		};
		let env = self.rc_alloc(self.slots_size(&slots).into(), &[thunk]);
		self.store_slots(env, &slots);

		let mut typ = sig.ctx_marked(Typ::Closure(params, Box::new(sig.ret.clone()), depth));
		if isolated {
			typ = Typ::Annotated(vec![role::ISOLATED.path().into()], typ.into());
		}
		self.temp(env, &typ);
		Ok(((env, typ), sig.id))
	}

	// Run `f` with its fn literals marked as ones C calls.
	pub(super) fn for_c<T>(&mut self, c: bool, f: impl FnOnce(&mut Self) -> T) -> T {
		let outer = std::mem::replace(&mut self.c_callback, c);
		let out = f(self);
		self.c_callback = outer;
		out
	}
}
