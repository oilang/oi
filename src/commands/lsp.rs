use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chumsky::span::SimpleSpan;
use logos::Logos;
use lsp_server::{Connection, ErrorCode, Message, Notification, Response};
use oi::Reported;
use oi::ast::{Access, Expr, Param, Spanned, TypeExpr, bound_names};
use oi::driver::fail;
use oi::lexer::{Token, lex_at};
use oi::loader::{Program, Scope, load, parse_file, scan};
use serde_json::{Value, json};

use super::repl::definition;
use super::run::root;

/// A name's hover text reported by a check.
#[derive(serde::Deserialize)]
struct Hover {
	at: usize,
	name: String,
	text: String,
}

const LEGEND: [&str; 18] = [
	"comment",
	"keyword",
	"string",
	"number",
	"operator",
	"enumMember",
	"decorator",
	"parameter",
	"macro",
	"function",
	"variable",
	"property",
	"method",
	"type",
	"struct",
	"enum",
	"interface",
	"namespace",
];

const MODIFIERS: [&str; 4] = ["declaration", "readonly", "mutable", "comptime"];
const DECLARATION: u32 = 1;
const READONLY: u32 = 2;
const MUTABLE: u32 = 4;
const COMPTIME: u32 = 8;

/// A legend type name and its modifier bits.
type Style = (&'static str, u32);
type Table = HashMap<String, Style>;

/// Serve the language server over stdio.
pub fn serve() -> Result<(), Reported> {
	run().map_err(|e| fail(format!("lsp: {e}")))
}

fn run() -> Result<(), Box<dyn Error + Sync + Send>> {
	let (conn, io) = Connection::stdio();
	conn.initialize(json!({
		"textDocumentSync": { "openClose": true, "change": 1, "save": true },
		"semanticTokensProvider": { "legend": { "tokenTypes": LEGEND, "tokenModifiers": MODIFIERS }, "full": true },
		"documentSymbolProvider": true,
		"hoverProvider": true,
		"definitionProvider": true,
	}))?;

	let docs = Arc::new(Mutex::new(HashMap::<PathBuf, String>::new()));
	let hovers = Arc::new(Mutex::new(HashMap::<PathBuf, Vec<Hover>>::new()));
	let (checks, requests) = mpsc::channel::<PathBuf>();
	let (sender, unsaved, checked) = (conn.sender.clone(), docs.clone(), hovers.clone());
	let checker = std::thread::spawn(move || {
		let (mut queue, mut published) = (vec![], HashMap::new());
		while let Some(entry) = queue.pop().or_else(|| requests.recv().ok()) {
			// collect requests until edits pause
			let pause = Duration::from_millis(400);
			queue.extend(std::iter::from_fn(|| requests.recv_timeout(pause).ok()));
			queue.retain(|queued| *queued != entry);

			let overlay = serde_json::to_string(&*unsaved.lock().unwrap()).unwrap_or_default();
			let mut oi = |args: &[&str]| output(args, &entry, &overlay, &requests, &mut queue);
			let Some(mut stderr) = oi(&["check", &entry.to_string_lossy()]) else {
				continue;
			};

			// give strays a hint and a check of their module
			let strays = strays(&entry, &stderr, &unsaved.lock().unwrap());
			for file in strays.keys() {
				let hint = json!({ "file": file, "severity": 3, "message": "not reached from main.oi" });
				stderr += &format!("{hint}\n");
			}
			let uses: HashSet<_> = strays.values().collect();
			let more: Option<String> = uses.iter().map(|source| oi(&["exec", "--check", source])).collect();
			let Some(more) = more else {
				continue;
			};

			let stderr = stderr + &more;
			let hovers = |line| serde_json::from_str::<Value>(line).ok()?["hovers"].as_object().cloned();
			for (file, found) in stderr.lines().filter_map(hovers).flatten() {
				let path = entry.with_file_name(file).components().collect();
				let found = serde_json::from_value(found).unwrap_or_default();
				checked.lock().unwrap().insert(path, found);
			}
			for msg in check(&entry, &stderr, &mut published) {
				sender.send(msg).ok();
			}
		}
	});

	for msg in &conn.receiver {
		let mut docs = docs.lock().unwrap();
		match msg {
			Message::Request(req) => {
				if conn.handle_shutdown(&req)? {
					break;
				}

				let file = req.params["textDocument"]["uri"].as_str().and_then(file_path);
				let src = file.as_ref().and_then(|file| docs.get(file)).map_or("", String::as_str);
				let resp = match req.method.as_str() {
					"textDocument/semanticTokens/full" => {
						let program = file.as_ref().and_then(|file| load_around(&docs, file));
						let path = file.as_deref().and_then(Path::to_str).unwrap_or_default();
						Response::new_ok(req.id, json!({ "data": highlight(src, program.as_ref(), path) }))
					}
					"textDocument/documentSymbol" => Response::new_ok(req.id, symbols(src)),
					"textDocument/hover" => {
						let (index, at) = (hovers.lock().unwrap(), cursor(src, &req.params));
						let mut found = file.and_then(|file| index.get(&file)).into_iter().flatten();
						let found = found.find(|hover| {
							let end = hover.at + hover.name.len();
							(hover.at..=end).contains(&at) && src.get(hover.at..end) == Some(&hover.name)
						});

						let def = || def_at(&docs, &req.params).map(|(program, span)| program.map.header(span));
						let found = found.map(|hover| hover.text.clone()).or_else(def);
						let hover = |text| json!({ "contents": { "kind": "markdown", "value": format!("```oi\n{text}\n```") } });
						Response::new_ok(req.id, found.map(hover))
					}
					"textDocument/definition" => {
						let found = def_at(&docs, &req.params).and_then(|(program, span)| {
							let (file, ..) = program.map.locate_span(span.into_range());
							let at = |offset| position(program.map.before(offset));
							let range = json!({ "start": at(span.start), "end": at(span.end) });
							// embedded core has no file
							file.starts_with('/')
								.then_some(json!({ "uri": file_uri(file), "range": range }))
						});
						Response::new_ok(req.id, found)
					}
					_ => Response::new_err(req.id, ErrorCode::MethodNotFound as i32, req.method),
				};
				conn.sender.send(resp.into())?;
			}

			Message::Notification(note) => {
				let doc = &note.params["textDocument"];
				let Some(file) = doc["uri"].as_str().and_then(file_path) else {
					continue;
				};

				let text = match note.method.as_str() {
					"textDocument/didOpen" => doc["text"].as_str(),
					// full sync, so the last change is the whole document
					"textDocument/didChange" => note.params["contentChanges"]
						.as_array()
						.and_then(|changes| changes.last()?["text"].as_str()),
					"textDocument/didClose" => {
						docs.remove(&file);
						None
					}
					_ => None,
				};

				let rust = file.extension().is_some_and(|ext| ext == "rs");
				if let Some(text) = text {
					docs.insert(file.clone(), if rust { embedded(text) } else { text.into() });
				}

				if !rust && (text.is_some() || note.method == "textDocument/didSave") {
					checks.send(entry(&file))?;
				}
			}

			Message::Response(_) => {}
		}
	}

	drop(checks);
	checker.join().ok();

	drop(conn);
	io.join()?;

	Ok(())
}

/// Classify a token as a name in `LEGEND`.
fn kind(tok: Token, text: &str, prev: Option<Token>) -> Option<&'static str> {
	use Token::*;
	let name = match tok {
		Ident(_) if prev == Some(At) => "decorator",
		Ident(_) if text.ends_with('!') => "macro",
		Error(_) | Ident(_) | LParen | RParen | LBrace | RBrace | LBracket | RBracket | Dot | Colon | Comma
		| Backtick | Semicolon => return None,
		BlockComment | Comment | Doc(_) => "comment",
		Int(_) | Float(_) => "number",
		String(_) | RawString(_) | PathString(_) | Rune(_) => "string",
		Bool(_) | Atom(_) => "enumMember",
		At => "decorator",
		Dollar => "parameter",
		_ if text.starts_with(char::is_alphabetic) => "keyword",
		_ => "operator",
	};
	Some(name)
}

