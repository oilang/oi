//! Multi-file module loading.
//! Read imported dirs, parse and validate each file, and qualify definition names as `module::name`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chumsky::{input::Stream, prelude::*};
use cranelift::codegen::incremental_cache::CacheKvStore;
use include_dir::{Dir, File, include_dir};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::Reported;
use crate::ast::{
	Annotation, BinOp, Child, Claim, EnumDef, Expr, Func, Span, Spanned, StructDef, TraitDef, TypeExpr, TypeSlot,
	UseItem, Vis, int_word,
};
use crate::compiler::{builtin, cache, place_key, role, sized};
use crate::diagnostics::{Diagnostic, SourceMap};
use crate::driver::fail;
use crate::lexer::{Token, lex_at, prescan, splice_raw};
use crate::manifest::{Dep, Manifest, installed};
use crate::parser::parser;

static CORE: Dir = include_dir!("$CARGO_MANIFEST_DIR/core");

/// Source of an embedded core module.
pub fn core_source(module: &str) -> Option<&'static str> {
	let path = module.replace('.', "/");
	let file = CORE
		.get_file(format!("{path}.oi"))
		.or_else(|| CORE.get_file(format!("{path}/mod.oi")));
	file?.contents_utf8()
}

fn core_file(file: &File) -> (String, String) {
	let src = file.contents_utf8().unwrap_or_default();
	(format!("core/{}", file.path().display()), src.into())
}

fn core_files(dir: &Dir) -> Vec<(String, String)> {
	let mut files: Vec<_> = dir
		.files()
		.filter(|f| f.path().extension().is_some_and(|x| x == "oi"))
		.collect();
	files.sort_by_key(|f| f.path());
	files.into_iter().map(core_file).collect()
}

// A parsed module.
#[derive(Clone)]
pub struct Module {
	pub name: String,
	pub items: Vec<Spanned<Expr>>,
	pub scope: Scope,
	pub(crate) comptime: Vec<Spanned<Expr>>,
}

impl Module {
	fn new(name: &str) -> Self {
		Module {
			name: name.into(),
			items: vec![],
			comptime: vec![],
			scope: Scope {
				module: if name == "main" { String::new() } else { name.into() },
				..Scope::default()
			},
		}
	}
}

// A top-level macro call's output, bound for where the call stood.
pub(crate) struct Landing {
	pub module: usize,
	pub item: usize,
	pub body: Vec<Spanned<Expr>>,
}

// A module's view of names.
#[derive(Default, Clone)]
pub struct Scope {
	header: Option<String>,
	pub env: FxHashMap<String, String>,
	pub module_env: Arc<FxHashMap<String, String>>,
	pub values: Arc<FxHashSet<String>>,
	pub visible: HashMap<String, Visible>,
	pub module: String,
	pub files: Vec<(Range<usize>, Scope)>,
	pub withs: Vec<String>,
	pub clashes: HashMap<String, String>,
}

// Whether `name` is a reserved hook trait.
pub(crate) fn is_hook_trait(name: &str) -> bool {
	matches!(name, "Drop" | "Copy")
}

// The method a hook trait's fill defines.
pub(crate) fn hook_method(name: &str) -> &'static str {
	if name == "Copy" { "copy" } else { "drop" }
}

impl Scope {
	// The scope of the file or block holding `span`.
	pub(crate) fn at(&self, span: Span) -> &Scope {
		self.files
			.iter()
			.find(|(r, _)| r.contains(&span.start))
			.map_or(self, |(_, s)| s.at(span))
	}

	// Look up a bare name in this file's imports, then its module's names.
	pub(crate) fn lookup(&self, name: &str) -> Option<&String> {
		self.env.get(name).or_else(|| self.module_env.get(name))
	}

	// Fail on a name two `with use` globs supply.
	pub(crate) fn clash(&self, name: &str, span: Span) -> Result<(), Diagnostic> {
		(self.clashes.get(name)).map_or(Ok(()), |both| Err(err(format!("`{name}` is ambiguous"), span, both)))
	}

	// Layer each block's imports over the enclosing scope.
	pub(crate) fn widen(&mut self) {
		let mut blocks = std::mem::take(&mut self.files);
		for (_, block) in &mut blocks {
			let own = std::mem::replace(block, self.clone());
			block.env.extend(own.env);
			block.visible.extend(own.visible);
			(block.withs, block.files) = (own.withs, own.files);
			block.widen();
		}
		self.files = blocks;
	}

	// Resolve a bare name through this module's env, qualifying a miss into its own module.
	pub fn qualify_name(&self, name: &str) -> String {
		if let Some((m, t)) = name.rsplit_once('.') {
			return match self.visible.get(m) {
				Some(vis) => {
					let t = vis.only.as_ref().and_then(|o| o.get(t)).map_or(t, String::as_str);
					format!("{}::{t}", vis.module)
				}
				None => name.to_string(),
			};
		}
		match self.lookup(name) {
			Some(q) => q.clone(),
			None if self.module.is_empty() => name.to_string(),
			None => format!("{}::{name}", self.module),
		}
	}

	// Key a claim on a bare or own-module type to the module owning the type.
	pub(crate) fn key_claim<'a>(&self, (item, span): &'a mut Spanned<Expr>) -> Option<&'a mut String> {
		let own = format!("{}::", self.module);
		match item {
			Expr::Claim(Claim { typ, type_params, .. })
				if !crate::compiler::TypeCtx::builtin_type(typ)
					&& type_params.iter().all(|p| p.name != *typ)
					&& (typ.starts_with(&own) || !typ.contains("::")) =>
			{
				*typ = self.at(*span).qualify_name(typ.strip_prefix(&own).unwrap_or(typ));
				Some(typ)
			}
			_ => None,
		}
	}

	// Fold an immutable bind to a keyed const.
	pub(crate) fn const_bind(
		&self,
		bind: &Expr,
		consts: &HashMap<String, Spanned<Expr>>,
	) -> Option<(String, Spanned<Expr>)> {
		let Expr::Bind { mutable: false, name, value: Some(v), .. } = bind else {
			return None;
		};
		let c = Loader::const_value(v, consts, self).or(matches!(v.0, Expr::Comp(_)).then(|| (**v).clone()))?;
		Some((self.qualify_name(name), c))
	}

	// Resolve a bare trait name, leaving qualified names and the built-in hooks alone.
	pub(crate) fn qualify_trait(&self, name: &str) -> String {
		if name.contains("::") || is_hook_trait(name) {
			return name.to_string();
		}
		self.qualify_name(name)
	}
}

// A visible module.
#[derive(Clone)]
pub struct Visible {
	pub module: String,
	pub only: Option<HashMap<String, String>>,
}

// Qualified names visible outside their module, and each module's package.
#[derive(Default, Clone)]
pub struct Publics {
	pub vis: HashMap<String, Vis>,
	pub packages: HashMap<String, PathBuf>,
	pub uses: HashMap<String, Vec<String>>,
}

// The module a qualified key belongs to.
pub(crate) fn module_of(key: &str) -> Option<&str> {
	key.split_once("::").map(|(m, _)| m)
}

impl Publics {
	// Whether a key is visible from a given module.
	pub fn is_visible(&self, key: &str, from: &str) -> bool {
		let owner = module_of(key).unwrap_or_default();
		match self.vis.get(key) {
			Some(Vis::Package) => self.packages.get(owner) == self.packages.get(from),
			v => v.is_some(),
		}
	}
}

// A whole program, with its source files and modules and pubs, oh my.
#[derive(Default, Clone)]
pub struct Program {
	pub map: SourceMap,
	pub modules: Vec<Module>,
	pub publics: Publics,
	pub reexports: HashMap<String, String>,
	pub consts: HashMap<String, Spanned<Expr>>,
	pub const_types: HashMap<String, Spanned<TypeExpr>>,
	pub annotations: HashMap<String, Vec<Annotation>>,
	pub roots: Vec<PathBuf>,
	pub core_origin: HashSet<String>,
	pub selected: Vec<(String, String, String, Span)>,
	pub(crate) needed: FxHashSet<String>,
	pub(crate) held: HashMap<String, Scan>,
}

impl Program {
	// All items with their file's scope.
	pub fn items(&self) -> impl Iterator<Item = (&Scope, &Spanned<Expr>)> {
		self.modules
			.iter()
			.flat_map(|m| m.items.iter().map(move |i| (m.scope.at(i.1), i)))
	}
}

