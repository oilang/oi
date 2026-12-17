//! Trait declarations and impls checking.

use super::*;
use crate::loader::{fold_const, hook_method, is_hook_trait};

// A trait's qualified supertraits, definition, and defining scope.
pub(crate) type TraitItem<'a> = (Vec<String>, &'a TraitDef, &'a Scope);

// A fill's params, tuple-ness, and return annotation.
pub(crate) type FillSig = (Vec<Param>, bool, TypeSlot);

// A trait impl body.
pub(crate) struct TraitBody<'a> {
	pub span: Span,
	pub typ: &'a str,
	pub trait_name: String,
	pub args: &'a [Spanned<TypeExpr>],
	pub via: Option<&'a str>,
	pub methods: &'a [Spanned<Expr>],
	pub scope: &'a Scope,
}

// Whether a primitive natively satisfies std trait `tn`.
pub(crate) fn builtin_claim(typ: &Typ, tn: &str) -> bool {
	use Typ::*;
	let Some(tn) = role::key(tn) else { return false };
	let int = matches!(typ, Int(_) | UInt(_) | ISize | USize);
	let cmp = matches!(tn, role::EQ | role::CMP | role::PARTIAL_CMP);
	let bitwise = role::BITWISE.contains(&tn);
	match tn {
		role::DISPLAY | role::DEBUG => true,
		role::LENGTH => matches!(typ, Str | Array(_) | FixedArray(..) | Map(..)),
		role::INTEGER => int,
		role::NUMBER => int || matches!(typ, Float(_)),
		role::TUPLE => matches!(typ, Tuple(fs) if !fs.is_empty()),
		_ if cmp || bitwise || matches!(tn.0, "Neg" | "Add" | "Sub" | "Mul" | "Div" | "Mod" | "Pow") => match typ {
			Int(_) => true,
			UInt(_) | ISize | USize => tn != role::NEG,
			Float(_) => tn != role::MOD && !bitwise,
			Bool | Atom => cmp,
			Str => cmp || tn == role::ADD,
			Ast => tn == role::EQ,
			_ => false,
		},
		_ => false,
	}
}

// A trait slot annotated `type` is an associated type, filled per claim as an alias.
pub(crate) fn is_assoc_type(p: &Param) -> bool {
	matches!(&p.typ, TypeExpr::Name("type"))
}

// A claim's associated types, filled or defaulted.
pub(crate) fn claim_assoc(
	fills: &[Spanned<Expr>],
	tfields: &[Param],
	by: &[(String, TypeExpr)],
) -> Vec<(String, TypeExpr)> {
	let filled = |slot: &str| {
		fills.iter().find_map(|f| match &Expr::peel_meta(f).2.0 {
			Expr::Bind { name, value: Some(v), .. } if name == slot => Some(&v.0),
			_ => None,
		})
	};
	(tfields.iter().filter(|f| is_assoc_type(f)))
		.filter_map(|f| {
			let te = match filled(&f.name) {
				Some(fill) => TypeExpr::from_expr(fill)?,
				None => subst(&TypeExpr::from_expr(&f.default.as_ref()?.0)?, by),
			};
			Some((f.name.clone(), te))
		})
		.collect()
}

// Pin a claim's type args to their keys so trait defaults can lower in the trait's scope.
pub(crate) fn pin_args<'a>(args: &[Spanned<TypeExpr>], scope: &Scope) -> &'a [Spanned<TypeExpr>] {
	let mut args = args.to_vec();
	for (te, _) in &mut args {
		te.walk_mut(&mut |t| match t {
			TypeExpr::Name(n) if n.contains('.') || scope.lookup(n).is_some() => {
				*t = TypeExpr::Resolved(scope.qualify_name(n))
			}
			_ => {}
		});
	}
	Box::leak(args.into_boxed_slice())
}

// A trait's params bound to a claim's args, defaults filling the rest.
pub(crate) fn trait_args(tparams: &[TypeParam], args: &[Spanned<TypeExpr>]) -> Vec<(String, TypeExpr)> {
	(tparams.iter().enumerate())
		.filter_map(|(i, p)| Some((p.name.clone(), args.get(i).or(p.default.as_ref())?.0.clone())))
		.collect()
}