/// Lex `src` into semantic tokens, one per line a lexeme spans.
fn highlight(src: &str, program: Option<&Program>, path: &str) -> Vec<u32> {
	let utf16 = |text: &str| text.encode_utf16().count() as u32;
	let (mut data, mut last, mut prev) = (vec![], 0, None);
	let names = Names::new(src, program, path);

	let (mut toks, mut comments) = (vec![], comment_code(src).into_iter().peekable());
	for (tok, span) in Token::lexer(src).spanned() {
		let (tok, mut from) = (tok.ok(), span.start);
		let code: Vec<_> = match tok {
			Some(Token::String(_)) => {
				let code = lex_at(&src[span.clone()], from).into_iter();
				code.filter(|(_, at)| src.as_bytes()[at.start] != b'{').collect()
			}
			_ => std::iter::from_fn(|| comments.next_if(|(_, at)| at.start < span.end)).collect(),
		};
		for (inner, at) in code.into_iter().filter(|(_, at)| at.into_range().len() < span.len()) {
			toks.extend([(tok, from..at.start), (Some(inner), at.into_range())]);
			from = at.end;
		}

		if tok == Some(Token::Not)
			&& let Some((Some(Token::Ident(_)), name)) = toks.last_mut()
			&& name.end == from
		{
			name.end = span.end;
			continue;
		}

		toks.push((tok, from..span.end));
	}

	for (at, (tok, span)) in toks.iter().enumerate() {
		let plain = tok.and_then(|tok| kind(tok, &src[span.clone()], prev)).map(|name| (name, 0));
		if let Some((name, mods)) = plain.or_else(|| names.style(src, &toks, at))
			&& let Some(ty) = LEGEND.iter().position(|legend| *legend == name)
		{
			let comptime = names.comps.iter().any(|comp| comp.contains(&span.start));
			let mods = mods | if comptime { COMPTIME } else { 0 };
			let mut start = span.start;

			for line in src[span.clone()].split('\n') {
				if !line.trim().is_empty() {
					let gap = &src[last..start];
					let column = gap.rsplit('\n').next().unwrap_or_default();

					data.extend([
						gap.matches('\n').count() as u32,
						utf16(column),
						utf16(line),
						ty as u32,
						mods,
					]);

					last = start;
				}

				start += line.len() + 1;
			}
		}

		prev = *tok;
	}

	data
}

