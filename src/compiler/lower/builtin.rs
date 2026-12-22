use crate::compiler::{comp, role};

use super::{call::arg_inner, *};

impl<'a, M: Module> Translator<'a, M> {
	// Dispatch a call to a compiler builtin.
	pub(super) fn builtin_call(
		&mut self,
		name: &str,
		args: &[Spanned<Expr>],
		span: Span,
	) -> Result<Option<TypedVal>, Diagnostic> {
		let qualified = self.qualify(name).into_owned();
		if !has_ann(self.types.consts.anns, &qualified, role::INTRINSIC.path()) {
			return Ok(None);
		}

		let path = qualified.as_str();
		match path {
			"core::error" => {
				if args.len() != 1 {
					return fail(
						format!("`error` takes 1 argument, got {}", args.len()),
						span,
						"wrong number of arguments",
					);
				}
				let ret = self.ret.as_ref().map(|(t, _)| t.clone());
				let err = ret.as_ref().and_then(|t| self.fallible_split(t)?.1);
				let (av, at) = match &err {
					// resolve enum shorthands
					Some(err) if *err != Typ::Error => self.check_expr(&args[0], err)?,
					_ => self.expr(&args[0])?,
				};
				let bare = at == Typ::Str && err.as_ref().is_none_or(|e| *e == Typ::Error);
				match (ret, err) {
					(Some(ret), Some(err)) if at == err && self.types.pack_ret(&ret).is_some() => Ok(Some((av, err))),
					(Some(ret), Some(err)) if at == err => {
						let variants = self.variants_of(&ret);
						let v = self.make_enum(&variants, 1, &[av]);
						Ok(Some((v, ret)))
					}
					// stamp error with call site
					_ if bare => {
						let (src, _) = self.src_lit(span)?;
						let sig = self.funcs[role::RAISE.path()].clone();
						let (v, t) = self.emit_call(&sig, &[av, src]);
						Ok(Some((self.box_error(v, &t), Typ::Error)))
					}
					_ if self.open_error(&at) => Ok(Some((self.box_error(av, &at), Typ::Error))),
					_ => {
						let msg = format!("`{at}` doesn't claim Error, and no enclosing fn returns Result[_, {at}]");
						fail(msg, args[0].1, "not usable as an error")
					}
				}
			}

			"core::type" => {
				let [x] = args else {
					return fail("`type` takes 1 argument", span, "wrong number of arguments");
				};
				let t = self.type_of(x)?;
				Ok(Some((self.typeid_of(&t), Typ::TypeId)))
			}

			// an owned copy with no shared buffers
			"core::__unshare" => {
				let (val, typ) = self.expr(&args[0])?;
				if self.is_affine(&typ) {
					self.move_out(&args[0], &typ)?;
				}

				let val = self.copy_bind(val, &typ);
				let val = self.unshare(val, &typ);
				self.temp(val, &typ);
				Ok(Some((val, typ)))
			}

			// shrinks in place like `<<` grows, releasing the dropped tail
			"core::__truncate" => {
				let (arr, typ) = self.expr(arg_inner(&args[0]))?;
				let elem = array_elem(&typ);
				let len = self.check_typed(&args[1], &Typ::Int(64), "not an int")?;
				self.cow_array(arr, elem);

				let dropped = self.array_len(arr);
				let dropped = self.b.ins().isub(dropped, len);
				self.elems_rc(arr, len, dropped, elem, false);
				self.st(arr, 8, len);

				Ok(Some(self.unit_value()))
			}

			// steps a view past its first element in place, releasing it
			"core::__step" => {
				let (arr, typ) = self.expr(arg_inner(&args[0]))?;
				let elem = array_elem(&typ);
				self.cow_array(arr, elem);

				let (zero, one) = (self.b.ins().iconst(self.int, 0), self.b.ins().iconst(self.int, 1));
				self.elems_rc(arr, zero, one, elem, false);
				self.step(arr, elem, 1);

				Ok(Some(self.unit_value()))
			}

			// steps a view back over a new first element
			"core::__unshift" => {
				let (arr, typ) = self.expr(arg_inner(&args[0]))?;
				let elem = array_elem(&typ);
				let (val, _) = self.check_expr(&args[1], elem)?;
				self.move_resource(&args[1], elem)?;
				closure_escape(elem, args[1].1.into_range(), "stored in an array")?;
				self.cow_array(arr, elem);

				let val = self.copy_in(val, elem);
				let (data, buf) = (self.array_data(arr), self.ld_word(arr, 24));
				let (full, size) = (self.b.ins().icmp(IntCC::Equal, data, buf), self.stride_val(elem));
				self.when(full, |s| s.rt_call("array_reserve_front", &[arr, size]));
				self.step(arr, elem, -1);

				let data = self.array_data(arr);
				self.store_elem(data, 0, elem, val);

				Ok(Some(self.unit_value()))
			}

			// `fmt` and `debug` defaults
			"core::__render" | "core::__repr" => {
				let (val, typ) = self.expr(&args[0])?;
				Ok(Some((self.derived_str(val, &typ, path == "core::__repr"), Typ::Str)))
			}

			// a map or fixed enum array's key or value at the given position
			"core::__key_at" | "core::__value_at" => {
				let ((coll, typ), key) = (self.expr(&args[0])?, path == "core::__key_at");
				let at = self.check_typed(&args[1], &Typ::Int(64), "not an int")?;

				if let Some((key_typ, arr)) = typ.keyed() {
					return Ok(Some(match key {
						true => (self.enum_disc(&key_typ, at), key_typ),
						false => (self.load_index((coll, arr), at, span), array_elem(arr).clone()),
					}));
				}
				let Typ::Map(key_typ, val_typ) = &typ else {
					unreachable!("a map or `[E]T`")
				};

				let out = if key { key_typ } else { val_typ };
				let flag = self.b.ins().iconst(self.int, key as i64);
				let bits = self.rt_call("map_at", &[coll, at, flag]).unwrap();
				if key {
					self.temp(bits, out);
				}
				Ok(Some((self.unmap_bits(bits, out), (**out).clone())))
			}

			// scalars only, anything else runs the Oi body
			"hint::select" | "hint::black_box" => {
				let Some(last) = args.last() else { return Ok(None) };
				let typ = self.type_of(last)?;
				if typ.int_bounds().is_none() && !matches!(typ, Typ::Float(_) | Typ::Bool | Typ::Rune) {
					return Ok(None);
				}
				let val = match (path, args) {
					("hint::select", [cond, yes, no]) => {
						let cond = self.check_typed(cond, &Typ::Bool, "not a bool")?;
						let yes = self.check_typed(yes, &typ, "mismatched types")?;
						let no = self.check_typed(no, &typ, "mismatched types")?;
						self.b.ins().select(cond, yes, no)
					}
					("hint::black_box", [x]) => {
						let x = self.check_typed(x, &typ, "mismatched types")?;
						let ty = self.b.func.dfg.value_type(x);
						let slot = self.stack_slot(ty.bytes());
						self.st(slot, 0, x);
						self.rt_call("black_box", &[slot]);
						self.b.ins().load(ty, MemFlagsData::new(), slot, 0)
					}
					_ => return Ok(None),
				};
				Ok(Some((val, typ)))
			}

			"hint::cold_path" => {
				self.b.set_cold_block(self.b.current_block().unwrap());
				Ok(Some(self.unit_value()))
			}

			// hands a `comp` site's value back to the host, tagged so it can be reified as a literal
			"core::__comp_yield" => {
				(self.ret, self.is_main) = (None, true);
				let (val, typ) = self.expr(&args[0])?;
				self.comp_yield(val, &typ, args[0].1)?;
				Ok(Some(self.unit_value()))
			}

			_ => Ok(None),
		}
	}

