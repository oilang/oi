use super::*;
use crate::runtime::SlotKind;

// Ownership bookkeeping.
// Every ref has one owner: a named binding, a container slot, or the scope that produced it.
// Owned values register in the innermost scope and release when it exits.

// A `defer` body, re-lowered at every exit of its scope.
#[derive(Clone)]
pub(crate) struct Defer {
	pub(crate) body: Spanned<Expr>,
	pub(crate) vars: HashMap<String, Local>,
	pub(crate) when: When,
	pub(crate) armed: Option<Variable>,
	pub(crate) label: Option<String>,
	pub(crate) depth: usize,
}

impl<'a, M: Module> Translator<'a, M> {
	// Check whether a struct has Drop, or owns something that does.
	pub(super) fn is_resource(&self, typ: &Typ) -> bool {
		self.is_resource_seen(typ, &mut Vec::new())
	}

	fn is_resource_seen(&self, typ: &Typ, seen: &mut Vec<String>) -> bool {
		match typ.unkeyed() {
			Typ::Struct(_, fields) => {
				let claimed = self.claims(typ, "Drop") || self.claims(typ, role::LINEAR.path());
				claimed || fields.iter().any(|f| self.is_resource_seen(&f.typ, seen))
			}
			Typ::Array(elem) | Typ::FixedArray(elem, _) => self.is_resource_seen(elem, seen),
			Typ::Map(_, val) => self.is_resource_seen(val, seen),
			Typ::Tuple(fields) => fields.iter().any(|(_, t)| self.is_resource_seen(t, seen)),
			Typ::Enum(name) => {
				if seen.contains(name) {
					return false;
				}
				seen.push(name.clone());
				self.variants_of(typ)
					.iter()
					.any(|v| v.payload.iter().any(|t| self.is_resource_seen(t, seen)))
			}
			_ => false,
		}
	}

	// Whether a type claims `Linear`, or holds something that does.
	pub(crate) fn is_linear(&self, typ: &Typ) -> bool {
		match typ.unkeyed() {
			Typ::Array(elem) | Typ::FixedArray(elem, _) | Typ::Map(_, elem) => self.is_linear(elem),
			t => {
				self.claims(typ, role::LINEAR.path())
					|| t.slots().is_some_and(|ts| ts.iter().any(|t| self.is_linear(t)))
			}
		}
	}

	// Whether a scope must release a value of this type.
	pub(super) fn needs_release(&self, typ: &Typ) -> bool {
		let parts = match &self.types.full(typ.unkeyed()) {
			Typ::FixedArray(elem, _) => self.slot_owns(elem),
			t => t.slots().is_some_and(|ts| ts.iter().any(|t| self.slot_owns(t))),
		};
		let nullable = self.types.nullable(typ).is_some();
		parts || nullable || handle_fns(typ).is_some() || self.is_resource(typ) || self.enum_box(typ)
	}

	// Whether a value is a heap-boxed enum, freed and copied inline.
	pub(super) fn enum_box(&self, typ: &Typ) -> bool {
		self.types.enum_box(typ)
	}

	// Give an owned value its own copy of every buffer it reaches.
	pub(crate) fn unshare(&mut self, val: Value, typ: &Typ) -> Value {
		match typ {
			Typ::Array(elem) => {
				self.cow_array(val, elem);
				if self.slot_owns(elem) {
					let (data, len, stride) = (self.array_data(val), self.array_len(val), self.elem_stride(elem));
					self.repeat(len, |s, i| {
						let off = s.b.ins().imul_imm_s(i, stride);
						let addr = s.b.ins().iadd(data, off);
						let ev = s.load_elem(addr, 0, elem);
						let ev = s.unshare(ev, elem);
						s.store_elem(addr, 0, elem, ev);
					});
				}
				val
			}

			Typ::Map(_, elem) => {
				let map = self.rt_call("map_cow", &[val]).unwrap();
				if self.slot_owns(elem) {
					let len = self.rt_call("map_len", &[map]).unwrap();
					self.repeat(len, |s, i| {
						let slot = s.rt_call("map_slot", &[map, i]).unwrap();
						let ev = s.ld_typ(slot, 0, elem);
						let ev = s.unshare(ev, elem);
						s.st(slot, 0, ev);
					});
				}
				map
			}
			Typ::Str => self.rt_call("str_unshare", &[val]).unwrap(),
			t if let Some(inner) = self.types.nullable(t) => {
				let out = self.b.declare_var(self.int);
				self.b.def_var(out, val);
				self.when(val, |s| {
					let val = s.unshare(val, &inner);
					s.b.def_var(out, val);
				});
				self.b.use_var(out)
			}
			t if self.out_of_line(val, t, "unshare") => val,
			t if self.enum_box(t) => {
				self.owned_payloads(val, t, |s, payload| {
					let pv = s.ld_field(val, payload);
					let pv = s.unshare(pv, &payload.typ);
					s.st(val, payload.off, pv);
				});
				val
			}

			t => {
				for field in &self.types.layout(t).unwrap_or_default().fields {
					let fv = self.ld_field(val, field);
					let fv = self.unshare(fv, &field.typ);
					// an inline Option unshares in place
					if field.words == 1 {
						self.st(val, field.off, fv);
					}
				}
				val
			}
		}
	}

