//! `reaper install claude-code` / `reaper uninstall claude-code`: adds or removes reaper's
//! hooks in Claude Code's user settings, leaving everything else in the file as it was, and
//! offers the skill for writing rules.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use reaper_core::paths::{home, tilde};
use serde_json::{Map, Value, json};

use crate::hosts::{chose, confirm, on_path};

const EVENTS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("UserPromptSubmit", None),
    ("PreToolUse", Some("*")),
    ("Stop", None),
    // Instead of `Stop` when an API error ended the turn: a usage limit, say.
    ("StopFailure", None),
    // A helper starting: it hears the reminders where it works.
    ("SubagentStart", None),
    ("SubagentStop", None),
    // "Waiting for your input": idle even when the last turn was interrupted (no `Stop`). And
    // permission prompts, which are the agent asking the human.
    ("Notification", None),
    ("SessionEnd", None),
];

/// Enough for a watcher call (8 s by default) plus starting the process.
const TIMEOUT_SECONDS: u64 = 30;

pub fn settings_path() -> PathBuf {
    env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| home().join(".claude"), PathBuf::from)
        .join("settings.json")
}

pub fn command(exe: &Path) -> String {
    let path = exe.to_string_lossy();
    if path.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) {
        format!("{path} hook claude-code")
    } else {
        format!("'{}' hook claude-code", path.replace('\'', r"'\''"))
    }
}

fn is_ours(handler: &Value) -> bool {
    handler["command"].as_str().is_some_and(|c| c.ends_with(" hook claude-code"))
}

pub fn uninstall(settings: &mut Value) -> bool {
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else { return false };
    let mut changed = false;
    for groups in hooks.values_mut().filter_map(Value::as_array_mut) {
        for group in groups.iter_mut() {
            if let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                let before = handlers.len();
                handlers.retain(|h| !is_ours(h));
                changed |= handlers.len() != before;
            }
        }
        groups.retain(|g| g["hooks"].as_array().is_none_or(|h| !h.is_empty()));
    }
    hooks.retain(|_, groups| groups.as_array().is_none_or(|g| !g.is_empty()));
    if hooks.is_empty() {
        settings.as_object_mut().expect("settings is an object").remove("hooks");
    }
    changed
}

/// Replaces any older handlers of reaper's, e.g. from a moved binary.
pub fn install(settings: &mut Value, command: &str) {
    uninstall(settings);
    let root = settings.as_object_mut().expect("settings is an object");
    let hooks = root.entry("hooks").or_insert_with(|| Value::Object(Map::new()));
    let hooks = hooks.as_object_mut().expect("hooks is an object");
    for (event, matcher) in EVENTS {
        let mut group = json!({ "hooks": [{ "type": "command", "command": command, "timeout": TIMEOUT_SECONDS }] });
        if let Some(matcher) = matcher {
            group["matcher"] = (*matcher).into();
        }
        let groups = hooks.entry(*event).or_insert_with(|| json!([]));
        if let Some(groups) = groups.as_array_mut() {
            groups.push(group);
        }
    }
}

/// reaper's handlers in `settings`, with the event each is for.
fn ours(settings: &Value) -> impl Iterator<Item = (&str, &Value)> {
    let events = settings["hooks"].as_object().into_iter().flatten();
    events.flat_map(|(event, groups)| {
        let handlers = groups.as_array().into_iter().flatten().filter_map(|g| g["hooks"].as_array()).flatten();
        handlers.filter(|h| is_ours(h)).map(move |h| (event.as_str(), h))
    })
}

pub fn installed() -> bool {
    read(&settings_path()).is_ok_and(|settings| ours(&settings).next().is_some())
}

/// Installed by an older reaper, without hooks for some of the events this one listens to.
pub fn outdated() -> bool {
    read(&settings_path()).is_ok_and(|settings| stale(&settings))
}

fn stale(settings: &Value) -> bool {
    let hooked: Vec<&str> = ours(settings).map(|(event, _)| event).collect();
    !hooked.is_empty() && EVENTS.iter().any(|(event, _)| !hooked.contains(event))
}