	// The call site as a `Src`.
	pub(super) fn src_lit(&mut self, span: Span) -> Result<TypedVal, Diagnostic> {
		let (file, line, ..) = self.world.map.locate_span(span.into_range());
		let field = |n: &str, e| (Some(n.to_string()), (e, span));
		let fields = [
			field("file", Expr::String(file.to_string())),
			field("line", Expr::Int(line as i128)),
		];
		self.struct_lit(role::SRC.path(), &[], &fields, span, None)
			.inspect(|out| self.untemp(out.0))
	}

	// Yield a value to the `comp` host (recursive).
	pub(super) fn comp_yield(&mut self, val: Value, typ: &Typ, span: Span) -> Result<(), Diagnostic> {
		let (tag, bits) = match typ {
			Typ::Struct(name, fields) => {
				for field in self.types.layout(typ).unwrap_or_default().fields {
					let fv = self.ld_field(val, &field);
					self.comp_yield(fv, &field.typ, span)?;
				}

				let name = self.str_const(name);
				let nfields = self.b.ins().iconst(self.int, fields.len() as i64);
				self.extern_call(comp::RT_COMP_STRUCT, &[name, nfields], None);
				return Ok(());
			}
			Typ::Array(elem) | Typ::FixedArray(elem, _) => {
				let (elem, mut err) = ((**elem).clone(), None);
				self.each_elem(val, typ, |s, _, ev| {
					err = err.take().or(s.comp_yield(ev, &elem, span).err())
				});
				err.map_or(Ok(()), Err)?;

				let tag = if elem == Typ::Ast {
					comp::TAG_AST_SEQ
				} else {
					comp::TAG_ARRAY
				};
				(tag, self.array_parts(val, typ).1)
			}
			Typ::Ast => (comp::TAG_AST, val),
			Typ::Bool => (comp::TAG_BOOL, val),
			Typ::Str => (comp::TAG_AST, self.lift_unquote(val, typ, span)?),
			Typ::Atom => (comp::TAG_ATOM, val),
			Typ::TypeId => (comp::TAG_TYPE, val),
			Typ::Int(_) | Typ::ISize | Typ::UInt(_) | Typ::USize => (comp::TAG_INT, self.scalar_bits(val, typ)),
			Typ::Float(32 | 64) => (comp::TAG_FLOAT, self.scalar_bits(val, typ)),
			t if t.is_unit() => (comp::TAG_UNIT, self.b.ins().iconst(self.int, 0)),
			Typ::Tuple(fs) => {
				let fs: Vec<_> = fs.iter().map(|(_, t)| t.clone()).collect();
				return self.comp_anon(val, typ, "", &fs, span);
			}
			Typ::Enum(_) => {
				let (done, tag, mut err) = (self.b.create_block(), self.enum_tag(typ, val), None);
				for v in self.variants_of(typ) {
					self.on_variant(tag, v.disc, done, |s| {
						err = err.take().or(s.comp_anon(val, typ, &v.name, &v.payload, span).err())
					});
				}
				self.enter(done);
				return err.map_or(Ok(()), Err);
			}
			_ => {
				return fail(comp::UNREIFIABLE, span, "not comptime-reifiable");
			}
		};

		let tag_v = self.b.ins().iconst(self.int, tag);
		self.extern_call(comp::RT_COMP_YIELD, &[tag_v, bits], None);
		Ok(())
	}