	// Check whether a resource copies through its hook instead of moving.
	pub(super) fn is_copy(&self, typ: &Typ) -> bool {
		match typ {
			Typ::Struct(_, fields) => {
				self.claims(typ, "Copy")
					|| (!self.claims(typ, "Drop")
						&& fields.iter().any(|f| self.is_copy(&f.typ))
						&& fields.iter().all(|f| !self.is_affine(&f.typ)))
			}
			Typ::Array(t) | Typ::Map(_, t) => self.is_copy(t),
			_ => false,
		}
	}

	// Whether a resource is move-only.
	pub(crate) fn is_affine(&self, typ: &Typ) -> bool {
		self.is_resource(typ) && !self.is_copy(typ)
	}

	// Whether a value is a move.
	pub(super) fn handover(&self, val: Value, typ: &Typ) -> bool {
		self.is_affine(typ) || (self.is_copy(typ) && self.temps.contains_key(&val))
	}

	// Transfer ownership of a resource, if required.
	pub fn move_resource(&mut self, e: &Spanned<Expr>, typ: &Typ) -> Result<(), Diagnostic> {
		match self.is_affine(typ) {
			true => self.move_out(e, typ),
			false => Ok(()),
		}
	}

	// Run a type's Drop or Copy hook, if they exist.
	fn run_hook(&mut self, val: Value, typ: &Typ, hook: &str) {
		if let Some(sig) = self.resolve_method(typ, hook) {
			self.emit_call(&sig, &[val]);
		}
	}

	// Settle a struct copy.
	pub(super) fn settle(&mut self, val: Value, dst: Value, typ: &Typ) {
		if self.handover(val, typ) {
			self.untemp(val);
		} else if let Typ::Struct(..) = typ
			&& self.is_copy(typ)
		{
			self.run_hook(dst, typ, "copy");
		}
	}

	// Transfer ownership out of an expression.
	// Projections borrow.
	pub fn move_out(&mut self, e: &Spanned<Expr>, typ: &Typ) -> Result<(), Diagnostic> {
		match &e.0 {
			Expr::Ident(n) if n != "none" => {
				let local = self.local(n, e.1.into_range())?;
				self.move_local(n, &local, e.1.into_range())?;
			}
			// a flow operand rebinds its name
			Expr::Bind { name, .. } if let Some(local) = self.vars.get(name).cloned() => {
				self.move_local(name, &local, e.1.into_range())?;
			}
			// a variant path builds a fresh value
			Expr::Field { tuple, .. } if self.enum_instance(tuple).is_some() => {}
			Expr::Index { .. } | Expr::Slice { .. } | Expr::Field { .. } => {
				return fail(
					format!("cannot move {typ} out of its container"),
					e.1,
					"only an owned binding can be moved, so use it in place",
				);
			}
			_ => {}
		}
		Ok(())
	}

	// Hand a temp to a new owner.
	pub(super) fn untemp(&mut self, val: Value) {
		if let Some(var) = self.temps.remove(&val) {
			self.scopes.iter_mut().for_each(|s| s.retain(|(v, _)| *v != var));
		}
	}

	// Release resource temps made from values past `mark`.
	pub(super) fn drop_temps(&mut self, mark: usize) {
		for (var, typ) in self.scopes.last().cloned().unwrap_or_default().into_iter().rev() {
			let temp = self.temps.iter().find(|(val, owner)| **owner == var && val.index() >= mark);
			if let Some((&val, _)) = temp
				&& self.is_resource(&typ)
				&& !self.is_linear(&typ)
				&& !self.flagged.contains(&var)
			{
				self.untemp(val);
				let val = self.b.use_var(var);
				self.release_value(val, &typ);
			}
		}
	}

