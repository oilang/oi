use std::fmt;

use chumsky::span::SimpleSpan;

pub type Span = SimpleSpan;
pub type Spanned<T> = (T, Span);
pub type Bounds<'a> = (Option<&'a Spanned<Expr>>, Option<&'a Spanned<Expr>>, bool);
pub type TypeSlot = Option<Box<Spanned<TypeExpr>>>;

#[derive(Debug, Clone)]
pub enum Expr {
	// literals
	Bool(bool),
	Int(i128),
	Rune(i64),
	Float(f64),
	String(String),
	Atom(String),
	Ident(String),
	Dollar,
	Foreign,

	// `[mods] name [type] := value`
	Bind {
		mutable: bool,
		name: String,
		typ: TypeSlot,
		value: Option<Box<Spanned<Expr>>>,
	},

	// `key = value`
	Assign {
		key: Box<Spanned<Expr>>,
		value: Box<Spanned<Expr>>,
	},

	// pattern bindings
	PatBind {
		pat: Box<Spanned<Expr>>,
		value: Box<Spanned<Expr>>,
		// `None` means assigning to existing locals
		mutable: Option<bool>,
	},

	// `..expr`
	Spread(Box<Spanned<Expr>>),

	// functions
	Fn(Box<Func>),

	// `fn [captures]? (params)? ret? { body }`
	AnonFn {
		captures: Option<Vec<Capture>>,
		params: Vec<Param>,
		params_tuple: bool,
		ret: TypeSlot,
		body: Vec<Spanned<Expr>>,
	},

	Call {
		name: String,
		type_args: Vec<Spanned<TypeExpr>>,
		args: Vec<Spanned<Expr>>,
	},

	MethodCall {
		recv: Box<Spanned<Expr>>,
		method: String,
		type_args: Vec<Spanned<TypeExpr>>,
		args: Vec<Spanned<Expr>>,
	},

	Apply {
		callee: Box<Spanned<Expr>>,
		args: Vec<Spanned<Expr>>,
	},

	Return(Option<Box<Spanned<Expr>>>),

	// `defer [:name] [and|or] expr`
	Defer {
		label: Option<String>,
		body: Box<Spanned<Expr>>,
		when: When,
	},
	// `cancel :name`
	Cancel(String),

	Fallthrough,

	// `discard expr`
	Discard(Box<Spanned<Expr>>),

	// `Target.(args)`
	Cast {
		target: Box<Spanned<TypeExpr>>,
		args: Vec<Spanned<Expr>>,
	},

	// macros

	// `name! :: fn(params) Ast { body }`
	MacroDef(Box<Func>),

	// `name!(args)`, `name! expr`
	MacroCall {
		name: String,
		args: Vec<Spanned<Expr>>,
	},
	// quasi-quote
	Quote(Vec<Spanned<Expr>>),
	// `%name`
	Unquote(String),
	// `%{expr}`
	UnquoteExpr(Box<Spanned<Expr>>),
	// `%{..expr}`
	UnquoteSplat(Box<Spanned<Expr>>),
	// `%{expr} := value`
	UnquoteBind(Box<Spanned<Expr>>, Box<Spanned<Expr>>),
	// a macro expansion scoped block
	Block(Vec<Spanned<Expr>>),
	// a name and the def it resolves to
	Resolved(String, Box<Spanned<Expr>>),

	Comp(Box<Spanned<Expr>>),
	Unsafe(Box<Spanned<Expr>>),
	// `with a, b expr`
	With(Vec<Spanned<Expr>>),

	ArgMod(Access, Box<Spanned<Expr>>),

	// control flow
	If {
		cond: Box<Spanned<Expr>>,
		then: Vec<Spanned<Expr>>,
		els: Option<Vec<Spanned<Expr>>>,
		chain: bool,
	},
	Loop {
		label: Option<String>,
		cond: Option<Box<Spanned<Expr>>>,
		body: Vec<Spanned<Expr>>,
	},
	// `pat, key in iter`, a loop header clause
	Gen {
		pat: Box<Spanned<Expr>>,
		key: Option<Box<Spanned<Expr>>>,
		iter: Box<Spanned<Expr>>,
	},
	// `:name { ... }`
	Labeled {
		label: String,
		body: Vec<Spanned<Expr>>,
	},
	Break(Option<String>, Option<Box<Spanned<Expr>>>),
	Continue(Option<String>),

	// structures

	// tuples
	Tuple(Vec<(Option<String>, Spanned<Expr>)>),
	Field {
		tuple: Box<Spanned<Expr>>,
		field: String,
	},

	// arrays
	Array(Vec<Spanned<Expr>>),
	// `.[ ..expr ]`, `T.[ ..expr ]`
	DotArray(TypeSlot, Vec<Spanned<Expr>>),
	// `.( ..expr )`
	DotTuple(Vec<Spanned<Expr>>),
	// `collection[index]`
	// TODO: handle negative indices
	Index {
		collection: Box<Spanned<Expr>>,
		index: Box<Spanned<Expr>>,
	},
	// `collection[range]`
	Slice {
		collection: Box<Spanned<Expr>>,
		range: Option<Box<Spanned<Expr>>>,
	},
	// `name[index] = value`, `name.field[index] = value`
	IndexAssign {
		name: String,
		field: Option<String>,
		index: Box<Spanned<Expr>>,
		value: Box<Spanned<Expr>>,
	},
	// `name << value`, `name.a.b << value`
	Append {
		name: String,
		place: Box<Spanned<Expr>>,
		value: Box<Spanned<Expr>>,
	},
	// `name.delete[key]`
	MapDelete {
		name: String,
		key: Box<Spanned<Expr>>,
	},

	// `match subject { pattern, ... { body } ... else { body } }`
	Match {
		subject: Box<Spanned<Expr>>,
		arms: Vec<MatchArm>,
		else_body: Option<Vec<Spanned<Expr>>>,
	},

	// `pattern => body`
	Arm(MatchArm),

	// `value |> step`
	Pipe {
		value: Box<Spanned<Expr>>,
		step: Box<Spanned<Expr>>,
	},

	// `value or { body }`
	OrElse {
		value: Box<Spanned<Expr>>,
		body: Vec<Spanned<Expr>>,
	},