	// Yield a variant, or a tuple when `variant` is empty.
	fn comp_anon(&mut self, val: Value, typ: &Typ, variant: &str, fs: &[Typ], span: Span) -> Result<(), Diagnostic> {
		let base = if variant.is_empty() { 0 } else { 8 };
		for (i, ft) in fs.iter().enumerate() {
			let fv = self.opt_payload(val, typ, ft, base + (i * 8) as i32);
			self.comp_yield(fv, ft, span)?;
		}
		let (name, n) = (self.str_const(variant), self.b.ins().iconst(self.int, fs.len() as i64));
		self.extern_call(comp::RT_COMP_STRUCT, &[name, n], None);
		let (tag, id) = (self.b.ins().iconst(self.int, comp::TAG_ANON), self.typeid_of(typ));
		self.extern_call(comp::RT_COMP_YIELD, &[tag, id], None);
		Ok(())
	}

	// Casts and numeric conversions.
	pub(super) fn cast_to(&mut self, target: &Typ, args: &[Spanned<Expr>], span: Span) -> Result<TypedVal, Diagnostic> {
		// keyed fixed arrays
		if let [(Expr::Map(entries), _)] = args
			&& let Some(fixed) = self.types.keyed_array(target, entries)
			&& self.pick_from(target, |p| matches!(p, Typ::Map(..)), span)?.is_none()
		{
			return self.map_lit(entries, span, Some(&fixed));
		}

		let [value] = args else {
			let fields: Vec<_> = args.iter().map(|a| (None, a.clone())).collect();
			return match target {
				Typ::TupleStruct(..) => self.construct_tuple_struct(target.clone(), args, span),
				Typ::Struct(name, _) => self.struct_lit(name, &[], &fields, span, Some(target)),
				Typ::Tuple(_) => self.check_expr(&(Expr::Tuple(fields), span), target),
				_ => fail(
					format!("`{target}` casts a single value"),
					span,
					"wrong number of arguments",
				),
			};
		};

		if *target == Typ::TypeId {
			let (val, typ) = self.lower(value, Some(&Typ::TypeId))?;
			let id = match typ {
				Typ::Any | Typ::TypeId => self.enum_tag(&typ, val),
				t => self.typeid_of(&t),
			};
			return Ok((id, Typ::TypeId));
		}

		if let Some(out) = self.cast_prim(target, value, span)? {
			return Ok(out);
		}

		let hint = match target {
			Typ::TupleStruct(_, [(_, inner)]) => inner,
			t => t,
		};
		let lit =
			matches!(value.0, Expr::AnonFn { .. }) && matches!(target, Typ::TupleStruct(p, _) if p == role::PTR.path());
		let (val, typ) = self.for_c(self.c_callback || lit, |s| s.check_expr(value, hint))?;
		if typ == *target {
			return Ok((val, target.clone()));
		}

		if let Some(out) = self.assert_cast(val, &typ, target, span)? {
			return Ok(out);
		}

		// a raw address is a place
		if let (Typ::Ref(_) | Typ::Struct(..), Typ::TupleStruct(p, _)) = (target, &typ)
			&& p == role::PTR.path()
		{
			self.require_unsafe(&format!("{target} cast"), span)?;

			if let view @ Typ::Struct(name, _) = peel(target)
				&& is_c_struct(self.types.consts.anns, name)
			{
				let msg = format!("`{view}` is a `@c` struct, C layout behind a `ptr`");
				return fail(msg, span, "copy it with `p.read[T]()`");
			}

			if let Typ::FixedArray(elem, _) = peel(target)
				&& !elem.is_c_repr(&self.types)
			{
				let msg = format!("`{elem}` has no C layout");
				return fail(msg, span, "a `[N]T` view needs C scalars");
			}

			let typ = match target {
				Typ::Ref(_) => Typ::Annotated(vec![role::UNOWNED.into()], Box::new(target.clone())),
				_ => target.clone(),
			};
			return Ok((val, typ));
		}

		if let (Typ::CStr, Typ::TupleStruct(p, _)) = (target, &typ)
			&& p == role::PTR.path()
		{
			self.require_unsafe("cstr cast", span)?;
			return Ok((val, Typ::CStr));
		}

		if let (Typ::Fn(..) | Typ::Annotated(..), Typ::TupleStruct(p, _)) = (target, &typ)
			&& p == role::PTR.path()
		{
			return self.cast_fn_ptr(val, target, span);
		}

		if let (Typ::TupleStruct(p, _), Typ::Annotated(anns, _)) = (target, &typ)
			&& p == role::PTR.path()
			&& anns.iter().any(|a| a == role::C.path())
		{
			return Ok((val, target.clone()));
		}

		if let (Typ::TupleStruct(p, _), Typ::Fn(params, ret)) = (target, &typ)
			&& p == role::PTR.path()
		{
			check_c_sig(self.types, "@c fn", params, ret, value.1)?;
			return Ok((self.c_addr(value, val, params.len(), &typ)?, target.clone()));
		}

		if let (Typ::Array(e), Typ::Str) = (target, &typ)
			&& **e == Typ::UInt(8)
		{
			let (data, len) = self.array_parts(val, &typ);
			let data = self.rt_call("ptr_buffer", &[data, len]).unwrap();
			return Ok((self.make_array(data, len, target), target.clone()));
		}

		if let (Typ::Struct(_, fs), Typ::Tuple(ts)) = (target, &typ)
			&& fs.len() == ts.len()
			&& let Some(slots) = (0..fs.len())
				.map(|at| tuple_index(ts, &fs[at].name, value.1).ok().or(ts[at].0.is_none().then_some(at)))
				.collect::<Option<Vec<_>>>()
			&& slots.iter().zip(fs).all(|(&at, f)| f.typ == ts[at].1)
		{
			let from = self.types.layout(&typ).unwrap_or_default();
			let to = self.types.layout(target).unwrap_or_default();
			let ptr = self.stack_slot(to.size);

			for (src, dst) in slots.iter().map(|&at| &from.fields[at]).zip(&to.fields) {
				let fv = self.ld_typ(val, src.off, &src.typ);
				let fv = self.copy_in(fv, &src.typ);
				self.st_field(ptr, dst, fv);
			}

			return Ok((ptr, target.clone()));
		}

		if let Typ::TupleStruct(_, [(_, ft)]) = target {
			let (val, got) = self.coerce(val, &typ, ft, value.1)?;
			if got == *ft {
				return Ok((val, target.clone()));
			}
		}

		// cast collections to the array built by their `collect`
		if let Typ::Array(to) | Typ::FixedArray(to, _) = target
			&& let Some(sig) = self.resolve_method(&typ, "collect")
			&& let Typ::Array(from) = &sig.ret
			&& (from == to || widens(from, to))
		{
			let out = self.collect_spread((val, typ), Some(to));
			return match target {
				Typ::FixedArray(..) => self.array_to_fixed(out.0, target, value.1),
				_ => Ok(out),
			};
		}

		// support userland From claims
		if self.claims(target, "core::From")
			&& let Some(sig) = (self.pick_from(target, |p| *p == typ, value.1)?)
				.or_else(|| self.find_fill(&format!("{target}.from"), 0, &typ))
		{
			let (out, _) = self.emit_call(&sig, &[val]);
			return Ok((out, target.clone()));
		}
		fail(format!("cannot cast {typ} to {target}"), value.1, "no conversion")
	}

