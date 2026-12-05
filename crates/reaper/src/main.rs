//! reaper: rules for coding agents that the agents never see.

mod console;
mod engine;
mod hosts;

use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use reaper_core::draft;
use reaper_core::lint::{Level, lint};
use reaper_core::paths::{self, tilde};
use reaper_core::rules::{ParseError, parse};

/// How to write a rule (SKILL.md, beside Cargo.toml): the console's writer gets it as its
/// instructions, `reaper install claude-code` offers it to Claude Code as a skill, and
/// `reaper rules guide` prints it for any agent.
pub const SKILL: &str = include_str!("../SKILL.md");

fn usage() -> String {
    format!(
        "reaper: rules for coding agents that the agents never see.

usage:
  reaper [console options]       the console: agents, kills, rules
  reaper run [--pi PATH] [ARGS]  a guarded pi session in this directory (ARGS go to pi)
  reaper install claude-code     guard Claude Code sessions (adds hooks to its settings)
  reaper install pi              guard pi sessions, however they're started (adds the extension)
  reaper uninstall AGENT         stop guarding them (when an agent runs it, you're asked first)
  reaper lint [FILE]             check a rules file
  reaper rules [--json] [FILE]   show the rules (--json: for scripts)
  reaper rules guide             how to write a rule (the reaper-rule skill)
  reaper rules add [--check]     add the rule snippet on stdin, once its examples pass
                                 (the reaper-rule skill; in the console, press n on the rules tab)
  reaper rules add --replace     write it over the rule with its id, in its place
                                 (when an agent runs it, you're asked first)
  reaper rules remove ID [--check]  take one rule out of the rules file, the rest as it was
                                 (when an agent runs it, you're asked first)

run by pi's extension and Claude Code's hooks, not by hand:
  reaper engine                  one JSON request on stdin (the pi extension, and reaper itself)
  reaper hook claude-code        one Claude Code hook event on stdin
  reaper watch claude-code PID   reaps the Claude Code session PID when it sits idle (its hook starts this)
  reaper wait claude-code PID    carries the session PID on once its usage limit resets (its hook starts this)

console options:
  --rules FILE    rules file (default {rules})
  --events FILE   event log (default {events})
  --dump TAB      print one frame of `live`, `rules` or `mori` as plain text, then exit
  --size WxH      frame size for --dump (default 100x30)
  --color         keep the colours in --dump, as ANSI escapes
  --at MS         memento mori at this time: ms since the epoch, or +MS/-MS from the newest event
  --session N     memento mori follows session N (in order of appearance)

live (tab 1): s starts an agent here or where the selected one works, or picks that one up again.
memento mori (tab 3): ←→ switch session, ↑↓ pick a character, enter shows it in the live tab,
esc lets go (twice: back to following the action), d plays a death for fun.
NO_COLOR is respected.

`reaper run` fetches pi {pi} once (checksum-verified) unless --pi or $REAPER_PI names one.
A session left idle (`reap.idle` in the rules, default {idle}) is shut down to free its memory,
sooner when `reap.live` or `reap.free` say room is short; `reaper run` then offers to resume
it in place, conversation and settings intact.
",
        rules = tilde(&paths::rules_file()),
        events = tilde(&paths::events_file()),
        pi = hosts::pi::release::VERSION,
        idle = reaper_core::rules::DEFAULT_IDLE,
    )
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => hosts::pi::run::launch(&args[1..]),
        Some("watch") => hosts::claude_code::watch::run(&args[1..]),
        Some("wait") => hosts::claude_code::limit::run(&args[1..]),
        Some("engine") => engine(),
        Some("hook") => hook(&args[1..]),
        Some(command @ ("install" | "uninstall")) => {
            let remove = command == "uninstall";
            let installed = if args[1..].iter().any(|a| a == "pi") {
                hosts::pi::install::run(&args[1..], remove)
            } else {
                hosts::claude_code::install::run(&args[1..], remove)
            };
            installed.map(|()| ExitCode::SUCCESS)
        }
        Some("lint") => lint_file(&args[1..]),
        Some("rules") => show_rules(&args[1..]),
        Some("console") => console::main(&args[1..]),
        Some("-h" | "--help" | "help") => {
            print!("{}", usage());
            Ok(ExitCode::SUCCESS)
        }
        Some("-V" | "--version") => {
            println!("reaper {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        _ => console::main(&args),
    };
    result.unwrap_or_else(|e| {
        eprintln!("reaper: {e}");
        ExitCode::from(2)
    })
}

fn stdin_json() -> Result<serde_json::Value, String> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input).map_err(|e| format!("can't read stdin: {e}"))?;
    serde_json::from_str(&input).map_err(|e| format!("stdin isn't JSON: {e}"))
}

fn engine() -> Result<ExitCode, String> {
    let request = stdin_json()?;
    println!("{}", hosts::pi::reply(&engine::Engine::load(), &request));
    Ok(ExitCode::SUCCESS)
}

/// Problems are reported on stderr with a zero exit, so a broken reaper never blocks the
/// session (hooks fail open).
fn hook(args: &[String]) -> Result<ExitCode, String> {
    if args.first().map(String::as_str) != Some("claude-code") {
        return Err("usage: reaper hook claude-code".into());
    }
    match stdin_json() {
        Ok(event) => {
            if let Some(warm) = hosts::claude_code::warm_request(&event) {
                tell_engine(&warm);
            }
            if let Some(output) = hosts::claude_code::reply(&engine::Engine::load(), &event) {
                println!("{output}");
            }
        }
        Err(e) => eprintln!("reaper: {e}"),
    }
    Ok(ExitCode::SUCCESS)
}

/// Nobody waits for this engine: it carries on after the hook exits.
fn tell_engine(request: &serde_json::Value) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(me) = std::env::current_exe() else { return };
    let child =
        Command::new(me).arg("engine").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    if let Ok(mut child) = child
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(request.to_string().as_bytes());
    }
}