	// `value and { body }`
	AndThen {
		value: Box<Spanned<Expr>>,
		body: Vec<Spanned<Expr>>,
	},

	// `value?`, unwraps `?T`/`!T`
	Propagate(Box<Spanned<Expr>>),

	// structs
	// `Name :: struct {}`
	StructDef(Box<StructDef>),
	// `Name {}`
	StructLit {
		name: String,
		type_args: Vec<Spanned<TypeExpr>>,
		fields: Vec<(Option<String>, Spanned<Expr>)>,
	},
	// `&Name {}`
	Ref(Box<Spanned<Expr>>),
	// `p^`
	Deref(Box<Spanned<Expr>>),
	// `p^ = value`
	DerefAssign {
		name: String,
		value: Box<Spanned<Expr>>,
	},
	// `{ k = v }`
	Record(Vec<(Spanned<Expr>, Spanned<Expr>)>),
	// `[ k = v, ]`
	Map(Vec<(Spanned<Expr>, Spanned<Expr>)>),
	// `name.field = value`
	FieldAssign {
		name: String,
		field: String,
		value: Box<Spanned<Expr>>,
	},

	// `Type :< { fills }`
	Claim(Box<Claim>),

	// `trait Name {}`
	TraitDef(Box<TraitDef>),

	// `type Name = TypeExpr`
	TypeAlias {
		name: String,
		type_params: Vec<TypeParam>,
		typ: Box<TypeExpr>,
	},

	TypePat(TypeExpr),

	Range {
		start: Option<Box<Spanned<Expr>>>,
		end: Option<Box<Spanned<Expr>>>,
		inclusive: bool,
	},

	// `Name : backing? : enum {}`
	EnumDef(Box<EnumDef>),
	// `.variant`, `.variant(args)`
	EnumShorthand {
		variant: String,
		args: Vec<Spanned<Expr>>,
	},

	// modules

	// `module name`
	Module(String),
	// `use path`, `name :: use path.{ local :: remote }`
	Use {
		name: Option<Spanned<String>>,
		path: Vec<Spanned<Expr>>,
		group: Option<Vec<Spanned<Expr>>>,
		with: bool,
	},
	// `pub expr`, `pub(scope) expr`
	Pub(Vis, Box<Spanned<Expr>>),

	// `@annotation`
	Annotated(Vec<Annotation>, Box<Spanned<Expr>>),

	// operators

	// identity/membership/type-checking
	Is {
		subject: Box<Spanned<Expr>>,
		typ: TypeExpr,
		negated: bool,
	},

	// unary
	Negative(Box<Spanned<Expr>>),

	// arithmetic, comparison, logical, membership
	Binary(BinOp, Box<Spanned<Expr>>, Box<Spanned<Expr>>),
	Not(Box<Spanned<Expr>>),
	Recv(Box<Spanned<Expr>>),
	OpRef(OpRef),

	// meta
	Doc(Vec<String>),
}

#[derive(Debug, Clone, Default)]
pub struct Func {
	pub name: String,
	pub type_params: Vec<TypeParam>,
	pub params: Vec<Param>,
	pub params_tuple: bool,
	pub ret: TypeSlot,
	pub wheres: Vec<(TypeExpr, TraitRef)>,
	pub body: Vec<Spanned<Expr>>,
}

#[derive(Debug, Clone)]
pub struct StructDef {
	pub name: String,
	pub type_params: Vec<TypeParam>,
	pub fields: Vec<Param>,
	pub fills: Vec<Spanned<Expr>>,
}

#[derive(Debug, Clone)]
pub struct Claim {
	pub typ: String,
	pub type_params: Vec<TypeParam>,
	pub recv: Option<TypeExpr>,
	pub traits: Vec<TraitRef>,
	pub via: Option<String>,
	pub fills: Vec<Spanned<Expr>>,
	pub fields: Vec<Param>,
}

#[derive(Debug, Clone)]
pub struct TraitDef {
	pub name: String,
	pub type_params: Vec<TypeParam>,
	pub supers: Vec<String>,
	pub fields: Vec<Param>,
	pub methods: Vec<Spanned<Expr>>,
}

#[derive(Debug, Clone)]
pub struct EnumDef {
	pub name: String,
	pub backing: Option<Spanned<TypeExpr>>,
	pub type_params: Vec<TypeParam>,
	pub variants: Vec<EnumVariant>,
	pub fills: Vec<Spanned<Expr>>,
}