// A trait default with the trait's params bound to a claim's args.
pub(crate) fn bind_trait_args<'a>(
	method: &'a Spanned<Expr>,
	tparams: &[TypeParam],
	args: &[Spanned<TypeExpr>],
) -> &'a Spanned<Expr> {
	let by = trait_args(tparams, args);
	if by.is_empty() {
		return method;
	}
	let mut method = method.clone();
	method.0.walk(&mut |e| e.types().into_iter().for_each(|t| *t = subst(t, &by)));
	Box::leak(Box::new(method))
}

pub(crate) fn trait_fns(methods: &[Spanned<Expr>]) -> impl Iterator<Item = &Func> {
	methods.iter().filter_map(|m| match &m.0 {
		Expr::Fn(func) => Some(&**func),
		_ => None,
	})
}

// Whether a trait fn returns `?Self`, reboxed through an object.
pub(crate) fn self_option(ret: &TypeSlot) -> bool {
	matches!(ret, Some((TypeExpr::Generic("Option", [TypeExpr::Name("Self")]), _)))
}

// Whether an object can call it.
pub(crate) fn object_safe(Func { params, ret, .. }: &Func) -> bool {
	let boxable = |te: &TypeExpr| match te {
		TypeExpr::Name("Self")
		| TypeExpr::Generic("Option", [TypeExpr::Name("Self")])
		| TypeExpr::Array(TypeExpr::Name("Self")) => true,
		te => !mentions(te, "Self"),
	};
	ret.as_ref().is_none_or(|(te, _)| boxable(te)) && !params.iter().skip(1).any(|p| mentions(&p.typ, "Self"))
}

// Whether a method gets a vtable slot.
pub(crate) fn has_slot(methods: &[Spanned<Expr>], method: &str) -> bool {
	trait_fns(methods).any(|f| f.name == method && f.type_params.is_empty() && object_safe(f))
}

// Complete a fill's signature from the trait's declaration.
// An empty, non-tuple param list means the header was omitted entirely.
pub(crate) fn fill_from_decl(fill: &Func, dps: &[Param], dret: &TypeSlot, span: Span) -> Result<FillSig, Diagnostic> {
	let params = &fill.params;
	let ret = fill.ret.clone().or_else(|| dret.clone());
	if params.is_empty() && !fill.params_tuple {
		let ps = (dps.iter().enumerate())
			.map(|(i, d)| {
				let name = if i == 0 && d.is_receiver() {
					d.name.clone()
				} else {
					format!("${i}")
				};
				Param { name, span, default: None, ..d.clone() }
			})
			.collect();
		return Ok((ps, dps.len() != 1, ret));
	}
	let omitted = |p: &Param| matches!(&p.typ, TypeExpr::Name("$?"));
	// a spelled-out header of the wrong arity, receiver aside, is left for the signature check to report
	if params.len() != dps.len() && params.iter().skip(1).any(omitted) {
		return arity_err("this fn literal", dps.len(), params.len(), "param", span);
	}
	let ps = (params.iter().enumerate())
		.map(|(i, p)| match dps.get(i) {
			Some(d) if omitted(p) => Param { typ: d.typ.clone(), ..p.clone() },
			_ => p.clone(),
		})
		.collect();
	Ok((ps, fill.params_tuple, ret))
}

// Whether a field is unable to stand in for the receiver of a given fn.
fn unliftable(f: &Func, by: &[(String, TypeExpr)]) -> bool {
	let selfish = |te: &TypeExpr| mentions(&subst(te, by), "Self");
	let lent_fn = f.params.first().is_none_or(|p| !p.is_receiver());
	f.params.iter().skip(!lent_fn as usize).any(|p| selfish(&p.typ))
		|| (f.ret.as_ref()).is_some_and(|(te, _)| selfish(te) && !(lent_fn && matches!(te, TypeExpr::Name("Self"))))
}

