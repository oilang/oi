use super::*;

impl<'a, M: Module> Translator<'a, M> {
	// array handle: { data @ 0, len @ 8, cap @ 16, buf @ 24 }
	pub(super) fn array_data(&mut self, header: Value) -> Value {
		self.ld_word(header, 0)
	}

	pub(super) fn array_len(&mut self, header: Value) -> Value {
		self.ld_word(header, 8)
	}

	// Build a fresh array handle, owned by the enclosing scope.
	pub(super) fn make_array(&mut self, data: Value, len: Value, typ: &Typ) -> Value {
		let header = self.heap_slots(&[data, len, len, data]);
		self.temp(header, typ);
		header
	}

	// Check each element against `want`, collecting values.
	fn collect_elems(
		&mut self,
		elems: &[Spanned<Expr>],
		want: Option<&Typ>,
	) -> Result<(Vec<Value>, Option<Typ>), Diagnostic> {
		let mut elem = want.cloned();
		let mut vals = Vec::with_capacity(elems.len());
		for e in elems {
			let (val, typ) = match &elem {
				Some(t) => self.check_expr(e, t)?,
				None => self.expr(e)?,
			};
			closure_escape(&typ, e.1.into_range(), "stored in an array")?;
			self.move_resource(e, &typ)?;
			unify_elem(&mut elem, &typ, e.1)?;
			vals.push(val);
		}
		Ok((vals, elem))
	}

	fn spread_lit(&mut self, elems: &[Spanned<Expr>], want: Option<&Typ>, span: Span) -> Result<TypedVal, Diagnostic> {
		let (mut elem, mut parts, mut start) = (want.cloned(), Vec::new(), 0);
		for i in 0..=elems.len() {
			let inner = match elems.get(i) {
				Some(spread @ (Expr::Spread(inner), _)) => Some((spread, inner)),
				Some(_) => continue,
				None => None,
			};
			if start < i {
				let (val, typ) = self.array_lit(&elems[start..i], elem.as_ref(), span)?;
				elem = Some(array_elem(&typ).clone());
				parts.push(val);
			}
			start = i + 1;
			let Some((spread, inner)) = inner else { break };
			let hint = elem.clone().map(|elem| Typ::Array(Box::new(elem)));
			let (val, typ) = match self.lower(spread, hint.as_ref())? {
				tuple @ (_, Typ::Tuple(_)) => {
					let mut fields = Vec::new();
					self.spread_parts(tuple, inner.1, &mut fields);
					self.array_lit(&fields, elem.as_ref(), span)?
				}
				out => out,
			};

			// moved bindings
			if self.is_affine(&typ) {
				self.move_out(inner, &typ)?;
				if !self.temps.contains_key(&val) {
					self.temp(val, &typ);
				}
			}

			let (val, typ) = self.collect_spread((val, typ), elem.as_ref());
			let (Typ::Array(t) | Typ::FixedArray(t, _)) = &typ else {
				return fail(format!("cannot spread {typ}"), inner.1, "not an array");
			};
			unify_elem(&mut elem, t, inner.1)?;
			parts.push(match &typ {
				Typ::FixedArray(_, n) => self.fixed_to_array(val, t, *n),
				_ => val,
			});
		}

		let elem = elem.expect("a spread sets the element type");
		let typ = Typ::Array(Box::new(elem.clone()));
		if let ([part], [(Expr::Spread(_), _)]) = (&parts[..], elems) {
			return Ok((*part, typ));
		}

		let (data, len) = self.heap_alloc(Vec::new(), &elem);
		let out = self.make_array(data, len, &typ);
		for part in parts {
			self.extend_array(out, part, &elem);
		}

		Ok((out, typ))
	}

	// Panic if `cond`.
	pub(super) fn trap_if(&mut self, cond: Value, msg: &str, span: Span) -> Result<(), Diagnostic> {
		let (bad, ok) = self.fork(cond);

		self.b.switch_to_block(bad);
		let msg = self.str_const(msg);
		self.ctx_panic("panic", msg, span)?;

		self.b.switch_to_block(ok);
		Ok(())
	}