	// Emit one release for an owned value.
	pub(super) fn release_value(&mut self, val: Value, typ: &Typ) {
		let typ = typ.unkeyed();
		if let Some(inner) = self.types.nullable(typ) {
			self.when(val, |s| s.release_value(val, &inner));
		} else if let Some((_, release)) = handle_fns(typ) {
			if let Typ::Array(elem) = typ
				&& self.slot_owns(elem)
			{
				let n = self.rt_call("array_owned", &[val]).unwrap();
				let zero = self.b.ins().iconst(self.int, 0);
				self.elems_rc(val, zero, n, elem, false);
			}
			self.rt_call(release, &[val]);
		} else if let Typ::FixedArray(elem, _) = typ
			&& self.slot_owns(elem)
		{
			let elem = (**elem).clone();
			self.each_elem(val, typ, |s, _, ev| s.release_field(ev, &elem));
		} else if self.out_of_line(val, typ, "nested") {
		} else if typ.slots().is_some() {
			if self.is_resource(typ) {
				self.run_hook(val, typ, "drop");
			}
			self.rc_slots(val, typ, false);
		} else if self.enum_box(typ) {
			self.owned_payloads(val, typ, |s, payload| s.rc_field(val, payload, false));
			self.rt_call("free", &[val]);
		}
	}

	// Visit each owned payload field of an enum box under its live tag.
	pub(super) fn owned_payloads(&mut self, val: Value, typ: &Typ, mut f: impl FnMut(&mut Self, &Field)) {
		let (tag, done) = (self.ld_word(val, 0), self.b.create_block());
		for v in self.variants_of(typ) {
			let owned: Vec<_> = (v.payload.into_iter().enumerate())
				.map(|(i, typ)| Field { off: (i as i32 + 1) * 8, words: 1, typ })
				.filter(|field| self.slot_owns(&field.typ))
				.collect();
			if !owned.is_empty() {
				self.on_variant(tag, v.disc, done, |s| owned.iter().for_each(|field| f(s, field)));
			}
		}
		self.enter(done);
	}

	// Release an owned field, freeing an inline value's own block.
	pub(super) fn release_field(&mut self, val: Value, typ: &Typ) {
		self.release_value(val, typ);
		if inline(typ, &self.types).is_some() {
			self.rt_call("free", &[val]);
		}
	}

	// Release or unshare a self-nested struct through a thunk, to stop codegen recursion.
	fn out_of_line(&mut self, val: Value, typ: &Typ, hook: &str) -> bool {
		let Some(full) = self.types.unshed(typ) else {
			return false;
		};

		let sym = oi_symbol(&format!("{}#{hook}", typ.key()));
		if self.module.declarations().get_name(&sym).is_none() {
			self.out.env_drops.push((sym.clone(), full));
		}

		self.extern_call(&sym, &[val], None);
		true
	}

	// Retain (copy in place) or release what a field owns, an inline Option its payload.
	pub(super) fn rc_field(&mut self, base: Value, field: &Field, retain: bool) {
		if !self.slot_owns(&field.typ) {
			return;
		}
		let val = self.ld_field(base, field);
		match (field.words, retain) {
			(1, true) => {
				let val = self.copy_in(val, &field.typ);
				self.st(base, field.off, val);
			}
			(1, false) => self.release_field(val, &field.typ),
			_ => self.owned_payloads(val, &field.typ, |s, payload| s.rc_field(val, payload, retain)),
		}
	}

	// Whether a struct/tuple/array slot holds a value it must release.
	pub(super) fn slot_owns(&self, typ: &Typ) -> bool {
		inline(typ, &self.types).is_some() || self.needs_release(typ)
	}

	// Retain (copy in place) or release the owned elements of an array.
	pub(super) fn elems_rc(&mut self, header: Value, lo: Value, n: Value, elem: &Typ, retain: bool) {
		if !self.slot_owns(elem) {
			return;
		}
		let stride = self.elem_stride(elem);
		let (data, off) = (self.array_data(header), self.b.ins().imul_imm_s(lo, stride));
		let base = self.b.ins().iadd(data, off);
		self.repeat(n, |s, i| {
			let off = s.b.ins().imul_imm_s(i, stride);
			let addr = s.b.ins().iadd(base, off);
			let ev = s.load_elem(addr, 0, elem);
			if retain {
				let v = s.copy_in(ev, elem);
				s.store_elem(addr, 0, elem, v);
			} else {
				s.release_field(ev, elem);
			}
		});
	}