/// Styles of a buffer's names, from its parse and the program around it.
struct Names<'a> {
	tables: Vec<(Range<usize>, Table)>,
	comps: Vec<Range<usize>>,
	members: Table,
	scope: Option<&'a Scope>,
}

/// Name the definition `def` binds, with its style.
fn defined(def: &Expr) -> Option<(String, Style)> {
	let (name, style) = match def {
		Expr::Bind { name, mutable, .. } => (name, ("variable", if *mutable { MUTABLE } else { READONLY })),
		Expr::Fn(func) => (&func.name, ("function", 0)),
		Expr::StructDef(def) => (&def.name, ("struct", 0)),
		Expr::EnumDef(def) => (&def.name, ("enum", 0)),
		Expr::TraitDef(def) => (&def.name, ("interface", 0)),
		Expr::TypeAlias { name, .. } => (name, ("type", 0)),
		_ => return None,
	};
	Some((name.clone(), style))
}

/// Record the names an expr introduces into `table`, and the span it runs at comptime into `comps`.
fn introduce(expr: &mut Expr, table: &mut Table, comps: &mut Vec<Range<usize>>) {
	for ty in expr.types() {
		ty.walk_mut(&mut |ty| {
			if let TypeExpr::Name(name) | TypeExpr::Generic(name, _) = ty {
				table.entry(name.clone()).or_insert(("type", 0));
			}
		});
	}
	table.extend(defined(expr));

	let style = |kind, mutable| (kind, if mutable { MUTABLE } else { 0 });
	let param = |param: &Param| {
		let mutable = param.mutable || param.access == Access::Mut;
		(param.name.clone(), style("parameter", mutable))
	};

	let bound = |pat: &Spanned<Expr>, mutable| {
		let mut names = HashSet::from_iter(bound_names(pat));
		// slotless
		if let Expr::Quote(_) | Expr::ArgMod(..) = pat.0 {
			pat.0.idents(&mut names);
		}
		names.into_iter().map(move |name| (name, style("variable", mutable)))
	};

	match expr {
		Expr::Fn(func) | Expr::MacroDef(func) => {
			table.extend(func.type_params.iter().map(|ty| (ty.name.clone(), ("type", 0))));
			table.extend(func.params.iter().map(param));
		}
		Expr::AnonFn { params, .. } => table.extend(params.iter().map(param)),
		Expr::StructDef(def) => table.extend(def.fields.iter().map(|field| (field.name.clone(), ("property", 0)))),
		Expr::PatBind { pat, mutable: Some(mutable), .. } => table.extend(bound(pat, *mutable)),
		Expr::Gen { pat, .. } => table.extend(bound(pat, false)),
		Expr::Match { arms, .. } => {
			let pats = arms.iter().flat_map(|arm| arm.patterns.iter().map(|pat| (pat, arm.mutable)));
			table.extend(pats.flat_map(|(pat, mutable)| bound(pat, mutable)));
		}
		// control forms only run headers at comptime
		Expr::Comp(inner) => comps.push(match &inner.0 {
			Expr::If { then: body, .. } | Expr::Loop { body, .. } if let Some(first) = body.first() => {
				inner.1.start..first.1.start
			}
			_ => inner.1.into_range(),
		}),
		_ => {}
	}
}