// Spell `use` names.
fn spell<'a>(list: impl IntoIterator<Item = &'a Spanned<Expr>>) -> Result<Vec<Spanned<String>>, Diagnostic> {
	let mut out = vec![];
	for (e, span) in list {
		let key = place_key(e).ok_or_else(|| err("a `use` hole needs a name", *span, "not a name"))?;
		out.extend(key.split('.').map(|s| (s.to_string(), *span)));
	}
	Ok(out)
}

fn err(msg: impl Into<String>, span: Span, label: &str) -> Diagnostic {
	Diagnostic::new(msg.into(), span.into_range()).with_label(label)
}

// Hint `core.x` when a local `x` shadows it.
pub(crate) fn shadow_note(d: Diagnostic, module: &str, publics: &Publics) -> Diagnostic {
	let packages = &publics.packages;
	let main = packages.get(module) == packages.get("");
	let local = module.split_once('.').filter(|_| main).map_or(module, |(_, path)| path);
	match CORE.get_dir(local.replace('.', "/")) {
		Some(_) if packages.contains_key(module) => d.with_note(format!("local `{local}` shadows `core.{local}`")),
		_ => d,
	}
}

// Ensure const values are literals.
pub(crate) fn is_literal(e: &Expr) -> bool {
	match e {
		Expr::Bool(_) | Expr::Int(_) | Expr::Rune(_) | Expr::Float(_) | Expr::String(_) | Expr::Atom(_) => true,
		Expr::Negative(inner) => is_literal(&inner.0),
		_ => false,
	}
}

// Fold a const initializer down to a literal, so simple arithmetic doesn't need `comp`.
pub(crate) fn fold_const(e: &Expr, consts: &HashMap<String, Spanned<Expr>>, scope: &Scope) -> Option<Expr> {
	let fold = |e: &Spanned<Expr>| fold_const(&e.0, consts, scope);
	Some(match e {
		Expr::Negative(v) => match fold(v)? {
			Expr::Int(n) => Expr::Int(n.wrapping_neg()),
			Expr::Float(f) => Expr::Float(-f),
			_ => return None,
		},
		Expr::Not(v) => match fold(v)? {
			Expr::Int(n) => Expr::Int(!n),
			Expr::Bool(b) => Expr::Bool(!b),
			_ => return None,
		},
		Expr::Ident(n) => fold_const(&consts.get(&scope.qualify_name(n))?.0, consts, scope)?,
		Expr::Field { tuple, field } => match (&tuple.0, field.as_str()) {
			(Expr::Ident(name), bound @ ("min" | "max")) => {
				let (lo, hi) = builtin(name).or_else(|| sized(name, Span::default())?.ok())?.int_bounds()?;
				Expr::Int(if bound == "max" { hi } else { lo })
			}
			_ => return None,
		},
		Expr::Binary(op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge), a, b) => {
			let ord = match (fold(a)?, fold(b)?) {
				(Expr::Int(a), Expr::Int(b)) => a.cmp(&b),
				(Expr::Float(a), Expr::Float(b)) => a.partial_cmp(&b)?,
				_ => return None,
			};
			Expr::Bool(match op {
				BinOp::Eq => ord.is_eq(),
				BinOp::Ne => ord.is_ne(),
				BinOp::Lt => ord.is_lt(),
				BinOp::Gt => ord.is_gt(),
				BinOp::Le => ord.is_le(),
				_ => ord.is_ge(),
			})
		}
		Expr::Binary(op @ (BinOp::And | BinOp::Or), a, b) => match (fold(a)?, fold(b)) {
			(Expr::Bool(lhs), _) if lhs == (*op == BinOp::Or) => Expr::Bool(lhs),
			(Expr::Bool(_), Some(Expr::Bool(rhs))) => Expr::Bool(rhs),
			_ => return None,
		},
		Expr::Binary(op, a, b) => match (fold(a)?, fold(b)?) {
			(Expr::Int(a), Expr::Int(b)) => Expr::Int(match op {
				BinOp::Add => a.wrapping_add(b),
				BinOp::Sub => a.wrapping_sub(b),
				BinOp::Mul => a.wrapping_mul(b),
				BinOp::Div => a.checked_div(b)?,
				BinOp::Mod => a.checked_rem(b)?,
				BinOp::Pow => a.wrapping_pow(b.try_into().ok()?),
				BinOp::BitAnd => a & b,
				BinOp::BitOr => a | b,
				BinOp::BitXor => a ^ b,
				BinOp::Shl => a.wrapping_shl(b.try_into().ok()?),
				BinOp::Shr => a.wrapping_shr(b.try_into().ok()?),
				_ => return None,
			}),
			(Expr::Float(a), Expr::Float(b)) => Expr::Float(match op {
				BinOp::Add => a + b,
				BinOp::Sub => a - b,
				BinOp::Mul => a * b,
				BinOp::Div => a / b,
				BinOp::Pow => a.powf(b),
				_ => return None,
			}),
			(Expr::String(a), Expr::String(b)) if *op == BinOp::Add => Expr::String(a + &b),
			_ => return None,
		},
		_ if is_literal(e) => e.clone(),
		_ => return None,
	})
}

// The int const a sum member names, if any.
fn flag(t: &TypeExpr, consts: &HashMap<String, Spanned<Expr>>, scope: &Scope) -> Option<i64> {
	let TypeExpr::Name(n) = t else { return None };
	match fold_const(&Expr::Ident(n.clone()), consts, scope)? {
		Expr::Int(v) => int_word(v),
		_ => None,
	}
}

type ConstFill<'a> = (&'a String, &'a TypeSlot, &'a Spanned<Expr>);

// Fill an associated const.
fn const_fill(e: &Expr) -> Option<ConstFill<'_>> {
	match e {
		Expr::Pub(_, b) | Expr::Annotated(_, b) => const_fill(&b.0),
		Expr::Bind { name, typ, value: Some(v), .. } => Some((name, typ, v)),
		_ => None,
	}
}

// The definition an attribute macro wraps, and whether it is public.
pub(crate) fn wrapped_def(e: &mut Expr) -> Option<(Option<Vis>, &mut String)> {
	match e {
		Expr::Pub(v, b) => wrapped_def(&mut b.0).map(|(_, n)| (Some(*v), n)),
		Expr::Annotated(_, b) => wrapped_def(&mut b.0),
		Expr::Fn(Func { name, .. })
		| Expr::StructDef(StructDef { name, .. })
		| Expr::EnumDef(EnumDef { name, .. })
		| Expr::TypeAlias { name, .. }
		| Expr::TraitDef(TraitDef { name, .. })
		| Expr::Bind { mutable: false, name, .. } => Some((None, name)),
		_ => None,
	}
}

// Split a bind group, copying literals.
fn split_group(mut item: Spanned<Expr>) -> Vec<Spanned<Expr>> {
	if let (Expr::Pub(vis, inner), span) = item {
		return split_group(*inner)
			.into_iter()
			.map(|b| (Expr::Pub(vis, Box::new(b)), span))
			.collect();
	}
	let Expr::Bind { value, .. } = &mut item.0 else {
		return vec![item];
	};
	let Some((Expr::Bind { name, value: prev, .. }, span)) = value.as_deref() else {
		return vec![item];
	};
	let ident = Box::new((Expr::Ident(name.clone()), *span));
	let copy = prev.as_ref().map(|v| if is_const_value(&v.0) { v.clone() } else { ident });
	let mut binds = split_group(*std::mem::replace(value, copy).unwrap());
	binds.push(item);
	binds
}

// Unit and struct literals also count as const values.
fn is_const_value(e: &Expr) -> bool {
	match e {
		Expr::Array(items) | Expr::DotArray(_, items) => items.iter().all(|(v, _)| is_const_value(v)),
		Expr::EnumShorthand { args, .. } => args.is_empty(),
		Expr::Tuple(fields) | Expr::StructLit { fields, .. } => fields.iter().all(|(_, v)| is_const_value(&v.0)),
		Expr::Field { tuple, .. } => {
			matches!(&tuple.0, Expr::Ident(n) if n.rsplit("::").next().is_some_and(|t| t.starts_with(char::is_uppercase)))
		}
		_ => is_literal(e),
	}
}

/// Unsaved sources by absolute path, from `--overlay`.
pub static OVERLAY: OnceLock<HashMap<PathBuf, String>> = OnceLock::new();

/// Read a source file from the overlay or disk, reporting failure.
pub fn read_src(path: &Path) -> Result<(String, String), Reported> {
	let overlay = OVERLAY.get().and_then(|overlay| overlay.get(&std::path::absolute(path).ok()?));
	let src = overlay.map_or_else(|| fs::read_to_string(path), |src| Ok(src.clone()));
	let src = src.map_err(|e| crate::driver::fail(format!("cannot read {}: {e}", path.display())))?;
	Ok((path.display().to_string(), src))
}