	// Retain (copy in place) or release the owned slots of an aggregate.
	fn rc_slots(&mut self, val: Value, typ: &Typ, retain: bool) {
		let pack = self.types.pack_ret(typ).is_some();
		for field in &self.types.layout(typ).unwrap_or_default().fields {
			match pack && field.typ.by_pointer() {
				true => {
					let slot = self.ld_word(val, field.off);
					self.when(slot, |s| match retain {
						true => {
							let copy = s.copy_bind(slot, &field.typ);
							s.st(val, field.off, copy)
						}
						false => s.release_value(slot, &field.typ),
					});
				}
				false => self.rc_field(val, field, retain),
			}
		}
	}

	// Bind a pattern, a move-only part consuming its subject and dropping the rest.
	pub(super) fn bind_parts(
		&mut self,
		pat: &Spanned<Expr>,
		subject: &Spanned<Expr>,
		val: Value,
		typ: &Typ,
		mutable: Option<bool>,
	) -> Result<(), Diagnostic> {
		let pat = &self.unpromote(pat, typ)?;
		let (layout, binds) = match self.types.layout(typ) {
			Some(layout) if !matches!(pat.0, Expr::Ident(_)) => (layout, self.pat_binds(pat, typ)?),
			_ => Default::default(),
		};
		let moved: Vec<i32> = binds.iter().filter(|b| self.is_affine(&b.1)).map(|b| b.2).collect();
		if moved.is_empty() {
			return self.bind_pat(pat, val, typ, mutable);
		}
		if self.claims(typ, "Drop") {
			return fail(
				format!("cannot move out of {typ}, which claims Drop"),
				subject.1,
				"not movable",
			);
		}

		self.move_resource(subject, typ)?;
		self.untemp(val);
		let pack = self.types.pack_ret(typ).is_some();
		let (taken, rest): (Vec<_>, Vec<_>) = layout.fields.iter().partition(|f| moved.contains(&f.off));
		for field in taken.iter().filter(|f| f.words == 1 && !pack) {
			let fv = self.ld_typ(val, field.off, &field.typ);
			let fv = self.unbox_ret(fv, &field.typ);
			self.st(val, field.off, fv);
		}

		self.bind_pat(pat, val, typ, mutable)?;
		rest.iter().for_each(|field| self.rc_field(val, field, false));
		Ok(())
	}

	// Release (or retain in place) what a box owns, as its descriptor's thunk.
	pub(crate) fn release_box(&mut self, val: Value, layout: &Typ, retain: bool) {
		match layout {
			Typ::Tuple(_) => self.rc_slots(val, layout, retain),
			_ => self.release_value(val, layout),
		}
	}

	// The address of a box's trace descriptor symbol.
	pub(super) fn trace_desc(&mut self, name: &str, typ: &Typ) -> Value {
		if self.desc_data(name, typ).is_none() {
			return self.b.ins().iconst(self.int, 0);
		}
		self.data_addr(&oi_symbol(&format!("{name}#trace")))
	}