	// Assertion casts.
	fn assert_cast(&mut self, obj: Value, typ: &Typ, target: &Typ, span: Span) -> Result<Option<TypedVal>, Diagnostic> {
		if !matches!(typ, Typ::Any | Typ::Trait(_) | Typ::Error | Typ::Sum(..)) {
			return Ok(None);
		}
		let opt = self.types.core_enum(role::OPTION, std::slice::from_ref(target));
		let want = if *typ == Typ::Any {
			// `any` is tagged by typeid
			self.b.ins().iconst(self.int, typeid(target))
		} else if let Typ::Sum(..) = typ {
			let Some(member) = self.variants_of(typ).into_iter().find(|v| v.payload.first() == Some(target)) else {
				return Ok(None);
			};
			self.b.ins().iconst(self.int, member.disc)
		} else {
			// trait objects tagged by their vtable
			let error = role::ERROR.path();
			let tn = if let Typ::Trait(tn) = typ { tn } else { error };
			if !self.world.trait_impls.contains(&(target.key(), tn.to_string())) {
				return Ok(Some((self.make_option(&opt, None), opt)));
			}
			self.vtable_addr(&target.key(), tn)
		};

		let got = self.ld_word(obj, 0);
		let same = self.b.ins().icmp(IntCC::Equal, got, want);
		let (yes, no) = self.fork(same);
		let (merge, mut join) = (self.b.create_block(), control::Join::new("cast", span, None));
		self.b.switch_to_block(no);

		let none = self.make_option(&opt, None);
		self.contribute((none, opt.clone()), &mut join, merge)?;
		self.b.switch_to_block(yes);

		let mut data = self.load_bind(obj, typ, target, 8, span);
		if *typ == Typ::Any && self.is_affine(target) {
			let zero = self.b.ins().iconst(self.int, 0);
			self.st(obj, -16, zero);
			data = self.unbox_ret(data, target);
		} else if matches!(typ, Typ::Trait(_) | Typ::Error) && target.slots().is_none() {
			data = self.ld_typ(data, 0, target);
		}

		let some = self.make_option(&opt, Some(data));
		self.contribute((some, opt), &mut join, merge)?;
		Ok(self.finish_merge(merge, join))
	}