impl<'a> Names<'a> {
	/// Parse `src` and read its names, only the program's on a parse error.
	fn new(src: &str, program: Option<&'a Program>, path: &str) -> Self {
		let mut parsed = parse_file("", src, 0, &HashSet::new()).unwrap_or_default();
		let top = |item| defined(&Expr::peel_meta(item).2.0);
		let members = program.into_iter().flat_map(Program::items);
		let members = members.filter_map(|(_, item)| top(item)).collect();
		let own: Table = parsed.iter().filter_map(top).collect();

		let (mut tables, mut comps) = (vec![], vec![]);
		for (expr, span) in &mut parsed {
			let mut table = HashMap::new();
			expr.walk(&mut |expr| introduce(expr, &mut table, &mut comps));
			table.retain(|name, (kind, _)| *kind != "type" || !own.contains_key(name));
			tables.push((span.into_range(), table));
		}
		tables.push((0..src.len(), own));

		let scope = program.and_then(|program| file_scope(program, path));
		Names { tables, comps, members, scope }
	}

	/// Style the identifier at `toks[at]` from its context.
	fn style(&self, src: &str, toks: &[(Option<Token>, Range<usize>)], at: usize) -> Option<Style> {
		let (Some(Token::Ident(_)), span) = &toks[at] else {
			return None;
		};

		let mut start = at;
		while let [.., (Some(Token::Ident(_)), _), (Some(Token::Dot), _)] = &toks[..start] {
			start -= 2;
		}

		let path = &src[toks[start].1.start..span.end];
		let next = toks.get(at + 1).and_then(|(tok, _)| *tok);
		let call = next == Some(Token::LParen);
		let global = || {
			let module = self.scope?.visible.contains_key(path).then_some(("namespace", 0));
			module.or_else(|| self.members.get(&self.scope?.qualify_name(path)).copied())
		};
		if let [.., (Some(Token::Dot), _)] = &toks[..at] {
			let member = (if call { "method" } else { "property" }, 0);
			return Some((start < at).then(global).flatten().unwrap_or(member));
		}

		let mut tables = self.tables.iter().filter(|(range, _)| range.contains(&span.start));
		let local = tables.find_map(|(_, table)| table.get(path).copied());
		let (kind, mods) = local.or_else(global).or(call.then_some(("function", 0)))?;
		let declared = matches!(next, Some(Token::Colon | Token::DoubleColon | Token::Bind | Token::In));
		Some((kind, mods | if declared { DECLARATION } else { 0 }))
	}
}

