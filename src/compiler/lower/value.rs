use super::call::arg_slots;
use super::generic::{Infer, mangle};
use super::*;
use crate::ast::{Param, record_args};
use crate::compiler::{CONTEXT, comp, expand::type_ast, role};

// Give a symbol its bytes.
pub(crate) fn define_once<M: Module>(m: &mut M, id: DataId, desc: &DataDescription) {
	match m.define_data(id, desc) {
		Ok(()) | Err(ModuleError::DuplicateDefinition(_)) => {}
		Err(e) => panic!("define data: {e}"),
	}
}

// A data symbol holding raw bytes, 8-aligned.
pub(crate) fn define_data<M: Module>(m: &mut M, sym: &str, bytes: Vec<u8>) -> DataId {
	let id = m.declare_data(sym, Linkage::Local, false, false).unwrap();
	let mut desc = DataDescription::new();
	desc.set_align(8);
	desc.define(bytes.into_boxed_slice());
	define_once(m, id, &desc);
	id
}

// A data symbol holding a pointer, followed by `tail` bytes.
// A generalized str header.
pub(crate) fn define_ptr_data<M: Module>(m: &mut M, sym: &str, target: DataId, tail: &[u8]) -> DataId {
	let mut desc = DataDescription::new();
	desc.set_align(8);
	desc.define([&0i64.to_le_bytes()[..], tail].concat().into_boxed_slice());
	let gv = m.declare_data_in_data(target, &mut desc);
	desc.write_data_addr(0, gv, 0);
	let id = m.declare_data(sym, Linkage::Local, false, false).unwrap();
	define_once(m, id, &desc);
	id
}

pub(crate) fn define_str<M: Module>(m: &mut M, sym: &str, s: &str) -> DataId {
	let bytes = define_data(m, sym, [s.as_bytes(), &[0]].concat());
	let tail = [s.len() as i64, runtime::IMMORTAL, 0].map(i64::to_le_bytes).concat();
	define_ptr_data(m, &format!("{sym}_hdr"), bytes, &tail)
}

impl<'a, M: Module> Translator<'a, M> {
	// Error when a `@required` field, or a `@nozero` one without a default, isn't fulfilled.
	fn check_required(
		&self,
		name: &str,
		struct_fields: &[FieldDef],
		entries: &[(Option<String>, Spanned<Expr>)],
		span: Span,
	) -> Result<(), Diagnostic> {
		let required = |f: &&FieldDef| {
			f.annotations
				.iter()
				.any(|a| matches!(&a.0, Expr::Ident(n) if n == role::REQUIRED.path()))
				|| (f.default.is_none() && self.nozero(&f.typ).is_some())
		};
		for (i, f) in struct_fields.iter().enumerate().filter(|(_, f)| required(f)) {
			let set = entries.iter().enumerate().any(|(j, (n, v))| {
				matches!(v.0, Expr::Spread(_)) || n.as_deref() == Some(f.name.as_str()) || (n.is_none() && i == j)
			});
			if !set {
				return fail(
					format!("`{name}.{}` is required", f.name),
					span,
					"set it in the literal",
				);
			}
		}
		Ok(())
	}

	// Get a fresh symbol holding a NUL-terminated `s`.
	fn fresh_cstr(&mut self, s: &str) -> String {
		let sym = format!("__str_{}", self.out.string_idx);
		self.out.string_idx += 1;
		define_str(&mut self.module, &sym, s);
		sym
	}

	pub(super) fn str_const(&mut self, s: &str) -> Value {
		let sym = self.fresh_cstr(s);
		self.data_addr(&format!("{sym}_hdr"))
	}

	// Intern an atom name to a pointer-sized symbol.
	pub(super) fn atom_const(&mut self, name: &str) -> Value {
		let sym = format!("__atom_{name}");

		// leaked so a repl's atoms keep their identity across JITs
		if self.out.repl.is_some() {
			let header = *self.out.cells.entry(sym).or_insert_with(|| {
				let data = format!(":{name}\0").leak().as_ptr() as i64;
				vec![data, name.len() as i64 + 1, runtime::IMMORTAL, 0].leak().as_ptr() as i64
			});
			return self.b.ins().iconst(self.int, header);
		}

		if self.out.atoms.insert(name.to_string()) {
			define_str(&mut self.module, &sym, &format!(":{name}"));
		}
		self.data_addr(&format!("{sym}_hdr"))
	}

	// A capture-free fn's value.
	pub(crate) fn fn_object(&mut self, id: FuncId) -> Value {
		self.out.wanted.push(id);
		let mut desc = DataDescription::new();
		desc.set_align(8);

		// pinned rc so no release frees it
		let head = [0, i64::MAX / 2].iter().flat_map(|w| w.to_le_bytes());
		desc.define(head.chain([0; 8]).collect());

		let fr = self.module.declare_func_in_data(id, &mut desc);
		desc.write_function_addr(16, fr);

		let data = self.module.declare_anonymous_data(true, false).unwrap();
		self.module.define_data(data, &desc).unwrap();

		let gv = self.module.declare_data_in_func(data, self.b.func);
		let base = self.b.ins().symbol_value(self.int, gv);
		self.b.ins().iadd_imm_s(base, 16)
	}

	// The address of the type/trait vtable, queued on first use.
	pub(super) fn vtable_addr(&mut self, typ: &str, tn: &str) -> Value {
		let sym = oi_symbol(&format!("vtable_{typ}_{tn}"));
		if self.module.declarations().get_name(&sym).is_none() {
			self.out.vtables.push((typ.into(), tn.into()));
		}
		self.data_addr(&sym)
	}

	// The address of a data symbol.
	pub(super) fn data_addr(&mut self, sym: &str) -> Value {
		let id = self.module.declare_data(sym, Linkage::Local, false, false).unwrap();
		let gv = self.module.declare_data_in_func(id, self.b.func);
		self.b.ins().symbol_value(self.int, gv)
	}