	// Collect a spread if its type knows how, widening as needed.
	pub(super) fn collect_spread(&mut self, (val, typ): TypedVal, elem: Option<&Typ>) -> TypedVal {
		let (val, typ) = match self.resolve_method(&typ, "collect") {
			Some(sig) => self.emit_call(&sig, &[val]),
			None => (val, typ),
		};

		if let (Some(to), Typ::Array(from) | Typ::FixedArray(from, _)) = (elem, &typ)
			&& widens(from, to)
		{
			let out_typ = Typ::Array(Box::new(to.clone()));
			let (data, len) = self.heap_alloc(Vec::new(), to);
			let out = self.make_array(data, len, &out_typ);
			let id = (*to == Typ::Any).then(|| self.typeid_of(from));
			self.each_elem(val, &typ, |s, _, ev| {
				let ev = match id {
					Some(id) => s.any_box(id, ev, from),
					None => s.numcast(ev, from, to),
				};
				s.untemp(ev);
				s.push(out, ev, to);
			});
			return (out, out_typ);
		}

		(val, typ)
	}

	// Copy each value into `base` at its stride-sized slot.
	pub(super) fn store_all(&mut self, base: Value, vals: Vec<Value>, elem: &Typ) {
		let stride = self.elem_stride(elem);
		for (i, val) in vals.into_iter().enumerate() {
			let val = self.copy_in(val, elem);
			self.store_elem(base, (i as i64 * stride) as i32, elem, val);
		}
	}

	// Fresh rc'd heap buffer holding `vals`.
	pub(super) fn heap_alloc(&mut self, vals: Vec<Value>, elem: &Typ) -> (Value, Value) {
		let n = vals.len();
		let data = self.rc_alloc(n as i64 * self.elem_stride(elem), &[]);
		self.store_all(data, vals, elem);
		(data, self.b.ins().iconst(self.int, n as i64))
	}

	// Copy `n` elements of foreign memory into an owned array.
	pub(super) fn ptr_array(
		&mut self,
		recv: Option<Value>,
		type_args: &[Spanned<TypeExpr>],
		args: &[Spanned<Expr>],
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		self.require_unsafe("ptr.array", span)?;
		let (Some(ptr), [(te, te_span)], [count]) = (recv, type_args, args) else {
			return fail(
				"`array` takes one type argument and a length",
				span,
				"write `p.array[T](n)`",
			);
		};
		let elem = self.types.resolve(te, *te_span)?;
		let n = self.int_value(count, "length")?;
		let stride = self.elem_stride(&elem);
		let bytes = self.b.ins().imul_imm_s(n, stride);
		let data = self.rt_call("ptr_buffer", &[ptr, bytes]).unwrap();
		let typ = Typ::Array(Box::new(elem));
		Ok((self.make_array(data, n, &typ), typ))
	}

	// Build an array literal.
	pub(super) fn array_lit(
		&mut self,
		elems: &[Spanned<Expr>],
		want: Option<&Typ>,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		if elems.iter().any(|e| matches!(e.0, Expr::Spread(_))) {
			return self.spread_lit(elems, want, span);
		}
		let (vals, elem) = self.collect_elems(elems, want)?;
		let Some(elem) = elem else {
			return fail(
				"empty array literals aren't supported yet",
				span,
				"needs at least one element to infer its type",
			);
		};
		let (data, len) = self.heap_alloc(vals, &elem);
		let typ = Typ::Array(Box::new(elem));
		Ok((self.make_array(data, len, &typ), typ))
	}

