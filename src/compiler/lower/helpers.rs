use super::*;

// Create field Binds from idents.
pub(super) fn field_binds<'a>(
	elems: impl Iterator<Item = (&'a Spanned<Expr>, &'a Typ)>,
	base: i32,
	stride: i32,
) -> Result<Vec<Bind>, Diagnostic> {
	elems
		.enumerate()
		.filter(|(_, (e, _))| !matches!(&e.0, Expr::Ident("_")))
		.map(|(i, (e, t))| match &e.0 {
			Expr::Ident(n) => Ok((n.clone(), t.clone(), base + i as i32 * stride)),
			_ => fail("patterns must bind names", e.1, "not a name"),
		})
		.collect()
}

// Rejects a pattern that binds one name twice.
pub(super) fn unique_names(pat: &Spanned<Expr>) -> Result<(), Diagnostic> {
	let (names, mut seen) = (crate::ast::bound_spans(pat), HashSet::new());
	match names.iter().find(|(name, _)| !seen.insert(name)) {
		Some((name, span)) => fail(
			format!("`{name}` is bound twice in one pattern"),
			*span,
			"already bound",
		),
		None => Ok(()),
	}
}

// A struct pattern's field bindings.
pub(super) fn struct_pattern(
	fdefs: &[FieldDef],
	layout: &Layout,
	pname: &str,
	sname: &str,
	entries: &[(Option<String>, Spanned<Expr>)],
	span: Span,
) -> Result<Vec<Bind>, Diagnostic> {
	if pname != sname {
		let msg = format!("pattern is `{pname}` but subject is `{sname}`");
		return fail(msg, span, "type mismatch");
	}
	entries
		.iter()
		.filter(|(_, e)| !matches!(&e.0, Expr::Ident("_")))
		.map(|(fname, e)| {
			let Expr::Ident(local) = &e.0 else {
				return fail("struct patterns must bind names", e.1, "not a name");
			};
			let field = fname.as_deref().unwrap_or(local);
			let idx = fdefs
				.iter()
				.position(|f| f.name == field)
				.ok_or_else(|| unknown_member(format!("struct `{sname}`"), "field", field, e.1))?;
			Ok((local.clone(), fdefs[idx].typ.clone(), layout.fields[idx].off))
		})
		.collect()
}

// Enforce a closure not outliving its captures.
pub(super) fn closure_escape(typ: &Typ, span: Range<usize>, action: &str) -> Result<(), Diagnostic> {
	escape_from(typ, 0, span, action)
}

// Enforce a closure not outliving the scopes at depth `from` and deeper.
pub(super) fn escape_from(typ: &Typ, from: usize, span: Range<usize>, action: &str) -> Result<(), Diagnostic> {
	if matches!(typ, Typ::Closure(_, _, Some(depth)) if *depth >= from) {
		return Err(Diagnostic::new(
			format!("this closure borrows its captures, so it can't be {action}"),
			span,
		)
		.with_label("borrows its captures")
		.with_note("use `[move ...]` in the capture list to give the closure ownership"));
	}

	if let Typ::Tuple(fs) = typ {
		return fs.iter().try_for_each(|(_, t)| escape_from(t, from, span.clone(), action));
	}

	Ok(())
}

// The slot named by a record entry.
pub(super) fn record_slot<'n>(
	k: &Spanned<Expr>,
	owner: &str,
	mut names: impl Iterator<Item = &'n str>,
) -> Result<usize, Diagnostic> {
	let Expr::Ident(key) = &k.0 else {
		return fail("field names must be idents", k.1, "not a field name");
	};
	names
		.position(|n| n == key)
		.ok_or_else(|| unknown_member(format!("`{owner}`"), "field", key, k.1))
}

// A tuple slot by position or name.
pub(super) fn tuple_index(fields: &[(Option<String>, Typ)], field: &str, span: Span) -> Result<usize, Diagnostic> {
	let len = fields.len();
	match field.parse::<usize>() {
		Ok(i) if i < len => Ok(i),
		Ok(i) => fail(
			format!("tuple index {i} out of range (len {len})"),
			span,
			"no such field",
		),
		Err(_) => fields
			.iter()
			.position(|(n, _)| n.as_deref() == Some(field))
			.ok_or_else(|| unknown_member("tuple", "field", field, span)),
	}
}

// Unwrap one level of `^T` so things can see throughva ref.
pub(super) fn peel(typ: &Typ) -> &Typ {
	match typ {
		Typ::Ref(inner) => inner,
		other => other,
	}
}

// The element type of an array.
pub(super) fn array_elem(typ: &Typ) -> &Typ {
	match typ {
		Typ::Array(e) | Typ::FixedArray(e, _) => e,
		Typ::Str => &Typ::UInt(8),
		_ => unreachable!("not an array type"),
	}
}

// Whether `from` elements widen into a `to` slot.
pub(super) fn widens(from: &Typ, to: &Typ) -> bool {
	from.int_bounds().is_some() && matches!(to, Typ::Float(_)) || *to == Typ::Any && *from != Typ::Any
}