pub fn walk_oi(dir: &Path) -> Vec<PathBuf> {
	let paths = fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path());
	paths.filter(|path| path.extension().is_some_and(|x| x == "oi")).collect()
}

// Map `jobs` on one worker per core, biggest first.
fn par_map<T: Sync, R: Send>(jobs: &[T], size: impl Fn(&T) -> usize, run: impl Fn(&T) -> R + Sync) -> Vec<R> {
	let mut order: Vec<usize> = (0..jobs.len()).collect();
	order.sort_by_key(|&i| std::cmp::Reverse(size(&jobs[i])));
	let (next, done) = (
		AtomicUsize::new(0),
		Mutex::new(Vec::from_iter(jobs.iter().map(|_| None))),
	);
	std::thread::scope(|s| {
		for _ in 0..std::thread::available_parallelism().map_or(1, |n| n.get()).min(jobs.len()) {
			s.spawn(|| {
				while let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
					let out = run(&jobs[i]);
					done.lock().unwrap()[i] = Some(out);
				}
			});
		}
	});
	done.into_inner().unwrap().into_iter().map(Option::unwrap).collect()
}

// Lex and parse one file's source at its base offset.
pub fn parse_file(
	file: &str,
	src: &str,
	base: usize,
	raw: &HashSet<String>,
) -> Result<Vec<Spanned<Expr>>, Vec<Diagnostic>> {
	let file = std::path::absolute(file).unwrap_or_default();
	let toks = splice_raw(lex_at(src, base), raw, src, base)
		.map_err(|span| vec![err("unterminated raw macro body", span, "this `{` never closes")])?
		.into_iter()
		.map(|(tok, span)| match tok {
			Token::PathString(p) => (
				Token::String(file.with_file_name(&*p).display().to_string().as_str().into()),
				span,
			),
			tok => (tok, span),
		})
		.collect::<Vec<_>>();

	let eoi = (base + src.len()..base + src.len()).into();
	if let Ok(items) = parser(src, base).parse(toks.as_slice().split_token_span(eoi)).into_result() {
		return Ok(items);
	}

	parser(src, base)
		.parse(Stream::from_iter(toks).map(eoi, |t| t))
		.into_result()
		.map_err(|errs| errs.iter().map(Diagnostic::from_rich).collect())
}

// A library file's top-level names and every name it mentions, read off its tokens.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Scan {
	module: String,
	base: Option<usize>,
	header: Option<String>,
	pub decls: Vec<(String, Range<usize>)>,
	claims: Vec<Vec<String>>,
	idents: FxHashSet<String>,
	eager: bool,
}

impl Scan {
	// Checks whether a fill over `needed` parses this file.
	pub(crate) fn fires(&self, needed: &FxHashSet<String>) -> bool {
		self.eager
			|| self.decls.iter().any(|(d, _)| needed.contains(d))
			|| self.claims.iter().any(|head| head.iter().all(|n| needed.contains(n)))
	}
}

pub fn scan(toks: &[(Token, SimpleSpan)]) -> Scan {
	let name = |i: usize| match toks.get(i) {
		Some((Token::Ident(n), _)) => Some(n.to_string()),
		_ => None,
	};
	let mut out = Scan::default();

	let (mut depth, mut head, mut middle, mut owner, mut args) = (0, 0, None, vec![], vec![]);
	for (i, (tok, _)) in toks.iter().enumerate() {
		match tok {
			Token::Ident(n) => {
				out.idents.insert(n.to_string());
				out.eager |= matches!(toks.get(i + 1), Some((Token::Not, _)))
					|| n == "core" && matches!(toks.get(i + 1..i + 4), Some([(Token::Dot, _), _, (Token::Dot, _)]));

				head = if depth == 0 { i } else { head };
				if depth > 0 && middle.is_some() {
					args.push(n.to_string());
				}

				if depth == 1 && !owner.is_empty() && matches!(toks.get(i + 1), Some((Token::DoubleColon, _))) {
					out.claims.push([owner.as_slice(), &[n.to_string()]].concat());
				}
			}
			Token::Module if i == 0 => out.header = name(1),
			Token::Use | Token::Comp => out.eager = true,
			Token::At => out.eager |= matches!(name(i + 1).as_deref(), Some("test" | "export")),
			Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
			Token::RParen | Token::RBracket | Token::RBrace => depth -= 1,
			_ if depth > 0 => {}
			Token::DoubleColon | Token::Bind => out.decls.extend(name(head).map(|n| (n, head..i + 1))),
			Token::Colon | Token::Assign if let Some(start) = middle.take() => {
				out.decls.extend(name(start).map(|n| (n, start..i + 1)))
			}
			Token::Colon => (middle, args) = (Some(head), vec![]),
			Token::Lt if let Some(start) = middle.take() => {
				owner = name(start).into_iter().chain(args.drain(..)).collect();
				out.claims.push((start..i).filter_map(name).collect());
			}
			_ => {}
		}
	}

	out
}

// A file's raw macros and imports, and its scan.
type Scanned = ((Vec<String>, Vec<String>), Scan);

fn scan_src(src: &str) -> Scanned {
	let toks = lex_at(src, 0);
	(prescan(&toks), scan(&toks))
}

// Every Oi file under `dir`.
fn walk_tree(dir: &Path) -> Vec<PathBuf> {
	let subs = fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path());
	let subs = subs.filter(|path| path.is_dir()).flat_map(|sub| walk_tree(&sub));
	walk_oi(dir).into_iter().chain(subs).collect()
}

// Read the scans of every file under a given library package from its interface, writing it on a miss.
fn read_interface(store: &mut cache::Store, pkg: &Path) -> HashMap<String, Scanned> {
	let files = walk_tree(pkg).into_iter();
	let files = files.filter_map(|path| read_src(&path).ok());
	let mut files: Vec<_> = files.collect();
	files.sort();
	let exe = std::env::current_exe()
		.and_then(fs::metadata)
		.map(|m| (m.len(), m.modified().ok()))
		.ok();
	let mut key = DefaultHasher::new();
	(
		env!("CARGO_PKG_VERSION"),
		env!("OI_GIT_SHA"),
		env!("OI_TARGET"),
		exe,
		&files,
	)
		.hash(&mut key);
	let key = key.finish().to_be_bytes();
	if let Some(scans) = store.get(&key).and_then(|bytes| postcard::from_bytes(&bytes).ok()) {
		return scans;
	}
	let scans = par_map(&files, |(_, src)| src.len(), |(_, src)| scan_src(src));
	let scans = files.into_iter().map(|(path, _)| path).zip(scans).collect();
	store.insert(&key, postcard::to_allocvec(&scans).unwrap_or_default());
	scans
}

#[derive(Default, Clone)]
pub struct Loader {
	program: Program,
	entry_paths: Vec<PathBuf>,
	reexported_modules: HashMap<String, Visible>,
	loading: Vec<String>,
	raw_macros: HashSet<String>,
	prescanned: HashSet<String>,
	pkg_store: Option<cache::Store>,
	interfaces: HashMap<PathBuf, HashMap<String, Scanned>>,
	named: HashMap<String, PathBuf>,
	clashes: HashMap<String, PathBuf>,
	deps: HashMap<String, HashMap<String, String>>,
	own: String,
	prefix: Option<String>,
}

impl Loader {
	fn report(&self, diags: impl IntoIterator<Item = Diagnostic>) -> Reported {
		diags
			.into_iter()
			.map(|d| d.report_mapped(&self.program.map))
			.last()
			.unwrap_or(Reported)
	}

	// Record a definition.
	fn define(
		&mut self,
		m: &mut Module,
		name: &mut String,
		qualify: bool,
		public: Option<Vis>,
		span: Span,
	) -> Result<(), Diagnostic> {
		let bare = name.clone();
		if qualify {
			*name = format!("{}::{bare}", m.name);
		}
		if m.scope.env.insert(bare.clone(), name.clone()).is_some() {
			let msg = format!("`{bare}` is defined twice in module `{}`", m.name);
			return Err(err(msg, span, "duplicate definition"));
		}
		if let Some(v) = public {
			self.program.publics.vis.insert(name.clone(), v);
		}
		Ok(())
	}

	// Fold a const initializer to a literal, qualifying any type name it carries.
	fn const_value(v: &Spanned<Expr>, consts: &HashMap<String, Spanned<Expr>>, scope: &Scope) -> Option<Spanned<Expr>> {
		let mut e = fold_const(&v.0, consts, scope).or_else(|| is_const_value(&v.0).then(|| v.0.clone()))?;
		e.walk(&mut |e| match e {
			Expr::StructLit { name, .. } if !name.is_empty() && name != "Self" => *name = scope.qualify_name(name),
			Expr::Field { tuple: (Expr::Ident(n), _), .. } => *n = scope.qualify_name(n),
			_ => {}
		});
		Some((e, v.1))
	}

