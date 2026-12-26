use crate::compiler::role;

use super::*;

impl<'a, M: Module> Translator<'a, M> {
	pub fn expr(&mut self, expr: &Spanned<Expr>) -> Result<TypedVal, Diagnostic> {
		self.lower(expr, None)
	}

	// Get the array or set place for an append operation, if any.
	fn append_target(&mut self, l: &Spanned<Expr>) -> Option<(String, Spanned<Expr>)> {
		if let Expr::Binary(BinOp::Shl, l, _) = &l.0 {
			return self.append_target(l);
		}
		let Expr::Ident(n) = &Self::place_root(l).0 else {
			return None;
		};

		let typ = self.type_of(l).ok()?;
		let set = matches!(&typ, Typ::Map(_, value) if value.is_unit());
		let grows = set || !matches!(l.0, Expr::Slice { .. }) && matches!(typ, Typ::Array(_));
		grows.then(|| (n.clone(), l.clone()))
	}

	// The local under a `<<` overload that appends rather than shifts.
	fn grow_target(&mut self, l: &Spanned<Expr>) -> Option<String> {
		match &l.0 {
			Expr::Ident(n) => {
				let typ = self.vars.get(n)?.typ.clone();
				let sig = (self.fill(&typ, role::SHL.path(), "shl", 2))
					.or_else(|| self.sole_fill(&format!("{}.shl", typ.nominal()?)))?;
				(sig.access[0] == Access::Mut || !matches!(sig.params[1].typ, Typ::Int(_))).then(|| n.clone())
			}
			Expr::Binary(BinOp::Shl, l, _) => self.grow_target(l),
			_ => None,
		}
	}

	// Boxes packs back into the `?T` or `!T` it stands for.
	fn rebox(&mut self, val: Value, typ: Typ) -> TypedVal {
		let (Some(res), Typ::Tuple(fields)) = (self.types.pack_ret(&typ), &typ) else {
			return (val, typ);
		};
		let slots = Vec::from_iter((0..).zip(fields).map(|(at, field)| self.ld_typ(val, at * 8, &field.1)));
		(self.pack_box(&slots, &res), res)
	}

	// Lowers a flow operand, keeping the `?V` an index or cast drops in value position.
	pub(super) fn flow_operand(&mut self, value: &Spanned<Expr>, hint: Option<&Typ>) -> Result<TypedVal, Diagnostic> {
		match &value.0 {
			Expr::Index { .. } | Expr::Slice { .. } | Expr::Cast { .. } | Expr::Field { .. } | Expr::Bind { .. } => {
				let (mut val, mut typ) = self.lower(value, Some(&Typ::Enum(role::OPTION.path().into())))?;
				// rebind what the tail moved out by a read
				if let Expr::Bind { name, mutable, .. } = &value.0
					&& self.is_affine(&typ)
				{
					(val, typ) = self.rebox(val, typ);
					self.bind_local(name, val, typ.clone(), *mutable);
				}
				Ok((val, typ))
			}
			_ => self.lower(value, hint),
		}
	}

	// Lowers a flow tool's operand, keeping a `!T` call as its pack.
	pub(super) fn pack_operand(&mut self, value: &Spanned<Expr>, hint: Option<&Typ>) -> Result<TypedVal, Diagnostic> {
		let operand = match &value.0 {
			Expr::Bind { value: Some(bound), .. } => bound,
			_ => value,
		};
		let call = matches!(
			operand.0,
			Expr::Call { .. } | Expr::MethodCall { .. } | Expr::Apply { .. }
		);

		let outer = std::mem::replace(&mut self.pack_call, call.then_some(operand.1));
		let out = self.flow_operand(value, hint.filter(|_| call));
		self.pack_call = outer;
		out
	}

	// Whether a fallible operator keeps its Option for a hint.
	fn keeps_option(&self, hint: Option<&Typ>) -> bool {
		let hint = hint.map(|hint| self.types.pack_ret(hint).unwrap_or_else(|| hint.clone()));
		matches!(hint, Some(Typ::Enum(n)) if n.split('[').next() == Some(role::OPTION.path()))
	}

	// Whether an index keeps its Option for a hint, unless the hint is the element itself.
	fn keeps_index(&self, hint: Option<&Typ>, elem: &Typ) -> bool {
		let hint = hint.map(|hint| self.types.pack_ret(hint).unwrap_or_else(|| hint.clone()));
		self.keeps_option(hint.as_ref()) && hint.as_ref() != Some(elem)
	}

	// Make a `typ` Option of `val` when `hit`.
	pub(super) fn some_if(&mut self, hit: Value, val: Value, typ: &Typ) -> TypedVal {
		let opt = self.types.core_enum(role::OPTION, std::slice::from_ref(typ));
		if self.is_affine(typ) && !self.temps.contains_key(&val) && self.types.opt_niche(&opt).is_none() {
			let tag = self.intcast(hit, self.int, false);
			return (self.frame_slots(&[tag, val]), opt);
		}

		let out = self.make_option(&opt, None);
		if self.types.opt_niche(&opt).is_some() {
			return (self.b.ins().select(hit, val, out), opt);
		}
		self.when(hit, |s| {
			let payload = s.copy_in(val, typ);
			s.st(out, 0, hit);
			s.st(out, 8, payload)
		});
		(out, opt)
	}

	// Yield `val` when `hit`, else zero.
	pub(super) fn or_zero(&mut self, hit: Value, val: Value, typ: &Typ, span: Span) -> Result<TypedVal, Diagnostic> {
		let out = self.b.declare_var(self.b.func.dfg.value_type(val));
		let (owner, null) = (self.b.declare_var(self.int), self.b.ins().iconst(self.int, 0));
		let miss = self.b.ins().icmp_imm_s(IntCC::Equal, hit, 0);

		self.b.def_var(out, val);
		self.b.def_var(owner, null);
		self.when(miss, |s| {
			let zero = s.zero_or_err(typ, span)?;
			s.b.def_var(out, zero);
			s.needs_release(typ).then(|| s.b.def_var(owner, zero));
			Ok::<_, Diagnostic>(())
		})?;
		self.own_local(owner, typ);
		self.flagged.push(owner);
		Ok((self.b.use_var(out), typ.clone()))
	}

	// Lower const `key`, checked against its type if declared.
	fn lower_const(&mut self, key: &str, value: &Spanned<Expr>) -> Result<TypedVal, Diagnostic> {
		match self.types.consts.binds.get(key) {
			Some((te, at)) if !matches!(te, TypeExpr::Infer(_)) => {
				let target = self.types_at(*at).resolve(te, *at)?;
				let val = self.check_typed(value, &target, "does not match the declared type")?;
				Ok((val, target))
			}
			_ => self.expr(value),
		}
	}