pub enum Child<'a> {
	List(&'a mut Vec<Spanned<Expr>>),
	One(&'a mut Spanned<Expr>),
}

use Child::{List, One};

impl Expr {
	// Get Bounds from range literals.
	pub fn bounds(&self) -> Option<Bounds<'_>> {
		match self {
			Expr::Range { start, end, inclusive } => Some((start.as_deref(), end.as_deref(), *inclusive)),
			Expr::Spread(end) => match &end.0 {
				Expr::Range { start: None, end, inclusive: true } => Some((None, end.as_deref(), true)),
				_ => Some((None, Some(end), false)),
			},
			_ => None,
		}
	}

	// Get x from a split, `..x..`.
	pub fn split(&self, span: Span) -> Option<&Spanned<Expr>> {
		let Expr::Spread(inner) = self else { return None };
		let Expr::Range { start, end: None, inclusive: false } = &inner.0 else {
			return None;
		};
		start.as_deref().filter(|_| inner.1.end == span.end)
	}

	// The name a top-level definition binds.
	pub fn def_name(&self) -> Option<&str> {
		match self {
			Expr::Fn(Func { name, .. })
			| Expr::StructDef(StructDef { name, .. })
			| Expr::EnumDef(EnumDef { name, .. })
			| Expr::TypeAlias { name, .. }
			| Expr::TraitDef(TraitDef { name, .. }) => Some(name),
			_ => None,
		}
	}

	// The name written by an assignment.
	pub fn assign_name(&self) -> Option<&String> {
		match self {
			Expr::Assign { key: (Expr::Ident(name), _), .. } => Some(name),
			_ => None,
		}
	}

	// Split definitions into annotations, publicness, and item.
	pub fn peel_meta(e: &Spanned<Expr>) -> (&[Spanned<Expr>], bool, &Spanned<Expr>) {
		let (anns, e) = match &e.0 {
			Expr::Annotated(anns, inner) => (&anns[..], &**inner),
			_ => (&[][..], e),
		};
		match &e.0 {
			Expr::Pub(_, inner) => (anns, true, inner),
			_ => (anns, false, e),
		}
	}

	// Every type this expression spells out.
	pub fn types(&mut self) -> Vec<&mut TypeExpr> {
		match self {
			Expr::Bind { typ: Some((t, _)), .. } | Expr::Cast { target: (t, _), .. } => vec![t],
			Expr::Fn(Func { params, ret, wheres, type_params, .. }) => {
				let ret = ret.iter_mut().map(|(t, _)| t);
				let mut types: Vec<_> = params.iter_mut().map(|p| &mut p.typ).chain(ret).collect();
				for (pred, (_, args)) in wheres {
					types.push(pred);
					types.extend(args.iter_mut().map(|(arg, _)| arg));
				}
				types.extend(type_params.iter_mut().flat_map(|p| &mut p.bound_args).map(|(arg, _)| arg));
				types
			}
			Expr::AnonFn { params, ret, .. } | Expr::MacroDef(Func { params, ret, .. }) => {
				let ret = ret.iter_mut().map(|(t, _)| t);
				params.iter_mut().map(|p| &mut p.typ).chain(ret).collect()
			}
			Expr::StructDef(StructDef { fields, .. }) => fields.iter_mut().map(|p| &mut p.typ).collect(),
			Expr::Claim(Claim { traits, .. }) => traits.iter_mut().flat_map(|(_, ts)| ts).map(|(t, _)| t).collect(),
			Expr::Call { type_args, .. } | Expr::MethodCall { type_args, .. } => {
				type_args.iter_mut().map(|(t, _)| t).collect()
			}
			_ => vec![],
		}
	}

	// Visit every direct child, in whichever shape it's stored.
	pub fn for_children(&mut self, mut f: impl FnMut(Child)) {
		self.types().into_iter().for_each(|t| t.holes(|e| f(One(e))));
		match self {
			Expr::Bind { value, .. } => value.iter_mut().for_each(|v| f(One(v))),
			Expr::Return(value) => value.iter_mut().for_each(|v| f(One(v))),
			Expr::Defer { body, .. } => f(One(body)),
			Expr::PatBind { value: v, .. }
			| Expr::ArgMod(_, v)
			| Expr::Discard(v)
			| Expr::Spread(v)
			| Expr::Ref(v)
			| Expr::Deref(v)
			| Expr::DerefAssign { value: v, .. }
			| Expr::Pub(_, v)
			| Expr::Propagate(v)
			| Expr::Negative(v)
			| Expr::Not(v)
			| Expr::Recv(v)
			| Expr::Field { tuple: v, .. }
			| Expr::Append { value: v, .. }
			| Expr::FieldAssign { value: v, .. }
			| Expr::MapDelete { key: v, .. }
			| Expr::Is { subject: v, .. }
			| Expr::UnquoteExpr(v)
			| Expr::UnquoteSplat(v)
			| Expr::Comp(v)
			| Expr::Gen { iter: v, .. }
			| Expr::Resolved(_, v)
			| Expr::Unsafe(v) => f(One(v)),
			Expr::Annotated(anns, v) => {
				f(List(anns));
				f(One(v));
			}
			Expr::Cast { args, .. } => f(List(args)),
			Expr::Use { path, group, .. } => {
				f(List(path));
				group.iter_mut().for_each(|items| f(List(items)));
			}
			Expr::Index { collection: a, index: b }
			| Expr::IndexAssign { index: a, value: b, .. }
			| Expr::Assign { key: a, value: b }
			| Expr::Pipe { value: a, step: b }
			| Expr::UnquoteBind(a, b)
			| Expr::Binary(_, a, b) => {
				f(One(a));
				f(One(b));
			}
			Expr::Fn(Func { body, .. })
			| Expr::AnonFn { body, .. }
			| Expr::MacroDef(Func { body, .. })
			| Expr::StructDef(StructDef { fills: body, .. })
			| Expr::Claim(Claim { fills: body, .. })
			| Expr::Block(body)
			| Expr::Labeled { body, .. }
			| Expr::With(body)
			| Expr::Quote(body)
			| Expr::EnumDef(EnumDef { fills: body, .. })
			| Expr::TraitDef(TraitDef { methods: body, .. }) => f(List(body)),
			Expr::Call { args, .. }
			| Expr::MacroCall { args, .. }
			| Expr::EnumShorthand { args, .. }
			| Expr::Array(args)
			| Expr::DotArray(_, args)
			| Expr::DotTuple(args) => args.iter_mut().for_each(|a| f(One(a))),
			Expr::MethodCall { recv, args, .. } | Expr::Apply { callee: recv, args } => {
				f(One(recv));
				args.iter_mut().for_each(|a| f(One(a)));
			}
			Expr::If { cond, then, els, .. } => {
				f(One(cond));
				f(List(then));
				els.iter_mut().for_each(|e| f(List(e)));
			}
			Expr::Loop { cond, body, .. } => {
				cond.iter_mut().for_each(|c| f(One(c)));
				f(List(body));
			}
			Expr::Break(_, value) => value.iter_mut().for_each(|v| f(One(v))),
			Expr::OrElse { value: v, body } | Expr::AndThen { value: v, body } => {
				f(One(v));
				f(List(body));
			}
			Expr::Tuple(fields) | Expr::StructLit { fields, .. } => fields.iter_mut().for_each(|(_, v)| f(One(v))),
			Expr::Record(entries) | Expr::Map(entries) => entries.iter_mut().for_each(|(k, v)| {
				f(One(k));
				f(One(v));
			}),
			Expr::Slice { collection, range } => {
				[Some(collection), range.as_mut()].into_iter().flatten().for_each(|x| f(One(x)))
			}
			Expr::Range { start, end, .. } => [start, end].into_iter().flatten().for_each(|x| f(One(x))),
			Expr::Match { subject, arms, else_body } => {
				f(One(subject));
				for arm in arms {
					f(List(&mut arm.patterns));
					arm.guard.iter_mut().for_each(|g| f(One(g)));
					f(List(&mut arm.body));
				}
				else_body.iter_mut().for_each(|e| f(List(e)));
			}
			Expr::Arm(arm) => {
				f(List(&mut arm.patterns));
				arm.guard.iter_mut().for_each(|g| f(One(g)));
				f(List(&mut arm.body));
			}
			Expr::Bool(_)
			| Expr::Int(_)
			| Expr::Rune(_)
			| Expr::Float(_)
			| Expr::String(_)
			| Expr::Atom(_)
			| Expr::Ident(_)
			| Expr::Dollar
			| Expr::OpRef(_)
			| Expr::Foreign
			| Expr::Continue(_)
			| Expr::Cancel(_)
			| Expr::Fallthrough
			| Expr::Unquote(_)
			| Expr::TypeAlias { .. }
			| Expr::TypePat(_)
			| Expr::Module(_)
			| Expr::Doc(_) => {}
		}
	}

	// Apply `f` to this expression and every one beneath it.
	pub fn walk(&mut self, f: &mut impl FnMut(&mut Expr)) {
		f(self);
		self.for_children(|c| match c {
			List(list) => list.iter_mut().for_each(|(e, _)| e.walk(f)),
			One((e, _)) => e.walk(f),
		});
	}

	pub fn try_children<E>(&mut self, mut f: impl FnMut(Child) -> Result<(), E>) -> Result<(), E> {
		let mut err = None;
		self.for_children(|c| {
			if err.is_none() {
				err = f(c).err();
			}
		});
		err.map_or(Ok(()), Err)
	}

	// Every referenced identifier.
	pub fn idents(&self, out: &mut std::collections::HashSet<String>) {
		self.clone().walk(&mut |e| match e {
			Expr::Ident(n) | Expr::Call { name: n, .. } => {
				out.insert(n.clone());
			}
			Expr::AnonFn { captures: Some(list), .. } => {
				for c in list {
					let (Capture::ReadOnly(n) | Capture::Mut(n) | Capture::Move(n)) = c;
					out.insert(n.clone());
				}
			}
			_ => {}
		});
	}

	// Type-directed literals take their type from where they sit.
	pub fn anon(&self) -> bool {
		match self {
			Expr::Int(_)
			| Expr::Rune(_)
			| Expr::Float(_)
			| Expr::Atom(_)
			| Expr::EnumShorthand { .. }
			| Expr::DotArray(None, _)
			| Expr::DotTuple(_)
			| Expr::Record(_)
			| Expr::AnonFn { ret: None, .. } => true,
			Expr::StructLit { name, .. } => name.is_empty(),
			Expr::Ident(name) => name == "none",
			Expr::Negative(e) => e.0.anon(),
			_ => false,
		}
	}
}

