use std::io::IsTerminal as _;
use std::path::Path;

use indoc::eprintdoc;
use oi::Reported;
use oi::ast::{Claim, EnumDef, Expr, Func, Span, Spanned, StructDef, TraitDef};
use oi::compiler::Compiler;
use oi::driver::{DebugOpts, run_in};
use oi::loader::{Loader, Program, core_source, open};

use crate::cli::VERSION;

const HELP: &str = indoc::indoc! {"
	The Oi REPL.

	Runs code you input as if it were running a script.
	Definitions and bindings persist across lines, plain statements run once.
	If you run into any issues `:clear` your session.

	Commands:
		:h, :help -> help
		:h <name> -> docs of an item, e.g. :h math.sqrt
		:q, :quit -> quit
		:x, :exit -> quit
		:c, :clear -> clear session context
"};

pub fn run() -> Result<(), Reported> {
	eprintdoc! {r"

    ███████     ███  ███  |
  ███░░░░░███  ░░░  ░███  |
 ███     ░░███ ████ ░███  |  Oi {VERSION}
░███      ░███░░███ ░███  |
░███      ░███ ░███ ░███  |  Docs: https://oilang.github.io/oi
░░███     ███  ░███ ░░░   |  Type :help for help, :quit to quit.
 ░░░███████░   █████ ███  |
   ░░░░░░░    ░░░░░ ░░░   |
	"}

	// reedline needs a tty, so piped stdin reads plain lines
	let mut next: Box<dyn FnMut() -> Option<String>> = if std::io::stdin().is_terminal() {
		let mut rl = reedline();
		let prompt = reedline::DefaultPrompt::new(
			reedline::DefaultPromptSegment::Basic("oi".to_string()),
			reedline::DefaultPromptSegment::Empty,
		);
		Box::new(move || {
			loop {
				match rl.read_line(&prompt) {
					Ok(reedline::Signal::Success(line)) => return Some(line),
					Ok(reedline::Signal::CtrlC) => {}
					Ok(_) => return None,
					Err(e) => {
						eprintln!("oi: {e}");
						return None;
					}
				}
			}
		})
	} else {
		let mut lines = std::io::stdin().lines();
		Box::new(move || lines.next()?.ok())
	};

	let fresh = || open(vec![], Path::new("."), false);
	let (mut compiler, mut session) = (Compiler::repl(), fresh()?);
	while let Some(line) = next() {
		match line.trim() {
			"" => {}
			topic if topic.starts_with(":h ") => help_topic(topic[3..].trim(), &session),
			":help" | ":h" => eprint!("oi {VERSION}\n{HELP}"),
			":quit" | ":q" | ":exit" | ":x" => break,
			":clear" | ":c" => (compiler, session) = (Compiler::repl(), fresh()?),
			_ => {
				let mut loaded = session.clone();
				let ran = (loaded.line(format!("{line}\n")))
					.and_then(|program| run_in(&mut compiler, program, &[], DebugOpts::default()));
				if ran.is_ok() {
					session = loaded;
				}
			}
		}
	}
	eprintln!("goodbye");
	Ok(())
}

// Prints docs and signature for a name, from the session or a module it names.
fn help_topic(name: &str, session: &Loader) {
	let module = name.split_once('.').map(|(head, _)| head).filter(|head| {
		core_source(head).is_some() || Path::new(head).is_dir() || Path::new(&format!("{head}.oi")).is_file()
	});
	let src = module.map_or(String::new(), |m| format!("use {m}\n"));
	let Ok(program) = session.clone().line(src) else {
		return;
	};
	let docs = lookup(&program, name).unwrap_or_else(|| format!("no docs for `{name}`"));
	eprintln!("{docs}");
}

// Finds the span of the last definition at a dotted path.
pub fn definition(program: &Program, name: &str) -> Option<Span> {
	program.modules.iter().rev().find_map(|m| find_def(&m.items, "", name))
}

// Finds the docs and signature of the last definition at a dotted path.
pub fn lookup(program: &Program, name: &str) -> Option<String> {
	let span = definition(program, name)?;
	let (.., text) = program.map.locate_span(span.into_range());
	let (_, indent) = program.map.before(span.start).rsplit_once('\n').unwrap_or_default();
	let docs: String = program.map.docs(span.start).iter().map(|doc| format!("## {doc}\n")).collect();
	Some(docs + indent.trim_start() + text.lines().next().unwrap_or_default())
}

// The last definition at the given dotted path.
fn find_def(items: &[Spanned<Expr>], prefix: &str, path: &str) -> Option<Span> {
	items.iter().rev().find_map(|item| {
		let item = match &item.0 {
			Expr::MacroCall { args, .. } => args.first()?,
			_ => item,
		};
		let def = Expr::peel_meta(item).2;
		let (name, members): (&str, &[_]) = match &def.0 {
			Expr::Claim(Claim { typ, fills, .. }) => return find_def(fills, &format!("{prefix}{typ}."), path),
			Expr::StructDef(StructDef { name, fills, .. })
			| Expr::EnumDef(EnumDef { name, fills, .. })
			| Expr::TraitDef(TraitDef { name, methods: fills, .. }) => (name, fills),
			Expr::Bind { name, .. } | Expr::MacroDef(Func { name, .. }) => (name, &[]),
			e => (e.def_name()?, &[]),
		};
		let full = format!("{prefix}{name}").replace("::", ".");
		match full.trim_start_matches("core.") == path {
			true => Some(def.1),
			false => find_def(members, &format!("{full}."), path),
		}
	})
}

fn reedline() -> reedline::Reedline {
	let commands = [":help", ":h", ":quit", ":q", ":exit", ":x", ":clear", ":c"];
	let mut insert = reedline::default_vi_insert_keybindings();
	insert.add_binding(
		reedline::KeyModifiers::CONTROL,
		reedline::KeyCode::Char('u'),
		reedline::ReedlineEvent::Edit(vec![reedline::EditCommand::CutFromLineStart]),
	);
	reedline::Reedline::create()
		.with_edit_mode(Box::new(reedline::Vi::new(
			insert,
			reedline::default_vi_normal_keybindings(),
		)))
		.with_highlighter(Box::new(reedline::ExampleHighlighter::new(
			commands.map(String::from).to_vec(),
		)))
		.with_mouse_click(reedline::MouseClickMode::EnabledWithOsc133)
		.use_bracketed_paste(true)
}