	// Build a fixed-size array literal of `want` (element, length), or inferred from its elements.
	pub(super) fn fixed_lit(
		&mut self,
		elems: &[Spanned<Expr>],
		want: Option<(&Typ, usize)>,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		if let Some((elem, n)) = want {
			if let Some(at) = elems.iter().position(|e| matches!(e.0.bounds(), Some((None, None, _)))) {
				// naked `..`
				let Some(lens) = elems.iter().map(|e| self.known_len(e)).collect::<Option<Vec<_>>>() else {
					return fail("cannot count what `..` fills", span, "a spread has no static length");
				};

				let bound = |i: usize| Some(Box::new((Expr::Int(i as i128), span)));
				let start = bound(lens[..at].iter().sum());
				let end = bound(n.saturating_sub(lens[at + 1..].iter().sum()));
				let range = Expr::Range { start, end, inclusive: false };

				let mut filled = elems.to_vec();
				filled[at] = (Expr::Spread(Box::new((range, span))), span);
				return self.fixed_lit(&filled, want, span);
			}

			let known: usize = elems.iter().filter_map(|e| self.known_len(e)).sum();
			if known > n {
				return fail(format!("expected {n} elements, got {known}"), span, "too many");
			}
			if elems.iter().any(|e| matches!(e.0, Expr::Spread(_))) {
				let (arr, _) = self.spread_lit(elems, Some(elem), span)?;
				return self.array_to_fixed(arr, &Typ::FixedArray(Box::new(elem.clone()), n), span);
			}
		}

		let (mut vals, elem) = self.collect_elems(elems, want.map(|w| w.0))?;
		let Some(elem) = elem else {
			return fail(
				"cannot infer the element type here",
				span,
				"needs at least one element to infer its type",
			);
		};

		for _ in vals.len()..want.map_or(0, |w| w.1) {
			let zero = self.zero_or_err(&elem, span)?;
			self.temp(zero, &elem);
			vals.push(zero);
		}

		let n = vals.len();
		let ptr = self.stack_slot((n as i64 * self.elem_stride(&elem)) as u32);
		self.store_all(ptr, vals, &elem);
		let typ = Typ::FixedArray(Box::new(elem), n);
		self.temp(ptr, &typ);

		Ok((ptr, typ))
	}

	// Copy an array into a fresh fixed `typ`, zero-filling a short one and panicking on a long one.
	pub(super) fn array_to_fixed(&mut self, arr: Value, typ: &Typ, span: Span) -> Result<TypedVal, Diagnostic> {
		let (elem, ptr, len) = (array_elem(typ), self.zero(typ), self.array_len(arr));
		let (_, size) = self.array_parts(ptr, typ);
		let cc = match self.nozero(elem) {
			Some(_) => IntCC::NotEqual,
			None => IntCC::SignedGreaterThan,
		};
		let wrong = self.b.ins().icmp(cc, len, size);
		self.trap_if(wrong, &format!("wrong number of elements for {typ}"), span)?;

		self.each_elem(arr, &Typ::Array(Box::new(elem.clone())), |s, i, ev| {
			let ev = s.copy_in(ev, elem);
			s.store_index((ptr, typ), i, ev, span);
		});
		self.temp(ptr, typ);
		Ok((ptr, typ.clone()))
	}

	// Lower the span that typed names take.
	pub(super) fn typed_names(&mut self, value: &Spanned<Expr>, n: usize) -> Result<Option<TypedVal>, Diagnostic> {
		if let Expr::Bind { name, typ, value: Some(inner), .. } = &value.0
			&& let Some((TypeExpr::Tuple(slots), at)) = typ
			&& name.starts_with('$')
		{
			let elem = self.types.resolve(&slots[0].1, *at)?;
			let got = match inner.0.bounds() {
				Some((None, None, _)) => self.fixed_lit(std::slice::from_ref(inner), Some((&elem, n)), inner.1)?,
				Some(bounds) => self.range_value(bounds, Some(&elem), inner.1)?,
				None => {
					let typ = self.type_of(inner)?;
					if self.span_elem(Some(&typ)) != Some(elem) {
						return Ok(None);
					}
					self.expr(inner)?
				}
			};
			return self.span_names(inner, got, n).map(Some);
		}
		Ok(None)
	}

	// Spread a span into the fixed array taken by `n` names.
	pub(super) fn span_names(&mut self, rhs: &Spanned<Expr>, got: TypedVal, n: usize) -> Result<TypedVal, Diagnostic> {
		let Some(elem) = self.span_elem(Some(&got.1)).filter(|_| matches!(got.1, Typ::Struct(..))) else {
			return Ok(got);
		};
		let counted = rhs.0.bounds().and(self.types.const_keys(rhs, None));
		if counted.is_some_and(|keys| keys.take(n).count() < n) {
			return fail(format!("{n} names cannot destructure this span"), rhs.1, "too few");
		}

		let sig = self.resolve_method(&got.1, "names").expect("core::Span.names");
		let len = self.b.ins().iconst(self.int, n as i64);
		let (arr, _) = self.emit_call(&sig, &[got.0, len]);
		self.array_to_fixed(arr, &Typ::FixedArray(Box::new(elem), n), rhs.1)
	}