// Which returns a defer runs on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum When {
	Always,
	Ok,
	Err,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinOp {
	Add,
	Sub,
	Mul,
	Div,
	Mod,
	FloorMod,
	Pow,
	AddSat,
	SubSat,
	MulSat,
	PowSat,
	ShlSat,
	AddWrap,
	SubWrap,
	MulWrap,
	BitAnd,
	BitOr,
	BitXor,
	Shl,
	Shr,
	Eq,
	Ne,
	Lt,
	Gt,
	Le,
	Ge,
	And,
	Or,
	In,
	Send,
}

impl BinOp {
	pub const SATURATING: [Self; 5] = [Self::AddSat, Self::SubSat, Self::MulSat, Self::PowSat, Self::ShlSat];
	pub const WRAPPING: [Self; 3] = [Self::AddWrap, Self::SubWrap, Self::MulWrap];
}

// An operator as a fn value.
#[derive(Debug, Clone, Copy)]
pub enum OpRef {
	Binary(BinOp),
	Not,
}

impl fmt::Display for BinOp {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			BinOp::Add => "+",
			BinOp::Sub => "-",
			BinOp::Mul => "*",
			BinOp::Pow => "**",
			BinOp::AddSat => "+|",
			BinOp::SubSat => "-|",
			BinOp::MulSat => "*|",
			BinOp::PowSat => "**|",
			BinOp::ShlSat => "<<|",
			BinOp::AddWrap => "+%",
			BinOp::SubWrap => "-%",
			BinOp::MulWrap => "*%",
			BinOp::Div => "/",
			BinOp::Mod => "%",
			BinOp::FloorMod => "%%",
			BinOp::BitAnd => "&",
			BinOp::BitOr => "|",
			BinOp::BitXor => "~",
			BinOp::Shl => "<<",
			BinOp::Shr => ">>",
			BinOp::Eq => "==",
			BinOp::Ne => "!=",
			BinOp::Lt => "<",
			BinOp::Gt => ">",
			BinOp::Le => "<=",
			BinOp::Ge => ">=",
			BinOp::And => "&&",
			BinOp::Or => "||",
			BinOp::In => "in",
			BinOp::Send => "<-",
		})
	}
}

// Type annotation.
#[derive(Debug, Clone)]
pub enum TypeExpr {
	Name(String),
	Tuple(Vec<(Option<String>, TypeExpr)>),
	Array(Box<TypeExpr>),
	FixedArray(Box<TypeExpr>, Box<Spanned<Expr>>),
	Fn(Vec<(Option<String>, Access, TypeExpr)>, Box<TypeExpr>),
	Annotated(Vec<Annotation>, Box<TypeExpr>),
	AtomSum(Vec<String>),
	Sum(Vec<TypeExpr>),
	TupleStruct(String, Vec<(Option<String>, TypeExpr)>),
	Map(Box<TypeExpr>, Box<TypeExpr>),
	Generic(String, Vec<TypeExpr>),
	Ref(Box<TypeExpr>),
	AnonStruct(Vec<Param>),
	Variadic(Box<TypeExpr>),
	Unquote(Box<Spanned<Expr>>),
	Value(Box<Spanned<Expr>>),
	Infer(Box<Spanned<Expr>>),
	Resolved(String),
	ResolvedGeneric(String, Vec<TypeExpr>),
}

impl TypeExpr {
	pub fn unit() -> Self {
		TypeExpr::Tuple(vec![])
	}