	// Numeric and string casts.
	fn cast_prim(&mut self, target: &Typ, value: &Spanned<Expr>, span: Span) -> Result<Option<TypedVal>, Diagnostic> {
		use Typ::{Array, Float, ISize, Int, Rune, Str, UInt, USize};
		if !matches!(target, Int(_) | UInt(_) | ISize | USize | Float(_) | Rune | Str) {
			return Ok(None);
		}

		if let Float(w) = target
			&& !matches!(w, 16 | 32 | 64)
		{
			return fail(
				format!("f{w} casts are not yet supported by the JIT backend"),
				span,
				"not yet implemented",
			);
		}

		let (val, typ) = self.expr(value)?;
		if matches!(typ, Typ::Any | Typ::Sum(..))
			&& let Some(out) = self.assert_cast(val, &typ, target, span)?
		{
			return Ok(Some(out));
		}

		let (val, typ) = self.enum_as_backing(val, typ, value.1)?;
		if *target == Str && typ != Str && !matches!(&typ, Array(e) if **e == UInt(8)) {
			let Some(sig) = self.pick_from(target, |param| *param == typ, value.1)? else {
				return fail(
					format!("cannot cast {typ} to {target}"),
					value.1,
					"`.str()` formats a value",
				);
			};
			return Ok(Some((self.emit_call(&sig, &[val]).0, Str)));
		}
		if typ == *target {
			return Ok(Some((val, typ)));
		}

		let signed = matches!(typ, Int(_) | ISize);
		let out = match (target, &typ) {
			(Str, Array(e)) if **e == UInt(8) => self.rt_call("str_from_bytes", &[val]).unwrap(),
			(Float(_), Float(_) | Int(_) | UInt(_) | ISize | USize) => self.numcast(val, &typ, target),
			(_, Float(_)) => {
				let val = self.widen_f16(val, &typ);
				let to_signed = !matches!(target, UInt(_) | USize);
				let wide = if matches!(target, Int(128) | UInt(128)) {
					let val = self.numcast(val, &typ, &Float(64));
					let signed = self.b.ins().iconst(self.int, to_signed as i64);
					self.rt_call("float_to_wide", &[val, signed]).unwrap()
				} else if to_signed {
					self.b.ins().fcvt_to_sint_sat(self.int, val)
				} else {
					self.b.ins().fcvt_to_uint_sat(self.int, val)
				};
				self.truncate(wide, target, to_signed)
			}
			(_, Int(_) | UInt(_) | ISize | USize | Rune | Typ::Bool) => self.truncate(val, target, signed),
			(UInt(64), Typ::Struct(n, _)) if n.starts_with(role::BITS.path()) => {
				let words = self.ld_word(val, 0);
				self.ld_word(words, 0)
			}
			_ => {
				let label = if typ == Str {
					format!("`{target}.try_from(...)` parses strings")
				} else {
					"not castable".into()
				};
				return fail(format!("cannot cast {typ} to {target}"), value.1, label);
			}
		};
		Ok(Some((out, target.clone())))
	}