	// Count the elements `e` adds to a list, if static.
	fn known_len(&mut self, e: &Spanned<Expr>) -> Option<usize> {
		let Expr::Spread(inner) = &e.0 else { return Some(1) };
		let range = if inner.0.bounds().is_some() { inner } else { e };
		match self.type_of(inner).ok()? {
			Typ::Tuple(fields) => Some(fields.len()),
			Typ::FixedArray(_, len) => Some(len),
			_ => Some(self.types.const_keys(range, None)?.count()),
		}
	}

	// Autocast a fixed array into a fresh rc'd dynamic buffer.
	pub(super) fn fixed_to_array(&mut self, ptr: Value, elem: &Typ, n: usize) -> Value {
		let data = self.rc_alloc(n as i64 * self.elem_stride(elem), &[]);
		let moved = self.is_affine(elem);
		if moved {
			self.untemp(ptr);
		}
		self.fixed_move(data, ptr, elem, n, moved);
		let len = self.b.ins().iconst(self.int, n as i64);
		self.make_array(data, len, &Typ::Array(Box::new(elem.clone())))
	}

	// Copy-in point for rc'd handles.
	// RC bump.
	// The underlying buffer clone waits for a write.
	pub(super) fn copy_in(&mut self, val: Value, typ: &Typ) -> Value {
		// a move keeps blocks of its inline fields instead of deep-copying them
		if rc::inline(typ, &self.types).is_some() && self.handover(val, typ) {
			self.untemp(val);
			return self.heap_move(val, typ);
		}

		if let Some(layout) = self.types.layout(typ) {
			let heap = self.call_alloc_bytes(layout.size.into());
			return self.copy_struct(val, heap, typ);
		}

		// a fixed array's buffer is inline, so a copy must escape the frame with its owner
		if let Typ::FixedArray(elem, n) = typ.newtype().unwrap_or(typ) {
			let (elem, n) = ((**elem).clone(), *n);
			let heap = self.call_alloc_bytes(n as i64 * self.elem_stride(&elem));
			return self.fixed_move(heap, val, &elem, n, false);
		}

		// move resource to new owner
		if self.handover(val, typ) {
			self.untemp(val);
		}

		if self.is_affine(typ) {
			return val;
		}

		// a fresh value moves
		if self.temps.contains_key(&val) {
			self.untemp(val);
			return val;
		}

		if self.enum_box(typ) {
			let words: Vec<_> = (0..enum_slots(&self.variants_of(typ)) as i32)
				.map(|i| self.ld_word(val, i * 8))
				.collect();
			let dst = self.heap_slots(&words);
			self.owned_payloads(dst, typ, |s, payload| s.rc_field(dst, payload, true));
			return dst;
		}

		if let Some(inner) = self.types.nullable(typ) {
			return self.copy_in(val, &inner);
		}

		let Some((share, _)) = rc::handle_fns(typ) else {
			return val;
		};

		self.rt_call(share, &[val]).unwrap()
	}

	// Copy an inline value's slots into `dst`, settling ownership.
	pub(super) fn copy_struct(&mut self, val: Value, dst: Value, typ: &Typ) -> Value {
		self.assign_slots(val, dst, typ, false);
		self.settle(val, dst, typ);
		dst
	}

	// Clone the buffer before a write if it's shared.
	pub(crate) fn cow_array(&mut self, header: Value, elem: &Typ) {
		let size = self.stride_val(elem);
		let n = self.rt_call("array_cow", &[header, size]).unwrap();
		let zero = self.b.ins().iconst(self.int, 0);
		self.elems_rc(header, zero, n, elem, true);
	}

