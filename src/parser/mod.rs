use crate::ast::{Access, Child, EnumVariant, Expr, Func, Param, Span, Spanned, TraitRef, TypeExpr, TypeParam};
use crate::lexer::Token;

use chumsky::{
	Boxed,
	error::Error,
	input::{MappedInput, Stream, ValueInput},
	prelude::*,
	recursive::Indirect,
};

mod annotation;
mod definition;
mod item;
mod stmt;
mod types;

// Context sets which callees a same-line trailing fn may join. Methods also covers paren calls.
#[derive(Clone, Copy, Default, PartialEq, PartialOrd)]
pub enum Trails {
	#[default]
	Off,
	Methods,
	All,
}
type Err<'t, I> = extra::Full<<I as Tokens<'t>>::Fault, (), Trails>;
// Every parser passed across a fn boundary in here wears this shape.
pub(super) type P<'t, I, O> = Boxed<'t, 't, I, O, Err<'t, I>>;
// A Recursive handle passed across a fn boundary so it can be defined there.
pub(super) type Rec<'t, I, O> = Recursive<Indirect<'t, 't, I, O, Err<'t, I>>>;

// A token input and the error it parses with.
pub trait Tokens<'t>: ValueInput<'t, Token = Token, Span = SimpleSpan> + Sized {
	type Fault: Error<'t, Self>;
	fn fault(span: Span, msg: impl Into<String>) -> Self::Fault;
}

// A slice parses fast with empty errors, a stream reparses failures with `Rich` ones.
impl<'t> Tokens<'t> for MappedInput<'t, Token, SimpleSpan, &'t [(Token, SimpleSpan)]> {
	type Fault = EmptyErr;
	fn fault(_: Span, _: impl Into<String>) -> EmptyErr {
		EmptyErr::default()
	}
}

impl<'t, It: Iterator<Item = (Token, SimpleSpan)> + 't, F> Tokens<'t>
	for MappedInput<'t, Token, SimpleSpan, Stream<It>, F>
where
	Self: ValueInput<'t, Token = Token, Span = SimpleSpan>,
{
	type Fault = Rich<'t, Token>;
	fn fault(span: Span, msg: impl Into<String>) -> Self::Fault {
		Rich::custom(span, msg)
	}
}

// Trait alias for much DRY.
pub(super) trait Rule<'t, I: Tokens<'t>, O>: Parser<'t, I, O, Err<'t, I>> + Clone {}
impl<'t, I: Tokens<'t>, O, T: Parser<'t, I, O, Err<'t, I>> + Clone> Rule<'t, I, O> for T {}

fn ident<'token, I: Tokens<'token>>() -> impl Rule<'token, I, String> + Copy {
	select! { Token::Ident(name) => name.to_string() }
}

fn paren<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, O> {
	p.delimited_by(just(Token::LParen), just(Token::RParen))
}

fn brace<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, O> {
	p.delimited_by(just(Token::LBrace), just(Token::RBrace))
}

fn bracket<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, O> {
	p.delimited_by(just(Token::LBracket), just(Token::RBracket))
}

fn list<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, Vec<O>> {
	p.separated_by(just(Token::Comma)).collect()
}

fn list1<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, Vec<O>> {
	p.separated_by(just(Token::Comma)).at_least(1).collect()
}

fn trailing_list<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, Vec<O>> {
	p.separated_by(just(Token::Comma)).allow_trailing().collect()
}

fn trailing_list1<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, Vec<O>> {
	p.separated_by(just(Token::Comma)).allow_trailing().at_least(1).collect()
}

fn loose_list<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, Vec<O>> {
	p.separated_by(just(Token::Comma).or_not()).allow_trailing().collect()
}

fn semi<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, O> {
	p.then_ignore(just(Token::Semicolon).or_not())
}

// Statements, erroring on two that share a line.
fn lines<'token, I: Tokens<'token>>(
	stmt: impl Rule<'token, I, Spanned<Expr>>,
	src: &'token str,
	origin: usize,
) -> impl Rule<'token, I, Vec<Spanned<Expr>>> {
	semi(stmt)
		.repeated()
		.collect::<Vec<_>>()
		.validate(move |stmts: Vec<Spanned<Expr>>, _, emitter| {
			for pair in stmts.windows(2) {
				let gap = src.get(pair[0].1.end - origin..pair[1].1.start - origin);
				let skipped = matches!(&pair[1].0, Expr::Ident(name) if name.is_empty());
				if !skipped && !gap.is_none_or(|gap| gap.contains(['\n', ';'])) {
					emitter.emit(I::fault(
						pair[1].1,
						"consecutive statements on a line must be separated by `;`",
					));
				}
			}
			stmts
		})
}