	// Define a descriptor on first use.
	fn desc_data(&mut self, name: &str, typ: &Typ) -> Option<DataId> {
		if let Some(&id) = self.out.descs.get(name) {
			return Some(id);
		}

		let slots = self.types.layout(typ).expect("box layout").fields;

		if !self.is_resource(typ) && !slots.iter().any(|f| self.slot_owns(&f.typ)) {
			return None;
		}

		let sym = oi_symbol(&format!("{name}#trace"));
		let id = self
			.module
			.declare_data(&sym, Linkage::Local, false, false)
			.expect("declare trace");
		self.out.descs.insert(name.to_string(), id);

		let reaches_ref = slots.iter().any(|f| cyclic(&f.typ, &self.types, &mut vec![]));
		let mut words = vec![0i64, reaches_ref as i64, 0, 0];
		let mut relocs = Vec::new();

		for Field { off, typ: t, .. } in &slots {
			let (kind, child) = if let Some((_, release)) = handle_fns(t) {
				let kind = match release {
					"array_release" if cyclic(t, &self.types, &mut vec![]) => SlotKind::Refs,
					"array_release" if matches!(t, Typ::Array(elem) if self.slot_owns(elem)) => SlotKind::Elems,
					"array_release" => SlotKind::Array,
					"map_release" => SlotKind::Map,
					"str_release" => SlotKind::Str,
					_ => SlotKind::Ref,
				};

				let child = match (kind, t) {
					(SlotKind::Elems, _) => self.desc_data(&t.key(), &Typ::Tuple(vec![(None, t.clone())])),
					(SlotKind::Refs, Typ::Array(elem)) if let Typ::Struct(n, _) = &**elem => self.desc_data(n, elem),
					_ => None,
				};

				(kind, child)
			} else if let Typ::Struct(n, _) = t
				&& let Some(child) = self.desc_data(n, t)
			{
				(SlotKind::Struct, Some(child))
			} else {
				continue;
			};

			words[0] += 1;
			words.push(*off as i64 | kind as i64);

			if matches!(kind, SlotKind::Struct | SlotKind::Elems | SlotKind::Refs) {
				relocs.extend(child.map(|child| (words.len() * 8, child)));
				words.push(0);
			}
		}

		let mut desc = DataDescription::new();
		// TODO: get this offset dynamically like rustc does
		desc.set_align(8);
		desc.define(words.iter().flat_map(|w| w.to_le_bytes()).collect());

		for (off, child) in relocs {
			let gv = self.module.declare_data_in_data(child, &mut desc);
			desc.write_data_addr(off as u32, gv, 0);
		}

		// clone `any` and map values, hash and compare map keys
		let hooks = match name.split_once(' ') {
			Some(("key", _)) => 4,
			Some(("any" | "map", _)) => 2,
			_ => 1,
		};
		for (off, hook) in [(16, "release"), (24, "copy"), (0, "hash"), (8, "eq")].into_iter().take(hooks) {
			let thunk = oi_symbol(&format!("{name}#{hook}"));
			let mut sig = self.module.make_signature();
			sig.params.push(AbiParam::new(self.int));
			let id = self.module.declare_function(&thunk, Linkage::Local, &sig).unwrap();
			let f = self.module.declare_func_in_data(id, &mut desc);
			desc.write_function_addr(off, f);
			self.out.env_drops.push((thunk, typ.clone()));
		}

		self.module.define_data(id, &desc).expect("define trace");
		Some(id)
	}

	// Register a producer's fresh handle with the innermost scope.
	pub(super) fn temp(&mut self, val: Value, typ: &Typ) {
		if self.needs_release(typ) {
			let var = self.b.declare_var(self.int);
			self.b.def_var(var, val);
			self.temps.insert(val, var);
			self.own_local(var, typ);
		}
	}

	// Move a value into a fresh rc box, a non-struct T as its slot.
	pub(super) fn box_value(&mut self, ptr: Value, typ: &Typ) -> Value {
		let (key, shape) = match typ {
			Typ::Struct(name, _) => (name.clone(), typ.clone()),
			Typ::Tuple(fs) if !fs.is_empty() => (typ.key(), typ.clone()),
			t => (t.key(), Typ::Tuple(vec![(None, t.clone())])),
		};
		let descv = self.trace_desc(&key, &shape);
		let layout = self.types.layout(&shape).expect("box layout");
		let boxp = self.rc_alloc(layout.size.into(), &[descv]);
		match typ.slots() {
			Some(_) => _ = self.fixed_move(boxp, ptr, &Typ::Int(64), layout.size as usize / 8, true),
			None => self.st(boxp, 0, ptr),
		}
		boxp
	}

	// An rc'd `any`, with typeid and payload.
	pub(super) fn any_box(&mut self, id: Value, val: Value, typ: &Typ) -> Value {
		let desc = self.any_desc(typ);
		let boxp = self.rc_alloc(8 + elem_size(typ).max(8), &[desc]);
		let val = self.copy_in(val, typ);
		self.store_slots(boxp, &[id, val]);
		self.temp(boxp, &Typ::Any);
		boxp
	}

	// An `any` lent to a read-only param, built in the frame around the caller's value.
	pub(super) fn lent_any(&mut self, arg: &Spanned<Expr>) -> Result<Value, Diagnostic> {
		let (val, typ) = self.lower(arg, Some(&Typ::Any))?;
		// box move-only and large values on the heap
		if typ == Typ::Any || self.is_affine(&typ) || elem_size(&typ) > 8 {
			self.move_resource(arg, &typ)?;
			return Ok(self.coerce(val, &typ, &Typ::Any, arg.1)?.0);
		}
		let (desc, id) = (self.any_desc(&typ), self.typeid_of(&typ));
		Ok(self.lent_block(&[desc], &[id, val]))
	}

	pub(super) fn any_desc(&mut self, typ: &Typ) -> Value {
		let slots = Typ::Tuple(vec![(None, Typ::ISize), (None, typ.clone())]);
		self.trace_desc(&format!("any {}", typ.key()), &slots)
	}