	// Visit this type and every type nested in it.
	pub fn walk_mut(&mut self, f: &mut impl FnMut(&mut TypeExpr)) {
		match self {
			TypeExpr::Array(t)
			| TypeExpr::FixedArray(t, _)
			| TypeExpr::Annotated(_, t)
			| TypeExpr::Ref(t)
			| TypeExpr::Variadic(t) => t.walk_mut(f),
			TypeExpr::Map(k, v) => {
				k.walk_mut(f);
				v.walk_mut(f);
			}
			TypeExpr::Fn(params, ret) => {
				params.iter_mut().for_each(|(.., t)| t.walk_mut(f));
				ret.walk_mut(f);
			}
			TypeExpr::Tuple(fields) | TypeExpr::TupleStruct(_, fields) => {
				fields.iter_mut().for_each(|(_, t)| t.walk_mut(f));
			}
			TypeExpr::Sum(types) | TypeExpr::Generic(_, types) | TypeExpr::ResolvedGeneric(_, types) => {
				types.iter_mut().for_each(|t| t.walk_mut(f))
			}
			TypeExpr::AnonStruct(fields) => fields.iter_mut().for_each(|p| p.typ.walk_mut(f)),
			TypeExpr::Name(_)
			| TypeExpr::AtomSum(_)
			| TypeExpr::Unquote(_)
			| TypeExpr::Value(_)
			| TypeExpr::Infer(_)
			| TypeExpr::Resolved(_) => {}
		}
		f(self);
	}

	// Every unquote in this type.
	pub fn holes(&mut self, mut f: impl FnMut(&mut Spanned<Expr>)) {
		self.walk_mut(&mut |t| match t {
			TypeExpr::Unquote(e) | TypeExpr::Infer(e) => f(e),
			TypeExpr::FixedArray(_, e) if matches!(e.0, Expr::Unquote(_) | Expr::UnquoteExpr(_)) => f(e),
			_ => {}
		});
	}

	// The type an expression could be naming.
	pub fn from_expr(e: &Expr) -> Option<TypeExpr> {
		match e {
			Expr::Ident(n) => Some(TypeExpr::Name(n.clone())),
			Expr::Resolved(q, _) => Some(TypeExpr::Resolved(q.clone())),
			Expr::TypePat(t) => Some(t.clone()),
			Expr::Tuple(fields) if !fields.is_empty() && fields.iter().all(|(n, _)| n.is_none()) => fields
				.iter()
				.map(|(_, v)| Some((None, TypeExpr::from_expr(&v.0)?)))
				.collect::<Option<_>>()
				.map(TypeExpr::Tuple),
			Expr::Ref(e) => Some(TypeExpr::Ref(Box::new(TypeExpr::from_expr(&e.0)?))),
			Expr::Index { collection, index } => match &collection.0 {
				Expr::Ident(n) => {
					let arg = TypeExpr::from_expr(&index.0).unwrap_or_else(|| TypeExpr::Value(index.clone()));
					Some(TypeExpr::Generic(n.clone(), vec![arg]))
				}
				_ => None,
			},
			_ => None,
		}
	}
}

#[derive(Debug, Clone, Default)]
// One arm of a `match` expression.
pub struct MatchArm {
	pub with: bool,
	pub mutable: bool,
	pub is: bool,
	pub patterns: Vec<Spanned<Expr>>,
	pub guard: Option<Box<Spanned<Expr>>>,
	pub body: Vec<Spanned<Expr>>,
}

#[derive(Debug, Clone)]
pub struct UseItem {
	pub local: Spanned<String>,
	pub remote: Spanned<String>,
}

// An int literal as a 64-bit word.
pub fn int_word(n: i128) -> Option<i64> {
	i64::try_from(n).ok().or_else(|| u64::try_from(n).ok().map(|bits| bits as i64))
}

// `name` or `name.field`
pub fn place(name: &str, field: Option<&String>, span: Span) -> Spanned<Expr> {
	let id = (Expr::Ident(name.into()), span);
	match field {
		Some(field) => (
			Expr::Field {
				tuple: Box::new(id),
				field: field.clone(),
			},
			span,
		),
		None => id,
	}
}

// Bind each computed index in a place chain, and a pointer view under it as `^T`.
pub fn pin(place: &mut Spanned<Expr>) -> Vec<Spanned<Expr>> {
	let mut binds = vec![];

	if let Expr::Field { tuple: base, .. }
	| Expr::Index { collection: base, .. }
	| Expr::Deref(base)
	| Expr::UnquoteBind(_, base) = &mut place.0
	{
		binds = pin(base);
	}

	if let Expr::Cast { target, .. } = &mut place.0 {
		let name = format!("$v{}_{}", place.1.start, place.1.end);
		if !matches!(target.0, TypeExpr::Ref(_)) {
			target.0 = TypeExpr::Ref(Box::new(target.0.clone()));
		}
		let view = (Expr::Ident(name.clone()), place.1);
		binds.push(bind(&name, std::mem::replace(place, view)));
	}

	if let Expr::Index { index, .. } = &mut place.0
		&& !pure(&index.0)
	{
		let name = format!("$i{}_{}", index.1.start, index.1.end);
		let ident = (Expr::Ident(name.clone()), index.1);
		binds.push(bind(&name, std::mem::replace(index, ident)));
	}

	binds
}

// Whether evaluating an expr twice is the same as once.
fn pure(e: &Expr) -> bool {
	match e {
		Expr::Ident(_) | Expr::EnumShorthand { args: [], .. } => true,
		Expr::Array(items) | Expr::DotArray(_, items) | Expr::DotTuple(items) => items.iter().all(|item| pure(&item.0)),
		Expr::Tuple(fields) | Expr::StructLit { fields, .. } => fields.iter().all(|(_, field)| pure(&field.0)),
		Expr::Map(pairs) => pairs.iter().all(|(key, value)| pure(&key.0) && pure(&value.0)),
		_ => crate::loader::is_literal(e),
	}
}

// Assignment for a field/index chain off a binding.
pub fn assign(mut place: Spanned<Expr>, op: Option<BinOp>, value: Spanned<Expr>, span: Span) -> Spanned<Expr> {
	let mut stmts = pin(&mut place);
	stmts.push(set(place, op, value, span));
	match stmts.len() {
		1 => stmts.pop().unwrap(),
		_ => (Expr::Block(stmts), span),
	}
}