	// Append an owned value, growing the buffer when full.
	pub(super) fn push(&mut self, header: Value, val: Value, elem: &Typ) {
		let (len, cap, stride) = (self.array_len(header), self.ld_word(header, 16), self.elem_stride(elem));
		let full = self.b.ins().icmp(IntCC::Equal, len, cap);
		self.when(full, |s| {
			let (min_cap, size) = (s.b.ins().iadd_imm_s(len, 1), s.b.ins().iconst(s.int, stride));
			s.rt_call("array_reserve", &[header, min_cap, size]);
		});
		let (data, len) = (self.array_data(header), self.array_len(header));
		let addr = self.nth_addr(data, len, elem);
		self.store_elem(addr, 0, elem, val);
		let new_len = self.b.ins().iadd_imm_s(len, 1);
		self.st(header, 8, new_len);
	}

	// Step a view's start `by` elements forward, keeping its end.
	pub(super) fn step(&mut self, header: Value, elem: &Typ, by: i64) {
		let stride = self.elem_stride(elem);
		for (off, delta) in [(0, stride * by), (8, -by), (16, -by)] {
			let word = self.ld_word(header, off);
			let word = self.b.ins().iadd_imm_s(word, delta);
			self.st(header, off, word);
		}
	}

	// Append `src` to `dst`, retaining the copied elements or consuming a move-only `src`.
	pub(super) fn extend_array(&mut self, dst: Value, src: Value, elem: &Typ) {
		let (lo, n, size) = (self.array_len(dst), self.array_len(src), self.stride_val(elem));
		self.rt_call("array_extend", &[dst, src, size]);

		if self.is_affine(elem) {
			self.untemp(src);
			self.rt_call("array_release", &[src]);
		} else {
			self.elems_rc(dst, lo, n, elem, true);
		}
	}

	// Retain every element of a fresh copy.
	pub(super) fn owning(&mut self, header: Value, elem: &Typ) -> Value {
		let (zero, n) = (self.b.ins().iconst(self.int, 0), self.array_len(header));
		self.elems_rc(header, zero, n, elem, true);
		header
	}

	// Lower slice bounds, defaulting to `0..len`.
	pub(super) fn slice_bounds(
		&mut self,
		range: Option<&Spanned<Expr>>,
		len: Value,
	) -> Result<(Value, Value), Diagnostic> {
		let (start, end, inclusive) = range.and_then(|r| r.0.bounds()).unwrap_or_default();
		if let Some((Expr::Range { .. }, at)) = start {
			return fail("strided views aren't supported yet", *at, "an array slice has no step");
		}
		let lo = match start {
			Some(e) => self.int_value(e, "slice start").map(|v| self.count_back(v, len))?,
			None => self.b.ins().iconst(self.int, 0),
		};
		let hi = match end {
			Some(e) => {
				let v = self.int_value(e, "slice end").map(|v| self.count_back(v, len))?;
				self.b.ins().iadd_imm_s(v, inclusive as i64)
			}
			None => len,
		};
		Ok((lo, hi))
	}

