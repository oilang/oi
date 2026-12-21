use super::{
	P, Parsers, Rec, Tokens, Trails, brace, bracket, ident, list1, loose_list, loose_list1, matrix, paren,
	shadow_params, spanned, stmt, trailing_list, trailing_list1, types,
};
use crate::ast::{
	self, Access, BinOp, Capture, Expr, MatchArm, Span, Spanned, TypeExpr, When, alts, dollar_is, is_match, record_args,
};
use crate::lexer::Token;

use chumsky::{
	pratt::{infix, left, postfix, prefix, right},
	prelude::*,
};

// field/tuple/method access
enum Dot {
	Fields(Vec<String>),
	Method(String, Vec<Spanned<TypeExpr>>, Vec<Spanned<Expr>>),
	Hole(Box<Spanned<Expr>>),
}

// `with` opens a bound name over the body.
fn open_bound(bound: &Spanned<Expr>, body: &mut Vec<Spanned<Expr>>) -> bool {
	if let Expr::ArgMod(_, name) = &bound.0 {
		return open_bound(name, body);
	}
	let (Expr::Ident(name) | Expr::Bind { name, .. }) = &bound.0 else {
		return false;
	};
	body.insert(0, (Expr::With(vec![(Expr::Ident(name.clone()), bound.1)]), bound.1));
	true
}

// Lists the names a pattern bind declares, through its `and`/`or` tail.
fn bind_names(bind: &Expr) -> Vec<String> {
	match bind {
		Expr::PatBind { pat, .. } => ast::bound_names(pat),
		Expr::AndThen { value, .. } | Expr::OrElse { value, .. } => bind_names(&value.0),
		_ => vec![],
	}
}

// `with` opens the item of every generator in a header.
fn open_gens(cond: &Spanned<Expr>, body: &mut Vec<Spanned<Expr>>) -> bool {
	match &cond.0 {
		Expr::Gen { pat, .. } => open_bound(pat, body),
		Expr::Binary(BinOp::And, lhs, rhs) => open_gens(lhs, body) | open_gens(rhs, body),
		Expr::Block(groups) => groups.iter().fold(false, |opened, group| open_gens(group, body) | opened),
		_ => false,
	}
}

fn pipe_step((e, span): Spanned<Expr>) -> Spanned<Expr> {
	match e {
		Expr::Ident(name) if name != "none" => (
			Expr::Call {
				name,
				type_args: vec![],
				args: vec![(Expr::Dollar, span)],
			},
			span,
		),
		Expr::Propagate(inner) => (Expr::Propagate(Box::new(pipe_step(*inner))), span),
		e => (e, span),
	}
}

fn range(start: Option<Spanned<Expr>>, end: Option<Spanned<Expr>>, inclusive: bool, span: Span) -> Spanned<Expr> {
	let (start, end) = (start.map(Box::new), end.map(Box::new));
	(Expr::Range { start, end, inclusive }, span)
}

fn pipe(value: Spanned<Expr>, step: Spanned<Expr>, span: Span) -> Spanned<Expr> {
	(
		Expr::Pipe {
			value: Box::new(value),
			step: Box::new(ast::dot_fn(&step).unwrap_or_else(|| pipe_step(step))),
		},
		span,
	)
}

fn rooted(e: &Expr) -> bool {
	match e {
		Expr::Field { tuple: base, .. } | Expr::Deref(base) => rooted(&base.0),
		other => matches!(other, Expr::Ident(_)),
	}
}

// Chain comparisons.
fn compare(op: BinOp, lhs: Spanned<Expr>, rhs: Spanned<Expr>, span: Span) -> Spanned<Expr> {
	let binary = |op, lhs, rhs| (Expr::Binary(op, Box::new(lhs), Box::new(rhs)), span);
	match lhs.0 {
		// a parenthesized lhs starts after the comparison does
		_ if lhs.1.start != span.start => binary(op, lhs, rhs),
		Expr::Binary(BinOp::And, first, last) => binary(BinOp::And, *first, compare(op, *last, rhs, span)),
		Expr::Binary(prev @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge), left, mid) => {
			let (mid, reuse) = match mid.0 {
				Expr::Dollar | Expr::Int(_) | Expr::Float(_) => (*mid.clone(), *mid),
				_ if rooted(&mid.0) => (*mid.clone(), *mid),
				_ => {
					let name = format!("${}", mid.1.start);
					let temp = (Expr::Ident(name.clone()), mid.1);
					let (mutable, typ, value) = (false, None, Some(mid));
					((Expr::Bind { mutable, name, typ, value }, temp.1), temp)
				}
			};
			binary(BinOp::And, binary(prev, *left, mid), binary(op, reuse, rhs))
		}
		lhs_expr => binary(op, (lhs_expr, lhs.1), rhs),
	}
}

// A juxtaposed leading literal and/or trailing fn.
type Juxt = (Option<Spanned<Expr>>, Option<Spanned<Expr>>);

