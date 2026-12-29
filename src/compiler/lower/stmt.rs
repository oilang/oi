use super::*;

impl<'a, M: Module> Translator<'a, M> {
	// Evaluate a block of statements, returning the final value.
	// Returns None if the block diverged (every path returned/broke).
	pub fn block(&mut self, stmts: &[Spanned<Expr>]) -> Result<Option<TypedVal>, Diagnostic> {
		self.block_tail(stmts, None)
	}

	// Coerces a bare trailing expression against `tail`.
	pub fn block_tail(&mut self, stmts: &[Spanned<Expr>], tail: Option<&Typ>) -> Result<Option<TypedVal>, Diagnostic> {
		let stmts = &*self.placed(stmts);
		let mut last = self.unit_value();

		for (i, stmt) in stmts.iter().enumerate() {
			let want = i + 1 == stmts.len();
			let mark = self.b.func.dfg.num_values();
			let stmt_target = if want { tail } else { None };
			let zeroed;
			let stmt = match &stmt.0 {
				Expr::Claim(Claim { typ, traits, .. }) => {
					let annot = Some(Box::new((TypeExpr::Name(traits[0].0.clone()), stmt.1)));
					zeroed = (
						Expr::Bind {
							mutable: true,
							name: typ.clone(),
							typ: annot,
							value: None,
						},
						stmt.1,
					);
					&zeroed
				}
				Expr::Bind { name, value: Some(v), .. } if let (_, _, (Expr::Fn(f), at)) = Expr::peel_meta(v) => {
					let written = Box::new((Expr::Ident(display_name(&f.name).into()), *at));
					zeroed = crate::ast::bind(name, (Expr::Resolved(f.name.clone(), written), *at));
					&zeroed
				}
				Expr::Assign { .. } if let Some(member) = self.through_with(stmt)? => {
					zeroed = member;
					&zeroed
				}
				Expr::Assign { key, value } if stmt.0.assign_name().is_none() => {
					zeroed = crate::ast::assign(*key.clone(), None, *value.clone(), stmt.1);
					&zeroed
				}
				Expr::PatBind { pat, value, mutable }
					if let Expr::Propagate(subject) = &value.0
						&& crate::ast::refutable(pat) =>
				{
					let Some((_, None)) = self.ret.as_ref().and_then(|(ret, _)| self.fallible_split(ret)) else {
						return fail("a miss propagates as `none`", value.1, "needs a `?T` fn, or use `or`");
					};
					let body = vec![(Expr::Return(Some(Box::new(place("none", None, value.1)))), stmt.1)];
					let (pat, value, mutable) = (pat.clone(), subject.clone(), *mutable);
					let value = Box::new((Expr::PatBind { pat, value, mutable }, stmt.1));
					zeroed = (Expr::OrElse { value, body }, stmt.1);
					&zeroed
				}
				Expr::AndThen { .. } | Expr::OrElse { .. } if let Some(guard) = control::bind_and(stmt)? => {
					zeroed = guard;
					&zeroed
				}
				_ => stmt,
			};

			match &stmt.0 {
				Expr::Bind { mutable, name, typ, value } => {
					// spliced definitions
					if let Some((_, _, (def, at))) = value.as_deref().map(Expr::peel_meta)
						&& let Some(def) = def.def_name()
					{
						let mut params = self.types.type_params.clone();
						params.insert(name.clone(), self.types_at(*at).named(def, *at)?);
						self.types.type_params = Box::leak(Box::new(params));
						continue;
					}

					// type aliases
					if !*mutable
						&& typ.is_none()
						&& let Some(v) = value
						&& let Some(te) = match &v.0 {
							Expr::Call { name, args: [arg], .. }
								if !self.vars.contains_key(name) && self.qualify(name) == "core::type" =>
							{
								Some(TypeExpr::Infer(Box::new(arg.clone())))
							}
							Expr::Call { name, .. }
								if (self.funcs.get(self.qualify(name).as_ref()))
									.is_some_and(|f| f.ret == Typ::TypeId) =>
							{
								Some(TypeExpr::Value(v.clone()))
							}
							e => TypeExpr::from_expr(e),
						}
						&& let Ok(aliased) = self.resolve_local(&te, v.1)
					{
						let mut params = self.types.type_params.clone();
						params.insert(name.clone(), aliased);
						self.types.type_params = Box::leak(Box::new(params));
						continue;
					}

					// comp-known locals
					let (scope, outer) = (self.types.scope, self.types.consts.map);
					let (key, landed) = (scope.qualify_name(name), scope.const_bind(&stmt.0, outer));
					if landed.is_some() || outer.contains_key(&key) {
						let mut consts = outer.clone();
						consts.remove(&key);
						consts.extend(landed);
						self.types.consts.map = Box::leak(Box::new(consts));
					}

					if *mutable {
						check_reserved(name, stmt.1)?;
					}

					let annot = typ.as_ref().map(|(t, span)| self.resolve_local(t, *span)).transpose()?;
					if !*mutable && matches!(value, Some((Expr::AnonFn { .. }, _))) {
						self.self_name = Some(name.clone());
					}

					// uninit binds
					let elem = match &annot {
						Some(Typ::FixedArray(elem, _)) => Some(&**elem),
						annot => annot.as_ref(),
					};
					let uninit = matches!(value.as_deref(), Some((Expr::Range { start: None, end: None, .. }, _)))
						&& elem.is_some_and(|elem| elem.int_bits().is_some() || matches!(elem, Typ::Float(_)));
					let value = value.as_ref().filter(|_| !uninit);

					let (val, typ) = match (value, annot) {
						(None, Some(Typ::FixedArray(elem, len))) if uninit => {
							let size = len as i64 * self.elem_stride(&elem);
							(self.stack_slot(size as u32), Typ::FixedArray(elem, len))
						}
						(Some(value), Some(target)) => {
							let keeping = self.kept.contains(name).then(|| target.clone());
							let saved = std::mem::replace(&mut self.keeping, keeping);
							let val = self.check_typed(value, &target, "does not match the declared type");
							self.keeping = saved;
							(val?, target)
						}
						(Some(value), None)
							if matches!(
								value.0,
								Expr::Index { .. } | Expr::Slice { .. } | Expr::Cast { .. } | Expr::Field { .. }
							) =>
						{
							self.lower(value, stmt_target)?
						}
						(Some(value), None) => {
							let (val, typ) = self.expr(value)?;
							// header binds test the error slot instead
							let call = matches!(
								value.0,
								Expr::Call { .. } | Expr::MethodCall { .. } | Expr::Apply { .. }
							);
							if call && stmt_target.is_none() && self.trailing(&typ).is_some() {
								let msg = format!("one name can't bind {typ}, it would hide the error");
								let note = "unwrap it with `?` or `or`, or bind both, `n, err := ...`";
								return fail(msg, stmt.1, "fallible pack").map_err(|d| d.with_note(note));
							}
							(val, typ)
						}
						(None, Some(target)) => {
							if matches!(target, Typ::Ref(_)) {
								let msg = "a reference must be initialized (`?^T` for an optional one)";
								return fail(msg, stmt.1, "no zero value for `^T`");
							}
							// a nozero binding starts unassigned, and stays unreadable until assigned
							if self.nozero(&target).is_some() {
								self.slots.push(name.clone());
							}
							(self.zero(&target), target)
						}
						(None, None) => unreachable!("binding has neither a type nor a value"),
					};

					if name == CTX && typ.ctx_path(crate::compiler::CONTEXT).is_none() {
						return fail(
							format!("`ctx` can't be {typ}"),
							stmt.1,
							"needs `Context` or a struct embedding one",
						);
					}
					self.self_name = None;

					if let Some(v) = value {
						if matches!(v.0, Expr::Bind { .. }) && (self.is_affine(&typ) || self.is_linear(&typ)) {
							return fail(
								format!("`{typ}` is move-only, so `{name}` can't copy it"),
								stmt.1,
								"grouped here",
							);
						}
						self.move_resource(v, &typ)?;
					}

					// top-level binds
					if *mutable && self.script && self.scopes.len() == 1 {
						let linear = self.is_linear(&typ);
						let cell = match self.out.repl.as_mut() {
							Some(repl) if !linear => {
								let cell = Box::leak(Box::new(0i64));
								*cell = &raw mut *cell as i64;
								repl.push((name.clone(), *cell, typ.clone()));
								let addr = self.b.ins().iconst(self.int, *cell);
								Some(self.static_local(addr, typ.clone()))
							}
							None if self.world.statics.contains_key(name) => self.vars.get(name).cloned(),
							_ => None,
						};

						if let Some(local) = cell.filter(|l| l.stat && l.typ == typ) {
							if value.is_none() {
								self.temp(val, &typ);
							}
							let val = self.copy_in(val, &typ);
							self.untemp(val);
							self.write_local(&local, val);
							if self.out.repl.is_none() {
								self.statics.push(local.clone());
							}
							self.vars.insert(name.clone(), local);
							continue;
						}
					}

					// zeros are already owned
					let final_val = match value.is_none() {
						true => val,
						false => self.copy_bind(val, &typ),
					};
					let linear = self.is_linear(&typ);

					// `:=` always declares a fresh binding, shadowing any earlier ones
					self.hover(stmt.1.into_range(), name, |name| format!("{name}: {typ}"));
					self.bind_local(name, final_val, typ, *mutable);
					if linear {
						self.linear.push((self.vars[name].var, (name.clone(), stmt.1)));
					}

					// empty a nested write's map slot, so its temp writes the map in place
					if let Some(base) = value
						&& *name == crate::ast::base_temp(base.1)
						&& let typ @ Typ::Map(..) = self.vars[name].typ.clone()
					{
						let (null, held) = (self.b.ins().iconst(self.int, 0), format!("$taken{}", self.vars.len()));
						self.hidden_local(held.clone(), null, typ);
						let assign = crate::ast::assign((**base).clone(), None, (Expr::Ident(held), base.1), base.1);
						self.block_tail(&[assign], Some(&Typ::unit()))?;
					}
				}

				// pattern bindings
				Expr::PatBind { pat, value, mutable: mutable @ Some(_) }
					if let Expr::Tuple(slots) = &pat.0
						&& let [(_, bind), (_, (Expr::Ident(flag), _))] = &slots[..]
						&& crate::ast::refutable(bind)
						&& !matches!(self.type_of(value)?, Typ::Tuple(_)) =>
				{
					let (pat, value, mutable) = (Box::new(bind.clone()), value.clone(), *mutable);
					let guard = (Expr::PatBind { pat, value, mutable }, stmt.1);
					let kept = control::kept_binds(&guard, None, &crate::ast::bound_names(bind), Some(flag));
					return self.block_tail(&[kept, stmts[i + 1..].to_vec()].concat(), tail);
				}
				Expr::PatBind { pat, value, mutable } => {
					let (mut ptr, mut typ) = match &pat.0 {
						Expr::Tuple(names) if let Some(typed) = self.typed_names(value, names.len())? => typed,
						// split patterns
						Expr::Tuple(names)
							if names.len() == 2
								&& !matches!(&value.0, Expr::Slice { range: Some(range), .. } if range.0.split(range.1).is_some()) =>
						{
							let (val, typ) = self.take_operand(value, None)?;
							self.regroup(val, typ, value.1)?
						}
						_ => self.expr(value)?,
					};

					if let Expr::Tuple(names) = &pat.0 {
						(ptr, typ) = self.span_names(value, (ptr, typ), names.len())?;
					}
					if i + 1 == stmts.len() && !self.is_affine(&typ) {
						last = (ptr, typ.clone());
					}
					self.bind_parts(pat, value, ptr, &typ, *mutable)?;
				}

				Expr::Assign { key: (Expr::Ident("_"), _), value } => last = self.expr(value)?,
				Expr::Assign { value, .. } | Expr::DerefAssign { value, .. } => {
					let ((Expr::DerefAssign { name, .. }, _) | (_, Some(name))) = (&stmt.0, stmt.0.assign_name())
					else {
						return fail("only a name can be assigned", stmt.1, "not a name");
					};
					let deref = matches!(stmt.0, Expr::DerefAssign { .. });
					let mutation = if deref { Mutation::DerefAssign } else { Mutation::Assign };
					let moved = |s: &Self| !deref && !s.vars.contains_key(name);

					// let moved mutable bindings be reassignable in the scope that owns them
					let revived = self.vars.moved.get(name).filter(|(_, local, depth)| {
						moved(self) && local.mutable && depth.is_none_or(|d| d + 1 == self.scopes.len())
					});
					let mut local = match revived {
						Some((_, local, _)) => local.clone(),
						None => self.mutable_local(name, stmt.1.into_range(), mutation)?,
					};
					self.wrote(name);

					if deref {
						let typ = self.pointee(&local.typ, stmt.1)?;
						let var = self.b.declare_var(self.int);
						let handle = self.read_local(&local);
						self.b.def_var(var, handle);
						local = Local {
							boxed: typ.slots().is_none(),
							..Local::plain(var, typ, true)
						};
					}

					let fresh = |s: &Self| moved(s) || s.flagged.contains(&local.var);
					self.appending = Some(stmt.1);

					let outer = self.reinit.replace(local.var);
					let (val, typ) = match self.types.option_inner(&local.typ) {
						Some(inner) if self.enum_box(&local.typ) && !self.slot_owns(&inner) => {
							let (val, typ) = self.lower(value, Some(&local.typ))?;
							if typ == inner && !fresh(self) {
								self.reinit = outer;
								let (some, dst) = (self.b.ins().iconst(self.int, 1), self.read_local(&local));
								self.store_slots(dst, &[some, val]);
								continue;
							}
							self.coerce(val, &typ, &local.typ, value.1)?
						}
						_ => self.check_expr(value, &local.typ)?,
					};

					self.reinit = outer;
					if typ != local.typ {
						return fail(
							format!("cannot assign {typ} to `{name}`, which is {}", local.typ),
							value.1,
							"type mismatch",
						);
					}

					let action = format!("stored in `{name}`");
					escape_from(&typ, self.vars.depth(name) + 1, value.1.into_range(), &action)?;
					self.move_resource(value, &typ)?;
					self.slots.retain(|s| s != name);

					if fresh(self) {
						let old = self.read_local(&local);
						if self.scopes.iter().flatten().any(|(var, _)| *var == local.var) {
							self.when(old, |s| s.release_value(old, &typ));
						} else if let Some((.., Some(depth))) = self.vars.moved.get(name) {
							let owned = match local.boxed {
								true => Typ::Ref(Box::new(typ.clone())),
								false => typ.clone(),
							};
							self.scopes[*depth].push((local.var, owned.into()));
						}

						let new = self.copy_bind(val, &typ);
						self.write_local(&local, new);
						self.vars.insert(name.clone(), local);
					} else if typ.slots().is_some() {
						let dst = self.read_local(&local);
						let resource = self.is_resource(&typ);
						if resource {
							self.release_value(dst, &typ);
						}
						self.assign_slots(val, dst, &typ, !resource);
						self.settle(val, dst, &typ);
					} else {
						let val = self.copy_in(val, &typ);
						let old = self.read_local(&local);
						self.write_local(&local, val);
						self.release_value(old, &typ);
					}
				}

				Expr::IndexAssign { name, field, index, value } => {
					let local = self.mutable_local(name, stmt.1.into_range(), Mutation::IndexAssign)?;
					let collection = place(name, field.as_ref(), stmt.1);
					let (ptr, typ) = self.expr(&collection)?;
					let peeled = self.peeled(&local.typ);

					if let Typ::Map(k, v) = typ.clone()
						&& (field.is_none() || matches!(peeled, Typ::Struct(..)))
					{
						let (k, v) = (*k, *v);
						let (tag, key_bits) = self.map_key(index, &k)?;
						let val = self.stored(value, &v, &format!("{v} value of map"), "a map")?;
						let val = self.copy_in(val, &v);
						let val_bits = self.map_bits(val);
						let ptr = self.map_rt("set", ptr, tag, key_bits, &[val_bits]);

						// the cow'd map goes back where it was read from
						match (field, &peeled) {
							(Some(field), Typ::Struct(sname, fields)) => {
								let (path, idx, _) = self.struct_field(sname, fields, field, stmt.1)?;
								let base = self.read_local(&local);
								let (owner, layout) = self.follow(base, &peeled, &path);
								self.st_field(owner, &layout.fields[idx], ptr);
							}
							_ => self.write_local(&local, ptr),
						}

						continue;
					}

					let (ptr, typ) = self.deref(ptr, &typ);
					let (key, typ) = (typ.keyed().map(|(k, _)| k), typ.unkeyed().clone());

					// span writes
					if let Typ::Array(elem) | Typ::FixedArray(elem, _) = &typ
						&& let Ok(ityp) = self.type_of(index)
						&& (is_range(&ityp) || scatter_read(&ityp).is_some())
					{
						let (op, rhs) = match &value.0 {
							Expr::Binary(op, read, rhs) if matches!(&read.0, Expr::Index { index: at, .. } if at.1 == index.1) => {
								(Some(*op), &**rhs)
							}
							_ => (None, &**value),
						};
						let zip = self.type_of(rhs).is_ok_and(|t| t != **elem);
						let scatter = matches!(ityp, Typ::Array(_));
						let set = crate::ast::span_set(collection, *index.clone(), op, rhs.clone(), zip, scatter);
						self.expr(&set)?;
						continue;
					}

					let elem = match &typ {
						Typ::Array(e) | Typ::FixedArray(e, _) => (**e).clone(),
						Typ::Str => {
							return fail(
								format!("cannot assign into `{name}`, strings are immutable"),
								stmt.1,
								"cannot assign into a string",
							);
						}
						t if self.claims(t, role::INDEX_ASSIGN.path()) => {
							let call = Expr::MethodCall {
								recv: Box::new(collection),
								method: "index_assign".into(),
								type_args: vec![],
								args: vec![(**index).clone(), (**value).clone()],
							};
							self.expr(&(call, stmt.1))?;
							continue;
						}
						_ => {
							return fail(
								format!("`{name}` is not an array"),
								stmt.1,
								format!("implement `{}` to assign into it", role::INDEX_ASSIGN.path()),
							);
						}
					};

					if matches!(typ, Typ::Array(_)) {
						self.cow_array(ptr, &elem);
					}

					let idx = match &key {
						Some(k) => self.key_slot(index, k)?,
						None => self.int_value(index, "array index")?,
					};
					let idx = self.intcast(idx, self.int, true);
					self.appending = Some(stmt.1);

					let val = self.stored(value, &elem, &format!("element of {elem} array"), "an array")?;
					let val = self.copy_in(val, &elem);
					self.store_index((ptr, &typ), idx, val, stmt.1);
				}

				Expr::MapDelete { name, key } => {
					let local = self.mutable_local(name, stmt.1.into_range(), Mutation::IndexAssign)?;
					let Typ::Map(k, _) = local.typ.clone() else {
						return fail(format!("`{name}` is not a map"), stmt.1, "not a map");
					};
					let (tag, key_bits) = self.map_key(key, &k)?;
					let ptr = self.read_local(&local);
					let ptr = self.map_rt("delete", ptr, tag, key_bits, &[]);
					self.write_local(&local, ptr);
				}

				Expr::Append { name, place, value } => {
					self.mutable_local(name, stmt.1.into_range(), Mutation::Append)?;

					// sets
					if let Ok(Typ::Map(..)) = self.type_of(place) {
						let (collection, index) = (place.clone(), value.clone());
						let slot = (Expr::Index { collection, index }, stmt.1);
						self.expr(&crate::ast::assign(slot, None, (Expr::Tuple(vec![]), stmt.1), stmt.1))?;
						continue;
					}

					// unshare every level above
					let (mut levels, mut at) = (vec![], place);
					while let Expr::Index { collection: base, .. } | Expr::Field { tuple: base, .. } = &at.0 {
						levels.push(base);
						at = base;
					}
					for level in levels.into_iter().rev() {
						match self.type_of(level) {
							Ok(Typ::Map(..)) => _ = self.cow_map(level)?,
							Ok(Typ::Array(elem)) => {
								let (ptr, _) = self.expr(level)?;
								self.cow_array(ptr, &elem);
							}
							_ => {}
						}
					}

					let (ptr, typ) = self.expr(&place_read(stmt).unwrap())?;
					let elem = match &typ {
						Typ::Array(e) => (**e).clone(),
						_ => {
							return fail(format!("`{name}` is not an array"), stmt.1, "not an array");
						}
					};

					let (val, vtyp) = self.check_expr(value, &elem)?;
					self.move_resource(value, &vtyp)?;
					self.cow_array(ptr, &elem);

					if vtyp == elem {
						closure_escape(&vtyp, value.1.into_range(), "stored in an array")?;
						let val = self.copy_in(val, &elem);
						self.push(ptr, val, &elem);
					} else if vtyp == Typ::Array(Box::new(elem.clone())) {
						self.extend_array(ptr, val, &elem);
					} else {
						return fail(
							format!("cannot append {vtyp} to {elem} array"),
							value.1,
							"type mismatch",
						);
					}

					// maps
					if let Expr::Index { collection, .. } = &place.0
						&& let Ok(Typ::Map(..)) = self.type_of(collection)
					{
						let held = format!("$append{}", self.vars.len());
						self.hidden_local(held.clone(), ptr, typ);
						let assign = crate::ast::assign((**place).clone(), None, (Expr::Ident(held), stmt.1), stmt.1);
						self.block_tail(&[assign], Some(&Typ::unit()))?;
					}
				}

				Expr::Return(value) => {
					// a bare `return` reads its named result after defers run, `$` before
					let owned = self.scopes.clone();
					let held = match value.as_deref() {
						Some(e @ (Expr::Ident(_) | Expr::Tuple(_), span)) if *span == stmt.1 => {
							let dollar = self.expr(e)?;
							let held = std::mem::take(&mut self.defers);
							self.defers = vec![vec![]; held.len()];
							for d in held.iter().flatten().rev() {
								self.run_defer(d.clone(), Some(&dollar))?;
							}
							Some(held)
						}
						_ => None,
					};

					let (val, typ) = match value {
						Some(e) => match self.ret.clone() {
							Some((target, _)) => match e {
								(Expr::Ident(name), at)
									if *at == stmt.1 && self.vars.contains_key(&format!("$some_{name}")) =>
								{
									let cond = Box::new((Expr::Ident(format!("$some_{name}")), *at));
									let els = Some(vec![(Expr::Ident("none".into()), *at)]);
									let pick = (
										Expr::If {
											cond,
											then: vec![(**e).clone()],
											els,
											chain: false,
										},
										*at,
									);
									self.check_expr(&pick, &target)?
								}
								_ => self.check_expr(e, &target)?,
							},
							None => self.expr(e)?,
						},
						None => {
							let typ = self.ret.as_ref().map_or(Typ::unit(), |(t, _)| t.clone());
							let typ = self.types.pack_ret(&typ).unwrap_or(typ);

							let ok = self.types.result_parts(&typ).filter(|(ok, _)| ok.is_unit());
							let typ = ok.map_or(typ, |(ok, _)| ok);

							(self.zero_or_err(&typ, stmt.1)?, typ)
						}
					};

					if let Some(e) = value {
						self.move_resource(e, &typ)?;
					}
					self.emit_return(val, typ, stmt.1)?;
					if let Some(defers) = held {
						self.defers = defers;
					}
					self.scopes = owned;
					return Ok(None);
				}

				// unwrapping the rest of a block
				Expr::If { cond, then, els: None, .. }
					if !want && matches!(cond.0, Expr::Is { .. }) && control::diverges(then) =>
				{
					let guard = control::clause_if((**cond).clone(), then, Some(&stmts[i + 1..]));
					return self.branching(&(guard, stmt.1), tail, true);
				}

				// refutable binds
				Expr::OrElse { value, body } if let Expr::PatBind { pat, .. } = &value.0 => {
					let kept = control::kept_binds(value, Some(body), &crate::ast::bound_names(pat), None);
					return self.block_tail(&[kept, stmts[i + 1..].to_vec()].concat(), tail);
				}

				Expr::If { .. } | Expr::Match { .. } | Expr::Loop { .. } | Expr::Labeled { .. } => {
					match self.branching(stmt, stmt_target, want)? {
						Some((v, t)) => last = (v, t),
						None => return Ok(None),
					}
				}

				Expr::OrElse { value, body } if !want => last = self.or_else(value, body, stmt.1, false)?,

				Expr::Block(_) | Expr::Unsafe(_)
					if let (Expr::Block(body), danger) = match &stmt.0 {
						Expr::Unsafe(inner) => (&inner.0, 1),
						block => (block, 0),
					} && stmt_target.is_none_or(Typ::is_unit) =>
				{
					self.unsafely += danger;
					let unit = Typ::unit();
					let flow = self.scoped(|s| s.block_tail(body, if want { stmt_target } else { Some(&unit) }));
					self.unsafely -= danger;

					match flow? {
						Some((v, t)) if !want => self.release_value(v, &t),
						Some(vt) => {
							self.temp(vt.0, &vt.1);
							last = vt
						}
						None => return Ok(None),
					}
				}

				Expr::MacroCall { name, .. } if matches!(name.as_str(), "panic" | "todo" | "unreachable") => {
					self.expr(stmt)?;
					self.b.ins().trap(TrapCode::HEAP_OUT_OF_BOUNDS);
					return Ok(None);
				}

				Expr::FieldAssign { name, field, value } => {
					self.check_static_write(name, field, stmt.1)?;
					let local = self.mutable_local(name, stmt.1.into_range(), Mutation::FieldAssign)?;
					let peeled = self.peeled(&local.typ);
					let (path, idx, ftyp) = match &peeled {
						Typ::Tuple(elems) | Typ::TupleStruct(_, elems) => {
							let i = tuple_index(elems, field, stmt.1)?;
							(Vec::new(), i, elems[i].1.clone())
						}
						_ if let Some(elems) = self.variant_fields(&local.typ) => {
							let i = tuple_index(&elems, field, stmt.1)?;
							(Vec::new(), i, elems[i].1.clone())
						}
						// writes fall through embeds
						Typ::Struct(sname, fields) => self.struct_field(sname, fields, field, stmt.1)?,
						_ => {
							return fail(format!("`{name}` is not a struct"), stmt.1, "not a struct");
						}
					};

					self.appending = Some(stmt.1);
					let val = self.stored(value, &ftyp, &format!("field `{field}` of type {ftyp}"), "a field")?;
					let val = self.copy_in(val, &ftyp);

					// newtypes
					if local.typ.newtype().is_some() {
						let old = self.read_local(&local);
						self.write_local(&local, val);
						self.release_value(old, &ftyp);
						continue;
					}

					let base = self.read_local(&local);
					let (ptr, layout) = self.follow(base, &peeled, &path);

					// variant fields
					let fields = self.variant_fields(&local.typ).map(|elems| self.types.payload(elems));
					let field = fields.unwrap_or(layout.fields).remove(idx);
					self.rc_field(ptr, &field, false);
					self.st_field(ptr, &field, val);
				}

				Expr::Break(label, payload) => {
					// a `break :name` with no enclosing `:name` breaks the innermost loop with the atom
					let atom = label
						.as_ref()
						.filter(|l| payload.is_none() && !self.loops.iter().any(|f| f.label.as_ref() == Some(*l)));
					let atom = atom.map(|l| (Expr::Atom(l.clone()), stmt.1));
					let i = self.loop_target(label.as_deref().filter(|_| atom.is_none()), "break", stmt.1)?;
					let payload = atom.as_ref().or(payload.as_deref());
					let LoopFrame { depth, exit, fallthrough, .. } = self.loops[i];

					// a bare `break` ends the loop the way running out does
					if let (None, Some(end)) = (payload, fallthrough) {
						self.release_scopes(depth, None)?;
						self.b.ins().jump(end, &[]);
						return Ok(None);
					}

					// the first `break` creates the exit block
					let exit = exit.unwrap_or_else(|| {
						let exit = self.b.create_block();
						self.loops[i].exit = Some(exit);
						exit
					});

					// a bare `break` yields unit, so mixing it with a break-with-value is a type mismatch
					let (v, t) = match payload {
						Some(e) if self.loops[i].discard => {
							self.expr(e)?;
							self.unit_value()
						}
						Some(e) => {
							let (v, t) = self.expr(e)?;
							match fallthrough {
								// a loop that can end without breaking yields an Option
								Some(_) => {
									let ot = self.types.core_enum(role::OPTION, &[t]);
									(self.make_option(&ot, Some(v)), ot)
								}
								None => (self.copy_in(v, &t), t),
							}
						}
						None => self.unit_value(),
					};
					self.untemp(v);
					self.release_scopes(depth, None)?;
					let mut join = control::Join::new("break", stmt.1, self.loops[i].result.take());
					self.contribute((v, t), &mut join, exit)?;
					self.loops[i].result = join.result;
					return Ok(None);
				}

				Expr::Continue(label) => {
					let frame = &self.loops[self.loop_target(label.as_deref(), "continue", stmt.1)?];
					let (Some(top), depth) = (frame.top, frame.depth) else {
						return fail("`continue` needs a loop", stmt.1, "this label is on a block");
					};
					self.release_scopes(depth, None)?;
					self.b.ins().jump(top, &[]);
					return Ok(None);
				}

				Expr::Doc(_) => {}

				Expr::Range { start: None, end: None, .. } if !want => {
					return fail("a lone `..` has nowhere to spread", stmt.1, "not consumed");
				}
				_ => {
					last = match stmt_target {
						Some(t) => self.check_expr(stmt, t)?,
						None => self.expr(stmt)?,
					};
					if !want && self.is_linear(&last.1) {
						return fail(
							format!("{} is linear and must be consumed", last.1),
							stmt.1,
							"dropped here",
						);
					}
				}
			}

			if !want {
				self.drop_temps(mark);
			}
		}

		// trailing places
		let read = stmts.last().and_then(place_read);
		if let Some(read) = &read {
			last = match tail {
				Some(t) if t.is_unit() || self.types.fallible(t) => self.unit_value(),
				// account for span writes having no read
				_ if matches!(read.0, Expr::Index { .. }) && self.type_of(read).is_err() => self.unit_value(),
				Some(t) => self.check_expr(read, t)?,
				None => self.expr(read)?,
			};
		}
		if let Some((Expr::Append { .. }, _)) = stmts.last()
			&& self.is_affine(&last.1)
		{
			return Ok(Some(self.unit_value()));
		}
		if let Some(e) = read.as_ref().or(stmts.last()) {
			self.move_resource(e, &last.1)?;
			let block = self.vars.marks.len().max(1);
			escape_from(&last.1, block, e.1.into_range(), "yielded from this block")?;
		}

		Ok(Some(last))
	}