// Matrix literals.
fn matrix<'token, I: Tokens<'token>>(
	p: impl Rule<'token, I, Spanned<Expr>>,
) -> impl Rule<'token, I, Vec<Spanned<Expr>>> {
	let row = loose_list(p).map_with(|row, ex| (Expr::DotArray(None, row), ex.span()));
	row.separated_by(just(Token::Semicolon))
		.collect::<Vec<_>>()
		.map(|mut rows| match rows.as_mut_slice() {
			[(Expr::DotArray(_, row), _)] => std::mem::take(row),
			_ => rows,
		})
}

fn loose_list1<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, Vec<O>> {
	p.separated_by(just(Token::Comma).or_not())
		.allow_trailing()
		.at_least(1)
		.collect()
}

fn spanned<'token, I: Tokens<'token>, O>(p: impl Rule<'token, I, O>) -> impl Rule<'token, I, Spanned<O>> {
	p.map_with(|o, ex| (o, ex.span()))
}

// Whether a binder pair like `:=`/`::` is mutable.
fn binder<'token, I: Tokens<'token>>(pair: [Token; 2]) -> impl Rule<'token, I, bool> {
	one_of(pair).map(|t| matches!(t, Token::Bind | Token::Assign))
}

// A binding's tail after its name, as (mutable, type, value).
fn binding<'token, I: Tokens<'token>>(
	annot: impl Rule<'token, I, Spanned<TypeExpr>>,
	value: impl Rule<'token, I, Spanned<Expr>>,
) -> impl Rule<'token, I, (bool, Option<Spanned<TypeExpr>>, Option<Spanned<Expr>>)> {
	let typed = just(Token::Colon)
		.ignore_then(annot)
		.then(binder([Token::Assign, Token::Colon]).then(value.clone()).or_not());
	binder([Token::Bind, Token::DoubleColon])
		.then(value)
		.map(|(mutable, value)| (mutable, None, Some(value)))
		.or(typed.map(|(typ, tail)| match tail {
			Some((mutable, value)) => (mutable, Some(typ), Some(value)),
			None => (true, Some(typ), None),
		}))
}

// The parsers the grammars borrow from each other.
pub(super) struct Parsers<'token, I: Tokens<'token>> {
	pub(super) access: P<'token, I, Access>,
	pub(super) def_name: P<'token, I, String>,
	pub(super) dotted_name: P<'token, I, String>,
	pub(super) lit_path: P<'token, I, String>,
	pub(super) same_line: P<'token, I, ()>,
	pub(super) adjacent: P<'token, I, ()>,
	pub(super) src: &'token str,
	pub(super) origin: usize,
	pub(super) type_expr: P<'token, I, TypeExpr>,
	pub(super) annot: P<'token, I, Spanned<TypeExpr>>,
	pub(super) type_params: P<'token, I, Vec<TypeParam>>,
	pub(super) params: P<'token, I, (Vec<Param>, bool)>,
	pub(super) param_hole: P<'token, I, Param>,
	pub(super) ret: P<'token, I, Option<Spanned<TypeExpr>>>,
	pub(super) fn_ret: P<'token, I, (Vec<Param>, Option<Spanned<TypeExpr>>)>,
	pub(super) param_type: P<'token, I, (TypeExpr, Option<Spanned<Expr>>, bool)>,
	pub(super) annotation: P<'token, I, Spanned<Expr>>,
	pub(super) annotations: P<'token, I, Vec<Spanned<Expr>>>,
	pub(super) unquote: P<'token, I, Spanned<Expr>>,
	pub(super) pat: P<'token, I, Spanned<Expr>>,
	pub(super) bind: P<'token, I, Spanned<Expr>>,
	pub(super) place: P<'token, I, Spanned<Expr>>,
	pub(super) macro_def: P<'token, I, Spanned<Expr>>,
	pub(super) block_ast: P<'token, I, Spanned<Expr>>,
	pub(super) block: P<'token, I, Vec<Spanned<Expr>>>,
	pub(super) stmt: P<'token, I, Spanned<Expr>>,
	pub(super) item: P<'token, I, Spanned<Expr>>,
	pub(super) expr: P<'token, I, Spanned<Expr>>,
	pub(super) juxt_expr: P<'token, I, Spanned<Expr>>,
	pub(super) top_comp: Rec<'token, I, Spanned<Expr>>,
	pub(super) bind_test: Rec<'token, I, Spanned<Expr>>,
}