/// Lex the code in comments, backticked spans and lines inside ``` fences.
fn comment_code(src: &str) -> Vec<(Token, SimpleSpan)> {
	let (mut code, mut fenced) = (vec![], false);
	for (tok, span) in Token::lexer(src).spanned() {
		let comment = matches!(tok, Ok(Token::Comment | Token::Doc(_) | Token::BlockComment));
		fenced &= comment;

		let mut start = span.start;
		for (row, line) in src[span].split('\n').enumerate().filter(|_| comment) {
			// the first line leads with `#`, `##` or `#{`
			let body = line.trim_start_matches(|ch| row == 0 && "#{".contains(ch));
			let at = start + line.len() - body.len();

			if body.trim_start().starts_with("```") {
				fenced = !fenced;
			} else if fenced {
				code.extend(lex_at(body, at));
			} else {
				// an unpaired backtick is prose
				let ticks: Vec<_> = body.match_indices('`').map(|(idx, _)| idx + 1).collect();
				for [open, close] in ticks.as_chunks().0 {
					code.extend(lex_at(&body[*open..close - 1], at + open));
				}
			}

			start += line.len() + 1;
		}
	}
	code
}

/// Blank all but the bodies of `oi! { .. }` calls, keeping every position.
fn embedded(src: &str) -> String {
	let blank = |text: &str| text.replace(|ch| ch != '\n', " ");
	let (mut out, mut rest) = (String::new(), src);
	while let Some(at) = rest.find("oi! {") {
		let (call, body) = rest.split_at(at + 4);
		let mut depth = 0;
		let end = Token::lexer(body).spanned().find_map(|(tok, span)| {
			depth += match tok {
				Ok(Token::LBrace) => 1,
				Ok(Token::RBrace) => -1,
				_ => 0,
			};
			(depth == 0).then_some(span.end)
		});

		let (code, after) = body.split_at(end.unwrap_or(body.len()));
		out += &blank(call);
		out += code;
		rest = after;
	}
	out + &blank(rest)
}

/// List top-level declarations as document symbols.
fn symbols(src: &str) -> Vec<Value> {
	let (toks, mut found) = (lex_at(src, 0), vec![]);
	for (name, decl) in scan(&toks).decls {
		// lsp SymbolKind
		let kind = match toks.get(decl.end) {
			Some((Token::Fn, _)) => 12,
			Some((Token::Struct, _)) => 23,
			Some((Token::Enum, _)) => 10,
			Some((Token::Trait, _)) => 11,
			_ => 14,
		};
		let span = toks[decl.start].1;
		let range = json!({ "start": position(&src[..span.start]), "end": position(&src[..span.end]) });
		found.push(json!({ "name": name, "kind": kind, "range": range, "selectionRange": range }));
	}
	found
}

/// Find the LSP position at the end of `before`.
fn position(before: &str) -> Value {
	let column = before.rsplit('\n').next().unwrap_or_default();
	json!({ "line": before.matches('\n').count(), "character": column.encode_utf16().count() })
}