	// Register const fills as associated consts keyed `Type::name`, returning type fills as aliases.
	fn assoc_fills(
		&mut self,
		typ: &str,
		fills: &[Spanned<Expr>],
		scope: &Scope,
	) -> Result<Vec<Spanned<Expr>>, Diagnostic> {
		let mut aliases = vec![];
		for (n, t, v) in fills.iter().filter_map(|f| const_fill(&f.0)) {
			let key = format!("{typ}::{n}");
			if let Some(mut lit) = Self::const_value(v, &self.program.consts, scope) {
				if let Expr::StructLit { name, .. } = &mut lit.0
					&& name == "Self"
				{
					*name = typ.to_string();
				}
				if let Some(t) = t {
					self.program.const_types.insert(key.clone(), (**t).clone());
				}
				self.program.consts.insert(key, lit);
			} else if let Some(typ) = TypeExpr::from_expr(&v.0) {
				let alias = Expr::TypeAlias {
					name: key,
					type_params: vec![],
					typ: Box::new(typ),
				};
				aliases.push((alias, v.1));
			} else {
				return Err(err(
					"cannot evaluate this at compile time",
					v.1,
					"not a const expression",
				));
			}
		}
		Ok(aliases)
	}

	// Validate a file and fold its items into the module, qualifying names as they land.
	fn add_file(
		&mut self,
		m: &mut Module,
		imports: &mut Vec<(String, Span)>,
		mut file: Vec<Spanned<Expr>>,
	) -> Result<Scope, Diagnostic> {
		let main = m.name == "main";
		let file_start = m.items.len();
		let mut locals = vec![];
		let mut withs = vec![];
		let mut blocks = vec![];
		if let Some((Expr::Module(name), span)) = file.first() {
			if m.scope.header.get_or_insert_with(|| name.clone()) != name {
				return Err(err(
					"files in this module disagree",
					*span,
					"module name differs from the first file",
				));
			}
			file.remove(0);
		}

		for mut item in file {
			// annotations
			let mut anns = Vec::new();
			while let (Expr::Annotated(more, inner), _) = item {
				anns.extend(more);
				item = *inner;
			}
			if matches!(item.0, Expr::Module(_)) {
				return Err(err("`module` must come first", item.1, "move it to the top"));
			}

			// pub wrapper
			let (public, mut item) = match item {
				(Expr::Pub(v, inner), _) => (Some(v), *inner),
				item => (None, item),
			};
			if !anns.is_empty()
				&& item.0.def_name().is_none()
				&& !matches!(item.0, Expr::MacroCall { .. })
				&& !matches!(&item.0, Expr::Bind { value: Some(v), mutable, .. }
					if matches!(v.0, Expr::Foreign | Expr::Comp(_)) || !main && !mutable && is_const_value(&v.0))
			{
				return Err(err(
					"annotations only attach to definitions",
					item.1,
					"not a definition",
				));
			}

			// file-scoped comp
			if !matches!(item.0, Expr::Comp(_)) {
				self.block_uses(&m.name, imports, Child::One(&mut item), &mut blocks)?;
			}
			if self.main_package(&m.name) {
				self.countdowns(&mut item.0);
			}

			// modules
			if let Expr::Use { name, path, group, with } = &item.0 {
				let path = spell(path)?;
				let (head, at) = &path[0];
				let package = self.package(&m.name);
				if let Some(root) = self.clashes.get(head).filter(|_| self.main_package(&m.name)) {
					let msg = format!("package `{head}` is also a module in {}", root.display());
					return Err(err(msg, *at, "ambiguous"));
				}
				let dep = head == package || self.deps.get(package).is_some_and(|keys| keys.contains_key(head));
				if self.named.contains_key(head) && !dep {
					let msg = format!("package `{package}` doesn't depend on `{head}`");
					return Err(err(msg, *at, "not a dep"));
				}

				// `a.b.c` is module `a.b.c` if it's a dir, otherwise item `c` of `a.b`
				let dotted = |n: usize| path[..n].iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>().join(".");
				let whole =
					path.len() == 1 || group.is_some() || self.is_module(&self.canon(&dotted(path.len()), &m.name));
				let depth = path.len() - usize::from(!whole);
				let module = &self.canon(&dotted(depth), &m.name);

				// a `.item` import tail acts as a one-item group
				let items: Vec<UseItem> = match (path.get(depth), group) {
					(Some(it), _) => vec![UseItem {
						local: name.clone().unwrap_or_else(|| it.clone()),
						remote: it.clone(),
					}],
					(None, Some(items)) => {
						let side = |remote: bool| {
							spell(items.iter().map(|it| match &it.0 {
								Expr::Assign { key, value } => &**if remote { value } else { key },
								_ => it,
							}))
						};
						let pairs = side(false)?.into_iter().zip(side(true)?);
						pairs.map(|(local, remote)| UseItem { local, remote }).collect()
					}
					(None, None) => vec![],
				};

				// ensure every imported item is public in its module
				for it in &items {
					let (remote, span) = &it.remote;
					self.program
						.selected
						.push((module.clone(), remote.clone(), m.scope.module.clone(), *span));
				}

				let narrows = name.is_some() && group.is_some();
				if public == Some(Vis::Package) {
					return Err(err(
						"only `pub` imports can be re-exported",
						item.1,
						"`pub(package) use` is not a thing yet",
					));
				}

				if narrows || items.is_empty() {
					// bind the module itself, or narrowed to its specified items
					let local = name.as_ref().unwrap_or(&path[depth - 1]).0.clone();
					if *with {
						withs.push(local.clone());
					}

					let pair = |it: &UseItem| (it.local.0.clone(), it.remote.0.clone());
					let bang = |(local, remote)| (format!("{local}!"), format!("{remote}!"));
					let only = narrows.then(|| items.iter().flat_map(|it| [pair(it), bang(pair(it))]).collect());
					let vis = Visible { module: module.clone(), only };

					if public.is_some() {
						self.reexported_modules.insert(format!("{}::{local}", m.name), vis.clone());
						if !narrows {
							self.program
								.publics
								.uses
								.entry(m.name.clone())
								.or_default()
								.push(module.clone());
						}
					}

					// handle re-importing
					if let Some(prev) = m.scope.visible.insert(local.clone(), vis)
						&& (narrows || prev.only.is_some() || prev.module != *module)
					{
						return Err(err(
							format!("`{local}` already names module `{}`", prev.module),
							item.1,
							"conflicting import",
						));
					}
				} else if *with {
					return Err(err(
						"`with` needs a module import",
						item.1,
						"these are already bare names",
					));
				} else {
					// bind the items
					for it in &items {
						let (local, span) = &it.local;
						locals.push(local.clone());
						let target = format!("{module}::{}", it.remote.0);
						if public.is_some() {
							self.program.reexports.insert(format!("{}::{local}", m.name), target.clone());
						}
						m.scope.env.insert(format!("{local}!"), format!("{target}!"));

						let landed = m.scope.at(item.1).env.contains_key(local);
						if m.scope.env.insert(local.clone(), target).is_some() || landed {
							let msg = format!("`{local}` is already defined in module `{}`", m.name);
							return Err(err(msg, *span, "conflicting import"));
						}
					}
				}

				imports.push((module.clone(), item.1));
				continue;
			}

			let span = item.1;

			// make tests only clash within a file
			if let Expr::Fn(func) = &mut item.0
				&& anns.iter().any(|a| crate::compiler::ann(a, "test").is_some())
			{
				func.name += &format!("#{file_start}");
			}

			// make fn bindings shadow
			if let Expr::Fn(Func { name, .. }) = &item.0
				&& let Some(prev) = m.scope.env.get(name.as_str()).cloned()
				&& let Some(i) = m.items[file_start..]
					.iter()
					.position(|it| matches!(&it.0, Expr::Fn(f) if f.name == prev))
			{
				m.items.remove(file_start + i);
				m.scope.env.remove(name.as_str());
				self.program.annotations.remove(&prev);
				self.program.publics.vis.remove(&prev);
			}

			if let Expr::MacroCall { args, .. } = &mut item.0
				&& let Some((pubbed, name)) = args.first_mut().and_then(|a| wrapped_def(&mut a.0))
			{
				self.define(m, name, !main, public.or(pubbed), span)?;
			}

			if let Expr::TypeAlias { name, typ: TypeExpr::Sum(members), .. } = &mut item.0
				&& let Some(v) = members
					.iter()
					.try_fold(0, |acc, t| Some(acc | flag(t, &self.program.consts, &m.scope)?))
			{
				self.define(m, name, true, public, span)?;
				self.program.consts.insert(name.clone(), (Expr::Int(v.into()), span));
				continue;
			}

			// key an attribute macro's claim before expansion
			let def = match &mut item.0 {
				Expr::MacroCall { args, .. }
					if anns.is_empty() && matches!(args.first(), Some((Expr::Claim(_), _))) =>
				{
					&mut args[0].0
				}
				def => def,
			};

			let mut assoc_types = vec![];
			match def {
				Expr::Fn(Func { name, .. })
				| Expr::StructDef(StructDef { name, .. })
				| Expr::EnumDef(EnumDef { name, .. })
				| Expr::TypeAlias { name, .. }
				| Expr::TraitDef(TraitDef { name, .. }) => {
					self.define(m, name, !main, public, span)?;
					if !anns.is_empty() {
						self.program.annotations.entry(name.clone()).or_default().extend(anns);
					}
					match &mut item.0 {
						Expr::StructDef(s) => assoc_types = self.assoc_fills(&s.name, &s.fills, &m.scope)?,
						Expr::TraitDef(TraitDef { fields, .. }) => {
							for f in fields {
								if let TypeExpr::Infer(v) = &f.typ
									&& Self::const_value(v, &self.program.consts, &m.scope).is_none()
									&& TypeExpr::from_expr(&v.0).is_some()
								{
									f.typ = TypeExpr::Name("type".into());
								}
							}
						}
						_ => {}
					}
				}
				Expr::MacroDef(Func { name, .. }) => {
					name.push('!');
					self.define(m, name, !main, public, span)?;
				}
				Expr::Bind { mutable, name, typ, value } if !main || matches!(value, Some((Expr::Foreign, _))) => {
					if let Some(v) = value.as_deref_mut()
						&& let Some(c) = Self::const_value(v, &self.program.consts, &m.scope)
					{
						*v = c;
					}
					let bad = match (*mutable, typ.is_some(), value.as_deref()) {
						(true, _, Some(v)) if is_const_value(&v.0) || matches!(v.0, Expr::Comp(_)) => {
							self.define(m, name, !main, public, span)?;
							None
						}
						(true, ..) => Some(("a static needs a comptime initializer", "not a const expression")),
						(_, _, Some((Expr::Foreign, _))) => match typ {
							Some((TypeExpr::Fn(..), _)) => {
								self.define(m, name, !main, public, span)?;
								if !anns.is_empty() {
									self.program.annotations.entry(name.clone()).or_default().extend(anns);
								}
								None
							}
							_ => Some(("foreign globals aren't supported yet", "only foreign fns are supported")),
						},
						(_, _, Some(v)) if is_const_value(&v.0) || matches!(v.0, Expr::Comp(_)) => {
							let v = v.clone();
							self.define(m, name, true, public, span)?;
							self.program.consts.insert(name.clone(), v);
							self.program.annotations.entry(name.clone()).or_default().extend(anns);
							if typ.is_none() {
								continue;
							}
							None
						}
						(_, _, Some(v)) if TypeExpr::from_expr(&v.0).is_some() => {
							self.define(m, name, true, public, span)?;
							None
						}
						_ => Some(("cannot evaluate this at compile time", "not a const expression")),
					};

					if let Some((msg, label)) = bad {
						return Err(err(msg, span, label));
					}
				}
				bind @ Expr::Bind { .. } => self.program.consts.extend(m.scope.const_bind(bind, &self.program.consts)),
				Expr::Claim(Claim { typ, type_params, fills, .. }) => {
					// `u64` is keyed as `uint`
					if let Some(Ok(sized)) = sized(typ, span) {
						*typ = sized.key();
					}
					if !main
						&& !crate::compiler::TypeCtx::builtin_type(typ)
						&& type_params.iter().all(|p| p.name != *typ)
					{
						*typ = format!("{}::{typ}", m.name);
					}
					assoc_types = self.assoc_fills(typ, fills, &m.scope)?;
				}
				// the expanded def takes the call's annotations
				Expr::MacroCall { .. } if !anns.is_empty() => item = (Expr::Annotated(anns, Box::new(item)), span),
				Expr::Doc(_) | Expr::MacroCall { .. } => {}
				_ if !main => {
					return Err(err(
						"top-level statements aren't allowed in a module",
						span,
						"only definitions and imports",
					));
				}
				_ => {}
			}

			m.items.push(item);
			m.items.append(&mut assoc_types);
		}

		// imports stay with the file that wrote them
		let env = locals.into_iter().flat_map(|l| [format!("{l}!"), l]);
		let core = Visible { module: "core".into(), only: None };
		m.scope.visible.entry("core".into()).or_insert(core);
		Ok(Scope {
			env: env.filter_map(|k| m.scope.env.remove_entry(&k)).collect(),
			visible: std::mem::take(&mut m.scope.visible),
			module: m.scope.module.clone(),
			withs,
			files: blocks,
			..Scope::default()
		})
	}