	// A frame block laid out like an rc'd one, with an immortal count.
	pub(super) fn lent_block(&mut self, head: &[Value], vals: &[Value]) -> Value {
		let words = head.len() as i64 + 1;
		let rc = self.b.ins().iconst(self.int, runtime::IMMORTAL);
		let base = self.frame_slots(&[head, &[rc], vals].concat());
		self.b.ins().iadd_imm_s(base, words * 8)
	}

	// A fresh rc'd block of `bytes`.
	pub(super) fn rc_alloc(&mut self, bytes: i64, head: &[Value]) -> Value {
		let words = head.len() as i64 + 1;
		let base = self.call_alloc_bytes(bytes + words * 8);
		let one = self.b.ins().iconst(self.int, 1);
		self.store_slots(base, &[head, &[one]].concat());
		self.b.ins().iadd_imm_s(base, words * 8)
	}

	// Declare a named binding that owns its value.
	pub fn bind_local(&mut self, name: &str, val: Value, typ: Typ, mutable: bool) {
		let addr = mutable && self.addressed.contains(name);
		let (val, owned) = match addr {
			true => (self.box_value(val, &typ), Typ::Ref(Box::new(typ.clone()))),
			false => (val, typ.clone()),
		};
		let var = self.b.declare_var(self.b.func.dfg.value_type(val));
		self.b.def_var(var, val);
		self.own_local(var, &owned);
		if addr {
			self.aliases.push(var);
		}
		let mut local = Local::plain(var, typ, mutable);
		local.boxed = addr && local.typ.slots().is_none();
		self.vars.insert(name.to_string(), local);
	}

	// Make the innermost scope responsible for releasing a variable.
	pub fn own_local(&mut self, var: Variable, typ: &Typ) {
		if self.needs_release(typ) {
			self.scopes.last_mut().expect("scope").push((var, Rc::new(typ.clone())));
		}
	}

	// Emit releases for every scope deeper than `depth`, running its defers first.
	pub(super) fn release_scopes(&mut self, depth: usize, ret: Option<TypedVal>) -> Result<(), Diagnostic> {
		let owned = self.scopes.clone();
		for s in (depth..self.scopes.len()).rev() {
			for i in (0..self.defers[s].len()).rev() {
				let d = self.defers[s][i].clone();
				self.run_defer(d, ret.as_ref())?;
			}

			for i in (0..self.scopes[s].len()).rev() {
				let (var, t) = self.scopes[s][i].clone();
				if self.is_linear(&t) {
					let named = self.linear.iter().find(|(v, _)| *v == var);
					let (what, span) = named.map_or(("a temporary".into(), Span::default()), |(_, (n, s))| {
						(format!("`{n}`"), *s)
					});
					return fail(
						format!("{what} is linear and must be consumed"),
						span,
						"move it into a fn that consumes it",
					);
				}

				let v = self.b.use_var(var);
				match self.flagged.contains(&var) {
					true => {
						self.when(v, |s| s.release_value(v, &t));
						let null = self.b.ins().iconst(self.int, 0);
						self.b.def_var(var, null);
					}
					false => self.release_value(v, &t),
				}
			}
		}

		// statics outlive main for threads still reading them, only freed by the leak checker
		if depth == 0 && !self.statics.is_empty() {
			let checked = self.rt_call("leak_check", &[]).unwrap();
			self.when(checked, |s| {
				for local in s.statics.clone() {
					let val = s.read_local(&local);
					s.release_field(val, &local.typ);
				}
			});
		}

		self.scopes = owned;
		Ok(())
	}

	// An armed defer runs only if its flag was set.
	pub(super) fn defer(&mut self, label: &Option<String>, body: &Spanned<Expr>, when: When, armed: bool) -> TypedVal {
		let armed = (armed || label.is_some()).then(|| {
			let (flag, one) = (self.b.declare_var(self.int), self.b.ins().iconst(self.int, 1));
			self.b.def_var(flag, one);
			flag
		});
		let (body, vars) = (body.clone(), self.vars.clone());
		self.defers.last_mut().expect("scope").push(Defer {
			body,
			vars,
			when,
			armed,
			label: label.clone(),
			depth: self.scopes.len() - 1,
		});
		self.unit_value()
	}

	pub(super) fn cancel(&mut self, label: &str, span: Span) -> Result<TypedVal, Diagnostic> {
		let named = self.defers.iter().flatten().rev().find(|d| d.label.as_deref() == Some(label));
		let Some(flag) = named.and_then(|d| d.armed) else {
			return fail(format!("no `defer :{label}` to cancel"), span, "not in scope");
		};
		let zero = self.b.ins().iconst(self.int, 0);
		self.b.def_var(flag, zero);
		Ok(self.unit_value())
	}