/// Load the program around the request's file and find the definition of the dotted name under its cursor.
fn def_at(docs: &HashMap<PathBuf, String>, params: &Value) -> Option<(Program, SimpleSpan)> {
	let file = file_path(params["textDocument"]["uri"].as_str()?)?;
	let src = docs.get(&file)?;
	let (mut toks, at) = (lex_at(src, 0), cursor(src, params));
	toks.extend(comment_code(src));
	toks.sort_by_key(|(_, span)| span.start);

	let end = toks
		.iter()
		.position(|(tok, span)| matches!(tok, Token::Ident(_)) && (span.start..=span.end).contains(&at))?;
	let mut start = end;
	while let [.., (Token::Ident(_), _), (Token::Dot, _)] = &toks[..start] {
		start -= 2;
	}

	let program = load_around(docs, &file)?;
	let (path, word) = (file.to_str()?, &src[toks[start].1.start..toks[end].1.end]);

	// module items are named under their module
	let own = file_scope(&program, path).and_then(|scope| definition(&program, &format!("{}.{word}", scope.module)));
	let span = own.or_else(|| definition(&program, word))?;
	Some((program, span))
}

/// Load the program around `file`, reading its entry from the open buffer.
fn load_around(docs: &HashMap<PathBuf, String>, file: &Path) -> Option<Program> {
	// `load` reads modules from disk, so only the entry can be an open buffer
	let main = entry(file);
	let text = docs.get(&main).cloned().or_else(|| std::fs::read_to_string(&main).ok())?;
	let sources = vec![(main.display().to_string(), text)];

	// a panic would kill the server
	std::panic::catch_unwind(|| load(sources, root(&main), false)).ok()?.ok()
}

/// Find the scope of the file at `path`.
fn file_scope<'a>(program: &'a Program, path: &str) -> Option<&'a Scope> {
	let in_file = |span: &SimpleSpan| program.map.locate_span(span.into_range()).0 == path;
	program.items().find_map(|(scope, (_, span))| in_file(span).then_some(scope))
}

/// Find the byte offset of the request's cursor in `src`.
fn cursor(src: &str, params: &Value) -> usize {
	let [row, column] = ["line", "character"].map(|key| params["position"][key].as_u64().unwrap_or_default() as usize);
	let line = src.split_inclusive('\n').take(row).map(str::len).sum::<usize>();
	let before: String = char::decode_utf16(src[line..].encode_utf16().take(column)).flatten().collect();
	line + before.len()
}

/// Find the program a given file belongs to.
/// Either the nearest `main.oi` above it or the file itself.
fn entry(file: &Path) -> PathBuf {
	let mut mains = file.ancestors().skip(1).map(|dir| dir.join("main.oi"));
	mains.find(|main| main.exists()).unwrap_or_else(|| file.into())
}

/// Percent-decode a `file://` URI into its path.
fn file_path(uri: &str) -> Option<PathBuf> {
	let mut parts = uri.strip_prefix("file://")?.split('%');
	let mut bytes = parts.next()?.as_bytes().to_vec();
	for part in parts {
		bytes.push(u8::from_str_radix(part.get(..2)?, 16).ok()?);
		bytes.extend(&part.as_bytes()[2..]);
	}
	String::from_utf8(bytes).ok().map(PathBuf::from)
}

/// Percent-encode a path into a `file://` URI.
fn file_uri(path: &str) -> String {
	let encode = |byte: u8| match byte {
		_ if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) => char::from(byte).to_string(),
		_ => format!("%{byte:02X}"),
	};
	format!("file://{}", path.bytes().map(encode).collect::<String>())
}

/// Map open files of `entry`'s program that its check never loaded to the `use` that loads each.
fn strays(entry: &Path, stderr: &str, open: &HashMap<PathBuf, String>) -> HashMap<PathBuf, String> {
	let files = |line| serde_json::from_str::<Value>(line).ok()?["files"].as_array().cloned();
	let loaded = stderr.lines().find_map(files);
	let stray = |file: &&PathBuf| loaded.as_ref().is_some_and(|loaded| !loaded.contains(&json!(file)));
	let module_use = |file: &PathBuf| {
		let rel = file.strip_prefix(entry.parent()?).ok()?.with_extension("");
		let module = rel.parent().filter(|sub| *sub != Path::new("")).unwrap_or(&rel);
		let source = format!("use {}", module.display()).replace('/', ".");
		(self::entry(file) == entry).then_some((file.clone(), source))
	};
	open.keys().filter(stray).filter_map(module_use).collect()
}