// Embedding promotes the embedded type's claims, routed like an implicit `via`.
pub(super) fn promote_embeds<'p>(
	types: TypeCtx,
	world: &mut World,
	claims: &[TraitBody<'p>],
	scope_of: impl Fn(&str) -> &'p Scope,
) -> Vec<TraitBody<'p>> {
	let lifts = |tn: &str, args: &[Spanned<TypeExpr>]| {
		types.traits.get(tn).is_some_and(|(_, def, _)| {
			let by = trait_args(&def.type_params, args);
			!def.fields.iter().any(is_assoc_type) && !trait_fns(&def.methods).any(|f| unliftable(f, &by))
		})
	};

	let (mut out, mut settled) = (vec![], usize::MAX);
	while out.len() != settled {
		settled = out.len();
		for (typ, fields) in types.structs {
			for f in fields.iter().filter(|f| f.embedded) {
				let sn = lends(f);

				// inherit claims from embedded types
				let inherited = |tn: &str| {
					let body = claims.iter().chain(&out).find(|b| b.typ == sn && b.trait_name == tn);
					body.map_or(&[][..], |b| b.args)
				};

				// trait objects
				let tns: Vec<(String, &[_])> = match f.typ {
					Typ::Struct(..) => {
						// generic claims
						let inst = types.generics.instance_args(&sn).unwrap_or_default();
						let bind = |(p, arg): (&TypeParam, &Typ)| {
							let has = |b| builtin_claim(arg, b) || world.trait_impls.contains(&(arg.key(), b.into()));
							let met = types.value_param(p) || p.bound.as_deref().is_none_or(has);
							met.then(|| (p.name.clone(), TypeExpr::Resolved(arg.key())))
						};
						let generic = world.generic_claims.iter().filter(|(k, _)| k.0 == lower::base_name(&sn));
						let generic = generic.filter_map(|(k, tps)| {
							let by: Vec<_> = tps.iter().zip(&inst).map(bind).collect::<Option<_>>()?;
							let args = world.claim_args[k].iter().map(|(te, sp)| (subst(te, &by), *sp));
							Some((k.1.clone(), &*Box::leak(args.collect::<Box<[_]>>())))
						});
						let own = world.trait_impls.iter().filter(|(t, _)| *t == sn);
						own.map(|(_, tn)| (tn.clone(), inherited(tn))).chain(generic).collect()
					}
					Typ::Trait(_) | Typ::Error => vec![(sn.clone(), inherited(&sn))],
					_ => continue,
				};

				for (tn, args) in tns {
					if is_hook_trait(&tn) || !lifts(&tn, args) || !world.trait_impls.insert((typ.clone(), tn.clone())) {
						continue;
					}

					out.push(TraitBody {
						span: Span::default(),
						typ: Box::leak(typ.clone().into_boxed_str()),
						trait_name: tn,
						args,
						via: Some(Box::leak(f.name.clone().into_boxed_str())),
						methods: &[],
						scope: scope_of(typ),
					});
				}
			}
		}
	}
	out
}

