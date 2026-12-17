use cranelift::codegen::ir::condcodes::CondCode;

use crate::compiler::role;

use super::*;

// What `emit_eq` compares directly.
fn comparable(t: &Typ) -> bool {
	use Typ::*;
	t.is_enumish() && *t != Any
		|| matches!(
			t,
			Int(_) | UInt(_) | ISize | USize | Bool | Rune | Atom | Float(_) | Str | Error | Ref(_) | Ast
		)
}

// Get the pointer-sized slots of a heap block.
fn eq_slots(t: &Typ) -> Option<Vec<Typ>> {
	match t {
		Typ::Struct(_, fields) => Some(fields.iter().map(|f| f.typ.clone()).collect()),
		Typ::Tuple(fields) | Typ::TupleStruct(_, fields) => Some(fields.iter().map(|(_, t)| t.clone()).collect()),
		_ => None,
	}
}

impl<'a, M: Module> Translator<'a, M> {
	pub(super) fn emit_eq(&mut self, lhs: Value, rhs: Value, typ: &Typ) -> Value {
		match typ {
			Typ::Float(_) => {
				let (lhs, rhs) = (self.widen_f16(lhs, typ), self.widen_f16(rhs, typ));
				self.b.ins().fcmp(FloatCC::Equal, lhs, rhs)
			}
			Typ::Error => {
				let (lhs, rhs) = (self.error_message(lhs), self.error_message(rhs));
				self.emit_eq(lhs, rhs, &Typ::Str)
			}
			Typ::Str => self.rt_call("str_eq", &[lhs, rhs]).unwrap(),
			Typ::Ast => {
				let eq = self.ast_method(lhs, "eq", Some(rhs));
				self.b.ins().ireduce(types::I8, eq)
			}
			_ => self.b.ins().icmp(IntCC::Equal, lhs, rhs),
		}
	}

	// Compare two boxed enums.
	// Checks that tags match, and for the hit variant every payload slot matches.
	fn emit_enum_eq(
		&mut self,
		lhs: Value,
		rhs: Value,
		typ: &Typ,
		variants: &[VariantInfo],
		span: Span,
	) -> Result<Value, Diagnostic> {
		let owner = typ.to_string();
		let ta = self.enum_tag(typ, lhs);
		let tb = self.enum_tag(typ, rhs);
		let tags_eq = self.b.ins().icmp(IntCC::Equal, ta, tb);
		let eq = self.b.declare_var(types::I8);
		self.b.def_var(eq, tags_eq);
		let merge = self.b.create_block();
		for v in variants.iter().filter(|v| !v.payload.is_empty()) {
			let same = self.b.ins().icmp_imm_s(IntCC::Equal, ta, v.disc);
			let hit = self.b.ins().band(tags_eq, same);
			let (body, next) = self.fork(hit);
			self.b.switch_to_block(body);
			let payload = Typ::Tuple(v.payload.iter().map(|t| (None, t.clone())).collect());
			let all = self.slots_eq(lhs, rhs, 8, &payload, &owner, span)?;
			self.b.def_var(eq, all);
			self.b.ins().jump(merge, &[]);
			self.b.switch_to_block(next);
		}
		self.b.ins().jump(merge, &[]);
		self.b.switch_to_block(merge);
		self.b.seal_block(merge);
		Ok(self.b.use_var(eq))
	}

	// `Eq` fill, or structural diff by default.
	fn emit_val_eq(&mut self, lhs: Value, rhs: Value, typ: &Typ, owner: &str, span: Span) -> Result<Value, Diagnostic> {
		if typ.nominal().is_some()
			&& let Some(sig) = self.cmp_fill(typ, role::EQ.path(), "eq", typ)
		{
			return Ok(self.emit_call(&sig, &[lhs, rhs]).0);
		}

		if self.eq_path.contains(typ) {
			let sym = oi_symbol(&format!("{}#eq", typ.key()));
			if self.module.declarations().get_name(&sym).is_none() {
				self.out.eqs.push((sym.clone(), typ.clone()));
			}
			return Ok(self.extern_call(&sym, &[lhs, rhs], Some(types::I8)).unwrap());
		}
		self.eq_path.push(typ.clone());

		let eq = match typ {
			typ if let Some(inner) = typ.newtype() => self.emit_val_eq(lhs, rhs, inner, owner, span),
			Typ::Any => Ok(self.extern_call(&oi_symbol("eq_any"), &[lhs, rhs], Some(types::I8)).unwrap()),
			typ if eq_slots(typ).is_some() => self.slots_eq(lhs, rhs, 0, typ, &typ.to_string(), span),
			Typ::Array(_) | Typ::FixedArray(..) => self.emit_array_eq(lhs, rhs, typ, span),
			Typ::Map(..) => self.emit_map_eq(lhs, rhs, typ, span),

			typ if let Some(inner) = self.types.nullable(typ) => {
				let set = self.b.ins().umin(lhs, rhs);
				let set = self.b.ins().icmp_imm_s(IntCC::NotEqual, set, 0);
				let same = self.b.ins().icmp(IntCC::Equal, lhs, rhs);
				let (seed, n) = (self.b.ins().bor(same, set), self.b.ins().uextend(self.int, set));
				self.emit_scan(n, true, seed, |s, _| s.emit_val_eq(lhs, rhs, &inner, owner, span))
			}

			typ if typ.is_enumish() && enum_boxed(&self.variants_of(typ)) && self.types.opt_niche(typ).is_none() => {
				self.emit_enum_eq(lhs, rhs, typ, &self.variants_of(typ), span)
			}

			typ if comparable(typ) => Ok(self.emit_eq(lhs, rhs, typ)),

			typ => fail(
				format!("cannot compare {owner}: contains {typ}"),
				span,
				format!("claim `Eq` for `{owner}` to define equality"),
			),
		};
		self.eq_path.pop();
		eq
	}

	// Body of an out-of-line `#eq`.
	pub(crate) fn emit_eq_body(&mut self, lhs: Value, rhs: Value, typ: &Typ) -> Value {
		if *typ != Typ::Any {
			return self.emit_val_eq(lhs, rhs, typ, "", Span::default()).ok().expect("inlined");
		}

		let variants: Vec<_> = (self.out.any_types.clone().into_iter())
			.map(|typ| {
				VariantInfo::new(
					typ.key(),
					typeid(&typ),
					vec![if self.has_eq(&typ, true) { typ } else { Typ::ISize }],
				)
			})
			.collect();

		self.emit_enum_eq(lhs, rhs, &Typ::Any, &variants, Span::default())
			.ok()
			.expect("has_eq")
	}