fn where_(e: &ParseError) -> String {
    match (e.line, e.column) {
        (Some(l), Some(c)) => format!(":{l}:{c}"),
        (Some(l), None) => format!(":{l}"),
        _ => String::new(),
    }
}

fn read_rules(args: &[String]) -> Result<(PathBuf, String), String> {
    let path = args.iter().find(|a| !a.starts_with("--")).map_or_else(paths::rules_file, PathBuf::from);
    match fs::read_to_string(&path) {
        Ok(text) => Ok((path, text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((path, String::new())),
        Err(e) => Err(format!("can't read {}: {e}", path.display())),
    }
}

fn show_rules(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        Some("add") => return add_rule(&args[1..]),
        Some("remove") => return remove_rule(&args[1..]),
        Some("guide") => {
            print!("{SKILL}");
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    let (path, text) = read_rules(args)?;
    let config = parse(&text).map_err(|e| format!("{}{}: {}", path.display(), where_(&e), e.message))?;
    if args.iter().any(|a| a == "--json") {
        println!("{}", config.to_json());
        return Ok(ExitCode::SUCCESS);
    }
    for (place, rule) in config.all_rules() {
        let scope = rule.scope().map_or("all tools".to_string(), |tools| tools.join(","));
        println!("{:<14} {:<22} {:<16} {scope}", place.unwrap_or("global"), rule.id, rule.checked_by());
    }
    Ok(ExitCode::SUCCESS)
}

/// `reaper rules add [--check] [--replace] [FILE]`: a rule snippet on stdin, tried on its
/// examples and on recent sessions, and linted where it will live, then added to the rules
/// file, or with `--replace` written over the rule with its id, in its place. reaper writes the
/// file, so an agent asked for a rule never has to open it.
fn add_rule(args: &[String]) -> Result<ExitCode, String> {
    let mut snippet = String::new();
    io::stdin().read_to_string(&mut snippet).map_err(|e| format!("can't read stdin: {e}"))?;
    let draft = draft::read(&snippet)?;
    let (path, text) = read_rules(args)?;
    let replacing = args.iter().any(|a| a == "--replace");
    let report = engine::trial::check(&draft, &text, replacing);
    for tried in &report.tried {
        let verdict = if tried.passed() { "ok  " } else { "FAIL" };
        let kind = if tried.should_stop { "stops" } else { "allows" };
        println!("{verdict} {kind:<6} {}", tried.example);
    }
    if let Some(seen) = &report.seen {
        println!("seen  {}{}", seen.summary(), if seen.examples.is_empty() { "" } else { ", such as:" });
        for example in &seen.examples {
            println!("        {example}");
        }
    }
    for warning in &report.warnings {
        println!("warn  {warning}");
    }
    for problem in &report.problems {
        println!("error {problem}");
    }
    let Some(new) = report.text.as_deref().filter(|_| report.ok()) else { return Ok(ExitCode::FAILURE) };
    let (can, did) = if replacing { ("replace the one in", "replaced in") } else { ("be added to", "added to") };
    if args.iter().any(|a| a == "--check") {
        println!("ok: {} can {can} {}", draft.rule.id, tilde(&path));
        return Ok(ExitCode::SUCCESS);
    }
    draft::save(&path, new).map_err(|e| format!("can't write {}: {e}", path.display()))?;
    println!("{} {did} {}", draft.rule.id, tilde(&path));
    Ok(ExitCode::SUCCESS)
}

/// `reaper rules remove ID [--check] [FILE]`: one rule out of the rules file, everything else in
/// it as it was. With `add`, how a rule an agent wrote gets changed.
fn remove_rule(args: &[String]) -> Result<ExitCode, String> {
    let usage = "usage: reaper rules remove ID [--check] [FILE]";
    let at = args.iter().position(|a| !a.starts_with("--")).ok_or(usage)?;
    let (id, mut rest) = (args[at].clone(), args.to_vec());
    rest.remove(at);
    let (path, text) = read_rules(&rest)?;
    let new = draft::remove(&text, &id)?;
    if args.iter().any(|a| a == "--check") {
        println!("ok: {id} can be removed from {}", tilde(&path));
        return Ok(ExitCode::SUCCESS);
    }
    draft::save(&path, &new).map_err(|e| format!("can't write {}: {e}", path.display()))?;
    println!("removed {id} from {}", tilde(&path));
    Ok(ExitCode::SUCCESS)
}

fn lint_file(args: &[String]) -> Result<ExitCode, String> {
    let (path, text) = read_rules(args)?;
    let config = match parse(&text) {
        Ok(config) => config,
        Err(e) => {
            println!("error {}{}: {}", tilde(&path), where_(&e), e.message);
            return Ok(ExitCode::FAILURE);
        }
    };
    let issues = lint(&config);
    for issue in &issues {
        let level = match issue.level {
            Level::Error => "error",
            Level::Warn => "warn ",
        };
        let at = match (&issue.place, &issue.rule) {
            (Some(place), Some(rule)) => format!("{place}/{rule}: "),
            _ => String::new(),
        };
        println!("{level} {at}{}", issue.message);
    }
    if issues.is_empty() {
        println!("ok: {} rules in {}", config.all_rules().count(), tilde(&path));
    }
    Ok(if issues.iter().any(|i| i.level == Level::Error) { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}