// One entry of a struct/enum/trait body.
enum Member {
	Field(Param),
	Fn(Spanned<Expr>),
	Variant(EnumVariant),
}

// Give each untyped param the type and default of the nearest typed one to its right.
fn group_untyped(group: &mut [Param]) {
	let mut typed: Option<Param> = None;
	for param in group.iter_mut().rev() {
		if !matches!(&param.typ, TypeExpr::Name("$?")) {
			typed = Some(param.clone());
		} else if let Some(t) = &typed {
			(param.typ, param.default, param.mutable) = (t.typ.clone(), t.default.clone(), t.mutable);
		}
	}
}

fn split_members(members: Vec<Member>) -> (Vec<Param>, Vec<Spanned<Expr>>, Vec<EnumVariant>) {
	let (mut fields, mut fns, mut variants) = (vec![], vec![], vec![]);
	for m in members {
		match m {
			Member::Field(f) => fields.push(f),
			Member::Fn(f) => fns.push(f),
			Member::Variant(v) => variants.push(v),
		}
	}
	group_untyped(&mut fields);
	(fields, fns, variants)
}

// Handle named results.
fn named_ret(mut slots: Vec<Param>, mut body: Vec<Spanned<Expr>>, span: Span) -> Vec<Spanned<Expr>> {
	let value = match &slots[..] {
		[] => return body,
		[slot] => Expr::Ident(slot.name.clone()),
		_ => Expr::Tuple(slots.iter().map(|s| (None, (Expr::Ident(s.name.clone()), s.span))).collect()),
	};
	body.iter_mut().for_each(|e| bind_return(e, &value));

	// propagators
	if let [slot] = &mut slots[..]
		&& let TypeExpr::Generic(wrap, args) = &mut slot.typ
		&& matches!(wrap.as_str(), "Option" | "Result")
	{
		let some = (wrap == "Option").then(|| Param {
			default: slot.default.as_ref().map(|_| (Expr::Bool(true), slot.span)),
			..Param::new(format!("$some_{}", slot.name), TypeExpr::Name("bool".into()), slot.span)
		});
		slot.typ = args.swap_remove(0);
		slots.extend(some);
	}

	let decls = slots.into_iter().map(|s| {
		let decl = Expr::Bind {
			mutable: true,
			name: s.name,
			typ: Some(Box::new((s.typ, s.span))),
			value: s.default.map(Box::new),
		};
		(decl, span)
	});
	body.splice(0..0, decls);
	body
}

// Bind return variables for named results.
fn bind_return((e, span): &mut Spanned<Expr>, value: &Expr) {
	match e {
		Expr::Fn(_) | Expr::AnonFn { .. } | Expr::MacroDef(_) | Expr::Quote(_) => return,
		Expr::Return(v @ None) => *v = Some(Box::new((value.clone(), *span))),
		_ => {}
	}
	e.for_children(|c| match c {
		Child::List(list) => list.iter_mut().for_each(|x| bind_return(x, value)),
		Child::One(x) => bind_return(x, value),
	});
}

// Params using `:=`/`=` are mutable copies, treated as `x := x` shadows.
fn shadow_params(params: &[Param], mut body: Vec<Spanned<Expr>>) -> Vec<Spanned<Expr>> {
	let copies = params.iter().filter(|p| p.mutable).map(|p| {
		let decl = Expr::Bind {
			mutable: true,
			name: p.name.clone(),
			typ: None,
			value: Some(Box::new((Expr::Ident(p.name.clone()), p.span))),
		};
		(decl, p.span)
	});
	let withs = params
		.iter()
		.filter(|p| p.with)
		.map(|p| (Expr::With(vec![(Expr::Ident(p.name.clone()), p.span)]), p.span));
	let pats = params.iter().filter_map(|p| {
		let value = Box::new((Expr::Ident(p.name.clone()), p.span));
		let pat = p.pattern.clone()?;
		Some((Expr::PatBind { pat, value, mutable: Some(false) }, p.span))
	});
	body.splice(0..0, pats.chain(copies).chain(withs));
	body
}

