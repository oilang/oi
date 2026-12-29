use super::*;
use crate::compiler::{CONTEXT, c_abi_sig, comp, role};

// A chosen fill and the args to call it on.
type Picked = (FnSig, Vec<Spanned<Expr>>);

// Unwrap a marked call arg.
pub(super) fn arg_inner(arg: &Spanned<Expr>) -> &Spanned<Expr> {
	match &arg.0 {
		Expr::ArgMod(_, inner) => inner,
		_ => arg,
	}
}

// Collect the vararg run into one array literal, leaving a fixed-arity argument list.
pub(super) fn pack_varargs(
	name: &str,
	params: impl Iterator<Item = (bool, bool)>,
	args: &[Spanned<Expr>],
	span: Span,
) -> Result<Option<Vec<Spanned<Expr>>>, Diagnostic> {
	let params: Vec<_> = params.collect();
	let Some(v) = params.iter().position(|&(variadic, _)| variadic) else {
		return Ok(None);
	};
	let named = matches!(args.last(), Some((Expr::Record(es), _)) if !es.is_empty());
	let pos = &args[..args.len() - named as usize];
	// defaults after the vararg are named-only
	let k = params[v + 1..].iter().filter(|&(_, has_default)| !has_default).count();
	if pos.len() < v + k {
		let msg = format!("`{name}` expects {}.. argument(s), got {}", v + k, pos.len());
		return fail(msg, span, "wrong number of arguments");
	}
	let (fixed, rest) = pos.split_at(v);
	let (loose, tail) = rest.split_at(rest.len() - k);
	let pack = [(Expr::Array(loose.to_vec()), span)];
	Ok(Some([fixed, &pack, tail, &args[pos.len()..]].concat()))
}

// Named arguments.
pub(super) fn arg_slots<'e>(
	name: &str,
	names: &[&str],
	args: &'e [Spanned<Expr>],
	coerces: bool,
) -> Result<Option<Vec<Option<&'e Spanned<Expr>>>>, Diagnostic> {
	let Some(((Expr::Record(entries), _), pos)) = args.split_last() else {
		return Ok(None);
	};
	let named = |k: &Spanned<Expr>| matches!(&k.0, Expr::Ident(n) if !coerces || names.contains(&n.as_str()));
	if entries.is_empty() || pos.len() >= names.len() || !entries.iter().all(|(k, _)| named(k)) {
		return Ok(None);
	}
	let mut slots = vec![None; names.len()];
	for (slot, arg) in slots.iter_mut().zip(pos) {
		*slot = Some(arg);
	}
	for (key, value) in entries {
		let Expr::Ident(k) = &key.0 else { unreachable!() };
		let i = names
			.iter()
			.position(|n| n == k)
			.ok_or_else(|| unknown_member(format!("`{name}`"), "parameter", k, key.1))?;
		if slots[i].replace(value).is_some() {
			return fail(format!("`{k}` is already given"), key.1, "duplicate argument");
		}
	}
	Ok(Some(slots))
}

// Arg values and what they lend.
type CallArgs = (Vec<Value>, Vec<(Value, Lent)>);

// An arg value, its type, and the cell it lends.
type ArgValue = (Value, Typ, Option<(Value, Lent)>);

// How a value call reaches its code.
pub(super) enum Callee {
	// a fn value
	Object(Value),
	// a vtable slot
	Addr(Value),
}

// What a mut arg lends to a callee.
pub(super) enum Lent {
	Whole(Local),
	Slice { parent: Local, lo: Value, len: Value },
	Place(Local, Box<Spanned<Expr>>),
	Field,
	Object(Box<Lent>, Value, Typ, String, Span),
}

impl<'a, M: Module> Translator<'a, M> {
	pub(super) fn import_fn(
		&mut self,
		name: &str,
		params: &[types::Type],
		ret: Option<types::Type>,
	) -> codegen::ir::FuncRef {
		let mut sig = self.module.make_signature();
		for &p in params {
			sig.params.push(AbiParam::new(p));
		}
		if let Some(r) = ret {
			sig.returns.push(AbiParam::new(r));
		}
		let id = self.module.declare_function(name, Linkage::Import, &sig).unwrap();
		self.module.declare_func_in_func(id, self.b.func)
	}

	// Call an imported host fn.
	pub(super) fn extern_call(&mut self, name: &str, args: &[Value], ret: Option<types::Type>) -> Option<Value> {
		let params: Vec<_> = args.iter().map(|v| self.b.func.dfg.value_type(*v)).collect();
		let func = self.import_fn(name, &params, ret);
		let call = self.b.ins().call(func, args);
		ret.map(|_| self.b.inst_results(call)[0])
	}

	// Call a `core/rt` runtime fn.
	pub(super) fn rt_call(&mut self, name: &str, args: &[Value]) -> Option<Value> {
		let key = format!("rt::oi_{name}");
		let sig = self
			.funcs
			.get(&key)
			.unwrap_or_else(|| panic!("`{key}` is not declared in `core/rt`"));
		let (id, unit, fresh) = (sig.id, sig.ret.is_unit(), sig.ret == Typ::Str);
		let allocs = matches!(sig.params.first().map(|p| &p.typ), Some(Typ::Struct(n, _)) if n == role::ALLOC.path());
		let routed;
		let args = match allocs {
			true => {
				routed = [&[self.ctx_alloc()], args].concat();
				&routed[..]
			}
			false => args,
		};
		self.out.wanted.push(id);
		let func = self.module.declare_func_in_func(id, self.b.func);
		let call = self.b.ins().call(func, args);
		let out = (!unit).then(|| self.b.inst_results(call)[0]);
		if fresh {
			self.temp(out.unwrap(), &Typ::Str);
		}
		out
	}

	// Fold a call to a comp function to its literal.
	pub(super) fn comp_call(
		&mut self,
		key: &str,
		call: &Spanned<Expr>,
		hint: Option<&Typ>,
	) -> Result<Option<TypedVal>, Diagnostic> {
		let typed = self.funcs.get(key).is_some_and(|f| f.ret == Typ::TypeId);
		if (self.comptime && !typed) || !has_ann(self.types.consts.anns, key, "comp") {
			return Ok(None);
		}
		if self.comptime {
			let mut call = call.clone();
			comp::to_copy(&mut call.0, key);
			return self.lower(&call, hint).map(Some);
		}
		let lit = self.types.fold(call)?;
		self.lower(&(lit, call.1), hint).map(Some)
	}

	// Type arguments only mean something on a generic fn.
	pub(super) fn check_type_args(
		&self,
		name: &str,
		key: &str,
		type_args: &[Spanned<TypeExpr>],
		span: Span,
	) -> Result<(), Diagnostic> {
		match type_args.is_empty() || self.world.generic_fns.contains_key(key) {
			true => Ok(()),
			false => fail(format!("`{name}` is not generic"), span, "unexpected type arguments"),
		}
	}

	// `m.item` through an import, as its module and the name it narrows to.
	pub(super) fn import_item(&self, m: &Expr, item: &str, span: Span) -> Result<Option<(String, String)>, Diagnostic> {
		let Expr::Ident(m) = m else { return Ok(None) };
		let Some(vis) = self.types.scope.visible.get(m).filter(|_| !self.vars.contains_key(m)) else {
			return Ok(None);
		};
		let target = match &vis.only {
			None => item,
			Some(only) => only.get(item).ok_or_else(|| {
				Diagnostic::new(format!("`{item}` is not part of `{m}`"), span.into_range())
					.with_label("not in this import")
			})?,
		};
		Ok(Some((vis.module.clone(), target.to_string())))
	}