	// Whether `==` works on `typ`, a claimed `Eq` counting as `claimed`.
	pub(super) fn has_eq(&mut self, typ: &Typ, claimed: bool) -> bool {
		if typ.nominal().is_some() && self.cmp_fill(typ, role::EQ.path(), "eq", typ).is_some() {
			return claimed;
		}
		// recursive types
		if self.eq_path.contains(typ) {
			return true;
		}

		self.eq_path.push(typ.clone());
		let eq = match typ.newtype().unwrap_or(typ).clone() {
			typ if let Some(slots) = eq_slots(&typ) => slots.iter().all(|s| self.has_eq(s, claimed)),
			Typ::Array(e) | Typ::FixedArray(e, _) | Typ::Map(_, e) => self.has_eq(&e, claimed),
			typ if typ.is_enumish() && typ != Typ::Any => {
				(self.variants_of(&typ).iter().flat_map(|v| &v.payload)).all(|p| self.has_eq(p, claimed))
			}
			typ => typ == Typ::Any || comparable(&typ),
		};
		self.eq_path.pop();

		eq
	}

	// Hash a value fieldwise.
	fn emit_hash(&mut self, val: Value, typ: &Typ) -> Value {
		let parts: Vec<(Value, Typ)> = match typ {
			typ if let Some(inner) = typ.newtype() => return self.emit_hash(val, inner),
			Typ::Str => return self.rt_call("str_hash", &[val]).unwrap(),
			Typ::Float(_) | Typ::Error | Typ::Ast | Typ::Any | Typ::Array(_) | Typ::FixedArray(..) => vec![],
			typ if self.types.nullable(typ).is_some() => vec![],
			typ if typ.is_enumish() && enum_boxed(&self.variants_of(typ)) && self.types.opt_niche(typ).is_none() => {
				return self.enum_tag(typ, val);
			}
			typ if comparable(typ) => return self.intcast(val, self.int, false),
			typ => {
				let fields = self.types.layout(typ).unwrap_or_default().fields;
				fields.into_iter().map(|f| (self.ld_field(val, &f), f.typ)).collect()
			}
		};

		let (hash, zero) = (self.b.declare_var(self.int), self.b.ins().iconst(self.int, 0));
		self.b.def_var(hash, zero);

		let mix = |s: &mut Self, part, typ: &Typ| {
			let (acc, part) = (s.b.use_var(hash), s.emit_hash(part, typ));
			let acc = s.b.ins().rotl_imm_u(acc, 5);
			let acc = s.b.ins().bxor(acc, part);
			let acc = s.b.ins().imul_imm_u(acc, 0x517c_c1b7_2722_0a95);
			s.b.def_var(hash, acc);
		};
		if let Typ::Array(elem) | Typ::FixedArray(elem, _) = typ {
			self.each_elem(val, typ, |s, _, ev| mix(s, ev, elem));
		}

		parts.into_iter().for_each(|(part, typ)| mix(self, part, &typ));
		self.b.use_var(hash)
	}

	// Hash the key in `env[0]` or compare it with `env[1]`, writing the result back to `env[0]`.
	pub(crate) fn key_hook(&mut self, env: Value, boxed: &Typ, hash: bool) {
		let (key, lhs) = (&boxed.slots().expect("a key box")[0], self.ld_word(env, 0));
		let out = if hash {
			self.emit_hash(lhs, key)
		} else {
			let rhs = self.ld_word(env, 8);
			let eq = self.emit_eq_body(lhs, rhs, key);
			self.b.ins().uextend(self.int, eq)
		};
		self.st(env, 0, out);
	}

	// The `method` fill of trait `tn` claimed for `name`, if any.
	pub(super) fn fill(&mut self, typ: &Typ, tn: &str, method: &str, arity: usize) -> Option<FnSig> {
		let found = self.claims(typ, tn).then(|| self.resolve_method(typ, method)).flatten();
		found.filter(|s| s.params.len() == arity)
	}

	// Find the comparison claim taking `rhs`.
	pub(super) fn cmp_fill(&mut self, typ: &Typ, tn: &str, method: &str, rhs: &Typ) -> Option<FnSig> {
		let own = self.fill(typ, tn, method, 2).filter(|s| access_peel(&s.params[1].typ) == rhs);
		own.or_else(|| self.generic_fill(typ, method, std::slice::from_ref(rhs)))
	}