	// Warn on literal spans that run backwards.
	fn countdowns(&self, e: &mut Expr) {
		let mut steps = vec![];
		e.walk(&mut |e| {
			let Expr::Range { start: Some(start), end, inclusive } = e else {
				return;
			};

			match (&start.0, end.as_deref()) {
				(Expr::Range { .. }, _) => steps.push(start.1.start),
				(Expr::Int(first), Some((Expr::Int(last), at))) if first > last && !steps.contains(&start.1.start) => {
					let to = if *inclusive { "..=" } else { ".." };
					let note = format!("for a countdown, write `{first}..{}{to}{last}`", first - 1);
					let diag = Diagnostic::new("span runs backwards", start.1.start..at.end).with_label("empty");
					diag.with_note(note).warn(&self.program.map);
				}
				_ => {}
			}
		});
	}

	// Scope use blocks.
	fn block_uses(
		&mut self,
		module: &str,
		imports: &mut Vec<(String, Span)>,
		child: Child,
		out: &mut Vec<(Range<usize>, Scope)>,
	) -> Result<(), Diagnostic> {
		match child {
			Child::One((Expr::Quote(_), _)) => Ok(()),
			Child::One(expr) => expr.0.try_children(|child| self.block_uses(module, imports, child, out)),
			Child::List(stmts) => {
				let (end, mut blocks) = (stmts.last().map_or(0, |stmt| stmt.1.end), vec![]);
				for stmt in stmts.iter_mut().rev().filter(|stmt| !matches!(stmt.0, Expr::Comp(_))) {
					self.block_uses(module, imports, Child::One(stmt), &mut blocks)?;

					if let Expr::Use { .. } = stmt.0 {
						let scope = self.add_file(&mut Module::new(module), imports, vec![stmt.clone()])?;
						blocks = vec![(stmt.1.start..end, Scope { files: blocks, ..scope })];
					}
				}
				out.append(&mut blocks);
				Ok(())
			}
		}
	}

	// Seal a module into its slot, then load its imports.
	fn seal(&mut self, at: usize, mut module: Module, imports: Vec<(String, Span)>) -> Result<(), Reported> {
		self.loading.push(module.name.clone());
		for (name, span) in imports {
			self.load_module(&name, span)?;
		}
		// narrow after imports, so their re-exports are known
		let mut reached = vec![];
		for (range, scope) in &mut module.scope.files {
			for item in module.items.iter_mut().filter(|i| range.contains(&i.1.start)) {
				self.reach_submodules(item, scope, &mut reached);
			}
		}
		self.program.modules[at] = module;
		for (name, span) in reached {
			self.load_module(&name, span)?;
		}
		self.loading.pop();
		Ok(())
	}

	// Parse a set of files into one module.
	fn load_files(&mut self, name: &str, files: Vec<(String, String)>) -> Result<(), Reported> {
		let at = self.program.modules.iter().position(|m| m.name == name).unwrap_or_else(|| {
			self.program.modules.push(Module::new(name));
			self.program.modules.len() - 1
		});
		let mut module = self.reopen(at);
		let mut imports = vec![];
		self.prescan_module(name, &files);
		self.fill().map_err(|ds| self.report(ds))?;

		// files nothing names yet stay in `held` for a later fill
		let bases: Vec<usize> = (files.into_iter())
			.filter_map(|(file, src)| {
				let base = self.program.map.push(file.clone(), src);
				let held = self.program.held.get_mut(&file).map(|held| held.base = Some(base));
				held.is_none().then_some(base)
			})
			.collect();

		let (map, raw) = (&self.program.map, &self.raw_macros);
		let parsed = par_map(
			&bases,
			|&b| map.src(b).len(),
			|&b| parse_file(map.locate_span(b..b).0, map.src(b), b, raw),
		);

		// scripts lower groups as statements
		let script = name == "main" && !parsed.iter().flatten().flatten().any(|i| i.0.def_name() == Some("main"));
		for (result, base) in parsed.into_iter().zip(bases) {
			let mut items = result.map_err(|ds| self.report(ds))?;
			if !script {
				items = items.into_iter().flat_map(split_group).collect();
			}
			let scope = self.add_file(&mut module, &mut imports, items).map_err(|d| self.report([d]))?;
			module.scope.files.push((base..base + self.program.map.src(base).len(), scope));
		}

		self.seal(at, module, imports)
	}

