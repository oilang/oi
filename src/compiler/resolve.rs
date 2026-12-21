//! Type resolution.

use super::*;
use crate::loader::{Scope, fold_const, is_hook_trait};

// resolved params with an optional return annotation
type ParamsRet = (Vec<(String, Typ, Access)>, Option<(Typ, Span)>);

// Assign discriminants and resolve payload types against `types`.
pub(super) fn build_variants(variants: &[EnumVariant], types: TypeCtx) -> Result<Vec<VariantInfo>, Diagnostic> {
	let mut next = 0;
	let mut seen = HashSet::new();
	variants
		.iter()
		.map(|v| {
			let disc = match &v.disc {
				Some((Expr::Rune(n), _)) => *n,
				Some((e, span)) => match types.const_int(e) {
					Some(n) => n,
					None => return fail("a discriminant must be a constant int", *span, "not a constant int"),
				},
				None => next,
			};
			if !seen.insert(disc) {
				let msg = format!("discriminant value `{disc}` assigned more than once");
				return fail(msg, v.span, "already taken");
			}
			next = disc + 1;
			let payload = v
				.payload
				.iter()
				.map(|(te, span)| word_slot(types.resolve(te, *span)?, *span))
				.collect::<Result<Vec<_>, _>>()?;
			Ok(VariantInfo {
				name: v.name.clone(),
				disc,
				raw: v.raw.clone(),
				payload,
				names: v.names.clone(),
				backing: None,
			})
		})
		.collect()
}

// Resolve and validate an enum backing.
pub(super) fn apply_backing(
	backing: &Spanned<TypeExpr>,
	variants: &mut [VariantInfo],
	ast: &[EnumVariant],
	types: TypeCtx,
) -> Result<(), Diagnostic> {
	let (te, span) = backing;
	let (span, bt) = (*span, types.resolve(te, *span)?);
	if enum_boxed(variants) {
		let msg = "a backed enum cannot have payload variants";
		return fail(msg, span, "payloads exclude a backing");
	}
	if bt != Typ::Str && variants.iter().any(|v| v.raw.is_some()) {
		return fail("a raw value needs a string backing", span, "not a string backing");
	}
	if bt == Typ::Str {
		if ast.iter().any(|a| a.disc.is_some()) {
			let msg = "a string-backed enum uses raw values, not discriminants";
			return fail(msg, span, "not a raw value");
		}
		// raws default to the variant name at the use site
		let raws: Vec<_> = variants.iter().map(|v| v.raw.as_ref().unwrap_or(&v.name)).collect();
		if let Some(r) = raws.iter().enumerate().find_map(|(i, r)| raws[..i].contains(r).then_some(*r)) {
			let msg = format!("raw value `{r}` assigned more than once");
			return fail(msg, span, "duplicate raw value");
		}
	} else {
		let Some((lo, hi)) = bt.int_bounds().or((bt == Typ::Rune).then_some((0, 0x10ffff))) else {
			let msg = format!("enum backing type `{bt}` is unsupported");
			return fail(msg, span, "not an enum-able type");
		};
		let hi = if hi < lo { i128::MAX } else { hi };
		if let Some(v) = variants.iter().find(|v| !(lo..=hi).contains(&v.disc.into())) {
			let msg = format!("discriminant `{}` is out of range for its backing type", v.disc);
			return fail(msg, span, "out of range");
		}
	}
	for v in variants.iter_mut() {
		v.backing = Some(bt.clone());
	}
	Ok(())
}

static NO_SCOPE: std::sync::LazyLock<Scope> = std::sync::LazyLock::new(Scope::default);
type ConstMaps = (
	HashMap<String, Spanned<Expr>>,
	HashMap<String, Vec<Annotation>>,
	HashMap<String, Spanned<TypeExpr>>,
	HashMap<String, Typ>,
);
static NO_CONSTS: std::sync::LazyLock<ConstMaps> = std::sync::LazyLock::new(ConstMaps::default);

// What can be named by const expressions.
#[derive(Clone, Copy)]
pub(crate) struct Consts<'a> {
	pub map: &'a HashMap<String, Spanned<Expr>>,
	pub anns: &'a HashMap<String, Vec<Annotation>>,
	pub binds: &'a HashMap<String, Spanned<TypeExpr>>,
	pub comp: Option<(&'a Program, &'a RefCell<Option<Compiler>>)>,
}

// The named types in scope for resolution.
#[derive(Clone, Copy)]
pub(crate) struct TypeCtx<'a> {
	pub structs: &'a HashMap<String, Vec<FieldDef>>,
	pub enums: &'a RefCell<HashMap<String, Vec<VariantInfo>>>,
	pub aliases: &'a HashMap<String, TypeExpr>,
	pub type_params: &'a HashMap<String, Typ>,
	pub generics: &'a Generics,
	pub traits: &'a HashMap<&'a str, TraitItem<'a>>,
	pub consts: Consts<'a>,
	pub scope: &'a Scope,
	pub(super) world: Option<&'a World>,
	self_type: Option<&'a str>,
	depth: usize,
}

impl<'a> TypeCtx<'a> {
	pub fn new(
		structs: &'a HashMap<String, Vec<FieldDef>>,
		enums: &'a RefCell<HashMap<String, Vec<VariantInfo>>>,
		aliases: &'a HashMap<String, TypeExpr>,
		generics: &'a Generics,
		traits: &'a HashMap<&'a str, TraitItem<'a>>,
	) -> Self {
		TypeCtx {
			structs,
			enums,
			aliases,
			type_params: &NO_CONSTS.3,
			generics,
			traits,
			consts: Consts {
				map: &NO_CONSTS.0,
				anns: &NO_CONSTS.1,
				binds: &NO_CONSTS.2,
				comp: None,
			},
			scope: &NO_SCOPE,
			world: None,
			self_type: None,
			depth: 0,
		}
	}

	// Resolve names through a module's scope.
	pub fn with_scope(self, scope: &'a Scope) -> Self {
		TypeCtx { scope, ..self }
	}

	pub fn with_structs(self, structs: &'a HashMap<String, Vec<FieldDef>>) -> Self {
		TypeCtx { structs, ..self }
	}