	// A `@nozero` type, or a type carrying one.
	pub(super) fn nozero<'t>(&self, typ: &'t Typ) -> Option<&'t str> {
		if let Typ::FixedArray(elem, _) = typ {
			return self.nozero(elem);
		}
		let name = typ.nominal()?;
		if has_ann(self.types.consts.anns, rc::base_name(name), role::NOZERO.path()) {
			return Some(name);
		}
		match typ {
			Typ::Struct(_, fields) => fields.iter().filter(|f| f.default.is_none()).find_map(|f| self.nozero(&f.typ)),
			_ => None,
		}
	}

	// Zero initialization.
	pub(super) fn zero_or_err(&mut self, typ: &Typ, span: Span) -> Result<Value, Diagnostic> {
		if let Some(name) = self.nozero(typ) {
			let name = sugar(name).unwrap_or_else(|| display_name(name).to_string());
			let msg = format!("`{name}` has no zero value");
			return fail(msg, span, "must be initialized explicitly");
		}
		Ok(self.zero(typ))
	}

	pub(super) fn zero(&mut self, typ: &Typ) -> Value {
		let val = self.zero_val(typ);
		self.untemp(val);
		val
	}

	// A zero value for an owning slot.
	fn zero_slot(&mut self, typ: &Typ) -> Value {
		let zero = self.zero(typ);
		self.heap_move(zero, typ)
	}

	// Move an inline value into a fresh heap block.
	pub(super) fn heap_move(&mut self, val: Value, typ: &Typ) -> Value {
		let Some((elem, n)) = rc::inline(typ, &self.types) else {
			return val;
		};
		let heap = self.call_alloc_bytes(n as i64 * self.elem_stride(&elem));
		self.fixed_move(heap, val, &elem, n, true)
	}

	fn zero_val(&mut self, typ: &Typ) -> Value {
		let typ = typ.newtype().unwrap_or(typ);
		match typ {
			Typ::Float(16) => self.b.ins().f16const(Ieee16::with_bits(0)),
			Typ::Float(32) => self.b.ins().f32const(0.0),
			Typ::Float(64) => self.b.ins().f64const(0.0),
			Typ::Float(128) => {
				let c = self.b.func.dfg.constants.insert(Ieee128::with_bits(0).into());
				self.b.ins().f128const(c)
			}
			Typ::Float(w) => panic!("unsupported float width f{w}"),
			Typ::Str => self.str_const(""),
			Typ::Error => {
				let msg = self.str_const("");
				self.box_error(msg, &Typ::Str)
			}
			Typ::Atom => self.atom_const(""),
			Typ::Int(_) | Typ::UInt(_) | Typ::Rune | Typ::Bool | Typ::ISize | Typ::USize | Typ::CStr | Typ::TypeId => {
				self.int_const(cl_type(typ, self.int), 0)
			}
			Typ::Fn(_, ret) => {
				// call `core::zero[ret]`
				let def = self.world.generic_fns[role::ZERO.path()].clone();
				let subst = HashMap::from([(def.type_params[0].name.clone(), (**ret).clone())]);
				let Ok(sig) = self.declare_instance(role::ZERO.path(), &def, subst) else {
					unreachable!("core::zero instance")
				};
				self.fn_object(sig.id)
			}
			Typ::Annotated(..) | Typ::Closure(..) | Typ::Trait(_) | Typ::Ref(_) | Typ::Ast => {
				self.b.ins().iconst(self.int, 0)
			}
			Typ::Access(..) => unreachable!("an access mod only marks params inside a fn"),
			Typ::Const(_) => unreachable!("a comptime value param is never a runtime slot"),
			Typ::Enum(_) if let Some(none) = self.types.opt_niche(typ) => self.b.ins().iconst(self.int, none),
			// default to first variant, with zeroed payload fields
			Typ::Enum(_) | Typ::Sum(..) => {
				let variants = self.variants_of(typ);
				let v = variants.first().cloned();
				let disc = v.as_ref().map_or(0, |v| v.disc);
				let fields: Vec<Value> =
					v.map(|v| v.payload.iter().map(|t| self.zero(t)).collect()).unwrap_or_default();
				self.make_enum(&variants, disc, &fields)
			}
			_ if typ.is_unit() => self.b.ins().iconst(self.int, 0),
			Typ::Struct(..) | Typ::TupleStruct(..) | Typ::Tuple(_) => {
				let layout = self.types.layout(typ).unwrap_or_default();
				let ptr = self.stack_slot(layout.size);
				let pack = self.types.pack_ret(typ).is_some();
				for field in layout.fields {
					let zero = match pack && field.typ.by_pointer() {
						true => self.b.ins().iconst(self.int, 0),
						false => self.zero_slot(&field.typ),
					};
					self.st_field(ptr, &field, zero);
				}
				ptr
			}
			Typ::Array(_) => {
				let z = self.b.ins().iconst(self.int, 0);
				self.make_array(z, z, typ)
			}
			Typ::FixedArray(elem, n) => {
				let elem = (**elem).clone();
				let stride = self.elem_stride(&elem);
				let ptr = self.stack_slot((*n as i64 * stride) as u32);
				for i in 0..*n {
					let z = self.zero_slot(&elem);
					self.store_elem(ptr, (i as i64 * stride) as i32, &elem, z);
				}
				ptr
			}
			Typ::Any => {
				let z = self.b.ins().iconst(self.int, 0);
				self.any_box(z, z, &Typ::ISize)
			}
			Typ::Map(key, val) => {
				let m = self.call_map_new(key, val);
				self.temp(m, typ);
				m
			}
		}
	}

	// Parse a type out of an expression no local shadows.
	pub(super) fn type_expr(&self, value: &Spanned<Expr>) -> Option<TypeExpr> {
		TypeExpr::from_expr(&value.0).filter(|_| !matches!(&value.0, Expr::Ident(n) if self.vars.contains_key(n)))
	}

	// Get the type named by an expression.
	pub(super) fn named_type(&self, value: &Spanned<Expr>) -> Option<Typ> {
		self.types.resolve(&self.type_expr(value)?, value.1).ok()
	}

	// Rewrite an Ordinal type name used as a value to `T.values()`.
	pub(super) fn domain(&self, value: &Spanned<Expr>) -> Option<Spanned<Expr>> {
		let typ = self.named_type(value)?;
		let (recv, method, type_args, args) = (Box::new(value.clone()), "values".into(), vec![], vec![]);
		self.claims(&typ, role::ORDINAL.path())
			.then_some((Expr::MethodCall { recv, method, type_args, args }, value.1))
	}

	// A numeric literal takes the binding's declared type directly.
	pub(super) fn coerce_lit(&mut self, value: &Spanned<Expr>, target: &Typ) -> Result<Option<Value>, Diagnostic> {
		let (neg, inner) = match &value.0 {
			Expr::Negative(e) => (true, &e.0),
			v => (false, v),
		};
		if *target == Typ::TypeId
			&& let Some(te) = self
				.type_expr(value)
				.or_else(|| matches!(&value.0, Expr::Tuple([])).then(TypeExpr::unit))
			&& let Ok(id) = self.type_val(&te, value.1)
		{
			return Ok(Some(id));
		}

		if let Some(call) = self.domain(value)
			&& self.type_of(&call).is_ok_and(|t| t == *target)
		{
			return Ok(Some(self.expr(&call)?.0));
		}

		if *target == Typ::Ast && matches!(value.0, Expr::Resolved(..) | Expr::TypePat(_)) {
			return Ok(Some(self.quote(std::slice::from_ref(value), value.1)?.0));
		}

		if *target == Typ::Ast
			&& let Some((n, q)) = match &value.0 {
				Expr::Ident(n) if !self.vars.contains_key(n) => Some((n, self.qualify(n).into_owned())),
				Expr::Field { tuple: (Expr::Ident(m), _), field } => self.dotted_key(m, field).map(|q| (field, q)),
				_ => None,
			}
			&& (self.types.named(n, value.1).is_ok()
				|| self.types.named(&q, value.1).is_ok()
				|| self.funcs.contains_key(&q)
				|| self.types.consts.map.contains_key(&q))
		{
			let reference = match self.types.type_params.get(n) {
				Some(typ) => type_expr(typ).map_or(value.clone(), |typ| (type_ast(&typ), value.1)),
				None => (Expr::Resolved(q, Box::new(value.clone())), value.1),
			};
			return Ok(Some(self.quote(&[reference], value.1)?.0));
		}

		let oob = |n| {
			Diagnostic::new(format!("{n} is out of range for {target}"), value.1.into_range())
				.with_label(format!("doesn't fit in {target}"))
		};

		if let Some(res) = self.types.pack_ret(target) {
			let (ok, err) = self.fallible_split(&res).expect("a return pack");
			if err.is_none() && matches!(inner, Expr::Ident("none")) {
				return Ok(Some(self.owned_zero(target)));
			}
			for side in [ok].into_iter().chain(err) {
				if let Some(v) = self.coerce_lit(value, &side)? {
					return Ok(Some(self.pack_value(v, &side, target, value.1)?.0));
				}
			}
			return Ok(None);
		}

		if let Some(some) = self.types.option_inner(target) {
			match inner {
				Expr::Ident("none") | Expr::EnumShorthand { variant: "none", .. } => {
					return Ok(Some(self.make_option(target, None)));
				}
				Expr::EnumShorthand { variant: "some", args: [arg] } => {
					let (v, at) = self.check_expr(arg, &some)?;
					if at != some {
						return fail(format!("expected {some}, got {at}"), arg.1, "type mismatch");
					}
					if let Some(fate) = self.escape_by(target) {
						closure_escape(&at, arg.1.into_range(), fate)?;
					}
					self.move_resource(arg, &some)?;
					return Ok(Some(self.make_option(target, Some(v))));
				}
				_ => {}
			}
			let v = self.coerce_lit(value, &some)?;
			return Ok(v.map(|v| self.make_option(target, Some(v))));
		}

		if let Some((ok, err)) = self.types.result_parts(target) {
			let has = |t: &Typ| match inner {
				Expr::EnumShorthand { variant, .. } | Expr::Atom(variant) | Expr::Ident(variant) => {
					matches!(t, Typ::Enum(n) if self.enum_variants(n).iter().any(|v| v.name == *variant))
				}
				// other literals fill the ok side
				_ => *t == ok,
			};
			let Some((disc, side)) = [ok.clone(), err].into_iter().enumerate().find(|(_, t)| has(t)) else {
				return Ok(None);
			};

			let variants = self.variants_of(target);
			let Some(v) = self.coerce_lit(value, &side)? else {
				return Ok(None);
			};

			let v = self.make_enum(&variants, disc as i64, &[v]);
			self.temp(v, target);
			return Ok(Some(v));
		}

		let sign = if neg { -1 } else { 1 };
		let int;
		let inner = match inner {
			Expr::Float(x) if matches!(target, Typ::Int(_) | Typ::UInt(_) | Typ::ISize | Typ::USize) => {
				if *x as i64 as f64 != *x {
					return fail(
						format!("{} truncated to {target}", x * sign as f64),
						value.1,
						"not integral",
					);
				}
				int = Expr::Int(*x as i128);
				&int
			}
			Expr::Rune(c)
				if matches!(
					target,
					Typ::Int(_) | Typ::UInt(_) | Typ::ISize | Typ::USize | Typ::Rune | Typ::Float(_)
				) =>
			{
				int = Expr::Int(*c as i128);
				&int
			}
			e => e,
		};
		let v = match (inner, target) {
			(Expr::Int(n), Typ::Int(_) | Typ::UInt(_) | Typ::ISize | Typ::USize | Typ::Rune) => {
				let wide = matches!(target, Typ::Int(128) | Typ::UInt(128));
				// narrower targets check the 64-bit word
				let (lit, n) = match int_word(*n) {
					Some(word) if !wide => (*n, word.wrapping_mul(sign).into()),
					_ => (*n, n.wrapping_mul(sign.into())),
				};
				let fits = match target {
					Typ::UInt(128) => !neg || lit == 0,
					Typ::Int(128) => lit >= 0 || neg && lit == i128::MIN,
					_ if int_word(lit).is_none() => false,
					Typ::UInt(64) => !neg || n >= 0,
					Typ::USize => n >= 0,
					Typ::Rune => u32::try_from(n).ok().and_then(char::from_u32).is_some(),
					_ => target.int_bounds().is_none_or(|(lo, hi)| (lo..=hi).contains(&n)),
				};
				if !fits {
					return Err(oob(n));
				}
				self.int_const(cl_type(target, self.int), n)
			}
			(Expr::Int(n), Typ::Float(w)) => self.float_lit(*n as f64 * sign as f64, *w, value.1)?,
			(Expr::Float(x), Typ::Float(w)) => self.float_lit(x * sign as f64, *w, value.1)?,
			(Expr::Atom(name), Typ::Enum(typ)) => self.construct_variant(typ, name, &[], value.1)?.0,
			(Expr::EnumShorthand { variant, args }, Typ::Enum(typ)) => {
				self.construct_variant(typ, variant, args, value.1)?.0
			}
			(Expr::String(s), Typ::CStr) => {
				let sym = self.fresh_cstr(s);
				self.data_addr(&sym)
			}
			(Expr::Atom(name), Typ::Sum(..)) => {
				let variants = self.variants_of(target);
				let Some(v) = variants.iter().find(|v| &v.name == name && v.payload.is_empty()) else {
					return fail(
						format!("`{target}` has no atom `:{name}`"),
						value.1,
						"not a member of this sum type",
					);
				};
				self.make_enum(&variants, v.disc, &[])
			}
			_ => return Ok(None),
		};
		Ok(Some(v))
	}

	// The variant table of a named enum.
	pub(super) fn enum_variants(&self, name: &str) -> Vec<VariantInfo> {
		self.types.enums.borrow().get(name).cloned().unwrap_or_default()
	}

	// See through `^T` and variant refinements.
	pub(super) fn peeled(&self, typ: &Typ) -> Typ {
		match peel(typ) {
			Typ::Annotated(a, t) if a == &[role::UNOWNED] => self.peeled(t),
			t if let Some((_, base)) = t.variant() => base.clone(),
			t => self.types.full(t),
		}
	}

	// The payload fields of a refined variant.
	pub(super) fn variant_fields(&self, typ: &Typ) -> Option<Vec<(Option<String>, Typ)>> {
		let (variant, base) = typ.variant()?;
		let v = (self.variants_of(base).into_iter())
			.find(|v| v.name == variant)
			.expect("resolved");
		Some(v.fields())
	}

	// What a `^T` points at.
	pub(super) fn pointee(&self, typ: &Typ, span: Span) -> Result<Typ, Diagnostic> {
		match typ {
			Typ::Annotated(a, t) if a == &[role::UNOWNED] => self.pointee(t, span),
			Typ::Ref(_) => Ok(self.peeled(typ)),
			_ => fail(
				format!("cannot deref {typ}, it is not a pointer"),
				span,
				"not a pointer",
			),
		}
	}

	// Read through `^T`, loading a non-struct payload from its slot.
	pub(super) fn deref(&mut self, val: Value, typ: &Typ) -> TypedVal {
		match (typ, self.peeled(typ)) {
			(Typ::Annotated(a, _), t @ Typ::FixedArray(..)) if a == &[role::UNOWNED] => (val, t),
			(Typ::Annotated(a, t), _) if a == &[role::UNOWNED] => self.deref(val, t),
			(Typ::Ref(_), t) if t.slots().is_none() => (self.ld_typ(val, 0, &t), t),
			(_, t) => (val, t),
		}
	}

	// Variant table for any type that carries variants.
	pub(super) fn variants_of(&self, typ: &Typ) -> Vec<VariantInfo> {
		match typ {
			Typ::Enum(name) => self.enum_variants(name),
			Typ::Sum(name, _) if !name.is_empty() => self.types.named_sum(name, Span::default()).unwrap_or_default(),
			Typ::Sum(_, variants) => variants.clone(),
			_ => Vec::new(),
		}
	}

	// Pick the (first) sum member that matches the hint, looking through `?`/`!`.
	pub(super) fn through_sum(&self, hint: Option<&Typ>, pick: impl Fn(&Typ) -> bool) -> Option<Typ> {
		if let Some(inner) = hint.and_then(|t| self.types.happy(t)) {
			return self.through_sum(Some(&inner), pick);
		}
		let Some(sum @ Typ::Sum(..)) = hint else {
			return hint.cloned();
		};
		let hits: Vec<_> = self
			.variants_of(sum)
			.into_iter()
			.filter(|v| v.payload.first().is_some_and(&pick))
			.collect();
		let [v] = &hits[..] else { return None };
		Some(v.payload[0].clone())
	}

	// Get an enum value from a given index.
	pub(super) fn enum_from_index(&mut self, typ: Typ, args: &[Spanned<Expr>]) -> Result<TypedVal, Diagnostic> {
		let index = self.check_typed(&args[0], &Typ::Int(64), "not an int")?;
		let opt = self.types.core_enum(role::OPTION, std::slice::from_ref(&typ));
		let n = self.variants_of(&typ).len() as i64;
		let in_range = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, index, n);
		let disc = self.enum_disc(&typ, index);
		let (some, none) = (self.make_option(&opt, Some(disc)), self.make_option(&opt, None));
		Ok((self.b.ins().select(in_range, some, none), opt))
	}

	// A variant's declaration position, from its tag.
	pub(super) fn enum_index(&mut self, typ: &Typ, tag: Value) -> Value {
		let discs = self.variants_of(typ).iter().map(|v| v.disc).zip(0..).collect();
		self.remap(tag, discs)
	}

	// The tag at a declaration position.
	pub(super) fn enum_disc(&mut self, typ: &Typ, ord: Value) -> Value {
		let ords = (0..).zip(self.variants_of(typ).iter().map(|v| v.disc)).collect();
		self.remap(ord, ords)
	}

	// Map `val` through `pairs`, as an add when they're evenly offset.
	fn remap(&mut self, val: Value, pairs: Vec<(i64, i64)>) -> Value {
		let offset = pairs.first().map_or(0, |(from, to)| to - from);
		if pairs.iter().all(|(from, to)| to - from == offset) {
			return if offset == 0 {
				val
			} else {
				self.b.ins().iadd_imm_s(val, offset)
			};
		}
		let mut out = self.b.ins().iconst(self.int, 0);
		for (from, to) in pairs {
			let (hit, to) = (
				self.b.ins().icmp_imm_s(IntCC::Equal, val, from),
				self.b.ins().iconst(self.int, to),
			);
			out = self.b.ins().select(hit, to, out);
		}
		out
	}

	// An enum-indexed array's slot for `index`.
	pub(super) fn key_slot(&mut self, index: &Spanned<Expr>, key: &Typ) -> Result<Value, Diagnostic> {
		let tag = self.check_typed(index, key, "not a key")?;
		let tag = self.intcast(tag, self.int, true);
		Ok(self.enum_index(key, tag))
	}

	// The tag of an enum value.
	pub(super) fn enum_tag(&mut self, typ: &Typ, val: Value) -> Value {
		if *typ == Typ::Any {
			self.ld_word(val, 0)
		} else if *typ == Typ::TypeId {
			val
		} else if let Some((_, opt)) = self.trailing(typ) {
			let slot = self.ld_typ(val, self.flag_off(typ), opt);
			self.enum_tag(opt, slot)
		} else if let Some(none) = self.types.opt_niche(typ) {
			let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, val, none);
			self.b.ins().uextend(self.int, nz)
		} else if enum_boxed(&self.variants_of(typ)) {
			self.ld_word(val, 0)
		} else {
			val
		}
	}

	// Register a type for `any` dispatch.
	pub(super) fn typeid_of(&mut self, t: &Typ) -> Value {
		if !self.out.any_types.iter().any(|a| typeid(a) == typeid(t)) {
			self.out.any_types.push(t.clone());
		}
		self.b.ins().iconst(self.int, typeid(t))
	}

	// Lower a type's id.
	pub(super) fn type_val(&mut self, te: &TypeExpr, span: Span) -> Result<Value, Diagnostic> {
		let (elem, len) = match te {
			TypeExpr::Value(call) if self.comptime => return self.check_typed(call, &Typ::TypeId, "not a type"),
			TypeExpr::FixedArray(elem, len) if self.comptime => {
				(elem, self.check_typed(len, &Typ::Int(64), "not an int")?)
			}
			TypeExpr::Array(elem) if self.comptime => (elem, self.b.ins().iconst(self.int, -1)),
			te => return Ok(self.typeid_of(&self.types.resolve(te, span)?)),
		};
		let elem = self.type_val(elem, span)?;
		Ok(self
			.extern_call(comp::RT_COMP_ARRAY, &[len, elem], Some(self.int))
			.expect("returns an id"))
	}

	// The static type of `e`, lowered into a dead block so it never runs.
	pub(super) fn type_of(&mut self, e: &Spanned<Expr>) -> Result<Typ, Diagnostic> {
		self.dead_typ(|s| s.expr(e))
	}

	// The static type of what `lower` yields, lowered into a dead block.
	pub(super) fn dead_typ(
		&mut self,
		lower: impl FnOnce(&mut Self) -> Result<TypedVal, Diagnostic>,
	) -> Result<Typ, Diagnostic> {
		let (dead, cont, scopes) = (self.b.create_block(), self.b.create_block(), self.scopes.clone());
		self.b.ins().jump(cont, &[]);
		self.b.seal_block(dead);
		self.b.switch_to_block(dead);

		let typed = self.scoped(|s| lower(s).map(Some));
		self.scopes = scopes;
		self.b.ins().trap(TrapCode::HEAP_OUT_OF_BOUNDS);
		self.b.seal_block(cont);
		self.b.switch_to_block(cont);
		Ok(typed?.expect("an expr yields a value").1)
	}

	// Resolve a local annotation.
	pub(super) fn resolve_local(&mut self, te: &TypeExpr, span: Span) -> Result<Typ, Diagnostic> {
		let (mut te, mut exprs, mut of) = (te.clone(), vec![], self.types.type_params.clone());
		te.walk_mut(&mut |t| {
			if let TypeExpr::Infer(e) = t {
				exprs.push((**e).clone());
				*t = TypeExpr::Name(format!("$type{}", exprs.len()));
			}
		});
		for (i, e) in exprs.iter().enumerate() {
			of.insert(format!("$type{}", i + 1), self.type_of(e)?);
		}
		self.types.with_type_params(&of).resolve(&te, span)
	}

	// Build an Option value.
	pub(super) fn make_option(&mut self, typ: &Typ, some: Option<Value>) -> Value {
		if let Some(none) = self.types.opt_niche(typ)
			&& !self.needs_release(typ)
		{
			return some.unwrap_or_else(|| self.b.ins().iconst(self.int, none));
		}
		let variants = self.variants_of(typ);
		self.make_variant(typ, &variants, some.is_some() as i64, some.as_slice())
	}

	// Build a named enum's variant, with a niche Option as its bare word.
	fn make_variant(&mut self, typ: &Typ, variants: &[VariantInfo], disc: i64, fields: &[Value]) -> Value {
		let val = match (self.types.opt_niche(typ), fields) {
			(Some(_), [some]) => self.copy_in(*some, &variants[1].payload[0]),
			(Some(none), _) => self.b.ins().iconst(self.int, none),
			_ => self.make_enum(variants, disc, fields),
		};
		self.temp(val, typ);
		val
	}

	// A payload slot of a variant.
	pub(super) fn opt_payload(&mut self, val: Value, typ: &Typ, inner: &Typ, off: i32) -> Value {
		if self.types.opt_niche(typ).is_some() {
			val
		} else {
			self.ld_typ(val, off, inner)
		}
	}

	// A partial pack's leading slot count and trailing `?E` or `bool`.
	pub(super) fn trailing<'t>(&self, typ: &'t Typ) -> Option<(usize, &'t Typ)> {
		let Typ::Tuple(fields) = typ else { return None };
		let [_, .., (name, last)] = &fields[..] else {
			return None;
		};
		if name.as_deref() == Some(role::PACK_OK) {
			return Some((fields.len() - 1, &Typ::Bool));
		}
		let err = self.types.option_inner(last)?;
		let pack = name.as_deref() == Some(role::PACK_ERR);
		(pack || err == Typ::Error || self.open_error(&err)).then_some((fields.len() - 1, last))
	}

	// A pack's unset flag word.
	pub(super) fn pack_none(&self, pack: &Typ) -> i64 {
		self.trailing(pack)
			.and_then(|(_, slot)| self.types.opt_niche(slot))
			.unwrap_or(0)
	}

	// A pack's trailing flag offset.
	pub(super) fn flag_off(&self, pack: &Typ) -> i32 {
		self.types.layout(pack).map_or(0, |layout| layout.size as i32 - 8)
	}

	// A spread pack as the (payload, flag) pair two names bind.
	pub(super) fn regroup(&mut self, val: Value, typ: Typ, span: Span) -> Result<TypedVal, Diagnostic> {
		Ok(match (&typ, self.trailing(&typ)) {
			(Typ::Tuple(fields), Some((lead @ 2.., _))) if self.types.pack_ret(&typ).is_some() => {
				let flag = self.ld_typ(val, lead as i32 * 8, &fields[lead].1);
				let pair = vec![(None, lead_typ(&fields[..lead])), fields[lead].clone()];
				(self.frame_slots(&[val, flag]), Typ::Tuple(pair))
			}
			(Typ::Tuple(fields), Some((1, _))) if fields[0].1.by_pointer() && self.types.pack_ret(&typ).is_some() => {
				let payload = self.ld_word(val, 0);
				let unset = self.b.ins().icmp_imm_s(IntCC::Equal, payload, 0);
				self.when(unset, |s| {
					let zero = s.zero_or_err(&fields[0].1, span)?;
					s.st(val, 0, zero);
					Ok::<_, Diagnostic>(())
				})?;
				(val, typ)
			}
			_ => (val, typ),
		})
	}

	// The happy payload, a pack's leading slots viewed in place.
	pub(super) fn flow_payload(&mut self, val: Value, typ: &Typ, inner: &Typ) -> Value {
		match self.trailing(typ) {
			Some((1, _)) => self.ld_typ(val, 0, inner),
			Some(_) => val,
			None if *typ == Typ::Bool => val,
			None => self.opt_payload(val, typ, inner, 8),
		}
	}

	// The error of a `!T` or partial pack.
	pub(super) fn flow_err(&mut self, val: Value, typ: &Typ, err: &Typ) -> Value {
		let Some((_, opt)) = self.trailing(typ) else {
			return self.ld_typ(val, 8, err);
		};
		let slot = self.ld_typ(val, self.flag_off(typ), opt);
		self.opt_payload(slot, opt, err, 8)
	}

	// Build a variant value.
	// A bare discriminant for fieldless enums, and a heap where that's not possible.
	pub(super) fn make_enum(&mut self, variants: &[VariantInfo], disc: i64, fields: &[Value]) -> Value {
		let slots = enum_slots(variants);
		if slots == 1 {
			return self.b.ins().iconst(self.int, disc);
		}

		let ptr = self.call_alloc(slots);
		let tag = self.b.ins().iconst(self.int, disc);
		let payload = variants.iter().find(|v| v.disc == disc).map_or(&[][..], |v| &v.payload);

		let mut words = vec![tag];
		for (i, fv) in fields.iter().enumerate() {
			words.push(payload.get(i).map_or(*fv, |t| self.copy_in(*fv, t)));
		}

		self.store_slots(ptr, &words);
		ptr
	}

	// A match pattern's discriminant and payload binds.
	pub(super) fn enum_pattern(&self, pat: &Spanned<Expr>, typ: &Typ) -> Result<(i64, Vec<Bind>), Diagnostic> {
		let bad = |msg| fail(msg, pat.1, "bad pattern");
		if let Expr::Is { typ: te, .. } = &pat.0 {
			let variant = match te {
				TypeExpr::Name(name) => name.strip_prefix('.'),
				TypeExpr::AtomSum([atom]) => Some(atom.as_str()),
				_ => None,
			};

			if let Some(variant) = variant {
				return self.enum_pattern(&(Expr::Atom(variant.into()), pat.1), typ);
			}
			if *typ == Typ::Any {
				return Ok((typeid(&self.types.resolve(te, pat.1)?), vec![]));
			}

			let (variants, disp) = (self.variants_of(typ), self.sum_display(te, pat.1)?);
			return match variants.iter().find(|x| x.name == disp) {
				Some(x) => Ok((x.disc, vec![])),
				// `C.red` parses as a type path, retry it as the arm pattern
				None if let TypeExpr::Name(name) = te
					&& let Some((head, field)) = name.rsplit_once('.') =>
				{
					let tuple = Box::new((Expr::Ident(head.into()), pat.1));
					self.enum_pattern(&(Expr::Field { tuple, field: field.into() }, pat.1), typ)
				}
				None => bad(format!("`{typ}` has no variant `{disp}`")).map_err(|d| match self.fallible_split(typ) {
					Some(_) => d.with_note("bind it to unwrap: `if v := o { .. }`"),
					None => d,
				}),
			};
		}

		// a bare name on an Option/Result binds the happy payload
		if let Expr::Ident(name) = &pat.0
			&& name != "_"
			&& let Some(happy) = self.fallible_split(typ).map(|(_, e)| if e.is_some() { "ok" } else { "some" })
			&& let Some(v) = self
				.variants_of(typ)
				.into_iter()
				.find(|v| v.name == happy && v.payload.len() == 1)
		{
			return Ok((v.disc, vec![(name.clone(), v.payload[0].clone(), 8)]));
		}

		// support `with Enum`
		let through = self.through_with(pat)?;
		let pat = through.as_ref().unwrap_or(pat);

		let (variant, args): (&str, &[Spanned<Expr>]) = match &pat.0 {
			Expr::EnumShorthand { variant, args } => (variant, args),
			Expr::Atom(v) => (v, &[]),
			Expr::Field { tuple: (Expr::Ident(_), _), field } => (field, &[]),
			_ => return bad(format!("`{typ}` is matched by its variants")),
		};

		let variants = self.variants_of(typ);
		let Some(v) = variants.iter().find(|v| v.name == variant) else {
			return bad(format!("`{typ}` has no variant `{variant}`"));
		};

		let fields = self.types.payload(v.fields());
		let binds = if let [(Expr::Record(entries), _)] = args {
			let mut binds = Vec::with_capacity(entries.len());
			for (k, val) in entries {
				let (Expr::Ident(field), Expr::Ident(local)) = (&k.0, &val.0) else {
					return bad("field patterns bind names".into());
				};
				let Some(idx) = v.names.iter().position(|n| n == field) else {
					return bad(format!("`{variant}` has no field `{field}`"));
				};
				binds.push((local.clone(), fields[idx].typ.clone(), fields[idx].off));
			}
			binds
		} else {
			field_binds(args.iter().zip(&fields).map(|(e, at)| ((e, &at.typ), at.off)))?
		};
		Ok((v.disc, binds))
	}

	// The display name a type pattern refers to.
	// ex: `string` -> `str`.
	pub(super) fn sum_display(&self, te: &TypeExpr, span: Span) -> Result<String, Diagnostic> {
		match (self.types.resolve(te, span), te) {
			(Ok(t), _) => Ok(t.to_string()),
			(Err(_), TypeExpr::Name(n)) => Ok(n.clone()),
			(Err(e), _) => Err(e),
		}
	}

	pub(super) fn make_range(
		&mut self,
		(start, elem): TypedVal,
		end: Option<Value>,
		(step, step_typ): TypedVal,
		inclusive: bool,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		// a struct bound is boxed in its slot
		let [start, step] = [(start, &elem), (step, &step_typ)].map(|(val, typ)| self.copy_in(val, typ));
		let end = end.map(|end| self.copy_in(end, &elem));

		let name = role::SPAN.path();
		let def = &self.types.generics.structs[name];
		let opt = self.types.core_enum(role::OPTION, std::slice::from_ref(&elem));
		let subst = def.type_params.iter().map(|p| p.name.clone()).zip([elem, step_typ]).collect();
		let typ = self.types.instantiate(name, def, &subst, span)?;
		let ptr = self.struct_slot(&typ, &[true; 4])?;
		let tag = self.b.ins().iconst(self.int, end.is_some() as i64);
		let inclusive = self.b.ins().iconst(types::I64, inclusive as i64);

		let slots = match self.types.opt_niche(&opt) {
			Some(_) => vec![start, self.make_option(&opt, end), step, inclusive],
			None => vec![start, tag, end.unwrap_or(tag), step, inclusive],
		};

		self.store_slots(ptr, &slots);
		self.temp(ptr, &typ);
		Ok((ptr, typ))
	}

	// (start, end, step, open)
	pub(super) fn range_parts(&mut self, range: Value) -> (Value, Value, Value, Value) {
		let start = self.ld_typ(range, 0, &Typ::Int(64));
		let opt = self.b.ins().iadd_imm_s(range, 8);
		let step = self.ld_typ(range, 24, &Typ::Int(64));
		let opt_typ = self.types.core_enum(role::OPTION, &[Typ::Int(64)]);
		let tag = self.enum_tag(&opt_typ, opt);
		let open = self.b.ins().icmp_imm_s(IntCC::Equal, tag, 0);
		let end = self.opt_payload(opt, &opt_typ, &Typ::Int(64), 8);
		(start, end, step, open)
	}

	// Make a number, rune or enum the span below it from its zero.
	pub(super) fn span_of(&mut self, (val, typ): TypedVal, span: Span) -> Result<TypedVal, Diagnostic> {
		let whole = matches!(
			typ,
			Typ::Tuple(_) | Typ::Struct(..) | Typ::Array(_) | Typ::FixedArray(..)
		);
		if whole || self.resolve_method(&typ, "collect").is_some() {
			return Ok((val, typ));
		}
		if !self.spans(&typ) {
			return fail(format!("cannot spread {typ}"), span, "has no elements");
		}

		let (zero, step) = (self.zero(&typ), self.unit_step(&typ, span)?);
		self.make_range((zero, typ), Some(val), step, false, span)
	}

	// Whether `elem` bounds a span.
	fn spans(&self, elem: &Typ) -> bool {
		*elem == Typ::Rune || self.types.plain_enum(elem) || self.claims(elem, role::NUMBER.path())
	}

	// Make the span of every `elem`, `T.min..=T.max`, widened to an int that holds it.
	pub(super) fn type_span(&mut self, elem: &Typ, holder: Option<&Typ>, span: Span) -> Result<TypedVal, Diagnostic> {
		let discs = (self.types.plain_enum(elem).then(|| self.variants_of(elem)))
			.and_then(|vs| Some((vs.first()?.disc.into(), vs.last()?.disc.into())));
		let bounds = elem.int_bounds().or((*elem == Typ::Rune).then_some((0, 0x10FFFF))).or(discs);
		let Some((min, max)) = bounds else {
			return fail(format!("cannot spread {elem}"), span, "has no span of its own");
		};

		let fits = |to: &&Typ| (elem.int_bounds().and(to.int_bounds())).is_some_and(|(lo, hi)| lo <= min && max <= hi);
		let elem = holder.filter(fits).unwrap_or(elem);
		let ty = cl_type(elem, self.int);
		let (lo, hi) = (self.int_const(ty, min), self.int_const(ty, max));
		let step = self.unit_step(elem, span)?;
		self.make_range((lo, elem.clone()), Some(hi), step, true, span)
	}

	// Get the element type of a `Span[T]` or int array slot.
	pub(super) fn span_elem(&self, hint: Option<&Typ>) -> Option<Typ> {
		match hint? {
			Typ::Array(elem) if elem.int_bounds().is_some() => Some(*elem.clone()),
			Typ::Struct(name, _) => {
				name.strip_prefix(role::SPAN.path())?.starts_with('[').then_some(())?;
				self.types.generics.instance_args(name)?.into_iter().next()
			}
			_ => None,
		}
	}

	// Get the default step of a span of `elem`, zero for a continuous one.
	fn unit_step(&mut self, elem: &Typ, span: Span) -> Result<TypedVal, Diagnostic> {
		if !self.spans(elem) {
			return Ok((self.zero(elem), elem.step()));
		}
		self.check_expr(&(Expr::Int(!matches!(elem, Typ::Float(_)) as i128), span), &elem.step())
	}

	// Lower a span literal.
	pub(super) fn range_value(
		&mut self,
		(start, end, inclusive): Bounds,
		elem: Option<&Typ>,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let every = match (start, end, inclusive) {
			(None, None, _) => elem.cloned(),
			(None, Some(end), false) => self.named_type(end),
			_ => None,
		};

		if let Some(every) = every {
			return self.type_span(&every, elem, span);
		}
		if let Some((Expr::Range { start: b, end: None, .. }, _)) = end {
			let start = start.cloned().map(Box::new);
			let stepped = Expr::Range { start, end: b.clone(), inclusive: false };
			return self.range_value((Some(&(stepped, span)), None, false), elem, span);
		}

		let (start, second) = match start.and_then(|start| Some((start.0.bounds()?, start.1))) {
			Some(((first, Some(second), inner), at)) => {
				let bad = |msg: &str, label: &str| Diagnostic::new(msg, at.into_range()).with_label(label);
				if inner {
					return Err(bad("`..=` goes on the last operator only", "not this one"));
				}
				if first.is_some_and(|first| matches!(first.0, Expr::Range { .. })) {
					return Err(bad("a range takes one step", "`a..step..b` is as deep as this nests"));
				}
				let from = first.map_or(Some(&0), |first| match &first.0 {
					Expr::Int(from) => Some(from),
					_ => None,
				});
				if matches!(&second.0, Expr::Int(next) if from == Some(next)) {
					return Err(bad("a range step of 0 never advances", "same as the first value"));
				}
				(first, Some(second))
			}
			_ => (start, None),
		};

		let hint = elem.filter(|_| [start, end].into_iter().flatten().all(|bound| bound.0.anon()));
		let (lhs, rhs) = match (start, end) {
			(Some(start), Some(end)) if hint.is_none() => {
				let (lhs, rhs) = self.operands(start, end, |_, lt| lt.clone())?;
				(Some(lhs), Some(rhs))
			}
			_ => {
				let [lhs, rhs] = [start, end].map(|bound| bound.map(|bound| self.lower(bound, hint)).transpose());
				(lhs?, rhs?)
			}
		};

		let start_val = lhs.unwrap_or_else(|| {
			let typ = rhs.as_ref().map(|rhs| &rhs.1).or(hint).cloned().unwrap_or(Typ::Int(64));
			(self.zero(&typ), typ)
		});
		if let Some((_, rt)) = &rhs
			&& *rt != start_val.1
		{
			let msg = format!("span bounds must share a type, got {} and {rt}", start_val.1);
			return fail(msg, end.map_or(span, |end| end.1), "not the start's type");
		}

		let end = rhs.map(|(val, _)| val);
		let elem = &start_val.1;
		if !self.spans(elem) && !self.claims(elem, role::PARTIAL_CMP.path()) {
			return fail(
				format!("cannot make a span of {elem}"),
				span,
				"bounds claim `PartialCmp`",
			);
		}
		let step = match second {
			Some(second) if self.types.plain_enum(elem) => {
				let next = self.check_expr(second, elem)?;
				let (to, from) = (self.enum_index(elem, next.0), self.enum_index(elem, start_val.0));
				(self.b.ins().isub(to, from), Typ::Int(64))
			}
			Some(second) => {
				let next = self.check_expr(second, elem)?;
				self.arith(BinOp::Sub, next, start_val.clone(), second, span)?
			}
			None => self.unit_step(elem, span)?,
		};
		self.make_range(start_val, end, step, inclusive, span)
	}

	// Build the variant named by an `Enum.variant`.
	pub(super) fn path_variant<Args: AsRef<[Spanned<Expr>]>>(
		&mut self,
		path: &TypeExpr,
		args: impl FnOnce() -> Args,
		hint: Option<&Typ>,
		span: Span,
	) -> Option<Result<TypedVal, Diagnostic>> {
		let (TypeExpr::Name(name) | TypeExpr::Generic(name, _)) = path else {
			return None;
		};

		let (head, variant) = name.rsplit_once('.')?;
		let head = match path {
			TypeExpr::Generic(_, given) if !given.is_empty() => {
				Expr::TypePat(TypeExpr::Generic(head.into(), given.clone()))
			}
			_ => Expr::Ident(head.into()),
		};

		let head = (head, span);
		if let Some(instance) = self.enum_instance(&head)
			&& self.enum_variants(&instance).iter().any(|v| v.name == variant)
		{
			return Some(self.construct_variant(&instance, variant, args().as_ref(), span));
		}

		let (name, def) = self.generic_variant(&head, variant)?;
		Some(self.infer_variant(&name, &def, variant, args().as_ref(), hint, span))
	}

	// The enum instance named by a generic enum or type param.
	pub(super) fn enum_instance(&self, head: &Spanned<Expr>) -> Option<String> {
		match self.types.resolve(&self.type_expr(head)?, head.1).ok()? {
			Typ::Enum(instance) => Some(instance),
			_ => None,
		}
	}

	// Whether a fill shadows a same-named variant.
	pub(super) fn generic_variant(&self, head: &Spanned<Expr>, variant: &str) -> Option<(String, GenericEnumDef)> {
		let Expr::Ident(n) = &head.0 else { return None };
		if self.vars.contains_key(n) {
			return None;
		}
		let q = self.qualify(n).to_string();
		let d = self.types.generics.enums.get(&q)?;
		(d.variants.iter().any(|v| v.name == variant) && !self.has_fill(&q, variant)).then(|| (q, d.clone()))
	}
	pub(super) fn has_fill(&self, name: &str, method: &str) -> bool {
		let base = rc::base_name(name);
		let k = format!("{base}.{method}");
		let receives = |te: &TypeExpr| matches!(te, TypeExpr::Name(n) | TypeExpr::Generic(n, _) if n == base);
		self.funcs
			.get(&k)
			.is_some_and(|f| f.params.first().is_none_or(|p| p.typ.key() != base))
			|| self
				.world
				.generic_fns
				.get(&k)
				.is_some_and(|d| d.params.first().is_none_or(|p| !receives(&p.typ)))
	}

	// Build generic enum.
	pub(super) fn infer_variant(
		&mut self,
		name: &str,
		def: &GenericEnumDef,
		variant: &str,
		args: &[Spanned<Expr>],
		hint: Option<&Typ>,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let declared = def.variants.iter().find(|v| v.name == variant).unwrap();
		let payload = &declared.payload;
		let names: Vec<&str> = declared.names.iter().map(String::as_str).collect();
		let named = arg_slots(&format!("{name}.{variant}"), &names, args, false)?;
		let slots = named.unwrap_or_else(|| args.iter().map(Some).collect());
		let mut infer = Infer::new(&def.type_params, self.types.generics);

		if let Some(Typ::Enum(instance)) = hint
			&& rc::base_name(instance) == name
			&& let Some(found) = self.types.generics.instance_args(instance)
		{
			infer.subst.extend(def.type_params.iter().map(|p| p.name.clone()).zip(found));
		}

		let mut fields = vec![None; slots.len()];
		for ((arg, (declared, _)), field) in slots.iter().zip(payload).zip(&mut fields) {
			let Some(arg) = arg else { continue };

			// params that are already pinned
			let (val, typ) = match self.types.with_type_params(&infer.subst).resolve(declared, arg.1) {
				Ok(want) => self.check_expr(arg, &want)?,
				Err(_) => self.expr(arg)?,
			};

			infer.bind(declared, &typ, arg.1)?;
			self.move_resource(arg, &typ)?;
			*field = Some(val);
		}

		if slots.len() != payload.len() || infer.missing().is_some() {
			let msg = format!("cannot infer `{name}`'s type arguments from `.{variant}`");
			return fail(msg, span, format!("write them: `{name}[…]`"));
		}

		let typ = self.types.instantiate_enum(name, def, &infer.subst, span)?;
		let Typ::Enum(instance) = &typ else {
			unreachable!("enums instantiate to enums")
		};

		let variants = self.enum_variants(instance);
		let info = variants.iter().find(|v| v.name == variant).expect("declared above");
		let zeroed = (fields.into_iter().zip(&info.payload)).map(|(val, t)| val.unwrap_or_else(|| self.zero(t)));
		let fields: Vec<_> = zeroed.collect();
		Ok((self.make_variant(&typ, &variants, info.disc, &fields), typ))
	}

	// Make and check enum variant.
	pub(super) fn construct_variant(
		&mut self,
		name: &str,
		variant: &str,
		args: &[Spanned<Expr>],
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let variants = self.enum_variants(name);
		let v = variants
			.iter()
			.find(|v| v.name == variant)
			.ok_or_else(|| unknown_member(format!("enum `{name}`"), "variant", variant, span))?;
		let (disc, payload, names) = (v.disc, v.payload.clone(), v.names.clone());
		let fields = if let [(Expr::Record(entries), _)] = args {
			if names.is_empty() {
				let msg = format!("`{name}.{variant}` takes positional fields");
				return fail(msg, span, "use `.( … )`");
			}
			let mut fields: Vec<Value> = payload.iter().map(|t| self.zero(t)).collect();
			for (k, val) in entries {
				let idx = record_slot(k, &format!("{name}.{variant}"), names.iter().map(String::as_str))?;
				fields[idx] = self.check_typed(val, &payload[idx], "type mismatch")?;
				self.move_resource(val, &payload[idx])?;
			}
			fields
		} else {
			if args.len() != payload.len() {
				let msg = format!(
					"`{name}.{variant}` takes {} field(s), got {}",
					payload.len(),
					args.len()
				);
				return fail(msg, span, "wrong number of fields");
			}
			let mut fields = Vec::with_capacity(args.len());
			for (arg, ft) in args.iter().zip(&payload) {
				fields.push(self.check_typed(arg, ft, "type mismatch")?);
				self.move_resource(arg, ft)?;
			}
			fields
		};
		let typ = Typ::Enum(name.to_string());
		Ok((self.make_variant(&typ, &variants, disc, &fields), typ))
	}

	// Tuple struct constructor.
	pub(super) fn construct_tuple_struct(
		&mut self,
		typ: Typ,
		args: &[Spanned<Expr>],
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let Typ::TupleStruct(name, fields) = typ.clone() else {
			unreachable!("caller checked the alias");
		};
		let mut slots: Vec<Option<&Spanned<Expr>>> = vec![None; fields.len()];
		if let [(Expr::Record(entries), _)] = args
			&& fields.iter().any(|(n, _)| n.is_some())
		{
			for (k, val) in entries {
				let idx = record_slot(k, &name, fields.iter().map(|(n, _)| n.as_deref().unwrap_or_default()))?;
				slots[idx] = Some(val);
			}
		} else if args.len() == fields.len() {
			slots = args.iter().map(Some).collect();
		} else {
			let msg = format!("`{name}` takes {} field(s), got {}", fields.len(), args.len());
			return fail(msg, span, "wrong number of fields");
		}
		let mut vals = Vec::with_capacity(fields.len());
		for ((_, ft), slot) in fields.iter().zip(&slots) {
			vals.push(match *slot {
				Some(arg) => self.check_typed(arg, ft, "type mismatch")?,
				None => self.zero_or_err(ft, span)?,
			});
		}
		if let [v] = vals[..] {
			return Ok((v, typ));
		}
		Ok((self.frame_slots(&vals), typ))
	}

	// An expr checked against an expected type.
	pub(super) fn check_typed(&mut self, arg: &Spanned<Expr>, ft: &Typ, label: &str) -> Result<Value, Diagnostic> {
		let (fv, at) = self.check_expr(arg, ft)?;
		if at != *ft {
			let msg = format!("expected {ft}, got {at}");
			return fail(msg, arg.1, label);
		}
		Ok(fv)
	}

	// How a value coerced to `target` outlives this function.
	// Either returned or bound to a local.
	fn escape_by(&self, target: &Typ) -> Option<&'static str> {
		if self.keeping.as_ref() == Some(target) {
			return Some("kept past its scope");
		}
		let ret = self.ret.as_ref().is_some_and(|(ret, _)| ret == target);
		(ret && self.types.happy(target).is_some()).then_some("returned")
	}

	// Evaluate `value` against an expected type.
	// Coerces variant shorthands, atoms, and `none`.
	pub(super) fn check_expr(&mut self, value: &Spanned<Expr>, target: &Typ) -> Result<TypedVal, Diagnostic> {
		if let Typ::Annotated(anns, inner) = target
			&& let Typ::Fn(ps, _) = &**inner
			&& anns.iter().any(|a| a == role::C.path())
		{
			let value = match &value.0 {
				Expr::Annotated(a, v) if ann_names(self.types.scope, a) == *anns => v,
				_ => value,
			};
			let (val, vt) = self.for_c(true, |s| s.check_expr(value, inner))?;
			if vt != **inner {
				return Ok((val, vt));
			}
			check_ann_typ(self.types, anns, &vt, value.1)?;
			return Ok((self.c_addr(value, val, ps.len(), inner)?, target.clone()));
		}

		// variant constructors
		if let Some((variant, base)) = target.variant() {
			if let (Expr::StructLit { name, fields, .. }, Typ::Enum(enum_name)) = (&value.0, base)
				&& name.is_empty()
			{
				let args = record_args(fields.to_vec(), value.1);
				let (val, _) = self.construct_variant(enum_name, variant, &args, value.1)?;
				return Ok((val, target.clone()));
			}

			let (val, vt) = self.lower(value, Some(base))?;
			let built = matches!(&value.0,
				Expr::EnumShorthand { variant: v, .. }
				| Expr::StructLit { name: v, .. }
				| Expr::Cast { target: (TypeExpr::Name(v), _), .. } if v.rsplit('.').next() == Some(variant));
			return Ok((val, if built && vt == *base { target.clone() } else { vt }));
		}
		let (val, vt) = self.lower(value, Some(target))?;

		// check escaping payloads before Option/Result wraps drop closure flags
		if let Some(fate) = self.escape_by(target) {
			closure_escape(&vt, value.1.into_range(), fate)?;
		}

		if *target == Typ::Any {
			self.move_resource(value, &vt)?;
		}
		self.coerce(val, &vt, target, value.1)
	}

	// Convert an already-lowered value to the type expected, or hand it back unchanged.
	pub(super) fn coerce(&mut self, val: Value, from: &Typ, to: &Typ, span: Span) -> Result<TypedVal, Diagnostic> {
		if from == to {
			return Ok((val, from.clone()));
		}
		if self.types.pack_ret(to).is_some() {
			return self.pack_value(val, from, to, span);
		}
		if from.variant().is_some_and(|(_, base)| base == to) {
			return Ok((val, to.clone()));
		}
		if let Typ::Trait(tn) = to {
			return self.make_trait_object(val, from, tn, span);
		}
		if to.key() == role::ALLOC.path()
			&& self.world.trait_impls.contains(&(from.key(), role::ALLOCATOR.path().into()))
		{
			return Ok((self.alloc_record(val, from)?, to.clone()));
		}
		if *to == Typ::Error && self.open_error(from) {
			return Ok((self.box_error(val, from), Typ::Error));
		}
		if *to == Typ::Any {
			closure_escape(from, span.into_range(), "boxed as `any`")?;
			let id = self.typeid_of(from);
			return Ok((self.any_box(id, val, from), Typ::Any));
		}
		if let Typ::Annotated(anns, _) = from
			&& anns == &[role::UNOWNED]
		{
			return fail(
				"an unowned `ptr` cast can't become an owned `^T`",
				span,
				"no owner behind it",
			);
		}
		if let Typ::Annotated(anns, inner) = from
			&& **inner == *to
			&& ctx_mark(anns).is_none()
		{
			if anns.iter().any(|a| a == role::C.path())
				&& let Typ::Fn(ps, _) = &**inner
			{
				return match self.c_callback {
					true => Ok((val, from.clone())),
					false => self.ctx_thunk(val, from, ps.len(), CONTEXT, span),
				};
			}

			let bare = is_pure(anns) || is_isolated(anns);
			let val = if bare { val } else { self.fn_cell(val) };
			return Ok((val, to.clone()));
		}

		if let Typ::Annotated(anns, inner) = to
			&& **inner == *from
			&& is_isolated(anns)
		{
			return match from {
				Typ::Closure(..) => fail(format!("`{from}` can't cross threads"), span, "it has an environment"),
				_ => Ok((val, to.clone())),
			};
		}

		if let Typ::Annotated(anns, inner) = to
			&& **inner == *from
			&& let Some(t) = ctx_mark(anns).filter(|t| *t != "none")
			&& let Typ::Fn(ps, _) | Typ::Closure(ps, ..) = from
		{
			return self.ctx_thunk(val, from, ps.len(), t, span);
		}

		// fixed arrays widen to dynamic
		if let (Typ::FixedArray(e, n), Typ::Array(t)) = (from, to)
			&& e == t
		{
			return Ok((self.fixed_to_array(val, e, *n), to.clone()));
		}

		// supersets with different order
		if let (Typ::Sum(..), Typ::Sum(..)) = (from, to) {
			let (src, dst) = (self.variants_of(from), self.variants_of(to));
			let Some(map) = sum_remap(&src, &dst).filter(|_| enum_boxed(&src) == enum_boxed(&dst)) else {
				return Ok((val, from.clone()));
			};
			let old = self.enum_tag(from, val);
			let mut tag = self.b.ins().iconst(self.int, map[0].1);
			for &(s, d) in &map[1..] {
				let hit = self.b.ins().icmp_imm_s(IntCC::Equal, old, s);
				let dv = self.b.ins().iconst(self.int, d);
				tag = self.b.ins().select(hit, dv, tag);
			}
			if !enum_boxed(&dst) {
				return Ok((tag, to.clone()));
			}
			let slots = enum_slots(&dst);
			let ptr = self.call_alloc(slots);
			self.st(ptr, 0, tag);
			for i in 1..slots {
				let w = self.ld_word(val, (i * 8) as i32);
				self.st(ptr, (i * 8) as i32, w);
			}
			return Ok((ptr, to.clone()));
		}

		// values widens into options
		if let Some(inner) = self.types.option_inner(to)
			&& let (val, typ) = self.coerce(val, from, &inner, span)?
			&& typ == inner
		{
			return Ok((self.make_option(to, Some(val)), to.clone()));
		}

		// values and errors widen into results
		if let Some((ok, err)) = self.types.result_parts(to) {
			let (val, typ) = self.coerce(val, from, &ok, span)?;
			let (val, typ) = match typ == ok {
				true => (val, typ),
				false => self.coerce(val, &typ, &err, span)?,
			};
			let Some(disc) = [ok, err].iter().position(|t| *t == typ) else {
				return Ok((val, typ));
			};
			let val = self.make_enum(&self.variants_of(to), disc as i64, &[val]);
			self.temp(val, to);
			return Ok((val, to.clone()));
		}

		if let Typ::Sum(..) = to {
			let variants = self.variants_of(to);
			if let Some(v) = variants.iter().find(|v| v.payload == [from.clone()]) {
				return Ok((self.make_enum(&variants, v.disc, &[val]), to.clone()));
			}
		}
		if self.claims(to, "core::From")
			&& let Some(sig) = self.find_fill(&format!("{to}.from"), 0, from)
		{
			return Ok((self.emit_call(&sig, &[val]).0, to.clone()));
		}
		Ok((val, from.clone()))
	}

	// A value as the `?T` or `!T` return pack it stands for.
	fn pack_value(&mut self, val: Value, from: &Typ, pack: &Typ, span: Span) -> Result<TypedVal, Diagnostic> {
		let res = &self.types.pack_ret(pack).expect("a return pack");
		let (ok, err) = self.fallible_split(res).expect("a return pack");
		let niche = self.pack_none(pack);
		let (yes, none) = (self.b.ins().iconst(types::I8, 1), self.b.ins().iconst(self.int, niche));
		let null = self.b.ins().iconst(self.int, 0);

		let (happy, payload, failure) = if from == res {
			let tag = self.enum_tag(res, val);
			let happy = self.b.ins().icmp_imm_s(IntCC::Equal, tag, err.is_none() as i64);
			// own a moved binding's box so its payload can move out
			if self.is_affine(&ok) && !self.temps.contains_key(&val) {
				self.temp(val, res);
			}
			let payload = if ok.by_pointer() {
				null
			} else {
				self.payload_or_zero(val, res, span)?
			};
			(happy, payload, self.ld_word(val, 8))
		} else {
			match self.coerce(val, from, &ok, span)? {
				(v, t) if t == ok => (yes, v, none),
				(v, t)
					if let Some(err) = &err
						&& let (e, coerced) = self.coerce(v, &t, err, span)?
						&& coerced == *err =>
				{
					let zero = if ok.by_pointer() { null } else { self.owned_zero(&ok) };
					(self.b.ins().iconst(types::I8, 0), zero, e)
				}
				_ => return Ok((val, from.clone())),
			}
		};

		let flag = match err {
			Some(_) => {
				let slot = self.trailing(pack).expect("a return pack").1.clone();
				let flag = self.b.ins().select(happy, none, failure);
				self.copy_in(flag, &slot)
			}
			None => self.b.ins().uextend(self.int, happy),
		};

		// spread words own nothing, so no copy
		let mut slots: Vec<_> = match self.trailing(pack) {
			Some((1, _)) if ok.by_pointer() => {
				let out = self.b.declare_var(self.int);
				self.b.def_var(out, null);
				self.when(happy, |s| {
					let payload = if from == res {
						s.take_payload(val, res, &ok)
					} else {
						payload
					};
					let copy = s.copy_bind(payload, &ok);
					s.b.def_var(out, copy);
				});
				vec![self.b.use_var(out)]
			}
			Some((1, _)) => vec![self.copy_in(payload, &ok)],
			_ => {
				let payload = self.copy_bind(payload, &ok);
				(ok.slots().unwrap_or_default().iter().enumerate())
					.map(|(i, field)| self.ld_typ(payload, i as i32 * 8, field))
					.collect()
			}
		};
		slots.push(flag);

		let frame = self.frame_slots(&slots);
		self.temp(frame, pack);
		Ok((frame, pack.clone()))
	}

	// A zero value this scope owns.
	pub(super) fn owned_zero(&mut self, typ: &Typ) -> Value {
		let zero = self.zero(typ);
		self.temp(zero, typ);
		zero
	}

	// A closure on the ctx calling `val`.
	fn ctx_thunk(&mut self, val: Value, from: &Typ, arity: usize, t: &str, span: Span) -> Result<TypedVal, Diagnostic> {
		self.hidden_local("$f".into(), val, from.clone());
		self.anon_ctx = Some(t.into());
		let sig = match from {
			Typ::Annotated(_, inner) => inner,
			from => from,
		};
		Ok(self.forwarder("$f", &None, arity, sig, span)?.0)
	}

	// A fn literal of shape `sig` passing its params on to `callee`.
	fn forwarder(
		&mut self,
		callee: &str,
		captures: &Option<Vec<crate::ast::Capture>>,
		arity: usize,
		sig: &Typ,
		span: Span,
	) -> Result<(TypedVal, FuncId), Diagnostic> {
		let args = (0..arity).map(|i| (Expr::Ident(format!("${i}")), span)).collect();
		let call = Expr::Call {
			name: callee.into(),
			type_args: vec![],
			args,
		};
		self.declare_anon_fn(
			captures,
			&[],
			false,
			AnonSig::Inferred(sig.clone()),
			&[(call, span)],
			span,
		)
	}

	// The code address C calls for `value`.
	pub(super) fn c_addr(
		&mut self,
		value: &Spanned<Expr>,
		val: Value,
		arity: usize,
		sig: &Typ,
	) -> Result<Value, Diagnostic> {
		let (expr, span) = value;
		let name = match expr {
			Expr::AnonFn { .. } | Expr::Block(_) => return Ok(self.ld_word(val, 0)),
			Expr::Ident(n) if !self.vars.contains_key(n) => n,
			_ => {
				return fail(
					"a `fn` value has no C address",
					*span,
					"pass the fn by name or a literal",
				);
			}
		};
		let key = self.qualify(name).into_owned();
		if !self.out.c_shims.contains_key(&key) {
			let (_, id) = self.for_c(true, |s| s.forwarder(name, &Some(vec![]), arity, sig, *span))?;
			self.out.c_shims.insert(key.clone(), id);
		}
		let shim = self.module.declare_func_in_func(self.out.c_shims[&key], self.b.func);
		Ok(self.b.ins().func_addr(self.int, shim))
	}

	// An `Allocator` claimer as `Alloc`, on the root ctx since C calls it.
	fn alloc_record(&mut self, val: Value, typ: &Typ) -> Result<Value, Diagnostic> {
		let def = self.world.generic_fns[role::ALLOC_SHIM.path()].clone();
		let subst = HashMap::from([(def.type_params[0].name.clone(), typ.clone())]);
		let sym = mangle(role::ALLOC_SHIM.path(), &subst, &def.type_params);
		let sig = self.declare_instance(role::ALLOC_SHIM.path(), &def, subst)?;
		self.out.roots.push(sym);
		self.out.wanted.push(sig.id);
		let fref = self.module.declare_func_in_func(sig.id, self.b.func);
		let proc = self.b.ins().func_addr(self.int, fref);
		Ok(self.heap_slots(&[proc, val]))
	}

	// Box a claimer behind its vtable.
	fn make_trait_object(&mut self, val: Value, vt: &Typ, tn: &str, span: Span) -> Result<TypedVal, Diagnostic> {
		// already the right trait object, pass it through
		if matches!(vt, Typ::Trait(n) if n == tn) {
			return Ok((val, vt.clone()));
		}
		if !self.world.trait_impls.contains(&(vt.key(), tn.to_string())) && !self.claim_instance(vt, tn) {
			return fail(format!("`{vt}` doesn't implement `{tn}`"), span, "no matching impl");
		}
		self.check_cell_object(vt, tn, span)?;
		Ok((self.box_trait_object(val, vt, tn), Typ::Trait(tn.to_string())))
	}

	// Instantiate the vtable slots of a type's generic claim of a given trait, if it has one.
	fn claim_instance(&mut self, typ: &Typ, tn: &str) -> bool {
		if !tn.contains('[') || !self.claims(typ, tn) {
			return false;
		}
		let (_, def, _) = self.types.trait_instance(tn).0;
		for Func { name, .. } in trait_fns(&def.methods).filter(|f| has_slot(&def.methods, &f.name)) {
			let Some(sig) = self.resolve_method(typ, name) else {
				return false;
			};
			self.out.claim_slots.insert(format!("{}.{name}", typ.key()), sig);
		}
		true
	}

	// Reject a cell-backed object whose trait returns `Self`.
	pub(super) fn check_cell_object(&self, typ: &Typ, tn: &str, span: Span) -> Result<(), Diagnostic> {
		let (_, def, _) = self.types.trait_instance(tn).0;
		let reboxes = trait_fns(&def.methods).any(|f| matches!(&f.ret, Some((te, _)) if mentions(te, "Self")));
		if typ.slots().is_none() && reboxes {
			return fail(
				format!("a `{typ}` can't be a `{tn}` object yet"),
				span,
				"a method returns `Self`",
			);
		}
		Ok(())
	}

	// Whether `typ` claims std `Error`, boxing into the open `Error` type.
	pub(super) fn open_error(&self, typ: &Typ) -> bool {
		self.world.trait_impls.contains(&(typ.key(), role::ERROR.path().to_string()))
	}

	// Box a claimer of `Error` behind its vtable.
	pub(super) fn box_error(&mut self, val: Value, typ: &Typ) -> Value {
		self.box_trait_object(val, typ, role::ERROR.path())
	}

	// Box `val` (an instance of `typ`) behind its `typ`/`tn` vtable. The box owns a heap copy.
	pub(super) fn box_trait_object(&mut self, val: Value, typ: &Typ, tn: &str) -> Value {
		let vtable = self.vtable_addr(&typ.key(), tn);
		let mut val = self.copy_in(val, typ);
		let mut shape = typ.clone();

		// stash a value without inline slots in an rc cell
		if typ.slots().is_none() {
			val = self.box_value(val, typ);
			shape = Typ::Ref(Box::new(shape));
		}

		let desc = self.any_desc(&shape);
		let boxp = self.box_with(desc, vtable, val);
		self.temp(boxp, &Typ::Trait(tn.into()));
		boxp
	}

	// Box an owned `data` pointer behind `vtable`.
	pub(super) fn box_with(&mut self, desc: Value, vtable: Value, data: Value) -> Value {
		self.untemp(data);
		let boxp = self.rc_alloc(16, &[desc]);
		self.store_slots(boxp, &[vtable, data]);
		boxp
	}

	// The `(vtable, data)` behind a trait object box.
	pub(super) fn unbox(&mut self, boxv: Value) -> (Value, Value) {
		(self.ld_word(boxv, 0), self.ld_word(boxv, 8))
	}

	pub(super) fn float_lit(&mut self, x: f64, w: u16, span: Span) -> Result<Value, Diagnostic> {
		match w {
			16 => Ok(self.b.ins().f16const(Ieee16::with_bits(runtime::f32_to_f16(x as f32)))),
			32 => Ok(self.b.ins().f32const(x as f32)),
			64 => Ok(self.b.ins().f64const(x)),
			_ => fail(
				format!("f{w} literals aren't supported by the JIT backend yet"),
				span,
				"not yet implemented",
			),
		}
	}

	// Record literal, lowered to a map.
	pub(super) fn record_lit(
		&mut self,
		entries: &[(Spanned<Expr>, Spanned<Expr>)],
		span: Span,
		target: Option<&Typ>,
	) -> Result<TypedVal, Diagnostic> {
		let entries: Vec<_> = entries
			.iter()
			.map(|(k, v)| match &k.0 {
				Expr::Ident(n) => ((Expr::String(n.clone()), k.1), v.clone()),
				_ => (k.clone(), v.clone()),
			})
			.collect();
		self.map_lit(&entries, span, target)
	}

	pub(super) fn map_lit(
		&mut self,
		entries: &[(Spanned<Expr>, Spanned<Expr>)],
		span: Span,
		target: Option<&Typ>,
	) -> Result<TypedVal, Diagnostic> {
		if let Some(t @ Typ::FixedArray(elem, len)) = target {
			let (ptr, mut seen) = (self.zero(t), vec![false; *len]);
			for (k, v) in entries {
				let slots = (self.types.const_keys(k, Some(*len as i64))).and_then(|keys| {
					keys.map(|n| usize::try_from(n).ok().filter(|n| n < len))
						.collect::<Option<Vec<_>>>()
				});
				let Some(slots) = slots else {
					return fail(
						format!("expected an index below {len}"),
						k.1,
						"a fixed array is keyed by index",
					);
				};
				let val = self.stored(v, elem, &format!("element of {elem} array"), "an array")?;
				for slot in slots {
					if std::mem::replace(&mut seen[slot], true) {
						return fail(format!("duplicate key {slot}"), k.1, "already set");
					}
					let (val, idx) = (self.copy_in(val, elem), self.b.ins().iconst(self.int, slot as i64));
					self.store_index((ptr, t), idx, val, k.1);
				}
			}
			self.temp(ptr, t);
			return Ok((ptr, t.clone()));
		}

		if let Some(t) = target
			&& let Some((key, arr)) = t.keyed()
		{
			let (ptr, elem) = (self.zero(t), array_elem(arr));
			let given: Vec<_> = (entries.iter())
				.filter_map(|(k, _)| match &k.0 {
					Expr::EnumShorthand { variant: n, .. } | Expr::Field { field: n, .. } | Expr::Ident(n) => Some(n),
					_ => None,
				})
				.collect();
			let missing: Vec<_> = (self.variants_of(&key).into_iter())
				.filter(|v| !given.contains(&&v.name))
				.map(|v| v.name)
				.collect();

			// defaults for any missing variants
			let mut entries = entries.to_vec();
			if let Some(at) = entries.iter().position(|(k, _)| matches!(&k.0, Expr::Ident("_"))) {
				let (k, v) = entries.remove(at);
				let fill = |variant| ((Expr::EnumShorthand { variant, args: vec![] }, k.1), v.clone());
				entries.extend(missing.into_iter().map(fill));
			} else if !entries.is_empty() && !missing.is_empty() {
				let missing: Vec<_> = missing.iter().map(|n| format!("`.{n}`")).collect();
				return fail(
					format!("missing {}", missing.join(", ")),
					span,
					"or fill the rest with `_ = v`",
				);
			}

			for (k, v) in &entries {
				let idx = self.key_slot(k, &key)?;
				let val = self.stored(v, elem, &format!("element of {elem} array"), "an array")?;
				let val = self.copy_in(val, elem);
				self.store_index((ptr, arr), idx, val, k.1);
			}
			self.temp(ptr, t);
			return Ok((ptr, t.clone()));
		}
		let (key_typ, mut val_typ, mut first_bits) = match target {
			Some(Typ::Map(k, v)) => ((**k).clone(), Some((**v).clone()), None),
			_ => match entries.first() {
				Some((first_key, _)) => {
					let (kv, kt) = self.expr(first_key)?;
					let tag = self.key_tag(&kt, first_key.1)?;
					(kt, None, Some((tag, self.map_bits(kv))))
				}
				None => {
					return fail(
						"cannot infer the type of `[]` here",
						span,
						"no map type is expected in this position",
					);
				}
			},
		};
		let mut map = val_typ.as_ref().map(|v| self.call_map_new(&key_typ, v));
		for (key, value) in entries {
			let (tag, key_bits) = match first_bits.take() {
				Some(tb) => tb,
				None => self.map_key(key, &key_typ)?,
			};
			let (val, vt) = match &val_typ {
				Some(t) => (self.check_typed(value, t, "type mismatch")?, t.clone()),
				None => self.expr(value)?,
			};
			closure_escape(&vt, value.1.into_range(), "stored in a map")?;
			self.move_resource(value, &vt)?;
			let val = self.copy_in(val, &vt);
			let map = *map.get_or_insert_with(|| self.call_map_new(&key_typ, &vt));
			val_typ.get_or_insert(vt);
			let bits = self.map_bits(val);
			self.map_rt("set", map, tag, key_bits, &[bits]);
		}
		let (map, val_typ) = (map.unwrap(), val_typ.expect("target or first entry set it"));
		let typ = Typ::Map(Box::new(key_typ), Box::new(val_typ));
		self.temp(map, &typ);
		Ok((map, typ))
	}

	// Struct literal.
	// `Name {}`
	pub(super) fn struct_lit(
		&mut self,
		name: &str,
		type_args: &[Spanned<TypeExpr>],
		fields: &[(Option<String>, Spanned<Expr>)],
		span: Span,
		target: Option<&Typ>,
	) -> Result<TypedVal, Diagnostic> {
		let path = TypeExpr::Generic(name.into(), type_args.iter().map(|(t, _)| t.clone()).collect());
		if let Some(built) = self.path_variant(&path, || record_args(fields.to_vec(), span), target, span) {
			return built;
		}

		// `.{}` that doesn't fit the target goes through From claims
		let fits = |t: &Typ| match self.peeled(t) {
			Typ::Struct(_, fs) => fields.iter().flat_map(|f| &f.0).all(|k| fs.iter().any(|f| f.name == *k)),
			_ => false,
		};
		if let ("", Some(t)) = (name, target)
			&& !fits(t)
			&& let Some(sig) = self.pick_from(t, |p| matches!(p, Typ::Struct(..)), span)?
		{
			let (v, _) = self.struct_lit("", &[], fields, span, Some(access_peel(&sig.params[0].typ)))?;
			return Ok((self.emit_call(&sig, &[v]).0, t.clone()));
		}

		for (i, (fname, value)) in fields.iter().enumerate() {
			// ensure no duplicate named fields
			if let Some(fname) = fname
				&& fields[..i].iter().any(|(n, _)| n.as_ref() == Some(fname))
			{
				return fail(format!("`{fname}` is repeated"), value.1, "repeated");
			}
		}

		let mut leading_spread = match fields.first() {
			Some((_, (Expr::Spread(src), _))) => Some(self.expr(src)?),
			_ => None,
		};

		// `.{}` is the zero value of any type
		if let ("", [], Some(t)) = (name, fields, target)
			&& !matches!(t, Typ::Struct(..))
		{
			if let Typ::Ref(_) = t {
				return Err(Diagnostic::new("a reference must be initialized", span.into_range()));
			}

			let zero = self.zero_or_err(t, span)?;
			self.temp(zero, t);
			return Ok((zero, t.clone()));
		}

		let param = self.types.type_params.get(name);
		let target = param.filter(|t| matches!(t, Typ::Struct(..))).or(target);
		let target = self.through_sum(target, |t| matches!(t, Typ::Struct(..) | Typ::TupleStruct(..)));
		let target = target.as_ref();

		// `Self {}` inside a method resolves to the impl's type
		let mut name = match name {
			"" => match target {
				Some(Typ::Struct(n, _)) => n.clone(),
				Some(t @ Typ::TupleStruct(..)) => {
					return self.construct_tuple_struct(t.clone(), &record_args(fields.to_vec(), span), span);
				}
				// anonymous structs
				_ if fields.iter().all(|f| f.0.is_some()) => return self.infer_anon(fields),
				_ => match &leading_spread {
					Some((_, Typ::Struct(n, _))) => n.clone(),
					_ => {
						return fail(
							"cannot infer the struct type of `.{}` here",
							span,
							"name the literal: `Name.{ ... }`",
						);
					}
				},
			},
			"Self" => self.self_type.clone().ok_or_else(|| {
				Diagnostic::new("`Self` is only valid in an impl block", span.into_range())
					.with_label("no enclosing impl")
			})?,
			_ if let Some(Typ::Struct(n, _)) = self.types.type_params.get(name) => n.clone(),
			_ => name
				.rsplit_once('.')
				.filter(|_| !name.contains("::"))
				.and_then(|(module, typ)| self.dotted_key(module, typ))
				.unwrap_or_else(|| self.qualify(name).to_string()),
		};

		self.check_noinit(&name, span)?;

		if self.types.enums.borrow().contains_key(name.as_str()) {
			if !fields.is_empty() {
				return fail(
					format!("enum `{name}` only supports `{name}.{{}}` with no fields"),
					span,
					"not a struct",
				);
			}
			let typ = Typ::Enum(name.clone());
			return Ok((self.zero(&typ), typ));
		}

		// explicit generics
		let mut explicit = None;
		if !type_args.is_empty() {
			let args = type_args.iter().map(|t| t.0.clone()).collect();
			if let Typ::Struct(n, fs) = self.types.resolve(&TypeExpr::Generic(name.clone(), args), span)? {
				(name, explicit) = (n, Some(fs));
			}
		}

		// anonymous structs are named by their shape
		let anon = target.and_then(|t| match self.types.full(t) {
			Typ::Struct(n, fs) if n == name => Some(fs),
			_ => None,
		});
		let struct_fields = match explicit.or(anon).or_else(|| self.types.structs.get(name.as_str()).cloned()) {
			Some(fields) => fields,
			None => match self.types.generics.structs.get(name.as_str()).cloned() {
				Some(def) => match self.infer_generic(&name, &def, fields, span, target)? {
					Typ::Struct(instance, fields) => {
						name = instance;
						fields
					}
					_ => unreachable!("structs instantiate to structs"),
				},
				// aliases, tuple structs, and other types
				None => {
					let Ok(typ) = self.types.resolve(&TypeExpr::Name(name.clone()), span) else {
						return fail(format!("unknown struct `{name}`"), span, "not defined");
					};
					return self.struct_lit("", &[], fields, span, Some(&typ));
				}
			},
		};

		// fields the literal sets skip their defaults
		let spread = fields.iter().any(|(_, v)| matches!(v.0, Expr::Spread(_)));
		let set = |i: usize, f: &FieldDef| {
			(fields.iter().enumerate()).any(|(j, (n, _))| n.as_ref().map_or(j == i, |n| *n == f.name))
		};
		let given: Vec<bool> = (struct_fields.iter().enumerate()).map(|(i, f)| !spread && set(i, f)).collect();
		let styp = Typ::Struct(name.clone(), struct_fields.clone());
		let ptr = match leading_spread {
			Some(_) => self.stack_slot(self.types.layout(&styp).unwrap_or_default().size),
			None => self.struct_slot(&styp, &given)?,
		};

		let arity = |got: usize| {
			Diagnostic::new(
				format!(
					"`{name}` has {} fields but {got} values were provided",
					struct_fields.len()
				),
				span.into_range(),
			)
			.with_label("wrong number of fields")
		};
		let mut prefix = 0;
		for (i, (field_name, value)) in fields.iter().enumerate() {
			// struct update
			if let Expr::Spread(src) = &value.0 {
				if prefix > 0 {
					return fail(
						"spread requires named fields",
						span,
						"`..` cannot be mixed with positional values",
					);
				}
				let (val, typ) = match leading_spread.take() {
					Some(tv) => tv,
					None => self.expr(src)?,
				};
				if !matches!(&typ, Typ::Struct(n, _) if *n == name) {
					return fail(format!("cannot spread {typ} into `{name}`"), src.1, "type mismatch");
				}
				self.assign_slots(val, ptr, &typ, i > 0);
				continue;
			}
			let (path, idx, ftyp) = match field_name.as_deref() {
				None if i != prefix => {
					return fail(
						"positional fields go before named fields",
						value.1,
						"positional field after a named one",
					);
				}
				None if i >= struct_fields.len() => return Err(arity(fields.len())),
				None => {
					self.check_member(&name, &struct_fields[i].name, value.1)?;
					prefix += 1;
					(vec![], i, struct_fields[i].typ.clone())
				}
				Some(fname) => match self.struct_field(&name, &struct_fields, fname, value.1)? {
					(path, idx, _) if path.is_empty() && idx < prefix => {
						return fail(format!("`{fname}` was already set positionally"), value.1, "set twice");
					}
					found => found,
				},
			};
			let (base, layout) = self.follow(ptr, &styp, &path);
			let field = &layout.fields[idx];
			let val = self.check_typed(value, &ftyp, "type mismatch")?;
			closure_escape(&ftyp, value.1.into_range(), "stored in a field")?;
			self.move_resource(value, &ftyp)?;
			let val = self.copy_in(val, &ftyp);
			if self.slot_owns(&ftyp) && !(path.is_empty() && given[idx]) {
				// drop the zero/default this slot already owns
				let old = self.ld_field(base, field);
				// a resource nobody saw is freed
				match (&ftyp, self.is_resource(&ftyp)) {
					(Typ::Struct(..), true) => _ = self.rt_call("free", &[old]),
					_ => self.rc_field(base, field, false),
				}
			}
			self.st_field(base, field, val);
		}
		self.check_required(&name, &struct_fields, fields, span)?;
		self.temp(ptr, &styp);
		Ok((ptr, styp))
	}

	// A self-typed anonymous struct, named by its shape.
	fn infer_anon(&mut self, entries: &[(Option<String>, Spanned<Expr>)]) -> Result<TypedVal, Diagnostic> {
		let (mut fields, mut vals) = (Vec::new(), Vec::new());
		for (name, value) in entries {
			let (val, typ) = self.expr(value)?;
			vals.push(self.copy_in(val, &typ));
			fields.push(FieldDef {
				name: name.clone().expect("guarded by the caller"),
				typ,
				default: None,
				embedded: false,
				annotations: vec![],
			});
		}

		let shape: Vec<_> = fields.iter().map(|f| format!("{}: {}", f.name, f.typ)).collect();
		let typ = Typ::Struct(format!("struct{{{}}}", shape.join(", ")), fields);
		let layout = self.types.layout(&typ).unwrap_or_default();
		let ptr = self.stack_slot(layout.size);

		for (field, val) in layout.fields.into_iter().zip(vals) {
			self.st_field(ptr, &field, val);
		}

		self.temp(ptr, &typ);
		Ok((ptr, typ))
	}

	// Allocate a struct on the stack, each field at its default unless `given`.
	pub(super) fn struct_slot(&mut self, typ: &Typ, given: &[bool]) -> Result<Value, Diagnostic> {
		let (Typ::Struct(_, struct_fields), Some(layout)) = (typ, self.types.layout(typ)) else {
			unreachable!("a struct has a layout")
		};
		let ptr = self.stack_slot(layout.size);
		for ((i, f), at) in struct_fields.iter().enumerate().zip(layout.fields) {
			let init = if given.get(i) == Some(&true) {
				continue;
			} else if let Some(default_expr) = &f.default {
				let types = self.types;
				self.types = self.types_at(default_expr.1);
				let val = self.check_typed(default_expr, &f.typ, "not a valid default for this field");
				self.types = types;
				self.copy_in(val?, &f.typ)
			} else if let Typ::Struct(..) = &f.typ {
				// apply field defaults of inner structs
				let slot = self.struct_slot(&f.typ, &[])?;
				self.heap_move(slot, &f.typ)
			} else {
				self.zero_slot(&f.typ)
			};
			self.st_field(ptr, &at, init);
		}
		Ok(ptr)
	}

	// A generic struct's instance, pinned by its field values or expected type.
	fn infer_generic(
		&mut self,
		name: &str,
		def: &GenericStructDef,
		fields: &[(Option<String>, Spanned<Expr>)],
		span: Span,
		target: Option<&Typ>,
	) -> Result<Typ, Diagnostic> {
		let mut infer = Infer::new(&def.type_params, self.types.generics);
		if let Some(Typ::Struct(_, expected)) = target {
			for (field, want) in def.fields.iter().zip(expected) {
				infer.unify(&field.typ, &want.typ).ok();
			}
		}

		for (i, (field_name, value)) in fields.iter().enumerate() {
			let declared = match field_name {
				Some(field_name) => def.fields.iter().find(|f| &f.name == field_name),
				None => def.fields.get(i),
			};
			let generic = |f: &&Param| def.type_params.iter().any(|p| mentions(&f.typ, &p.name));
			let Some(field) = declared.filter(generic).filter(|_| !matches!(value.0, Expr::Spread(_))) else {
				continue;
			};

			let want = self.types.with_type_params(&infer.subst).resolve(&field.typ, value.1).ok();
			let typ = self.dead_typ(|s| s.lower(value, want.as_ref()))?;
			infer.bind(&field.typ, &typ, value.1)?;
		}

		if let Some(missing) = infer.missing() {
			let msg = format!("cannot infer type parameter `{}`", missing.name);
			return fail(msg, span, "not determined by any field");
		}

		self.types.instantiate(name, def, &infer.subst, span)
	}

	// A stack slot's base address.
	pub(super) fn stack_slot(&mut self, size: u32) -> Value {
		let slot = self
			.b
			.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, size, 0));
		self.b.ins().stack_addr(self.int, slot, 0)
	}

	// Copy slots between aggregates.
	pub(super) fn assign_slots(&mut self, src: Value, dst: Value, typ: &Typ, release_old: bool) {
		let layout = self.types.layout(typ).unwrap_or_default();

		if self.temps.contains_key(&src) && !self.is_resource(typ) && !self.is_copy(typ) {
			self.untemp(src);
			if release_old {
				self.release_value(dst, typ);
			}
			self.fixed_move(dst, src, &Typ::Int(64), layout.size as usize / 8, true);
			return;
		}

		for field in &layout.fields {
			let fv = self.ld_field(src, field);
			if field.words > 1 && !release_old {
				let at = self.ld_field(dst, field);
				self.fixed_move(at, fv, &Typ::Int(64), 2, true);
				self.rc_field(dst, field, true);
				continue;
			}

			let fv = self.copy_in(fv, &field.typ);
			if release_old {
				self.rc_field(dst, field, false);
			}
			self.st_field(dst, field, fv);
		}
	}

	// Copy n elements between two packed buffers, each to its new owner unless moved.
	pub(super) fn fixed_move(&mut self, dst: Value, src: Value, elem: &Typ, n: usize, moved: bool) -> Value {
		let stride = self.elem_stride(elem);
		for i in 0..n {
			let off = (i as i64 * stride) as i32;
			let v = self.load_elem(src, off, elem);
			let v = if moved { v } else { self.copy_in(v, elem) };
			self.store_elem(dst, off, elem, v);
		}
		dst
	}
}
