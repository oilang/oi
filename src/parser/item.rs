use super::{
	Member, P, Parsers, Rec, Rule, Tokens, brace, bracket, fn_def, group_untyped, ident, list, list1, loose_list,
	named_ret, paren, spanned, split_members, trailing_list, trailing_list1,
};
use crate::ast::{
	Claim, EnumDef, EnumVariant, Expr, Func, Param, Spanned, StructDef, TraitDef, TypeExpr, TypeParam, Vis,
};
use crate::lexer::Token;

use chumsky::prelude::*;

// A `{}` body of doc-carrying members.
fn doc_body<'token, I: Tokens<'token>, O>(member: impl Rule<'token, I, O>) -> impl Rule<'token, I, Vec<O>> {
	let docs = select! { Token::Doc(_) => () }.or(just(Token::DocBreak).ignored()).repeated();
	brace(
		docs.ignore_then(member)
			.separated_by(one_of([Token::Comma, Token::Semicolon]).or_not())
			.allow_trailing()
			.collect()
			.then_ignore(docs),
	)
}

// The item definition grammar.
pub(super) fn item<'token, I: Tokens<'token>>(
	p: &Parsers<'token, I>,
	mut item: Rec<'token, I, Spanned<Expr>>,
	mut attr_macro: Rec<'token, I, Spanned<Expr>>,
	mut anon_fields: Rec<'token, I, Vec<Param>>,
	mut block_item: Rec<'token, I, Spanned<Expr>>,
) -> P<'token, I, Spanned<Expr>> {
	let name_head = p.def_name.clone().then(p.type_params.clone());
	let item_head = name_head.clone().then_ignore(just(Token::DoubleColon));
	let vis = just(Token::Pub)
		.ignore_then(paren(just(Token::Ident("package".into()))).to(Vis::Package).or_not())
		.map(|v| v.unwrap_or(Vis::Pub));

	// fn defs
	let pred = ident().map(TypeExpr::Name).then_ignore(just(Token::Colon));
	let trait_ref = p
		.lit_path
		.clone()
		.then(bracket(list(spanned(p.type_expr.clone()))).or_not())
		.map(|(name, args)| (name, args.unwrap_or_default()));
	let wheres = list1(pred.then(trait_ref.clone()));
	let wheres = just(Token::Ident("where".into())).ignore_then(wheres).or_not();
	let func = item_head
		.clone()
		.then(spanned(just(Token::Comp).to(Expr::Ident("comp".into()))).or_not())
		.then_ignore(just(Token::Fn))
		.then(p.params.clone())
		.then(p.fn_ret.clone())
		.then(wheres.then(p.block.clone()))
		.then_ignore(just(Token::Pipeline).not())
		.validate(|((((head, comp), params), (bound, ret)), (wheres, body)), ex, emit| {
			if let Some(slot) = bound.iter().find(|s| params.0.iter().any(|p| p.name == s.name)) {
				emit.emit(I::fault(slot.span, format!("duplicate argument `{}`", slot.name)));
			}
			let body = named_ret(bound, body, ex.span());
			let f = fn_def(head, params, ret, wheres.unwrap_or_default(), body, ex.span());
			match comp {
				Some(c) => (Expr::Annotated(vec![c], Box::new(f)), ex.span()),
				None => f,
			}
		})
		.boxed();

	// struct defs
	let notes = p
		.same_line
		.clone()
		.ignore_then(p.annotation.clone())
		.repeated()
		.collect::<Vec<_>>();
	let struct_field = just(Token::Pub)
		.or_not()
		.then(ident())
		.then(
			p.param_type.clone().or(p
				.same_line
				.clone()
				.then(just(Token::Comma))
				.then(p.same_line.clone())
				.then(ident())
				.rewind()
				.to((TypeExpr::Name("$?".into()), None, false))),
		)
		.then(notes.clone())
		.map_with(|(((public, name), (typ, default, mutable)), annotations), ex| Param {
			default,
			mutable,
			public: public.is_some(),
			annotations,
			..Param::new(name, typ, ex.span())
		})
		.boxed();
	let struct_field = p.param_hole.clone().or(struct_field).boxed();
	anon_fields.define(loose_list(struct_field.clone()).map(|mut fields| {
		group_untyped(&mut fields);
		fields
	}));
	// associated consts
	let member = struct_field.clone().map(|f| match f.default {
		Some(v) if !f.mutable => Member::Fn((
			Expr::Bind {
				mutable: false,
				name: f.name,
				typ: (!matches!(f.typ, TypeExpr::Infer(_))).then(|| Box::new((f.typ, f.span))),
				value: Some(Box::new(v)),
			},
			f.span,
		)),
		_ => Member::Field(f),
	});
	// embedded structs
	let type_args = super::types::type_args(p.type_expr.clone(), p.expr.clone()).or_not();
	let embedded = just(Token::Pub)
		.or_not()
		.then(p.dotted_name.clone())
		.then(type_args)
		.then(notes)
		.map_with(|(((public, typ), args), annotations), ex| Param {
			public: public.is_some(),
			annotations,
			..Param::new(
				typ.rsplit('.').next().unwrap().into(),
				match args {
					Some(args) => TypeExpr::Generic(typ, args.into_iter().map(|(t, _)| t).collect()),
					None => TypeExpr::Name(typ),
				},
				ex.span(),
			)
		});
	let struct_def = item_head
		.clone()
		.then_ignore(just(Token::Struct))
		.then(doc_body(
			func.clone()
				.map(Member::Fn)
				.or(member.clone())
				.or(attr_macro.clone().map(Member::Fn))
				.or(just(Token::Comp).rewind().ignore_then(p.expr.clone()).map(Member::Fn))
				.or(embedded.map(Member::Field)),
		))
		.validate(|((name, type_params), members), ex, emitter| {
			let (fields, fills, _) = split_members(members);
			for (at, field) in fields.iter().enumerate().filter(|(_, field)| field.name != "_") {
				if fields[..at].iter().any(|prev| prev.name == field.name) {
					emitter.emit(I::fault(field.span, format!("duplicate field `{}`", field.name)));
				}
			}
			(
				Expr::StructDef(Box::new(StructDef { name, type_params, fields, fills })),
				ex.span(),
			)
		})
		.boxed();

	// tuple struct defs
	let ts_field = ident()
		.then_ignore(just(Token::Colon))
		.then(p.type_expr.clone())
		.map(|(n, t)| (Some(n), t))
		.or(p.type_expr.clone().map(|t| (None, t)));
	let plain_head = ident().then(p.type_params.clone()).then_ignore(just(Token::DoubleColon));
	let tuple_struct_def = plain_head
		.clone()
		.then_ignore(just(Token::Struct))
		.then(paren(trailing_list1(ts_field)))
		.map_with(|((name, type_params), fields), ex| {
			let typ = Box::new(TypeExpr::TupleStruct(name.clone(), fields));
			(Expr::TypeAlias { name, type_params, typ }, ex.span())
		})
		.boxed();

	// enum defs
	let disc = just(Token::Assign).ignore_then(p.expr.clone()).map(|e| match e {
		(Expr::String(s), _) => (None, Some(s)),
		e => (Some(e), None),
	});
	let fields = doc_body(ident().then_ignore(just(Token::Colon)).then(p.annot.clone()));
	let backing = just(Token::DoubleColon).to(None).or(just(Token::Colon)
		.ignore_then(p.annot.clone())
		.then_ignore(just(Token::Colon))
		.map(Some));
	let payload = paren(trailing_list(p.annot.clone()));
	let variant = ident()
		.then(
			payload
				.map(|p| (vec![], p))
				.or(fields.map(|fs| fs.into_iter().unzip()))
				.or_not(),
		)
		.then(disc.or_not())
		.map_with(|((name, body), assign), ex| {
			let (names, payload) = body.unwrap_or_default();
			let (disc, raw) = assign.unwrap_or((None, None));
			EnumVariant {
				name,
				span: ex.span(),
				disc,
				raw,
				payload,
				names,
			}
		});
	let enum_def = name_head
		.clone()
		.then(backing)
		.then_ignore(just(Token::Enum))
		.then(doc_body(
			func.clone()
				.or(p.unquote.clone())
				.or(just(Token::Comp).rewind().ignore_then(p.expr.clone()))
				.map(Member::Fn)
				.or(variant.map(Member::Variant)),
		))
		.validate(|(((name, type_params), backing), members), ex, emitter| {
			let (_, fills, variants) = split_members(members);
			if backing.is_none() && variants.iter().any(|v| v.raw.is_some()) {
				emitter.emit(I::fault(ex.span(), "a raw value needs a string backing"));
			}
			(
				Expr::EnumDef(Box::new(EnumDef {
					name,
					backing,
					type_params,
					variants,
					fills,
				})),
				ex.span(),
			)
		})
		.boxed();

	// type aliases
	fn expr_shaped(t: &TypeExpr) -> bool {
		match t {
			TypeExpr::Name(_) | TypeExpr::Value(_) | TypeExpr::Unquote(_) | TypeExpr::Infer(_) => true,
			TypeExpr::AtomSum(atoms) => atoms.len() == 1,
			TypeExpr::Tuple(ts) => ts.iter().all(|(n, t)| n.is_none() && expr_shaped(t)),
			TypeExpr::Generic(_, [arg]) => expr_shaped(arg),
			TypeExpr::Ref(t) => expr_shaped(t),
			_ => false,
		}
	}
	let type_alias = plain_head
		.then(p.type_expr.clone().map(Box::new))
		.filter(|((_, type_params), typ)| !type_params.is_empty() || !expr_shaped(typ))
		.then_ignore(
			one_of([
				Token::LBrace,
				Token::LParen,
				Token::LBracket,
				Token::Dot,
				Token::SpaceDot,
				Token::DotDot,
				Token::Question,
				Token::Pipeline,
				Token::DoubleColon,
				Token::Bind,
				Token::Assign,
			])
			.not(),
		)
		.map_with(|((name, type_params), typ), ex| (Expr::TypeAlias { name, type_params, typ }, ex.span()));

	// trait definitions
	let slot_fn = ident()
		.then_ignore(just(Token::Colon))
		.then_ignore(just(Token::Fn))
		.then(p.params.clone())
		.then(p.ret.clone())
		.map_with(|((name, params), ret), ex| fn_def((name, vec![]), params, ret, vec![], vec![], ex.span()));
	let supers = just(Token::DoubleColon)
		.to(vec![])
		.or(just(Token::Colon).ignore_then(list(ident())).then_ignore(just(Token::Colon)));
	let default_fn = func.clone().map(|(mut e, sp)| {
		if let Expr::Fn(Func { body, .. }) = &mut e
			&& body.is_empty()
		{
			body.push((Expr::Tuple(vec![]), sp));
		}
		(e, sp)
	});
	let trait_def = ident()
		.then(p.type_params.clone())
		.then(supers)
		.then_ignore(just(Token::Trait))
		.then(doc_body(choice((
			slot_fn.map(Member::Fn),
			default_fn.map(Member::Fn),
			struct_field.clone().map(Member::Field),
		))))
		.map_with(|(((name, type_params), supers), members), ex| {
			let (fields, mut methods, _) = split_members(members);
			for (method, _) in &mut methods {
				if let Expr::Fn(Func { params, .. }) = method {
					Param::type_receiver(params);
				}
			}
			(
				Expr::TraitDef(Box::new(TraitDef {
					name,
					type_params,
					supers,
					fields,
					methods,
				})),
				ex.span(),
			)
		})
		.boxed();

	// impl blocks
	let bare_fill = ident()
		.then_ignore(just(Token::DoubleColon))
		.then(p.block.clone())
		.map_with(|(name, body), ex| fn_def((name, vec![]), (vec![], false), None, vec![], body, ex.span()));
	// associated consts
	let const_fill = ident()
		.then_ignore(just(Token::DoubleColon))
		.then(p.expr.clone())
		.map_with(|(name, v), ex| {
			(
				Expr::Bind {
					mutable: false,
					name,
					typ: None,
					value: Some(Box::new(v)),
				},
				ex.span(),
			)
		});
	let fill = just(Token::Pub)
		.or_not()
		.then(func.clone().or(p.unquote.clone()).or(bare_fill).or(const_fill))
		.map_with(|(pub_, f), ex| match pub_ {
			Some(_) => (Expr::Pub(Vis::Pub, Box::new(f)), ex.span()),
			None => f,
		});
	let fill = attr_macro.clone().or(fill);
	let fill = p.annotations.clone().or_not().then(fill).map_with(|(anns, f), ex| match anns {
		Some(anns) => (Expr::Annotated(anns, Box::new(f)), ex.span()),
		None => f,
	});
	// field amendments
	let fill = fill.map(Member::Fn).or(member);
	let fill_block = doc_body(fill).map(|ms| {
		let (fields, fills, _) = split_members(ms);
		(fills, fields)
	});
	let via = just(Token::Via).ignore_then(ident()).or_not();
	// arrays and maps
	let unit = just(Token::LParen).then(just(Token::RParen)).to("()".to_string());
	let rows = just(Token::LBracket).then(just(Token::RBracket)).repeated().count();
	let value = rows.then(ident().or(unit));
	let kv = bracket(ident().or_not()).then_ignore(p.adjacent.clone()).then(value);
	let bracket_head =
		(kv.clone().map(|kv| (vec![], kv)))
			.or(p.type_params.clone().then(kv))
			.map(|(mut ps, (k, (rows, v)))| {
				let elem = (0..rows).fold(TypeExpr::Name(v.clone()), |row, _| TypeExpr::Array(Box::new(row)));
				let recv = (rows > 0).then(|| match &k {
					Some(k) => TypeExpr::Map(Box::new(TypeExpr::Name(k.clone())), Box::new(elem)),
					None => TypeExpr::Array(Box::new(elem)),
				});
				let typ = if k.is_some() { "map" } else { "array" };
				for name in [v].into_iter().chain(k).filter(|n| n != "()") {
					let p = match ps.iter().position(|p| p.name == name) {
						Some(i) => ps.remove(i),
						None => TypeParam { name, ..TypeParam::default() },
					};
					ps.insert(0, p);
				}
				((typ.into(), ps), recv)
			});
	let blanket = (p.type_params.clone().then(ident())).filter(|(ps, t)| ps.iter().any(|p| p.name == *t));
	let concrete = (p.type_params.clone().then(p.lit_path.clone())).map(|(ps, t)| (((t, vec![]), None), ps));
	let fn_head = (p.type_params.clone().then(p.type_expr.clone()))
		.filter(|(_, t)| matches!(t, TypeExpr::Fn(..)))
		.map(|(ps, t)| ((("fn".to_string(), ps), Some(t)), vec![]));
	let head = (blanket.map(|(ps, t)| (t, ps)))
		.or(p.lit_path.clone().then(p.type_params.clone()))
		.map(|head| (head, None))
		.or(bracket_head)
		.map(|head| (head, vec![]))
		.or(concrete)
		.or(fn_head)
		.boxed();
	let claim = head
		.clone()
		.then_ignore(just(Token::Colon))
		.then(list(trait_ref.clone()))
		.then(via)
		.then_ignore(just(Token::Lt))
		.then(fill_block)
		.or(head
			.then_ignore(just(Token::Colon))
			.then_ignore(just(Token::Lt))
			.then(list1(trait_ref.clone()))
			.then(via)
			.map(|(head, via)| ((head, via), (vec![], vec![]))))
		.map_with(|((((((typ, tps), recv), ps), traits), via), (mut fills, fields)), ex| {
			for (fill, _) in &mut fills {
				if let Expr::Fn(f) = fill {
					f.type_params.splice(0..0, ps.iter().cloned());
				}
			}
			(
				Expr::Claim(Box::new(Claim {
					typ,
					type_params: tps,
					recv,
					traits,
					via,
					fills,
					fields,
				})),
				ex.span(),
			)
		})
		.boxed();

	// module defs
	let local_def = tuple_struct_def.or(struct_def).or(enum_def).or(trait_def).or(claim).boxed();
	let def = func.clone().or(local_def.clone()).or(type_alias).boxed();
	let module_decl = just(Token::Module)
		.ignore_then(ident())
		.map_with(|name, ex| (Expr::Module(name), ex.span()));

	// imports
	let use_name = p.unquote.clone().or(spanned(ident().map(Expr::Ident)));
	let use_item = (use_name.clone().then_ignore(p.adjacent.clone().then(just(Token::Not)).or_not()))
		.then(just(Token::DoubleColon).ignore_then(use_name.clone().map(Box::new)).or_not())
		.map_with(|(local, remote), ex| match remote {
			Some(value) => (Expr::Assign { key: Box::new(local), value }, ex.span()),
			None => local,
		});
	let use_decl = just(Token::With)
		.or_not()
		.then(spanned(p.def_name.clone()).then_ignore(just(Token::DoubleColon)).or_not())
		.then_ignore(just(Token::Use))
		.then(use_name.separated_by(just(Token::Dot)).at_least(1).collect())
		.then(just(Token::Dot).ignore_then(brace(loose_list(use_item))).or_not())
		.map_with(|(((w, name), path), group), ex| (Expr::Use { name, path, group, with: w.is_some() }, ex.span()))
		.boxed();
	// comp imports
	let bound_comp = (vis.clone().or_not().then(just(Token::With).or_not()))
		.then(spanned(ident()).then_ignore(just(Token::DoubleColon)))
		.then(p.top_comp.clone())
		.try_map(|(((public, with), name), mut comp), span| {
			let mut lone = true;
			comp.0.walk(&mut |e| {
				let Expr::If { then, els, .. } = e else { return };
				for arm in [Some(then), els.as_mut()].into_iter().flatten() {
					match &mut arm[..] {
						[(Expr::If { .. }, _)] => {}
						[(Expr::Use { name: bound @ None, with: open, .. }, _)] => {
							(*bound, *open) = (Some(name.clone()), with.is_some());
							if let Some(v) = public {
								arm[0] = (Expr::Pub(v, Box::new(arm[0].clone())), arm[0].1);
							}
						}
						_ => lone = false,
					}
				}
			});
			lone.then_some(comp).ok_or(I::fault(span, "not a lone `use`"))
		});
	let generic_fn = (item_head.filter(|(_, tps)| !tps.is_empty()).then(just(Token::Fn)).rewind()).ignore_then(func);
	block_item.define(local_def.or(generic_fn).or(use_decl.clone()).or(bound_comp.clone()));
	let public = vis
		.clone()
		.then(def.clone().or(use_decl.clone()).or(p.bind.clone()).or(p.macro_def.clone()))
		.map_with(|(v, d), ex| match d {
			(Expr::Annotated(anns, d), _) => (Expr::Annotated(anns, Box::new((Expr::Pub(v, d), ex.span()))), ex.span()),
			d => (Expr::Pub(v, Box::new(d)), ex.span()),
		})
		.boxed();

	// annotations
	let annotated = p
		.annotations
		.clone()
		.then(vis.or_not())
		.then(def.clone().or(p.bind.clone()).or(attr_macro.clone()))
		.map_with(|((mut anns, public), item), ex| {
			let item = match item {
				(Expr::Annotated(inner, item), _) => {
					anns.extend(inner);
					*item
				}
				item => item,
			};
			let item = match public {
				Some(v) => (Expr::Pub(v, Box::new(item)), ex.span()),
				None => item,
			};
			(Expr::Annotated(anns, Box::new(item)), ex.span())
		});
	item.define(annotated.clone().or(public.clone()).or(def.clone()).or(use_decl.clone()));

	// annotation macros
	let attr = just(Token::At)
		.then_ignore(p.adjacent.clone())
		.ignore_then(p.dotted_name.clone())
		.then_ignore(p.adjacent.clone())
		.then_ignore(just(Token::Not))
		.then(spanned(p.adjacent.clone().ignore_then(paren(loose_list(p.expr.clone())))).or_not())
		.then(item.clone().or(p.bind.clone()))
		.map_with(|((name, args), item), ex| {
			let mut args_v = vec![item];
			if let Some((elems, span)) = args {
				args_v.push((Expr::Array(elems), span));
			}
			(Expr::MacroCall { name, args: args_v }, ex.span())
		});
	attr_macro.define(attr);

	attr_macro
		.or(annotated)
		.or(def)
		.or(public)
		.or(module_decl)
		.or(use_decl)
		.or(bound_comp)
		.or(p.top_comp.clone())
		.or(p.stmt.clone())
		.boxed()
}