	// Fit an integer into `target`.
	fn truncate(&mut self, val: Value, target: &Typ, signed: bool) -> Value {
		let val = self.intcast(val, cl_type(target, self.int), signed);
		self.narrow(val, target)
	}

	// A fieldless enum casts as its backing value.
	fn enum_as_backing(&mut self, val: Value, typ: Typ, span: Span) -> Result<TypedVal, Diagnostic> {
		if !typ.is_enumish() {
			return Ok((val, typ));
		}
		let variants = self.variants_of(&typ);
		if enum_boxed(&variants) {
			return fail(
				format!("`{typ}` has no backing value to cast"),
				span,
				"no backing value",
			);
		}
		let bt = variants.first().and_then(|v| v.backing.clone()).unwrap_or(Typ::Int(64));
		if bt == Typ::Str {
			let raws: Vec<_> = variants.into_iter().map(|v| (v.disc, v.raw.unwrap_or(v.name))).collect();
			let first = self.str_const(&raws[0].1);
			return Ok((self.select_by_disc(val, first, &raws[1..]), Typ::Str));
		}
		let cl = cl_type(&bt, self.int);
		let val = if cl == self.int {
			val
		} else {
			self.b.ins().ireduce(cl, val)
		};
		Ok((val, bt))
	}
}