	// Call a `pub` function of an imported module.
	pub(super) fn module_call(
		&mut self,
		module: &str,
		method: &str,
		type_args: &[Spanned<TypeExpr>],
		args: &[Spanned<Expr>],
		span: Span,
		hint: Option<&Typ>,
	) -> Result<TypedVal, Diagnostic> {
		let key = format!("{module}::{method}");
		let key = self.world.reexports.get(&key).cloned().unwrap_or(key);
		let known = self.funcs.contains_key(&key) || self.world.generic_fns.contains_key(&key);
		if !self.world.publics.is_visible(&key, &self.types.scope.module) {
			let (msg, label) = if known {
				(format!("`{method}` is private to module `{module}`"), "not public")
			} else {
				(
					format!("module `{module}` has no function `{method}`"),
					"no such function",
				)
			};
			let d = Diagnostic::new(msg, span.into_range()).with_label(label);
			return Err(crate::loader::shadow_note(d, module, &self.world.publics));
		}
		self.check_type_args(method, &key, type_args, span)?;
		if let Some(out) = self.builtin_call(&key, args, span)? {
			return Ok(out);
		}
		if let Some(sig) = self.funcs.get(&key).cloned() {
			return self.call_sig(method, sig, None, None, args, span);
		}
		if self.world.generic_fns.contains_key(&key) {
			return self.call_generic(&key, type_args, args, None, span, hint);
		}
		Err(unknown_member(format!("module `{module}`"), "function", method, span))
	}

	// Emit a call to a resolved fn.
	pub(super) fn call_sig(
		&mut self,
		name: &str,
		sig: FnSig,
		recv: Option<Value>,
		recv_expr: Option<&Spanned<Expr>>,
		args: &[Spanned<Expr>],
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		if sig.unsafe_call {
			self.require_unsafe(name, span)?;
		}
		if !sig.pure {
			self.require_pure(name, span)?;
		}
		if let Some(want) = &sig.ctx {
			self.check_ctx(name, want, span)?;
		}
		self.check_wheres(&sig, span)?;
		if let Some(recv) = recv_expr {
			self.hover(recv.1.end..span.end, name, |_| self.world.map.header(sig.span));
		}
		let self_n = recv.is_some() as usize;

		// `@params`
		let synth;
		let args = if args.len() + self_n + 1 == sig.params.len()
			&& let Some(Typ::Struct(n, _)) = sig.params.last().map(|p| &p.typ)
			&& has_ann(self.types.consts.anns, n, role::PARAMS.path())
		{
			synth = [args, &[(Expr::Record(vec![]), span)]].concat();
			&synth[..]
		} else {
			args
		};
		let mut params = sig.value_params();
		if sig.foreign {
			c_fn_params(&mut params);
		}
		let (vals, lent) = self.call_args(name, &params, recv, recv_expr, args, span)?;
		let out = self.emit_call_at(&sig, &vals, Some(span));
		self.reload_lent(&lent)?;
		Ok(out)
	}

	// Picks one of key's numbered fills by the first arg's type, lowering that arg into a hidden temp.
	// Defers to a `blanket` claim when no fill takes the arg.
	pub(super) fn pick_fill(
		&mut self,
		key: &str,
		skip: usize,
		args: &[Spanned<Expr>],
		blanket: bool,
	) -> Result<Option<Picked>, Diagnostic> {
		let tag = format!("{key}#");
		if args.is_empty()
			|| !(self.funcs.keys().chain(self.world.generic_fns.keys())).any(|k| k.starts_with(&tag))
			|| blanket
				&& self
					.type_of(&args[0])
					.is_ok_and(|typ| self.find_fill(key, skip, &typ).is_none())
		{
			return Ok(None);
		}

		let (val, typ) = match self.sole_fill(key) {
			Some(s) => self.check_expr(&args[0], access_peel(&s.params[skip].typ))?,
			None => self.expr(&args[0])?,
		};
		let Some(sig) = self.find_fill(key, skip, &typ) else {
			let msg = format!("no claim fills `{}` for a `{typ}`", display_name(key));
			return fail(msg, args[0].1, "no matching claim");
		};

		let name = format!("$fill{}", self.vars.len());
		self.hidden_local(name.clone(), val, typ);
		let mut args = args.to_vec();
		args[0] = (Expr::Ident(name), args[0].1);
		Ok(Some((sig, args)))
	}

	// A method of `recv`, from its own impl or instantiated from its generic one.
	pub(super) fn resolve_method(&mut self, recv: &Typ, name: &str) -> Option<FnSig> {
		let key = recv.key();
		let own = self.funcs.get(&format!("{key}.{name}")).cloned();
		own.or_else(|| self.recv_instance(&format!("{}.{name}", rc::base_name(&key)), recv))
	}

	// Walk key's numbered fills, instantiating generic ones from the receiver.
	fn fills(&mut self, key: &str, recv: &Typ) -> impl Iterator<Item = FnSig> {
		let tag = format!("{key}#");
		let mut keys: Vec<_> = (self.funcs.keys().chain(self.world.generic_fns.keys()))
			.filter(|k| k.starts_with(&tag))
			.cloned()
			.collect();
		keys.sort();
		(keys.into_iter()).filter_map(move |k| self.funcs.get(&k).cloned().or_else(|| self.recv_instance(&k, recv)))
	}

	// Find a fill whose parameter takes the given type.
	pub(super) fn find_fill(&mut self, key: &str, skip: usize, typ: &Typ) -> Option<FnSig> {
		self.fills(key, typ)
			.find(|s| s.params.get(skip).is_some_and(|p| access_peel(&p.typ) == typ))
	}

	// A generic type's fill of a method taking every arg, else its numbered fill taking the first.
	pub(super) fn generic_fill(&mut self, recv: &Typ, method: &str, args: &[Typ]) -> Option<FnSig> {
		let key = format!("{}.{method}", rc::base_name(&recv.key()));
		let takes = |s: &FnSig, n| {
			(s.params.get(1..=n)).is_some_and(|ps| ps.iter().zip(args).all(|(p, a)| access_peel(&p.typ) == a))
		};
		let all = self.fills(&key, recv).find(|s| takes(s, args.len()));
		let all = all.or_else(|| self.recv_instance(&key, recv).filter(|s| takes(s, args.len())));
		all.or_else(|| self.fills(&key, recv).find(|s| takes(s, 1)))
	}

	// The int type a claim of a method takes as its operand.
	pub(super) fn int_operand(&mut self, recv: &Typ, method: &str) -> Option<Typ> {
		let key = format!("{}.{method}", rc::base_name(&recv.key()));
		let operand = |s: FnSig| Some(access_peel(&s.params.get(1)?.typ).clone());
		(self.fills(&key, recv).filter_map(operand))
			.find(|t| matches!(t, Typ::Int(_) | Typ::UInt(_) | Typ::ISize | Typ::USize))
	}