	// Bind `Self`, plus this type's associated types under their bare slot names.
	pub fn with_self(self, self_type: Option<&'a str>) -> Self {
		TypeCtx { self_type, ..self }
	}

	// Const folding.
	pub fn with_consts(self, consts: Consts<'a>) -> Self {
		TypeCtx { consts, ..self }
	}

	// Fold `T is Trait` through registered claims.
	pub(super) fn with_world(self, world: &'a World) -> Self {
		TypeCtx { world: Some(world), ..self }
	}

	pub fn field(&self, p: &Param) -> Result<FieldDef, Diagnostic> {
		Ok(FieldDef {
			name: p.name.clone(),
			typ: self.resolve(&p.typ, p.span)?,
			default: p.default.clone(),
			embedded: embedded(p),
			annotations: qualify_anns(self.scope, &p.annotations),
		})
	}

	// Named types with a C layout.
	pub fn is_c(&self, name: &str) -> bool {
		is_c_struct(self.consts.anns, name)
			|| (self.enums.borrow().get(name)).is_some_and(|vs| !vs.is_empty() && !enum_boxed(vs))
	}

	// The discriminant an atom names in a payload-free enum.
	pub fn unit_disc(&self, typ: &Typ, atom: &str) -> Option<i64> {
		let Typ::Enum(name) = typ else { return None };
		let enums = self.enums.borrow();
		let vs = enums.get(name).filter(|vs| !enum_boxed(vs))?;
		vs.iter().find(|v| v.name == atom).map(|v| v.disc)
	}

	// A niche Option's none word.
	pub fn opt_niche(&self, typ: &Typ) -> Option<i64> {
		let Typ::Enum(n) = typ else { return None };
		let arg = n.strip_prefix(role::OPTION.path())?.strip_prefix('[')?;
		let bare = arg.split(' ').find(|w| !w.starts_with('@'))?;
		if arg.starts_with('^') || bare.starts_with("fn(") || bare == "Error]" || self.nullable(typ).is_some() {
			return Some(0);
		}
		let enums = self.enums.borrow();
		let variants = enums.get(bare.strip_suffix(']')?).filter(|vs| !enum_boxed(vs))?;
		(0..).find(|tag| variants.iter().all(|v| v.disc != *tag))
	}

	// The owning pointer held by a nullable pointer.
	pub fn nullable(&self, typ: &Typ) -> Option<Typ> {
		self.option_inner(typ)
			.filter(|inner| matches!(inner, Typ::Str | Typ::Array(_) | Typ::Map(..)))
	}

	// Fill in the fields a self-nested struct drops to stay finite.
	pub fn full(&self, typ: &Typ) -> Typ {
		self.unshed(typ).unwrap_or_else(|| typ.clone())
	}

	// Look up the fields of a self-nested struct truncated to its name.
	pub fn unshed(&self, typ: &Typ) -> Option<Typ> {
		let Typ::Struct(n, []) = typ else { return None };
		let fields = self.structs.get(n).filter(|fs| !fs.is_empty())?;
		Some(Typ::Struct(n.clone(), fields.clone()))
	}

	// Each field's offset.
	pub fn layout(&self, typ: &Typ) -> Option<Layout> {
		let (mut fields, mut off) = (Vec::new(), 0);
		for t in self.full(typ).slots()? {
			let words = 1 + self.inline_opt(typ, &t) as i32;
			let size = (words * 8).max(elem_size(&t) as i32);
			fields.push(Field { off, words, typ: t });
			off += size;
		}
		Some(Layout { fields, size: off as u32 })
	}

	// Whether a field of `owner` holds a boxed Option inline.
	pub fn inline_opt(&self, owner: &Typ, field: &Typ) -> bool {
		matches!(owner, Typ::Struct(..)) && self.option_inner(field).is_some() && self.enum_box(field)
	}

	// Whether an enum is a heap-boxed tagged union.
	pub fn enum_box(&self, typ: &Typ) -> bool {
		let Typ::Enum(name) = typ else { return false };
		self.enums.borrow().get(name).is_some_and(|vs| enum_boxed(vs))
			&& self.opt_niche(typ).is_none()
			&& !self.reaches(typ, name, &mut vec![])
	}

	// Whether a type's parts reach back to an enum of the given name.
	fn reaches(&self, typ: &Typ, name: &str, seen: &mut Vec<String>) -> bool {
		let parts = match typ {
			Typ::Enum(n) if n == name && !seen.is_empty() => return true,
			Typ::Enum(n) if !seen.contains(n) => {
				seen.push(n.clone());
				let variants = self.enums.borrow().get(n).cloned().unwrap_or_default();
				variants.into_iter().flat_map(|v| v.payload).collect()
			}
			Typ::Array(t) | Typ::FixedArray(t, _) | Typ::Map(_, t) => vec![(**t).clone()],
			t => t.slots().unwrap_or_default(),
		};
		parts.iter().any(|t| self.reaches(t, name, seen))
	}

	// A generic instance's substitution.
	pub fn with_type_params(self, type_params: &'a HashMap<String, Typ>) -> Self {
		TypeCtx { type_params, ..self }
	}

	// A trait object's trait and its bound params.
	pub fn trait_instance(&self, tn: &str) -> (&'a TraitItem<'a>, HashMap<String, Typ>) {
		let item = &self.traits[tn.split('[').next().unwrap_or(tn)];
		let args = self.generics.instance_args(tn).unwrap_or_default();
		let names = item.1.type_params.iter().map(|p| p.name.clone());
		(item, names.zip(args).collect())
	}
}

// The fixed-name builtin types.
pub(crate) fn builtin(name: &str) -> Option<Typ> {
	Some(match name {
		"int" => Typ::Int(64),
		"uint" => Typ::UInt(64),
		"isize" => Typ::ISize,
		"usize" => Typ::USize,
		"float" => Typ::Float(64),
		"rune" => Typ::Rune,
		"bool" => Typ::Bool,
		"string" => Typ::Str,
		"cstr" => Typ::CStr,
		"atom" => Typ::Atom,
		"any" => Typ::Any,
		"typeid" | "type" => Typ::TypeId,
		"()" => Typ::unit(),
		"Error" => Typ::Error,
		"Ast" => Typ::Ast,
		_ => return None,
	})
}