	// `$` is the returned value / error.
	pub(super) fn run_defer(&mut self, mut d: Defer, ret: Option<&TypedVal>) -> Result<(), Diagnostic> {
		// only a defer that always runs may move its scope's locals
		let owner = if d.when == When::Always && d.armed.is_none() {
			d.depth
		} else {
			usize::MAX
		};

		// unarmed paths never def the flag, so it reads 0. disarm for the next loop iteration
		if let Some(flag) = d.armed.take() {
			let armed = self.b.use_var(flag);
			return self.when(armed, |s| {
				let zero = s.b.ins().iconst(s.int, 0);
				s.b.def_var(flag, zero);
				s.run_defer(d, ret)
			});
		}
		let mut dollar = ret.cloned();
		let mut join = None;
		if d.when != When::Always {
			let Some((val, typ)) = ret else { return Ok(()) };
			let Some((inner, err)) = self.fallible_split(typ) else {
				let kw = if d.when == When::Ok { "and" } else { "or" };
				let msg = format!("`defer {kw}` needs a fn returning `?T`/`!T`");
				return fail(msg, d.body.1, "this fn cannot fail");
			};
			let tag = self.enum_tag(typ, *val);
			let is_happy = self.b.ins().icmp_imm_s(IntCC::Equal, tag, err.is_none() as i64);
			let (run, after) = (self.b.create_block(), self.b.create_block());
			match d.when {
				When::Ok => self.b.ins().brif(is_happy, run, &[], after, &[]),
				_ => self.b.ins().brif(is_happy, after, &[], run, &[]),
			};
			self.b.seal_block(run);
			self.b.switch_to_block(run);
			dollar = Some(match (d.when, err) {
				(When::Ok, _) => (self.flow_payload(*val, typ, &inner), inner),
				(_, Some(e)) => (self.flow_err(*val, typ, &e), e),
				_ => self.unit_value(),
			});
			join = Some(after);
		}
		let dollar = dollar.or_else(|| self.dollar.clone());
		let saved = (
			std::mem::replace(&mut self.vars, d.vars.into()),
			std::mem::take(&mut self.loops), // `break` must not reach an enclosing loop
			self.deferring.replace(owner),
			std::mem::replace(&mut self.dollar, dollar),
		);
		let out = self.scoped(|s| s.block_tail(std::slice::from_ref(&d.body), None).map(|_| Some(s.unit_value())));
		(self.vars, self.loops, self.deferring, self.dollar) = saved;
		if let Some(after) = join {
			self.enter(after);
		}
		out.map(drop)
	}

	// Transfer ownership of a local binding.
	pub fn move_local(&mut self, name: &str, local: &Local, span: Range<usize>) -> Result<Value, Diagnostic> {
		let depth = self.scopes.iter().position(|s| s.iter().any(|(v, _)| *v == local.var));
		if self.deferring.is_some_and(|owner| depth.is_some_and(|d| d != owner)) {
			return Err(
				Diagnostic::new("cannot move a local out of a defer body", span).with_label("runs on every exit")
			);
		}

		let val = self.read_local(local);
		if self.needs_release(&local.typ) {
			let depth = depth.ok_or_else(|| {
				Diagnostic::new(format!("cannot move `{name}`, it is borrowed here"), span.clone())
					.with_label("only an owned binding can be moved")
					.with_note("a `move x: T` param or a `loop move x` bind owns its value")
			})?;

			// nulled until its own statement assigns it back
			if self.reinit == Some(local.var) && !local.boxed {
				let null = self.b.ins().iconst(self.int, 0);
				self.b.def_var(local.var, null);
				self.flagged.push(local.var);
			} else if let Some(frame) = self.loops.iter().rfind(|f| f.top.is_some())
				&& depth < frame.depth
			{
				return Err(
					Diagnostic::new(format!("cannot move `{name}` out of the enclosing loop"), span)
						.with_label("would be moved again on the next iteration"),
				);
			}
			self.scopes[depth].retain(|(v, _)| *v != local.var);
		}
		self.vars.move_out(name, span, depth);
		Ok(val)
	}

	// End a reached branch in its own tail, noting what it still owns.
	pub(super) fn branch_tail(&mut self, owned: &Owned, tails: &mut Vec<(Block, Owned)>, reached: bool) -> Block {
		let tail = self.b.create_block();
		let kept = std::mem::replace(&mut self.scopes, owned.clone());
		if reached {
			tails.push((tail, kept));
		}
		tail
	}