// The runtime tag of a scalar, `Key` for a compound.
pub(super) fn map_key_tag(typ: &Typ) -> runtime::Tag {
	match typ {
		Typ::Bool => runtime::Tag::Bool,
		Typ::Int(_) | Typ::ISize => runtime::Tag::Int,
		Typ::UInt(_) | Typ::USize | Typ::Rune | Typ::CStr => runtime::Tag::UInt,
		Typ::Float(_) => runtime::Tag::Float,
		Typ::Str | Typ::Atom => runtime::Tag::Str,
		_ => runtime::Tag::Key,
	}
}

// Signed comparison codes for a `BinOp` comparison variant.
pub(super) fn cmp_cc(op: BinOp) -> (IntCC, FloatCC) {
	match op {
		BinOp::Eq => (IntCC::Equal, FloatCC::Equal),
		BinOp::Ne => (IntCC::NotEqual, FloatCC::NotEqual),
		BinOp::Lt => (IntCC::SignedLessThan, FloatCC::LessThan),
		BinOp::Gt => (IntCC::SignedGreaterThan, FloatCC::GreaterThan),
		BinOp::Le => (IntCC::SignedLessThanOrEqual, FloatCC::LessThanOrEqual),
		BinOp::Ge => (IntCC::SignedGreaterThanOrEqual, FloatCC::GreaterThanOrEqual),
		_ => unreachable!("non-comparison op in cmp_cc"),
	}
}

// Whether a list of annotations carry the `@pure` contract.
pub(super) fn is_pure(anns: &[String]) -> bool {
	anns.iter().any(|a| a == role::PURE.path())
}

// Whether a list of annotations mark an `@isolated` fn.
pub(super) fn is_isolated(anns: &[String]) -> bool {
	anns.iter().any(|a| a == role::ISOLATED.path())
}

// The type of a `@ctx` annotation.
pub(super) fn ctx_mark(anns: &[String]) -> Option<&str> {
	anns.iter()
		.find_map(|a| a.strip_prefix(role::CTX)?.strip_prefix('(')?.strip_suffix(')'))
}