	// Map a given dir to its absolute path.
	fn local(&self, dir: &str) -> String {
		let (head, rest) = dir.split_once('/').unwrap_or((dir, ""));
		let named = self.named.get(head).map(|root| root.join(rest).to_string_lossy().into());
		named.unwrap_or(dir.into())
	}

	// Whether `name` is a module dir.
	fn is_module(&self, name: &str) -> bool {
		let path = name.replace('.', "/");
		self.program.roots.iter().any(|r| r.join(self.local(&path)).is_dir())
			|| CORE.get_dir(path.strip_prefix("core/").unwrap_or(&path)).is_some()
	}

	// Whether root `r` has module `dir`.
	fn on_disk(&self, r: &Path, dir: &str) -> bool {
		// a dir with its own oi.toml is another package, unless it's a package or lib root
		let top = self.named.contains_key(dir) || r != self.program.roots[0] && !dir.contains('/');
		let dir = self.local(dir);
		let (path, file) = (r.join(&dir), r.join(format!("{dir}.oi")));
		path.is_dir() && (top || !path.join("oi.toml").is_file()) || file.is_file() && !self.entry_paths.contains(&file)
	}

	// Whether `module` is in the main package.
	fn main_package(&self, module: &str) -> bool {
		module == "main" || self.program.publics.packages.get(module) == self.program.roots.first()
	}

	// Name the package a given module is in.
	fn package<'a>(&'a self, module: &'a str) -> &'a str {
		if self.main_package(module) {
			&self.own
		} else {
			module.split('.').next().unwrap_or_default()
		}
	}

	// Bind `package`'s dep keys to the packages they name, and then do the same to the deps of those packages.
	fn depend(&mut self, package: &str, dir: &Path, deps: BTreeMap<String, Dep>) -> Result<(), Reported> {
		for (key, dep) in deps {
			let src = dep.source(&key, dir)?;
			let manifest = Manifest::read(&src)?.unwrap_or_default();
			let (name, root) = (manifest.name(&src), src.join(&manifest.root));

			match self.named.insert(name.clone(), root.clone()) {
				Some(prev) if prev != root => {
					let msg = format!("package `{name}` is both {} and {}", prev.display(), root.display());
					return Err(fail(msg));
				}
				Some(_) => {}
				None => self.depend(&name, &src, manifest.deps)?,
			}
			self.deps.entry(package.into()).or_default().insert(key, name);
		}
		Ok(())
	}

	// Get the canonical name of a module.
	fn canon(&self, name: &str, from: &str) -> String {
		let (dir, program) = (name.replace('.', "/"), &self.program);
		let main = self.main_package(from);
		let entry = || main && name != "core" && self.local(&dir) == dir && self.on_disk(&program.roots[0], &dir);

		let (head, owner) = (
			name.split('.').next().unwrap_or_default(),
			from.split('.').next().unwrap_or_default(),
		);

		if head != "core" && program.core_origin.contains(from) {
			return self.canon(&format!("core.{name}"), from);
		}
		if let Some(dep) = self.deps.get(self.package(from)).and_then(|keys| keys.get(head)) {
			return format!("{dep}{}", &name[head.len()..]);
		}

		let sibling = head != "core" && !self.named.contains_key(head);
		match (name.strip_prefix("core."), &self.prefix) {
			(Some("rt"), _) => "rt".into(),
			(Some(x), _) if !program.roots.iter().any(|r| self.on_disk(r, &x.replace('.', "/"))) => x.into(),
			_ if sibling && self.named.get(owner).is_some_and(|root| self.on_disk(root, &dir)) => {
				format!("{owner}.{name}")
			}
			(None, Some(prefix)) if entry() => format!("{prefix}.{name}"),
			_ => name.into(),
		}
	}

	// Rewrite `m.sub` to an import of submodule `sub`.
	fn reach_submodules(&self, e: &mut Spanned<Expr>, scope: &mut Scope, imports: &mut Vec<(String, Span)>) {
		// a quote names its own module by leaf
		let leaf = scope.module.rsplit('.').next().unwrap_or_default();
		let own = (matches!(e.0, Expr::Quote(_)) && !scope.visible.contains_key(leaf)).then(|| leaf.to_string());
		if let Some(leaf) = own.clone() {
			scope.visible.insert(leaf, Visible { module: scope.module.clone(), only: None });
		}

		e.0.for_children(|c| match c {
			Child::List(list) => list.iter_mut().for_each(|e| self.reach_submodules(e, scope, imports)),
			Child::One(e) => self.reach_submodules(e, scope, imports),
		});
		_ = own.map(|leaf| scope.visible.remove(&leaf));

		// make dotted type name reach its module path
		let span = e.1;
		let mut reach = |name: &str| self.reach(name.rsplit_once('.')?.0, span, scope, imports);
		if let Expr::StructLit { name, .. } = &e.0 {
			reach(name);
		}
		for t in e.0.types() {
			t.walk_mut(&mut |t| {
				if let TypeExpr::Name(n) | TypeExpr::Generic(n, _) = t {
					reach(n);
				}
			});
		}

		if let Expr::Field { tuple, field } = &e.0
			&& let Expr::Ident(head) = &tuple.0
			&& self.reach(&format!("{head}.{field}"), span, scope, imports).is_some()
		{
			e.0 = Expr::Ident(format!("{head}.{field}"));
		}
	}

	// Make a dotted path visible when it names a submodule of a visible module.
	fn reach(&self, path: &str, span: Span, scope: &mut Scope, imports: &mut Vec<(String, Span)>) -> Option<()> {
		let (head, field) = path.rsplit_once('.')?;
		self.reach(head, span, scope, imports);
		let Visible { module, only } = scope.visible.get(head)?;
		let vis = self
			.reexported_modules
			.get(&format!("{module}::{field}"))
			.cloned()
			.or_else(|| {
				let module = self.canon(&format!("{module}.{field}"), module);
				(only.is_none() && self.is_module(&module)).then(|| {
					imports.push((module.clone(), span));
					Visible { module, only: None }
				})
			})?;
		scope.visible.insert(path.into(), vis);
		Some(())
	}

	// Load a dir as one module.
	fn load_module(&mut self, name: &str, span: Span) -> Result<(), Reported> {
		if self.loading.iter().any(|m| m == name) {
			let msg = format!("import cycle: {} -> {name}", self.loading.join(" -> "));
			return Err(self.report([err(msg, span, "closes a cycle")]));
		}
		if name == "rt" && !self.loading.last().is_some_and(|m| self.program.core_origin.contains(m)) {
			return Err(self.report([err("`rt` is internal to core", span, "not importable here")]));
		}
		if self.program.modules.iter().any(|m| m.name == name) {
			return Ok(());
		}
		// resolve core's imports from internal files
		let from_core = self.loading.last().is_some_and(|m| self.program.core_origin.contains(m));
		let files = self.module_files(name, from_core)?;
		if files.is_empty() {
			return Err(self.report([err(format!("cannot find module `{name}`"), span, "no such module")]));
		}
		self.load_files(name, files)
	}