// A span write as a loop, per element or pairwise.
pub fn span_set(
	xs: Spanned<Expr>,
	at: Spanned<Expr>,
	op: Option<BinOp>,
	v: Spanned<Expr>,
	zip: bool,
	scatter: bool,
) -> Spanned<Expr> {
	let span = v.1;
	let id = |name: &str| Box::new((Expr::Ident(name.into()), span));
	let len = |recv| {
		let (method, type_args, args) = ("len".into(), vec![], vec![]);
		Box::new((Expr::MethodCall { recv, method, type_args, args }, span))
	};

	let index = |collection, index| (Expr::Index { collection, index }, span);
	let each = |pat, iter| (Expr::Gen { pat: id(pat), key: None, iter: id(iter) }, span);

	let whole = Box::new((Expr::Spread(len(Box::new(xs.clone()))), span));
	let at = if scatter { at } else { index(whole, Box::new(at)) };
	let mut stmts = vec![bind("$v", v), bind("$at", at)];
	let (mut cond, mut item) = (each("$i", "$at"), id("$v"));
	if zip {
		let same = (Expr::Binary(BinOp::Eq, len(id("$at")), len(id("$v"))), span);
		let args = vec![same, (Expr::String("span and array lengths differ".into()), span)];
		stmts.push((Expr::MacroCall { name: "assert".into(), args }, span));
		let next = Box::new(each("$x", "$v"));
		cond = (Expr::Binary(BinOp::And, Box::new(cond), next), span);
		item = id("$x");
	}

	let (label, cond) = (None, Some(Box::new(cond)));
	let body = vec![assign(index(Box::new(xs), id("$i")), op, *item, span)];
	stmts.extend([(Expr::Loop { label, cond, body }, span), (Expr::Tuple(vec![]), span)]);
	(Expr::Block(stmts), span)
}

// `name` or `name.field`, the inverse of `place`.
fn unplace(e: &Expr) -> Option<(String, Option<String>)> {
	match e {
		Expr::Ident(name) => Some((name.clone(), None)),
		Expr::Field { tuple: (Expr::Ident(name), _), field } => Some((name.clone(), Some(field.clone()))),
		_ => None,
	}
}

// Folds assignment ops at the leaf.
fn set(mut place: Spanned<Expr>, op: Option<BinOp>, value: Spanned<Expr>, span: Span) -> Spanned<Expr> {
	let fold = |place: &Spanned<Expr>, value| match op {
		Some(op) => Box::new((Expr::Binary(op, Box::new(place.clone()), Box::new(value)), span)),
		None => Box::new(value),
	};

	if let Expr::UnquoteBind(binder, inner) = &place.0
		&& unplace(&inner.0).is_some()
	{
		let inner = set(*inner.clone(), None, *fold(&place, value), span);
		return (Expr::UnquoteBind(binder.clone(), Box::new(inner)), span);
	}

	if let Expr::Ident(_) | Expr::Unquote(_) | Expr::UnquoteExpr(_) | Expr::Dollar = place.0 {
		let value = fold(&place, value);
		return (Expr::Assign { key: Box::new(place), value }, span);
	}
	if let Some((name, Some(field))) = unplace(&place.0) {
		let value = fold(&place, value);
		return (Expr::FieldAssign { name, field, value }, span);
	}

	if let Expr::Deref(base) = &place.0
		&& let Some((name, None)) = unplace(&base.0)
	{
		let value = fold(&place, value);
		return (Expr::DerefAssign { name, value }, span);
	}
	if let Expr::Index { collection, index } = &place.0
		&& let Some((name, field)) = unplace(&collection.0)
	{
		let (index, value) = (index.clone(), fold(&place, value));
		return (Expr::IndexAssign { name, field, index, value }, span);
	}

	// run the rhs _before_ the copy
	let mut value = Box::new(value);
	let held = !pure(&value.0);
	let typ = (held && op.is_none()).then(|| Box::new((TypeExpr::Infer(Box::new(place.clone())), span)));
	let hole = match &mut place.0 {
		Expr::UnquoteBind(_, field) => &mut field.0,
		place => place,
	};
	let (Expr::Field { tuple: base, .. } | Expr::Index { collection: base, .. } | Expr::Deref(base)) = hole else {
		return (Expr::Assign { key: Box::new(place), value }, span);
	};

	let t = base_temp(base.1);
	let mut stmts = vec![];
	if held {
		let name = format!("{t}v");
		let held = Box::new((Expr::Ident(name.clone()), span));
		let value = Some(std::mem::replace(&mut value, held));
		stmts.push((Expr::Bind { mutable: true, name, typ, value }, span));
	}

	let base = std::mem::replace(&mut **base, (Expr::Ident(t.clone()), span));
	let out = bind(&format!("{t}r"), place.clone());
	stmts.extend([
		bind(&t, base.clone()),
		set(place, op, *value, span),
		set(base, None, (Expr::Ident(t), span), span),
		out,
	]);

	(Expr::Block(stmts), span)
}

// Names the temp used by nested writes.
pub fn base_temp(base: Span) -> String {
	format!("$t{}_{}", base.start, base.end)
}

pub fn bind(name: &str, value: Spanned<Expr>) -> Spanned<Expr> {
	let span = value.1;
	let value = Some(Box::new(value));
	(
		Expr::Bind {
			mutable: true,
			name: name.into(),
			typ: None,
			value,
		},
		span,
	)
}

// Builds `$ is T`.
pub fn dollar_is(typ: TypeExpr, span: Span) -> Spanned<Expr> {
	let (subject, negated) = (Box::new((Expr::Dollar, span)), false);
	(Expr::Is { subject, typ, negated }, span)
}