/// Claude Code is on this machine: on PATH, or its settings are.
pub fn present() -> bool {
    on_path("claude").is_some() || settings_path().parent().is_some_and(Path::is_dir)
}

/// The hooks, added without asking: what opening `reaper` does. Hooks already there keep
/// their command, so bringing an older reaper's up to date never moves them to another binary.
pub fn add(exe: &Path) -> Result<(), String> {
    let path = settings_path();
    let mut settings = read(&path)?;
    let hook = ours(&settings).find_map(|(_, h)| h["command"].as_str().map(String::from));
    install(&mut settings, &hook.unwrap_or_else(|| command(exe)));
    write(&path, &settings)
}

/// Where Claude Code finds the human's own skills: beside its settings.
fn skill_file(settings: &Path) -> PathBuf {
    settings.with_file_name("skills").join("reaper-rule").join("SKILL.md")
}

fn add_skill(file: &Path) -> Result<(), String> {
    let fail = |e: io::Error| format!("can't write {}: {e}", tilde(file));
    fs::create_dir_all(file.parent().expect("SKILL.md has a directory")).map_err(fail)?;
    fs::write(file, crate::SKILL).map_err(fail)
}

fn remove_skill(file: &Path) -> Result<(), String> {
    fs::remove_file(file).map_err(|e| format!("can't remove {}: {e}", tilde(file)))?;
    // Its folder too, unless the human keeps something of their own in it.
    let _ = fs::remove_dir(file.parent().expect("SKILL.md has a directory"));
    Ok(())
}

/// An installed skill kept in step with this reaper, without asking: the human said yes once.
pub fn refresh_skill() {
    let file = skill_file(&settings_path());
    if fs::read_to_string(&file).is_ok_and(|text| text != crate::SKILL) {
        let _ = fs::write(&file, crate::SKILL);
    }
}

fn read(path: &Path) -> Result<Value, String> {
    match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(json!({})),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(value @ Value::Object(_)) => Ok(value),
            Ok(_) => Err(format!("{} isn't a JSON object; leaving it alone", tilde(path))),
            Err(e) => Err(format!("{} isn't valid JSON ({e}); leaving it alone", tilde(path))),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(format!("can't read {}: {e}", tilde(path))),
    }
}

fn write(path: &Path, settings: &Value) -> Result<(), String> {
    let fail = |e: io::Error| format!("can't write {}: {e}", tilde(path));
    if path.exists() {
        fs::copy(path, path.with_extension("json.reaper-backup")).map_err(fail)?;
    }
    fs::create_dir_all(path.parent().expect("settings file has a directory")).map_err(fail)?;
    let mut text = serde_json::to_string_pretty(settings).expect("JSON value");
    text.push('\n');
    fs::write(path, text).map_err(fail)
}