	// Find a module's files on disk, falling back to the embedded core tree.
	fn module_files(&mut self, name: &str, from_core: bool) -> Result<Vec<(String, String)>, Reported> {
		// `core.x` skips fs
		let from_core = from_core || name.starts_with("core.");
		let dir = &name.strip_prefix("core.").unwrap_or(name).replace('.', "/");
		let file = format!("{dir}.oi");
		let local = &self.local(dir);

		let roots = &self.program.roots[usize::from(self.prefix.is_some() && local == dir)..];
		let root = roots.iter().find(|r| self.on_disk(r, dir));

		let mut disk = root.filter(|_| !from_core).map_or(vec![], |root| walk_oi(&root.join(local)));
		let root = root.unwrap_or(&roots[0]);
		disk.retain(|path| !self.entry_paths.contains(path));
		disk.sort();

		let candidate = root.join(format!("{local}.oi"));
		let mut files: Vec<(String, String)> = if !disk.is_empty() {
			disk.iter().map(|path| read_src(path)).collect::<Result<_, _>>()?
		} else if !from_core && candidate.is_file() && !self.entry_paths.contains(&candidate) {
			vec![read_src(&candidate)?]
		} else {
			vec![]
		};

		if files.is_empty() {
			files = match (CORE.get_dir(dir), CORE.get_file(&file)) {
				(Some(d), _) => core_files(d),
				(_, Some(f)) => vec![core_file(f)],
				_ => vec![],
			};
			if !files.is_empty() {
				self.program.core_origin.insert(name.to_string());
			}
		} else {
			let head = dir.split('/').next().unwrap();
			let pkg = match self.named.get(head) {
				Some(dep) if head != self.own => dep.clone(),
				_ if self.program.roots.last() == Some(root) => root.join(head),
				_ => root.clone(),
			};
			self.program.publics.packages.insert(name.to_string(), pkg);
		}

		Ok(files)
	}

	// Find raw-stream macros in a module and everything it imports.
	fn prescan_module(&mut self, name: &str, files: &[(String, String)]) {
		if !self.prescanned.insert(name.to_string()) && name != "main" {
			return;
		}

		let from_core = self.program.core_origin.contains(name);
		let mut imports = vec![];
		let interface = self.interface(name);
		let scanned = par_map(
			files,
			|(_, src)| src.len(),
			|(path, src)| {
				interface
					.and_then(|scans| scans.get(path))
					.cloned()
					.unwrap_or_else(|| scan_src(src))
			},
		);

		let mut headers = scanned.iter().filter_map(|(_, held)| held.header.as_deref());
		let disagree = headers.next().is_some_and(|first| headers.any(|h| h != first));
		for ((path, _), ((raw, used), mut held)) in files.iter().zip(scanned) {
			held.module = name.into();
			held.eager |= disagree || name == "main" || from_core;
			self.raw_macros.extend(raw);
			imports.extend(used);
			self.program.held.insert(path.clone(), held);
		}

		for m in imports {
			let m = self.canon(&m, name);
			if !self.prescanned.contains(&m) {
				let inner = self.module_files(&m, from_core).unwrap_or_default();
				self.prescan_module(&m, &inner);
			}
		}
	}

	// Scans of the library package holding `name`.
	fn interface(&mut self, name: &str) -> Option<&HashMap<String, Scanned>> {
		let store = self.pkg_store.as_mut()?;
		let (roots, packages) = (&self.program.roots, &self.program.publics.packages);
		let pkg = packages.get(name).filter(|pkg| **pkg != roots[0])?;
		Some(self.interfaces.entry(pkg.clone()).or_insert_with(|| read_interface(store, pkg)))
	}

	// Parse held files that declare a needed name, closing over what they mention.
	fn fill(&mut self) -> Result<bool, Vec<Diagnostic>> {
		let mut filled = false;
		loop {
			let needed = &self.program.needed;
			let fired: Vec<_> = (self.program.held).extract_if(|_, f| f.fires(needed)).map(|(_, f)| f).collect();
			if fired.is_empty() {
				return Ok(filled);
			}

			for f in fired {
				self.program.needed.extend(f.idents);

				let Some(base) = f.base else { continue };
				let at = self.program.modules.iter().position(|m| m.name == f.module).unwrap();
				let mut m = self.reopen(at);

				let (file, src) = (self.program.map.locate_span(base..base).0, self.program.map.src(base));
				let items = parse_file(file, src, base, &self.raw_macros)?;
				let items = items.into_iter().flat_map(split_group).collect();
				let scope = self.add_file(&mut m, &mut vec![], items).map_err(|d| vec![d])?;
				m.scope.files.push((base..base + self.program.map.src(base).len(), scope));
				self.program.modules[at] = m;
				filled = true;
			}
		}
	}

	// Take a loaded module out to add files, dropping prelude names.
	fn reopen(&mut self, at: usize) -> Module {
		let name = self.program.modules[at].name.clone();
		let mut m = std::mem::replace(&mut self.program.modules[at], Module::new(&name));
		m.scope.env.retain(|k, v| v.strip_prefix("core::") != Some(k));
		m
	}

	// Land an importing call's output where the call stood, then load its imports.
	fn land(&mut self, Landing { module: at, item, mut body }: Landing) -> Result<(), Reported> {
		let mut m = self.reopen(at);

		let mut rest = m.items.split_off(item);
		let (call, span) = rest.remove(0);
		let file = m.scope.files.iter().position(|(range, _)| range.contains(&span.start)).unwrap();

		// block comp
		if !matches!(call, Expr::Comp(_) | Expr::MacroCall { .. }) {
			let (mut imports, own) = (vec![], &mut m.scope.files[file].1.files);
			own.retain(|(range, _)| !span.into_range().contains(&range.start));
			self.block_uses(&m.name, &mut imports, Child::List(&mut body), own)
				.map_err(|d| self.report([d]))?;
			m.items.extend(body.into_iter().chain(rest));
			return self.seal(at, m, imports);
		}
		m.scope.visible = std::mem::take(&mut m.scope.files[file].1.visible);

		let mut imports = vec![];
		let body = body.into_iter().flat_map(split_group).collect();
		let scope = self.add_file(&mut m, &mut imports, body).map_err(|d| self.report([d]))?;
		m.items.append(&mut rest);

		let (_, own) = &mut m.scope.files[file];
		own.env.extend(scope.env);
		own.visible = scope.visible;
		own.withs.extend(scope.withs);
		own.files.extend(scope.files);

		self.seal(at, m, imports)
	}

	// Collapse `pub use` chains to their final targets, then point every binding at them.
	fn resolve_reexports(&mut self) {
		let resolved: HashMap<_, _> = self
			.program
			.reexports
			.keys()
			.map(|alias| {
				let mut target = &self.program.reexports[alias];
				while let Some(next) = self.program.reexports.get(target) {
					target = next;
				}
				(alias.clone(), target.clone())
			})
			.collect();
		for (_, s) in self.program.modules.iter_mut().flat_map(|m| &mut m.scope.files) {
			for target in s.env.values_mut() {
				if let Some(t) = resolved.get(target) {
					*target = t.clone();
				}
			}
		}
		self.program.reexports = resolved;
	}

	// Every module implicitly uses core.
	fn seed_prelude(&mut self) {
		let core_pub: Vec<&String> = self.program.publics.vis.keys().filter(|q| q.starts_with("core::")).collect();
		for m in self.program.modules.iter_mut().filter(|m| m.name != "core") {
			let core = Visible { module: "core".into(), only: None };
			m.scope.visible.entry("core".into()).or_insert(core);
			for q in &core_pub {
				m.scope
					.env
					.entry(q.strip_prefix("core::").unwrap().to_string())
					.or_insert_with(|| (*q).clone());
			}
		}

		// fns and vars, which an annotation's lookup skips
		let values: Arc<FxHashSet<_>> = Arc::new(
			(self.program.modules.iter().flat_map(|m| &m.items))
				.filter_map(|(item, _)| match item {
					Expr::Fn(Func { name, .. }) | Expr::Bind { mutable: true, name, .. } => Some(name),
					Expr::Bind { name, value: Some(value), .. } if matches!(value.0, Expr::Foreign) => Some(name),
					_ => None,
				})
				.cloned()
				.collect(),
		);

		// files see their module's names under their own imports
		for m in &mut self.program.modules {
			let module_env = Arc::new(m.scope.env.clone());
			m.scope.values = values.clone();
			for (_, f) in &mut m.scope.files {
				f.module_env = module_env.clone();
				f.values = values.clone();
			}
		}

		// `with use` globs public names in under the file's own names.
		let (publics, reexports) = (&self.program.publics, &self.program.reexports);
		for (_, f) in self.program.modules.iter_mut().flat_map(|m| &mut m.scope.files) {
			let mut globs = HashMap::new();

			for (alias, vis) in f.withs.iter().filter_map(|w| Some((w, f.visible.get(w)?))) {
				let module = format!("{}::", vis.module);

				for key in publics.vis.keys().chain(reexports.keys()) {
					let target = reexports.get(key).unwrap_or(key);
					let remote = key.strip_prefix(&module);
					let listed = vis.only.iter().flatten().filter(|(_, to)| Some(to.as_str()) == remote);
					let whole = remote.filter(|_| vis.only.is_none());

					for bare in listed.map(|(local, _)| local.as_str()).chain(whole) {
						if !f.env.contains_key(bare)
							&& (f.module_env.get(bare)).is_none_or(|q| q.strip_prefix("core::") == Some(bare))
							&& publics.is_visible(target, &f.module)
							&& let Some((prev, by)) = globs.insert(bare, (target, alias))
							&& prev != target
						{
							f.clashes.insert(bare.into(), format!("both `{by}` and `{alias}` supply it"));
						}
					}
				}
			}

			let globs = globs.into_iter().filter(|(bare, _)| !f.clashes.contains_key(*bare));
			f.env.extend(globs.map(|(bare, (target, _))| (bare.into(), target.clone())));
			f.widen();
		}
	}