	// List the fills of a method from the blanket claims covering a type.
	pub(super) fn blanket_fills(&self, typ: &Typ, method: &str) -> BTreeSet<String> {
		let claims = |tn: &String| self.claims(typ, tn);
		let declares =
			|tn: &str| (self.types.traits.get(tn)).is_some_and(|t| trait_fns(&t.1.methods).any(|f| f.name == method));
		let covers = |bound: &Option<String>| {
			bound.as_ref().is_none_or(claims)
				&& (self.world.blankets.iter())
					.filter(|(b, (tn, _))| b == bound && declares(tn))
					.all(|(_, (tn, _))| claims(tn))
		};
		(self.world.generic_fns.iter())
			.filter(|(key, def)| {
				let fill = key.strip_prefix('[').and_then(|k| k.split_once("]."));
				fill.is_some_and(|(me, name)| {
					name.split('#').next() == Some(method)
						&& def.type_params.iter().any(|p| p.name == me && covers(&p.bound))
				})
			})
			.map(|(key, _)| key.clone())
			.collect()
	}

	// Pick the From claim of a type whose parameter fits the given check.
	pub(super) fn pick_from(
		&mut self,
		typ: &Typ,
		fits: impl Fn(&Typ) -> bool,
		span: Span,
	) -> Result<Option<FnSig>, Diagnostic> {
		let tag = format!("{typ}.from#");
		let mut sigs: Vec<_> = (self.funcs.iter())
			.filter(|(k, _)| k.starts_with(&tag))
			.map(|(_, s)| s.clone())
			.collect();
		let base = format!("{}.from", rc::base_name(&typ.key()));
		let takes = |(params, _): (Vec<Typ>, _)| params.first().is_some_and(|t| fits(access_peel(t)));
		let own: Vec<_> = (self.world.generic_fns.keys())
			.filter(|k| !k.ends_with("#default") && k.split('#').next() == Some(&base))
			.filter(|k| self.self_sig(k, typ).is_some_and(takes))
			.cloned()
			.collect();

		for key in own.into_iter().chain(self.blanket_fills(typ, "from")) {
			sigs.extend(self.self_instance(&key, typ));
		}

		let mut hits = sigs.into_iter().filter(|s| fits(access_peel(&s.params[0].typ)));
		match (hits.next(), hits.next()) {
			(Some(_), Some(_)) => fail(format!("ambiguous `{typ}.from`"), span, "two claims fit"),
			(hit, _) => Ok(hit),
		}
	}

	// The fill of `key`, if only one claim has it.
	pub(super) fn sole_fill(&self, key: &str) -> Option<FnSig> {
		let tag = format!("{key}#");
		let mut hits = self.funcs.iter().filter(|(k, _)| k.starts_with(&tag));
		hits.next().filter(|_| hits.next().is_none()).map(|(_, s)| s.clone())
	}

	// Swap each spread `..x` for reads of a hidden temp holding x.
	fn expand_spreads(&mut self, args: &[Spanned<Expr>]) -> Result<Option<Vec<Spanned<Expr>>>, Diagnostic> {
		if !args.iter().any(|a| matches!(a.0, Expr::Spread(_))) {
			return Ok(None);
		}
		let mut out = Vec::with_capacity(args.len());
		for arg in args {
			let (Expr::Spread(_), at) = arg else {
				out.push(arg.clone());
				continue;
			};
			let spread = self.expr(arg)?;
			self.spread_parts(spread, *at, &mut out);
		}

		// struct spreads
		if let Some(first) = out.iter().position(|a| matches!(a.0, Expr::Record(_))) {
			let (span, mut named) = (out[first].1, Vec::new());
			for (arg, at) in out.split_off(first) {
				let Expr::Record(entries) = arg else {
					return fail("positional args go before named args", at, "after a struct spread");
				};
				named.extend(entries);
			}
			out.push((Expr::Record(named), span));
		}

		Ok(Some(out))
	}

	// Hide a lowered spread in a temp.
	pub(super) fn spread_parts(&mut self, (val, typ): TypedVal, at: Span, out: &mut Vec<Spanned<Expr>>) {
		let name = format!("$spread{}", self.vars.len());
		let ident = || Box::new((Expr::Ident(name.clone()), at));
		match &typ {
			Typ::Tuple(fs) => out.extend((0..fs.len()).map(|f| {
				let (tuple, field) = (ident(), f.to_string());
				(Expr::Field { tuple, field }, at)
			})),
			Typ::Struct(_, fs) if !is_range(&typ) => {
				let entries = fs.iter().map(|f| {
					let (key, tuple, field) = (Expr::Ident(f.name.clone()), ident(), f.name.clone());
					((key, at), (Expr::Field { tuple, field }, at))
				});
				out.push((Expr::Record(entries.collect()), at));
			}
			Typ::FixedArray(_, n) => out.extend((0..*n).map(|f| {
				let (collection, index) = (ident(), Box::new((Expr::Int(f as i128), at)));
				(Expr::Index { collection, index }, at)
			})),
			_ => out.push((Expr::Spread(ident()), at)),
		}
		self.hidden_local(name, val, typ);
	}

	// Slot the args, fill defaults, and evaluate.
	fn call_args(
		&mut self,
		name: &str,
		params: &[FnParam],
		mut recv: Option<Value>,
		recv_expr: Option<&Spanned<Expr>>,
		args: &[Spanned<Expr>],
		span: Span,
	) -> Result<CallArgs, Diagnostic> {
		let self_n = recv.is_some() as usize;
		let expanded = self.expand_spreads(args)?;
		let args = expanded.as_deref().unwrap_or(args);
		let access: Vec<Access> = params.iter().map(|p| self.param_access(p)).collect();
		let names: Vec<&str> = (params.iter().skip(self_n))
			.map(|p| p.name.as_deref().unwrap_or_default())
			.collect();
		let coerces = matches!(params.last().map(|p| access_peel(&p.typ)), Some(Typ::Struct(..)));
		let packed = pack_varargs(
			name,
			params[self_n..].iter().map(|p| (p.variadic, p.default.is_some())),
			args,
			span,
		)?;

		let mut packed = packed.or_else(|| expanded.clone());
		for arg in packed.iter_mut().flatten() {
			let Expr::Spread(inner) = &arg.0 else { continue };

			match self.type_of(inner)? {
				typ if is_range(&typ) => *arg = (**inner).clone(),
				Typ::Array(_) => {
					return fail(
						"a `[]T` spread may only feed the vararg slot",
						arg.1,
						"this slice has no static length",
					);
				}
				typ => return fail(format!("cannot spread {typ}"), arg.1, "not a tuple or array"),
			}
		}

		let args = packed.as_deref().unwrap_or(args);
		let named = arg_slots(name, &names, args, coerces)?;
		if named.is_none() {
			let n_defaults = params.iter().rev().take_while(|p| p.default.is_some()).count();
			let total = args.len() + self_n;
			if total + n_defaults < params.len() || total > params.len() {
				let mut want = (params.len() - n_defaults - self_n).to_string();
				if n_defaults > 0 {
					want = format!("{want}..{}", params.len() - self_n);
				}
				return arity_err(&format!("`{name}`"), want, args.len(), "argument", span);
			}
		}

		let slots: Vec<_> = named.unwrap_or_else(|| (0..names.len()).map(|i| args.get(i)).collect());
		let mut lent = Vec::new();
		match recv_expr {
			Some(re) => {
				self.check_args(&access, recv_expr, &slots)?;
				if access[0] == Access::Move {
					self.move_out(re, access_peel(&params[0].typ))?;
					self.untemp(recv.unwrap());
				}
				// `mut self` without inline slots
				if access[0] == Access::Mut && access_peel(&params[0].typ).slots().is_none() {
					let (cell, _, entry) = self.arg_value(Access::Mut, re, None)?;
					lent.extend(entry);
					recv = Some(cell);
				}
			}
			None => self.check_args(&access[self_n..], None, &slots)?,
		}

		let mut given: Vec<Option<TypedVal>> = Vec::with_capacity(slots.len());
		for (i, p) in params.iter().enumerate().skip(self_n) {
			given.push(match slots[i - self_n] {
				Some(arg) => {
					let (val, typ, entry) = self.arg_value(access[i], arg, Some(access_peel(&p.typ)))?;
					let val = self.keep_share(val, &typ, arg, slots[i - self_n + 1..].iter().flatten().copied());
					if p.escapes {
						closure_escape(&typ, arg.1.into_range(), &format!("passed to `{name}`, which keeps it"))?;
					}
					lent.extend(entry);
					Some((val, typ))
				}
				None => None,
			});
		}

		let vals = self.fill_args(name, params, recv.into_iter().collect(), &slots, given, span)?;
		Ok((vals, lent))
	}