// Roots a dot chain's `.member` at `to`, or a bare chain's leading name.
pub fn root((expr, span): &mut Spanned<Expr>, to: &Spanned<Expr>, bare: bool) -> bool {
	let field = |tuple, field| Box::new((Expr::Field { tuple, field }, *span));
	let recv = Box::new(to.clone());
	*expr = match expr {
		Expr::Binary(BinOp::And | BinOp::Or, lhs, rhs) => return root(lhs, to, bare) | (!bare && root(rhs, to, bare)),
		Expr::Field { tuple: next, .. }
		| Expr::MethodCall { recv: next, .. }
		| Expr::Index { collection: next, .. }
		| Expr::Propagate(next)
		| Expr::OrElse { value: next, .. }
		| Expr::Negative(next)
		| Expr::Not(next)
		| Expr::Binary(_, next, _) => return root(next, to, bare),
		Expr::EnumShorthand { variant, args: [] } => variant.split('.').map(String::from).fold(recv, field).0,
		Expr::Ident(_) | Expr::Call { .. } if !bare => return false,
		Expr::Ident(name) => field(recv, std::mem::take(name)).0,
		Expr::Apply {
			callee: (Expr::EnumShorthand { variant, args: [] }, _),
			args,
		} => {
			let (method, args) = (variant.clone(), args.clone());
			Expr::MethodCall { recv, method, type_args: vec![], args }
		}
		Expr::Call { name, type_args, args } => {
			let (method, type_args, args) = (std::mem::take(name), std::mem::take(type_args), std::mem::take(args));
			Expr::MethodCall { recv, method, type_args, args }
		}
		_ => return false,
	};
	true
}

// Builds a closure from a chain or operator expression.
pub fn dot_fn(expr: &Spanned<Expr>) -> Option<Spanned<Expr>> {
	// skip cloning fn literals
	let mut stage = (!matches!(expr.0, Expr::AnonFn { .. } | Expr::Block(_))).then(|| expr.clone())?;
	root(&mut stage, &(Expr::Dollar, expr.1), false).then(|| (Expr::Block(vec![stage]), expr.1))
}

// Builds closure from an operator.
pub fn op_fn(expr: &Spanned<Expr>, arity: usize) -> Option<Spanned<Expr>> {
	let (Expr::OpRef(op), span) = expr else { return None };
	let dollar = Box::new((Expr::Dollar, *span));
	let field = |n: &str| Box::new((Expr::Field { tuple: dollar.clone(), field: n.into() }, *span));

	let body = match (op, arity) {
		(OpRef::Binary(op), 2) => Expr::Binary(*op, field("0"), field("1")),
		(OpRef::Binary(BinOp::Sub), 1) => Expr::Negative(dollar),
		(OpRef::Not, 1) => Expr::Not(dollar),
		_ => return None,
	};
	Some((Expr::Block(vec![(body, *span)]), *span))
}

// Replaces this scope's `$` with `to` unless nested.
pub fn rebind_dollar(expr: &mut Expr, to: &Expr) -> bool {
	let mut hit = matches!(expr, Expr::Dollar);
	let mut rebind = |(e, _): &mut Spanned<Expr>| hit |= rebind_dollar(e, to);

	match expr {
		Expr::Dollar => *expr = to.clone(),
		Expr::AnonFn { .. } | Expr::Fn(_) | Expr::MacroDef(_) | Expr::Defer { .. } => {}
		Expr::Block(stmts) if !matches!(&stmts[..], [(Expr::Bind { name, .. }, _), ..] if name.starts_with("$t")) => {}
		Expr::Pipe { value, .. } | Expr::OrElse { value, .. } | Expr::AndThen { value, .. } => rebind(value),
		_ => expr.for_children(|child| match child {
			List(list) => list.iter_mut().for_each(&mut rebind),
			One(e) => rebind(e),
		}),
	}

	hit
}

// Splits `a | b` and `is A | B` into one pattern each, lifting nested ones.
pub fn alts((mut pat, span): Spanned<Expr>) -> Vec<Spanned<Expr>> {
	let mut slots = pattern_slots(&mut pat).into_iter().map(|sub| alts(sub.clone())).enumerate();
	if let Some((slot, subs)) = slots.find(|(_, subs)| subs.len() > 1) {
		let lift = |sub| {
			let mut pat = pat.clone();
			*pattern_slots(&mut pat)[slot] = sub;
			alts((pat, span))
		};
		return subs.into_iter().flat_map(lift).collect();
	}

	match pat {
		Expr::Binary(BinOp::BitOr, lhs, rhs) => [alts(*lhs), alts(*rhs)].concat(),
		Expr::Is { subject, typ, negated } => match typ {
			TypeExpr::Sum(typs) => typs.into_iter().map(|typ| dollar_is(typ, span)).collect(),
			TypeExpr::AtomSum(atoms) => atoms.into_iter().map(|atom| (Expr::Atom(atom), span)).collect(),
			typ => vec![(Expr::Is { subject, typ, negated }, span)],
		},
		pat => vec![(pat, span)],
	}
}

// Returns a pattern's sub-pattern slots.
pub fn pattern_slots(pat: &mut Expr) -> Vec<&mut Spanned<Expr>> {
	match pat {
		Expr::Tuple(elems) => elems.iter_mut().filter_map(|(_, e)| unrest(e)).collect(),
		Expr::Array(elems) => elems.iter_mut().filter_map(unrest).collect(),
		Expr::StructLit { fields, .. } => {
			fields.iter_mut().filter(|(name, _)| name.is_some()).map(|(_, e)| e).collect()
		}
		Expr::EnumShorthand { args, .. } => match &mut args[..] {
			[(Expr::Record(entries), _)] => entries.iter_mut().map(|(_, e)| e).collect(),
			args => args.iter_mut().collect(),
		},
		_ => vec![],
	}
}

// Whether an array/tuple pattern slot is a rest, `..name`, `..[pattern]` or bare `..`.
pub fn is_rest(slot: &Expr) -> bool {
	matches!(slot, Expr::Spread(_) | Expr::Range { start: None, end: None, .. })
}

// Swaps a rest slot for the pattern it binds, if any.
fn unrest(slot: &mut Spanned<Expr>) -> Option<&mut Spanned<Expr>> {
	match slot {
		(Expr::Spread(rest), _) => Some(rest),
		(Expr::Range { start: None, end: None, .. }, _) => None,
		_ => Some(slot),
	}
}

// Whether a pattern is a comparison rather than a binding.
pub fn pinned(pat: &Spanned<Expr>) -> bool {
	matches!(&pat.0, Expr::Ident(name) if pat.1.into_range().len() == name.len() + 2 && !name.starts_with('$'))
}

