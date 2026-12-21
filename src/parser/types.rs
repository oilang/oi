use super::{P, Tokens, brace, bracket, ident, list1, loose_list, loose_list1, paren, spanned};
use crate::ast::{Access, Expr, Param, Spanned, TypeExpr};
use crate::lexer::Token;

use chumsky::prelude::*;

// Construct a Result.
pub(super) fn result_of(ok: TypeExpr, err: Option<TypeExpr>) -> TypeExpr {
	let err = err.unwrap_or_else(|| TypeExpr::Name("Error".into()));
	TypeExpr::Generic("Result".into(), vec![ok, err])
}

// Generic type params.
pub(super) fn type_args<'token, I: Tokens<'token>>(
	te: P<'token, I, TypeExpr>,
	expr: P<'token, I, Spanned<Expr>>,
) -> P<'token, I, Vec<Spanned<TypeExpr>>> {
	let arg_end = one_of([Token::Comma, Token::RBracket]).rewind();
	let value = expr.map(|e| TypeExpr::Value(Box::new(e)));
	bracket(list1(spanned(te.then_ignore(arg_end).or(value)))).boxed()
}

// Can be settled by the parser without the resolver.
pub(super) fn settled(args: &[Spanned<TypeExpr>]) -> bool {
	args.len() > 1 || !matches!(args[0].0, TypeExpr::Value(_))
}