	// Fill the missing args from their defaults, and check each against its param.
	pub(super) fn fill_args(
		&mut self,
		name: &str,
		params: &[FnParam],
		mut vals: Vec<Value>,
		slots: &[Option<&Spanned<Expr>>],
		mut given: Vec<Option<TypedVal>>,
		span: Span,
	) -> Result<Vec<Value>, Diagnostic> {
		let self_n = vals.len();
		let fills = given.iter().any(Option::is_none);
		let saved: Vec<_> = match fills {
			true => (params.iter().filter_map(|p| p.name.as_ref()))
				.map(|n| (n.clone(), self.vars.remove(n)))
				.collect(),
			false => Vec::new(),
		};
		for (i, p) in params.iter().enumerate() {
			let want = access_peel(&p.typ);
			if i >= self_n {
				let (val, typ) = match given[i - self_n].take() {
					Some((val, typ)) => self.coerce(val, &typ, want, slots[i - self_n].unwrap().1)?,
					None => {
						let Some(default) = &p.default else {
							let msg = format!(
								"`{name}` is missing argument `{}`",
								p.name.as_deref().unwrap_or_default()
							);
							return fail(msg, span, "no value for this parameter");
						};
						(
							self.check_typed(default, want, "not a valid default for this parameter")?,
							want.clone(),
						)
					}
				};
				if self.param_access(p) == Access::Move {
					self.untemp(val);
				}
				if &typ != want {
					let at = slots[i - self_n].expect("a default is checked as it is evaluated").1;
					return fail(
						format!("expected {want} argument, got {typ}"),
						at,
						"wrong argument type",
					);
				}
				vals.push(val);
			}
			if fills && let Some(n) = &p.name {
				self.hidden_local(n.clone(), vals[i], want.clone());
			}
		}
		for (name, old) in saved {
			match old {
				Some(local) => self.vars.insert(name, local),
				None => self.vars.remove(&name),
			};
		}
		Ok(vals)
	}

	// An `=` copy of a move-only type is a move.
	pub(super) fn param_access(&self, p: &FnParam) -> Access {
		match p.copy && self.is_affine(access_peel(&p.typ)) {
			true => Access::Move,
			false => access_of(&p.typ),
		}
	}

	// Evaluate one argument under its access mod.
	pub(super) fn arg_value(
		&mut self,
		access: Access,
		arg: &Spanned<Expr>,
		want: Option<&Typ>,
	) -> Result<ArgValue, Diagnostic> {
		let (given, arg) = (arg, arg_inner(arg));
		if access == Access::Mut {
			let (cell, typ, entry) = self.lend_mut(arg)?;
			if let Some(to @ Typ::Trait(tn)) = want
				&& self.claims(&typ, tn)
			{
				self.check_cell_object(&typ, tn, arg.1)?;

				let vtable = self.vtable_addr(&typ.key(), tn);
				let data = if typ.slots().is_some() {
					self.ld_word(cell, 0)
				} else {
					cell
				};

				let desc = self.any_desc(&typ);
				let obj = self.lent_object(desc, vtable, data);
				let back = Lent::Object(Box::new(entry), obj, typ, tn.clone(), arg.1);
				return Ok((obj, to.clone(), Some((cell, back))));
			}
			return Ok((cell, typ, Some((cell, entry))));
		}

		// a read-only `any` or `..any` varargs borrows the caller's values from the frame
		match (access, want, &arg.0) {
			(Access::Read, Some(Typ::Any), _) => return Ok((self.lent_any(arg)?, Typ::Any, None)),
			(Access::Read, Some(t @ Typ::Array(e)), Expr::Array(es))
				if **e == Typ::Any && !es.iter().any(|e| matches!(e.0, Expr::Spread(_))) =>
			{
				let mut boxes = Vec::with_capacity(es.len());
				for (i, arg) in es.iter().enumerate() {
					let boxed = self.lent_any(arg)?;
					boxes.push(self.keep_share(boxed, &Typ::Any, arg, &es[i + 1..]));
				}

				let data = self.lent_block(&[], &boxes);
				let n = self.b.ins().iconst(self.int, es.len() as i64);
				let header = self.stack_slot(32);
				self.store_slots(header, &[data, n, n, data]);

				return Ok((header, t.clone(), None));
			}
			_ => {}
		}

		let (val, typ) = match want {
			Some(want) => self.check_expr(arg, want)?,
			None => self.expr(arg)?,
		};

		if access == Access::Move && self.moves(given, val, &typ)? {
			self.move_out(arg, &typ)?;
			self.untemp(val);
		} else if access == Access::Move {
			return Ok((self.copy_bind(val, &typ), typ, None));
		} else if matches!(typ, Typ::Array(_))
			&& matches!(arg.0, Expr::Ident(_) | Expr::Field { .. } | Expr::Index { .. })
			&& self.is_affine(&typ)
			&& let fixed @ Typ::FixedArray(..) = self.type_of(arg)?
		{
			// widening moves resources into the fresh buffer
			self.move_resource(arg, &fixed)?;
		}

		Ok((val, typ, None))
	}

	// Pass the address of the caller's binding.
	pub(super) fn lent_object(&mut self, desc: Value, vtable: Value, data: Value) -> Value {
		let obj = self.lent_block(&[desc], &[vtable, data]);
		self.frame_slots(&[obj])
	}