// Splits a string with binds into its literals and the holes between them.
pub fn string_pattern(pat: &Spanned<Expr>) -> Option<(Vec<String>, Vec<&Spanned<Expr>>)> {
	let (mut terms, mut seps, mut holes) = (vec![pat], vec![String::new()], vec![]);
	while let Expr::Binary(BinOp::Add, lhs, rhs) = &terms[0].0 {
		terms.splice(0..1, [&**lhs, &**rhs]);
	}

	for term in terms {
		match &term.0 {
			Expr::String(text) => seps.last_mut()?.push_str(text),
			Expr::MethodCall { method, args, .. } if method == "str" && args.is_empty() => {
				holes.push(term);
				seps.push(String::new());
			}
			_ => return None,
		}
	}

	let binds = |hole: &&Spanned<Expr>| !matches!(hole_pattern(hole).0, Expr::MethodCall { .. });
	holes.iter().any(binds).then_some((seps, holes))
}

// Unwraps a hole to the name it binds, or keeps it to compare.
pub fn hole_pattern(term: &Spanned<Expr>) -> &Spanned<Expr> {
	match &term.0 {
		Expr::MethodCall { recv, .. }
			if matches!(recv.0, Expr::Ident(_) | Expr::Bind { value: None, .. })
				&& !pinned(recv)
				&& recv.1.into_range() == (term.1.start + 1..term.1.end - 1) =>
		{
			recv
		}
		_ => term,
	}
}

// Lists the names a pattern binds, with their spans.
pub fn bound_spans(pat: &Spanned<Expr>) -> Vec<Spanned<String>> {
	let subs: Vec<_> = match (&pat.0, string_pattern(pat)) {
		_ if pinned(pat) => return vec![],
		(Expr::Ident(name) | Expr::Bind { name, value: None, .. }, _) => return vec![(name.clone(), pat.1)],
		(Expr::Binary(BinOp::BitOr, first, _), _) => return bound_spans(first),
		(_, Some((_, holes))) => holes.into_iter().map(hole_pattern).cloned().collect(),
		(pat, None) => pattern_slots(&mut pat.clone()).into_iter().map(|slot| slot.clone()).collect(),
	};
	subs.iter().flat_map(bound_spans).filter(|(name, _)| name != "_").collect()
}

// Lists the names a pattern binds.
pub fn bound_names(pat: &Spanned<Expr>) -> Vec<String> {
	bound_spans(pat).into_iter().map(|(name, _)| name).collect()
}

// Whether a generator's pattern can miss an item.
pub fn refutable(pat: &Spanned<Expr>) -> bool {
	match &pat.0 {
		Expr::Tuple(slots) => slots.iter().any(|(_, slot)| refutable(slot)),
		Expr::Binary(BinOp::BitOr, lhs, rhs) => refutable(lhs) || refutable(rhs),
		Expr::Ident(_) => pinned(pat),
		_ if crate::loader::is_literal(&pat.0) => true,
		_ => matches!(pat.0, Expr::EnumShorthand { .. } | Expr::Quote(_)) || string_pattern(pat).is_some(),
	}
}

// Desugars `x is P` into a one-arm match.
pub fn is_match(subject: Spanned<Expr>, negated: bool, pat: Spanned<Expr>, span: Span) -> Spanned<Expr> {
	let hit = move |holds: bool| vec![(Expr::Bool(holds != negated), pat.1)];
	let arms = vec![MatchArm {
		is: true,
		body: hit(true),
		patterns: alts(pat),
		..Default::default()
	}];
	(
		Expr::Match {
			subject: Box::new(subject),
			arms,
			else_body: Some(hit(false)),
		},
		span,
	)
}

pub fn record_args(fields: Vec<(Option<String>, Spanned<Expr>)>, span: Span) -> Vec<Spanned<Expr>> {
	if fields.iter().all(|(n, _)| n.is_none()) {
		return fields.into_iter().map(|(_, v)| v).collect();
	}
	let entries = fields
		.into_iter()
		.map(|(n, v)| ((Expr::Ident(n.unwrap_or_default()), v.1), v))
		.collect();
	vec![(Expr::Record(entries), span)]
}

#[derive(Debug, Clone, Default)]
pub struct EnumVariant {
	pub name: String,
	pub span: Span,
	pub disc: Option<Spanned<Expr>>,
	pub raw: Option<String>,
	pub payload: Vec<Spanned<TypeExpr>>,
	pub names: Vec<String>,
}

// Capture list entry of an anon fn.
#[derive(Debug, Clone)]
pub enum Capture {
	ReadOnly(String),
	Mut(String),
	Move(String),
}

// A claimed trait and its type arguments.
pub type TraitRef = (String, Vec<Spanned<TypeExpr>>);

// Generic type parameter.
#[derive(Debug, Clone, Default)]
pub struct TypeParam {
	pub name: String,
	pub bound: Option<String>,
	pub bound_args: Vec<Spanned<TypeExpr>>,
	pub value_type: Option<TypeExpr>,
	pub default: Option<Spanned<TypeExpr>>,
}

// Params access modifiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Access {
	#[default]
	Read,
	Mut,
	Move,
}

impl fmt::Display for Access {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(match self {
			Access::Read => "read",
			Access::Mut => "mut",
			Access::Move => "move",
		})
	}
}

// `pub` or `pub(scope)`
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Vis {
	Pub,
	Package,
}

// A fn param or struct field.
#[derive(Debug, Clone)]
pub struct Param {
	pub name: String,
	pub typ: TypeExpr,
	pub span: Span,
	pub default: Option<Spanned<Expr>>,
	pub access: Access,
	pub mutable: bool,
	pub public: bool,
	pub with: bool,
	pub annotations: Vec<Annotation>,
	pub pattern: Option<Box<Spanned<Expr>>>,
}

impl Param {
	pub fn new(name: String, typ: TypeExpr, span: Span) -> Self {
		Param {
			name,
			typ,
			span,
			default: None,
			access: Access::Read,
			mutable: false,
			public: false,
			with: false,
			annotations: vec![],
			pattern: None,
		}
	}

	// Whether a fill method's first param is supposed to be its receiver.
	pub fn is_receiver(&self) -> bool {
		matches!(&self.typ, TypeExpr::Name("Self" | "$?"))
	}

	pub fn type_receiver(params: &mut [Param]) {
		if let Some(first) = params.first_mut().filter(|p| p.is_receiver()) {
			first.typ = TypeExpr::Name("Self".into());
		}
	}
}

// A value attached to a definition or field.
// TODO: name this more generally and use it everywhere
pub type Annotation = Spanned<Expr>;