pub fn run(args: &[String], remove: bool) -> Result<(), String> {
    let mut path = settings_path();
    let mut yes = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "claude-code" => {}
            "--yes" | "-y" => yes = true,
            "--settings" => path = PathBuf::from(it.next().ok_or("--settings needs a path")?),
            other => {
                return Err(format!("unknown argument {other}; the agents to install into are claude-code and pi"));
            }
        }
    }
    let mut settings = read(&path)?;
    let skill = skill_file(&path);
    let skills = skill.parent().and_then(Path::parent).unwrap_or(&skill).to_path_buf();
    let events = EVENTS.iter().map(|(e, _)| *e).collect::<Vec<_>>().join(", ");
    let declined = || Err("nothing changed (pass --yes to skip the question)".to_string());
    if remove {
        let (hooks, has_skill) = (uninstall(&mut settings), skill.is_file());
        if !hooks && !has_skill {
            chose("claude-code", false);
            println!("No reaper hooks in {}.", tilde(&path));
            return Ok(());
        }
        let mut what = Vec::new();
        if hooks {
            what.push(format!("reaper's hooks from {} ({events})", tilde(&path)));
        }
        if has_skill {
            what.push(format!("its rule-writing skill from {}", tilde(&skills)));
        }
        println!("Remove {}. Other settings stay as they are.", what.join(" and "));
        if !yes && !confirm("Go ahead?") {
            return declined();
        }
        if hooks {
            write(&path, &settings)?;
        }
        if has_skill {
            remove_skill(&skill)?;
        }
        chose("claude-code", false);
        println!(
            "Done.{}",
            if hooks { " A copy of the previous settings is next to them (*.reaper-backup)." } else { "" }
        );
        return Ok(());
    }

    let exe = env::current_exe().map_err(|e| format!("can't locate the reaper binary: {e}"))?;
    install(&mut settings, &command(&exe));
    println!("Add reaper's hooks to {} ({events}). Other settings stay as they are.", tilde(&path));
    if !yes && !confirm("Go ahead?") {
        return declined();
    }
    write(&path, &settings)?;
    chose("claude-code", true);
    println!("Done. A copy of the previous file is next to it (*.reaper-backup).");
    println!("New Claude Code sessions are now watched; open `reaper` to see them.");

    if skill.is_file() {
        // Said yes before: brought up to date.
        return add_skill(&skill);
    }
    println!();
    println!(
        "reaper can also add a skill to {}, so you can ask any Claude Code session for a rule in your own words (\"add a reaper rule that…\"). Sessions then know reaper is there.",
        tilde(&skills)
    );
    if yes || confirm("Add the skill?") {
        add_skill(&skill)?;
        println!("Added. reaper keeps it up to date.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_keeps_other_settings_and_hooks_and_is_idempotent() {
        let mut settings = json!({
            "model": "opus",
            "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "my-check.sh" }] }] },
        });
        install(&mut settings, "/bin/reaper hook claude-code");
        install(&mut settings, "/new/reaper hook claude-code");
        assert_eq!(settings["model"], "opus");
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2, "the user's own hook stays, reaper's appears once");
        assert_eq!(pre[0]["hooks"][0]["command"], "my-check.sh");
        assert_eq!(
            pre[1],
            json!({ "matcher": "*", "hooks": [{ "type": "command", "command": "/new/reaper hook claude-code", "timeout": 30 }] })
        );
        assert_eq!(settings["hooks"]["Stop"][0]["hooks"][0]["command"], "/new/reaper hook claude-code");
    }

    #[test]
    fn uninstall_removes_only_reapers_hooks() {
        let mut settings = json!({ "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "my-check.sh" }] }] } });
        let original = settings.clone();
        install(&mut settings, "/bin/reaper hook claude-code");
        assert!(uninstall(&mut settings));
        assert_eq!(settings, original);
        assert!(!uninstall(&mut settings), "nothing left to remove");

        let mut only_ours = json!({});
        install(&mut only_ours, "/bin/reaper hook claude-code");
        uninstall(&mut only_ours);
        assert_eq!(only_ours, json!({}));
    }

    #[test]
    fn hooks_from_an_older_reaper_are_stale() {
        let mut settings =
            json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "my-check.sh" }] }] } });
        assert!(!stale(&settings), "someone else's hooks aren't reaper's");
        install(&mut settings, "/bin/reaper hook claude-code");
        assert!(!stale(&settings));
        settings["hooks"].as_object_mut().unwrap().remove("SessionEnd");
        assert!(stale(&settings), "a hook this reaper listens to is missing");
    }

    #[test]
    fn the_skill_goes_beside_the_settings_and_comes_out_again() {
        let dir = std::env::temp_dir().join(format!("reaper-skill-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = skill_file(&dir.join("settings.json"));
        assert_eq!(file, dir.join("skills/reaper-rule/SKILL.md"));
        add_skill(&file).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), crate::SKILL);
        remove_skill(&file).unwrap();
        assert!(!file.parent().unwrap().exists(), "its own folder goes");
        assert!(dir.join("skills").is_dir(), "the skills folder stays");
    }

    #[test]
    fn paths_with_spaces_are_quoted() {
        assert_eq!(command(Path::new("/usr/local/bin/reaper")), "/usr/local/bin/reaper hook claude-code");
        assert_eq!(command(Path::new("/Users/Jo Smith/bin/reaper")), "'/Users/Jo Smith/bin/reaper' hook claude-code");
    }
}