	pub(super) fn lower(&mut self, expr: &Spanned<Expr>, hint: Option<&Typ>) -> Result<TypedVal, Diagnostic> {
		if let Some(Typ::Fn(params, _)) = hint
			&& let Some(dot) = dot_fn(expr).or_else(|| op_fn(expr, params.len()))
		{
			return self.lower(&dot, hint);
		}
		if let Some(t) = hint
			&& let Some(v) = self.coerce_lit(expr, t)?
		{
			return Ok((v, t.clone()));
		}

		match &expr.0 {
			Expr::Int(n) => match int_word(*n) {
				Some(bits) => Ok((self.b.ins().iconst(types::I64, bits), Typ::Int(64))),
				None => fail(format!("{n} is out of range for int"), expr.1, "needs a wider type"),
			},
			Expr::Rune(n) => Ok((self.b.ins().iconst(types::I32, *n), Typ::Rune)),
			Expr::Bool(v) => Ok((self.b.ins().iconst(self.int, *v as i64), Typ::Bool)),
			Expr::Float(x) => Ok((self.b.ins().f64const(*x), Typ::Float(64))),
			Expr::String(s) => Ok((self.str_const(s), Typ::Str)),
			Expr::Atom(name) => Ok((self.atom_const(name), Typ::Atom)),

			Expr::EnumShorthand { variant, .. } => Err(Diagnostic::new(
				format!("cannot infer the enum type of `.{variant}` here"),
				expr.1.into_range(),
			)
			.with_label("no enum type is expected in this position")
			.with_note(format!("qualify it as `Color.{variant}`, or pass it as a fn"))),

			Expr::OpRef(_) => fail(
				"an operator is a value only where a fn is expected",
				expr.1,
				"no fn of its operand count is expected here",
			),

			Expr::ArgMod(a, _) => fail(
				format!("`{a}` is only allowed on call arguments"),
				expr.1,
				"not a call argument",
			),

			Expr::Foreign => fail(
				"foreign is only allowed as a module-level binding",
				expr.1,
				"not a module-level binding",
			),

			Expr::Ident(name) => match self.local(name, expr.1.into_range()) {
				Ok(local) => {
					let val = self.read_local(&local);
					Ok((val, local.typ))
				}
				Err(e) if self.vars.contains_key(name) => Err(e),
				Err(e) => match self.funcs.get(self.qualify(name).as_ref()).cloned() {
					Some(sig) => {
						if sig.unsafe_call {
							self.require_unsafe(name, expr.1)?;
						}
						let obj = self.fn_object(sig.id);
						let val = if sig.foreign { self.ld_word(obj, 0) } else { obj };
						Ok((val, sig.value_typ()))
					}
					None => {
						let key = self.qualify(name).into_owned();
						let visible = key.contains("::") || !self.script;
						let found = |c: &&Spanned<Expr>| visible || matches!(c.0, Expr::Comp(_));
						match self.types.consts.map.get(&key).filter(found).cloned() {
							Some(c) => self.lower_const(&key, &c),
							None => match self.types.type_params.get(name) {
								Some(Typ::Const(lit)) => self.lower(&((**lit).clone(), expr.1), hint),
								_ => match self.through_with(expr)? {
									Some(m) => self.lower(&m, hint),
									None => self
										.lower(&(Expr::TypePat(TypeExpr::Name(name.clone())), expr.1), hint)
										.map_err(|_| e),
								},
							},
						}
					}
				},
			},

			Expr::Dollar => self.dollar(),

			Expr::Is { subject, typ, negated } => {
				let tn = match typ {
					TypeExpr::Name(n) => self.types.scope.lookup(n).unwrap_or(n).clone(),
					_ => String::new(),
				};
				if let Expr::Call { name, args, .. } = &subject.0
					&& let [x] = args.as_slice()
					&& !self.vars.contains_key(name)
					&& self.qualify(name) == "core::type"
				{
					let typ = self.type_of(x)?;
					let holds = self.claims(&typ, &tn) ^ negated;
					return Ok((self.b.ins().iconst(self.int, holds as i64), Typ::Bool));
				}
				if let Some(te) = TypeExpr::from_expr(&subject.0)
					&& (matches!(subject.0, Expr::TypePat(_) | Expr::Resolved(..))
						|| matches!(&te, TypeExpr::Name(name) | TypeExpr::Generic(name, _) if !self.vars.contains_key(name)))
				{
					let typ = self.types.resolve(&te, subject.1)?;
					let holds = self.claims(&typ, &tn) ^ negated;
					return Ok((self.b.ins().iconst(self.int, holds as i64), Typ::Bool));
				}
				let (obj, vt) = self.expr(subject)?;
				let cc = match negated {
					true => IntCC::NotEqual,
					false => IntCC::Equal,
				};
				let (sv, st) = self.deref(obj, &vt);
				if st.is_enumish() {
					let (disc, binds) = self.enum_pattern(expr, &st)?;
					if !binds.is_empty() {
						return fail(format!("`{st}` is checked by its variants"), expr.1, "ex: `.some`");
					}
					let tag = self.enum_tag(&st, sv);
					let hit = self.b.ins().icmp_imm_s(cc, tag, disc);
					return Ok((self.b.ins().uextend(self.int, hit), Typ::Bool));
				}
				let tn = match &vt {
					Typ::Trait(tn) => tn.clone(),
					Typ::Error => role::ERROR.path().to_string(),
					_ => {
						return fail(
							"`is` takes a type name or a trait object on the left",
							subject.1,
							format!("this is {vt}"),
						);
					}
				};
				let typ = self.types.resolve(typ, expr.1)?;
				if !self.world.trait_impls.contains(&(typ.key(), tn.clone())) {
					return Ok((self.b.ins().iconst(self.int, *negated as i64), Typ::Bool));
				}
				let want = self.vtable_addr(&typ.key(), &tn);
				let got = self.ld_word(obj, 0);
				let hit = self.b.ins().icmp(cc, got, want);
				Ok((self.b.ins().uextend(self.int, hit), Typ::Bool))
			}

			Expr::Negative(e) => {
				let (v, typ) = self.expr(e)?;
				let out = match self.own_field(&typ, role::NEG.path()) {
					int @ Typ::Int(_) if !matches!(e.0, Expr::Int(_)) => {
						let zero = self.int_const(cl_type(int, self.int), 0);
						self.arith(BinOp::Sub, (zero, int.clone()), (v, int.clone()), e, expr.1)?.0
					}
					Typ::Int(_) => self.b.ins().ineg(v),
					Typ::Float(16) => {
						let wide = self.widen_f16(v, &typ);
						let neg = self.b.ins().fneg(wide);
						self.numcast(neg, &Typ::Float(32), &typ)
					}
					Typ::Float(_) => self.b.ins().fneg(v),
					t => match self.fill(t, role::NEG.path(), "neg", 1) {
						Some(sig) => return Ok(self.emit_call(&sig, &[v])),
						None => {
							return fail(format!("cannot negate {typ}"), expr.1, format!("claim `Neg` for `{t}`"));
						}
					},
				};
				Ok((out, typ))
			}

			Expr::Binary(op, l, r) => match op {
				BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
					let sides = self.operands(l, r, |_, typ| typ.clone())?;
					self.cmp(*op, sides, &r.0, expr.1)
				}
				BinOp::And => self.logical(true, l, r),
				BinOp::Or => self.logical(false, l, r),
				BinOp::In => self.in_op(l, r),
				BinOp::Shl => match self.append_target(l) {
					// arrays append, ints shift
					Some((name, mut place)) => {
						let binds = crate::ast::pin(&mut place);
						if let Expr::Binary(..) = l.0 {
							self.expr(l)?;
						} else {
							for bind in &binds {
								self.expr(bind)?;
							}
						}
						let (place, value) = (Box::new(place), r.clone());
						self.lower(&(Expr::Append { name, place, value }, expr.1), hint)
					}
					// overloaded appending
					None if let Some(name) = self.grow_target(l) => {
						self.expr(l)?;
						let (recv, args) = (Box::new((Expr::Ident(name.clone()), l.1)), vec![(**r).clone()]);
						let call = Expr::MethodCall {
							recv,
							method: "shl".into(),
							type_args: vec![],
							args,
						};
						let assign = crate::ast::assign((Expr::Ident(name), l.1), None, (call, expr.1), expr.1);
						self.lower(&assign, hint)
					}
					None => self.binop(*op, l, r, expr.1),
				},
				_ => self.binop(*op, l, r, expr.1),
			},
			Expr::Not(e) => {
				let (v, typ) = self.expr(e)?;
				let out = match self.own_field(&typ, role::NOT.path()) {
					t if *t == Typ::Bool => self.b.ins().bxor_imm_s(v, 1),
					t @ (Typ::Int(_) | Typ::UInt(_) | Typ::ISize | Typ::USize) => {
						let v = self.b.ins().bnot(v);
						self.narrow(v, t)
					}
					t if t.nominal().is_some() => match self.fill(t, role::NOT.path(), "not", 1) {
						Some(sig) => return Ok(self.emit_call(&sig, &[v])),
						None => {
							return fail(
								format!("cannot apply `!` to {typ}"),
								expr.1,
								format!("claim `Not` for `{t}`"),
							);
						}
					},
					t @ (Typ::Fn(params, ret) | Typ::Closure(params, ret, _)) if **ret == Typ::Bool => {
						let callee = format!("$not{}", self.vars.len());
						self.hidden_local(callee.clone(), v, typ.clone());
						let args = (0..params.len()).map(|i| (Expr::Ident(format!("${i}")), expr.1)).collect();
						let call = Expr::Call { name: callee, type_args: vec![], args };
						let body = [(Expr::Not(Box::new((call, expr.1))), expr.1)];
						let sig = AnonSig::Inferred(t.clone());
						return Ok(self.declare_anon_fn(&None, &[], false, sig, &body, expr.1)?.0);
					}
					_ => {
						return fail(
							format!("expected Bool or an integer, got {typ}"),
							expr.1,
							"`!` needs a Bool or integer operand",
						);
					}
				};
				Ok((out, typ))
			}
			Expr::Recv(e) => {
				let (v, typ) = self.expr(e)?;
				let sig = (typ.nominal()).and_then(|n| {
					self.fill(&typ, role::RECV.path(), "recv", 1)
						.or_else(|| self.sole_fill(&format!("{n}.recv")))
				});
				match sig {
					Some(sig) => Ok(self.emit_call(&sig, &[v])),
					None => fail(
						format!("cannot receive from {typ}"),
						expr.1,
						"claim `Recv` to overload `<-`",
					),
				}
			}

			Expr::Call { name, type_args, args } => {
				let qn = self.qualify(name).to_string();
				self.check_type_args(name, &qn, type_args, expr.1)?;
				if let Some(local) = self.vars.get(name).cloned() {
					let callee = self.read_local(&local);
					return self.call_value(name, Callee::Object(callee), &local.typ, args, None, expr.1);
				}
				if let Some(out) = self.comp_call(&qn, expr, hint)? {
					return Ok(out);
				}
				match self.builtin_call(name, args, expr.1)? {
					Some(result) => Ok(result),
					None => match self.funcs.get(&qn).cloned() {
						Some(sig) => self.call_sig(name, sig, None, None, args, expr.1),
						None => match self.world.generic_fns.get(&qn).cloned() {
							Some(_) => self.call_generic(&qn, type_args, args, None, expr.1, hint),
							None if matches!(name.as_str(), "assert" | "panic") => {
								fail(format!("`{name}` is a macro"), expr.1, format!("write `{name}!(...)`"))
							}
							None => match self.through_with(expr)? {
								Some(member) => self.lower(&member, hint),
								None => fail(format!("undefined function `{name}`"), expr.1, "not defined"),
							},
						},
					},
				}
			}

			Expr::Cast { target, args } => {
				if let (TypeExpr::Name(local), [(Expr::Ident(field), _)]) = (&target.0, &args[..])
					&& self.vars.contains_key(local)
				{
					let (tuple, field) = (Box::new((Expr::Ident(local.clone()), target.1)), field.clone());
					return self.lower(&(Expr::Field { tuple, field }, expr.1), hint);
				}
				if let Some(built) = self.path_variant(&target.0, || args, hint, expr.1) {
					return built;
				}

				let keep = self.keeps_option(hint);
				let typ = self.types.resolve(&target.0, target.1)?;
				let (val, out) = self.cast_to(&typ, args, expr.1)?;
				let Some(inner) = self.types.option_inner(&out).filter(|_| out != typ && !keep) else {
					return Ok((val, out));
				};

				let (ok, payload) = (self.enum_tag(&out, val), self.opt_payload(val, &out, &inner, 8));
				self.or_zero(ok, payload, &inner, expr.1)
			}

			Expr::Apply { callee, args } => {
				// a lone value arg parsed as an index, because only the resolver knows what a name is
				if let Expr::Index { collection, index } = &callee.0
					&& let Expr::Ident(n) = &collection.0
					&& !self.vars.contains_key(n)
					&& self.world.generic_fns.contains_key(self.qualify(n).as_ref())
				{
					let (key, arg) = (self.qualify(n).to_string(), [(TypeExpr::Value(index.clone()), index.1)]);
					return self.call_generic(&key, &arg, args, None, expr.1, hint);
				}
				let (val, typ) = self.expr(callee)?;
				self.call_value(&typ.to_string(), Callee::Object(val), &typ, args, None, expr.1)
			}

			Expr::MacroCall { name, args } => self.macro_call(name, args, expr.1),

			Expr::MethodCall { recv, method, type_args, args } => {
				let dotted = self.dotted_type(recv);
				let recv = dotted.as_ref().unwrap_or(recv);

				// `Foo[T].new()` is `Foo.new[T]()`
				if let Some(TypeExpr::Generic(name, targs)) = TypeExpr::from_expr(&recv.0)
					&& !self.vars.contains_key(&name)
					&& self.types.generics.structs.contains_key(self.qualify(&name).as_ref())
				{
					let targs = targs.into_iter().map(|te| (te, recv.1));
					let type_args = targs.chain(type_args.iter().cloned()).collect();
					let (recv, method, args) = (Box::new((Expr::Ident(name), recv.1)), method.clone(), args.clone());
					return self.lower(&(Expr::MethodCall { recv, method, type_args, args }, expr.1), hint);
				}

				// access to an imported module's function
				if let Some((module, target)) = self.import_item(&recv.0, method, expr.1)? {
					let Expr::Ident(m) = &recv.0 else {
						unreachable!("an import is a name")
					};
					let call = Expr::Call {
						name: format!("{m}.{method}"),
						type_args: type_args.clone(),
						args: args.clone(),
					};
					if let Some(out) = self.comp_call(&format!("{module}::{target}"), &(call, expr.1), hint)? {
						return Ok(out);
					}
					return self.module_call(&module, &target, type_args, args, expr.1, hint);
				}

				// enum payload
				if let Expr::Ident(name) = &recv.0
					&& !self.vars.contains_key(name)
					&& self.types.enums.borrow().contains_key(self.qualify(name).as_ref())
				{
					let name = self.qualify(name).to_string();
					if !self.funcs.contains_key(&format!("{name}.{method}"))
						&& self.enum_variants(&name).iter().any(|v| v.name == *method)
					{
						let msg = format!("`{name}.{method}` is a variant, not a method");
						return fail(msg, expr.1, format!("write `{name}.{method}.( … )` or `.{{ … }}`"));
					}
				}

				// generic enum variants
				if let Some(instance) = self.enum_instance(recv)
					&& !self.has_fill(&instance, method)
				{
					let typ = Typ::Enum(instance.clone());
					if method == "from_index" && args.len() == 1 && self.types.plain_enum(&typ) {
						return self.enum_from_index(typ, args);
					}
					if matches!(method.as_str(), "from" | "try_from") {
						return self.enum_from(&instance, args, expr.1);
					}

					if method == "scan" && self.types.plain_enum(&typ) {
						let backing = self.variants_of(&typ).first().and_then(|v| v.backing.clone());
						let scans = backing.as_ref().is_some_and(|raw| self.claims(raw, role::SCAN.path()));
						let role = if scans { role::SCAN_BACKED } else { role::SCAN_VARIANTS };
						let raw = backing.map_or("()".into(), |raw| raw.to_string());
						let type_args = [instance, raw].map(|tn| (TypeExpr::Name(tn), expr.1)).into();
						let name = role.path().into();
						return self.expr(&(Expr::Call { name, type_args, args: args.clone() }, expr.1));
					}

					if self.variants_of(&typ).iter().any(|v| v.name == *method) {
						return self.construct_variant(&instance, method, args, expr.1);
					}
				}
				if let Some((n, d)) = self.generic_variant(recv, method) {
					return self.infer_variant(&n, &d, method, args, hint, expr.1);
				}

				// method call is static when `recv` names a type
				let (sname, bound) = if let Expr::Ident(name) = &recv.0
					&& !self.vars.contains_key(name)
					&& (self.types.structs.contains_key(self.qualify(name).as_ref())
						|| self.types.enums.borrow().contains_key(self.qualify(name).as_ref())
						|| self.types.generics.structs.contains_key(self.qualify(name).as_ref())
						|| self.types.generics.enums.contains_key(self.qualify(name).as_ref())
						|| matches!(
							self.types.aliases.get(self.qualify(name).as_ref()),
							Some(TypeExpr::TupleStruct(..))
						)) {
					(self.qualify(name).to_string(), None)
				} else if let Some(instance) = self.enum_instance(recv) {
					(instance, None)
				} else if let Expr::Ident(name) = &recv.0
					&& !self.vars.contains_key(name)
					&& let Some(owner) = self.types.named(name, recv.1).ok().as_ref().and_then(method_owner)
				{
					(owner, None)
				} else {
					let (recv_val, recv_typ) = self.expr(recv)?;
					let (recv_val, recv_typ) = self.deref(recv_val, &recv_typ);
					let has_str_impl = matches!(
						recv_typ,
						Typ::Struct(..) | Typ::TupleStruct(..) | Typ::Enum(..) | Typ::Sum(..) | Typ::CStr | Typ::Rune
					);

					if matches!(method.as_str(), "str" | "repr") && args.is_empty() && !has_str_impl {
						self.hover(recv.1.end..expr.1.end, method, |name| {
							format!("{name}: fn({recv_typ}) str")
						});
						return Ok((self.derived_str(recv_val, &recv_typ, method == "repr"), Typ::Str));
					}

					if method == "len" && args.is_empty() {
						let len = match &recv_typ {
							Typ::Array(_) | Typ::FixedArray(..) | Typ::Str => {
								Some(self.array_parts(recv_val, &recv_typ).1)
							}
							Typ::Map(..) => self.rt_call("map_len", &[recv_val]),
							t if let Some((_, arr)) = t.keyed() => Some(self.array_parts(recv_val, arr).1),
							_ => None,
						};

						if let Some(len) = len {
							self.hover(recv.1.end..expr.1.end, method, |name| {
								format!("{name}: fn({recv_typ}) int")
							});
							return Ok((self.intcast(len, types::I64, true), Typ::Int(64)));
						}
					}

					if matches!(method.as_str(), "index" | "ord")
						&& args.is_empty()
						&& self.types.plain_enum(&recv_typ)
						&& method_owner(&recv_typ).is_none_or(|o| !self.funcs.contains_key(&format!("{o}.{method}")))
					{
						self.hover(recv.1.end..expr.1.end, method, |name| {
							format!("{name}: fn({recv_typ}) int")
						});
						let tag = self.enum_tag(&recv_typ, recv_val);
						let mut tag = self.intcast(tag, types::I64, true);
						if method == "index" {
							tag = self.enum_index(&recv_typ, tag);
						}
						return Ok((tag, Typ::Int(64)));
					}

					if let Typ::Trait(tn) = &recv_typ {
						let key = format!("{}.{method}", rc::base_name(tn));
						if self.world.generic_fns.contains_key(&key)
							&& !has_slot(&self.types.trait_instance(tn).0.1.methods, method)
						{
							let recv = Some(((recv_val, recv_typ.clone()), recv));
							return self.call_generic(&key, type_args, args, recv, expr.1, hint);
						}
						if let Some(sig) = self.funcs.get(&key).cloned() {
							return self.call_sig(&key, sig, Some(recv_val), Some(recv), args, expr.1);
						}
						return self.dyn_call(recv_val, tn, method, args, expr.1);
					}

					// Error trait
					if recv_typ == Typ::Error {
						return self.dyn_call(recv_val, role::ERROR.path(), method, args, expr.1);
					}
					let Some(owner) = method_owner(&recv_typ) else {
						let msg = format!("`{recv_typ}` has no methods");
						return fail(msg, recv.1, "methods are only defined on structs and primitives");
					};
					(owner, Some((recv_val, recv_typ)))
				};

				// interpolate type names
				if bound.is_none()
					&& method == "str"
					&& args.is_empty()
					&& self.funcs.get(&format!("{sname}.str")).is_none_or(|sig| !sig.params.is_empty())
				{
					let (val, typ) = self.expr(recv)?;
					return Ok((self.derived_str(val, &typ, false), Typ::Str));
				}

				let path = format!("{sname}.{method}");
				if has_ann(self.types.consts.anns, &path, role::INTRINSIC.path()) {
					let recv = bound.as_ref().map(|(v, _)| *v);
					match path.as_str() {
						"core::ptr.array" => return self.ptr_array(recv, type_args, args, expr.1),
						"core::ptr.read" => return self.ptr_copy(true, recv, type_args, args, expr.1),
						"core::ptr.write" => return self.ptr_copy(false, recv, type_args, args, expr.1),
						_ => {}
					}
				}

				// treat `T.m(mut x)` like calling a struct method
				if bound.is_none()
					&& let Some((Expr::ArgMod(Access::Mut, x), _)) = args.first()
					&& !self.has_fill(&sname, method)
				{
					let (recv, args) = (x.clone(), args[1..].to_vec());
					let (method, type_args) = (method.clone(), type_args.clone());
					return self.expr(&(Expr::MethodCall { recv, method, type_args, args }, expr.1));
				}

				let recv_expr = bound.is_some().then_some(recv);
				self.check_member(&sname, method, expr.1)?;
				let base = rc::base_name(&sname);
				let (mut key, mut gkey) = match self.extension(base, method, expr.1)? {
					Some(ext) => (ext.clone(), ext),
					None => (format!("{sname}.{method}"), format!("{base}.{method}")),
				};

				// call sibling defaults
				let shadowed = (format!("{key}#default"), format!("{gkey}#default"));
				if self.default && self.self_type.as_ref() == Some(&sname) {
					let sig = |k: &str| self.self_sig(k, &bound.as_ref()?.1);
					let differs = sig(&shadowed.1).is_some_and(|default| sig(&gkey) != Some(default));
					if self.funcs.contains_key(&shadowed.0) || differs {
						(key, gkey) = shadowed;
					}
				}
				self.check_type_args(method, &gkey, type_args, expr.1)?;

				if let Some((_, rt)) = bound.as_ref().filter(|_| base == "fn") {
					let fit = |(k, d): (&String, &GenericFnDef)| {
						let shape = d.self_typ.as_ref().filter(|_| k.split('#').next() == Some(&gkey))?;
						self.world.fits_shape(&self.types, shape, &d.type_params, rt).then(|| k.clone())
					};
					gkey = self.world.generic_fns.iter().filter_map(fit).min().unwrap_or_default();
					key.clone_from(&gkey);
				}
				if let Some(sig) = self.funcs.get(&key).cloned() {
					return self.call_sig(&key, sig, bound.map(|(v, _)| v), recv_expr, args, expr.1);
				}

				// repeated claims
				if self.world.repeated.contains(&gkey)
					&& let Some((_, rt)) = &bound
					&& let typs = args.iter().map_while(|arg| self.type_of(arg).ok()).collect::<Vec<_>>()
					&& !typs.is_empty()
					&& let Some(sig) = self.generic_fill(rt, method, &typs)
				{
					return self.call_sig(&key, sig, bound.map(|(v, _)| v), recv_expr, args, expr.1);
				}

				// generic calls
				if self.world.generic_fns.contains_key(&gkey) {
					return self.call_generic(&gkey, type_args, args, bound.zip(recv_expr), expr.1, hint);
				}

				// blanket claims
				let skip = bound.is_some() as usize;
				let blanket = (bound.as_ref().map(|(_, t)| t.clone()))
					.or_else(|| self.types.named(&sname, expr.1).ok())
					.and_then(|rt| {
						let keys = self.blanket_fills(&rt, method);
						// the first arg disambiguates
						let arg = args.first().filter(|_| keys.len() > 1).and_then(|a| self.type_of(a).ok());
						let takes = |s: FnSig| s.params.get(skip).map(|p| access_peel(&p.typ)) == arg.as_ref();
						(keys.into_iter()).find(|k| arg.is_none() || self.self_instance(k, &rt).is_some_and(takes))
					});
				if let Some((sig, args)) = self.pick_fill(&key, skip, args, blanket.is_some())? {
					return self.call_sig(&key, sig, bound.map(|(v, _)| v), recv_expr, &args, expr.1);
				}
				if let Some((_, rt)) = &bound
					&& args.is_empty()
					&& let Some(sig) = self.find_fill(&key, 0, rt)
				{
					return self.call_sig(&key, sig, bound.map(|(v, _)| v), recv_expr, args, expr.1);
				}
				if let Some(k) = blanket {
					let targs = match bound {
						Some(_) => type_args.to_vec(),
						None => [vec![(TypeExpr::Name(sname.clone()), expr.1)], type_args.to_vec()].concat(),
					};
					return self.call_generic(&k, &targs, args, bound.zip(recv_expr), expr.1, hint);
				}

				// Display and Debug defaults
				if let Some((v, t)) = &bound
					&& matches!(method.as_str(), "str" | "repr")
					&& args.is_empty()
				{
					return Ok((self.derived_str(*v, t, method == "repr"), Typ::Str));
				}

				// make fn fields callable
				if let Some((recv, styp @ Typ::Struct(_, sfields))) = &bound
					&& let Some(i) = sfields.iter().position(|f| f.name == *method)
				{
					let field = self.types.layout(styp).unwrap_or_default().fields.remove(i);
					let v = self.ld_field(*recv, &field);
					return self.call_value(method, Callee::Object(v), &field.typ, args, None, expr.1);
				}

				// instance calls pierce embedded structs
				if let Some((recv_val, styp @ Typ::Struct(_, sfields))) = &bound {
					let owner = |sn: &str, inner: &[FieldDef]| {
						let keys = (format!("{sn}.{method}"), format!("{}.{method}", rc::base_name(sn)));
						let found = self.funcs.contains_key(&keys.0) || self.world.generic_fns.contains_key(&keys.1);
						found.then(|| (keys, Typ::Struct(sn.into(), inner.to_vec())))
					};

					if let Some((path, ((key, gkey), etyp))) = self.pierce(sfields, method, expr.1, owner)? {
						let embed = self.follow(*recv_val, styp, &path).0;
						let Some(sig) = self.funcs.get(&key).cloned() else {
							let recv = Some((embed, etyp)).zip(recv_expr);
							return self.call_generic(&gkey, type_args, args, recv, expr.1, hint);
						};
						return self.call_sig(&key, sig, Some(embed), recv_expr, args, expr.1);
					}
				}

				Err(unknown_member(format!("`{sname}`"), "method", method, expr.1))
			}

			// tuples
			Expr::Tuple(elems) => {
				if elems.is_empty() {
					return Ok(self.unit_value());
				}
				let want = match hint {
					Some(Typ::Tuple(fs)) if fs.len() == elems.len() => Some(fs),
					_ => None,
				};
				let ptr = self.stack_slot((elems.len() * 8) as u32);
				let mut fields = Vec::with_capacity(elems.len());
				for (i, (name, value)) in elems.iter().enumerate() {
					let (val, typ) = match want {
						Some(fs) => self.check_expr(value, &fs[i].1)?,
						None => self.expr(value)?,
					};
					let typ = word_slot(typ, value.1)?;
					self.move_resource(value, &typ)?;
					let val = self.copy_in(val, &typ);
					self.st(ptr, (i * 8) as i32, val);
					fields.push((name.clone(), typ));
				}
				let typ = Typ::Tuple(fields);
				self.temp(ptr, &typ);
				Ok((ptr, typ))
			}

			Expr::Field { tuple, field } => {
				if let Some(view) = control::place_key(&expr.0).and_then(|key| self.vars.get(&key).cloned()) {
					return Ok((self.read_local(&view), view.typ));
				}
				let dotted = self.dotted_type(tuple);
				let tuple = dotted.as_ref().unwrap_or(tuple);

				// access an imported module's items
				if let Some((module, target)) = self.import_item(&tuple.0, field, expr.1)? {
					let key = format!("{module}::{target}");
					let key = self.world.reexports.get(&key).cloned().unwrap_or(key);
					if let Some(l) = self.vars.get(&key).cloned().filter(|l| l.stat) {
						if !self.world.publics.is_visible(&key, &self.types.scope.module) {
							let msg = format!("`{field}` is private to module `{module}`");
							return fail(msg, expr.1, "not public");
						}
						self.require_pure(field, expr.1)?;
						let val = self.read_local(&l);
						return Ok((val, l.typ));
					}
					let (msg, label) = match self.types.consts.map.get(&key).cloned() {
						Some(c) if self.world.publics.is_visible(&key, &self.types.scope.module) => {
							return self.lower_const(&key, &c);
						}
						Some(_) => (format!("`{field}` is private to module `{module}`"), "not public"),
						None if self.funcs.contains_key(&key) || self.world.generic_fns.contains_key(&key) => {
							(format!("`{field}` is a function, call it"), "add `()`")
						}
						None => (format!("module `{module}` has no const `{field}`"), "no such const"),
					};
					let d = Diagnostic::new(msg, expr.1.into_range()).with_label(label);
					return Err(crate::loader::shadow_note(d, &module, &self.world.publics));
				}

				// a generic type's consts
				if let Expr::Ident(name) = &tuple.0
					&& !self.vars.contains_key(name)
					&& let qualified = self.types.scope.lookup(name).map_or(name.as_str(), |q| q)
					&& self.types.generics.structs.contains_key(qualified)
					&& let Some(c) = self.types.consts.map.get(&format!("{qualified}::{field}")).cloned()
				{
					return self.expr(&c);
				}

				// associated consts
				if let Expr::Ident(name) = &tuple.0
					&& !self.vars.contains_key(name)
					&& let Ok(t) = self.types.named(name, tuple.1)
				{
					// trait consts
					if let Some(c) = self.types.consts.map.get(&format!("{t}::{field}")).cloned() {
						let declared = (self.types.traits.iter())
							.filter(|(tn, _)| self.claims(&t, tn))
							.find_map(|(_, tr)| Some((tr.1.fields.iter().find(|f| f.name == *field)?, tr.2)))
							.and_then(|(f, home)| self.types.with_scope(home).resolve(&f.typ, f.span).ok());
						return self.check_expr(&c, &declared.unwrap_or(t));
					}

					if matches!(field.as_str(), "count" | "bits")
						&& let Some(n) = self.types.assoc_int(name, field)
					{
						return Ok((self.b.ins().iconst(self.int, n), Typ::Int(64)));
					}

					if let Some(v) = self.int_bound(&t, field) {
						return Ok((v, t));
					}

					if field == "size"
						&& let Some(n) = self.types.assoc_int(name, field)
					{
						return Ok((self.b.ins().iconst(self.int, n), Typ::USize));
					}
				}

				// unbound methods
				if let Some(sig) = self.type_method(expr) {
					let (arity, typ) = match hint {
						Some(t @ Typ::Fn(params, _)) => (params.len(), t.clone()),
						_ => (sig.params.len(), Typ::Fn(sig.value_params(), Box::new(sig.ret))),
					};

					let args = (0..arity).map(|i| (Expr::Ident(format!("${i}")), expr.1)).collect();
					let call = Expr::MethodCall {
						recv: Box::new(tuple.clone()),
						method: field.clone(),
						type_args: vec![],
						args,
					};

					let body = [(call, expr.1)];
					return Ok(self
						.declare_anon_fn(&None, &[], false, AnonSig::Inferred(typ), &body, expr.1)?
						.0);
				}

				// enum variants
				if let Expr::Ident(name) = &tuple.0
					&& !self.vars.contains_key(name)
					&& self.types.enums.borrow().contains_key(self.qualify(name).as_ref())
				{
					let name = self.qualify(name).to_string();
					return self.construct_variant(&name, field, &[], expr.1);
				}
				if let Some(instance) = self.enum_instance(tuple) {
					return self.construct_variant(&instance, field, &[], expr.1);
				}
				if let Some((n, d)) = self.generic_variant(tuple, field) {
					return self.infer_variant(&n, &d, field, &[], hint, expr.1);
				}

				let (ptr, typ) = self.expr(tuple)?;

				// a refined variant reads its payload
				if let Some(fields) = self.variant_fields(&typ) {
					let idx = tuple_index(&fields, field, expr.1)?;
					return Ok((
						self.ld_typ(ptr, 8 + idx as i32 * 8, &fields[idx].1),
						fields[idx].1.clone(),
					));
				}
				let (ptr, typ) = self.deref(ptr, &typ);

				// expose fields
				if typ == Typ::Ast {
					if field == "span" {
						let [start, end] = ["start", "end"].map(|m| self.ast_method(ptr, m, None));
						let step = (self.b.ins().iconst(self.int, 1), Typ::Int(64));
						return self.make_range((start, Typ::Int(64)), Some(end), step, false, expr.1);
					}
					let ret = match field.as_str() {
						"name" | "typ" | "kind" | "len" => Some(Typ::Ast),
						"doc" | "src" => Some(Typ::Str),
						f if crate::compiler::AST_FIELDS.contains(&f) => Some(Typ::Array(Box::new(Typ::Ast))),
						_ => None,
					};

					if let Some(ret) = ret {
						let val = self.ast_method(ptr, field, None);
						if ret != Typ::Ast {
							self.temp(val, &ret);
						}
						return Ok((val, ret));
					}
				}

				if let Typ::Trait(tn) = &typ {
					return self.trait_field(ptr, tn, field, expr.1);
				}

				if let Some((key, _)) = typ.keyed()
					&& field == "keys"
				{
					let discs = self
						.variants_of(&key)
						.iter()
						.map(|v| self.b.ins().iconst(self.int, v.disc))
						.collect();
					let (data, len) = self.heap_alloc(discs, &key);
					let typ = Typ::Array(Box::new(key));
					return Ok((self.make_array(data, len, &typ), typ));
				}

				// uncalled methods
				if !matches!(&typ, Typ::Struct(_, fs) if fs.iter().any(|f| f.name == *field))
					&& let Some(sig) = self.resolve_method(&typ, field)
					&& sig.params.first().is_some_and(|p| p.typ == typ)
				{
					let (span, rest) = (expr.1, sig.value_params()[1..].to_vec());
					let args = (0..rest.len()).map(|i| (Expr::Ident(format!("${i}")), span)).collect();
					let body = [self.call_on((ptr, typ.clone()), field, args, span)];
					let fsig = AnonSig::Inferred(Typ::Fn(rest, Box::new(sig.ret)));
					return Ok(self.declare_anon_fn(&None, &[], false, fsig, &body, span)?.0);
				}
				if self
					.world
					.generic_fns
					.contains_key(&format!("{}.{field}", rc::base_name(&typ.key())))
				{
					let msg = format!("generic method `{field}` can't be a value");
					return fail(msg, expr.1, "wrap the call in a fn literal");
				}

				// expose array/string fields
				if let Typ::Array(_) | Typ::FixedArray(..) | Typ::Str = &typ {
					if field == "ptr" {
						let data = self.array_parts(ptr, &typ).0;
						return Ok((
							data,
							self.types.resolve(&TypeExpr::Name(role::PTR.path().into()), expr.1)?,
						));
					}

					let Ok(n) = field.parse::<i64>() else {
						return fail(format!("{typ} has no field `{field}`"), expr.1, "no such field");
					};

					let idx = self.b.ins().iconst(self.int, n);
					if self.keeps_index(hint, array_elem(&typ)) {
						return Ok(self.load_index_opt((ptr, &typ), idx));
					}
					return Ok((self.load_index((ptr, &typ), idx, expr.1), array_elem(&typ).clone()));
				}

				// expose map fields
				if let Typ::Map(k, v) = &typ
					&& (field == "keys" || field == "values")
				{
					let elem = if field == "keys" { k } else { v };
					let typ = Typ::Array(elem.clone());
					let header = self.map_entries(ptr, field == "keys", elem);
					// keys are fresh, but values belong to the map
					if field == "values" {
						self.owning(header, elem);
					}
					self.temp(header, &typ);
					return Ok((header, typ));
				}

				if let Typ::Struct(sname, sfields) = &typ {
					self.check_member(sname, field, expr.1)?;
					// promote fields from embedded structs if applicable
					if !sfields.iter().any(|f| f.name == *field)
						&& let Some((path, inner, ftyp)) = self.promoted(sfields, field, expr.1)?
					{
						let (embed, layout) = self.follow(ptr, &typ, &path);
						let v = self.ld_field(embed, &layout.fields[inner]);
						return Ok((v, ftyp));
					}
					// a trait const or default settles fields that aren't stored
					if !sfields.iter().any(|f| f.name == *field)
						&& let Some(c) = self.types.consts.map.get(&format!("{sname}::{field}")).cloned()
					{
						return self.check_expr(&c, &typ);
					}
				}

				// a newtype has no heap block
				let transparent = typ.newtype().is_some();
				let layout = self.types.layout(&typ).unwrap_or_default();
				// structs are just fully-named tuples at the codegen level
				let typ = match typ {
					Typ::Struct(_, fields) => Typ::Tuple(fields.into_iter().map(|f| (Some(f.name), f.typ)).collect()),
					Typ::TupleStruct(_, fields) => Typ::Tuple(fields),
					other => other,
				};

				let fields = match &typ {
					Typ::Tuple(fields) => fields,
					_ => {
						return fail(format!("cannot access a field of {typ}"), tuple.1, "not a tuple");
					}
				};
				let idx = tuple_index(fields, field, expr.1)?;
				let field_typ = fields[idx].1.clone();
				if transparent {
					return Ok((ptr, field_typ));
				}
				let v = self.ld_field(ptr, &layout.fields[idx]);
				Ok((v, field_typ))
			}

			Expr::Array(elems) => match self.through_sum(hint, |t| matches!(t, Typ::Array(_))).as_ref() {
				Some(Typ::Array(elem)) => self.array_lit(elems, Some(elem), expr.1),
				Some(Typ::FixedArray(elem, n)) => self.fixed_lit(elems, Some((elem, *n)), expr.1),
				Some(t @ Typ::Map(..)) if elems.is_empty() => self.map_lit(&[], expr.1, Some(t)),
				_ => self.array_lit(elems, None, expr.1),
			},

			Expr::DotArray(None, elems) => match hint.and_then(|t| self.types.happy(t)).as_ref().or(hint) {
				Some(Typ::Array(elem)) => self.array_lit(elems, Some(elem), expr.1),
				Some(t @ Typ::FixedArray(..)) if elems.is_empty() => Ok((self.zero_or_err(t, expr.1)?, t.clone())),
				Some(Typ::FixedArray(elem, n)) => self.fixed_lit(elems, Some((elem, *n)), expr.1),
				Some(t @ Typ::Map(..)) if elems.is_empty() => self.map_lit(&[], expr.1, Some(t)),
				Some(t) if elems.is_empty() && t.keyed().is_some() => self.map_lit(&[], expr.1, Some(t)),
				Some(t) if let Some((_, Typ::FixedArray(elem, n))) = t.keyed() => {
					Ok((self.fixed_lit(elems, Some((elem, *n)), expr.1)?.0, t.clone()))
				}
				// built through `From[[]T]` fills
				Some(t)
					if let Some(sig) = self.pick_from(t, |p| matches!(p, Typ::Array(_)), expr.1)?
						&& let Typ::Array(elem) = access_peel(&sig.params[0].typ) =>
				{
					let spread = |e: &Spanned<Expr>| match self.type_of(e) {
						Ok(span) if span != **elem && is_range(&span) => (Expr::Spread(Box::new(e.clone())), e.1),
						_ => e.clone(),
					};
					let elems: Vec<_> = elems.iter().map(spread).collect();
					let (v, _) = self.array_lit(&elems, Some(elem), expr.1)?;
					Ok((self.emit_call(&sig, &[v]).0, t.clone()))
				}
				_ => self.fixed_lit(elems, None, expr.1),
			},

			Expr::DotTuple(args) => match hint {
				Some(t) => self.cast_to(t, args, expr.1),
				None => fail(
					"cannot infer the type of `.()` here",
					expr.1,
					"annotate the binding, or cast with `T.( ... )`",
				),
			},

			Expr::DotArray(Some((te, span)), elems) => {
				let typ = self.types.resolve(te, *span)?;
				match &typ {
					Typ::Array(elem) => self.array_lit(elems, Some(elem), expr.1),
					Typ::FixedArray(elem, n) => self.fixed_lit(elems, Some((elem, *n)), expr.1),
					Typ::Map(..) if elems.is_empty() => self.map_lit(&[], expr.1, Some(&typ)),
					_ if elems.is_empty() => fail(
						"an exact array literal needs elements",
						expr.1,
						format!("write `[]{typ}.[]` for an empty dynamic array"),
					),
					_ if elems.iter().any(|e| matches!(e.0, Expr::Spread(_))) => {
						self.array_lit(elems, Some(&typ), expr.1)
					}
					_ => self.fixed_lit(elems, Some((&typ, elems.len())), expr.1),
				}
			}

			Expr::Index { collection, index } => {
				let keep = self.keeps_option(hint);
				let (ptr, typ) = self.expr(collection)?;
				let (ptr, typ) = self.deref(ptr, &typ);

				let (arr, idx) = match &typ {
					Typ::Map(k, v) => {
						let (k, v) = (*k.clone(), *v.clone());
						let (tag, bits) = self.map_key(index, &k)?;
						let (slot, none) = (self.stack_slot(8), self.b.ins().iconst(self.int, 0));
						self.st(slot, 0, none);

						let hit = self.map_rt("find", ptr, tag, bits, &[slot]);
						let raw = self.ld_word(slot, 0);
						let val = self.unmap_bits(raw, &v);
						if !self.keeps_index(hint, &v) {
							return self.or_zero(hit, val, &v, expr.1);
						}

						return Ok(self.some_if(hit, val, &v));
					}
					t if let Some((key, arr)) = t.keyed() => (arr, self.key_slot(index, &key)?),
					Typ::Array(_) | Typ::FixedArray(..) | Typ::Str => {
						let (idx, ityp) = self.expr(index)?;
						if is_range(&ityp) {
							return self.range_slice((ptr, typ), idx, keep, collection.1);
						}
						let Typ::Int(_) = ityp else {
							let hint = scatter_read(&ityp).unwrap_or("not an Int");
							return fail(format!("index must be Int, got {ityp}"), index.1, hint);
						};

						(&typ, self.intcast(idx, self.int, true))
					}
					t if self.claims(t, role::INDEX.path()) => {
						let call = self.call_on((ptr, typ), "index", vec![(**index).clone()], expr.1);
						let (val, typ) = self.pack_operand(&call, None)?;
						let Some((inner, None)) = self.fallible_split(&typ).filter(|_| !keep) else {
							return Ok(self.rebox(val, typ));
						};

						let ok = self.enum_tag(&typ, val);
						let miss = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
						self.trap_if(miss, "index out of range", expr.1)?;
						return Ok((self.flow_payload(val, &typ, &inner), inner));
					}
					_ => {
						let fix = format!("implement `{}` for `{typ}` to index it", role::INDEX.path());
						return fail(format!("cannot index {typ}"), collection.1, fix);
					}
				};

				if self.keeps_index(hint, array_elem(arr)) {
					return Ok(self.load_index_opt((ptr, arr), idx));
				}

				Ok((self.load_index((ptr, arr), idx, collection.1), array_elem(arr).clone()))
			}

			Expr::Slice { collection, range: Some(range) } if let Some(at) = range.0.split(range.1) => {
				self.split_pair(Some(collection), at, self.keeps_option(hint), expr.1)
			}

			Expr::Spread(_) if let Some(at) = expr.0.split(expr.1) => self.split_pair(None, at, false, expr.1),

			Expr::Slice { collection, range } => {
				let (ptr, typ) = self.expr(collection)?;
				let (ptr, typ) = self.deref(ptr, &typ);
				let range = range.as_deref();
				if let Some(r) = range
					&& self.claims(&typ, role::INDEX.path())
				{
					let call = self.call_on((ptr, typ), "index", vec![r.clone()], expr.1);
					return self.expr(&call);
				}

				let len = self.array_len(ptr);
				let bounds = self.slice_bounds(range, len)?;
				self.span_slice((ptr, typ), bounds, self.keeps_option(hint), collection.1)
			}

			Expr::If { .. } | Expr::Match { .. } | Expr::Loop { .. } => match self.branching(expr, hint, true)? {
				Some(vt) => Ok(vt),
				None => {
					let (kw, why) = match &expr.0 {
						Expr::If { .. } => ("if", "every branch returns, but a value is needed here"),
						Expr::Match { .. } => ("match", "every arm returns, but a value is needed here"),
						_ => ("loop", "an infinite loop with no `break` yields nothing"),
					};
					fail(format!("this `{kw}` never produces a value"), expr.1, why)
				}
			},
			Expr::Labeled { .. } => match self.branching(expr, hint, true)? {
				Some(vt) => Ok(vt),
				None => fail("this block never produces a value", expr.1, "every path returns"),
			},

			Expr::Pipe { value, step } => self.pipe(value, step, hint, expr.1),

			Expr::OrElse { value, body } => self.or_else(value, body, expr.1, true),
			Expr::AndThen { value, body } if let Expr::PatBind { pat, .. } = &value.0 => {
				self.expr(&control::bind_value(value, pat, Some(body))?)
			}
			Expr::AndThen { value, body } => self.and_then(value, body, expr.1),
			Expr::Propagate(value) => self.propagate(value, expr.1, hint),

			Expr::Block(body) => match hint {
				// bare blocks are treated as fn literals when they match an expected/inferred fn type
				Some(t @ Typ::Fn(..)) => {
					let sig = AnonSig::Inferred(t.clone());
					Ok(self.declare_anon_fn(&None, &[], true, sig, body, expr.1)?.0)
				}
				Some(Typ::Annotated(anns, t)) if is_isolated(anns) && matches!(**t, Typ::Fn(..)) => {
					self.isolated = true;
					self.lower(expr, Some(t))
				}
				_ => self.block_expr(body, hint, expr.1).inspect(|(val, typ)| self.temp(*val, typ)),
			},

			Expr::StructLit { name, type_args, fields } => self.struct_lit(name, type_args, fields, expr.1, hint),

			Expr::Ref(inner) => {
				let span = expr.1.into_range();
				match &inner.0 {
					Expr::Field { .. } | Expr::Index { .. } => {
						return Err(Diagnostic::new("cannot take the address of a field or element", span));
					}
					Expr::Ident(n) if let Some(local) = self.vars.get(n).cloned() => {
						if !self.aliases.contains(&local.var) {
							return Err(Diagnostic::new(format!("cannot take the address of `{n}`"), span)
								.with_label("not a mutable local"));
						}
						let typ = Typ::Ref(Box::new(local.typ));
						let handle = self.b.use_var(local.var);
						let handle = self.copy_in(handle, &typ);
						self.temp(handle, &typ);
						return Ok((handle, typ));
					}
					_ => {}
				}
				let pointee = hint.and_then(|t| self.pointee(t, expr.1).ok());
				let (ptr, typ) = self.lower(inner, pointee.as_ref())?;
				// move the literal's slots into a shared box
				let ptr = match inner.0 {
					Expr::StructLit { .. } => ptr,
					_ => {
						self.move_resource(inner, &typ)?;
						self.copy_bind(ptr, &typ)
					}
				};
				let boxp = self.box_value(ptr, &typ);
				self.untemp(ptr);
				let typ = Typ::Ref(Box::new(typ.clone()));
				self.temp(boxp, &typ);
				Ok((boxp, typ))
			}

			Expr::Deref(inner) => {
				let (val, typ) = self.expr(inner)?;
				self.pointee(&typ, inner.1)?;
				Ok(self.deref(val, &typ))
			}

			Expr::Record(entries) => match hint {
				Some(Typ::Struct(name, _)) => {
					let fields = entries
						.iter()
						.map(|(k, v)| match &k.0 {
							Expr::Ident(n) => Ok((Some(n.clone()), v.clone())),
							_ => fail(format!("`{name}` fields are named by idents"), k.1, "not a field name"),
						})
						.collect::<Result<Vec<_>, _>>()?;
					self.struct_lit(name, &[], &fields, expr.1, hint)
				}
				_ => self.record_lit(entries, expr.1, hint),
			},

			Expr::Map(entries) => self.map_lit(
				entries,
				expr.1,
				self.through_sum(hint, |t| matches!(t, Typ::Map(..))).as_ref(),
			),

			Expr::Spread(inner) => {
				let hint = self.through_sum(hint, |t| matches!(t, Typ::Array(_)));
				let elem = self.span_elem(hint.as_ref());
				let out = match self.named_type(inner) {
					Some(typ) => self.type_span(&typ, elem.as_ref(), inner.1)?,
					None if let Expr::Range { .. } = inner.0 => self.lower(inner, hint.as_ref())?,
					None => {
						let operand = self.lower(inner, elem.as_ref().filter(|_| inner.0.anon()))?;
						self.span_of(operand, inner.1)?
					}
				};
				Ok(match hint {
					Some(Typ::Array(to)) => self.collect_spread(out, Some(&to)),
					_ => out,
				})
			}

			Expr::Range { .. } => {
				let elem = self.span_elem(hint);
				self.range_value(expr.0.bounds().unwrap(), elem.as_ref(), expr.1)
			}

			Expr::AnonFn {
				captures,
				params,
				params_tuple,
				ret,
				body,
			} => {
				let hint = match hint {
					// `@ctx` pins the literal's ctx
					Some(Typ::Annotated(anns, t)) if let Some(c) = ctx_mark(anns) => {
						self.anon_ctx.get_or_insert_with(|| c.into());
						Some(&**t)
					}
					// `@isolated` isolates a literal
					Some(Typ::Annotated(anns, t)) if is_isolated(anns) => {
						self.isolated = true;
						return self.lower(expr, Some(t));
					}
					h => h,
				};

				let unit = (TypeExpr::unit(), expr.1);
				let sig = match hint {
					Some(t @ Typ::Fn(..)) if ret.is_none() => AnonSig::Inferred(t.clone()),
					_ => AnonSig::Explicit(ret.as_deref().unwrap_or(&unit)),
				};

				Ok(self.declare_anon_fn(captures, params, *params_tuple, sig, body, expr.1)?.0)
			}

			Expr::Annotated(anns, inner) => {
				let names = ann_names(self.types.scope, anns);
				if matches!(inner.0, Expr::AnonFn { .. }) && is_pure(&names) {
					let was = std::mem::replace(&mut self.pure, true);
					let out = self.expr(inner);
					self.pure = was;
					return out;
				}
				if matches!(inner.0, Expr::AnonFn { .. }) && is_isolated(&names) {
					self.isolated = true;
					return self.lower(inner, hint);
				}
				if matches!(inner.0, Expr::AnonFn { .. })
					&& let Some(t) = ctx_mark(&names)
				{
					self.anon_ctx = Some(t.into());
					return self.lower(inner, hint);
				}
				let (val, typ) = self.expr(inner)?;
				check_ann_typ(self.types, &names, &typ, expr.1)?;
				let addr = self.ld_word(val, 0);
				Ok((addr, Typ::Annotated(names, Box::new(typ))))
			}

			Expr::PatBind { pat, mutable: Some(_), .. } if crate::ast::refutable(pat) => {
				self.expr(&control::bind_value(expr, pat, None)?)
			}
			Expr::Bind { .. }
			| Expr::Assign { .. }
			| Expr::PatBind { .. }
			| Expr::IndexAssign { .. }
			| Expr::FieldAssign { .. }
			| Expr::DerefAssign { .. }
			| Expr::Append { .. }
			| Expr::MapDelete { .. } => {
				// a place in expression position is a one-statement block
				Ok(self
					.block_tail(std::slice::from_ref(expr), hint)?
					.expect("a place never diverges"))
			}
			Expr::Fn(_) | Expr::StructDef(_) | Expr::EnumDef(_) | Expr::TraitDef(_) | Expr::TypeAlias { .. } => Err(
				Diagnostic::new("definitions are only allowed at the top level", expr.1.into_range()),
			),
			Expr::Claim(_) => unreachable!("claim in expression position"),
			Expr::TypePat(te) => Ok((self.type_val(te, expr.1)?, Typ::TypeId)),
			Expr::Return(_) | Expr::Break(..) | Expr::Continue(_) => fail(
				"`return`, `break`, and `continue` never produce a value",
				expr.1,
				"this diverges",
			),

			Expr::Fallthrough => fail(
				"`fallthrough` must be the last statement of a match arm",
				expr.1,
				"not at the end of an arm",
			),

			Expr::Defer { label, body, when } => Ok(self.defer(label, body, *when, false)),
			Expr::Cancel(label) => self.cancel(label, expr.1),

			Expr::Discard(e) => {
				let branchy = matches!(
					e.0,
					Expr::If { .. } | Expr::Match { .. } | Expr::Loop { .. } | Expr::Labeled { .. }
				);
				let (v, t) = self.lower(e, branchy.then(Typ::unit).as_ref())?;
				if self.is_linear(&t) {
					if self.self_type.as_deref() != t.nominal() {
						return fail(
							format!("only `{t}`'s own methods can discard it"),
							expr.1,
							"still linear",
						);
					}
					self.move_resource(e, &t)?;
					self.untemp(v);
					self.release_value(v, &t);
				}
				Ok(self.unit_value())
			}

			Expr::Doc(_) | Expr::Module(_) | Expr::Pub(..) => unreachable!("not an expression"),

			Expr::MacroDef(_) => unreachable!("removed by macro expansion"),
			Expr::Quote(stmts) => self.quote(stmts, expr.1),
			Expr::Arm(_) => Err(Diagnostic::new("a match arm only fits in a match", expr.1.into_range())),
			Expr::Gen { .. } => Err(Diagnostic::new(
				"a generator only fits in a loop header",
				expr.1.into_range(),
			)),
			Expr::Unquote(_) | Expr::UnquoteExpr(_) | Expr::UnquoteSplat(_) | Expr::UnquoteBind(..) => {
				fail("unquotes only make sense inside a quote", expr.1, "stray unquote")
			}

			Expr::Comp(inner) if self.comptime => self.comp_const(inner, expr.1),
			Expr::Comp(_) => {
				let lit = self.types_at(expr.1).fold(expr)?;
				self.lower(&(lit, expr.1), hint)
			}
			Expr::Resolved(_, written) => {
				let types = self.types;
				self.types = self.types_at(written.1);
				let lowered = self.lower(written, hint);
				self.types = types;
				lowered
			}

			Expr::With(subjects) => self.open_with(subjects),
			Expr::Use { .. } => {
				let scope = self.types.scope.at(expr.1);
				self.withs.extend(scope.withs.iter().map(|name| (name.clone(), None)));
				self.types.scope = scope;
				Ok(self.unit_value())
			}

			Expr::Unsafe(inner) => {
				self.unsafely += 1;
				let v = self.lower(inner, hint);
				self.unsafely -= 1;
				v
			}
		}
	}

	// Fill `Integer.max`/`min` for ints of every width.
	fn int_bound(&mut self, t: &Typ, field: &str) -> Option<Value> {
		let (min, max) = t.int_bounds()?;
		let bound = match field {
			"max" => max,
			"min" => min,
			_ => return None,
		};
		Some(self.int_const(cl_type(t, self.int), bound))
	}
}

// The name a type's methods are keyed under.
fn method_owner(typ: &Typ) -> Option<String> {
	Some(match typ {
		Typ::Struct(name, _) | Typ::TupleStruct(name, _) | Typ::Enum(name) | Typ::Sum(name, _) => name.clone(),
		Typ::Array(_) => "array".into(),
		Typ::Fn(..) | Typ::Closure(..) => "fn".into(),
		t if matches!(t, Typ::Map(..)) || t.keyed().is_some() => "map".into(),
		Typ::Int(_) | Typ::UInt(_) | Typ::Float(_) | Typ::Bool | Typ::ISize | Typ::USize => typ.to_string(),
		Typ::Rune | Typ::Str | Typ::CStr | Typ::Ast | Typ::Atom => typ.to_string(),
		Typ::Tuple(_) | Typ::FixedArray(..) | Typ::Any => typ.to_string(),
		_ => return None,
	})
}