// Check trait impl bodies.
// Validates supertraits, required fields, method sigs.
pub(super) fn check_impls<'p>(
	trait_bodies: Vec<TraitBody<'p>>,
	world: &World,
	types: TypeCtx<'p>,
	others: &mut Vec<FnItem<'p>>,
	consts: &mut HashMap<String, Spanned<Expr>>,
) -> Result<(), Diagnostic> {
	let mut defaults: HashMap<(String, String), String> = HashMap::new();
	for TraitBody {
		span,
		typ,
		trait_name: tn,
		args,
		via,
		methods,
		scope,
	} in trait_bodies
	{
		// vias
		let mut lent = None;
		if let Some(field) = via {
			let held = (types.structs.get(typ)).and_then(|fs| fs.iter().find(|f| f.name == field));
			let Some(sn) = held.map(lends) else {
				let msg = format!("`{typ}` has no field `{field}` to route `{tn}` through");
				return fail(msg, span, "no such field");
			};
			// check whether a via actually claims the mentioned trait
			let generic = world.generic_claims.contains_key(&(lower::base_name(&sn).into(), tn.clone()));
			if sn != tn && !generic && !world.trait_impls.contains(&(sn.clone(), tn.to_string())) {
				let msg = format!("`{sn}` does not claim `{tn}`, so `{typ}` cannot delegate to it");
				return fail(msg, span, "claim it first");
			}
			lent = Some(sn);
		}
		if is_hook_trait(&tn) {
			let hook = hook_method(&tn);
			let well_formed = trait_fns(methods)
				.any(|f| f.name == hook && matches!(&f.params, [p] if p.is_receiver() && p.access == Access::Mut));
			if !well_formed {
				let msg = format!("`impl {tn} for {typ}` must define `fn {hook}(mut self)`");
				let label = format!("missing or wrong `{hook}` method");
				return fail(msg, span, label);
			}
			continue;
		}
		let Some((supers, def, home)) = types.traits.get(tn.as_str()) else {
			return fail(format!("unknown trait `{tn}`"), span, "no such trait");
		};

		let (tparams, tfields, tmethods) = (&def.type_params, &def.fields, &def.methods);
		if args.len() > tparams.len() || tparams[args.len()..].iter().any(|p| p.default.is_none()) {
			return arity_err(
				&format!("trait `{tn}`"),
				tparams.len(),
				args.len(),
				"type argument",
				span,
			);
		}
		for s in supers {
			if !world.trait_impls.contains(&(typ.to_string(), s.clone())) {
				let msg = format!("`{typ}` must also implement `{s}`, the supertrait of `{tn}`");
				return fail(msg, span, "missing supertrait impl");
			}
		}

		let mut sig_params = types.type_params.clone();
		let me = [("Self".to_string(), TypeExpr::Name(typ.into()))];
		for (i, p) in tparams.iter().enumerate() {
			let arg = (args.get(i).cloned()).or_else(|| p.default.as_ref().map(|(te, sp)| (subst(te, &me), *sp)));
			let Some((te, sp)) = arg else { continue };
			sig_params.insert(p.name.clone(), types.with_scope(scope).resolve(&te, sp)?);
		}

		let assoc = claim_assoc(methods, tfields, &trait_args(tparams, args));
		for (name, te) in &assoc {
			sig_params.insert(name.clone(), types.with_scope(scope).resolve(&subst(te, &me), span)?);
		}

		for tf in tfields {
			if is_assoc_type(tf) {
				if assoc.iter().all(|(n, _)| *n != tf.name) {
					let msg = format!("`{typ}` is missing associated type `{}` of trait `{tn}`", tf.name);
					return fail(msg, span, "fill it in the claim");
				}
				continue;
			}

			let want = (types.with_type_params(&sig_params).with_scope(home)).resolve(&subst(&tf.typ, &me), tf.span)?;
			// let embedded structs satisfy field requirements
			let stored = field_slot(&types, typ, &tf.name).map(|(_, t)| t);
			let missing = || {
				let msg = format!("`{typ}` is missing field `{} {want}` required by trait `{tn}`", tf.name);
				fail(msg, span, "required by the trait")
			};
			if stored.as_ref() == Some(&want) {
				continue;
			}
			if stored.is_some() {
				return missing();
			}

			let key = format!("{typ}::{}", tf.name);
			let lit = match consts.get(&key) {
				Some(c) => c.clone(),
				None => match &tf.default {
					Some(default) => {
						let folded = fold_const(&default.0, &*consts, scope).unwrap_or_else(|| default.0.clone());
						let lit = (folded, default.1);
						consts.insert(key.clone(), lit.clone());
						lit
					}
					None => return missing(),
				},
			};
			let msg = || format!("`{key}` must be a `{want}` literal to satisfy trait `{tn}`");
			let lit = typed_lit(types, lit, &want, msg)?;
			consts.insert(key, lit);
		}

		let sig_types = types.with_self(Some(typ)).with_type_params(&sig_params).with_scope(scope);
		let sig = |ps: &[Param], ret: &TypeSlot| -> Result<Typ, Diagnostic> {
			let param = |p: &Param| {
				let typ = sig_types.param(&p.typ, p.span)?;
				Ok(FnParam::of(p, access_wrap(p.access, typ)))
			};
			let params = ps.iter().map(param).collect::<Result<_, _>>()?;
			let ret = match ret {
				Some((te, sp)) => sig_types.resolve(te, *sp)?,
				None => Typ::unit(),
			};
			Ok(Typ::Fn(params, Box::new(ret)))
		};
		let same_sig = |name: &str, got: Typ, want: Typ, at: Span| match got == want {
			true => Ok(()),
			false => {
				let msg = format!("`{typ}.{name}` is `{got}`, trait `{tn}` declares `{want}`");
				fail(msg, at, "wrong signature")
			}
		};

		for m in methods {
			let Expr::Fn(fill) = &m.0 else { continue };
			let Some(decl) = trait_fns(tmethods).find(|d| d.name == fill.name) else {
				continue;
			};

			let (params, _, ret) = fill_from_decl(fill, &decl.params, &decl.ret, m.1)?;
			let (mut got, want) = (sig(&params, &ret)?, sig(&decl.params, &decl.ret)?);
			if matches!(role::key(&tn), Some(role::Role("Add" | "Sub" | "Mul" | "Div" | "Mod")))
				&& let (Typ::Fn(gp, _), Typ::Fn(wp, _)) = (&mut got, &want)
				&& let ([_, gother], [_, wother]) = (gp.as_mut_slice(), wp.as_slice())
			{
				gother.typ = wother.typ.clone();
			}

			// `!T` takes any `Error`
			if let (Typ::Fn(_, gret), Typ::Fn(_, wret)) = (&mut got, &want)
				&& let Some((ok, gerr)) = types.result_parts(gret)
				&& types.result_parts(wret) == Some((ok, Typ::Error))
				&& world.trait_impls.contains(&(gerr.key(), role::ERROR.path().into()))
			{
				gret.clone_from(wret);
			}

			same_sig(&fill.name, got, want, m.1)?;
		}

		for t in tmethods.iter().map(|t| bind_trait_args(t, tparams, args)) {
			let Expr::Fn(decl) = &t.0 else { continue };
			let Func { name, params, ret, .. } = &**decl;
			if !decl.type_params.is_empty() || trait_fns(methods).any(|f| f.name == *name) {
				continue;
			}

			// check whether an overlapping fill is already present
			let key = (typ.to_string(), name.clone());
			let mut fn_key = format!("{typ}.{name}");
			if (decl.body.is_empty() || !defaults.contains_key(&key))
				&& let Some(f) = others.iter().find(|f| f.key == fn_key)
			{
				let (got, want) = (sig(&f.params, &f.ret)?, sig(params, ret)?);
				if decl.body.is_empty() {
					same_sig(name, got, want, span)?;
					continue;
				}
				if got == want || via.is_some() {
					continue;
				}
				fn_key += "#default";
			}

			let (params, ret, body, default) = if let (Some(field), Some(lent)) = (via, &lent) {
				if unliftable(decl, &[]) {
					let msg =
						format!("`{name}` uses `Self` past the receiver, so `{tn}` cannot pass through `{field}`");
					return fail(msg, span, format!("fill `{name}` in the claim"));
				}

				let s = |e| (e, span);

				// a method without a receiver belongs to the lent type, not the instance
				let lent_fn = params.first().is_none_or(|p| !p.is_receiver());
				let recv = match lent_fn {
					true => Expr::Ident(lent.clone()),
					false => Expr::Field {
						tuple: Box::new(s(Expr::Ident(params[0].name.clone()))),
						field: field.into(),
					},
				};
				let call = Expr::MethodCall {
					recv: Box::new(s(recv)),
					method: name.clone(),
					type_args: vec![],
					args: params
						.iter()
						.skip(!lent_fn as usize)
						.map(|p| s(Expr::Ident(p.name.clone())))
						.collect(),
				};
				let body = match lent_fn && matches!(ret, Some((TypeExpr::Name("Self"), _))) {
					true => Expr::StructLit {
						name: typ.into(),
						type_args: vec![],
						fields: vec![(Some(field.into()), s(call))],
					},
					false => call,
				};

				let (params, ret) = subst_sig(params, ret, &me);
				(params, ret, &Box::leak(Box::new([s(body)]))[..], false)
			} else if decl.body.is_empty() {
				let msg = format!("`{typ}` is missing method `{name}` required by trait `{tn}`");
				return fail(msg, span, "provide this method");
			} else {
				if let Some(prev) = defaults.insert(key, tn.clone())
					&& prev != tn
				{
					let msg = format!("`{typ}` takes default `{name}` from both `{prev}` and `{tn}`");
					return fail(msg, span, format!("fill `{name}` on `{typ}` to settle it"));
				}
				(params.clone(), ret.clone(), &decl.body[..], true)
			};
			let scope = if default { home } else { scope };
			others.push(FnItem {
				default,
				wheres: &decl.wheres,
				..FnItem::new(fn_key, scope, (params, decl.params_tuple, ret), (body, t.1))
			});
		}
	}
	Ok(())
}