// The type-expression grammar, boxed so its types stop at this fn boundary.
pub(super) fn type_expr<'token, I: Tokens<'token>>(
	dotted_name: P<'token, I, String>,
	access: P<'token, I, Access>,
	(same_line, adjacent): (P<'token, I, ()>, P<'token, I, ()>),
	annotation: P<'token, I, Spanned<Expr>>,
	unquote: P<'token, I, Spanned<Expr>>,
	anon_fields: P<'token, I, Vec<Param>>,
	expr: P<'token, I, Spanned<Expr>>,
) -> P<'token, I, TypeExpr> {
	recursive(|te| {
		let base = recursive(|base| {
			let name = dotted_name.clone().map(TypeExpr::Name);
			let unit = just(Token::LParen).then(just(Token::RParen)).to(TypeExpr::unit());
			let tuple_field = ident().then_ignore(just(Token::Colon)).or_not().then(te.clone());
			let tuple = paren(loose_list1(tuple_field)).map(|mut fs| match &fs[..] {
				[(None, _)] => fs.pop().unwrap().1,
				_ => TypeExpr::Tuple(fs),
			});

			// arrays
			let len = select! { Token::Int(n) => Expr::Int(n) }.or(dotted_name.clone().map(Expr::Ident));
			let len = spanned(len).or(paren(expr.clone())).or(unquote.clone());
			let array = just(Token::LBracket)
				.ignore_then(len.or_not())
				.then_ignore(just(Token::RBracket))
				.then(same_line.clone().ignore_then(base.clone()))
				.map(|(n, elem)| match n {
					Some(n) => TypeExpr::FixedArray(Box::new(elem), Box::new(n)),
					None => TypeExpr::Array(Box::new(elem)),
				});
			let fn_param = access
				.clone()
				.or_not()
				.then(ident().then_ignore(just(Token::Colon)).or_not())
				.then(te.clone())
				.map(|((a, n), t)| (n, a.unwrap_or_default(), t));
			let fn_ret = same_line.clone().ignore_then(base.clone()).or_not();
			let fn_type =
				just(Token::Fn)
					.ignore_then(paren(loose_list(fn_param)))
					.then(fn_ret)
					.map(|(mut params, ret)| {
						for at in (1..params.len()).rev() {
							if let ((None, _, TypeExpr::Name(bare)), (Some(_), access, typ)) =
								(&params[at - 1], &params[at])
								&& !bare.contains('.')
							{
								params[at - 1] = (Some(bare.clone()), *access, typ.clone());
							}
						}
						TypeExpr::Fn(params, Box::new(ret.unwrap_or(TypeExpr::unit())))
					});

			// annotations
			let annotated = annotation
				.clone()
				.then(base.clone())
				.map(|(a, t)| TypeExpr::Annotated(vec![a], Box::new(t)));

			// options
			let option = just(Token::Question)
				.ignore_then(base.clone().or_not())
				.map(|t| TypeExpr::Generic("Option".into(), vec![t.unwrap_or(TypeExpr::unit())]));

			// varargs
			let variadic = just(Token::DotDot)
				.ignore_then(base.clone())
				.map(|t| TypeExpr::Variadic(Box::new(t)));

			// results
			let result = just(Token::Not)
				.ignore_then(base.clone().or_not())
				.map(|t| result_of(t.unwrap_or(TypeExpr::unit()), None));

			// shared refs
			let ref_type = just(Token::Caret).ignore_then(base.clone()).map(|t| TypeExpr::Ref(Box::new(t)));

			// atom(s)
			let atom = select! { Token::Atom(a) => TypeExpr::AtomSum(vec![a.to_string()]) };

			// anonymous structs
			let anon_struct = just(Token::Struct)
				.ignore_then(brace(anon_fields.clone()))
				.map(TypeExpr::AnonStruct);

			// generic structs
			let generic_instance = dotted_name
				.clone()
				.then(type_args(te.clone().boxed(), expr.clone()))
				.then(just(Token::Dot).ignore_then(ident()).or_not())
				.map(|((name, args), variant)| {
					let name = variant.iter().fold(name, |path, next| format!("{path}.{next}"));
					TypeExpr::Generic(name, args.into_iter().map(|(t, _)| t).collect())
				});
			let key = base.clone().filter(|t| !matches!(t, TypeExpr::Name(_) | TypeExpr::Unquote(_)));
			let key_map = bracket(key)
				.then(same_line.clone().ignore_then(base.clone()))
				.map(|(key, elem)| TypeExpr::Map(Box::new(key), Box::new(elem)));

			let hole = unquote.clone().map(|u| TypeExpr::Unquote(Box::new(u)));
			let type_of = (ident().filter(|n: &String| n == "type"))
				.ignore_then(paren(expr.clone()))
				.map(|e| TypeExpr::Infer(Box::new(e)));

			// type fn calls
			let call = spanned(
				(dotted_name.clone())
					.then(type_args(te.clone().boxed(), expr.clone()).or_not())
					.then_ignore(same_line.clone())
					.then(paren(loose_list(expr.clone())))
					.map(|((name, type_args), args)| Expr::Call {
						name,
						type_args: type_args.unwrap_or_default(),
						args,
					}),
			)
			.map(|call| TypeExpr::Value(Box::new(call)));

			choice((
				hole,
				unit,
				annotated,
				fn_type,
				option,
				variadic,
				result,
				atom,
				anon_struct,
				type_of,
				call,
				generic_instance,
				name,
				tuple,
				key_map,
				array,
			))
			.or(ref_type)
		});

		base.clone()
			.then(
				same_line
					.clone()
					.ignore_then(just(Token::Not))
					.ignore_then(adjacent.ignore_then(base).or_not())
					.or_not(),
			)
			.map(|(e, ok)| match ok {
				Some(ok) => result_of(ok.unwrap_or(TypeExpr::unit()), Some(e)),
				None => e,
			})
			.separated_by(just(Token::Pipe))
			.at_least(1)
			.collect::<Vec<_>>()
			.map(|mut ms| {
				if ms.len() == 1 {
					return ms.pop().unwrap();
				}
				let atom = |m: &TypeExpr| match m {
					TypeExpr::AtomSum([atom]) => Some(atom.clone()),
					_ => None,
				};
				match ms.iter().map(atom).collect::<Option<Vec<_>>>() {
					Some(names) => TypeExpr::AtomSum(names),
					None => TypeExpr::Sum(ms),
				}
			})
	})
	.boxed()
}