	// The frame a `break`/`continue` targets, unlabeled ones skip labeled blocks.
	fn loop_target(&self, label: Option<&str>, kw: &str, span: Span) -> Result<usize, Diagnostic> {
		let nested = |f: &LoopFrame| kw == "break" && f.label.as_deref() == Some(control::DIM);
		let hit = |f: &LoopFrame| label.map_or(f.top.is_some() && !nested(f), |l| f.label.as_deref() == Some(l));
		match (self.loops.iter().rposition(hit), label) {
			(Some(i), _) => Ok(i),
			(None, Some(l)) => fail(format!("no enclosing `:{l}` to {kw}"), span, "not inside that label"),
			(None, None) => fail(format!("`{kw}` outside of a loop"), span, "not inside a loop"),
		}
	}

	// Lower a value for a store into the desired slot.
	pub(super) fn stored(
		&mut self,
		value: &Spanned<Expr>,
		want: &Typ,
		what: &str,
		place: &str,
	) -> Result<Value, Diagnostic> {
		let (val, vtyp) = self.check_expr(value, want)?;
		if &vtyp != want {
			return fail(format!("cannot assign {vtyp} to {what}"), value.1, "type mismatch");
		}
		closure_escape(want, value.1.into_range(), &format!("stored in {place}"))?;
		self.move_resource(value, want)?;
		Ok(val)
	}