/// Run `oi` with `args` from `entry`'s dir in a child process, returning its stderr.
/// Gives up on a newer request for `entry`, shutdown, or `OI_CHECK_TIMEOUT` seconds (20).
fn output(
	args: &[&str],
	entry: &Path,
	overlay: &str,
	requests: &Receiver<PathBuf>,
	queue: &mut Vec<PathBuf>,
) -> Option<String> {
	let dir = entry.ancestors().find(|dir| dir.is_dir())?;
	let mut cmd = Command::new(std::env::current_exe().ok()?);
	cmd.current_dir(dir).args(["--error-format", "json", "--overlay"]);
	cmd.args(args).stdin(Stdio::piped());
	let mut child = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).spawn().ok()?;
	let pipe = child.stderr.take()?;
	let reader = std::thread::spawn(move || std::io::read_to_string(pipe));
	child.stdin.take()?.write_all(overlay.as_bytes()).ok();

	let limit = std::env::var("OI_CHECK_TIMEOUT").ok().and_then(|secs| secs.parse().ok());
	let limit = Duration::from_secs(limit.unwrap_or(20));
	let started = Instant::now();
	while child.try_wait().ok()?.is_none() {
		let next = requests.recv_timeout(Duration::from_millis(50));
		let stop = match &next {
			Ok(next) => next == entry,
			Err(RecvTimeoutError::Timeout) => started.elapsed() > limit,
			Err(RecvTimeoutError::Disconnected) => {
				queue.clear();
				true
			}
		};
		queue.extend(next);
		if stop {
			child.kill().and_then(|_| child.wait()).ok();
			let hung = json!({ "file": entry.file_name()?.to_str()?, "severity": 2, "message": "check timed out" });
			return (started.elapsed() > limit).then(|| format!("{hung}\n"));
		}
	}
	reader.join().ok()?.ok()
}

/// Publish a check's diagnostics for every file `entry` reported now or last time.
fn check(entry: &Path, stderr: &str, published: &mut HashMap<PathBuf, Vec<String>>) -> Vec<Message> {
	let stale = published.remove(entry).unwrap_or_default();
	let mut files: HashMap<_, Vec<_>> = stale.into_iter().map(|uri| (uri, vec![])).collect();
	for line in stderr.lines() {
		let Ok(diag) = serde_json::from_str::<Value>(line) else {
			continue;
		};

		// `<exec>` and embedded core have no file to publish to
		let file = diag["file"].as_str().unwrap_or_default();
		let path: PathBuf = entry.with_file_name(file).components().collect();
		let Some(file) = path.to_str().filter(|_| path == entry || path.is_file()) else {
			continue;
		};

		let message = ["message", "label", "note"].iter().filter_map(|part| diag[part].as_str());
		let text = diag["text"].as_str().unwrap_or_default();
		let position = |end: &str, line: Option<&str>| {
			let [row, col] = ["line", "col"].map(|at| diag["span"][end][at].as_u64().unwrap_or(1).saturating_sub(1));
			let before = line.unwrap_or_default().chars().take(col as usize);
			json!({ "line": row, "character": before.map(char::len_utf16).sum::<usize>() })
		};

		files.entry(file_uri(file)).or_default().push(json!({
			"range": {
				"start": position("start", text.split('\n').next()),
				"end": position("end", text.rsplit('\n').next()),
			},
			"severity": diag["severity"].as_u64().unwrap_or(1),
			"source": "oi",
			"message": message.collect::<Vec<_>>().join("\n"),
		}));
	}

	published.insert(entry.into(), files.keys().cloned().collect());

	let publish = |(uri, diagnostics)| json!({ "uri": uri, "diagnostics": diagnostics });
	let note = |params| Notification::new("textDocument/publishDiagnostics".into(), params).into();
	files.into_iter().map(publish).map(note).collect()
}