// Aggregate slots.
pub(crate) fn word_slot(typ: Typ, span: Span) -> Result<Typ, Diagnostic> {
	match typ {
		Typ::Int(128) | Typ::UInt(128) => fail(
			format!("`{typ}` can't live in a tuple or enum payload yet"),
			span,
			"use a struct field",
		),
		_ => Ok(typ),
	}
}

// A sized numeric type.
pub(crate) fn sized(name: &str, span: Span) -> Option<Result<Typ, Diagnostic>> {
	let width: u16 = name.get(1..)?.parse().ok()?;
	let kind = name.as_bytes()[0];
	Some(match kind {
		b'i' | b'u' if width == 0 || (width > 64 && width != 128) => {
			let label = if kind == b'i' { "integer" } else { "unsigned integer" };
			let msg = format!("{label} width {width} out of range");
			fail(msg, span, "width must be 1-64 or 128")
		}
		b'i' => Ok(Typ::Int(width)),
		b'u' => Ok(Typ::UInt(width)),
		b'f' if matches!(width, 16 | 32 | 64 | 128) => Ok(Typ::Float(width)),
		b'f' => {
			let msg = format!("unsupported float width f{width}");
			fail(msg, span, "supported widths: f16, f32, f64, f128")
		}
		_ => return None,
	})
}

// nested generic instantiations allowed before calling it recursive
pub(crate) const MAX_GENERIC_DEPTH: usize = 64;

