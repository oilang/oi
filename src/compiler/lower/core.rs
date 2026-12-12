use std::borrow::Cow;

use logos::Logos;

use super::*;
use crate::lexer::Token;

impl<'a, M: Module> Translator<'a, M> {
	// The scope of the file a fn was written in.
	pub(super) fn home_scope(&self, def: &GenericFnDef) -> &'a Scope {
		let module = &def.module;
		self.world.module_scopes[if module.is_empty() { "main" } else { module }].at(def.span)
	}

	pub(super) fn types_at(&self, span: Span) -> TypeCtx<'a> {
		let mut files = self.world.module_scopes.values().flat_map(|module| &module.files);
		let home = files.find(|(range, _)| range.contains(&span.start));
		home.map_or(self.types, |(_, scope)| self.types.with_scope(scope))
	}

	// Qualify a bare top-level name against the module's own items.
	pub(super) fn qualify<'n>(&'n self, name: &'n str) -> Cow<'n, str> {
		match self.types.scope.lookup(name) {
			Some(q) => Cow::Borrowed(q.as_str()),
			None if self.types.scope.module.is_empty() || name.contains("::") => Cow::Borrowed(name),
			None => Cow::Owned(format!("{}::{name}", self.types.scope.module)),
		}
	}

	// Canonical key path.
	pub(super) fn dotted_key(&self, m: &str, field: &str) -> Option<String> {
		let vis = self.types.scope.visible.get(m).filter(|_| !self.vars.contains_key(m))?;
		let t = match &vis.only {
			None => field,
			Some(only) => only.get(field)?,
		};
		Some(format!("{}::{t}", vis.module))
	}

	// Rewrite `mod.T` to the canonical `module::T` ident, so every type path sees a plain name.
	pub(super) fn dotted_type(&self, e: &Spanned<Expr>) -> Option<Spanned<Expr>> {
		let Expr::Field { tuple, field } = &e.0 else {
			return None;
		};
		let Expr::Ident(m) = &tuple.0 else { return None };
		let key = self.dotted_key(m, field)?;
		let known = self.types.structs.contains_key(&key)
			|| self.types.enums.borrow().contains_key(&key)
			|| self.types.generics.structs.contains_key(&key)
			|| self.types.aliases.contains_key(&key);
		known.then_some((Expr::Ident(key), e.1))
	}

	// Ensure that a static is only written to from within its own module.
	pub(super) fn check_static_write(&self, m: &str, field: &str, span: Span) -> Result<(), Diagnostic> {
		let Some(vis) = self.types.scope.visible.get(m).filter(|_| !self.vars.contains_key(m)) else {
			return Ok(());
		};
		let key = format!("{}::{field}", vis.module);
		if !self.vars.get(&key).is_some_and(|l| l.stat) {
			return Ok(());
		}
		let msg = format!("cannot assign to `{m}.{field}` outside module `{}`", vis.module);
		fail(msg, span, "read-only here")
	}

	// Ensure that no private members are accessed from outside their module.
	pub(super) fn check_member(&self, typ: &str, member: &str, span: Span) -> Result<(), Diagnostic> {
		let def = rc::base_name(typ);
		let owner = module_of(def).unwrap_or_default();
		let granted = self.default && self.self_type.as_deref() == Some(def) || self.types.scope.module == "core";
		if owner == self.types.scope.module
			|| granted
			|| !self.world.privates.get(def).is_some_and(|ms| ms.contains(member))
		{
			return Ok(());
		}

		let msg = format!("`{member}` is private to module `{owner}`");
		fail(msg, span, "not public")
	}

	// The key of the extension `base.method` visible here, if any.
	pub(super) fn extension(&self, base: &str, method: &str, span: Span) -> Result<Option<String>, Diagnostic> {
		let Some(exts) = self.world.extensions.get(&format!("{base}.{method}")) else {
			return Ok(None);
		};
		// whole-module imports, through `pub use`
		let scope = &self.types.scope;
		let mut seen: Vec<&str> = (scope.visible.values().filter(|v| v.only.is_none()))
			.map(|v| v.module.as_str())
			.collect();
		let mut i = 0;
		while let Some(m) = seen.get(i).copied() {
			seen.extend(self.world.publics.uses.get(m).into_iter().flatten().map(String::as_str));
			i += 1;
		}
		let mut hits =
			(exts.iter()).filter(|(m, public, _)| *m == scope.module || *public && seen.contains(&m.as_str()));
		match (hits.next(), hits.next()) {
			(Some((m, ..)), None) => Ok(Some(format!("{base}.{method}${}", m.replace('.', "$")))),
			(Some(_), Some(_)) => fail(format!("`{method}` is ambiguous"), span, "two visible extensions"),
			_ => Ok(None),
		}
	}

	// Enforce `@noinit`.
	pub(super) fn check_noinit(&self, name: &str, span: Span) -> Result<(), Diagnostic> {
		let base = rc::base_name(name);
		let owner = module_of(base).unwrap_or_default();
		if owner == self.types.scope.module || !has_ann(self.types.consts.anns, base, role::NOINIT.path()) {
			return Ok(());
		}
		let msg = format!("can't build `{}` outside module `{owner}`", display_name(name));
		fail(msg, span, "use a factory fn")
	}

	// Search embedded structs for `wanted`.
	// Returns the embed slot path.
	pub(super) fn pierce<T>(
		&self,
		fields: &[FieldDef],
		wanted: &str,
		span: Span,
		find: impl Fn(&str, &[FieldDef]) -> Option<T>,
	) -> Result<Option<(Vec<usize>, T)>, Diagnostic> {
		let mut level = vec![(Vec::new(), fields)];
		while !level.is_empty() {
			let (mut hits, mut next) = (Vec::new(), Vec::new());
			for (path, fs) in level {
				for (o, sn, inner) in embeds(fs) {
					let path = [path.as_slice(), &[o]].concat();
					match find(sn, inner) {
						Some(t) => hits.push((path, sn, t)),
						None => next.push((path, inner)),
					}
				}
			}
			if let [(a, ..), (b, ..), ..] = &hits[..] {
				return Err(ambiguous(wanted, &fields[a[0]].name, &fields[b[0]].name, span));
			}
			if let Some((path, sn, t)) = hits.pop() {
				self.check_member(sn, wanted, span)?;
				return Ok(Some((path, t)));
			}
			level = next;
		}
		Ok(None)
	}

	// Find `wanted` as a field of an embedded struct.
	pub(super) fn promoted(
		&self,
		fields: &[FieldDef],
		wanted: &str,
		span: Span,
	) -> Result<Option<(Vec<usize>, usize, Typ)>, Diagnostic> {
		let find = |_: &str, f: &[FieldDef]| f.iter().position(|f| f.name == wanted).map(|i| (i, f[i].typ.clone()));
		Ok(self.pierce(fields, wanted, span, find)?.map(|(p, (i, t))| (p, i, t)))
	}

	// A struct field as an embed path, slot, and type.
	pub(super) fn struct_field(
		&self,
		sname: &str,
		fields: &[FieldDef],
		field: &str,
		span: Span,
	) -> Result<(Vec<usize>, usize, Typ), Diagnostic> {
		self.check_member(sname, field, span)?;
		match fields.iter().position(|f| f.name == field) {
			Some(i) => Ok((vec![], i, fields[i].typ.clone())),
			None => self
				.promoted(fields, field, span)?
				.ok_or_else(|| unknown_member(format!("`{sname}`"), "field", field, span)),
		}
	}

	// Look through a chain of embed slots to the innermost struct pointer and its layout.
	pub(super) fn follow(&mut self, mut ptr: Value, typ: &Typ, path: &[usize]) -> (Value, Layout) {
		let mut layout = self.types.layout(typ).unwrap_or_default();
		for &i in path {
			ptr = self.ld_word(ptr, layout.fields[i].off);
			layout = self.types.layout(&layout.fields[i].typ).unwrap_or_default();
		}
		(ptr, layout)
	}

	// Look up the binding that a mutation targets.
	pub(super) fn mutable_local(&mut self, name: &str, span: Range<usize>, op: Mutation) -> Result<Local, Diagnostic> {
		// how the mutation reads in errors
		// (verb, verb when immutable, noun for the `:=` hint, suggest `:=`?)
		let (verb, immutable_verb, allow, suggest_declare) = match op {
			Mutation::Assign => ("assign to", "assign to", "assignment", true),
			Mutation::IndexAssign => ("assign to", "assign to element of", "assignment", true),
			Mutation::Append => ("append to", "append to", "append", false),
			Mutation::FieldAssign => ("assign field of", "assign field of", "field assignment", false),
			Mutation::DerefAssign => ("assign through", "assign through", "assignment through it", false),
		};
		let local = self.vars.get(name).cloned().ok_or_else(|| {
			let d = Diagnostic::new(format!("cannot {verb} undefined variable `{name}`"), span.clone())
				.with_label("not found in scope");
			if suggest_declare {
				d.with_note(format!("declare it first with `{name} := ...`"))
			} else {
				d
			}
		})?;
		if local.stat && self.comptime {
			let msg = format!("stage 0 cannot write static `{name}`");
			return fail(msg, span.into(), "written at comptime");
		}
		if local.stat {
			self.require_pure(name, span.clone())?;
		}
		self.walked(&local, name, span.clone().into())?;
		if !local.mutable {
			return Err(
				Diagnostic::new(format!("cannot {immutable_verb} immutable `{name}`"), span)
					.with_label("immutably bound")
					.with_note(format!("use `{name} := ...` to allow {allow}")),
			);
		}
		self.vars.forget(name);
		self.wrote(name);
		Ok(local)
	}

	// Mark a `?T` named result as written.
	pub(super) fn wrote(&mut self, name: &str) {
		if let Some(flag) = self.vars.get(&format!("$some_{name}")).map(|some| some.var) {
			let one = self.b.ins().iconst(self.int, 1);
			self.b.def_var(flag, one);
		}
	}

	// Refuse a write to a binding used elsewhere.
	pub(super) fn walked(&self, local: &Local, name: &str, span: Span) -> Result<(), Diagnostic> {
		let held = |marker: &str| self.vars.get(&format!("${marker}_{name}")).map(|pin| pin.var) == Some(local.var);
		if held("walk") {
			let msg = format!("cannot write `{name}` while `loop mut` walks it");
			return fail(msg, span, "written mid-walk");
		}

		if held("lent") {
			let msg = format!("cannot write `{name}` while a bind borrows from it");
			return fail(msg, span, "written mid-borrow");
		}

		Ok(())
	}

	// A loop body may never run, so nothing it assigns settles a slot.
	pub(super) fn looped<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, Diagnostic>) -> Result<T, Diagnostic> {
		let outer = self.slots.clone();
		let out = f(self);
		self.slots = outer;
		out
	}

	// Rewind to `outer` for the next conditional path, carrying over what this one left unassigned.
	pub(super) fn rejoin(&mut self, outer: &[String], live: &mut Vec<String>, diverged: bool) {
		for name in std::mem::replace(&mut self.slots, outer.to_vec()) {
			if !diverged && outer.contains(&name) && !live.contains(&name) {
				live.push(name);
			}
		}
	}

	// Records hover text for the first `name` in `span`.
	pub(crate) fn hover(&self, span: Range<usize>, name: &str, text: impl FnOnce(&str) -> String) {
		let Some(hovers) = &self.world.hovers else { return };
		let core = self.world.core_origin.contains(&self.types.scope.module);
		let name = name.split('#').next().unwrap_or(name).rsplit(['.', ':']).next().unwrap_or(name);
		let src = self.world.map.before(span.end);
		let src = &src[src.len().saturating_sub(span.len())..];
		let first = Token::lexer(src)
			.spanned()
			.find(|(tok, at)| matches!(tok, Ok(Token::Ident(_))) && src[at.clone()] == *name);
		if let Some((_, at)) = first.filter(|_| !core) {
			let at = span.start + at.start..span.start + at.end;
			hovers.borrow_mut().entry(at).or_insert_with(|| text(name));
		}
	}

	// Look up a variable.
	pub(super) fn local(&self, name: &str, span: Range<usize>) -> Result<Local, Diagnostic> {
		if self.slots.iter().any(|s| s == name) {
			let msg = format!("`{name}` is not assigned on every path");
			return Err(Diagnostic::new(msg, span).with_label("read before assignment"));
		}
		let local = self.vars.get(name).cloned().ok_or_else(|| {
			if name == "none" {
				Diagnostic::new("cannot infer the type", span.clone()).with_label("`none` needs type context")
			} else if let Some((moved_at, ..)) = self.vars.moved.get(name) {
				Diagnostic::new(format!("`{name}` was moved"), span.clone())
					.with_label("used after move")
					.with_also(moved_at.clone(), "moved here")
			} else {
				let d = Diagnostic::new(format!("undefined variable `{name}`"), span.clone());
				match self.world.map.locate_span(span.clone()).3 {
					written
						if written.contains('.')
							&& written.chars().all(|c| c == '.' || c == '_' || c.is_alphanumeric()) =>
					{
						d.with_label(format!("`{written}` splices `{name}` as code"))
							.with_note(format!("for its text, use `{written}.str()`"))
					}
					_ if self.tested.contains(name) => d
						.with_label("`is` binds nothing")
						.with_note(format!("to bind `{name}`, use `P := x`")),
					_ => d.with_label("not found in scope"),
				}
			}
		})?;

		self.hover(span.clone(), name, |name| format!("{name}: {}", local.typ));
		if local.stat {
			self.require_pure(name, span)?;
		}
		Ok(local)
	}

	pub(super) fn open_with(&mut self, subjects: &[Spanned<Expr>]) -> Result<TypedVal, Diagnostic> {
		for s in subjects {
			let (Expr::Bind { name, .. } | Expr::Ident(name)) = &s.0 else {
				// `with p = v`
				let Expr::Block(stmts) = &s.0 else {
					let place = (s.0.clone(), self.type_of(s)?);
					self.withs.push((format!("with#{}", s.1.start), Some(place)));
					continue;
				};
				self.block_tail(stmts, None)?;
				continue;
			};
			if matches!(s.0, Expr::Bind { .. }) {
				self.block_tail(std::slice::from_ref(s), None)?;
			}
			self.withs.push((name.clone(), None));
		}
		Ok(self.unit_value())
	}

	// Lower member access through a `with` subject.
	pub(super) fn through_with(&self, e: &Spanned<Expr>) -> Result<Option<Spanned<Expr>>, Diagnostic> {
		let ((Expr::Ident(name) | Expr::Call { name, .. }, _) | (_, Some(name))) = (&e.0, e.0.assign_name()) else {
			return Ok(None);
		};
		if self.vars.contains_key(name) {
			return Ok(None);
		}
		let supplies = |(s, place): &&(String, Option<(Expr, Typ)>)| match place
			.as_ref()
			.map(|(_, t)| t)
			.or(self.vars.get(s).map(|l| &l.typ))
			.map(|t| self.peeled(t))
		{
			Some(Typ::Struct(sn, fs)) => {
				self.struct_field(&sn, &fs, name, e.1).is_ok()
					|| self.funcs.contains_key(&format!("{sn}.{name}"))
					|| self.world.generic_fns.contains_key(&format!("{}.{name}", rc::base_name(&sn)))
			}
			Some(_) => false,
			None => match self.import_item(&Expr::Ident(s.to_string()), name, e.1) {
				Ok(Some((m, t))) => {
					let key = format!("{m}::{t}");
					self.world
						.publics
						.is_visible(self.world.reexports.get(&key).unwrap_or(&key), &self.types.scope.module)
				}
				_ => {
					let key = format!("{}.{name}", self.qualify(s));
					self.funcs.contains_key(&key)
						|| self.world.generic_fns.contains_key(&key)
						|| matches!(self.types.resolve(&TypeExpr::Name(s.to_string()), e.1),
							Ok(Typ::Enum(n)) if self.enum_variants(&n).iter().any(|v| v.name == *name))
				}
			},
		};
		let mut hits = self.withs.iter().filter(supplies);
		let (s, place) = match (hits.next(), hits.next()) {
			(Some(a), Some(b)) => {
				return fail(
					format!("`{name}` is ambiguous"),
					e.1,
					format!("both `{}` and `{}` supply it", a.0, b.0),
				);
			}
			(Some(hit), _) => hit,
			(None, _) => return Ok(None),
		};
		let field = name.clone();
		let recv = Box::new((place.as_ref().map_or(Expr::Ident(s.clone()), |(p, _)| p.clone()), e.1));
		let member = match e.0.clone() {
			Expr::Call { type_args, args, .. } => Expr::MethodCall { recv, method: field, type_args, args },
			Expr::Assign { .. } if place.is_none() && s.starts_with("with#") => {
				return fail(
					"cannot assign into a temporary `with` subject",
					e.1,
					"name it to assign",
				);
			}
			Expr::Assign { value, .. } => {
				crate::ast::assign((Expr::Field { tuple: recv, field }, e.1), None, *value, e.1).0
			}
			_ => Expr::Field { tuple: recv, field },
		};
		Ok(Some((member, e.1)))
	}

	// A static reads and writes through its cell.
	pub fn seed_statics(&mut self, inits: &[(String, Span, Option<Spanned<Expr>>)]) -> Result<(), Diagnostic> {
		let cells: Vec<_> = self
			.world
			.statics
			.iter()
			.map(|(k, (s, t))| (k.clone(), s.clone(), t.clone()))
			.collect();
		for (key, sym, typ) in cells {
			let addr = self.data_addr(&sym);
			let local = self.static_local(addr, typ);
			let scope = self.types.scope;
			let bare = (scope.env.keys().chain(scope.module_env.keys()))
				.find(|b| scope.lookup(b) == Some(&key))
				.cloned();
			if let Some(bare) = bare {
				self.vars.insert(bare, local.clone());
			}
			self.vars.insert(key, local);
		}

		for (name, cell, typ) in self.out.repl.clone().into_iter().flatten() {
			let addr = self.b.ins().iconst(self.int, cell);
			let local = self.static_local(addr, typ);
			self.vars.insert(name, local);
		}

		for (key, span, init) in inits {
			let local = self.vars[key].clone();
			let val = match init {
				Some(init) => self.check_typed(init, &local.typ, "does not match the declared type")?,
				None => self
					.zero_or_err(&local.typ, *span)
					.inspect(|zero| self.temp(*zero, &local.typ))?,
			};

			// the cell outlives the frame that filled it
			let val = self.copy_in(val, &local.typ);
			self.write_local(&local, val);
			self.statics.push(local);
		}
		Ok(())
	}

	// Reads the static cell at `addr` through a boxed local.
	pub(super) fn static_local(&mut self, addr: Value, typ: Typ) -> Local {
		let var = self.b.declare_var(self.int);
		self.b.def_var(var, addr);
		Local {
			var,
			typ,
			mutable: true,
			boxed: true,
			stat: true,
		}
	}

	// Fold a `comp` const on first read in stage 0, into a cell shared by later reads.
	pub(super) fn comp_const(&mut self, inner: &Spanned<Expr>, span: Span) -> Result<TypedVal, Diagnostic> {
		let mut names = HashSet::new();
		inner.0.idents(&mut names);
		if names.contains("def") || names.contains("defs") {
			return fail("a `comp` const can't query the program", span, "calls `def` or `defs`");
		}

		let sym = oi_symbol(&format!("comp_const_{}", span.start));
		(self.module.declare_data(&sym, Linkage::Local, true, false)).expect("declare comp const");
		value::define_data(self.module, &sym, vec![0; 16]);

		let cell = self.data_addr(&sym);
		let ready = self.ld_word(cell, 0);
		let unset = self.b.ins().icmp_imm_s(IntCC::Equal, ready, 0);
		let reader = self.types;
		self.types = self.types_at(span);

		let typ = self.when(unset, |s| {
			let (val, typ) = s.block_expr(std::slice::from_ref(inner), None, span)?;
			let val = s.copy_in(val, &typ);
			s.st(cell, 8, val);
			let one = s.b.ins().iconst(s.int, 1);
			s.st(cell, 0, one);
			Ok(typ)
		})?;
		self.types = reader;

		if matches!(typ, Typ::Map(..) | Typ::Array(_)) || typ.slots().is_some() {
			self.out.memos.insert(span.start);
		}

		Ok((self.ld_typ(cell, 8, &typ), typ))
	}

	// Promote a local to a heap-boxed cell.
	pub(super) fn box_local(&mut self, name: &str, local: &Local, span: Range<usize>) -> Result<Value, Diagnostic> {
		self.wrote(name);
		if local.boxed {
			return Ok(self.b.use_var(local.var));
		}
		if !local.mutable {
			return Err(Diagnostic::new(format!("cannot capture `{name}` as `mut`"), span)
				.with_label("immutably bound")
				.with_note(format!("use `{name} := ...` to allow mutation")));
		}
		let cur = self.read_local(local);
		let cell = self.heap_slots(&[cur]);
		if self.aliases.contains(&local.var) {
			return Ok(cell);
		}
		let var = self.b.declare_var(self.int);
		self.b.def_var(var, cell);
		self.vars.insert(
			name.to_string(),
			Local {
				var,
				boxed: true,
				mutable: true,
				typ: local.typ.clone(),
				stat: local.stat,
			},
		);
		Ok(cell)
	}

	// Read a local's value.
	pub(super) fn read_local(&mut self, local: &Local) -> Value {
		let raw = self.b.use_var(local.var);
		if local.boxed {
			self.ld_typ(raw, 0, &local.typ)
		} else {
			raw
		}
	}

	// Write a local's value.
	pub(super) fn write_local(&mut self, local: &Local, val: Value) {
		if local.boxed {
			let ptr = self.b.use_var(local.var);
			self.st(ptr, 0, val);
		} else {
			self.b.def_var(local.var, val);
		}
	}

	pub(super) fn unit_value(&mut self) -> TypedVal {
		(self.b.ins().iconst(self.int, 0), Typ::unit())
	}

	// `$` implicit input
	// TODO: migrate to its own submodule. idk what to call it yet so putting it here. `sigils`?
	pub(super) fn dollar(&mut self) -> Result<TypedVal, Diagnostic> {
		match (self.dollar.clone(), self.place.clone()) {
			(Some(dollar), _) => Ok(dollar),
			(None, place) => self.expr(&place.expect("`bind_dollar` runs before the body is lowered")),
		}
	}

	// Determine type of `$` once params are bound.
	pub fn bind_dollar(&mut self, params_tuple: bool) {
		let locals = self.params.clone();
		let value = if !params_tuple {
			let local = &locals[0];
			(self.read_local(local), local.typ.clone())
		} else if locals.is_empty() {
			self.unit_value()
		} else {
			let vals: Vec<_> = locals.iter().map(|local| self.read_local(local)).collect();
			let fields = locals.iter().map(|local| (None, local.typ.clone())).collect();
			(self.frame_slots(&vals), Typ::Tuple(fields))
		};
		self.dollar = Some(value);
	}
}

// Two embeds both supply `wanted`.
fn ambiguous(wanted: &str, a: &str, b: &str, span: Span) -> Diagnostic {
	Diagnostic::new(
		format!("`{wanted}` is ambiguous, found in embedded `{a}` and `{b}`"),
		span.into_range(),
	)
	.with_label("reach it through the embedded struct")
}