	// Autowrap return types.
	// idk whether it'll be more general in the future, but for now this is for the propagators (Option/Result).
	fn autowrap_return(&mut self, val: Value, typ: Typ, span: Span) -> Result<TypedVal, Diagnostic> {
		let Some(ret) = self.ret.as_ref().map(|(t, _)| t.clone()) else {
			return Ok((val, typ));
		};
		if let Some(some) = self.types.option_inner(&ret) {
			let (val, typ) = self.coerce(val, &typ, &some, span)?;
			return Ok(match typ == some {
				true => (self.make_option(&ret, Some(val)), ret),
				false => (val, typ),
			});
		}
		match self.types.happy(&ret) {
			Some(_) => self.coerce(val, &typ, &ret, span),
			None => Ok((val, typ)),
		}
	}

	// The first return fixes the fn's type, and later returns must agree.
	pub fn emit_return(&mut self, val: Value, typ: Typ, span: Span) -> Result<(), Diagnostic> {
		if self.deferring.is_some() {
			return fail(
				"cannot return from a defer body",
				span,
				"every exit path already runs this deferred body",
			);
		}
		let (val, typ) = self.autowrap_return(val, typ, span)?;
		if self.is_main && !typ.is_unit() && !self.types.fallible(&typ) {
			let val = self.copy_bind(val, &typ);
			if self.script && !self.comptime && self.tapped.as_ref().map(|t| t.0) != Some(span) {
				self.emit_print(val, &typ, false, runtime::Sink::Out);
				self.write_lit("\n", runtime::Sink::Out);
			}
			self.release_value(val, &typ);
			let (val, typ) = self.unit_value();
			return self.emit_return(val, typ, span);
		}

		// pass a generic instance's borrowing closure back out, and its caller checks the result
		if !matches!(self.ret, Some((Typ::Closure(_, _, Some(_)), _))) {
			closure_escape(&typ, span.into_range(), "returned")?;
		}
		if let Some((declared, _)) = &self.ret
			&& &typ != declared
		{
			return fail(
				format!("expected {declared} return value, got {typ}"),
				span,
				"wrong return type",
			);
		}

		if typ.is_unit() {
			self.release_scopes(0, Some((val, typ.clone())))?;
			self.b.ins().return_(&[]);
			if self.ret.is_none() {
				self.ret = Some((typ, span));
			}
			return Ok(());
		}

		let (rets, final_val) = match &typ {
			// defers read `$` from the frame copy
			Typ::Tuple(_) => {
				let moved = self.handover(val, &typ) || self.temps.contains_key(&val);
				if moved {
					self.untemp(val);
				}
				let mut rets = vec![];
				for field in self.types.layout(&typ).unwrap_or_default().fields {
					let slot = self.ld_field(val, &field);
					rets.push(if moved { slot } else { self.copy_in(slot, &field.typ) });
				}
				let frame = self.frame_slots(&rets);
				if let (Some(words), &[payload, flag]) = (self.types.spread_words(&typ), &rets[..]) {
					let scratch = self.stack_slot(words as u32 * 8);
					let src = self.b.ins().select(payload, payload, scratch);
					rets = (0..words).map(|i| self.ld_word(src, i as i32 * 8)).chain([flag]).collect();
				}
				(rets, frame)
			}
			_ if let Some(rets) = self.c_rets(val, &typ) => (rets, val),
			_ if !self.c_abi
				&& let Some(words) = self.types.spread_words(&typ) =>
			{
				let val = self.copy_bind(val, &typ);
				((0..words).map(|i| self.ld_word(val, i as i32 * 8)).collect(), val)
			}
			_ => {
				let val = self.copy_in(val, &typ);
				(vec![val], val)
			}
		};
		self.release_scopes(0, Some((final_val, typ.clone())))?;
		// take return type from the first return
		if !self.c_abi && self.b.func.signature.returns.is_empty() {
			self.b.func.signature.returns.extend(abi_returns(&typ, &self.types, self.int));
		}
		self.b.ins().return_(&rets);
		if self.ret.is_none() {
			self.ret = Some((typ, span));
		}
		Ok(())
	}
}

// Expression left behind by a place statement.
fn place_read(stmt: &Spanned<Expr>) -> Option<Spanned<Expr>> {
	let name = |n: &String| Box::new((Expr::Ident(n.clone()), stmt.1));
	let read = match &stmt.0 {
		Expr::Assign { key: (Expr::Ident("_"), _), .. } => return None,
		Expr::Assign { key, .. } => key.0.clone(),
		Expr::Bind { name, .. } | Expr::MapDelete { name, .. } => Expr::Ident(name.clone()),
		Expr::Append { place, .. } => return Some((**place).clone()),
		Expr::IndexAssign { name, field, index, .. } => Expr::Index {
			collection: Box::new(place(name, field.as_ref(), stmt.1)),
			index: index.clone(),
		},
		Expr::FieldAssign { name: n, field, .. } => Expr::Field { tuple: name(n), field: field.clone() },
		Expr::DerefAssign { name: n, .. } => Expr::Deref(name(n)),
		_ => return None,
	};
	Some((read, stmt.1))
}