	// Re-key claims on imported types to their owning module, once the prelude is seeded.
	fn resolve_claims(&mut self) {
		let aliases: HashMap<_, _> = (self.program.items())
			.filter_map(|(scope, (item, _))| {
				let (name, _, (Expr::Ident(to), _)) = const_fill(item)? else {
					return None;
				};
				Some((name.clone(), scope.lookup(to).unwrap_or(to).clone()))
			})
			.collect();
		for m in &mut self.program.modules {
			for item in &mut m.items {
				if let Some(typ) = m.scope.key_claim(item) {
					for _ in 0..aliases.len() {
						let Some(to) = aliases.get(typ.as_str()) else { break };
						typ.clone_from(to);
					}
				}
			}
		}
	}
}

impl Program {
	// Parse the held files `needed` now reaches.
	pub(crate) fn fill(&mut self) -> Result<bool, Diagnostic> {
		let mut loader = Loader {
			program: std::mem::take(self),
			..Loader::default()
		};
		let filled = loader.fill().map_err(|mut ds| ds.swap_remove(0));
		if let Ok(true) = filled {
			loader.seed_prelude();
			loader.resolve_claims();
		}
		*self = loader.program;
		filled
	}

	// Ensure selected names are public within their module, once macros have expanded.
	pub(crate) fn check_selected(
		&self,
		selected: &[(String, String, String, Span)],
		is_macro: impl Fn(&str) -> bool,
	) -> Result<(), Diagnostic> {
		for (module, name, from, span) in selected {
			let m = self.modules.iter().find(|m| &m.name == module).unwrap();
			let is_def = |q: &str| {
				self.consts.contains_key(q)
					|| is_macro(q)
					|| self.items().any(|(_, i)| {
						let i = &Expr::peel_meta(i).2.0;
						i.def_name() == Some(q) || matches!(i, Expr::Bind { name, .. } if name == q)
					})
			};
			let qualified = format!("{module}::{name}");
			let found = (m.scope.env.get(name).or_else(|| m.scope.env.get(&format!("{name}!"))))
				.or_else(|| self.reexports.get(&qualified))
				.or_else(|| is_def(&qualified).then_some(&qualified));
			let (msg, label) = match found {
				None => (format!("module `{module}` has no `{name}`"), "no such name"),
				Some(q) if !is_def(q) => (
					format!("`{name}` cannot be imported"),
					"only fns and types can be imported for now",
				),
				Some(q) if !self.publics.is_visible(q, from) => {
					(format!("`{name}` is private to module `{module}`"), "not public")
				}
				_ => continue,
			};
			return Err(shadow_note(err(msg, *span, label), module, &self.publics));
		}
		Ok(())
	}
}

/// The Oi home dir.
pub fn home() -> PathBuf {
	std::env::var_os("OI_HOME")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".oi"))
}

// Entry files.
pub type Entry = Vec<(String, String)>;

// Load the whole program from the entry's files, with `root` anchoring module lookups.
pub fn load(entry: Entry, root: &Path, tests: bool) -> Result<Program, Reported> {
	Ok(open(entry, root, tests)?.program)
}

// Load the entry's files into a loader a repl can keep adding lines to.
pub fn open(entry: Entry, root: &Path, tests: bool) -> Result<Loader, Reported> {
	let deps = std::env::var_os("OI_PATH").unwrap_or_default();
	let deps = std::env::split_paths(&deps).filter(|p| !p.as_os_str().is_empty());
	let program = Program {
		roots: std::iter::once(root.to_path_buf())
			.chain(deps)
			.chain(std::iter::once(home().join("lib")))
			.collect(),
		core_origin: HashSet::from(["core".to_string()]),
		..Program::default()
	};

	let mut loader = Loader {
		program,
		entry_paths: entry
			.iter()
			.map(|(n, _)| root.join(Path::new(n).file_name().unwrap_or_default()))
			.flat_map(|path| [path.canonicalize().unwrap_or_default(), path])
			.collect(),
		pkg_store: cache::Store::open(root, "pkg").inspect(cache::Store::sweep),
		..Loader::default()
	};

	let full = root.canonicalize().unwrap_or_default();
	let found = Manifest::find(root)?;
	let explicit = found.is_some();
	let (pkg, manifest) = found.unwrap_or_else(|| (full.clone(), Manifest::default()));
	let (name, dir) = (manifest.name(&pkg), pkg.join(manifest.root));

	if explicit && name == "core" {
		let msg = format!(
			"{}: package can't be named `core`, set `name` in oi.toml",
			pkg.display()
		);
		return Err(fail(msg));
	}

	// reserve core and its modules
	if !matches!(name.as_str(), "" | "core") && !name.contains('.') && CORE.get_dir(&name).is_none() {
		let same = |r: &&PathBuf| installed(&r.join(&name)).ok() == fs::canonicalize(&dir).ok();
		let clash = loader.program.roots.iter().find(|r| loader.on_disk(r, &name) && !same(r));

		// dir with no manifest
		if explicit || clash.is_none() {
			loader.clashes.extend(clash.map(|root| (name.clone(), root.clone())));
			let rel = full.strip_prefix(&dir).ok();
			loader.prefix = rel.map(|rel| rel.iter().fold(name.clone(), |key, dir| format!("{key}.{}", dir.display())));
			loader.own.clone_from(&name);
			loader.named.insert(name, dir);
		}
	}

	let shadowed = manifest.deps.keys().filter(|key| loader.on_disk(root, key));
	let shadowed: Vec<_> = shadowed.map(|key| (key.clone(), root.into())).collect();
	loader.clashes.extend(shadowed);
	loader.depend(&loader.own.clone(), &pkg, manifest.deps)?;

	// import core implicitly
	let mut core = core_files(&CORE);
	core.retain(|(name, _)| tests || name != "core/test.oi");
	loader.load_files("core", core)?;
	role::fill(&loader.program);

	let os = (Expr::Atom(std::env::consts::OS.into()), Span::from(0..0));
	loader.program.consts.insert("core::BUILD_OS".into(), os);
	loader.program.publics.vis.insert("core::BUILD_OS".into(), Vis::Pub);
	loader.program.publics.packages.insert(String::new(), root.to_path_buf());
	loader.load_files("main", entry)?;
	settle(&mut loader)?;
	Ok(loader)
}

// Fill, resolve, and land importing macro calls until nothing more lands.
fn settle(loader: &mut Loader) -> Result<(), Reported> {
	for depth in 0.. {
		loader.fill().map_err(|ds| loader.report(ds))?;
		loader.resolve_reexports();
		loader.seed_prelude();
		loader.resolve_claims();

		let landings = crate::compiler::imports(&mut loader.program, depth).map_err(|d| loader.report([d]))?;
		if landings.is_empty() {
			break;
		}

		// last first, so the calls before keep their place
		landings.into_iter().rev().try_for_each(|landing| loader.land(landing))?;
	}

	Ok(())
}

impl Loader {
	// Load a repl line into main under the earlier lines' imports, keeping only its definitions.
	pub fn line(&mut self, src: String) -> Result<Program, Reported> {
		let at = self.program.modules.iter().position(|m| m.name == "main").unwrap();
		let scope = &mut self.program.modules[at].scope;
		let file = format!("<repl:{}>", scope.files.len() + 1);
		let prev = scope.files.last().map(|(_, s)| s.clone()).unwrap_or_default();
		scope.visible = prev.visible;
		self.load_files("main", vec![(file, src)])?;

		let (_, scope) = self.program.modules[at].scope.files.last_mut().unwrap();
		scope.withs.extend(prev.withs);
		scope.env = prev.env.into_iter().chain(std::mem::take(&mut scope.env)).collect();
		settle(self)?;

		let program = self.program.clone();
		self.program.modules[at].items.retain(|(e, _)| match e {
			Expr::Bind { mutable, .. } => !mutable,
			Expr::Claim(_) | Expr::MacroDef(_) => true,
			_ => e.def_name().is_some(),
		});

		Ok(program)
	}
}