	pub(super) fn lend_mut(&mut self, inner: &Spanned<Expr>) -> Result<(Value, Typ, Lent), Diagnostic> {
		// array/map fields of local structs
		if let Expr::Field { tuple, field } = &inner.0
			&& let Expr::Ident(name) = &tuple.0
			&& let Some(peeled @ Typ::Struct(sname, fields)) = &self.vars.get(name).map(|l| self.peeled(&l.typ))
			&& let Ok((path, idx, typ)) = self.struct_field(sname, fields, field, inner.1)
			&& matches!(typ, Typ::Array(_) | Typ::Map(..))
		{
			let local = self.mutable_local(name, inner.1.into_range(), Mutation::FieldAssign)?;
			let base = self.read_local(&local);
			let (ptr, layout) = self.follow(base, peeled, &path);
			let slot = self.b.ins().iadd_imm_s(ptr, layout.fields[idx].off as i64);
			return Ok((slot, typ, Lent::Field));
		}

		let (cur, typ, entry) = match &inner.0 {
			Expr::Slice { collection, range } => {
				let Expr::Ident(name) = &collection.0 else {
					unreachable!("check_muts admits only ident-based slices")
				};

				let parent = self.local(name, collection.1.into_range())?;
				let (ptr, typ) = self.expr(collection)?;
				let len = self.array_len(ptr);
				let (lo, hi) = self.slice_bounds(range.as_deref(), len)?;
				let copy = self.slice_copy((ptr, &typ), (lo, hi), collection.1)?;
				let len = self.array_len(copy);
				(copy, typ, Lent::Slice { parent, lo, len })
			}
			Expr::Ident(name) => {
				let local = self.local(name, inner.1.into_range())?;
				(self.read_local(&local), local.typ.clone(), Lent::Whole(local))
			}
			_ => {
				let (mut place, name) = (inner.clone(), format!("$lent{}_{}", inner.1.start, inner.1.end));
				let mut stmts = crate::ast::pin(&mut place);

				stmts.push(crate::ast::bind(&name, place.clone()));
				for e in &stmts {
					self.expr(e)?;
				}

				let tmp = self.local(&name, inner.1.into_range())?;
				let back = crate::ast::assign(place, None, (Expr::Ident(name), inner.1), inner.1);
				(self.read_local(&tmp), tmp.typ.clone(), Lent::Place(tmp, Box::new(back)))
			}
		};

		let slot = self.stack_slot(8);
		self.st(slot, 0, cur);
		Ok((slot, typ, entry))
	}

	// Clone the map at a place before a write if it's shared.
	pub(super) fn cow_map(&mut self, place: &Spanned<Expr>) -> Result<Value, Diagnostic> {
		let (slot, _, lent) = self.lend_mut(place)?;
		let map = self.ld_word(slot, 0);
		let map = self.rt_call("map_cow", &[map]).unwrap();
		self.st(slot, 0, map);
		self.reload_lent(&[(slot, lent)])?;
		Ok(map)
	}

	// After a call, reload a binding.
	pub(super) fn reload_lent(&mut self, lent: &[(Value, Lent)]) -> Result<(), Diagnostic> {
		for (slot, entry) in lent {
			let mut entry = entry;
			if let Lent::Object(inner, obj, typ, tn, span) = entry {
				self.object_back(*slot, *obj, typ, tn, *span)?;
				entry = inner;
			}

			let (Lent::Whole(local) | Lent::Slice { parent: local, .. } | Lent::Place(local, _)) = entry else {
				continue;
			};

			let val = self.ld_typ(*slot, 0, &local.typ);
			match entry {
				Lent::Whole(local) => self.write_local(local, val),
				Lent::Place(tmp, back) => {
					self.write_local(tmp, val);
					self.expr(back)?;
				}
				Lent::Object(..) | Lent::Field => unreachable!("an object wraps a binding"),
				Lent::Slice { parent, lo, len } => {
					let elem = array_elem(&parent.typ).clone();
					let base = self.read_local(parent);
					self.cow_array(base, &elem);
					let size = self.stride_val(&elem);
					self.elems_rc(base, *lo, *len, &elem, false);
					self.rt_call("array_write_back", &[base, *lo, *len, val, size]);
					self.elems_rc(base, *lo, *len, &elem, true);
					self.release_value(val, &parent.typ);
				}
			}
		}

		Ok(())
	}

	// Copy an object the callee reassigned back into the binding at `cell`.
	fn object_back(&mut self, cell: Value, obj: Value, typ: &Typ, tn: &str, span: Span) -> Result<(), Diagnostic> {
		let (slots, cur) = (typ.slots().is_some(), self.ld_word(obj, 0));
		let (vtable, data) = self.unbox(cur);
		let lent = if slots { self.ld_word(cell, 0) } else { cell };
		let moved = self.b.ins().icmp(IntCC::NotEqual, data, lent);

		self.when(moved, |s| {
			let own = s.vtable_addr(&typ.key(), tn);
			let other = s.b.ins().icmp(IntCC::NotEqual, vtable, own);
			s.trap_if(other, &format!("cannot store another `{tn}` in a `{typ}`"), span)?;

			// release before copying
			let old = s.ld_typ(cell, 0, typ);
			s.release_value(old, typ);

			// move a move-only payload out
			let new = if slots && s.is_affine(typ) {
				let zero = s.b.ins().iconst(s.int, 0);
				s.st(cur, -16, zero);
				s.unbox_ret(data, typ)
			} else {
				let val = if slots { data } else { s.ld_typ(data, 0, typ) };
				s.copy_bind(val, typ)
			};

			s.st(cell, 0, new);
			s.release_value(cur, &Typ::Trait(tn.into()));
			Ok(())
		})
	}

	// Callsite access checks.
	pub(super) fn check_args(
		&mut self,
		access: &[Access],
		recv: Option<&Spanned<Expr>>,
		args: &[Option<&Spanned<Expr>>],
	) -> Result<(), Diagnostic> {
		let mut lent_recv = None;
		if let Some(re) = recv
			&& access[0] == Access::Mut
			&& !matches!(re.0, Expr::Cast { .. })
		{
			lent_recv = Some(self.mut_place(
				Self::place_root(re),
				"calling a `mut self` method needs a `mut` binding",
			)?);
		}

		for (i, (&arg, &want)) in args.iter().zip(&access[recv.is_some() as usize..]).enumerate() {
			let Some(arg) = arg else { continue };
			let given = match &arg.0 {
				Expr::ArgMod(a, _) => *a,
				_ if want == Access::Move => want,
				_ => Access::Read,
			};

			if given != want {
				let (msg, label) = match given {
					Access::Read => (
						format!("this parameter is `{want}`, missing `{want}` at the callsite"),
						format!("wrap it, e.g. `f({want} x)`"),
					),
					given => (
						format!("this parameter is not `{given}`"),
						format!("remove `{given}` here"),
					),
				};
				return fail(msg, arg.1, label);
			}

			if want == Access::Read
				&& let (Some(root), Some(re)) = (lent_recv, recv)
				&& Self::place_path(re).iter().zip(&Self::place_path(arg)).all(|(a, b)| a == b)
				&& self.type_of(arg).is_ok_and(|typ| self.needs_release(&typ))
			{
				let msg = format!("cannot pass a borrow of `{root}` to its own `mut self` call");
				return fail(msg, arg.1, "the call may free this").map_err(|d| d.with_note("bind a copy first"));
			}

			if want != Access::Mut {
				continue;
			}

			let name = self.mut_place(
				Self::place_root(arg_inner(arg)),
				"only a mutable binding can be lent `mut`",
			)?;
			let mut touched = HashSet::new();
			let others = args.iter().enumerate().filter(|&(j, _)| j != i).filter_map(|(_, a)| *a);
			for e in recv.into_iter().chain(others) {
				e.0.idents(&mut touched);
			}

			if touched.contains(name) {
				let msg = format!("cannot use `{name}` while it is lent `mut`");
				return fail(msg, arg.1, "borrowed exclusively for this call");
			}
		}

		Ok(())
	}