	// Inside its own methods, a newtype without a trait claim operates on its field.
	pub(super) fn own_field<'t>(&self, t: &'t Typ, tn: &str) -> &'t Typ {
		match t {
			Typ::TupleStruct(n, _) if self.self_type.as_ref() == Some(n) && !self.claims(t, tn) => {
				t.newtype().unwrap_or(t)
			}
			_ => t,
		}
	}

	// Contains claim.
	pub(super) fn emit_contains(
		&mut self,
		c: Value,
		ct: &Typ,
		(v, vt): TypedVal,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let sig = self.find_fill(&format!("{}.contains", ct.key()), 1, &vt);
		let sig = sig.or_else(|| self.resolve_method(ct, "contains"));
		let Some(sig) = sig.filter(|sig| *access_peel(&sig.params[1].typ) == vt) else {
			return fail(
				format!("cannot search {vt} in {ct}"),
				span,
				format!("`{ct}` claims no `Contains[{vt}]`"),
			);
		};
		Ok(self.emit_call(&sig, &[c, v]))
	}

	// Whether `typ` claims `tn`.
	pub(super) fn claims(&self, typ: &Typ, tn: &str) -> bool {
		let key = typ.key();
		let generic = self
			.world
			.generic_claims
			.get(&(rc::base_name(&key).to_string(), tn.to_string()));
		self.world.trait_impls.contains(&(key.clone(), tn.to_string()))
			|| generic.is_some_and(|tps| {
				let args = self.types.generics.instance_args(&key).unwrap_or_default();
				(tps.iter().zip(&args))
					.all(|(p, a)| self.types.value_param(p) || p.bound.as_ref().is_none_or(|b| self.claims(a, b)))
			})
			|| builtin_claim(typ, tn)
			|| (matches!(role::key(tn), Some(role::EQ | role::PARTIAL_CMP | role::CMP))
				&& matches!(typ, Typ::Tuple(fs) if !fs.is_empty() && fs.iter().all(|(_, t)| self.claims(t, tn))))
			|| (self.world.fn_claims.iter()).any(|(t, shape, tps)| t == tn && self.fits_shape(shape, tps, typ))
			|| (self.world.blankets.iter())
				.any(|(bound, (t, _))| t == tn && bound.as_ref().is_some_and(|b| self.claims(typ, b)))
				&& (tn != role::ORDINAL.path() || self.types.assoc_int(&typ.to_string(), "count").is_some())
			|| (tn == role::ISOLATED_TRAIT.path() && self.types.unisolated(typ, &mut Vec::new()).is_none())
			|| ((tn == role::ORDINAL.path() || tn == role::TRY_FROM.path() || tn == role::SCAN.path())
				&& self.plain_enum(typ))
	}

	// Compare two heap blocks field by field, from byte `base`.
	fn slots_eq(
		&mut self,
		lhs: Value,
		rhs: Value,
		base: i32,
		typ: &Typ,
		owner: &str,
		span: Span,
	) -> Result<Value, Diagnostic> {
		let mut acc = self.b.ins().iconst(types::I8, 1);
		for mut field in self.types.layout(typ).unwrap_or_default().fields {
			field.off += base;
			let (fa, fb) = (self.ld_field(lhs, &field), self.ld_field(rhs, &field));
			let eq = self.emit_val_eq(fa, fb, &field.typ, owner, span)?;
			let eq = self.b.ins().icmp_imm_s(IntCC::NotEqual, eq, 0);
			acc = self.b.ins().band(acc, eq);
		}
		Ok(acc)
	}

	// Fold body over range, starting at `seed` and stopping once it leaves `all`.
	fn emit_scan(
		&mut self,
		len: Value,
		all: bool,
		seed: Value,
		body: impl FnOnce(&mut Self, Value) -> Result<Value, Diagnostic>,
	) -> Result<Value, Diagnostic> {
		let acc = self.b.declare_var(types::I8);
		let i = self.b.declare_var(self.int);
		let z = self.b.ins().iconst(self.int, 0);
		self.b.def_var(acc, seed);
		self.b.def_var(i, z);
		let (head, work, exit) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
		self.b.ins().jump(head, &[]);

		self.b.switch_to_block(head);
		let (iv, av) = (self.b.use_var(i), self.b.use_var(acc));
		let more = self.b.ins().icmp(IntCC::SignedLessThan, iv, len);
		let open = self.b.ins().icmp_imm_s(IntCC::Equal, av, all as i64);
		let go = self.b.ins().band(more, open);
		self.b.ins().brif(go, work, &[], exit, &[]);
		self.b.seal_block(work);

		self.b.switch_to_block(work);
		let iv = self.b.use_var(i);
		let v = body(self, iv)?;
		let v = self.b.ins().icmp_imm_s(IntCC::NotEqual, v, 0);
		self.b.def_var(acc, v);
		let next = self.b.ins().iadd_imm_s(iv, 1);
		self.b.def_var(i, next);
		self.b.ins().jump(head, &[]);
		self.b.seal_block(head);

		self.b.switch_to_block(exit);
		self.b.seal_block(exit);
		Ok(self.b.use_var(acc))
	}

	// Check whether every element is equal between two arrays.
	fn emit_array_eq(&mut self, lhs: Value, rhs: Value, typ: &Typ, span: Span) -> Result<Value, Diagnostic> {
		let (elem, owner) = (array_elem(typ).clone(), typ.to_string());
		let ((da, la), (db, lb)) = (self.array_parts(lhs, typ), self.array_parts(rhs, typ));
		let seed = self.b.ins().icmp(IntCC::Equal, la, lb);
		self.emit_scan(la, true, seed, |s, i| {
			let (ea, eb) = (s.load_nth(da, i, &elem), s.load_nth(db, i, &elem));
			s.emit_val_eq(ea, eb, &elem, &owner, span)
		})
	}

	// Check whether every key/value pair is equal between two maps.
	fn emit_map_eq(&mut self, lhs: Value, rhs: Value, typ: &Typ, span: Span) -> Result<Value, Diagnostic> {
		let Typ::Map(k, v) = typ else {
			unreachable!("emit_map_eq on {typ}")
		};
		let (owner, kt) = (typ.to_string(), Typ::Array(k.clone()));
		let tag = self.key_tag(k, span)?;
		let (la, lb) = (
			self.rt_call("map_len", &[lhs]).unwrap(),
			self.rt_call("map_len", &[rhs]).unwrap(),
		);
		let seed = self.b.ins().icmp(IntCC::Equal, la, lb);
		let keys = self.map_entries(lhs, true, k);

		let (data, n) = self.array_parts(keys, &kt);
		let slot = self.stack_slot(8);

		let eq = self.emit_scan(n, true, seed, |s, i| {
			let key = s.load_nth(data, i, k);
			let bits = s.map_bits(key);
			let ga = s.map_rt("get", lhs, tag, bits, &[]);
			s.st(slot, 0, ga);

			// write rhs's value into `slot`, returning whether the key was there
			let hit = s.map_rt("find", rhs, tag, bits, &[slot]);
			let gb = s.ld_word(slot, 0);
			let (va, vb) = (s.unmap_bits(ga, v), s.unmap_bits(gb, v));
			let same = s.emit_val_eq(va, vb, v, &owner, span)?;
			let same = s.b.ins().icmp_imm_s(IntCC::NotEqual, same, 0);
			let hit = s.b.ins().icmp_imm_s(IntCC::NotEqual, hit, 0);
			Ok(s.b.ins().band(same, hit))
		})?;
		self.release_value(keys, &kt);
		Ok(eq)
	}

	// Cast int-like to int-like.
	// REF: https://github.com/rust-lang/rustc_codegen_cranelift/blob/main/src/cast.rs
	pub(super) fn intcast(&mut self, val: Value, to: types::Type, signed: bool) -> Value {
		let from = self.b.func.dfg.value_type(val);
		if from == to {
			val
		} else if from.bits() > to.bits() {
			self.b.ins().ireduce(to, val)
		} else if signed {
			self.b.ins().sextend(to, val)
		} else {
			self.b.ins().uextend(to, val)
		}
	}

	// Wrap `val` back to its declared bit width.
	pub(super) fn narrow(&mut self, val: Value, typ: &Typ) -> Value {
		let (Typ::Int(w) | Typ::UInt(w)) = typ else { return val };
		let shift = cl_type(typ, self.int).bits() as i64 - *w as i64;
		match typ {
			_ if shift == 0 => val,
			Typ::Int(_) => {
				let up = self.b.ins().ishl_imm_s(val, shift);
				self.b.ins().sshr_imm_s(up, shift)
			}
			_ => self.b.ins().band_imm_s(val, ((1u64 << w) - 1) as i64),
		}
	}

	// Promote ints to larger-width ints and floats.
	fn promote(&mut self, lv: Value, lt: Typ, rv: Value, rt: Typ) -> (Value, Typ, Value, Typ) {
		let ints = |t: &Typ| matches!(t, Typ::Int(_) | Typ::ISize | Typ::UInt(_) | Typ::USize);
		let common = match (&lt, &rt) {
			(Typ::Int(a), Typ::Int(b)) => Typ::Int(*a.max(b)),
			(Typ::UInt(a), Typ::UInt(b)) => Typ::UInt(*a.max(b)),
			(Typ::Float(a), Typ::Float(b)) => Typ::Float(*a.max(b)),
			(Typ::Float(w), o) | (o, Typ::Float(w)) if ints(o) => Typ::Float(*w),
			_ => return (lv, lt, rv, rt),
		};
		let (lv, rv) = (self.numcast(lv, &lt, &common), self.numcast(rv, &rt, &common));
		(lv, common.clone(), rv, common)
	}

	pub(super) fn widen_f16(&mut self, val: Value, typ: &Typ) -> Value {
		match typ {
			Typ::Float(16) => self.numcast(val, typ, &Typ::Float(32)),
			_ => val,
		}
	}

	// Cast a numeric value to a wider numeric type, or between floats.
	pub(super) fn numcast(&mut self, val: Value, from: &Typ, to: &Typ) -> Value {
		if from == to {
			return val;
		}
		let cl = cl_type(to, self.int);
		match (from, to) {
			// no f16 ops on x64, so it computes as f32
			(Typ::Float(16), _) => {
				let bits = self.b.ins().bitcast(types::I16, MemFlagsData::new(), val);
				let wide = self.rt_call("f16_to_f32", &[bits]).unwrap();
				self.numcast(wide, &Typ::Float(32), to)
			}
			(_, Typ::Float(16)) => {
				let wide = self.numcast(val, from, &Typ::Float(32));
				let bits = self.rt_call("f32_to_f16", &[wide]).unwrap();
				self.b.ins().bitcast(types::F16, MemFlagsData::new(), bits)
			}
			(Typ::Float(a), Typ::Float(b)) if a > b => self.b.ins().fdemote(cl, val),
			(Typ::Float(_), _) => self.b.ins().fpromote(cl, val),
			(Typ::Int(128) | Typ::UInt(128), Typ::Float(_)) => {
				let signed = self.b.ins().iconst(self.int, matches!(from, Typ::Int(_)) as i64);
				let wide = self.rt_call("wide_to_float", &[val, signed]).unwrap();
				self.numcast(wide, &Typ::Float(64), to)
			}
			(Typ::UInt(_) | Typ::USize, Typ::Float(_)) => self.b.ins().fcvt_from_uint(cl, val),
			(_, Typ::Float(_)) => self.b.ins().fcvt_from_sint(cl, val),
			(Typ::UInt(_) | Typ::USize, _) => self.intcast(val, cl, false),
			_ => self.intcast(val, cl, true),
		}
	}

	// Lower the hinted side first so an anon literal on the other side borrows its type.
	pub(super) fn operands(
		&mut self,
		l: &Spanned<Expr>,
		r: &Spanned<Expr>,
		rhint: impl FnOnce(&mut Self, &Typ) -> Typ,
	) -> Result<(TypedVal, TypedVal), Diagnostic> {
		let typename = (self.type_expr(l))
			.is_some_and(|te| self.types.resolve(&te, l.1).is_ok_and(|t| !matches!(t, Typ::Const(_))));
		if typename {
			return Ok((self.check_expr(l, &Typ::TypeId)?, self.check_expr(r, &Typ::TypeId)?));
		}
		if l.0.anon() && !r.0.anon() {
			let rhs = self.expr(r)?;
			let hint = rhint(self, &rhs.1);
			return Ok((self.check_expr(l, &hint)?, rhs));
		}
		let lhs = self.expr(l)?;
		let hint = rhint(self, &lhs.1);

		let float = matches!(&r.0, Expr::Float(_) | Expr::Negative((Expr::Float(_), _)));
		let rhs = if float && l.0.anon() {
			self.expr(r)?
		} else {
			self.check_expr(r, &hint)?
		};

		Ok((lhs, rhs))
	}

	pub(super) fn binop(
		&mut self,
		op: BinOp,
		l: &Spanned<Expr>,
		r: &Spanned<Expr>,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		// NOTE: saturating and wrapping ops are int-only, so they skip overloads
		if BinOp::SATURATING.contains(&op) || BinOp::WRAPPING.contains(&op) {
			let (lhs, rhs) = self.operands(l, r, |_, lt| lt.clone())?;
			return self.arith(op, lhs, rhs, r, span);
		}

		let (method, tn) = match op {
			BinOp::Add => ("add", role::ADD),
			BinOp::Sub => ("sub", role::SUB),
			BinOp::Mul => ("mul", role::MUL),
			BinOp::Div => ("div", role::DIV),
			BinOp::Mod => ("mod", role::MOD),
			BinOp::FloorMod => ("floor_mod", role::MOD),
			BinOp::Pow => ("pow", role::POW),
			BinOp::BitAnd => ("bitand", role::BIT_AND),
			BinOp::BitOr => ("bitor", role::BIT_OR),
			BinOp::BitXor => ("bitxor", role::BIT_XOR),
			BinOp::Shl => ("shl", role::SHL),
			BinOp::Shr => ("shr", role::SHR),
			BinOp::Send => ("send", role::SEND),
			_ => unreachable!("non-arithmetic op in binop"),
		};
		let tn = tn.path();

		let appending = self.appending.take() == Some(span);
		let (r, moved) = match &r.0 {
			Expr::ArgMod(Access::Move, x) if op == BinOp::Send => (&**x, true),
			_ => (r, false),
		};
		let ((lv, lt), (rv, rt)) = self.operands(l, r, |s, lt| {
			let int = [l, r]
				.iter()
				.any(|e| matches!(&e.0, Expr::Int(_) | Expr::Negative((Expr::Int(_), _))));
			if int && let Some(t) = (*lt == Typ::Rune).then_some(Typ::Int(64)).or_else(|| s.int_operand(lt, method)) {
				return t;
			}
			if let Expr::Rune(_) = l.0 {
				return Typ::Rune;
			}

			let sig = (lt.nominal())
				.and_then(|n| s.fill(lt, tn, method, 2).or_else(|| s.sole_fill(&format!("{n}.{method}"))));
			sig.map_or(lt.clone(), |sig| sig.params[1].typ.clone())
		})?;

		if op == BinOp::Send {
			if !moved && Self::is_place(r) && self.is_affine(&rt) {
				let msg = "this parameter is `move`, missing `move` at the callsite";
				return fail(msg, r.1, "wrap it, e.g. `ch <- move x`");
			}
			self.move_out(r, &rt)?;
			self.untemp(rv);
		}

		let own = [&lt, &rt].into_iter().find(|t| self.own_field(t, tn) != *t).cloned();
		let (lt, rt) = (self.own_field(&lt, tn).clone(), self.own_field(&rt, tn).clone());

		// literals the set op would panic on
		if matches!(op, BinOp::BitOr | BinOp::BitAnd | BinOp::BitXor | BinOp::Sub)
			&& rt.nominal().is_some_and(|n| n.starts_with(role::SPAN.path()))
		{
			for (operand, typ) in [(l, &lt), (r, &rt)] {
				let float = matches!(self.span_elem(Some(typ)), Some(Typ::Float(_)));
				let label = match operand.0.bounds() {
					Some((Some(start), ..)) if start.0.bounds().is_some() => "stepped",
					Some((.., true)) if float => "inclusive float end",
					_ => continue,
				};
				return fail("a set op takes contiguous half-open spans", operand.1, label);
			}
		}

		if let Some(name) = lt
			.nominal()
			.or((matches!(lt, Typ::Map(..)) || lt.keyed().is_some()).then_some("map"))
			.or(matches!(lt, Typ::Fn(..) | Typ::Closure(..)).then_some("fn"))
		{
			// overloads
			let key = format!("{name}.{method}");
			let plain = self.fill(&lt, tn, method, 2);
			let picked = (plain.clone().filter(|s| s.params[1].typ == rt))
				.or_else(|| self.find_fill(&key, 1, &rt))
				.or_else(|| self.generic_fill(&lt, method, std::slice::from_ref(&rt)))
				.or(plain);
			let Some(sig) = picked else {
				let label = match self.funcs.keys().any(|k| k.starts_with(&format!("{key}#"))) {
					true => format!("`{name}` claims no `{tn}[{rt}]`"),
					false => format!("implement `{tn}` for `{name}` to overload `{op}`"),
				};
				return fail(format!("cannot apply `{op}` to {lt}"), span, label);
			};
			if rt != sig.params[1].typ {
				let spans = op == BinOp::Add && lt == rt && name.starts_with(role::SPAN.path());
				let label = if spans { "a union is `|`" } else { "wrong argument type" };
				return fail(format!("expected {} argument, got {rt}", sig.params[1].typ), r.1, label);
			}
			return Ok(self.emit_call(&sig, &[lv, rv]));
		}

		if op == BinOp::Send {
			return fail(format!("cannot send to {lt}"), span, "claim `Send` to overload `<-`");
		}

		// claims on primitives
		if let Some(sig) = rt
			.nominal()
			.and_then(|_| self.find_fill(&format!("{}.{method}", lt.key()), 1, &rt))
		{
			return Ok(self.emit_call(&sig, &[lv, rv]));
		}

		// commutative operators
		if matches!(op, BinOp::Add | BinOp::Mul)
			&& matches!(lt, Typ::Int(_) | Typ::UInt(_) | Typ::ISize | Typ::USize | Typ::Float(_))
			&& let Some(name) = rt.nominal()
			&& let Some(sig) = (self.fill(&rt, tn, method, 2).filter(|s| s.params[1].typ == lt))
				.or_else(|| self.find_fill(&format!("{name}.{method}"), 1, &lt))
				.or_else(|| self.generic_fill(&rt, method, std::slice::from_ref(&lt)))
		{
			return Ok(self.emit_call(&sig, &[rv, lv]));
		}

		// string concatenation
		if let (BinOp::Add, Typ::Str | Typ::Rune, Typ::Str | Typ::Rune) = (op, &lt, &rt) {
			let [lv, rv] = [(lv, &lt), (rv, &rt)].map(|(val, typ)| match typ {
				Typ::Rune => self.emit_call(&self.funcs["rune.str"], &[val]).0,
				_ => val,
			});
			let concat = if appending { "str_append" } else { "str_concat" };
			return Ok((self.rt_call(concat, &[lv, rv]).unwrap(), own.unwrap_or(Typ::Str)));
		}
		if let (BinOp::Mul, Typ::Str | Typ::Rune, Typ::Int(64)) = (op, &lt, &rt) {
			return Ok(self.emit_call(&self.funcs[&format!("{}.repeat", lt.key())], &[lv, rv]));
		}

		self.arith(op, (lv, lt), (rv, rt), r, span).map(|(v, t)| (v, own.unwrap_or(t)))
	}

	pub(super) fn arith(
		&mut self,
		op: BinOp,
		(lv, lt): TypedVal,
		(rv, rt): TypedVal,
		r: &Spanned<Expr>,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		// fixed arrays are element-wise
		let fixed = |t: &Typ| match t {
			Typ::FixedArray(e, n) => Some(((**e).clone(), *n)),
			_ => None,
		};
		if let Some((_, n @ 1..)) = fixed(&lt).or(fixed(&rt))
			&& fixed(&lt).zip(fixed(&rt)).is_none_or(|(a, b)| a.1 == b.1)
		{
			let (mut vals, mut elem) = (vec![], Typ::unit());
			for i in 0..n {
				let [l, rr] = [(lv, &lt), (rv, &rt)].map(|(v, t)| match fixed(t) {
					Some((e, _)) => (self.load_elem(v, (i as i64 * self.elem_stride(&e)) as i32, &e), e),
					None => (v, t.clone()),
				});
				let (val, typ) = self.arith(op, l, rr, r, span)?;
				vals.push(val);
				elem = typ;
			}
			let ptr = self.stack_slot((n as i64 * self.elem_stride(&elem)) as u32);
			self.store_all(ptr, vals, &elem);
			let typ = Typ::FixedArray(Box::new(elem), n);
			self.temp(ptr, &typ);
			return Ok((ptr, typ));
		}

		// tuples (field-wise)
		if let (Typ::Tuple(lf), Typ::Tuple(rf)) = (&lt, &rt)
			&& lf.len() == rf.len()
			&& !lf.is_empty()
		{
			let (ptr, mut fields) = (self.stack_slot((lf.len() * 8) as u32), vec![]);
			for (i, ((name, lft), (_, rft))) in lf.iter().zip(rf).enumerate() {
				let at = (i * 8) as i32;
				let [lhs, rhs] = [(lv, lft), (rv, rft)].map(|(val, typ)| (self.ld_typ(val, at, typ), typ.clone()));
				let (val, typ) = self.arith(op, lhs, rhs, r, span)?;
				let val = self.copy_in(val, &typ);
				self.st(ptr, at, val);
				fields.push((name.clone(), typ));
			}

			let typ = Typ::Tuple(fields);
			self.temp(ptr, &typ);
			return Ok((ptr, typ));
		}

		// wrapping ops
		let (op, wrapping) = match op {
			BinOp::AddWrap => (BinOp::Add, true),
			BinOp::SubWrap => (BinOp::Sub, true),
			BinOp::MulWrap => (BinOp::Mul, true),
			_ => (op, false),
		};

		// shifts and offsets take the left operand's width
		let int = |t: &Typ| matches!(t, Typ::Int(_) | Typ::UInt(_) | Typ::ISize | Typ::USize);
		let rune = lt == Typ::Rune
			&& matches!(
				op,
				BinOp::Add | BinOp::Sub | BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor
			);
		let diff = op == BinOp::Sub && rt == Typ::Rune;
		let rhs = (rv, rt.clone());
		let (rv, rt) = match (matches!(op, BinOp::Shl | BinOp::ShlSat | BinOp::Shr) && int(&lt) || rune) && int(&rt) {
			true => (self.numcast(rv, &rt, &lt), lt.clone()),
			false => (rv, rt),
		};
		let (lv, lt, rv, rt) = self.promote(lv, lt, rv, rt);

		#[derive(Clone, Copy)]
		enum NumKind {
			Int,
			UInt,
			Float,
		}

		let kind = match (&lt, &rt) {
			(Typ::Int(lw), Typ::Int(rw)) if lw == rw => NumKind::Int,
			(Typ::ISize, Typ::ISize) => NumKind::Int,
			(Typ::Rune, Typ::Rune) if rune => NumKind::Int,
			(Typ::UInt(lw), Typ::UInt(rw)) if lw == rw => NumKind::UInt,
			(Typ::USize, Typ::USize) => NumKind::UInt,
			(Typ::Float(lw), Typ::Float(rw)) if lw == rw => NumKind::Float,
			_ => {
				return fail(
					format!("cannot apply `{op}` to {lt} and {rt}"),
					span,
					"operands have mismatched types",
				);
			}
		};

		// handling trapping in int ops (`+ - * **`)
		let trapping =
			!wrapping && matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Pow) && lt.int_bounds().is_some();
		if BinOp::SATURATING.contains(&op) || trapping {
			let cl = cl_type(&lt, self.int);
			let Some((min, max)) = lt.int_bounds().filter(|_| cl != types::I128 || trapping) else {
				return fail(format!("cannot apply `{op}` to {lt}"), span, "only ints up to 64 bits");
			};

			let flagged = match (op, min < 0) {
				(BinOp::Mul | BinOp::Pow, signed) if cl == types::I128 => {
					let exp = self.numcast(rv, &rt, &Typ::ISize);
					let out = match op {
						BinOp::Mul => self.b.ins().imul(lv, rv),
						_ => self.rt_call("pow_wide", &[lv, exp]).unwrap(),
					};
					let [signed, pow] =
						[signed, op == BinOp::Pow].map(|flag| self.b.ins().iconst(self.int, flag as i64));
					Some((out, self.rt_call("overflows_wide", &[lv, rv, signed, pow]).unwrap()))
				}
				_ if cl != types::I128 && max - min != (1 << cl.bits()) - 1 => None,
				(BinOp::AddSat | BinOp::Add, true) => Some(self.b.ins().sadd_overflow(lv, rv)),
				(BinOp::AddSat | BinOp::Add, false) => Some(self.b.ins().uadd_overflow(lv, rv)),
				(BinOp::SubSat | BinOp::Sub, true) => Some(self.b.ins().ssub_overflow(lv, rv)),
				(BinOp::SubSat | BinOp::Sub, false) => Some(self.b.ins().usub_overflow(lv, rv)),
				(BinOp::MulSat | BinOp::Mul, true) => Some(self.b.ins().smul_overflow(lv, rv)),
				(BinOp::MulSat | BinOp::Mul, false) => Some(self.b.ins().umul_overflow(lv, rv)),
				_ => None,
			};

			if let Some((out, over)) = flagged {
				if trapping {
					self.trap_if(over, "integer overflow", span)?;
					return Ok((out, lt));
				}

				// an overflow clamps
				let under = match (op, min < 0) {
					(BinOp::MulSat, true) => {
						let signs = self.b.ins().bxor(lv, rv);
						self.b.ins().icmp_imm_s(IntCC::SignedLessThan, signs, 0)
					}
					(_, true) => self.b.ins().icmp_imm_s(IntCC::SignedLessThan, lv, 0),
					(_, false) => self.b.ins().iconst(types::I8, (op == BinOp::SubSat) as i64),
				};
				let [low, high] = [min, max].map(|n| self.int_const(cl, n));
				let edge = self.b.ins().select(under, low, high);
				return Ok((self.b.ins().select(over, edge, out), lt));
			}

			// the rest run at 128 bits, where 64-bit operands can't overflow, then clamp
			let wide = Typ::Int(128);
			let (left, right) = (self.numcast(lv, &lt, &wide), self.numcast(rhs.0, &rhs.1, &wide));
			let out = match op {
				BinOp::AddSat | BinOp::Add => self.b.ins().iadd(left, right),
				BinOp::SubSat | BinOp::Sub => self.b.ins().isub(left, right),
				BinOp::MulSat | BinOp::Mul => self.b.ins().imul(left, right),
				BinOp::PowSat | BinOp::Pow => self.rt_call("pow_sat", &[left, right]).unwrap(),
				_ => {
					if self.types.const_int(&r.0).is_some_and(|n| n < 0) {
						return fail("negative shift count", r.1, "must be 0 or more");
					}

					let [zero, most] = [0, 64].map(|n| self.int_const(types::I128, n));

					let negative = self.b.ins().icmp(IntCC::SignedLessThan, right, zero);
					self.trap_if(negative, "negative shift count", span)?;

					let count = self.b.ins().umin(right, most);
					self.b.ins().ishl(left, count)
				}
			};

			// negative
			let wrapped = min == 0 && op != BinOp::SubSat;
			let [low, high] = [min, max].map(|n| self.int_const(types::I128, n));
			let under = self.b.ins().icmp(IntCC::SignedLessThan, out, low);
			let clamped = self.b.ins().select(under, if wrapped { high } else { low }, out);
			let clamped = self.b.ins().smin(clamped, high);
			if trapping {
				let over = self.b.ins().icmp(IntCC::NotEqual, clamped, out);
				self.trap_if(over, "integer overflow", span)?;
			}
			return Ok((self.numcast(clamped, &wide, &lt), lt));
		}

		if let (BinOp::Mod | BinOp::FloorMod, NumKind::Float) = (op, kind) {
			// TODO: cranelift has no float remainder
			return fail(
				format!("`{op}` is not yet supported on floats"),
				span,
				"only integer operands",
			);
		}

		if op == BinOp::FloorMod {
			let (rem, typ) = self.arith(BinOp::Mod, (lv, lt), (rv, rt), r, span)?;
			let signs = self.b.ins().bxor(rem, rv);
			let differ = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, signs, 0);
			let shifted = self.b.ins().iadd(rem, rv);
			let floored = self.b.ins().select(differ, shifted, rem);
			let floored = self.b.ins().select(rem, floored, rem);
			return Ok((if let NumKind::UInt = kind { rem } else { floored }, typ));
		}

		if let NumKind::Float = kind
			&& matches!(
				op,
				BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr
			) {
			return fail(
				format!("cannot apply `{op}` to {lt}"),
				span,
				"bitwise operators need integer operands",
			);
		}

		if lt == Typ::Float(16) {
			let (wide, l, r2) = (Typ::Float(32), self.widen_f16(lv, &lt), self.widen_f16(rv, &rt));
			let out = self.arith(op, (l, wide.clone()), (r2, wide.clone()), r, span)?.0;
			return Ok((self.numcast(out, &wide, &lt), lt));
		}

		if let (BinOp::Shl | BinOp::Shr, Some(n)) = (op, self.types.const_int(&r.0)) {
			let width = match &lt {
				Typ::Int(w) | Typ::UInt(w) => *w as i64,
				_ => 64, // isize/usize
			};

			// NOTE: cranelift apparently masks a runtime shift count by the container width, so reject comptime-known counts outside that range
			if !(0..width).contains(&n) {
				return fail(
					format!("shift count {n} is out of range for {lt} ({width} bits)"),
					r.1,
					format!("must be between 0 and {}", width - 1),
				);
			}
		}

		// NOTE: cranelift apparently has no pow instruction, so float `**` widens to 64 bits and calls into the runtime
		if op == BinOp::Pow {
			let wide = Typ::Float(64);
			let (l, r) = (self.numcast(lv, &lt, &wide), self.numcast(rv, &rt, &wide));
			let out = self.rt_call("pow_float", &[l, r]).unwrap();
			return Ok((self.numcast(out, &wide, &lt), lt));
		}

		if matches!(op, BinOp::Div | BinOp::Mod) && !matches!(kind, NumKind::Float) {
			let zero = self.b.ins().icmp_imm_s(IntCC::Equal, rv, 0);
			self.trap_if(zero, "division by zero", span)?;
		}

		if matches!(op, BinOp::Div | BinOp::Mod) && cl_type(&lt, self.int) == types::I128 {
			let signed = self.b.ins().iconst(self.int, matches!(kind, NumKind::Int) as i64);
			let rem = self.b.ins().iconst(self.int, (op == BinOp::Mod) as i64);
			return Ok((self.rt_call("div_wide", &[lv, rv, signed, rem]).unwrap(), lt));
		}

		if op == BinOp::Div && matches!(kind, NumKind::Int) {
			let min = self.b.ins().icmp_imm_s(IntCC::Equal, lv, lt.int_bounds().unwrap().0 as i64);
			let neg = self.b.ins().icmp_imm_s(IntCC::Equal, rv, -1);
			let overflow = self.b.ins().band(min, neg);
			self.trap_if(overflow, "division overflow", span)?;
		}

		let b = self.b.ins();
		let out = match (op, kind) {
			(BinOp::Add, NumKind::Float) => b.fadd(lv, rv),
			(BinOp::Add, _) => b.iadd(lv, rv),
			(BinOp::Sub, NumKind::Float) => b.fsub(lv, rv),
			(BinOp::Sub, _) => b.isub(lv, rv),
			(BinOp::Mul, NumKind::Float) => b.fmul(lv, rv),
			(BinOp::Mul, _) => b.imul(lv, rv),
			(BinOp::Div, NumKind::Float) => b.fdiv(lv, rv),
			(BinOp::Div, NumKind::UInt) => b.udiv(lv, rv),
			(BinOp::Div, NumKind::Int) => b.sdiv(lv, rv),
			(BinOp::Mod, NumKind::Float) => unreachable!("float `%` rejected above"),
			(BinOp::Mod, NumKind::UInt) => b.urem(lv, rv),
			(BinOp::Mod, NumKind::Int) => b.srem(lv, rv),
			(BinOp::BitAnd, _) => b.band(lv, rv),
			(BinOp::BitOr, _) => b.bor(lv, rv),
			(BinOp::BitXor, _) => b.bxor(lv, rv),
			(BinOp::Shl, _) => b.ishl(lv, rv),
			(BinOp::Shr, NumKind::UInt) => b.ushr(lv, rv),
			(BinOp::Shr, _) => b.sshr(lv, rv),
			_ => unreachable!("non-arithmetic op in binop"),
		};
		let out = self.narrow(out, &lt);
		let typ = if diff { Typ::Int(64) } else { lt.clone() };
		Ok((self.numcast(out, &lt, &typ), typ))
	}

	// Compare lowered operands.
	pub(super) fn cmp(
		&mut self,
		op: BinOp,
		((lv, lt), (rv, rt)): (TypedVal, TypedVal),
		r: &Expr,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let (icc, fcc) = cmp_cc(op);
		let (lv, lt, rv, rt) = self.promote(lv, lt, rv, rt);
		let (lv, rv) = (self.widen_f16(lv, &lt), self.widen_f16(rv, &rt));

		let icc = match (&lt, &rt) {
			(Typ::UInt(_), Typ::UInt(_)) | (Typ::USize, Typ::USize) => icc.unsigned(),
			_ => icc,
		};

		// claim picked by the rhs's type
		let (tn, method) = match icc {
			IntCC::Equal | IntCC::NotEqual => (role::EQ, "eq"),
			_ => (role::PARTIAL_CMP, "partial_cmp"),
		};
		if (lt != rt || method != "eq")
			&& (lt.nominal().is_some() || matches!(lt, Typ::Map(..)))
			&& let Some(sig) = self.cmp_fill(&lt, tn.path(), method, &rt)
		{
			let (out, typ) = self.emit_call(&sig, &[lv, rv]);
			let hit = match self.types.option_inner(&typ) {
				Some(order) => {
					let some = self.enum_tag(&typ, out);
					let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, some, 0);
					let rank = self.opt_payload(out, &typ, &order, 8);
					let hit = self.b.ins().icmp_imm_s(icc, rank, 1);
					self.b.ins().band(some, hit)
				}
				None => self.b.ins().icmp_imm_s(icc.complement(), out, 0),
			};
			return Ok((self.b.ins().uextend(self.int, hit), Typ::Bool));
		}

		let raw = match (&lt, &rt) {
			(Typ::Int(_), Typ::Int(_))
			| (Typ::UInt(_), Typ::UInt(_))
			| (Typ::ISize, Typ::ISize)
			| (Typ::USize, Typ::USize)
			| (Typ::Bool, Typ::Bool)
			| (Typ::Rune, Typ::Rune)
			| (Typ::Atom, Typ::Atom)
			| (Typ::TypeId, Typ::TypeId) => self.b.ins().icmp(icc, lv, rv),
			(l, _) if lt == rt && *l == Typ::Bool => self.b.ins().icmp(icc, lv, rv),
			(Typ::Ref(_), _) if lt == rt && matches!(icc, IntCC::Equal | IntCC::NotEqual) => {
				self.b.ins().icmp(icc, lv, rv)
			}

			// compare with none
			(opt, _)
				if matches!(icc, IntCC::Equal | IntCC::NotEqual)
					&& matches!(r, Expr::Ident("none"))
					&& self.types.option_inner(opt).is_some() =>
			{
				let tag = self.enum_tag(opt, lv);
				self.b.ins().icmp_imm_s(icc, tag, 0)
			}

			// compare structurally
			(l, _)
				if lt == rt
					&& (l.is_enumish()
						|| eq_slots(l).is_some()
						|| l.keyed().is_some()
						|| matches!(l, Typ::Array(_) | Typ::FixedArray(..) | Typ::Map(..))) =>
			{
				let reversed = matches!(icc, IntCC::SignedGreaterThan | IntCC::SignedGreaterThanOrEqual);
				let negated = matches!(
					icc,
					IntCC::NotEqual | IntCC::SignedLessThanOrEqual | IntCC::SignedGreaterThanOrEqual
				);
				let cc = if negated { IntCC::Equal } else { IntCC::NotEqual };
				if let IntCC::Equal | IntCC::NotEqual = icc {
					let eq = self.emit_val_eq(lv, rv, l, &lt.to_string(), span)?;
					self.b.ins().icmp_imm_s(cc, eq, 0)
				} else if l.is_enumish() && (!enum_boxed(&self.variants_of(l)) || self.types.opt_niche(l) == Some(0)) {
					self.b.ins().icmp(icc, lv, rv)
				} else if let Typ::Tuple(_) = l {
					let strict = if reversed { BinOp::Gt } else { BinOp::Lt };
					let mut acc = self.b.ins().iconst(self.int, negated as i64);
					for field in self.types.layout(l).unwrap_or_default().fields.iter().rev() {
						let sides = [lv, rv].map(|val| (self.ld_field(val, field), field.typ.clone()));
						let before = self.cmp(strict, sides.clone().into(), r, span)?.0;
						let tied = self.cmp(BinOp::Eq, sides.into(), r, span)?.0;
						let tail = self.b.ins().band(tied, acc);
						acc = self.b.ins().bor(before, tail);
					}
					self.b.ins().icmp_imm_s(IntCC::NotEqual, acc, 0)
				} else {
					let claimable = matches!(l, Typ::Struct(..)) || matches!(l, Typ::Enum(n) if sugar(n).is_none());
					let label = match claimable {
						true => format!("claim `Cmp` for `{lt}` to define ordering"),
						false => "only `==` and `!=` are supported".into(),
					};
					return fail(format!("cannot compare {lt} and {rt}"), span, label);
				}
			}

			(Typ::Float(_), Typ::Float(_)) => self.b.ins().fcmp(fcc, lv, rv),
			(Typ::Str, Typ::Str)
			| (Typ::Error, Typ::Error)
			| (Typ::Ast, Typ::Str)
			| (Typ::Str, Typ::Ast)
			| (Typ::Ast, Typ::Ast)
				if matches!(icc, IntCC::Equal | IntCC::NotEqual) =>
			{
				let eq = match (&lt, &rt) {
					(Typ::Ast, Typ::Str) => self.ast_method(lv, "==", Some(rv)),
					(Typ::Str, Typ::Ast) => self.ast_method(rv, "==", Some(lv)),
					_ => self.emit_eq(lv, rv, &lt),
				};
				self.b.ins().icmp_imm_s(icc.complement(), eq, 0)
			}
			(Typ::Str, Typ::Str) => {
				let order = self.rt_call("str_cmp", &[lv, rv]).unwrap();
				self.b.ins().icmp_imm_s(icc, order, 0)
			}
			_ => {
				return fail(format!("cannot compare {lt} and {rt}"), span, "not comparable");
			}
		};
		let out = self.b.ins().uextend(self.int, raw);
		Ok((out, Typ::Bool))
	}

	// `lhs in rhs`.
	pub(super) fn in_op(&mut self, lhs: &Spanned<Expr>, rhs: &Spanned<Expr>) -> Result<TypedVal, Diagnostic> {
		if let Some(bounds) = rhs.0.bounds()
			&& !lhs.0.anon()
		{
			let item = self.expr(lhs)?;
			let (span_val, span_typ) = self.range_value(bounds, Some(&item.1), rhs.1)?;
			return self.emit_contains(span_val, &span_typ, item, lhs.1);
		}
		let (rhs_val, rhs_typ) = self.expr(rhs)?;

		// substring
		if rhs_typ == Typ::Str {
			let (lhs_val, lhs_typ) = self.expr(lhs)?;
			if lhs_typ != Typ::Str {
				return fail(
					format!("cannot search {lhs_typ} in Str"),
					lhs.1,
					"type mismatch: value must be Str",
				);
			}
			let sig = self.funcs.get(role::STR_CONTAINS).cloned().ok_or_else(|| {
				Diagnostic::new(format!("core is missing `{}`", role::STR_CONTAINS), rhs.1.into_range())
					.with_label("required for `in` on Str")
			})?;
			return Ok(self.emit_call(&sig, &[rhs_val, lhs_val]));
		}

		if self.claims(&rhs_typ, role::CONTAINS.path()) {
			if let Some(sig) = self.resolve_method(&rhs_typ, "contains") {
				let (v, _) = self.check_expr(lhs, access_peel(&sig.params[1].typ))?;
				return Ok(self.emit_call(&sig, &[rhs_val, v]));
			}
			let v = self.expr(lhs)?;
			return self.emit_contains(rhs_val, &rhs_typ, v, lhs.1);
		}

		// enum-indexed arrays
		if let Some((key, _)) = rhs_typ.keyed() {
			self.check_typed(lhs, &key, "not a key")?;
			return Ok((self.b.ins().iconst(self.int, 1), Typ::Bool));
		}

		let elem = match rhs_typ {
			Typ::Array(ref e) => (**e).clone(),
			Typ::Map(ref k, _) => {
				let (tag, bits) = self.map_key(lhs, k)?;
				let slot = self.stack_slot(8);
				return Ok((self.map_rt("find", rhs_val, tag, bits, &[slot]), Typ::Bool));
			}
			_ => {
				return fail(
					format!("right side of `in` must be an array, map, Str or a `Contains` type, got {rhs_typ}"),
					rhs.1,
					"not an array or string",
				);
			}
		};
		let (val, val_typ) = self.expr(lhs)?;
		if val_typ != elem {
			return fail(
				format!("cannot search {val_typ} in {elem} array"),
				lhs.1,
				"type mismatch",
			);
		}

		let len = self.array_len(rhs_val);
		let data = self.array_data(rhs_val);
		let no = self.b.ins().iconst(types::I8, 0);
		let found = self.emit_scan(len, false, no, |s, i| {
			let e = s.load_nth(data, i, &elem);
			s.emit_val_eq(val, e, &elem, &elem.to_string(), lhs.1)
		})?;
		Ok((self.b.ins().uextend(self.int, found), Typ::Bool))
	}

	// Short-circuits. `&&` only evaluates the right side when the left is true, and `||` does the inverse.
	pub(super) fn logical(&mut self, and: bool, l: &Spanned<Expr>, r: &Spanned<Expr>) -> Result<TypedVal, Diagnostic> {
		let (lv, lt) = self.expr(l)?;
		if lt != Typ::Bool {
			return fail(
				format!("expected Bool, got {lt}"),
				l.1,
				"logical operators need Bool operands",
			);
		}

		// result defaults to the short-circuit value
		let result = self.b.declare_var(self.int);
		self.b.def_var(result, lv);
		let go = if and {
			lv
		} else {
			self.b.ins().icmp_imm_s(IntCC::Equal, lv, 0)
		};
		self.when(go, |s| {
			// scoped, so a temp allocated by the rhs gets released here
			let rhs = s.unwrapped(&l.0, and, std::slice::from_ref(r), None)?;
			let (rv, rt) = rhs.ok_or_else(|| Diagnostic::new("this never produces a value", r.1.into_range()))?;
			if rt != Typ::Bool {
				return fail(
					format!("expected Bool, got {rt}"),
					r.1,
					"logical operators need Bool operands",
				);
			}
			s.b.def_var(result, rv);
			Ok(())
		})?;
		Ok((self.b.use_var(result), Typ::Bool))
	}
}