	// Count a negative slice bound back from `len`.
	pub(super) fn count_back(&mut self, index: Value, len: Value) -> Value {
		let wrapped = self.b.ins().iadd(index, len);
		let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, index, 0);
		self.b.ins().select(neg, wrapped, index)
	}

	// Copy `lo..hi` of an array, retaining its elements.
	pub(super) fn slice_copy(
		&mut self,
		(ptr, typ): (Value, &Typ),
		(lo, hi): (Value, Value),
		span: Span,
	) -> Result<Value, Diagnostic> {
		match typ {
			Typ::Array(elem) => {
				let size = self.stride_val(elem);
				let out = self.rt_call("slice", &[ptr, lo, hi, size]).unwrap();
				Ok(self.owning(out, elem))
			}
			Typ::FixedArray(..) => fail("slicing fixed arrays is not supported yet", span, "not dynamic"),
			_ => fail(format!("cannot slice {typ}"), span, "not an array"),
		}
	}

	pub(super) fn range_slice(
		&mut self,
		(ptr, typ): TypedVal,
		range: Value,
		keep: bool,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let (lo, end, step, open) = self.range_parts(range);
		let strided = self.b.ins().icmp_imm_s(IntCC::NotEqual, step, 1);
		self.trap_if(strided, "strided views aren't supported yet", span)?;
		let lo = self.intcast(lo, self.int, true);
		let end = self.intcast(end, self.int, true);
		let len = self.array_len(ptr);
		let (lo, end) = (self.count_back(lo, len), self.count_back(end, len));
		let inclusive = self.ld_word(range, 32);
		let end = self.b.ins().iadd(end, inclusive);
		let hi = self.b.ins().select(open, len, end);
		self.span_slice((ptr, typ), (lo, hi), keep, span)
	}

	// Slice `lo..hi` of a string or array.
	pub(super) fn span_slice(
		&mut self,
		(ptr, typ): TypedVal,
		(mut lo, mut hi): (Value, Value),
		keep: bool,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let fits = keep.then(|| {
			let len = self.array_len(ptr);
			let ordered = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, lo, hi);
			let inside = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, hi, len);
			let (fits, zero) = (self.b.ins().band(ordered, inside), self.b.ins().iconst(self.int, 0));
			[lo, hi] = [lo, hi].map(|at| self.b.ins().select(fits, at, zero));
			fits
		});

		let val = if typ == Typ::Str {
			self.rt_call("str_slice", &[ptr, lo, hi]).unwrap()
		} else {
			let out = self.slice_copy((ptr, &typ), (lo, hi), span)?;
			self.temp(out, &typ);
			out
		};

		Ok(fits.map_or_else(|| (val, typ.clone()), |fits| self.some_if(fits, val, &typ)))
	}

	// (data pointer, length) for an array.
	pub(super) fn array_parts(&mut self, val: Value, typ: &Typ) -> (Value, Value) {
		match typ {
			Typ::FixedArray(_, n) => (val, self.b.ins().iconst(self.int, *n as i64)),
			_ => (self.array_data(val), self.array_len(val)),
		}
	}

	pub(super) fn int_value(&mut self, e: &Spanned<Expr>, what: &str) -> Result<Value, Diagnostic> {
		let (v, t) = self.expr(e)?;
		if !matches!(t, Typ::Int(_)) {
			let hint = scatter_read(&t).unwrap_or("not an Int");
			return fail(format!("{what} must be Int, got {t}"), e.1, hint);
		}
		Ok(self.intcast(v, self.int, true))
	}

	pub(super) fn bool_value(&mut self, e: &Spanned<Expr>, what: &str) -> Result<Value, Diagnostic> {
		let (v, t) = self.expr(e)?;
		if t != Typ::Bool {
			return fail(format!("{what} must be Bool, got {t}"), e.1, "not a Bool");
		}
		Ok(v)
	}

	// Bounds-check `idx` into an array and return the element address.
	fn elem_addr(&mut self, (header, typ): (Value, &Typ), idx: Value, span: Span) -> Value {
		let (data, len) = self.array_parts(header, typ);
		let oob = self.b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx, len);

		let (panic_block, ok_block) = self.fork(oob);

		self.b.switch_to_block(panic_block);
		let ctx = self.ctx_value(crate::compiler::CONTEXT);
		let (at, _) = self.src_lit(span).unwrap_or_else(|_| unreachable!("`Src` always resolves"));
		self.rt_call("panic_oob", &[ctx, idx, len, at]);
		self.b.ins().trap(TrapCode::HEAP_OUT_OF_BOUNDS);

		self.b.switch_to_block(ok_block);
		self.nth_addr(data, idx, array_elem(typ))
	}

	pub(super) fn load_index(&mut self, array: (Value, &Typ), idx: Value, span: Span) -> Value {
		let addr = self.elem_addr(array, idx, span);
		self.load_elem(addr, 0, array_elem(array.1))
	}

	// An element as `?T`.
	pub(super) fn load_index_opt(&mut self, (header, typ): (Value, &Typ), idx: Value) -> TypedVal {
		let ((data, len), elem) = (self.array_parts(header, typ), array_elem(typ));
		let hit = self.b.ins().icmp(IntCC::UnsignedLessThan, idx, len);
		let spare = self.stack_slot(self.elem_stride(elem) as u32);
		let addr = self.nth_addr(data, idx, elem);
		let addr = self.b.ins().select(hit, addr, spare);
		let val = self.load_elem(addr, 0, elem);
		self.some_if(hit, val, elem)
	}

	pub(super) fn store_index(&mut self, array: (Value, &Typ), idx: Value, val: Value, span: Span) {
		let (addr, elem) = (self.elem_addr(array, idx, span), array_elem(array.1));
		if self.slot_owns(elem) {
			let old = self.load_elem(addr, 0, elem);
			self.release_field(old, elem);
		}
		self.store_elem(addr, 0, elem, val);
	}

	// An element's in-memory type.
	fn elem_mem(&self, elem: &Typ) -> Typ {
		match elem {
			Typ::Enum(_) => self.variants_of(elem).first().and_then(|v| v.backing.clone()),
			_ => None,
		}
		.unwrap_or_else(|| elem.clone())
	}

	pub(super) fn elem_stride(&self, elem: &Typ) -> i64 {
		elem_size(&self.elem_mem(elem))
	}

	// An element's stride as a runtime arg.
	pub(super) fn stride_val(&mut self, elem: &Typ) -> Value {
		let stride = self.elem_stride(elem);
		self.b.ins().iconst(self.int, stride)
	}

	pub(super) fn load_elem(&mut self, addr: Value, off: i32, elem: &Typ) -> Value {
		let mem = self.elem_mem(elem);
		let v = self.ld_typ(addr, off, &mem);
		self.intcast(v, cl_type(elem, self.int), matches!(mem, Typ::Int(_)))
	}

	pub(super) fn store_elem(&mut self, addr: Value, off: i32, elem: &Typ, val: Value) {
		let mem = self.elem_mem(elem);
		let val = self.intcast(val, cl_type(&mem, self.int), matches!(mem, Typ::Int(_)));
		self.st(addr, off, val);
	}

	// Call fn for each element.
	pub(super) fn each_elem(&mut self, val: Value, typ: &Typ, mut f: impl FnMut(&mut Self, Value, Value)) {
		let (data, len) = self.array_parts(val, typ);
		let elem = array_elem(typ);
		self.repeat(len, |s, iv| {
			let ev = s.load_nth(data, iv, elem);
			f(s, iv, ev)
		});
	}

	// Call fn with each index below `len`.
	pub(super) fn repeat(&mut self, len: Value, mut f: impl FnMut(&mut Self, Value)) {
		let (head, body, exit) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
		let i = self.b.declare_var(self.int);
		let zero = self.b.ins().iconst(self.int, 0);
		self.b.def_var(i, zero);
		self.b.ins().jump(head, &[]);

		self.b.switch_to_block(head);
		let iv = self.b.use_var(i);
		let more = self.b.ins().icmp(IntCC::SignedLessThan, iv, len);
		self.b.ins().brif(more, body, &[], exit, &[]);
		self.b.seal_block(body);
		self.b.seal_block(exit);

		self.b.switch_to_block(body);
		f(self, iv);
		let next = self.b.ins().iadd_imm_s(iv, 1);
		self.b.def_var(i, next);
		self.b.ins().jump(head, &[]);
		self.b.seal_block(head);

		self.b.switch_to_block(exit);
	}

	// Address of the nth element of a raw data pointer.
	pub(super) fn nth_addr(&mut self, data: Value, idx: Value, elem: &Typ) -> Value {
		let stride = self.elem_stride(elem);
		let off = self.b.ins().imul_imm_s(idx, stride);
		self.b.ins().iadd(data, off)
	}

	pub(super) fn load_nth(&mut self, data: Value, idx: Value, elem: &Typ) -> Value {
		let addr = self.nth_addr(data, idx, elem);
		self.load_elem(addr, 0, elem)
	}
}

// Try to fold one more element type into the running one.
fn unify_elem(elem: &mut Option<Typ>, found: &Typ, span: Span) -> Result<(), Diagnostic> {
	match elem {
		Some(t) if t != found => {
			let msg = format!("array elements must share a type: expected {t}, got {found}");
			fail(msg, span, "mismatched element type")
		}
		_ => {
			*elem = Some(found.clone());
			Ok(())
		}
	}
}