	// A binding moved on some paths is nulled there and drops at scope exit.
	pub(super) fn join_moves(&mut self, owned: Owned, tails: Vec<(Block, Owned)>, merge: Block) {
		let has = |s: &Owned, var| s.iter().flatten().any(|(v, _)| *v == var);
		let moved = |var| has(&owned, var) && tails.iter().any(|(_, s)| !has(s, var));
		for (tail, s) in &tails {
			self.b.switch_to_block(*tail);
			self.b.seal_block(*tail);
			for (var, _) in owned.iter().flatten().filter(|(v, _)| !has(s, *v)) {
				let null = self.b.ins().iconst(self.int, 0);
				self.b.def_var(*var, null);
				self.flagged.push(*var);
			}
			self.b.ins().jump(merge, &[]);
		}
		self.vars.retain(|_, l| !moved(l.var));
		self.scopes = owned;
	}

	// A bind takes its own copy.
	pub(crate) fn copy_bind(&mut self, val: Value, typ: &Typ) -> Value {
		if self.handover(val, typ) || typ.slots().is_some() && self.temps.contains_key(&val) {
			self.untemp(val);
			return val;
		}
		match typ.unkeyed() {
			Typ::FixedArray(elem, n) => {
				let dst = self.stack_slot((*n as i64 * self.elem_stride(elem)) as u32);
				self.fixed_move(dst, val, elem, *n, false)
			}
			t if let Some(layout) = self.types.layout(t) => {
				let dst = self.stack_slot(layout.size);
				self.copy_struct(val, dst, typ)
			}
			_ => self.copy_in(val, typ),
		}
	}
}

// A generic instance's base name
// ex: `Box[int]` -> `Box`.
pub(crate) fn base_name(name: &str) -> &str {
	match name.strip_prefix('[') {
		Some(rest) if rest.starts_with(']') => "array",
		Some(rest) if !rest.starts_with(|c: char| c.is_ascii_digit()) => "map",
		_ if name.starts_with("fn(") => "fn",
		_ => name.split('[').next().unwrap_or(name),
	}
}

// The bindings owned by each scope.
pub(super) type Owned = Vec<Vec<(Variable, Rc<Typ>)>>;

// An inline value's element type and count within its owner.
pub(super) fn inline(typ: &Typ, types: &TypeCtx) -> Option<(Typ, usize)> {
	match typ.unkeyed() {
		Typ::FixedArray(elem, n) => Some(((**elem).clone(), *n)),
		t => Some((Typ::Int(64), types.layout(t)?.size as usize / 8)),
	}
}

// The runtime share/release fns for rc'd types.
pub(super) fn handle_fns(typ: &Typ) -> Option<(&'static str, &'static str)> {
	match typ {
		Typ::Array(_) => Some(("array_share", "array_release")),
		Typ::Str => Some(("str_share", "str_release")),
		Typ::Map(..) => Some(("map_share", "map_release")),
		Typ::Fn(..) | Typ::Closure(..) => Some(("ref_share", "ref_release")),
		Typ::Annotated(a, t) if helpers::is_isolated(a) => handle_fns(t),
		Typ::Ref(_) | Typ::Any | Typ::Trait(_) | Typ::Error => Some(("ref_share", "ref_release")),
		t if opt_ref(t) => Some(("ref_share", "ref_release")),
		t => handle_fns(t.newtype()?),
	}
}

// Whether a slot can hold a ref back into the box graph, skipping structs already `seen`.
fn cyclic(typ: &Typ, types: &TypeCtx, seen: &mut Vec<String>) -> bool {
	let is_ref = |t: &Typ| handle_fns(t).is_some_and(|(_, release)| release == "ref_release");
	match typ {
		Typ::Struct(n, _) if !seen.contains(n) => {
			seen.push(n.clone());
			types
				.layout(typ)
				.unwrap_or_default()
				.fields
				.iter()
				.any(|f| cyclic(&f.typ, types, seen))
		}
		Typ::Array(elem) => is_ref(elem) || matches!(**elem, Typ::Struct(..)) && cyclic(elem, types, seen),
		t => is_ref(t),
	}
}

// Whether `typ` is a `?^T`, `?fn` or `?Error`.
fn opt_ref(typ: &Typ) -> bool {
	let Typ::Enum(n) = typ else { return false };
	n.strip_prefix(role::OPTION.path())
		.is_some_and(|args| args.starts_with("[^") || args.starts_with("[fn(") || args == "[Error]")
}