impl TypeCtx<'_> {
	// Fold an expression to a comptime int.
	pub(crate) fn const_int(&self, e: &Expr) -> Option<i64> {
		match fold_const(e, self.consts.map, self.scope)? {
			Expr::Int(n) => int_word(n),
			_ => None,
		}
	}

	// Get the ints covered by a literal key, an open one ending at `size`.
	pub(crate) fn const_keys(&self, e: &Spanned<Expr>, size: Option<i64>) -> Option<impl Iterator<Item = i64> + use<>> {
		let (start, end, inclusive) = e.0.bounds().unwrap_or((Some(e), Some(e), true));
		let (first, second) = match start.and_then(|start| start.0.bounds()) {
			Some((first, second @ Some(_), false)) => (first, second),
			_ => (start, None),
		};
		let first = first.map_or(Some(0), |first| self.const_int(&first.0))?;
		let end = end.map_or(size, |end| self.const_int(&end.0))?;
		let step = second
			.map_or(Some(1), |second| self.const_int(&second.0)?.checked_sub(first))
			.filter(|step| *step != 0)?;
		let more = move |i: &i64| end.saturating_sub(*i).signum() == step.signum() || inclusive && *i == end;
		Some(std::iter::successors(Some(first), move |i| i.checked_add(step)).take_while(more))
	}

	// Get the fixed array built by a type expression.
	pub(crate) fn keyed_array(&self, target: &Typ, entries: &[(Spanned<Expr>, Spanned<Expr>)]) -> Option<Typ> {
		if matches!(target, Typ::Map(..)) || target.keyed().is_some() {
			return None;
		}
		let last = entries
			.iter()
			.try_fold(-1, |last, (k, _)| Some(self.const_keys(k, None)?.fold(last, i64::max)))?;
		let len = usize::try_from(last).ok()? + 1;
		Some(Typ::FixedArray(Box::new(target.clone()), len))
	}

	// Resolve a type expression to a concrete `Typ`.
	pub fn resolve(&self, te: &TypeExpr, span: Span) -> Result<Typ, Diagnostic> {
		match te {
			TypeExpr::Name(name) => self.named(name, span),
			TypeExpr::Resolved(key) => self.with_scope(&NO_SCOPE).named(key, span),
			TypeExpr::ResolvedGeneric(key, args) => self
				.with_scope(&NO_SCOPE)
				.resolve(&TypeExpr::Generic(key.clone(), args.clone()), span),
			TypeExpr::Tuple(elems) => {
				let fields = elems
					.iter()
					.map(|(n, e)| Ok((n.clone(), word_slot(self.resolve(e, span)?, span)?)))
					.collect::<Result<Vec<_>, _>>()?;
				Ok(Typ::Tuple(fields))
			}
			TypeExpr::Variadic(_) => fail("`..T` is only allowed as a parameter type", span, "not a parameter"),
			TypeExpr::Unquote(_) => fail("unquote outside a macro template", span, "stray unquote"),
			TypeExpr::Infer(e) => super::static_typ(&e.0, self, e.1),
			TypeExpr::Array(elem) => Ok(Typ::Array(Box::new(self.resolve(elem, span)?))),
			TypeExpr::Value(arg) => self.value_arg(arg),
			TypeExpr::FixedArray(elem, len) => {
				if let Expr::Ident(name) = &len.0
					&& let Ok(k) = self.named(name, span)
				{
					let elem = Box::new(self.resolve(elem, span)?);
					// enum indices
					let variants = self.enums.borrow().get(&k.key()).filter(|vs| !enum_boxed(vs)).map(Vec::len);
					return match k {
						Typ::Const(lit) if let Expr::Int(n) = *lit => Ok(Typ::FixedArray(elem, n as usize)),
						// ordinal sets
						_ if elem.is_unit() && self.assoc_int(name, "count").is_some_and(|n| n <= 1 << 16) => {
							let bits = TypeExpr::Generic(role::BITS.path().into(), vec![TypeExpr::Name(name.clone())]);
							self.resolve(&bits, span)
						}
						Typ::Enum(e) if let Some(n) = variants => Ok(Typ::Annotated(
							vec![format!("[{e}]")],
							Box::new(Typ::FixedArray(elem, n)),
						)),
						_ => Ok(Typ::Map(Box::new(k), elem)),
					};
				}
				Ok(Typ::FixedArray(
					Box::new(self.resolve(elem, span)?),
					self.array_len(len)?,
				))
			}
			TypeExpr::Ref(inner) => Ok(Typ::Ref(Box::new(self.resolve(inner, span)?))),
			TypeExpr::AtomSum(names) => {
				let mut seen = HashSet::new();
				if let Some(dup) = names.iter().find(|n| !seen.insert(*n)) {
					return fail(format!("duplicate atom `:{dup}` in sum type"), span, "repeated atom");
				}
				let variants = (names.iter().enumerate())
					.map(|(disc, name)| VariantInfo::new(name.clone(), disc as i64, vec![]))
					.collect();
				Ok(Typ::Sum(String::new(), variants))
			}
			TypeExpr::Sum(ms) => self.resolve_sum(ms, span),
			TypeExpr::AnonStruct(params) => {
				let fields = params.iter().map(|p| self.field(p)).collect::<Result<Vec<_>, _>>()?;
				let shape: Vec<_> = fields.iter().map(|f| format!("{}: {}", f.name, f.typ.key())).collect();
				Ok(Typ::Struct(format!("struct{{{}}}", shape.join(", ")), fields))
			}
			TypeExpr::TupleStruct(name, fields) => {
				let fields = fields
					.iter()
					.map(|(n, te)| Ok((n.clone(), word_slot(self.resolve(te, span)?, span)?)))
					.collect::<Result<_, Diagnostic>>()?;
				Ok(Typ::TupleStruct(name.clone(), fields))
			}
			TypeExpr::Fn(params, ret) => {
				let params = params
					.iter()
					.map(|(n, a, p)| {
						Ok(FnParam {
							name: n.clone(),
							variadic: matches!(p, TypeExpr::Variadic(_)),
							..FnParam::new(access_wrap(*a, self.param(p, span)?))
						})
					})
					.collect::<Result<_, Diagnostic>>()?;
				Ok(Typ::Fn(params, Box::new(self.resolve(ret, span)?)))
			}
			TypeExpr::Annotated(anns, inner) => {
				let (names, inner) = (ann_names(self.scope, anns), self.resolve(inner, span)?);
				check_ann_typ(*self, &names, &inner, span)?;
				Ok(Typ::Annotated(names, Box::new(inner)))
			}
			TypeExpr::Map(TypeExpr::Name(name), v) => self.resolve(
				&TypeExpr::FixedArray(v.clone(), Box::new((Expr::Ident(name.clone()), span))),
				span,
			),
			TypeExpr::Map(k, v) => Ok(Typ::Map(
				Box::new(self.resolve(k, span)?),
				Box::new(self.resolve(v, span)?),
			)),
			TypeExpr::Generic(name, args) => {
				if let Some((m, t)) = name.rsplit_once('.').filter(|_| !name.contains("::"))
					&& let Some(vis) = self.scope.visible.get(m)
				{
					return self.resolve(&TypeExpr::Generic(format!("{}::{t}", vis.module), args.clone()), span);
				}

				// payload variants of an instance
				if let Some((head, variant)) = name.rsplit_once('.')
					&& let Ok(Typ::Enum(key)) = self.resolve(&TypeExpr::Generic(head.into(), args.clone()), span)
				{
					return self.with_scope(&NO_SCOPE).named(&format!("{key}.{variant}"), span);
				}

				let name = self.scope.lookup(name).unwrap_or(name);
				if let Some(def) = self.generics.structs.get(name) {
					let subst = self.generic_subst(name, &def.type_params, args, span)?;
					return self.instantiate(name, def, &subst, span);
				}

				if let Some(def) = self.generics.enums.get(name) {
					let subst = self.generic_subst(name, &def.type_params, args, span)?;
					return self.instantiate_enum(name, def, &subst, span);
				}

				if let Some((_, def, _)) = self.traits.get(name.as_str()) {
					let subst = self.generic_subst(name, &def.type_params, args, span)?;
					return Ok(Typ::Trait(self.register_instance(name, &def.type_params, &subst)));
				}

				if let Some((params, te)) = self.generics.aliases.get(name) {
					let type_params = &self.generic_subst(name, params, args, span)?;
					let inner = TypeCtx { type_params, ..*self };
					return Ok(match inner.resolve(te, span)? {
						Typ::TupleStruct(_, fields) => {
							let keys: Vec<_> = params.iter().map(|p| type_params[&p.name].key()).collect();
							Typ::TupleStruct(format!("{name}[{}]", keys.join(", ")), fields)
						}
						typ => typ,
					});
				}

				let msg = match self.structs.contains_key(name) || self.enums.borrow().contains_key(name) {
					true => format!("`{name}` is not generic"),
					false => format!("unknown type `{name}`"),
				};
				fail(msg, span, "no type arguments expected here")
			}
		}
	}

	// Fold a fixed-array length.
	fn array_len(&self, (e, span): &Spanned<Expr>) -> Result<usize, Diagnostic> {
		let mut e = e.clone();
		e.walk(&mut |e| {
			let path = match e {
				Expr::Ident(path) => path.clone(),
				Expr::Field { tuple: (Expr::Ident(name), _), field } => format!("{name}.{field}"),
				_ => return,
			};
			if let Some(n) = path.split_once('.').and_then(|(name, field)| self.assoc_int(name, field)) {
				*e = Expr::Int(n.into());
			}
		});
		match fold_const(&e, self.consts.map, self.scope) {
			Some(Expr::Int(n)) if n >= 0 => Ok(n as usize),
			_ => fail("an array length must be a constant", *span, "not a constant int"),
		}
	}

	// Whether a type is a fieldless enum.
	pub fn plain_enum(&self, typ: &Typ) -> bool {
		matches!(typ, Typ::Enum(n) if !enum_boxed(self.enums.borrow().get(n).map_or(&[], |vs| vs)))
	}

	// A type's args to its generic claims.
	pub fn claim_args(&self, typ: &Typ) -> Vec<Typ> {
		match typ {
			Typ::Array(elem) => vec![(**elem).clone()],
			Typ::Map(key, elem) => vec![(**key).clone(), (**elem).clone()],
			t if let Some((key, Typ::FixedArray(elem, _))) = t.keyed() => vec![key, (**elem).clone()],
			_ => self.generics.instance_args(&typ.key()).unwrap_or_default(),
		}
	}

	// `T.Slot`, the associated type a claim on `T` fills.
	fn assoc_type(&self, head: &str, slot: &str, span: Span) -> Option<Typ> {
		let typ = self.named(head, span).ok()?;
		if let Some(te) = self.aliases.get(&format!("{}::{slot}", typ.key())) {
			return self.resolve(te, span).ok();
		}
		let generic = format!("{}::{slot}", lower::base_name(&typ.key()));
		let (params, te) = self.generics.aliases.get(&generic)?;
		let own = params.iter().map(|p| p.name.clone()).zip(self.claim_args(&typ)).collect();
		self.with_type_params(&own).resolve(te, span).ok()
	}

	// `T.size`, `T.count`, or an int assoc const.
	pub fn assoc_int(&self, name: &str, field: &str) -> Option<i64> {
		let t = self.named(name, Span::default()).ok()?;
		let variants = self.enums.borrow().get(&t.key()).filter(|vs| !enum_boxed(vs)).map(Vec::len);
		match (field, variants, self.consts.map.get(&format!("{t}::{field}"))) {
			("size", ..) => t
				.c_size_align(self)
				.map(|(n, _)| n)
				.or_else(|| Some(self.layout(&t)?.size))
				.map(i64::from),
			("count", Some(n), _) => Some(n as i64),
			(.., Some((Expr::Int(n), _))) => int_word(*n),
			("bits", ..) => t.int_bits().map(i64::from),
			("count", ..) => t
				.int_bounds()
				.and_then(|(lo, hi)| i64::try_from(hi.checked_sub(lo)?.checked_add(1)?).ok())
				.filter(|n| *n > 0),
			_ => None,
		}
	}

	// A bound that names a type rather than a trait makes the param a value.
	pub fn value_param(&self, p: &TypeParam) -> bool {
		if p.value_type.is_some() {
			return true;
		}
		p.bound.as_deref().is_some_and(|b| {
			!self.traits.contains_key(b)
				&& (self.named(b, Span::default()).is_ok() || Self::builtin_type(b.rsplit("::").next().unwrap_or(b)))
		})
	}

	// Resolve one bracket argument.
	pub fn arg_typ(&self, p: &TypeParam, te: &TypeExpr, span: Span) -> Result<Typ, Diagnostic> {
		let value = self.value_param(p);
		// anon args take the bound
		let te = &match te {
			TypeExpr::Value(arg) if value => {
				let mut arg = arg.clone();
				match &mut arg.0 {
					Expr::StructLit { name, .. } if name.is_empty() => *name = p.bound.clone().unwrap_or_default(),
					Expr::EnumShorthand { .. } | Expr::DotTuple(_) => {
						let bound = TypeExpr::Name(p.bound.clone().unwrap_or_default());
						let target = Box::new((p.value_type.clone().unwrap_or(bound), arg.1));
						arg.0 = Expr::Cast { target, args: vec![(*arg).clone()] };
					}
					_ => {}
				}
				TypeExpr::Value(arg)
			}
			te => te.clone(),
		};
		let typ = match (self.resolve(te, span), te) {
			(_, TypeExpr::AtomSum(atoms)) if value && atoms.len() == 1 => {
				Typ::Const(Box::new(Expr::Atom(atoms[0].clone())))
			}
			(Ok(typ), _) => typ,
			(Err(_), TypeExpr::Name(n)) if value => self.value_arg(&(Expr::Ident(n.clone()), span))?,
			(Err(e), _) => return Err(e),
		};
		match (value, typ) {
			(true, Typ::Const(lit)) => {
				let bound = p.bound.as_deref().unwrap_or_default();
				let want = (p
					.value_type
					.as_ref()
					.map_or_else(|| self.named(bound, span), |te| self.resolve(te, span)))
				.or_else(|e| builtin(bound.rsplit("::").next().unwrap_or(bound)).ok_or(e))?;
				if super::static_typ(&lit, self, span).is_ok_and(|t| t == want) {
					return Ok(Typ::Const(lit));
				}
				let msg = || format!("`{}` is a `{want}` parameter", p.name);
				Ok(Typ::Const(Box::new(typed_lit(*self, (*lit, span), &want, msg)?.0)))
			}
			(false, typ) if !matches!(typ, Typ::Const(_)) => Ok(typ),
			(_, typ) => {
				let msg = format!("`{}` is a {} parameter", p.name, if value { "value" } else { "type" });
				fail(msg, span, format!("got `{typ}`"))
			}
		}
	}

	// Fold a bracket value arg to a literal.
	fn value_arg(&self, arg: &Spanned<Expr>) -> Result<Typ, Diagnostic> {
		match self.fold(arg)? {
			Expr::TypePat(te) => self.resolve(&te, arg.1),
			lit => Ok(Typ::Const(Box::new(lit))),
		}
	}

	// Fold a comptime expression to a literal.
	pub fn fold(&self, arg: &Spanned<Expr>) -> Result<Expr, Diagnostic> {
		let mut arg = arg.clone();
		arg.0.walk(&mut |e| {
			if let Expr::Ident(n) = e
				&& let Some(typ) = self.type_params.get(n)
			{
				match typ {
					Typ::Const(lit) => *e = (**lit).clone(),
					typ => *e = type_expr(typ).map_or(Expr::Ident(n.clone()), Expr::TypePat),
				}
			}
		});
		match (fold_const(&arg.0, self.consts.map, self.scope), self.consts.comp) {
			(Some(lit), _) => Ok(lit),
			(None, Some((program, stage0))) => {
				let module = Some(self.scope.module.as_str()).filter(|m| !m.is_empty()).unwrap_or("main");
				super::comp::fold(arg, module, self.consts.map, program, &mut stage0.borrow_mut())
			}
			(None, None) => fail("a value argument must be a constant", arg.1, "not a constant"),
		}
	}

	// Resolve `args` against `params`.
	fn generic_subst(
		&self,
		name: &str,
		params: &[TypeParam],
		args: &[TypeExpr],
		span: Span,
	) -> Result<HashMap<String, Typ>, Diagnostic> {
		let mut subst = HashMap::new();
		for (i, param) in params.iter().enumerate() {
			let typ = match (args.get(i), &param.default) {
				(Some(arg), _) if args.len() <= params.len() => self.arg_typ(param, arg, span)?,
				(None, Some(_)) if i == 1 && name == role::SPAN.path() => Typ::step(&subst[&params[0].name]),
				// let defaults name earlier params
				(None, Some((default, _))) => self.with_type_params(&subst).arg_typ(param, default, span)?,
				_ => return arity_err(&format!("`{name}`"), params.len(), args.len(), "type argument", span),
			};

			if param.bound.as_deref() == Some(role::ISOLATED_TRAIT.path())
				&& let Some(t) = self.unisolated(&typ, &mut Vec::new())
			{
				let msg = format!("`{typ}` does not claim `Isolated`");
				return fail(msg, span, format!("`{t}` can't cross threads"));
			}

			subst.insert(param.name.clone(), typ);
		}
		Ok(subst)
	}

	// The part of a type that can't cross threads.
	pub fn unisolated(&self, typ: &Typ, seen: &mut Vec<String>) -> Option<Typ> {
		let parts = match typ {
			Typ::Ref(_) | Typ::Any | Typ::Closure(..) => return Some(typ.clone()),
			Typ::Annotated(a, _) if a.iter().any(|a| a == role::ISOLATED.path()) => return None,
			Typ::Enum(n) if !seen.contains(n) => {
				seen.push(n.clone());
				let vs = self.enums.borrow().get(n).cloned().unwrap_or_default();
				vs.into_iter().flat_map(|v| v.payload).collect()
			}
			Typ::Sum(n, vs) => match n.is_empty() {
				true => vs.iter().flat_map(|v| v.payload.clone()).collect(),
				false => self
					.named_sum(n, Span::default())
					.unwrap_or_default()
					.into_iter()
					.flat_map(|v| v.payload)
					.collect(),
			},
			Typ::Array(t) | Typ::FixedArray(t, _) | Typ::Map(_, t) | Typ::Annotated(_, t) => vec![(**t).clone()],
			Typ::TupleStruct(_, fs) => fs.iter().map(|(_, t)| t.clone()).collect(),
			t => t.slots().unwrap_or_default(),
		};
		parts.iter().find_map(|t| self.unisolated(t, seen))
	}

	// Move one level deeper into a self-referential type, failing past the limit.
	pub(super) fn nested(&self, name: &str, span: Span, label: &str) -> Result<Self, Diagnostic> {
		if self.depth > MAX_GENERIC_DEPTH {
			return fail(format!("`{name}` recurses without end"), span, label);
		}
		Ok(TypeCtx { depth: self.depth + 1, ..*self })
	}

	// Record an instance's type args under its display name.
	fn register_instance(&self, name: &str, params: &[TypeParam], subst: &HashMap<String, Typ>) -> String {
		let concrete: Vec<Typ> = params.iter().map(|p| subst[&p.name].clone()).collect();
		let args: Vec<_> = concrete.iter().map(Typ::key).collect();
		let display = format!("{name}[{}]", args.join(", "));
		self.generics
			.instance_args
			.borrow_mut()
			.entry(display.clone())
			.or_insert(concrete);
		display
	}

	// Resolve a `where` predicate to its type and trait instance.
	pub fn where_pred(
		&self,
		(te, (name, args)): &(TypeExpr, TraitRef),
		span: Span,
	) -> Result<(Typ, String), Diagnostic> {
		let tn = self.scope.qualify_trait(name);
		if !is_hook_trait(&tn) && !self.traits.contains_key(tn.as_str()) {
			return fail(format!("unknown trait `{name}`"), span, "no such trait");
		}
		let bound = match args.is_empty() {
			true => tn,
			false => self.trait_key(&tn, args, span)?,
		};
		Ok((self.resolve(te, span)?, bound))
	}

	// The key of trait `tn` given `args`, defaults filling the rest.
	pub fn trait_key(&self, tn: &str, args: &[Spanned<TypeExpr>], span: Span) -> Result<String, Diagnostic> {
		let te = TypeExpr::Generic(tn.into(), args.iter().map(|a| a.0.clone()).collect());
		Ok(self.resolve(&te, span)?.to_string())
	}

	// Substitute `subst` into a generic struct's fields, yielding an ordinary `Typ::Struct`.
	pub fn instantiate(
		&self,
		name: &str,
		def: &GenericStructDef,
		subst: &HashMap<String, Typ>,
		span: Span,
	) -> Result<Typ, Diagnostic> {
		let inner = self
			.nested(name, span, "would require infinitely nested fields")?
			.with_type_params(subst)
			.with_scope(&def.scope);
		let display = self.register_instance(name, &def.type_params, subst);
		let cached = self.generics.yielded.borrow().get(&display).cloned();
		let yielded = match cached {
			Some(yielded) => yielded,
			None => {
				let (mut comps, mut yielded) = (def.comps.clone(), vec![]);
				let module = if def.scope.module.is_empty() {
					"main"
				} else {
					&def.scope.module
				};
				comp::instantiate(&mut comps, &inner, module, self.consts.map)?;
				comp::splice_fields(&mut comps, Some(&mut yielded));
				self.generics.yielded.borrow_mut().insert(display.clone(), yielded.clone());
				yielded
			}
		};
		let fields = (def.fields.iter().chain(&yielded))
			.map(|f| inner.field(f))
			.collect::<Result<Vec<_>, _>>()?;
		Ok(Typ::Struct(display, fields))
	}

	// Substitute `subst` into a generic enum's variants.
	pub fn instantiate_enum(
		&self,
		name: &str,
		def: &GenericEnumDef,
		subst: &HashMap<String, Typ>,
		span: Span,
	) -> Result<Typ, Diagnostic> {
		let inner = self
			.nested(name, span, "would require infinitely nested variants")?
			.with_type_params(subst)
			.with_scope(&def.scope);
		let display = self.register_instance(name, &def.type_params, subst);
		if self.enums.borrow().contains_key(&display) {
			return Ok(Typ::Enum(display));
		}
		// name-only first, so a self-referential payload resolves instead of recursing
		self.enums.borrow_mut().insert(display.clone(), Vec::new());
		let variants = build_variants(&def.variants, inner)?;
		self.enums.borrow_mut().insert(display.clone(), variants);
		Ok(Typ::Enum(display))
	}

	// Type names owned by the compiler.
	pub fn builtin_type(name: &str) -> bool {
		builtin(name).is_some() || matches!(name, "array" | "map" | "fn") || sized(name, Span::default()).is_some()
	}

	// An instance of the core generic enum `key` binds.
	pub fn core_enum(&self, key: role::Role, args: &[Typ]) -> Typ {
		let name = key.path();
		let def = self.generics.enums.get(name).expect("core declares it");
		let subst = (def.type_params.iter().zip(args))
			.map(|(p, a)| (p.name.clone(), a.clone()))
			.collect();
		(self.instantiate_enum(name, def, &subst, Span::default()))
			.unwrap_or_else(|_| unreachable!("{name} does not recurse"))
	}

	// The type args of a core generic enum instance.
	fn instance_of(&self, typ: &Typ, base: &str) -> Option<Vec<Typ>> {
		match typ {
			Typ::Enum(n) if n.split('[').next() == Some(base) => self.generics.instance_args(n),
			_ => None,
		}
	}

	pub fn option_inner(&self, typ: &Typ) -> Option<Typ> {
		self.instance_of(typ, role::OPTION.path())?.pop()
	}

	pub fn result_parts(&self, typ: &Typ) -> Option<(Typ, Typ)> {
		let [ok, err] = <[Typ; 2]>::try_from(self.instance_of(typ, role::RESULT.path())?).ok()?;
		Some((ok, err))
	}

	// The tuple an Option or Result is returned as.
	pub fn ret_pack(&self, ret: &Typ) -> Option<Typ> {
		let (ok, flag, slot) = match self.result_parts(ret) {
			Some((ok, err)) => (ok, role::PACK_ERR, self.core_enum(role::OPTION, &[err])),
			None if self.opt_niche(ret).is_some() => return None,
			None => (self.option_inner(ret)?, role::PACK_OK, Typ::Bool),
		};

		let word = |(_, t): &(_, Typ)| matches!(t, Typ::Int(_) | Typ::UInt(_) | Typ::Float(_) | Typ::Rune | Typ::Str);
		let lead = match &ok {
			Typ::Tuple(fields) if fields.len() > 1 && fields.iter().all(word) => fields.clone(),
			ok => vec![(None, ok.clone())],
		};

		// a struct rides as its pointer, null when unset
		((ok.by_pointer() || self.inert(&ok, &mut vec![])) && (slot == Typ::Bool || self.opt_niche(&slot).is_some()))
			.then(|| Typ::Tuple([lead, vec![(Some(flag.into()), slot)]].concat()))
	}

	// How many words a returned struct is spread across.
	pub fn spread_words(&self, typ: &Typ) -> Option<usize> {
		let typ = match typ {
			Typ::Tuple(fields)
				if let [(None, ok), _] = &fields[..]
					&& self.pack_ret(typ).is_some() =>
			{
				ok
			}
			typ => typ,
		};
		Some(self.layout(typ.by_pointer().then_some(typ)?)?.size as usize / 8)
	}

	// Whether a payload rides a pack, with no `Drop` to run on its zero and no `?Self` to rebox behind a vtable.
	fn inert(&self, typ: &Typ, seen: &mut Vec<String>) -> bool {
		match typ {
			Typ::Tuple(fields) => !fields.is_empty() && fields.iter().all(|(_, field)| self.inert(field, seen)),
			Typ::Enum(name) if seen.contains(name) => true,
			Typ::Enum(name) => {
				seen.push(name.clone());
				let variants = self.enums.borrow().get(name).cloned().unwrap_or_default();
				variants
					.iter()
					.all(|variant| variant.payload.iter().all(|field| self.inert(field, seen)))
			}
			_ => matches!(
				typ,
				Typ::Int(_)
					| Typ::UInt(_)
					| Typ::Float(_)
					| Typ::Bool
					| Typ::Rune
					| Typ::ISize
					| Typ::USize
					| Typ::Str
					| Typ::Array(_)
					| Typ::Map(..)
			),
		}
	}

	// The `?T` or `!T` a return pack stands for.
	pub fn pack_ret(&self, pack: &Typ) -> Option<Typ> {
		let Typ::Tuple(fields) = pack else { return None };
		let [lead @ .., (Some(name), slot)] = &fields[..] else {
			return None;
		};
		let ok = lead_typ(lead);
		match name.as_str() {
			role::PACK_ERR => Some(self.core_enum(role::RESULT, &[ok, self.option_inner(slot)?])),
			role::PACK_OK => Some(self.core_enum(role::OPTION, &[ok])),
			_ => None,
		}
	}

	// The `some`/`ok` payload type.
	pub fn happy(&self, typ: &Typ) -> Option<Typ> {
		let typ = &self.pack_ret(typ).unwrap_or_else(|| typ.clone());
		self.option_inner(typ).or_else(|| Some(self.result_parts(typ)?.0))
	}

	// Whether a fn returns a propagator.
	pub fn fallible(&self, typ: &Typ) -> bool {
		self.happy(typ).is_some_and(|ok| ok.is_unit())
	}

	// Resolve a named type.
	pub fn named(&self, name: &str, span: Span) -> Result<Typ, Diagnostic> {
		if let Some(typ) = self.type_params.get(name) {
			return Ok(typ.clone());
		}
		if let Some(typ) = self.self_type.filter(|_| name == "Self") {
			return self.with_scope(&NO_SCOPE).named(typ, span);
		}

		if name == "$?" {
			// an omitted param type that no expected fn type filled in
			return fail("parameter needs a type", span, "nothing here supplies one");
		}

		// payload variants refine their enum
		if let Some((head, variant)) = name.rsplit_once('.')
			&& let Ok(Typ::Enum(e)) = self.named(head, span)
			&& let variants = &self.enums.borrow()[&e]
			&& (variants.is_empty() || variants.iter().any(|v| v.name == variant))
		{
			return match variants.iter().any(|v| v.name == variant && v.payload.is_empty()) {
				true => fail(
					format!("`{name}` has no fields to be a type"),
					span,
					"use the enum type",
				),
				false => Ok(Typ::Enum(e).refined(variant)),
			};
		}

		if let Some((head, slot)) = name.rsplit_once('.')
			&& let Some(typ) = self.assoc_type(head, slot, span)
		{
			return Ok(typ);
		}

		if let Some((m, t)) = name.rsplit_once('.').filter(|_| !name.contains("::")) {
			let Some(vis) = self.scope.visible.get(m) else {
				if let Ok(Typ::Enum(_)) = self.named(m, span) {
					return fail(format!("`{m}` has no variant `{t}`"), span, "no such variant");
				}
				return fail(format!("unknown module `{m}`"), span, "not imported");
			};
			let Some(t) = vis.only.as_ref().map_or(Some(t), |only| only.get(t).map(String::as_str)) else {
				return fail(format!("`{name}` is not part of `{m}`"), span, "not in this import");
			};
			return self.named(&format!("{}::{t}", vis.module), span);
		}

		// named by an instance's key
		if let Some((base, _)) = name.split_once('[')
			&& let Some(def) = self.generics.structs.get(base)
			&& let Some(args) = self.generics.instance_args(name)
		{
			let subst = def.type_params.iter().map(|p| p.name.clone()).zip(args).collect();
			return self.instantiate(base, def, &subst, span);
		}

		if let Some(typ) = builtin(name) {
			return Ok(typ);
		}
		if let Some("8" | "16" | "32" | "64") = name.strip_prefix('b') {
			return Ok(Typ::Annotated(vec![name.into()], Box::new(Typ::Bool)));
		}
		if let Some(result) = sized(name, span) {
			return result;
		}

		let slot = (self.self_type.map(|t| format!("{t}::{name}"))).filter(|key| self.aliases.contains_key(key));
		self.scope.clash(name, span)?;
		let name = match self.scope.lookup(name).map(String::as_str) {
			Some(q) if q != name => q,
			_ if let Some(key) = &slot => key,
			None if !self.scope.module.is_empty() && !name.contains("::") => {
				return fail(format!("unknown type `{name}`"), span, "not a known type");
			}
			_ => name,
		};

		if let Some(te) = self.aliases.get(name) {
			if matches!(te, TypeExpr::Sum(_) | TypeExpr::AtomSum(_)) {
				if self.depth == 0 {
					self.named_sum(name, span)?;
				}
				return Ok(Typ::Sum(name.to_string(), vec![]));
			}
			return self.resolve(te, span);
		}
		if let Some(fields) = self.structs.get(name) {
			return Ok(Typ::Struct(name.to_string(), fields.clone()));
		}
		if self.enums.borrow().contains_key(name) {
			return Ok(Typ::Enum(name.to_string()));
		}
		let params = (self.generics.structs.get(name).map(|def| &def.type_params))
			.or_else(|| Some(&self.generics.enums.get(name)?.type_params))
			.or_else(|| Some(&self.traits.get(name)?.1.type_params));
		if let Some(params) = params {
			if params.is_empty() {
				return Ok(Typ::Trait(name.to_string()));
			}
			if params.iter().any(|p| p.default.is_none()) {
				let name = display_name(name);
				let msg = format!("`{name}` needs type arguments");
				return fail(msg, span, format!("try `{name}[...]`"));
			}
			return self.resolve(&TypeExpr::Generic(name.to_string(), vec![]), span);
		}
		fail(format!("unknown type `{name}`"), span, "not a known type")
	}

	// A named sum's members.
	pub fn named_sum(&self, name: &str, span: Span) -> Result<Vec<VariantInfo>, Diagnostic> {
		Ok(
			match self.nested(name, span, "splices itself")?.resolve(&self.aliases[name], span)? {
				Typ::Sum(_, vs) => vs,
				_ => vec![],
			},
		)
	}

	// Resolve a sum type.
	fn resolve_sum(&self, members: &[TypeExpr], span: Span) -> Result<Typ, Diagnostic> {
		let mut variants: Vec<VariantInfo> = Vec::with_capacity(members.len());
		for m in members {
			match m {
				TypeExpr::AtomSum([atom]) => variants.push(VariantInfo::new(atom.clone(), 0, vec![])),
				_ => match self.resolve(m, span)? {
					Typ::Sum(n, inner) if inner.is_empty() => variants.extend(self.named_sum(&n, span)?),
					Typ::Sum(_, inner) => variants.extend(inner),
					t => variants.push(VariantInfo::new(t.to_string(), 0, vec![t])),
				},
			}
		}
		let mut seen = HashSet::new();
		for (disc, v) in variants.iter_mut().enumerate() {
			v.disc = disc as i64;
			if !seen.insert(v.name.clone()) {
				let msg = format!("duplicate member `{}` in sum type", v.name);
				return fail(msg, span, "repeated member");
			}
		}
		Ok(Typ::Sum(String::new(), variants))
	}

	// A param type, mapping varargs to its array type.
	pub fn param(&self, te: &TypeExpr, span: Span) -> Result<Typ, Diagnostic> {
		match te {
			TypeExpr::Variadic(elem) => Ok(Typ::Array(Box::new(self.resolve(elem, span)?))),
			_ => self.resolve(te, span),
		}
	}

	pub fn resolve_params(&self, params: &[Param]) -> Result<Vec<(String, Typ, Access)>, Diagnostic> {
		params
			.iter()
			.map(|p| {
				check_reserved(&p.name, p.span)?;
				let typ = self.param(&p.typ, p.span)?;
				let lendable = matches!(
					typ.variant().map_or(&typ, |(_, enum_typ)| enum_typ),
					Typ::Int(_)
						| Typ::UInt(_)
						| Typ::ISize
						| Typ::USize
						| Typ::Float(_)
						| Typ::Bool
						| Typ::Rune
						| Typ::Array(_)
						| Typ::FixedArray(..)
						| Typ::Map(..)
						| Typ::Struct(..)
						| Typ::TupleStruct(..)
						| Typ::Str
						| Typ::Enum(_)
						| Typ::Sum(..)
						| Typ::Tuple(_)
						| Typ::Ref(_)
						| Typ::Trait(_)
				);
				if p.access == Access::Mut && !lendable {
					let msg = "this type can't be a `mut` parameter";
					return fail(msg, p.span, format!("{typ} has no address to lend"));
				}
				Ok((p.name.clone(), typ, p.access))
			})
			.collect()
	}

	// Resolve a param list and optional return type annotation.
	pub fn resolve_params_ret(&self, params: &[Param], ret: &TypeSlot) -> Result<ParamsRet, Diagnostic> {
		let params = self.resolve_params(params)?;
		let ret = ret
			.as_ref()
			.map(|(te, span)| Ok::<_, Diagnostic>((self.resolve(te, *span)?, *span)))
			.transpose()?;
		Ok((params, ret))
	}
}