// The core expr/atom/pratt grammar.
pub(super) fn definition<'token, I: Tokens<'token>>(
	p: &Parsers<'token, I>,
	mut header_expr: Rec<'token, I, Spanned<Expr>>,
	mut header_cond: Rec<'token, I, Spanned<Expr>>,
	mut juxt_expr: Rec<'token, I, Spanned<Expr>>,
) -> P<'token, I, Spanned<Expr>> {
	let dot = || just(Token::Dot).or(just(Token::SpaceDot));
	let mut defer_body = Recursive::declare();
	let mut trail = Recursive::declare();

	let literal = select! {
		Token::Bool(b) => Expr::Bool(b),
		Token::Int(n) => Expr::Int(n),
		Token::Rune(n) => Expr::Rune(n),
		Token::Float(s) => Expr::Float(s.parse().unwrap()),
		Token::String(s) => Expr::String(s.to_string()),
		Token::Atom(name) => Expr::Atom(name.to_string()),
		Token::Dollar => Expr::Dollar,
	};

	// named args collect into one trailing record arg
	let named_arg = ident()
		.map_with(|n, ex| (Expr::Ident(n), ex.span()))
		.then_ignore(just(Token::Assign))
		.then(p.expr.clone())
		.map(|(key, value)| (Some(key), value));
	// variable vs. call vs. struct literal
	let args = paren(trailing_list(named_arg.or(p.expr.clone().map(|e| (None, e)))))
		.validate(|elems, ex, emitter| {
			let mut args = Vec::new();
			let mut named = Vec::new();
			for (key, value) in elems {
				match key {
					Some(key) => named.push((key, value)),
					None if named.is_empty() => args.push(value),
					None => emitter.emit(I::fault(ex.span(), "positional args go before named args")),
				}
			}
			if !named.is_empty() {
				args.push((Expr::Record(named), ex.span()));
			}
			args
		})
		.boxed();

	// named or positional field entry
	let struct_field_entry = ident().then_ignore(just(Token::Assign)).or_not().then(p.expr.clone());
	let struct_body = brace(loose_list(struct_field_entry.clone()));

	// explicit generic args
	let call_type_args = types::type_args(p.type_expr.clone(), p.expr.clone());

	// struct literals
	let struct_lit = p
		.lit_path
		.clone()
		.then(call_type_args.clone().or_not())
		.then(just(Token::Dot).ignore_then(ident()).or_not())
		.or_not()
		.then_ignore(dot())
		.then(struct_body.clone())
		.map(|(head, fields)| {
			let ((name, type_args), variant) = head.unwrap_or_default();
			Expr::StructLit {
				name: variant.iter().fold(name, |path, next| format!("{path}.{next}")),
				type_args: type_args.unwrap_or_default(),
				fields,
			}
		});

	// options
	let typed_lit = spanned(p.type_expr.clone())
		.map(Box::new)
		.then_ignore(p.adjacent.clone())
		.then(spanned(struct_lit.clone()).map(|lit| vec![lit]))
		.map_with(|(target, args), ex| (Expr::Cast { target, args }, ex.span()));

	let foreign_lit = just(Token::Foreign).to(Expr::Foreign);

	let ref_lit = just(Token::Amp).ignore_then(p.expr.clone()).map(|e| Expr::Ref(Box::new(e)));

	// generic type headers
	let generic_head = ident()
		.then(call_type_args.clone().filter(|args| args.len() > 1))
		.then_ignore(dot().rewind())
		.map(|(name, args)| Expr::TypePat(TypeExpr::Generic(name, args.into_iter().map(|(t, _)| t).collect())));

	// same-line trailing functions
	let trail_from = |min: Trails| {
		let fits = move |_, ctx: &Trails| *ctx >= min || *ctx == Trails::Off;
		trail.clone().contextual().configure(fits)
	};
	let call_args = |bare: Trails| {
		(p.same_line.clone().ignore_then(args.clone()))
			.then(trail_from(Trails::Methods).or_not())
			.map(|(mut args, func)| {
				args.extend(func);
				args
			})
			.or(trail_from(bare).map(|func| vec![func]))
			.boxed()
	};
	let call_tail = call_type_args
		.clone()
		.filter(|a| types::settled(a))
		.or_not()
		.then(call_args(Trails::All));

	let var_or_call = ident().then(call_tail.or_not()).map(|(name, call)| match call {
		Some((type_args, args)) => Expr::Call {
			name,
			type_args: type_args.unwrap_or_default(),
			args,
		},
		None => Expr::Ident(name),
	});

	// leaf atoms
	let leaf = spanned(
		literal
			.or(foreign_lit)
			.or(ref_lit)
			.or(struct_lit)
			.or(generic_head)
			.or(var_or_call),
	)
	.boxed();

	// record entries
	let key = select! {
		Token::Ident(name) => Expr::Ident(name.to_string()),
		Token::Int(n) => Expr::Int(n),
		Token::String(s) => Expr::String(s.to_string()),
		Token::Atom(a) => Expr::Atom(a.to_string()),
	};
	let keyed = spanned(key).then(just(Token::Assign).ignore_then(p.expr.clone()));
	// enum shorthand
	let brace_payload = struct_body.clone().map_with(|fs, ex| record_args(fs, ex.span()));
	let payload = dot().ignore_then(args.clone().or(brace_payload)).boxed();
	let enum_shorthand = dot()
		.ignore_then(select! { tok @ (Token::Ident(_) | Token::Int(_) | Token::Float(_)) => tok.to_string() })
		.then(payload.clone().or_not())
		.map_with(|(variant, args), ex| {
			let args = args.unwrap_or_default();
			(Expr::EnumShorthand { variant, args }, ex.span())
		})
		.boxed();

	// a lexer error token
	let bad = select! { Token::Error(text) => text }.try_map(|text, span| {
		let mut hint = "";
		if text.starts_with('"') && text.contains(['{', '}']) {
			hint = ", write `{{` or `}}` for a literal brace, or `{_}` to ignore text in a pattern";
		}
		Err(I::fault(span, format!("unexpected character `{text}`{hint}")))
	});

	// grouping before tuple rule to avoid making 1ples
	let group = just(Token::LParen)
		.map_with(|_, ex| ex.span())
		.then(p.place.clone().or(p.expr.clone()))
		.then_ignore(just(Token::RParen))
		.map_with(|(open, inner), ex| match inner.0 {
			Expr::Ident(_) if open.into_range().len() == 1 => (inner.0, ex.span()),
			_ => inner,
		});

	// tuple literals
	let tuple = paren(loose_list(struct_field_entry)).map_with(|elems, ex| (Expr::Tuple(elems), ex.span()));

	let head = (p.dotted_name.clone().then(just(Token::LParen)).not()).ignore_then(p.type_expr.clone());

	// dot array literals
	let dot_array = head
		.clone()
		.or_not()
		.then_ignore(dot())
		.then(bracket(matrix(p.expr.clone())))
		.map_with(|(elem, elems), ex| (Expr::DotArray(elem.map(|t| Box::new((t, ex.span()))), elems), ex.span()));

	// casting
	let cast = spanned(head.clone())
		.map(Box::new)
		.then_ignore(just(Token::Dot))
		.then(
			paren(loose_list(p.expr.clone()))
				.or(select! { Token::String(s) => Expr::String(s.to_string()) }.map_with(|s, ex| vec![(s, ex.span())])),
		)
		.map_with(|(target, args), ex| (Expr::Cast { target, args }, ex.span()));

	// dot tuple literals
	let dot_tuple = dot()
		.ignore_then(paren(loose_list(p.expr.clone())))
		.map_with(|elems, ex| (Expr::DotTuple(elems), ex.span()));

	// macro calls
	let bare_args = (p.expr.clone())
		.then(p.same_line.clone().ignore_then(p.block_ast.clone()).or_not())
		.map(|(arg, body)| std::iter::once(arg).chain(body).collect())
		.or(p.block_ast.clone().map(|body| vec![body]));

	// map literals
	let map_entry = p.expr.clone().then_ignore(just(Token::Assign)).then(p.expr.clone());
	let map = bracket(loose_list1(map_entry)).map_with(|entries, ex| (Expr::Map(entries), ex.span()));

	// dot map literals
	let typed_map = spanned(head.clone())
		.map(Box::new)
		.then_ignore(dot())
		.then(map.clone().map(|lit| vec![lit]))
		.map_with(|(target, args), ex| (Expr::Cast { target, args }, ex.span()));
	let dot_map = dot().ignore_then(map.clone()).or(typed_map);

	let array = bracket(loose_list(p.expr.clone())).map_with(|elems, ex| (Expr::Array(elems), ex.span()));

	// match patterns
	let bind = ident().map_with(|n, ex| ((Expr::Ident(n.clone()), ex.span()), (Expr::Ident(n), ex.span())));
	let struct_pat = dot()
		.ignore_then(select! { Token::Ident(v) => v.to_string() })
		.then_ignore(dot())
		.then(brace(loose_list(keyed.clone().or(bind))))
		.map_with(|(variant, es), ex| {
			let args = vec![(Expr::Record(es), ex.span())];
			(Expr::EnumShorthand { variant, args }, ex.span())
		});
	let is_typ = (p.type_expr.clone())
		.or(dot().ignore_then(ident()).map(|variant| TypeExpr::Name(format!(".{variant}"))))
		.filter(|typ| !matches!(typ, TypeExpr::Name("_")))
		.then_ignore(one_of([Token::Dot, Token::SpaceDot, Token::DotDot, Token::DotDotEq, Token::Pipe]).not())
		.boxed();
	let is = just(Token::Is).to(false).or(just(Token::NotIs).to(true));
	let is_pat = just(Token::Is)
		.ignore_then(is_typ.clone())
		.map_with(|typ, ex| dollar_is(typ, ex.span()));
	let pat = struct_pat.or(is_pat).boxed();
	let match_pat = pat.clone().or(p.expr.clone()).boxed();

	let slice_type = just(Token::LBracket)
		.then(none_of([Token::RBracket]).or_not())
		.then(just(Token::RBracket))
		.then(p.adjacent.clone())
		.rewind()
		.ignore_then(p.type_expr.clone())
		.map_with(|t, ex| (Expr::TypePat(t), ex.span()));
	let struct_type = just(Token::Struct)
		.or(just(Token::Question))
		.rewind()
		.ignore_then(p.type_expr.clone())
		.map_with(|t, ex| (Expr::TypePat(t), ex.span()));

	let name = spanned(p.def_name.clone().map(Expr::Ident));
	let modded = (p.access.clone().then(name.clone()))
		.map_with(|(a, e), ex| (Expr::ArgMod(a, Box::new(e)), ex.span()))
		.or(name);
	let refutable_slot = select! { Token::String(_) | Token::LParen => () }
		.rewind()
		.ignore_then(header_expr.clone())
		.filter(ast::refutable);
	let slot = p.pat.clone().or(modded).or(refutable_slot).map(Box::new);
	let loop_names = (slot.clone())
		.then(just(Token::Comma).ignore_then(slot).or_not())
		.map(|(pat, key)| {
			let hidden = matches!(pat.0, Expr::ArgMod(Access::Mut, _)).then(|| (Expr::Ident("$key".into()), pat.1));
			(pat, key.or(hidden.map(Box::new)))
		})
		.then_ignore(just(Token::In))
		.boxed();

	let generator = loop_names
		.then(
			just(Token::Move)
				.ignore_then(header_expr.clone())
				.map_with(|e, ex| (Expr::ArgMod(Access::Move, Box::new(e)), ex.span()))
				.or(header_expr.clone())
				.map(Box::new),
		)
		.map_with(|((pat, key), iter), ex| (Expr::Gen { pat, key, iter }, ex.span()))
		.or(header_expr.clone().try_map(|(e, span), at| match e {
			Expr::Binary(BinOp::In, pat, iter) if ast::refutable(&pat) => {
				Ok((Expr::Gen { pat, key: None, iter }, span))
			}
			_ => Err(I::fault(at, "not a generator")),
		}))
		.boxed();

	// `,` chains clauses with `&&`, and `;` groups them into a header block
	let header = |clause: P<'token, I, Spanned<Expr>>| {
		(clause.clone())
			.foldl_with(just(Token::Comma).ignore_then(clause).repeated(), |lhs, rhs, ex| {
				(Expr::Binary(BinOp::And, Box::new(lhs), Box::new(rhs)), ex.span())
			})
			.separated_by(just(Token::Semicolon))
			.at_least(1)
			.collect::<Vec<_>>()
			.map_with(|mut groups, ex| match groups.len() {
				1 => groups.remove(0),
				_ => (Expr::Block(groups), ex.span()),
			})
			.boxed()
	};

	let mut else_tail = Recursive::declare();
	let if_expr = just(Token::If)
		.ignore_then(just(Token::With).or_not())
		.then(header(header_cond.clone().boxed()))
		.then(p.block.clone())
		.then(else_tail.clone().or_not())
		.validate(|(((with, cond), mut then), els), ex, emitter| {
			if with.is_some() && !open_bound(&cond, &mut then) {
				emitter.emit(I::fault(ex.span(), "`with` needs a name"));
			}
			(
				Expr::If {
					cond: Box::new(cond),
					then,
					els,
					chain: false,
				},
				ex.span(),
			)
		})
		.boxed();
	else_tail.define(just(Token::Else).ignore_then(if_expr.clone().map(|e| vec![e]).or(p.block.clone())));

	// loops
	let label = select! { Token::Atom(a) => a.to_string() };
	let loop_expr = just(Token::Loop)
		.ignore_then(label.or_not())
		.then(just(Token::With).or_not())
		.then(
			spanned(p.block.clone())
				.then(p.same_line.clone().ignore_then(p.block.clone()).or_not())
				.map(|((first, span), body)| match body {
					Some(body) => (Some((Expr::Block(first), span)), body),
					None => (None, first),
				})
				.or(header(generator.clone().or(header_cond.clone()).boxed())
					.map(Some)
					.then(p.block.clone()))
				.or(header_expr.clone().map(|e| (None, vec![e]))),
		)
		.validate(|((label, with), (cond, mut body)), ex, emitter| {
			if with.is_some() && !cond.as_ref().is_some_and(|cond| open_gens(cond, &mut body)) {
				emitter.emit(I::fault(ex.span(), "`with` needs a name"));
			}
			(Expr::Loop { label, cond: cond.map(Box::new), body }, ex.span())
		})
		.boxed();

	// comp control
	let items = brace(super::semi(p.item.clone().or(p.stmt.clone())).repeated().collect::<Vec<_>>()).boxed();
	let comp_if = recursive(|chain| {
		just(Token::If)
			.ignore_then(header(header_cond.clone().boxed()).map(Box::new))
			.then(items.clone())
			.then(just(Token::Else).ignore_then(chain.map(|e| vec![e]).or(items.clone())).or_not())
			.map_with(|((cond, then), els), ex| (Expr::If { cond, then, els, chain: false }, ex.span()))
	});
	let comp_loop = |body: P<'token, I, Vec<Spanned<Expr>>>| {
		let head = just(Token::Comp).ignore_then(just(Token::Loop));
		(head.ignore_then(generator.clone().map(Box::new)).then(body))
			.map_with(|(cond, body), ex| (Expr::Loop { label: None, cond: Some(cond), body }, ex.span()))
			.map_with(|site, ex| (Expr::Comp(Box::new(site)), ex.span()))
	};
	let comp_if = spanned(just(Token::Comp).ignore_then(comp_if).map(|e| Expr::Comp(Box::new(e))));
	p.top_comp.clone().define(comp_if.or(comp_loop(items)));

	let break_expr = just(Token::Break)
		.ignore_then(p.same_line.clone().ignore_then(label).or_not())
		.then(p.same_line.clone().ignore_then(p.expr.clone().map(Box::new)).or_not())
		.map_with(|(label, v), ex| (Expr::Break(label, v), ex.span()));
	let return_expr = choice((
		just(Token::Return).ignore_then(juxt_expr.clone().or_not()),
		just(Token::BareReturn).to(None),
	))
	.map_with(|v, ex| (Expr::Return(v.map(Box::new)), ex.span()));
	let defer_expr = just(Token::Defer)
		.ignore_then(label.or_not())
		.then(just(Token::And).to(When::Ok).or(just(Token::Or).to(When::Err)).or_not())
		.then(p.place.clone().or(defer_body.clone()))
		.then(p.block.clone().or_not())
		.map_with(|(((label, when), body), scope), ex| {
			let (body, when) = (Box::new(body), when.unwrap_or(When::Always));
			let defer = (Expr::Defer { label, body, when }, ex.span());
			match scope {
				Some(scope) => (Expr::Block(std::iter::once(defer).chain(scope).collect()), ex.span()),
				None => defer,
			}
		});
	let cancel_expr = just(Token::Cancel)
		.ignore_then(label)
		.map_with(|label, ex| (Expr::Cancel(label), ex.span()));
	let fallthrough_expr = just(Token::Fallthrough).map_with(|_, ex| (Expr::Fallthrough, ex.span()));
	let discard_expr = just(Token::Discard)
		.ignore_then(juxt_expr.clone())
		.map_with(|e, ex| (Expr::Discard(Box::new(e)), ex.span()));
	let continue_expr = just(Token::Continue)
		.ignore_then(p.same_line.clone().ignore_then(label).or_not())
		.map_with(|label, ex| (Expr::Continue(label), ex.span()));

	// match expression
	let arm_end = choice((
		just(Token::Comma).ignored(),
		just(Token::RBrace).rewind().ignored(),
		just(Token::Ident("_".into())).then(just(Token::FatArrow)).rewind().ignored(),
		just(Token::Backtick).rewind().ignored(),
	));
	let arm_body = p
		.block
		.clone()
		.then_ignore(just(Token::Comma).or_not())
		.or(juxt_expr.clone().map(|e| vec![e]).then_ignore(arm_end));
	let else_arm = just(Token::Else).validate(|_, ex, emitter| {
		emitter.emit(I::fault(
			ex.span(),
			"`else =>` isn't an arm, use `_ =>` or a trailing `else`",
		));
		(Expr::Ident("_".into()), ex.span())
	});
	let match_arm = just(Token::With)
		.or_not()
		.then(trailing_list1(match_pat.clone().or(else_arm)).map(|pats| pats.into_iter().flat_map(alts).collect()))
		.then(just(Token::If).ignore_then(header_cond.clone()).map(Box::new).or_not())
		.then_ignore(just(Token::FatArrow))
		.then(arm_body.clone())
		.map(|(((with, patterns), guard), body)| MatchArm {
			with: with.is_some(),
			patterns,
			guard,
			body,
			..Default::default()
		})
		.boxed();
	let arm_spread = p.unquote.clone().map(|e| MatchArm { body: vec![e], ..Default::default() });

	let arm_loop = comp_loop(brace(spanned(match_arm.clone().map(Expr::Arm)).repeated().collect()).boxed())
		.map(|comp| MatchArm { body: vec![comp], ..Default::default() });
	let arm = arm_loop.or(match_arm.clone()).or(arm_spread);

	// arms in macro bodies
	let macro_arm = (p.bind.clone().or(p.expr.clone()))
		.or(else_arm)
		.then_ignore(just(Token::FatArrow))
		.then(arm_body.clone())
		.map_with(|(lhs, body), ex| {
			(
				Expr::Arm(MatchArm {
					patterns: vec![lhs],
					body,
					..Default::default()
				}),
				ex.span(),
			)
		});
	let arms =
		spanned(brace(macro_arm.repeated().at_least(1).collect())).map(|(arms, span)| vec![(Expr::Block(arms), span)]);
	let macro_call = p
		.dotted_name
		.clone()
		.then_ignore(p.adjacent.clone())
		.then_ignore(just(Token::Not))
		.then(
			p.adjacent
				.clone()
				.ignore_then(paren(loose_list(p.expr.clone())))
				.or(arms)
				.or(bare_args),
		)
		.map_with(|(name, args), ex| (Expr::MacroCall { name, args }, ex.span()));

	// header binds
	let match_subject = header_cond.clone().map(|e| match &e.0 {
		Expr::Bind { name, .. } => (Expr::Block(vec![e.clone(), (Expr::Ident(name.clone()), e.1)]), e.1),
		_ => e,
	});
	let match_subjects = list1(match_subject).map_with(|mut subjects, ex| match subjects.len() {
		1 => subjects.remove(0),
		_ => (
			Expr::Tuple(subjects.into_iter().map(|s| (None, s)).collect()),
			ex.span(),
		),
	});
	let match_expr = just(Token::Match)
		.ignore_then(match_subjects.or_not())
		.then(brace(arm.repeated().collect::<Vec<_>>()))
		.then(else_tail.or_not())
		.map_with(|((subject, arms), else_body), ex| {
			(
				Expr::Match {
					subject: Box::new(subject.unwrap_or((Expr::Bool(true), ex.span()))),
					arms,
					else_body,
				},
				ex.span(),
			)
		})
		.boxed();

	// ast literals
	let quote = just(Token::Backtick)
		.not()
		.ignore_then(
			match_arm
				.map_with(|a, ex| (Expr::Arm(a), ex.span()))
				.or(p.item.clone())
				.or(p.stmt.clone()),
		)
		.then_ignore(just(Token::Semicolon).or_not())
		.repeated()
		.at_least(1)
		.collect::<Vec<_>>()
		.delimited_by(just(Token::Backtick), just(Token::Backtick))
		.map_with(|stmts, ex| (Expr::Quote(stmts), ex.span()));

	let comp_expr = just(Token::Comp)
		.ignore_then(p.place.clone().or(p.juxt_expr.clone()))
		.map_with(|inner, ex| (Expr::Comp(Box::new(inner)), ex.span()))
		.boxed();

	let opened = |e: Spanned<Expr>| match e.0 {
		_ if rooted(&e.0) => e,
		_ => {
			let (name, value) = (format!("with#{}", e.1.start), Some(Box::new(e.clone())));
			let bind = Expr::Bind { mutable: false, name, typ: None, value };
			(bind, e.1)
		}
	};
	let subject = header_expr.clone().map(opened);

	// with assignment
	let place = header_expr.clone().filter(|e: &Spanned<Expr>| {
		matches!(
			e.0,
			Expr::Ident(_) | Expr::Field { .. } | Expr::Index { .. } | Expr::Deref(_)
		)
	});
	let override_ = place.then_ignore(just(Token::Assign)).then(header_expr.clone());
	let override_ = override_.map_with(move |(place, value): (Spanned<Expr>, _), ex| {
		let (old, span) = (format!("was#{}", place.1.start), ex.span());
		let restore = ast::assign(place.clone(), None, (Expr::Ident(old.clone()), span), span);
		let defer = (
			Expr::Defer {
				label: None,
				body: Box::new(restore),
				when: When::Always,
			},
			span,
		);
		let set = ast::assign(place.clone(), None, value, span);
		let with = (Expr::With(vec![opened(place.clone())]), span);
		let stmts = vec![ast::bind(&old, place), set, defer, with];
		(Expr::Block(stmts), span)
	});

	let pat_bind = p.bind_test.clone().map(|(bind, span)| {
		let names = bind_names(&bind).into_iter().map(|name| (Expr::Ident(name), span)).collect();
		(Expr::Block(vec![(bind, span), (Expr::With(names), span)]), span)
	});

	// with expressions
	let with_expr = just(Token::With)
		.ignore_then(list1(override_.or(pat_bind).or(p.bind.clone()).or(subject)))
		.then(p.block.clone().or_not())
		.map_with(|(subjects, body), ex| {
			let with = (Expr::With(subjects), ex.span());
			match body {
				Some(body) => (Expr::Block(std::iter::once(with).chain(body).collect()), ex.span()),
				None => with,
			}
		})
		.boxed();

	// unsafe
	let unsafe_expr = just(Token::Unsafe)
		.ignore_then(p.expr.clone())
		.map_with(|inner, ex| (Expr::Unsafe(Box::new(inner)), ex.span()))
		.boxed();

	// anonymous functions
	let capture = ident();
	let capture = just(Token::Move)
		.ignore_then(capture)
		.map(Capture::Move)
		.or(just(Token::Mut).ignore_then(capture).map(Capture::Mut))
		.or(capture.map(Capture::ReadOnly));
	let captures = bracket(trailing_list(capture));
	let anon_fn = just(Token::Fn)
		.ignore_then(captures.or_not())
		.then(p.params.clone().or_not())
		.then(p.ret.clone())
		.then(p.block.clone())
		.map_with(|(((captures, params), ret), body), ex| {
			let (params, tuple) = params.unwrap_or((vec![], true));
			let body = shadow_params(&params, body);
			(
				Expr::AnonFn {
					captures,
					params,
					params_tuple: tuple,
					ret: ret.map(Box::new),
					body,
				},
				ex.span(),
			)
		})
		.boxed();

	let op_ref = select! {
		Token::Plus | Token::SpacePlus => BinOp::Add, Token::Minus | Token::SpaceMinus => BinOp::Sub, Token::Asterisk => BinOp::Mul,
		Token::StarStar => BinOp::Pow, Token::Slash => BinOp::Div, Token::Percent => BinOp::Mod,
		Token::PercentPercent => BinOp::FloorMod,
		Token::Amp => BinOp::BitAnd, Token::Pipe => BinOp::BitOr, Token::Tilde => BinOp::BitXor,
		Token::LtLt => BinOp::Shl, Token::GtGt => BinOp::Shr, Token::Eq => BinOp::Eq, Token::Ne => BinOp::Ne,
		Token::Lt => BinOp::Lt, Token::Gt => BinOp::Gt, Token::Le => BinOp::Le, Token::Ge => BinOp::Ge,
	}
	.map(ast::OpRef::Binary)
	.or(just(Token::Not).to(ast::OpRef::Not))
	.then_ignore(one_of([Token::Comma, Token::RParen, Token::RBracket, Token::RBrace, Token::Pipeline]).rewind())
	.map_with(|op, ex| (Expr::OpRef(op), ex.span()));

	let operand = none_of([
		Token::RParen,
		Token::RBracket,
		Token::RBrace,
		Token::Comma,
		Token::Semicolon,
		Token::Assign,
	])
	.rewind()
	.ignored()
	.boxed();
	let bare_span = just(Token::DotDot)
		.then_ignore(p.adjacent.clone().then(operand.clone()).not())
		.map_with(|_, ex| range(None, None, false, ex.span()));

	// atoms
	let atom = choice((
		dot_map,
		dot_array,
		cast,
		dot_tuple,
		macro_call,
		quote,
		leaf,
		typed_lit,
		p.unquote.clone(),
		enum_shorthand.clone(),
		group,
		tuple,
		map,
		slice_type.or(struct_type).or(array),
		p.block_ast.clone(),
		if_expr,
		match_expr,
		comp_expr,
		unsafe_expr,
		with_expr,
		loop_expr,
		break_expr.or(return_expr).or(defer_expr).or(discard_expr).or(fallthrough_expr),
		continue_expr.or(cancel_expr),
		anon_fn.clone(),
		op_ref.or(bare_span),
		bad,
	))
	.boxed();

	// field/tuple/method access
	let access = choice((
		select! { Token::Int(n) => Dot::Fields(vec![n.to_string()]) },
		// NOTE: chained tuple access like `x.0.1` lexes `0.1` as a float, hence the split
		select! { Token::Float(s) => Dot::Fields(s.split('.').map(String::from).collect()) },
		// `[T]` is type args or subscript, based on whether a call follows
		p.def_name
			.clone()
			.then(call_type_args.or_not().then(call_args(Trails::Methods)).or_not())
			.map(|(name, call)| match call {
				Some((type_args, args)) => Dot::Method(name, type_args.unwrap_or_default(), args),
				None => Dot::Fields(vec![name]),
			}),
		// `%{expr}` as a field name
		p.unquote.clone().try_map(|(e, span), _| match e {
			Expr::UnquoteExpr(inner) => Ok(Dot::Hole(inner)),
			_ => Err(I::fault(span, "expected a field name")),
		}),
	))
	.boxed();

	// array subscripts
	let subscript = (p.adjacent.clone()).ignore_then(bracket(p.expr.clone())).boxed();

	// infix operator builders
	let binop_with = |assoc, pre: P<'token, I, ()>, tok: Token, op: BinOp| {
		infix(assoc, pre.ignore_then(just(tok)), move |l, _, r, ex| {
			(Expr::Binary(op, Box::new(l), Box::new(r)), ex.span())
		})
	};
	let binop = |prec, tok, op| binop_with(left(prec), empty().boxed(), tok, op);

	// spans
	let glued = p.adjacent.clone().then(operand).ignored().boxed();
	let touching = |tok| p.adjacent.clone().ignore_then(just(tok));
	let spaced = p.same_line.clone().then(p.adjacent.clone().not()).boxed();
	let dots = one_of([Token::DotDot, Token::DotDotEq]).map_with(|_, ex| ex.span()).boxed();
	let (src, origin) = (p.src, p.origin);

	let core = atom
		.pratt((
			// field/tuple/method access
			postfix(15, just(Token::Dot).ignore_then(access), |lhs, acc, ex| match acc {
				Dot::Fields(parts) => parts.into_iter().fold(lhs, |cur, field| {
					(Expr::Field { tuple: Box::new(cur), field }, ex.span())
				}),
				Dot::Hole(binder) => {
					let field = (Expr::Field { tuple: Box::new(lhs), field: "%".into() }, ex.span());
					(Expr::UnquoteBind(binder, Box::new(field)), ex.span())
				}
				Dot::Method(method, type_args, args) => (
					Expr::MethodCall {
						recv: Box::new(lhs),
						method,
						type_args,
						args,
					},
					ex.span(),
				),
			}),
			// indexing and slicing
			postfix(15, subscript, |lhs, sub: Spanned<Expr>, ex| {
				let collection = Box::new(lhs);
				let e = match sub.0.bounds() {
					None => Expr::Index { collection, index: Box::new(sub) },
					Some(_) => Expr::Slice { collection, range: Some(Box::new(sub)) },
				};
				(e, ex.span())
			}),
			// applying a fn value
			postfix(15, p.adjacent.clone().ignore_then(args.clone()), |lhs, args, ex| {
				let callee = Box::new(lhs);
				(Expr::Apply { callee, args }, ex.span())
			}),
			(
				// propagator
				postfix(15, just(Token::Question), |lhs, _, ex| {
					(Expr::Propagate(Box::new(lhs)), ex.span())
				}),
				// deref
				postfix(15, p.same_line.clone().ignore_then(just(Token::Caret)), |lhs, _, ex| {
					(Expr::Deref(Box::new(lhs)), ex.span())
				}),
			),
			// expression annotations
			prefix(14, p.annotation.clone(), |a, rhs, ex| {
				(Expr::Annotated(vec![a], Box::new(rhs)), ex.span())
			}),
			// unary
			(
				prefix(14, just(Token::Minus).or(just(Token::SpaceMinus)), |_, rhs, ex| {
					(Expr::Negative(Box::new(rhs)), ex.span())
				}),
				prefix(14, just(Token::Plus).or(just(Token::SpacePlus)), |_, rhs, _| rhs),
				prefix(14, just(Token::ArrowL), |_, rhs, ex| {
					(Expr::Recv(Box::new(rhs)), ex.span())
				}),
				prefix(14, p.access.clone(), |access, rhs, ex| {
					(Expr::ArgMod(access, Box::new(rhs)), ex.span())
				}),
			),
			prefix(14, just(Token::Not), |_, rhs, ex| match rhs {
				(Expr::Cast { target: (t, ts), args }, _) => {
					let target = Box::new((types::result_of(t, None), ts));
					(Expr::Cast { target, args }, ex.span())
				}
				(Expr::Propagate(mut inner), _) if matches!(inner.0, Expr::Cast { .. }) => {
					if let Expr::Cast { target: (t, _), .. } = &mut inner.0 {
						*t = types::result_of(t.clone(), None);
					}
					(Expr::Propagate(inner), ex.span())
				}
				_ => (Expr::Not(Box::new(rhs)), ex.span()),
			}),
			// arithmetic
			binop_with(right(14), empty().boxed(), Token::StarStar, BinOp::Pow),
			// spans
			(
				infix(
					left(13),
					(p.adjacent.clone().ignore_then(dots.clone()).then_ignore(glued.clone())).or(spaced
						.clone()
						.ignore_then(just(Token::DotDotEq).map_with(|_, ex| ex.span()))
						.then_ignore(spaced)),
					move |l, op: Span, r, ex| {
						let (at, text): (Span, _) = (ex.span(), |from, to| src[from - origin..to - origin].trim());
						let spelled = [text(at.start, op.start), text(op.start, op.end), text(op.end, at.end)].concat();
						if spelled.len() < at.end - at.start {
							ex.emit(I::fault(at, format!("`..` takes the operands it touches, `{spelled}`")));
						}
						range(Some(l), Some(r), text(op.start, op.end) == "..=", at)
					},
				),
				postfix(
					13,
					touching(Token::DotDot).then_ignore(glued.clone().not()),
					|l, _, ex| range(Some(l), None, false, ex.span()),
				),
				prefix(13, just(Token::DotDot).then_ignore(glued.clone()), |_, r, ex| {
					(Expr::Spread(Box::new(r)), ex.span())
				}),
				prefix(13, just(Token::DotDotEq).then_ignore(glued.clone()), |_, r, ex| {
					(Expr::Spread(Box::new(range(None, Some(r), true, ex.span()))), ex.span())
				}),
			),
			binop(12, Token::Asterisk, BinOp::Mul),
			binop(12, Token::Slash, BinOp::Div),
			binop_with(left(12), p.same_line.clone(), Token::Percent, BinOp::Mod),
			binop(12, Token::PercentPercent, BinOp::FloorMod),
			binop(11, Token::Plus, BinOp::Add),
			binop(11, Token::Minus, BinOp::Sub),
			(
				binop_with(right(14), empty().boxed(), Token::Sat(BinOp::PowSat), BinOp::PowSat),
				binop(12, Token::Sat(BinOp::MulSat), BinOp::MulSat),
				binop(11, Token::Sat(BinOp::AddSat), BinOp::AddSat),
				binop(11, Token::Sat(BinOp::SubSat), BinOp::SubSat),
				binop(10, Token::Sat(BinOp::ShlSat), BinOp::ShlSat),
				binop(12, Token::Sat(BinOp::MulWrap), BinOp::MulWrap),
				binop(11, Token::Sat(BinOp::AddWrap), BinOp::AddWrap),
				binop(11, Token::Sat(BinOp::SubWrap), BinOp::SubWrap),
			),
			// bitwise
			(
				binop(10, Token::LtLt, BinOp::Shl),
				binop(10, Token::GtGt, BinOp::Shr),
				binop(9, Token::Amp, BinOp::BitAnd),
				binop(8, Token::Tilde, BinOp::BitXor),
				binop(6, Token::Pipe, BinOp::BitOr),
			),
			// trait check
			postfix(
				5,
				is.then(is_typ),
				|lhs, (negated, typ): (bool, TypeExpr), ex| match typ {
					TypeExpr::Sum(_) | TypeExpr::AtomSum(_) => {
						is_match(lhs, negated, dollar_is(typ, ex.span()), ex.span())
					}
					typ => {
						let subject = Box::new(lhs);
						(Expr::Is { subject, typ, negated }, ex.span())
					}
				},
			),
			// is operator
			infix(left(5), is, |lhs, negated: bool, pat, ex| {
				is_match(lhs, negated, pat, ex.span())
			}),
			// comparison | membership
			infix(
				left(4),
				select! {
					Token::Eq => BinOp::Eq, Token::Ne => BinOp::Ne,
					Token::Lt => BinOp::Lt, Token::Gt => BinOp::Gt, Token::Le => BinOp::Le, Token::Ge => BinOp::Ge,
				},
				|lhs, op, rhs, ex| compare(op, lhs, rhs, ex.span()),
			),
			infix(
				left(4),
				just(Token::In).to(false).or(just(Token::NotIn).to(true)),
				|lhs, negated, rhs, ex| {
					let member = (Expr::Binary(BinOp::In, Box::new(lhs), Box::new(rhs)), ex.span());
					if negated {
						(Expr::Not(Box::new(member)), ex.span())
					} else {
						member
					}
				},
			),
			// logical
			binop(3, Token::AndAnd, BinOp::And),
			binop(2, Token::OrOr, BinOp::Or),
			(
				// channels
				binop_with(left(1), p.same_line.clone(), Token::ArrowL, BinOp::Send),
				// pipelines
				infix(left(0), just(Token::Pipeline), |l, _, r, ex| pipe(l, r, ex.span())),
			),
		))
		.boxed();

	// juxts
	let trailing = p.same_line.clone().ignore_then(anon_fn.clone().or(p.block_ast.clone())).boxed();
	let trail_only = trailing.clone().map(|t| (None, Some(t))).boxed();

	// labeled blocks
	let labeled = label
		.then_ignore(p.same_line.clone())
		.then(p.block.clone())
		.map_with(|(label, body), ex| ((Expr::Labeled { label, body }, ex.span()), None))
		.boxed();

	// and/or blocks
	let tail_body = p.block.clone().or(core.clone().map(|e| vec![e]));
	let and_tail = just(Token::And).ignore_then(tail_body.clone());
	let or_tail = just(Token::Or).ignore_then(tail_body);
	let flow = |inner: P<'token, I, Spanned<Expr>>| {
		inner
			.foldl_with(and_tail.clone().repeated(), |value, body, ex| {
				let value = Box::new(value);
				(Expr::AndThen { value, body }, ex.span())
			})
			.foldl_with(or_tail.clone().repeated(), |value, body, ex| {
				let value = Box::new(value);
				(Expr::OrElse { value, body }, ex.span())
			})
	};

	// checks the callee before a juxt parses its block
	let callee = empty().contextual().configure(|_, (inner, _): &Spanned<Expr>| {
		matches!(
			inner,
			Expr::Ident(_)
				| Expr::Field { .. }
				| Expr::Call { .. }
				| Expr::MethodCall { .. }
				| Expr::Apply { .. }
				| Expr::Index { .. }
				| Expr::Deref(_)
				| Expr::Propagate(_)
		)
	});

	let level = |juxt: Option<P<'token, I, Juxt>>, trails: Trails| {
		let inner = match juxt {
			None => core.clone().boxed(),
			Some(juxt) => labeled
				.clone()
				.or(core.clone().then_with_ctx(callee.ignore_then(juxt.with_ctx(trails)).or_not()))
				.try_map(|((inner, s), jx), span| {
					let Some((lead, trail)) = jx else { return Ok((inner, s)) };
					let has_lead = lead.is_some();
					let args: Vec<_> = lead.into_iter().chain(trail).collect();
					let e = match inner {
						Expr::Ident(name) => Expr::Call { name, type_args: vec![], args },
						Expr::Field { tuple, field } => Expr::MethodCall {
							recv: tuple,
							method: field,
							type_args: vec![],
							args,
						},
						Expr::Call { name, type_args, args: mut a } if !has_lead => {
							a.extend(args);
							Expr::Call { name, type_args, args: a }
						}
						Expr::MethodCall { recv, method, type_args, args: mut a } if !has_lead => {
							a.extend(args);
							Expr::MethodCall { recv, method, type_args, args: a }
						}
						Expr::Apply { callee, args: mut a } if !has_lead => {
							a.extend(args);
							Expr::Apply { callee, args: a }
						}
						callee @ (Expr::Index { .. } | Expr::Deref(_) | Expr::Propagate(_)) if !has_lead => {
							Expr::Apply { callee: Box::new((callee, s)), args }
						}
						_ => return Err(I::fault(span, "trailing arg needs a call or method callee")),
					};
					Ok((e, span))
				})
				.or(core.clone())
				.boxed(),
		};
		flow(inner).with_ctx(trails).boxed()
	};

	// trailing fns in headers
	let plain = none_of([Token::LBrace, Token::RBrace]).ignored();
	let braces = recursive(|braces| brace(plain.or(braces).repeated()));
	let body = p.same_line.clone().then(one_of([Token::LBrace, Token::Do]));
	let fn_head = p.same_line.clone().then(plain).repeated().then(p.same_line.clone());
	let body_next = fn_head.then(braces).then(body).not().not();
	let outside = empty().contextual().configure(|_, ctx: &Trails| *ctx != Trails::Off);
	trail.define(outside.or(body_next).ignore_then(trailing.clone()));
	let header_trail = trail.clone().map(|func| (None, Some(func))).boxed();
	header_expr.define(level(Some(header_trail), Trails::Off));

	let lead = p
		.same_line
		.clone()
		.ignore_then(p.adjacent.clone().then(just(Token::Backtick)).not())
		.ignore_then(level(None, Trails::Methods))
		.boxed();
	let with_lead = lead.clone().then(trailing.or_not()).map(|(l, t)| (Some(l), t)).boxed();
	let pat = pat.or(header_expr.clone()).boxed();
	let bind = stmt::binds(p, level(None, Trails::Off), pat.clone()).0;

	// refutable binds
	let subject = core.clone().with_ctx(Trails::Off).boxed();
	let stale_else = just(Token::Else)
		.then(p.block.clone())
		.validate(|_, ex, emitter| emitter.emit(I::fault(ex.span(), "a bind's miss goes in `or`, not `else`")));
	let test = flow(stmt::binds(p, subject.clone(), pat.clone()).1)
		.then_ignore(stale_else.or_not())
		.boxed();
	let opens = select! { Token::String(_) | Token::Dot | Token::SpaceDot | Token::LParen => () };

	// pattern binds
	let flag = just(Token::Comma).ignore_then(spanned(ident().map(Expr::Ident)));
	let split = spanned(pat.then(flag).map(|(pat, flag)| Expr::Tuple(vec![(None, pat), (None, flag)])));
	let split = stmt::binds(p, subject, split.boxed()).1;
	p.bind_test.clone().define(opens.rewind().ignore_then(split.or(test.clone())));
	header_cond.define(bind.or(test).or(header_expr.clone()));

	defer_body.define(level(
		Some(
			just(Token::LBrace)
				.not()
				.ignore_then(lead)
				.map(|lead| (Some(lead), None))
				.boxed(),
		),
		Trails::Off,
	));

	juxt_expr.define(level(Some(trail_only.clone().or(with_lead).boxed()), Trails::All));
	level(Some(trail_only), Trails::All)
}