	// Share a place arg across the call when named by a later arg.
	fn keep_share<'e>(
		&mut self,
		val: Value,
		typ: &Typ,
		arg: &Spanned<Expr>,
		later: impl IntoIterator<Item = &'e Spanned<Expr>>,
	) -> Value {
		let (Expr::Ident(root), _) = Self::place_root(arg) else {
			return val;
		};

		let mut named = HashSet::new();
		later.into_iter().for_each(|e| e.0.idents(&mut named));
		if !named.contains(root) {
			return val;
		}

		let kept = self.copy_in(val, typ);
		self.temp(kept, typ);
		kept
	}

	// The binding a field/index/slice chain hangs off.
	pub(super) fn place_root(e: &Spanned<Expr>) -> &Spanned<Expr> {
		match &e.0 {
			Expr::Field { tuple: b, .. } | Expr::Index { collection: b, .. } | Expr::Slice { collection: b, .. } => {
				Self::place_root(b)
			}
			_ => e,
		}
	}

	// The names a place steps through from its root, `None` for anything else.
	fn place_path(e: &Spanned<Expr>) -> Vec<Option<&str>> {
		let (base, step) = match &e.0 {
			Expr::Field { tuple, field } => (tuple, Some(field.as_str())),
			Expr::Index { collection, .. } | Expr::Slice { collection, .. } => (collection, None),
			Expr::Ident(name) => return vec![Some(name)],
			_ => return vec![None],
		};
		[Self::place_path(base), vec![step]].concat()
	}

	// Whether moving `expr` would take it from a binding.
	pub(super) fn is_place(expr: &Spanned<Expr>) -> bool {
		matches!(Self::place_root(expr).0, Expr::Ident(_))
	}

	// Decides whether a `move` arg should be handed over.
	pub(super) fn moves(&self, arg: &Spanned<Expr>, val: Value, typ: &Typ) -> Result<bool, Diagnostic> {
		let explicit = matches!(arg.0, Expr::ArgMod(..));
		if !explicit && Self::is_place(arg) && self.is_affine(typ) {
			let msg = "this parameter is `move`, missing `move` at the callsite";
			return fail(msg, arg.1, "wrap it, e.g. `f(move x)`");
		}
		Ok(explicit || self.handover(val, typ))
	}

	// Require a mutable binding place.
	pub(super) fn mut_place<'e>(&mut self, e: &'e Spanned<Expr>, msg: &str) -> Result<&'e String, Diagnostic> {
		let Expr::Ident(name) = &e.0 else {
			return fail(msg, e.1, "not a binding");
		};
		let local = self.local(name, e.1.into_range())?;
		self.walked(&local, name, e.1)?;

		if !local.mutable {
			let label = match name.starts_with("$pipe") {
				true => "pipe from `mut x` to mutate it",
				false => "immutably bound",
			};
			return fail(msg, e.1, label);
		}

		self.vars.forget(name);
		self.wrote(name);
		Ok(name)
	}

	// The innermost context.
	pub(crate) fn ctx_value(&mut self, want: &str) -> Value {
		match self.vars.get(CTX).cloned() {
			Some(local) => {
				let ctx = self.read_local(&local);
				self.follow(ctx, &local.typ, &local.typ.ctx_path(want).unwrap_or_default()).0
			}
			None => self.rt_call("ctx_root", &[]).expect("`oi_ctx_root` returns a pointer"),
		}
	}

	// The scope's ctx must be or embed the callee's.
	fn check_ctx(&self, name: &str, want: &str, span: Span) -> Result<(), Diagnostic> {
		let root = Typ::Struct(CONTEXT.into(), vec![]);
		let have = self.vars.get(CTX).map_or(&root, |l| &l.typ);
		have.ctx_path(want).map(drop).ok_or_else(|| {
			let (want, have) = (display_name(want), have.to_string());
			let msg = format!("`{name}` needs a `{want}` ctx, not `{}`", display_name(&have));
			Diagnostic::new(msg, span.into_range())
		})
	}

	// The innermost context's allocator record, its field 0.
	fn ctx_alloc(&mut self) -> Value {
		self.ctx_used = true;
		let ctx = self.ctx_value(CONTEXT);
		self.ld_word(ctx, 0)
	}

	// The thread root, its field defaults filled on the thread's first entry.
	pub(crate) fn root_ctx(&mut self, typ: &Typ) -> Result<Value, Diagnostic> {
		let root = self.ctx_value(CONTEXT);
		let Typ::Struct(_, fields) = typ else { return Ok(root) };
		let layout = self.types.layout(typ).unwrap_or_default();
		let Some(first) = fields.iter().position(|f| f.default.is_some()) else {
			return Ok(root);
		};
		let slot = self.ld_word(root, layout.fields[first].off);
		let unset = self.b.ins().icmp_imm_s(IntCC::Equal, slot, 0);
		self.when(unset, |s| {
			// defaults live as long as the thread
			let sys = s.ld_word(root, 0);
			let owner = s.rt_call("root_allocator", &[]).unwrap();
			s.st(root, 0, owner);
			for (f, at) in fields.iter().zip(layout.fields) {
				let Some(default) = &f.default else { continue };
				let val = s.check_typed(default, &f.typ, "not a valid default for this field")?;
				let val = s.copy_in(val, &f.typ);
				s.st(root, at.off, val);
			}
			s.st(root, 0, sys);
			Ok(root)
		})
	}

	// Emit the actual call instruction for a resolved fn signature.
	pub(super) fn emit_call(&mut self, sig: &FnSig, vals: &[Value]) -> TypedVal {
		self.emit_call_at(sig, vals, None)
	}

	// A call at `span`, whose `!T` pack is kept by a flow operand there.
	pub(super) fn emit_call_at(&mut self, sig: &FnSig, vals: &[Value], span: Option<Span>) -> TypedVal {
		self.out.wanted.push(sig.id);
		let mut vals = vals.to_vec();
		if let Some(want) = &sig.ctx {
			self.ctx_used = true;
			let ctx = self.ctx_value(want);
			vals.push(ctx);
		}
		if sig.foreign {
			vals = self.c_args(&sig.params, &sig.ret, &vals);
		}
		let func = self.module.declare_func_in_func(sig.id, self.b.func);
		let call = self.b.ins().call(func, &vals);
		let (ret_val, ret) = self.returned(call, &sig.ret, sig.foreign, span);
		self.temp(ret_val, &ret);
		(ret_val, ret)
	}

	// Call through a value as a function.
	pub(super) fn call_value(
		&mut self,
		name: &str,
		callee: Callee,
		typ: &Typ,
		args: &[Spanned<Expr>],
		recv: Option<Value>,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let c_abi = matches!(typ, Typ::Annotated(anns, _) if anns.iter().any(|a| a == role::C.path()));
		let want = match typ {
			Typ::Annotated(anns, _) => ctx_mark(anns),
			_ => None,
		};
		let (typ, pure) = match typ {
			Typ::Annotated(anns, inner) if c_abi || is_pure(anns) || is_isolated(anns) || want.is_some() => {
				(&**inner, is_pure(anns))
			}
			typ => (typ, false),
		};
		if let Typ::Annotated(_, inner) = typ {
			let (Callee::Object(addr) | Callee::Addr(addr)) = callee;
			return self.call_value(name, Callee::Addr(addr), inner, args, recv, span);
		}
		let (params, ret) = match typ {
			Typ::Fn(params, ret) | Typ::Closure(params, ret, _) => (params, &**ret),
			typ => {
				return fail(
					format!("`{name}` is not callable"),
					span,
					format!("this is {typ}, not a function"),
				);
			}
		};
		if !pure {
			self.require_pure(name, span)?;
		}
		let mut params = params.clone();
		if c_abi {
			c_fn_params(&mut params);
		}
		let params = &params;
		let (mut vals, lent) = self.call_args(name, params, recv, None, args, span)?;
		let mut sig = self.module.make_signature();
		if c_abi {
			let arch = self.module.isa().triple().architecture;
			let typed = params.iter().map(|p| (&p.typ, Access::Read));
			c_abi_sig(&mut sig, typed, ret, &self.types, arch, self.int);
			vals = self.c_args(params, ret, &vals);
		} else {
			sig.params
				.extend(params.iter().map(|p| AbiParam::new(cl_type(&p.typ, self.int))));
			sig.returns.extend(abi_returns(ret, &self.types, self.int));
		}
		let (addr, env) = match callee {
			Callee::Object(obj) if !c_abi => (self.ld_word(obj, 0), Some(obj)),
			Callee::Object(addr) | Callee::Addr(addr) => (addr, None),
		};
		if !c_abi && want != Some("none") {
			let want = want.unwrap_or(CONTEXT);
			self.check_ctx(name, want, span)?;
			self.ctx_used = true;
			sig.params.push(AbiParam::new(self.int));
			let ctx = self.ctx_value(want);
			vals.push(ctx);
		}
		if let Some(obj) = env {
			sig.params.push(AbiParam::new(self.int));
			vals.push(obj);
		}
		let sig_ref = self.b.import_signature(sig);
		let call = self.b.ins().call_indirect(sig_ref, addr, &vals);
		let (ret_val, ret) = self.returned(call, ret, c_abi, Some(span));
		self.reload_lent(&lent)?;
		self.temp(ret_val, &ret);
		Ok((ret_val, ret))
	}

	// Gathers a call's results.
	fn returned(&mut self, call: codegen::ir::Inst, typ: &Typ, c_abi: bool, span: Option<Span>) -> TypedVal {
		let rets = self.gather(call, typ);
		let keep = span.is_some() && span == self.pack_call;
		let val = match typ {
			_ if typ.is_unit() => self.unit_value().0,
			_ if c_abi && let Some(val) = self.c_ret(call, typ) => val,
			_ if c_abi => self.c_norm(rets[0], typ),
			Typ::Tuple(_) => self.frame_slots(&rets),
			_ if self.types.spread_words(typ).is_some() => self.frame_slots(&rets),
			_ if keep && let Some(pack) = self.types.ret_pack(typ) => return (self.frame_slots(&rets), pack),
			_ if rets.len() > 1 => self.pack_box(&rets, typ),
			_ => self.unbox_ret(rets[0], typ),
		};
		(val, typ.clone())
	}

	// Gathers a call's results, a pack's struct words into a frame slot.
	pub(crate) fn gather(&mut self, call: codegen::ir::Inst, typ: &Typ) -> Vec<Value> {
		let rets = self.b.inst_results(call).to_vec();
		let Some(pack) = self.types.ret_pack(typ) else {
			return rets;
		};
		let Some(words) = self.types.spread_words(&pack) else {
			return rets;
		};
		let (payload, flag, none) = (self.frame_slots(&rets[..words]), rets[words], self.pack_none(&pack));
		let happy = match self.trailing(&pack) {
			Some((_, Typ::Bool)) => flag,
			_ => self.b.ins().icmp_imm_s(IntCC::Equal, flag, none),
		};
		let null = self.b.ins().iconst(self.int, 0);
		vec![self.b.ins().select(happy, payload, null), flag]
	}

	// Moves a gathered struct to the heap.
	pub(crate) fn unframe(&mut self, ptr: Value, typ: &Typ) -> Value {
		let out = self.b.declare_var(self.int);
		self.b.def_var(out, ptr);
		self.when(ptr, |s| {
			let heap = s.heap_move(ptr, typ);
			s.b.def_var(out, heap);
		});
		self.b.use_var(out)
	}

	// Boxes a returned `?T` or `!T` pack.
	pub(super) fn pack_box(&mut self, slots: &[Value], typ: &Typ) -> Value {
		let (ok, err) = self.fallible_split(typ).expect("a return pack");
		let out = self.call_alloc(enum_slots(&self.variants_of(typ)));
		let none = self.pack_none(&self.types.ret_pack(typ).expect("a return pack"));
		let (&flag, lead) = slots.split_last().expect("a return pack");
		let payload = match lead {
			&[one] if ok.by_pointer() => self.unframe(one, &ok),
			[one] => *one,
			many => self.heap_slots(many),
		};
		// a set flag is tag 1, `some` or `err`
		let set = self.b.ins().icmp_imm_s(IntCC::NotEqual, flag, none);
		let tag = self.b.ins().uextend(self.int, set);
		self.st(out, 0, tag);
		self.st(out, 8, payload);
		let failed = match err {
			Some(_) => set,
			None => self.b.ins().icmp_imm_s(IntCC::Equal, flag, 0),
		};
		self.when(failed, |s| {
			// an unset struct payload is null
			if !ok.by_pointer() {
				s.release_field(payload, &ok);
			}
			if err.is_some() {
				s.st(out, 8, flag);
			}
		});
		out
	}

	// A returned inline value's box moves into a frame slot.
	pub(super) fn unbox_ret(&mut self, val: Value, typ: &Typ) -> Value {
		let Some((elem, n)) = rc::inline(typ, &self.types) else {
			return val;
		};
		let slot = self.stack_slot((n as i64 * self.elem_stride(&elem)) as u32);
		self.fixed_move(slot, val, &elem, n, true);
		self.rt_call("free", &[val]);
		slot
	}

	pub(super) fn call_alloc(&mut self, n: usize) -> Value {
		self.call_alloc_bytes((n * 8) as i64)
	}

	pub(super) fn call_alloc_bytes(&mut self, bytes: i64) -> Value {
		let size = self.b.ins().iconst(self.int, bytes);
		self.rt_call("alloc", &[size]).unwrap()
	}

	// Pack a value into an i64 slot for the map's fixed width.
	pub(super) fn map_bits(&mut self, val: Value) -> Value {
		let cl = self.b.func.dfg.value_type(val);
		let iv = if cl.is_float() {
			self.b.ins().bitcast(cl.as_int(), MemFlagsData::new(), val)
		} else {
			val
		};
		if cl.bits() < 64 {
			self.b.ins().uextend(self.int, iv)
		} else {
			iv
		}
	}

	// Recover a value's native width/kind.
	pub(super) fn unmap_bits(&mut self, val: Value, typ: &Typ) -> Value {
		let cl = cl_type(typ, self.int);
		let iv = if cl.bits() < 64 {
			self.b.ins().ireduce(cl.as_int(), val)
		} else {
			val
		};
		if cl.is_float() {
			self.b.ins().bitcast(cl, MemFlagsData::new(), iv)
		} else {
			iv
		}
	}

	// Type-check a map index against key type `key_typ`.
	pub(super) fn map_key(
		&mut self,
		index: &Spanned<Expr>,
		key_typ: &Typ,
	) -> Result<(runtime::Tag, Value), Diagnostic> {
		let tag = self.key_tag(key_typ, index.1)?;
		let (val, typ) = self.check_expr(index, key_typ)?;
		if &typ != key_typ {
			return fail(format!("expected {key_typ} key, got {typ}"), index.1, "wrong key type");
		}
		Ok((tag, self.map_bits(val)))
	}

	// The runtime tag hashing a `key_typ` key.
	pub(super) fn key_tag(&mut self, key_typ: &Typ, span: Span) -> Result<runtime::Tag, Diagnostic> {
		let label = match (self.has_eq(key_typ, false), self.has_eq(key_typ, true)) {
			(true, _) => return Ok(map_key_tag(key_typ)),
			(_, true) => "a custom `Eq` has no hash to match",
			_ => "its values don't compare with `==`",
		};
		fail(format!("{key_typ} cannot be used as a map key"), span, label)
	}

	pub(super) fn call_map_new(&mut self, key: &Typ, val: &Typ) -> Value {
		let desc = self.trace_desc(&format!("map {}", val.key()), &Typ::Tuple(vec![(None, val.clone())]));
		let keys = match self.key_tag(key, Span::default()) {
			Ok(runtime::Tag::Key) => {
				self.trace_desc(&format!("key {}", key.key()), &Typ::Tuple(vec![(None, key.clone())]))
			}
			_ => self.b.ins().iconst(self.int, 0),
		};
		self.rt_call("map_new", &[desc, keys]).unwrap()
	}

	// Runtime map operations.
	pub(super) fn map_rt(&mut self, op: &str, map: Value, tag: runtime::Tag, bits: Value, extra: &[Value]) -> Value {
		let tag_v = self.b.ins().iconst(self.int, tag as i64);
		self.rt_call(&format!("map_{op}"), &[&[map, tag_v, bits], extra].concat())
			.unwrap()
	}

	// A map's keys or values as an array.
	pub(super) fn map_entries(&mut self, map: Value, keys: bool, elem: &Typ) -> Value {
		let width = self.elem_stride(elem);
		let keys = self.b.ins().iconst(self.int, keys as i64);
		let width = self.b.ins().iconst(self.int, width);
		self.rt_call("map_entries", &[map, keys, width]).unwrap()
	}

	// Dispatch a trait-object method through its vtable.
	pub(super) fn dyn_call(
		&mut self,
		boxv: Value,
		tn: &str,
		method: &str,
		args: &[Spanned<Expr>],
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let ((_, def, _), sub) = self.types.trait_instance(tn);
		let types = self.types.with_type_params(&sub);
		let Some((idx, decl)) = trait_fns(&def.methods).enumerate().find(|(_, f)| f.name == method) else {
			return Err(unknown_member(format!("trait `{tn}`"), "method", method, span));
		};

		let Func { params, ret, .. } = decl;
		if params.first().is_some_and(|p| p.access == Access::Move) {
			let msg = format!("cannot call `{method}` through a `{tn}` object");
			return fail(msg, span, "an object only borrows its data");
		}

		// Self/?Self/[]Self
		let bare = matches!(ret, Some((TypeExpr::Name("Self"), _)));
		let opt = self_option(ret);
		let elems = matches!(ret, Some((TypeExpr::Array(TypeExpr::Name("Self")), _)));
		if !object_safe(decl) {
			let msg = format!("cannot call `{method}` through a `{tn}` object");
			return fail(msg, span, "uses `Self` beyond the receiver");
		}

		let mut typs = vec![FnParam::new(Typ::Trait(tn.into()))];
		for p in params.iter().skip(1) {
			typs.push(FnParam::of(p, access_wrap(p.access, types.resolve(&p.typ, p.span)?)));
		}

		let ret = match ret {
			_ if bare => Typ::Trait(tn.into()),
			_ if opt => self.types.core_enum(role::OPTION, &[Typ::Trait(tn.into())]),
			_ if elems => Typ::Array(Box::new(Typ::Trait(tn.into()))),
			Some((te, s)) => types.resolve(te, *s)?,
			None => Typ::unit(),
		};
		let (vtable, data) = self.unbox(boxv);
		let fnptr = self.ld_word(vtable, (idx * 8) as i32);
		let typ = Typ::Fn(typs, Box::new(ret));
		let kept = self.pack_call.take_if(|_| opt);
		let (val, typ) = self.call_value(method, Callee::Addr(fnptr), &typ, args, Some(data), span)?;
		self.pack_call = self.pack_call.or(kept);

		if opt {
			let (tag, done) = (self.ld_word(val, 0), self.b.create_block());
			self.on_variant(tag, 1, done, |s| {
				let (desc, data) = (s.ld_word(boxv, -16), s.ld_word(val, 8));
				let boxv = s.box_with(desc, vtable, data);
				s.st(val, 8, boxv);
			});
			self.enter(done);
		}

		if elems {
			let (desc, data) = (self.ld_word(boxv, -16), self.array_data(val));
			self.each_elem(val, &typ, |s, i, ev| {
				let (boxp, at) = (s.box_with(desc, vtable, ev), s.nth_addr(data, i, &Typ::ISize));
				s.st(at, 0, boxp);
			});
		}

		if !bare {
			return Ok((val, typ));
		}

		let desc = self.ld_word(boxv, -16);
		let boxp = self.box_with(desc, vtable, val);
		self.temp(boxp, &typ);
		Ok((boxp, typ))
	}

	// Dyn-dispatch `message()` on a boxed `Error`.
	pub(super) fn error_message(&mut self, boxv: Value) -> Value {
		let Ok((s, _)) = self.dyn_call(boxv, role::ERROR.path(), "message", &[], Span::default()) else {
			unreachable!("core::Error always has `message`")
		};
		s
	}

	// Read a required trait field.
	pub(super) fn trait_field(
		&mut self,
		boxv: Value,
		tn: &str,
		field: &str,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let (_, def, _) = self.types.trait_instance(tn).0;
		let Some(idx) = def.fields.iter().position(|f| f.name == field) else {
			return Err(unknown_member(format!("trait `{tn}`"), "field", field, span));
		};

		let ftyp = self.types.resolve(&def.fields[idx].typ, def.fields[idx].span)?;
		let (vtable, data) = self.unbox(boxv);
		let m = trait_fns(&def.methods).count();

		// slot offset lives after the method pointers in the vtable
		let off = self.ld_word(vtable, ((m + idx) * 8) as i32);
		let addr = self.rt_call("trait_field", &[data, off]).unwrap();
		let v = self.ld_typ(addr, 0, &ftyp);
		Ok((v, ftyp))
	}
}

// Mark a C call's fn-typed params `@c`, so their args pass a C address.
fn c_fn_params(params: &mut [FnParam]) {
	for p in params.iter_mut().filter(|p| matches!(p.typ, Typ::Fn(..))) {
		p.typ = Typ::Annotated(vec![role::C.path().into()], Box::new(p.typ.clone()));
	}
}