// Assemble a fn item.
fn fn_def(
	(name, type_params): (String, Vec<TypeParam>),
	(params, params_tuple): (Vec<Param>, bool),
	ret: Option<Spanned<TypeExpr>>,
	wheres: Vec<(TypeExpr, TraitRef)>,
	body: Vec<Spanned<Expr>>,
	span: Span,
) -> Spanned<Expr> {
	let body = shadow_params(&params, body);
	(
		Expr::Fn(Box::new(Func {
			name,
			type_params,
			params,
			params_tuple,
			ret: ret.map(Box::new),
			wheres,
			body,
		})),
		span,
	)
}

pub fn parser<'src, 'token, I>(
	src: &'src str,
	origin: usize,
) -> impl Parser<'token, I, Vec<Spanned<Expr>>, Err<'token, I>>
where
	'src: 'token,
	I: Tokens<'token>,
{
	let mut expr = Recursive::declare();
	let juxt_expr = Recursive::declare();
	let header_expr = Recursive::declare();
	let header_cond = Recursive::declare();
	let mut block = Recursive::declare();
	let anon_fields = Recursive::declare();
	let item = Recursive::declare();
	let attr_macro = Recursive::declare();
	let stmt = Recursive::declare();
	let do_stmt = Recursive::declare();
	let place = Recursive::declare();
	let bind = Recursive::declare();
	let block_item = Recursive::declare();

	// param access modifiers
	let access = choice((just(Token::Mut).to(Access::Mut), just(Token::Move).to(Access::Move))).boxed();

	let dotted_name = ident().foldl(just(Token::Dot).ignore_then(ident()).repeated(), |path, next| {
		format!("{path}.{next}")
	});

	// a guard on the source text between the previous token and the next
	let gap_guard = move |ok: fn(Option<&str>) -> bool, msg: &'static str| {
		empty().map_with(|_, ex| ex.span()).try_map(move |sp: Span, _| {
			let gap = Span::from(sp.end..sp.start);
			match ok(src.get(gap.start - origin..gap.end - origin)) {
				true => Ok(()),
				false => Err(I::fault(gap, msg)),
			}
		})
	};
	// the next token has no token gap following it
	let adjacent = gap_guard(|gap| gap == Some(""), "must immediately follow, with no space");
	// the next token opens on the same line
	let same_line = gap_guard(
		|gap| !gap.is_some_and(|g| g.contains(['\n', ';'])),
		"must continue on the same line",
	);
	// a token glued to the next one
	let sigil = move |tok| just(tok).then_ignore(adjacent);

	let unquote = sigil(Token::Percent)
		.ignore_then(ident().map(Expr::Unquote).or(brace(expr.clone()).map(|e| match e {
			(Expr::Spread(inner), _) => Expr::UnquoteSplat(inner),
			e => Expr::UnquoteExpr(Box::new(e)),
		})))
		.map_with(|e, ex| (e, ex.span()))
		.boxed();

	// annotations
	let annotation = annotation::annotation(
		expr.clone().boxed(),
		dotted_name.boxed(),
		adjacent.boxed(),
		unquote.clone(),
	);
	let annotations = annotation.clone().repeated().at_least(1).collect::<Vec<_>>().boxed();

	// type annotations
	let type_expr = types::type_expr(
		dotted_name.boxed(),
		access.clone(),
		(same_line.boxed(), adjacent.boxed()),
		annotation.clone(),
		unquote.clone(),
		anon_fields.clone().boxed(),
		expr.clone().boxed(),
	);

	// bindings
	let annot = spanned(type_expr.clone());
	let default_value = expr.clone().map(|v| (TypeExpr::Infer(Box::new(v.clone())), Some(v))).boxed();
	let bind_default = just(Token::Bind).ignore_then(default_value.clone()).boxed();
	let param_type = binding(annot.clone(), expr.clone())
		.map(|(mutable, typ, default)| match typ {
			Some((typ, _)) => (typ, default.clone(), mutable && default.is_some()),
			None => (
				TypeExpr::Infer(Box::new(default.clone().expect("`:=` has a value"))),
				default,
				mutable,
			),
		})
		.boxed();
	let param = just(Token::With)
		.or_not()
		.then(access.clone().or_not())
		.then(ident())
		.then(param_type.clone().or_not())
		.map_with(|(((with, access), name), typed), ex| {
			let (typ, default, mutable) = match typed {
				Some((t, d, m)) => (Some(t), d, m),
				None => (None, None, false),
			};
			let typ = typ.unwrap_or_else(|| TypeExpr::Name("$?".into()));
			Param {
				default,
				access: access.unwrap_or_default(),
				mutable,
				with: with.is_some(),
				..Param::new(name, typ, ex.span())
			}
		});
	let param_hole = unquote
		.clone()
		.map_with(|u, ex| Param::new(String::new(), TypeExpr::Unquote(Box::new(u)), ex.span()));
	let name_hole = sigil(Token::Percent).ignore_then(brace(ident())).then(param_type.clone());
	let name_hole = name_hole.map_with(|(name, (typ, default, mutable)), ex| Param {
		default,
		mutable,
		..Param::new(format!("%{name}"), typ, ex.span())
	});
	let pat = stmt::patterns(adjacent.boxed());
	let pat_param = pat.clone().then_ignore(just(Token::Colon)).then(type_expr.clone());
	let pat_param = pat_param.map_with(|(pattern, typ), ex| {
		let span: Span = ex.span();
		Param {
			pattern: Some(Box::new(pattern)),
			..Param::new(format!("${}", span.start), typ, span)
		}
	});
	let param = name_hole.or(param_hole.clone()).or(pat_param).or(param).boxed();
	// NOTE: a trailing comma forces a tuple even for one param
	let params = paren(
		(param.separated_by(just(Token::Comma)).collect::<Vec<_>>())
			.separated_by(just(Token::Semicolon))
			.collect::<Vec<_>>()
			.then(just(Token::Comma).or_not()),
	)
	.validate(|(groups, trailing), _, emitter| {
		let params: Vec<Param> = groups
			.into_iter()
			.flat_map(|mut group| {
				group_untyped(&mut group);
				group
			})
			.collect();

		for (at, slot) in params.iter().enumerate().filter(|(_, slot)| !["_", ""].contains(&&*slot.name)) {
			if params[..at].iter().any(|prev| prev.name == slot.name) {
				emitter.emit(I::fault(slot.span, format!("duplicate argument `{}`", slot.name)));
			}
		}

		let tuple = params.len() != 1 || trailing.is_some();
		(params, tuple)
	})
	.boxed();

	// optional return type annotation, optionally bound to a name
	let ret = spanned(type_expr.clone())
		.and_is(just(Token::Ident("where".into())).not())
		.or_not();
	let typed = just(Token::Colon)
		.ignore_then(spanned(type_expr.clone()))
		.then(just(Token::Assign).ignore_then(expr.clone()).or_not());
	let bound_ret = bind_default.clone().map_with(|(typ, default), ex| ((typ, ex.span()), default));
	let named = ident()
		.then(typed.or(bound_ret))
		.map(|(name, ((typ, at), default))| vec![Param { default, ..Param::new(name, typ, at) }]);

	// treat a list with an untyped slot as a tuple type
	let slots = params.clone().map(|(slots, _)| slots);
	let slots = slots.filter(|slots| slots.iter().all(|s| !matches!(&s.typ, TypeExpr::Name("$?"))));
	let fn_ret = named
		.or(slots)
		.map_with(|slots, ex| {
			let fields = slots.iter().map(|s| (Some(s.name.clone()), s.typ.clone())).collect();
			let typ = match &slots[..] {
				[slot] => (slot.typ.clone(), slot.span),
				_ => (TypeExpr::Tuple(fields), ex.span()),
			};
			(slots, Some(typ))
		})
		.or(ret.clone().map(|ret| (vec![], ret)))
		.boxed();

	// generics
	let bound = (dotted_name.then(bracket(list(spanned(type_expr.clone()))).or_not()))
		.map(|(bound, args)| (Some(bound), args.unwrap_or_default(), None))
		.or(type_expr.clone().map(|typ| (None, vec![], Some(typ))));
	let eq = just(Token::Assign).validate(|token, ex, emitter| {
		emitter.emit(I::fault(ex.span(), "type param defaults take `::`"));
		token
	});
	let type_param = ident()
		.then(just(Token::Colon).ignore_then(bound).or_not())
		.then(just(Token::DoubleColon).or(eq).ignore_then(spanned(type_expr.clone())).or_not())
		.map(|((name, bound), default)| {
			let (bound, bound_args, value_type) = bound.unwrap_or_default();
			TypeParam {
				name,
				bound,
				bound_args,
				value_type,
				default,
			}
		});

	// param grouping
	let type_params = bracket(list(type_param).separated_by(just(Token::Semicolon)).collect::<Vec<_>>())
		.map(|groups| {
			groups
				.into_iter()
				.flat_map(|mut group: Vec<TypeParam>| {
					for at in (1..group.len()).rev() {
						let (bare, next) = (&group[at - 1], &group[at]);
						if bare.bound.is_none() && bare.value_type.is_none() && bare.default.is_none() {
							group[at - 1] = TypeParam { name: bare.name.clone(), ..next.clone() };
						}
					}
					group
				})
				.collect()
		})
		.or_not()
		.map(Option::unwrap_or_default)
		.boxed();

	let block_ast = block.clone().map_with(|body, ex| (Expr::Block(body), ex.span()));

	// macro bindings
	let hole_ident = sigil(Token::Percent)
		.ignore_then(ident().or(brace(ident())))
		.map(|n| format!("%{n}"));
	let def_name = ident().or(hole_ident.clone()).boxed();
	let path = ident().separated_by(just(Token::Dot)).at_least(1).collect::<Vec<_>>();
	let lit_path = path.map(|p| p.join(".")).or(hole_ident.clone()).boxed();

	let macro_def = ident()
		.then_ignore(adjacent)
		.then_ignore(just(Token::Not))
		.then_ignore(just(Token::DoubleColon))
		.then_ignore(just(Token::Fn))
		.then(params.clone())
		.then(ret.clone())
		.then(block.clone())
		.map_with(|(((name, (params, params_tuple)), ret), body), ex| {
			let func = Func {
				name,
				params,
				params_tuple,
				ret: ret.map(Box::new),
				body,
				..Func::default()
			};
			(Expr::MacroDef(Box::new(func)), ex.span())
		});

	// blocks
	let do_body = just(Token::Do).ignore_then(do_stmt.clone()).map(|s| vec![s]);
	block.define(brace(lines(block_item.clone().or(stmt.clone()), src, origin)).or(do_body));

	let p = Parsers {
		access,
		def_name,
		dotted_name: dotted_name.boxed(),
		lit_path,
		same_line: same_line.boxed(),
		adjacent: adjacent.boxed(),
		src,
		origin,
		annot: annot.clone().boxed(),
		type_expr,
		type_params,
		params,
		param_hole: param_hole.boxed(),
		ret: ret.boxed(),
		fn_ret,
		param_type,
		annotation,
		annotations,
		unquote,
		pat,
		bind: bind.clone().boxed(),
		place: place.clone().boxed(),
		macro_def: macro_def.boxed(),
		block_ast: block_ast.boxed(),
		block: block.clone().boxed(),
		stmt: stmt.clone().boxed(),
		item: item.clone().boxed(),
		expr: expr.clone().boxed(),
		juxt_expr: juxt_expr.clone().boxed(),
		top_comp: Recursive::declare(),
		bind_test: Recursive::declare(),
	};
	expr.define(definition::definition(&p, header_expr, header_cond, juxt_expr));
	stmt::stmt(&p, stmt, do_stmt, place, bind);

	// a broken item skips to the next, so each reports its own error
	let column0 = gap_guard(|gap| gap.is_some_and(|gap| gap.ends_with('\n')), "");
	let opener = column0.then(none_of([Token::RBrace, Token::RParen, Token::RBracket]));
	let skip = any().then(any().and_is(opener.not()).repeated());
	let skip = skip.map_with(|_, ex| (Expr::Ident(String::new()), ex.span()));
	let item = item::item(&p, item, attr_macro, anon_fields, block_item).recover_with(via_parser(skip));
	lines(item, src, origin).then_ignore(end())
}