impl<M: Module> Translator<'_, M> {
	// A pointer-sized slot at a byte offset.
	pub(super) fn ld_word(&mut self, base: Value, off: i32) -> Value {
		self.b.ins().load(self.int, MemFlagsData::new(), base, off)
	}

	// A slot holding a given type.
	pub(super) fn ld_typ(&mut self, base: Value, off: i32, typ: &Typ) -> Value {
		self.b.ins().load(cl_type(typ, self.int), MemFlagsData::new(), base, off)
	}

	// cranelift has no 128-bit immediates
	pub(super) fn int_const(&mut self, ty: types::Type, n: i128) -> Value {
		if ty != types::I128 {
			return self.b.ins().iconst(ty, n as i64);
		}
		let lo = self.b.ins().iconst(types::I64, n as i64);
		let hi = self.b.ins().iconst(types::I64, (n >> 64) as i64);
		self.b.ins().iconcat(lo, hi)
	}

	pub(super) fn st(&mut self, base: Value, off: i32, val: Value) {
		self.b.ins().store(MemFlagsData::new(), val, base, off);
	}

	// A field, an inline Option as a pointer into its owner.
	pub(super) fn ld_field(&mut self, base: Value, field: &Field) -> Value {
		match field.words {
			1 => self.ld_typ(base, field.off, &field.typ),
			_ => self.b.ins().iadd_imm_s(base, field.off as i64),
		}
	}

	// Store an owned value, an inline Option taking its box's words and freeing the box.
	pub(super) fn st_field(&mut self, base: Value, field: &Field, val: Value) {
		if field.words == 1 {
			return self.st(base, field.off, val);
		}
		let at = self.ld_field(base, field);
		self.fixed_move(at, val, &Typ::Int(64), field.words as usize, true);
		self.rt_call("free", &[val]);
	}

	// The bytes values take in consecutive slots.
	pub(super) fn slots_size(&self, vals: &[Value]) -> u32 {
		vals.iter().map(|v| self.b.func.dfg.value_type(*v).bytes().max(8)).sum()
	}

	// Store values into consecutive slots of `ptr`.
	pub(super) fn store_slots(&mut self, ptr: Value, vals: &[Value]) {
		for (i, v) in vals.iter().enumerate() {
			self.st(ptr, self.slots_size(&vals[..i]) as i32, *v);
		}
	}

	// A fresh frame block holding the given values.
	pub(super) fn frame_slots(&mut self, vals: &[Value]) -> Value {
		let ptr = self.stack_slot(self.slots_size(vals));
		self.store_slots(ptr, vals);
		ptr
	}

	// A fresh heap block holding the given values.
	pub(crate) fn heap_slots(&mut self, vals: &[Value]) -> Value {
		let ptr = self.call_alloc(vals.len());
		self.store_slots(ptr, vals);
		ptr
	}

	// Branch on `cond` into two fresh sealed blocks, (taken, not taken).
	pub(super) fn fork(&mut self, cond: Value) -> (Block, Block) {
		let (yes, no) = (self.b.create_block(), self.b.create_block());
		self.b.ins().brif(cond, yes, &[], no, &[]);
		self.b.seal_block(yes);
		self.b.seal_block(no);
		(yes, no)
	}

	// Run a given body only when a condition is true.
	pub(super) fn when<T>(&mut self, cond: Value, body: impl FnOnce(&mut Self) -> T) -> T {
		let (run, after) = (self.b.create_block(), self.b.create_block());
		self.b.ins().brif(cond, run, &[], after, &[]);
		self.b.seal_block(run);
		self.b.switch_to_block(run);
		let out = body(self);
		self.enter(after);
		out
	}

	// Jump into a block, unless the current one already diverged.
	pub(super) fn enter(&mut self, block: Block) {
		let last = self.b.current_block().and_then(|from| self.b.func.layout.last_inst(from));
		if !last.is_some_and(|inst| self.b.func.dfg.insts[inst].opcode().is_terminator()) {
			self.b.ins().jump(block, &[]);
		}
		self.b.seal_block(block);
		self.b.switch_to_block(block);
	}

	// Run `body` when `tag` is `disc`, then jump to `done`.
	pub(super) fn on_variant(&mut self, tag: Value, disc: i64, done: Block, body: impl FnOnce(&mut Self)) {
		let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, disc);
		let (hit, next) = self.fork(is);
		self.b.switch_to_block(hit);
		body(self);
		self.b.ins().jump(done, &[]);
		self.b.switch_to_block(next);
	}

	// A scalar as word bits.
	// ints extend by sign, floats travel as f64 bits.
	pub(super) fn scalar_bits(&mut self, val: Value, typ: &Typ) -> Value {
		match typ {
			Typ::Int(_) | Typ::ISize => self.intcast(val, self.int, true),
			Typ::UInt(_) | Typ::USize => self.intcast(val, self.int, false),
			Typ::Float(16 | 32) => {
				let f64v = self.numcast(val, typ, &Typ::Float(64));
				self.b.ins().bitcast(self.int, MemFlagsData::new(), f64v)
			}
			Typ::Float(_) => self.b.ins().bitcast(self.int, MemFlagsData::new(), val),
			_ => val,
		}
	}

	// Bind value to a given name as a plain, untracked local.
	pub(crate) fn hidden_local(&mut self, name: String, val: Value, typ: Typ) {
		let var = self.b.declare_var(self.b.func.dfg.value_type(val));
		self.b.def_var(var, val);
		self.vars.insert(name, Local::plain(var, typ, false));
	}

	// Name a lowered value with a hidden ident.
	fn pin(&mut self, (val, typ): TypedVal, span: Span) -> Box<Spanned<Expr>> {
		let name = format!("$split{}", self.vars.len());
		self.hidden_local(name.clone(), val, typ);
		Box::new((Expr::Ident(name), span))
	}

	// Lower a split to a pair of ranges or slices, evaluating the collection and x once.
	pub(super) fn split_pair(
		&mut self,
		collection: Option<&Spanned<Expr>>,
		at: &Spanned<Expr>,
		keep: bool,
		span: Span,
	) -> Result<TypedVal, Diagnostic> {
		let collection = collection
			.map(|collection| self.expr(collection).map(|val| (val, collection.1)))
			.transpose()?;
		let (mut mid, mut typ) = self.expr(at)?;
		let mut fits = None;

		if let Some(((ptr, arr), _)) = collection.as_ref().filter(|_| keep) {
			let (ptr, _) = self.deref(*ptr, arr);
			let len = self.array_len(ptr);
			let back = self.intcast(mid, self.int, true);
			let back = self.count_back(back, len);
			let hit = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, back, len);
			let zero = self.b.ins().iconst(self.int, 0);
			(mid, typ, fits) = (self.b.ins().select(hit, back, zero), Typ::Int(64), Some(hit));
		}

		let collection = collection.map(|(val, span)| self.pin(val, span));
		let at = Some(self.pin((mid, typ), at.1));
		let part = |start, end| {
			let range = Box::new((Expr::Range { start, end, inclusive: false }, span));
			let expr = match collection.clone() {
				Some(collection) => Expr::Slice { collection, range: Some(range) },
				None => range.0,
			};
			(None, (expr, span))
		};

		let pair = self.expr(&(Expr::Tuple(vec![part(None, at.clone()), part(at, None)]), span))?;
		Ok(fits.map_or(pair.clone(), |fits| self.some_if(fits, pair.0, &pair.1)))
	}

	// Build a method call on a lowered value.
	pub(super) fn call_on(&mut self, on: TypedVal, name: &str, args: Vec<Spanned<Expr>>, span: Span) -> Spanned<Expr> {
		let recv = format!("$recv{}", self.vars.len());
		self.hidden_local(recv.clone(), on.0, on.1);
		let (recv, method, type_args) = (Box::new((Expr::Ident(recv), span)), name.into(), vec![]);
		(Expr::MethodCall { recv, method, type_args, args }, span)
	}
}
