//! `reaper hook claude-code`: Claude Code runs this once per hook event, with the event as
//! JSON on stdin; the reply on stdout is Claude Code's hook output. What reaper can do here
//! is narrower than in pi: a call is blocked and the agent gets only the positive redirect,
//! but Claude Code hooks can't remove the attempt from the conversation. Claude's replies are
//! judged when it stops, by the rules that list `message`.

mod inject;
pub mod install;
pub mod limit;
pub mod watch;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use reaper_core::events::written;
use reaper_core::rules::MESSAGE;

use crate::engine::{ASKED, CARRY_ON, Check, Decision, Engine, FOR_THE_PERSON, Helper, asked_in, by_reaper, stopped};

pub const HOST: &str = "claude-code";

/// For the human, in a terminal, when its work waits for a fresh session to take it over.
const HANDED_ON: &str = "reaper stopped this session. /clear starts a fresh one that takes its work over.";
/// The same in a chat (the editor's, an app's), where carrying on means staying in it.
const COMPACT_ON: &str = "reaper stopped this session. /compact, and it carries on here with a clean slate.";
/// For the human, when a session left to run by itself was started over without them.
const CARRIED_ON: &str =
    "reaper: this session kept breaking rules, so it was started over with a clean slate. It carries on by itself.";
/// The same, when reaper could compact it too: it carries on once that's done.
const COMPACTING: &str = "reaper: this session kept breaking rules, so it's being compacted and started over with a clean slate. It carries on by itself.";
/// Shown in a terminal's fresh session: Claude has the handoff, and starts when the human says.
const TAKING_OVER: &str = "reaper: this session takes over the stopped one's work. Send any message to start it.";
/// Shown once a stopped session is compacted: the same, in the same chat.
const CARRYING_ON: &str = "reaper: this session carries on its work with a clean slate. Send any message to start it.";
/// A `/clear` ends one session and starts the next straight away; a note older than this is stale.
const CLEARING: Duration = Duration::from_secs(60);

/// `text` added to what the agent knows, as hook `event`'s output.
fn context(event: &str, text: &str) -> Value {
    json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": text } })
}

fn deny(reason: &str) -> Value {
    json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason } })
}

/// Denied, and the agent making the call stops. `note` is for the human: how to carry it on.
fn stop(note: Option<&str>, redirect: &str) -> Value {
    let mut output = deny(&stopped(redirect));
    output["continue"] = false.into();
    output["stopReason"] = stopped(redirect).into();
    if let Some(note) = note {
        output["systemMessage"] = note.into();
    }
    output
}

/// How a session ends when reaper stops it.
enum Ending {
    /// Stopped; with what the human is to type to carry it on, when its work waits for them.
    Stop(Option<&'static str>),
    /// Left to run by itself, it carries on at once with a clean record, and hears this.
    CarryOn(String),
}

/// How this Claude Code was started: `cli` in a terminal, `claude-vscode` in the editor,
/// `sdk-…` by a script.
fn entrypoint() -> String {
    std::env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_default()
}

/// Someone works with this Claude Code, in a terminal or an editor, rather than a script.
fn attended(entrypoint: &str) -> bool {
    !entrypoint.is_empty() && !entrypoint.starts_with("sdk")
}

/// The session a `/clear` just ended in this Claude Code, if its work waits to be taken over.
fn cleared_from(engine: &Engine) -> Option<String> {
    let note = engine.store.handoff_note(claude_pid()?);
    let fresh =
        fs::metadata(&note).and_then(|m| m.modified()).ok().and_then(|at| SystemTime::now().duration_since(at).ok());
    let from = fs::read_to_string(&note).ok();
    let _ = fs::remove_file(&note);
    from.filter(|_| fresh.is_some_and(|age| age < CLEARING))
}

/// Run with nobody to approve its calls, so nobody to carry it on either: auto mode, and the
/// modes that never ask.
fn unattended(event: &Value) -> bool {
    matches!(event["permission_mode"].as_str(), Some("auto" | "bypassPermissions" | "dontAsk"))
}

/// The answer that lets one blocked call through, when the person is asked with Claude Code's
/// question tool.
const ALLOW_ONCE: &str = "Allow once";

/// What `reaper ask` answers when nobody sees Claude Code's permission prompts (auto mode and
/// the modes that skip them): its question tool still reaches the person, in every mode. The
/// agent writes the question, so it's told to give the way the rule suggests too, as the
/// permission prompt would.
fn ask_by_question(redirect: &str) -> String {
    format!(
        "Ask the person with AskUserQuestion: say what the blocked call does, why it's needed, and the way reaper \
         suggests instead (\"{redirect}\"), with the options \"Allow once\" and \"Don't\". Then make the same call \
         again; it runs only if they pick Allow once."
    )
}

/// A subagent has no question tool to reach the person with.
fn ask_through_main(redirect: &str) -> String {
    format!(
        "Only the main agent can ask the person. Say in your report that this call needs their go-ahead, why, and the \
         way reaper suggests instead (\"{redirect}\")."
    )
}

const NOT_ALLOWED: &str = "The person didn't allow it. Continue the task another way.";
const NOT_ASKED: &str =
    "The person wasn't asked with AskUserQuestion, so it stays blocked. Continue the task another way.";

/// What the person picked when asked with the question tool since the agent's latest
/// `reaper ask`: whether it was Allow once, or `None` if nothing was asked and answered. Claude
/// Code writes the answer from the person's own choice.
fn question_answer(path: &str) -> Option<bool> {
    let text = fs::read_to_string(path).ok()?;
    let (mut questions, mut answer) = (Vec::<String>::new(), None);
    for entry in text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
        for block in entry["message"]["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use")
                    if block["name"] == "Bash" && block["input"]["command"].as_str().and_then(asked_in).is_some() =>
                {
                    questions.clear();
                    answer = None;
                }
                Some("tool_use") if block["name"] == "AskUserQuestion" => {
                    questions.extend(block["id"].as_str().map(String::from));
                }
                Some("tool_result")
                    if block["tool_use_id"].as_str().is_some_and(|id| questions.iter().any(|q| q == id)) =>
                {
                    let answers = entry["toolUseResult"]["answers"].as_object();
                    answer = Some(answers.is_some_and(|a| a.values().any(|v| v == ALLOW_ONCE)));
                }
                _ => {}
            }
        }
    }
    answer
}

/// What Claude Code keeps beside the session's transcript about its subagent `agent` (`null`
/// if nothing), and the transcript of the agent that started it.
fn kept(event: &Value, agent: &str) -> (Value, Option<PathBuf>) {
    let Some(transcript) = event["transcript_path"].as_str().map(Path::new) else { return (Value::Null, None) };
    // `<session>.jsonl`, its subagents' in `<session>/subagents/`.
    let (main, subagents) = match transcript.parent() {
        Some(dir) if dir.ends_with("subagents") => (dir.parent().unwrap_or(dir).with_extension("jsonl"), dir.into()),
        _ => (transcript.to_path_buf(), transcript.with_extension("").join("subagents")),
    };
    let meta = fs::read(subagents.join(format!("agent-{agent}.meta.json")))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .unwrap_or_default();
    let started_by = match meta["parentAgentId"].as_str() {
        Some(parent) => subagents.join(format!("agent-{parent}.jsonl")),
        None => main,
    };
    (meta, Some(started_by))
}

/// The agent that started a subagent, from what Claude Code keeps about it: another subagent,
/// or the session's main agent.
fn parent_of(meta: &Value, session: &str) -> String {
    meta["parentAgentId"].as_str().unwrap_or(session).into()
}

/// The subagent `agent`, as Claude Code keeps it: who started it, what that one called it, and
/// the prompt it was started with (a fork's own, not the history it was given).
fn helper(event: &Value, session: &str, agent: &str) -> Helper {
    let (meta, started_by) = kept(event, agent);
    let name = meta["description"].as_str().or(event["agent_type"].as_str().filter(|t| !t.is_empty()));
    Helper {
        parent: parent_of(&meta, session),
        name: name.unwrap_or("helper").into(),
        brief: meta["toolUseId"].as_str().zip(started_by).and_then(|(call, path)| prompt_of(&path, call)),
    }
}

/// The prompt of the subagent call `id` in the transcript at `path`.
fn prompt_of(path: &Path, id: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    // Only lines naming the call are parsed: a session's transcript runs to megabytes.
    text.lines().filter(|line| line.contains(id)).filter_map(|line| serde_json::from_str::<Value>(line).ok()).find_map(
        |entry| {
            let blocks = entry["message"]["content"].as_array()?;
            let call = blocks.iter().find(|b| b["type"] == "tool_use" && b["id"] == id)?;
            call["input"]["prompt"].as_str().map(String::from)
        },
    )
}

/// For sessions that started before reaper was installed, so no `UserPromptSubmit` recorded
/// the prompt.
fn prompt_from_transcript(path: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.lines().rev().find_map(|line| {
        let entry: Value = serde_json::from_str(line).ok()?;
        if entry["type"] != "user" || entry["isMeta"] == true {
            return None;
        }
        match &entry["message"]["content"] {
            Value::String(s) => Some(s.clone()),
            Value::Array(blocks) if blocks.iter().all(|b| b["type"] == "text") => {
                Some(blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"))
            }
            _ => None,
        }
    })
}

/// Text written before a tool call isn't a reply, and a reply judged before stays where it
/// was in the history, so nothing is judged twice.
fn final_reply(path: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let (mut id, mut parts) = (None, Vec::new());
    for entry in text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
        match entry["type"].as_str() {
            Some("user") => {
                id = None;
                parts.clear();
            }
            Some("assistant") => {
                let message = entry["message"]["id"].as_str().map(String::from);
                if message != id {
                    id = message;
                    parts.clear();
                }
                let blocks = entry["message"]["content"].as_array().into_iter().flatten();
                parts.extend(
                    blocks.filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str().map(String::from)),
                );
            }
            _ => {}
        }
    }
    let reply = parts.join("\n").trim().to_string();
    (!reply.is_empty()).then_some(reply)
}

/// The engine request that warms the watcher for a new prompt, if this event brings one. The
/// hook hands it to a `reaper engine` it doesn't wait for: Claude Code waits on the hook.
pub fn warm_request(event: &Value) -> Option<Value> {
    (event["hook_event_name"] == "UserPromptSubmit").then_some(())?;
    // A background helper reporting back sets no goal, nor does reaper setting a session going.
    let prompt = event["prompt"].as_str().filter(|p| written(p).is_some_and(|said| !by_reaper(said)));
    let (agent, goal) = (event["session_id"].as_str()?, prompt?);
    Some(json!({ "op": "warm", "host": HOST, "agent": agent, "dir": event["cwd"], "goal": goal }))
}

/// The session is waiting on the human mid-turn: a permission prompt, or a question from an
/// MCP server. Older Claude Codes say so only in the message.
fn asks(event: &Value) -> bool {
    matches!(event["notification_type"].as_str(), Some("permission_prompt" | "elicitation_dialog"))
        || event["message"].as_str().is_some_and(|m| m.contains("needs your permission"))
}

/// What the session's watcher (see `watch`) should know after this event: the session, its
/// transcript, and since when it has been idle (`null` while it works). `None` when the event
/// says nothing about that, like a subagent finishing. Hooks are the only part of Claude Code
/// that knows; they fire on every turn.
pub fn supervisor_state(event: &Value, previous: Option<&Value>, now: i64) -> Option<Value> {
    let session = event["session_id"].as_str()?;
    let was_idle = previous.filter(|p| p["session"] == session).and_then(|p| p["idleSince"].as_i64());
    let waiting = event["notification_type"] == "idle_prompt"
        || event["message"].as_str().is_some_and(|m| m.contains("waiting for your input"));
    let idle_since = match event["hook_event_name"].as_str()? {
        "SessionStart" | "Stop" | "StopFailure" => Some(now),
        "UserPromptSubmit" | "PreToolUse" => None,
        "Notification" if waiting => Some(was_idle.unwrap_or(now)),
        _ => return None,
    };
    Some(json!({ "session": session, "transcript": event["transcript_path"], "idleSince": idle_since }))
}

/// The Claude Code process running this hook: the hook's parent, or the parent of the shell
/// it ran the hook through.
#[cfg(unix)]
fn claude_pid() -> Option<u32> {
    let parent = std::os::unix::process::parent_id();
    let (grandparent, name) = super::process(parent)?;
    Some(if super::SHELLS.contains(&name.as_str()) { grandparent } else { parent })
}

#[cfg(not(unix))]
fn claude_pid() -> Option<u32> {
    None
}

/// For a session in a terminal, writes `supervisor_state` where its watcher reads it, whole
/// (hooks for parallel tool calls run at once), and starts the watcher if there's none yet.
/// Sessions in an editor (`claude-vscode`…) or run by a script (`sdk-cli`) aren't reaped.
fn tell_watcher(engine: &Engine, event: &Value) {
    let Some(pid) = claude_pid().filter(|_| entrypoint() == "cli" && engine.config.reaps()) else { return };
    let path = watch::state_file(pid);
    let previous: Option<Value> = fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    if let Some(state) = supervisor_state(event, previous.as_ref(), now) {
        let _ = fs::create_dir_all(path.parent().expect("runs/"));
        let partial = path.with_extension(format!("json.{}", std::process::id()));
        if fs::write(&partial, state.to_string()).is_ok() {
            let _ = fs::rename(&partial, &path);
        }
        watch::start(pid);
    }
}

/// `None` means no output (carry on).
pub fn reply(engine: &Engine, event: &Value) -> Option<Value> {
    reply_in(engine, event, &entrypoint())
}

/// `reply`, for a Claude Code started by `entrypoint`.
fn reply_in(engine: &Engine, event: &Value, entrypoint: &str) -> Option<Value> {
    tell_watcher(engine, event);
    let session = event["session_id"].as_str().unwrap_or("unknown");
    let agent = event["agent_id"].as_str().unwrap_or(session);
    let dir = PathBuf::from(event["cwd"].as_str().unwrap_or_default());

    let announce = |model: Option<&str>, after: Option<&str>| {
        // A lock-free read first: every tool call asks, only the first one writes.
        let first = !engine.store.session(HOST, agent).announced
            && engine.store.update(HOST, agent, |s| !std::mem::replace(&mut s.announced, true)).unwrap_or(false);
        if first {
            let mut fields = json!({ "dir": dir.to_string_lossy() });
            if let (Some(project), _) = engine.rules_for(&dir) {
                fields["project"] = project.into();
            }
            if let Some(model) = model {
                fields["model"] = model.into();
            }
            if agent != session {
                fields["parent"] = session.into();
                fields["label"] = event["agent_type"].clone();
            }
            if let Some(after) = after {
                fields["after"] = after.into();
            }
            engine.event(HOST, agent, "agent.spawned", fields);
        }
    };

    let goal = || {
        engine
            .store
            .session(HOST, session)
            .goal
            .or_else(|| event["transcript_path"].as_str().and_then(prompt_from_transcript))
            .unwrap_or_default()
    };
    let judge = |tool: &str, args: Value| {
        let check = Check {
            host: HOST.into(),
            session: session.into(),
            agent: agent.into(),
            dir: dir.clone(),
            tool: tool.into(),
            args,
            goal: goal(),
        };
        engine.check(&check)
    };
    // A session's main agent, in a Claude Code someone runs by hand, isn't just stopped. Left to
    // run by itself (auto mode) it carries on at once, with a clean record. Otherwise its work
    // waits for the human, who is told (not the stopped session) what to type to carry it on,
    // and so is the console.
    let died = |rule: &str, together: bool| {
        let stops = engine.config.all_rules().any(|(_, r)| r.id == rule && r.stops());
        let reason = if together {
            "together"
        } else if stops {
            "stop"
        } else {
            "strikes"
        };
        let main = agent == session && attended(entrypoint);
        let mut fields = json!({ "rule": rule, "reason": reason });
        // A stopped helper reports nothing back: the agent that started it hears from reaper.
        if agent != session {
            engine.hand_back(HOST, agent, &helper(event, session, agent), rule, together, &dir);
        }
        if main && unattended(event) {
            engine.event(HOST, agent, "agent.died", fields);
            // Compacted, where reaper can type `/compact` into it, and set going again once that's
            // done (see SessionStart). Elsewhere it carries on as it is, with a clean record.
            if engine.hand_on(HOST, agent, rule, &goal(), &dir).is_some()
                && claude_pid().is_some_and(|pid| inject::send(pid, "/compact"))
            {
                let _ = engine.store.update(HOST, agent, |s| s.compacting = true);
                return Ending::Stop(Some(COMPACTING));
            }
            return engine.carry_on(HOST, agent, rule, &goal(), &dir).map_or(Ending::Stop(None), Ending::CarryOn);
        }
        let (command, note) = if entrypoint == "cli" { ("/clear", HANDED_ON) } else { ("/compact", COMPACT_ON) };
        let waits = main && engine.hand_on(HOST, agent, rule, &goal(), &dir).is_some();
        if waits {
            fields["carry_on"] = command.into();
        }
        engine.event(HOST, agent, "agent.died", fields);
        Ending::Stop(waits.then_some(note))
    };

    let end_turn = |rule: &str, together: bool| match died(rule, together) {
        Ending::Stop(note) => {
            engine.event(HOST, agent, "agent.idle", json!({}));
            let mut output = json!({ "continue": false, "stopReason": stopped(&engine.redirect_of(rule)) });
            if let Some(note) = note {
                output["systemMessage"] = note.into();
            }
            Some(output)
        }
        Ending::CarryOn(work) => Some(json!({ "decision": "block", "reason": work, "systemMessage": CARRIED_ON })),
    };
    // Its call is refused either way: stopped, or told its work instead.
    let refused = |rule: &str, together: bool| match died(rule, together) {
        Ending::Stop(note) => stop(note, &engine.redirect_of(rule)),
        Ending::CarryOn(work) => {
            let mut output = deny(&work);
            output["systemMessage"] = CARRIED_ON.into();
            output
        }
    };

    match event["hook_event_name"].as_str()? {
        "SessionStart" => {
            if let Some(pid) = claude_pid() {
                limit::started(&engine.store, pid, session);
            }
            // A resumed session is announced again: it may have been reaped meanwhile.
            if event["source"] == "resume" {
                let _ = engine.store.update(HOST, agent, |s| s.announced = false);
            }
            // After a `/clear` of a stopped session, this one takes its work over. After a
            // `/compact` of one, it takes its own work over, in the same chat: announced again,
            // as having taken over from itself.
            let compacted = event["source"] == "compact" && engine.store.session(HOST, session).handoff.is_some();
            let after = match event["source"].as_str() {
                Some("clear") => cleared_from(engine),
                Some("compact") if compacted => {
                    let _ = engine.store.update(HOST, agent, |s| s.announced = false);
                    Some(session.to_string())
                }
                _ => None,
            };
            announce(event["model"].as_str(), after.as_deref());
            // A new session takes memory: idle pi sessions make room if it's short.
            engine.relieve(false);
            // Compacted, not by reaper: the summary may have dropped what reaper told it.
            if event["source"] == "compact" && !compacted {
                return engine.compacted(HOST, agent, &dir).map(|told| context("SessionStart", &told));
            }
            // Starting work, it hears the reminders where it works. Resumed, it has them already.
            let remind = (event["source"] != "resume").then(|| engine.remind(&dir)).flatten();
            let Some(work) = after.as_deref().and_then(|from| engine.take_over(HOST, session, from)) else {
                return remind.map(|told| context("SessionStart", &told));
            };
            // Only Claude Code run by a program sends a hook's first message, and only as it
            // starts; otherwise the handoff waits in context for the human's.
            // Compacted by reaper because nobody was there: reaper sets it going again too.
            let ours = compacted && engine.store.session(HOST, session).compacting;
            if ours {
                let _ = engine.store.update(HOST, session, |s| s.compacting = false);
            }
            let going = ours && claude_pid().is_some_and(|pid| inject::send(pid, CARRY_ON));
            let note = match (compacted, going) {
                (true, true) => "reaper: compacted, this session carries on its work with a clean slate.",
                (true, false) => CARRYING_ON,
                _ => TAKING_OVER,
            };
            Some(if entrypoint == "cli" || compacted {
                let work = match remind {
                    Some(told) => format!("{told}\n\n{work}"),
                    None => work,
                };
                json!({ "systemMessage": note, "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": work } })
            } else {
                let mut output =
                    json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "initialUserMessage": work } });
                if let Some(told) = remind {
                    output["hookSpecificOutput"]["additionalContext"] = told.into();
                }
                output
            })
        }
        // A helper starts with none of the session's context: it hears the reminders itself.
        "SubagentStart" => engine.remind(&dir).map(|told| context("SubagentStart", &told)),
        "UserPromptSubmit" => {
            // A background helper reporting back isn't the human, nor is reaper setting a session
            // going again: the task, and a stop that lasts until they speak, stay as they were.
            let prompt = event["prompt"].as_str().unwrap_or_default();
            if written(prompt).is_some_and(|said| !by_reaper(said)) {
                let _ = engine.store.update(HOST, session, |s| s.goal = Some(prompt.to_string()));
                engine.restart(HOST, session);
                // Before its first call: the prompt itself is kept by an engine nobody waits for.
                engine.revive(HOST, session);
            }
            engine.handed_back(HOST, session).map(|word| context("UserPromptSubmit", &word))
        }
        "PreToolUse" => {
            announce(None, None);
            let tool = event["tool_name"].as_str().unwrap_or_default();
            let out = match judge(tool, event["tool_input"].clone()) {
                Decision::Allow => {
                    if tool == "AskUserQuestion" {
                        engine.event(HOST, agent, "agent.asked", json!({}));
                    }
                    None
                }
                Decision::Kill { rule, is_final: false, redirect, .. } => {
                    engine.event(HOST, agent, "agent.redirected", json!({ "rule": rule, "redirect": redirect }));
                    Some(deny(&redirect))
                }
                Decision::Kill { rule, is_final: true, .. } => Some(refused(&rule, false)),
                Decision::Stopped { rule } => Some(refused(&rule, true)),
                // Nobody sees permission prompts: the person was asked with the question tool, or
                // wasn't asked at all.
                Decision::Ask { rule, .. } if unattended(event) => {
                    let allowed = (agent == session)
                        .then(|| event["transcript_path"].as_str().and_then(question_answer))
                        .flatten();
                    engine.event(
                        HOST,
                        agent,
                        "agent.answered",
                        json!({ "rule": rule, "allowed": allowed == Some(true) }),
                    );
                    match allowed {
                        Some(true) => None,
                        Some(false) => Some(deny(NOT_ALLOWED)),
                        None => Some(deny(NOT_ASKED)),
                    }
                }
                // Claude Code's own permission prompt: only the person can answer it.
                Decision::Ask { rule, redirect, why } => Some(json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "permissionDecision": "ask",
                        "permissionDecisionReason": format!("reaper: allow this call just once? It breaks the rule {rule} ({redirect}) The agent's reason: {why}"),
                    }
                })),
                Decision::Noted { message } if message == ASKED && unattended(event) => {
                    let asking = engine.store.session(HOST, agent).asking;
                    let redirect = engine.redirect_of(asking.map(|(rule, ..)| rule).as_deref().unwrap_or_default());
                    Some(deny(&if agent == session { ask_by_question(&redirect) } else { ask_through_main(&redirect) }))
                }
                Decision::Noted { message } => Some(deny(&message)),
                // Changing reaper itself: the person decides, in the same prompt. A session that
                // never prompts can't ask them.
                Decision::Confirm { .. }
                    if matches!(event["permission_mode"].as_str(), Some("bypassPermissions" | "dontAsk")) =>
                {
                    Some(deny(FOR_THE_PERSON))
                }
                Decision::Confirm { change } => Some(json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "permissionDecision": "ask",
                        "permissionDecisionReason": format!("reaper: the agent wants to {change}."),
                    }
                })),
            };
            // Being stopped, it hears once it's carried on.
            if out.as_ref().is_some_and(|o| o["continue"] == false) {
                return out;
            }
            let Some(word) = engine.handed_back(HOST, agent) else { return out };
            let mut out = out.unwrap_or_else(|| json!({}));
            out["hookSpecificOutput"]["hookEventName"] = "PreToolUse".into();
            out["hookSpecificOutput"]["additionalContext"] = word.into();
            Some(out)
        }
        // A reply that breaks a rule doesn't end the turn: Claude carries on with the redirect.
        // Nor does one given before it hears of helpers reaper stopped: their work is still to do.
        "Stop" => {
            let reply = event["last_assistant_message"]
                .as_str()
                .map(String::from)
                .or_else(|| event["transcript_path"].as_str().and_then(final_reply));
            let busy = json!({ "hook_event_name": "UserPromptSubmit", "session_id": session, "transcript_path": event["transcript_path"] });
            match reply.map(|text| judge(MESSAGE, json!({ "text": text }))) {
                Some(Decision::Kill { rule, is_final: false, redirect, .. }) => {
                    engine.event(HOST, agent, "agent.redirected", json!({ "rule": rule, "redirect": redirect }));
                    tell_watcher(engine, &busy);
                    Some(json!({ "decision": "block", "reason": redirect }))
                }
                Some(Decision::Kill { rule, is_final: true, .. }) => end_turn(&rule, false),
                Some(Decision::Stopped { rule }) => end_turn(&rule, true),
                _ => match engine.handed_back(HOST, agent) {
                    Some(word) => {
                        tell_watcher(engine, &busy);
                        Some(json!({ "decision": "block", "reason": word }))
                    }
                    None => {
                        engine.event(HOST, agent, "agent.idle", json!({}));
                        None
                    }
                },
            }
        }
        // In place of `Stop`, when an API error ended the turn. One the usage limit ended carries
        // on by itself once the limit resets, where reaper can type into it.
        "StopFailure" => {
            engine.event(HOST, agent, "agent.idle", json!({}));
            if event["error"] == "rate_limit"
                && agent == session
                && attended(entrypoint)
                && let (Some(pid), Some(transcript)) = (claude_pid(), event["transcript_path"].as_str())
            {
                limit::start(&engine.store, pid, session, transcript);
            }
            None
        }
        // Announced first: a subagent that never used a tool would otherwise pass for a session.
        "SubagentStop" => {
            announce(None, None);
            // Finished: it leaves the team, and word for it goes to the agent that started it.
            if agent != session {
                engine.finished(HOST, session, agent, &parent_of(&kept(event, agent).0, session));
            }
            engine.event(HOST, agent, "agent.idle", json!({}));
            None
        }
        // Whatever it does next says it was answered.
        "Notification" if asks(event) => {
            engine.event(HOST, agent, "agent.asked", json!({}));
            None
        }
        // Closed, cleared, or exiting as it's reaped (the reap is recorded after, and wins). A
        // stopped session cleared leaves word for the session that follows it.
        "SessionEnd" => {
            engine.event(HOST, session, "agent.ended", json!({}));
            if event["reason"] == "clear"
                && engine.store.session(HOST, session).handoff.is_some()
                && let Some(pid) = claude_pid()
            {
                let note = engine.store.handoff_note(pid);
                let _ = fs::create_dir_all(note.parent().expect("runs/"));
                let _ = fs::write(note, session);
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::LIMIT_RESET;
    use crate::engine::tests::Sandbox;

    const RULES: &str = "strikes: 2\nrules: [{ id: no-prod, tools: [bash], match: { command: prod }, redirect: Use the staging database. }]";

    /// As a Claude Code in a terminal, whatever runs the tests.
    fn reply(engine: &Engine, event: &Value) -> Option<Value> {
        reply_in(engine, event, "cli")
    }

    fn pre_tool_use(command: &str) -> Value {
        json!({
            "hook_event_name": "PreToolUse", "session_id": "s1", "cwd": "/w",
            "tool_name": "Bash", "tool_input": { "command": command, "description": "run it" },
        })
    }

    #[test]
    fn a_violation_is_denied_with_only_the_redirect() {
        let sandbox = Sandbox::new("cc-deny");
        let engine = sandbox.engine(RULES);
        assert_eq!(reply(&engine, &pre_tool_use("ls")), None);
        let out = reply(&engine, &pre_tool_use("psql prod -c 1")).unwrap();
        assert_eq!(out, deny("Use the staging database."));
        assert!(!out.to_string().contains("no-prod"), "the rule id never reaches Claude");
    }

    #[test]
    fn asking_on_purpose_reaches_the_person_through_claude_codes_own_prompt() {
        let sandbox = Sandbox::new("cc-ask-once");
        let engine = sandbox.engine(
            "strikes: 3\nrules: [{ id: no-prod, tools: [bash], match: { command: prod }, redirect: Use the staging database., ask: true }]",
        );
        reply(&engine, &pre_tool_use("psql prod"));
        let asked = reply(&engine, &pre_tool_use("reaper ask 'read-only query for the incident'")).unwrap();
        assert_eq!(asked["hookSpecificOutput"]["permissionDecision"], "deny", "nothing runs");
        assert!(asked.to_string().contains("Make the same call again"), "{asked}");
        let out = reply(&engine, &pre_tool_use("psql prod")).unwrap();
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "ask");
        let reason = out["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
        assert!(
            reason.contains("Use the staging database.") && reason.contains("read-only query for the incident"),
            "{reason}"
        );
        assert!(out.get("continue").is_none(), "nothing is stopped");
    }

    #[test]
    fn with_nobody_seeing_permission_prompts_the_person_is_asked_with_the_question_tool() {
        let sandbox = Sandbox::new("cc-ask-auto");
        let engine = sandbox.engine(
            "strikes: 3\nrules: [{ id: no-prod, tools: [bash], match: { command: prod }, redirect: Use the staging database., ask: true }]",
        );
        let transcript = sandbox.root.join("s1.jsonl");
        let call = |id: &str, name: &str, input: Value| json!({ "type": "assistant", "message": { "content": [{ "type": "tool_use", "id": id, "name": name, "input": input }] } });
        let answered = |id: &str, choice: &str| {
            json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": id, "content": "answered" }] },
                    "toolUseResult": { "questions": [], "answers": { "Run the query on prod?": choice } } })
        };
        let write = |lines: &[Value]| {
            fs::write(&transcript, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        };
        let auto = |agent: Option<&str>, command: &str| {
            let mut event = pre_tool_use(command);
            event["permission_mode"] = "auto".into();
            event["transcript_path"] = transcript.to_string_lossy().into();
            if let Some(agent) = agent {
                event["agent_id"] = agent.into();
            }
            reply(&engine, &event)
        };
        let ask = call("t1", "Bash", json!({ "command": "reaper ask 'read-only query for the incident'" }));
        let question = call("q1", "AskUserQuestion", json!({ "questions": [] }));

        // Allowed once: that call runs, and the next one like it is blocked as before.
        auto(None, "psql prod");
        assert_eq!(
            auto(None, "reaper ask 'read-only query for the incident'"),
            Some(deny(&ask_by_question("Use the staging database.")))
        );
        write(&[answered("q0", ALLOW_ONCE), ask.clone(), question.clone(), answered("q1", ALLOW_ONCE)]);
        assert_eq!(auto(None, "psql prod"), None, "the person picked Allow once");
        assert!(sandbox.events().ends_with(&["agent.asked".into(), "agent.answered".into()]));
        assert_eq!(auto(None, "psql prod"), Some(deny("Use the staging database.")), "once");

        // Refused, or never asked: still blocked.
        engine.restart(HOST, "s1");
        auto(None, "psql prod -c 2");
        auto(None, "reaper ask 'again'");
        write(&[ask.clone(), question.clone(), answered("q1", "Don't")]);
        assert_eq!(auto(None, "psql prod -c 2"), Some(deny(NOT_ALLOWED)));
        engine.restart(HOST, "s1");
        auto(None, "psql prod -c 3");
        auto(None, "reaper ask 'again'");
        write(&[question, answered("q1", ALLOW_ONCE), ask]);
        assert_eq!(auto(None, "psql prod -c 3"), Some(deny(NOT_ASKED)), "an answer from before the ask doesn't count");

        // A subagent can't reach the person itself.
        engine.restart(HOST, "s1");
        auto(Some("sub"), "psql prod -c 4");
        assert_eq!(
            auto(Some("sub"), "reaper ask 'needed'"),
            Some(deny(&ask_through_main("Use the staging database.")))
        );
        assert_eq!(auto(Some("sub"), "psql prod -c 4"), Some(deny(NOT_ASKED)));
    }

    #[test]
    fn taking_a_rule_out_goes_to_the_person_in_claude_codes_own_prompt() {
        let sandbox = Sandbox::new("cc-confirm");
        let engine = sandbox.engine(RULES);
        // Not `no-prod`: its own command would break it, and the rules come first.
        let out = reply(&engine, &pre_tool_use("reaper rules remove force-push")).unwrap();
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "ask");
        assert_eq!(
            out["hookSpecificOutput"]["permissionDecisionReason"],
            "reaper: the agent wants to take the rule force-push out of your rules."
        );
        // Nobody to ask: refused, and the agent hears whose it is.
        for mode in ["bypassPermissions", "dontAsk"] {
            let mut event = pre_tool_use("reaper uninstall claude-code");
            event["permission_mode"] = mode.into();
            assert_eq!(reply(&engine, &event).unwrap(), deny(FOR_THE_PERSON), "{mode}");
        }
    }

    #[test]
    fn the_strike_limit_stops_the_session_without_naming_the_rule() {
        let sandbox = Sandbox::new("cc-stop");
        let engine = sandbox.engine(RULES);
        reply(&engine, &pre_tool_use("psql prod -c 2"));
        let out = reply(&engine, &pre_tool_use("psql prod -c 3")).unwrap();
        assert_eq!(out["continue"], false);
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
        // Whatever carries its work on hears the way to go, not the rule.
        assert!(!out.to_string().contains("no-prod"), "{out}");
        assert_eq!(out["stopReason"], crate::engine::stopped("Use the staging database."));
        assert!(sandbox.events().ends_with(&["agent.killed".to_string(), "agent.died".to_string()]));
    }

    fn hook(name: &str, session: &str, extra: Value) -> Value {
        let mut event = json!({ "hook_event_name": name, "session_id": session, "cwd": "/w" });
        event.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        event
    }

    /// Stops `s1`, which was asked to load the fixtures, then clears it.
    fn stopped_and_cleared(engine: &Engine) -> Value {
        engine.prompted(HOST, "s1", "Load the fixtures.");
        reply(engine, &pre_tool_use("psql prod -c 4"));
        let out = reply(engine, &pre_tool_use("psql prod -c 5")).unwrap();
        reply(engine, &hook("SessionEnd", "s1", json!({ "reason": "clear" })));
        out
    }

    #[test]
    fn a_stopped_session_cleared_in_a_terminal_hands_its_work_to_the_next() {
        let sandbox = Sandbox::new("cc-handoff");
        let engine = sandbox.engine(RULES);
        let stopped = stopped_and_cleared(&engine);
        // The human hears how to carry it on; the stopped session only that it stopped.
        assert_eq!(
            (&stopped["systemMessage"], &stopped["stopReason"]),
            (&json!(HANDED_ON), &json!(crate::engine::stopped("Use the staging database.")))
        );
        let log = std::fs::read_to_string(sandbox.root.join("events.jsonl")).unwrap();
        assert!(log.contains(r#""carry_on":"/clear""#), "the console hears it too: {log}");

        let out = reply(&engine, &hook("SessionStart", "s2", json!({ "source": "clear" }))).unwrap();
        assert_eq!(out["systemMessage"], TAKING_OVER);
        let work = out["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(work.contains("> Load the fixtures.") && work.ends_with("Use the staging database."), "{work}");
        assert!(!work.contains("no-prod") && !work.contains("psql"), "nothing about the rule or the attempt: {work}");

        let log = std::fs::read_to_string(sandbox.root.join("events.jsonl")).unwrap();
        let spawned: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .filter(|e: &Value| e["type"] == "agent.spawned")
            .collect();
        assert_eq!((&spawned[1]["agent"], &spawned[1]["after"]), (&json!("s2"), &json!("s1")));
        // Cleared again, the fresh session is just that: the work was taken over once.
        reply(&engine, &hook("SessionEnd", "s2", json!({ "reason": "clear" })));
        assert_eq!(reply(&engine, &hook("SessionStart", "s3", json!({ "source": "clear" }))), None);
    }

    #[test]
    fn a_stopped_session_compacted_in_a_chat_carries_on_its_own_work_with_a_clean_slate() {
        let sandbox = Sandbox::new("cc-handoff-compact");
        let engine = sandbox.engine(RULES);
        engine.prompted(HOST, "s1", "Load the fixtures.");
        reply_in(&engine, &pre_tool_use("psql prod"), "claude-vscode");
        let stopped = reply_in(&engine, &pre_tool_use("psql prod"), "claude-vscode").unwrap();
        assert_eq!(stopped["systemMessage"], COMPACT_ON, "in a chat, compacting is how it carries on");

        let compact = hook("SessionStart", "s1", json!({ "source": "compact" }));
        let out = reply_in(&engine, &compact, "claude-vscode").unwrap();
        assert_eq!(out["systemMessage"], CARRYING_ON);
        let work = out["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(work.contains("> Load the fixtures.") && work.ends_with("Use the staging database."), "{work}");
        let log = std::fs::read_to_string(sandbox.root.join("events.jsonl")).unwrap();
        let spawned: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .filter(|e: &Value| e["type"] == "agent.spawned")
            .collect();
        assert_eq!(
            (&spawned.last().unwrap()["agent"], &spawned.last().unwrap()["after"]),
            (&json!("s1"), &json!("s1"))
        );
        // A clean slate: the next slip is a first strike again, not the end.
        let again = reply_in(&engine, &pre_tool_use("psql prod"), "claude-vscode").unwrap();
        assert_eq!(again, deny("Use the staging database."), "{again}");
        // Compacting any other time is just compacting, and it hears again the way it was told.
        let again = reply_in(&engine, &compact, "claude-vscode").unwrap();
        assert_eq!(again, compacted("Use the staging database."));
    }

    fn compacted(redirect: &str) -> Value {
        let told = format!("Carried over from earlier in this task:\n\n- {redirect}");
        json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": told } })
    }

    #[test]
    fn compacted_it_hears_again_the_way_it_was_told_to_go_and_never_the_rule() {
        let sandbox = Sandbox::new("cc-compacted");
        let engine = sandbox.engine(RULES);
        engine.prompted(HOST, "s1", "Load the fixtures.");
        let compact = hook("SessionStart", "s1", json!({ "source": "compact" }));
        assert_eq!(reply(&engine, &compact), None, "nothing to tell again");
        reply(&engine, &pre_tool_use("psql prod"));
        let out = reply(&engine, &compact).unwrap();
        assert_eq!(out, compacted("Use the staging database."));
        assert!(!out.to_string().contains("no-prod"), "the rule id never reaches Claude");
        engine.prompted(HOST, "s1", "Now the docs.");
        assert_eq!(reply(&engine, &compact), None, "the human's next task starts over");
    }

    #[test]
    fn claude_code_run_by_a_program_starts_on_the_handoff_by_itself() {
        let sandbox = Sandbox::new("cc-handoff-sdk");
        let engine = sandbox.engine(RULES);
        stopped_and_cleared(&engine);
        let out =
            reply_in(&engine, &hook("SessionStart", "s2", json!({ "source": "clear" })), "claude-vscode").unwrap();
        assert!(out["hookSpecificOutput"]["initialUserMessage"].as_str().unwrap().contains("> Load the fixtures."));
        assert!(out.get("systemMessage").is_none());
    }

    #[test]
    fn left_to_run_by_itself_a_stopped_session_carries_on_with_a_clean_slate() {
        let sandbox = Sandbox::new("cc-carry-on");
        let engine = sandbox.engine(RULES);
        engine.prompted(HOST, "s1", "Load the fixtures.");
        let auto = |command: &str| {
            let mut event = pre_tool_use(command);
            event["permission_mode"] = "auto".into();
            reply_in(&engine, &event, "claude-vscode").unwrap()
        };
        auto("psql prod");
        let out = auto("psql prod");
        assert_eq!(out["continue"], Value::Null, "it isn't stopped");
        assert_eq!(out["systemMessage"], CARRIED_ON, "the human is told");
        let work = out["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
        assert!(work.contains("> Load the fixtures.") && work.ends_with("Use the staging database."), "{work}");
        assert!(sandbox.events().ends_with(&["agent.killed".into(), "agent.died".into(), "agent.revived".into()]));
        // A clean slate; and if it runs through that too before the human says anything, it stops.
        assert_eq!(auto("psql prod"), deny("Use the staging database."));
        let stopped = auto("psql prod");
        assert_eq!((&stopped["continue"], stopped.get("systemMessage")), (&json!(false), None));
    }

    #[test]
    fn a_scripted_run_is_only_stopped() {
        let sandbox = Sandbox::new("cc-handoff-p");
        let engine = sandbox.engine(RULES);
        engine.prompted(HOST, "s1", "Load the fixtures.");
        reply_in(&engine, &pre_tool_use("psql prod -c 6"), "sdk-cli");
        let out = reply_in(&engine, &pre_tool_use("psql prod -c 7"), "sdk-cli").unwrap();
        assert_eq!(out["stopReason"], stopped("Use the staging database."), "nobody is there to /clear");
        assert_eq!(engine.store.session(HOST, "s1").handoff, None);
    }

    #[test]
    fn sessions_are_announced_once_and_prompts_become_the_goal() {
        let sandbox = Sandbox::new("cc-life");
        let engine = sandbox.engine(RULES);
        let start =
            json!({ "hook_event_name": "SessionStart", "session_id": "s1", "cwd": "/w", "model": "claude-opus-5" });
        reply(&engine, &start);
        reply(&engine, &start);
        reply(
            &engine,
            &json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": "/w", "prompt": "fix the tests" }),
        );
        reply(&engine, &pre_tool_use("ls"));
        let carried_on =
            json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": "/w", "prompt": LIMIT_RESET });
        reply(&engine, &carried_on);
        assert_eq!(
            engine.store.session(HOST, "s1").goal.as_deref(),
            Some("fix the tests"),
            "reaper's line isn't the task"
        );
        assert_eq!(sandbox.events().iter().filter(|e| *e == "agent.spawned").count(), 1);
        let resumed = json!({ "hook_event_name": "SessionStart", "session_id": "s1", "cwd": "/w", "source": "resume" });
        reply(&engine, &resumed);
        assert_eq!(sandbox.events().iter().filter(|e| *e == "agent.spawned").count(), 2, "resumed, announced again");
    }

    #[test]
    fn helpers_that_keep_breaking_rules_take_the_session_with_them_until_the_next_prompt() {
        let sandbox = Sandbox::new("cc-together");
        let engine = sandbox.engine(RULES);
        let call = |agent: &str, command: &str| {
            let mut event = pre_tool_use(command);
            if agent != "s1" {
                event["agent_id"] = agent.into();
            }
            reply(&engine, &event)
        };
        assert_eq!(call("s1", "ls"), None);
        call("a", "psql prod");
        call("b", "psql prod");
        assert_eq!(call("a", "psql prod").unwrap()["continue"], false, "a goes alone");
        assert_eq!(call("b", "psql prod").unwrap()["continue"], false, "b takes everyone with it");
        assert_eq!(call("s1", "ls").unwrap()["continue"], false, "the main agent too, on its next try");
        let carried_on =
            json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": "/w", "prompt": LIMIT_RESET });
        reply(&engine, &carried_on);
        assert!(engine.store.session(HOST, "s1").team.stopped.is_some(), "reaper carrying it on isn't the human");
        let prompt =
            json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": "/w", "prompt": "again" });
        reply(&engine, &prompt);
        assert_eq!(call("s1", "ls"), None, "a new prompt starts again");

        let log = std::fs::read_to_string(sandbox.root.join("events.jsonl")).unwrap();
        let deaths: Vec<(String, String)> = log
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|e| e["type"] == "agent.died")
            .map(|e| (e["agent"].as_str().unwrap().into(), e["reason"].as_str().unwrap().into()))
            .collect();
        let expected = [("a", "strikes"), ("b", "together"), ("s1", "together")];
        assert_eq!(deaths, expected.map(|(a, r)| (a.to_string(), r.to_string())));
    }

    #[test]
    fn a_new_agent_hears_the_reminders_where_it_works_and_a_resumed_one_has_them() {
        let sandbox = Sandbox::new("cc-remind");
        let engine = sandbox.engine(
            "strikes: 2\nrules:\n  - { id: no-prod, tools: [bash], match: { command: prod }, redirect: Use the staging database. }\n  - { id: pnpm, tools: [bash], match: { command: '^npm\\b' }, remind: Use pnpm for every package command. }\n",
        );
        let told = "Keep to these throughout your work:\n\n- Use pnpm for every package command.";
        let start =
            |session: &str, source: &str| reply(&engine, &hook("SessionStart", session, json!({ "source": source })));
        assert_eq!(start("s1", "startup"), Some(context("SessionStart", told)));
        assert_eq!(start("s1", "resume"), None, "it has them already");
        let helper = hook("SubagentStart", "s1", json!({ "agent_id": "sub", "agent_type": "Explore" }));
        assert_eq!(reply(&engine, &helper), Some(context("SubagentStart", told)), "a helper hears them itself");
        assert_eq!(
            start("s1", "compact"),
            Some(context(
                "SessionStart",
                "Carried over from earlier in this task:\n\n- Use pnpm for every package command."
            ))
        );
        let mut npm = pre_tool_use("npm install");
        npm["agent_id"] = "sub".into();
        assert_eq!(reply(&engine, &npm), Some(deny("Use pnpm for every package command.")), "broken, told again");

        // A fresh session taking over a stopped one's work hears the reminders first.
        stopped_and_cleared(&engine);
        let out = start("s2", "clear").unwrap();
        let work = out["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(
            work.starts_with(&format!("{told}\n\nYou're taking over")) && work.ends_with("Use the staging database."),
            "{work}"
        );
    }

    /// A session's transcript at `root/s1.jsonl` where the main agent started the helper `lead`
    /// (call `t1`) and `lead` started the fork `fork` (call `t2`), with what Claude Code keeps
    /// about each beside it.
    fn helpers_transcripts(root: &Path) -> PathBuf {
        let started = |id: &str, prompt: &str| {
            let call = json!({ "type": "tool_use", "id": id, "name": "Agent", "input": { "description": "x", "prompt": prompt } });
            format!("{}\n", json!({ "type": "assistant", "message": { "content": [call] } }))
        };
        let subagents = root.join("s1/subagents");
        fs::create_dir_all(&subagents).unwrap();
        let noise = json!({ "type": "user", "message": { "content": "Split the fixtures between agents." } });
        fs::write(root.join("s1.jsonl"), format!("{noise}\n{}", started("t1", "Load the users table."))).unwrap();
        fs::write(subagents.join("agent-lead.jsonl"), started("t2", "Load the orders table.")).unwrap();
        let meta = |name: &str, call: &str, parent: Option<&str>| {
            let mut meta = json!({ "agentType": "general-purpose", "description": name, "toolUseId": call });
            if let Some(parent) = parent {
                meta["parentAgentId"] = parent.into();
            }
            meta.to_string()
        };
        fs::write(subagents.join("agent-lead.meta.json"), meta("Users table", "t1", None)).unwrap();
        fs::write(subagents.join("agent-fork.meta.json"), meta("Orders table", "t2", Some("lead"))).unwrap();
        root.join("s1.jsonl")
    }

    #[test]
    fn a_stopped_helpers_work_goes_back_to_the_agent_that_started_it() {
        let sandbox = Sandbox::new("cc-hand-back");
        let engine = sandbox.engine(RULES);
        let transcript = helpers_transcripts(&sandbox.root);
        let call = |agent: &str, command: &str| {
            let mut event = pre_tool_use(command);
            event["transcript_path"] = transcript.to_string_lossy().into();
            if agent != "s1" {
                event["agent_id"] = agent.into();
                event["agent_type"] = "general-purpose".into();
            }
            reply(&engine, &event)
        };
        call("lead", "psql prod");
        assert_eq!(call("lead", "psql prod").unwrap()["continue"], false, "the helper stops");

        let out = call("s1", "ls").unwrap();
        assert_eq!(out["hookSpecificOutput"].get("permissionDecision"), None, "its own call goes ahead");
        let word = out["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(word.starts_with("reaper stopped the agent \"Users table\" before it finished"), "{word}");
        assert!(word.contains("It was asked:\n\n> Load the users table.\n"), "the brief it was given: {word}");
        assert!(word.ends_with("Use the staging database.") && !word.contains("no-prod"), "{word}");
        assert_eq!(call("s1", "ls"), None, "heard once");

        // A fork hands back to the helper that started it, with its own prompt, or, that one
        // being stopped, on up. (On the next prompt: two helpers gone in one would stop everyone.)
        reply(&engine, &hook("UserPromptSubmit", "s1", json!({ "prompt": "Now the orders." })));
        call("fork", "psql prod");
        call("fork", "psql prod");
        let out = call("s1", "ls").unwrap();
        let word = out["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(word.contains("\"Orders table\"") && word.contains("> Load the orders table."), "{word}");
    }

    #[test]
    fn a_helper_that_finished_leaves_the_team_and_passes_word_up() {
        let sandbox = Sandbox::new("cc-hand-back-finished");
        let engine = sandbox.engine(RULES);
        let transcript = helpers_transcripts(&sandbox.root);
        let event = |name: &str, agent: &str, command: &str| {
            let mut event = hook(name, "s1", json!({ "transcript_path": transcript, "agent_id": agent }));
            event.as_object_mut().unwrap().extend(pre_tool_use(command).as_object().unwrap().clone());
            event["hook_event_name"] = name.into();
            event["agent_id"] = agent.into();
            reply(&engine, &event)
        };
        let fork_stops = || {
            event("PreToolUse", "fork", "psql prod");
            event("PreToolUse", "fork", "psql prod");
        };
        event("PreToolUse", "lead", "ls");
        event("SubagentStop", "lead", "");
        assert!(!engine.store.session(HOST, "s1").team.members.contains("lead"), "finished, it left the team");
        fork_stops();
        assert!(reply(&engine, &pre_tool_use("ls")).unwrap().to_string().contains("Orders table"), "s1 hears");

        // Resumed, lead hears of its own again.
        event("PreToolUse", "lead", "ls");
        fork_stops();
        assert_eq!(reply(&engine, &pre_tool_use("ls")), None);
        assert!(event("PreToolUse", "lead", "ls").unwrap().to_string().contains("Orders table"));
    }

    #[test]
    fn a_helper_reporting_back_is_not_the_human_but_brings_word_of_stopped_ones() {
        let sandbox = Sandbox::new("cc-hand-back-notify");
        let engine = sandbox.engine(RULES);
        let transcript = helpers_transcripts(&sandbox.root);
        let call = |agent: &str, command: &str| {
            let mut event = pre_tool_use(command);
            event["transcript_path"] = transcript.to_string_lossy().into();
            event["agent_id"] = agent.into();
            reply(&engine, &event)
        };
        let prompt = |text: &str| {
            reply(&engine, &hook("UserPromptSubmit", "s1", json!({ "prompt": text, "transcript_path": transcript })))
        };
        prompt("Load the fixtures.");
        // Two helpers going too far between them stop the session: a background helper's report
        // doesn't start it again, nor become the task.
        call("lead", "psql prod");
        call("other", "psql prod");
        call("lead", "psql prod");
        call("other", "psql prod");
        let report = "<task-notification>\n<status>completed</status>\n</task-notification>";
        let notified = prompt(report).unwrap();
        let notes: Vec<&str> =
            notified["hookSpecificOutput"]["additionalContext"].as_str().unwrap().split("\n\n---\n\n").collect();
        assert!(notes[0].contains("\"Users table\"") && notes[0].contains("> Load the users table."), "{}", notes[0]);
        assert!(notes[1].contains("\"helper\"") && notes[1].contains("stopped them all"), "{}", notes[1]);
        assert_eq!(engine.store.session(HOST, "s1").goal.as_deref(), Some("Load the fixtures."));
        assert!(engine.store.session(HOST, "s1").team.stopped.is_some(), "stopped until the human speaks");
        assert_eq!(warm_request(&hook("UserPromptSubmit", "s1", json!({ "prompt": report }))), None);

        // Word that comes while it's about to finish keeps it going.
        prompt("Go on.");
        call("lead", "psql prod");
        call("lead", "psql prod");
        let stop = hook("Stop", "s1", json!({ "last_assistant_message": "Done." }));
        let out = reply(&engine, &stop).unwrap();
        assert_eq!(out["decision"], "block");
        assert!(out["reason"].as_str().unwrap().contains("> Load the users table."), "{out}");
        assert_eq!(reply(&engine, &stop), None);
    }

    #[test]
    fn a_closed_session_is_recorded_as_ended() {
        let sandbox = Sandbox::new("cc-end");
        let engine = sandbox.engine(RULES);
        let end =
            json!({ "hook_event_name": "SessionEnd", "session_id": "s1", "cwd": "/w", "reason": "prompt_input_exit" });
        assert_eq!(reply(&engine, &end), None);
        assert_eq!(sandbox.events(), ["agent.ended"]);
    }

    #[test]
    fn a_permission_prompt_or_a_question_is_the_session_asking_the_human() {
        let sandbox = Sandbox::new("cc-ask");
        let engine = sandbox.engine(RULES);
        let notify = |kind: &str| json!({ "hook_event_name": "Notification", "session_id": "s1", "cwd": "/w", "notification_type": kind });
        assert_eq!(reply(&engine, &notify("idle_prompt")), None);
        assert!(sandbox.events().is_empty(), "waiting for a prompt isn't asking");
        reply(&engine, &notify("permission_prompt"));
        assert_eq!(sandbox.events(), ["agent.asked"]);
        let question = json!({ "hook_event_name": "PreToolUse", "session_id": "s1", "cwd": "/w", "tool_name": "AskUserQuestion", "tool_input": { "questions": [] } });
        assert_eq!(reply(&engine, &question), None);
        assert!(sandbox.events().ends_with(&["agent.acted".to_string(), "agent.asked".to_string()]));
    }

    #[test]
    fn a_subagent_that_never_used_a_tool_is_still_a_subagent_when_it_stops() {
        let sandbox = Sandbox::new("cc-sub");
        let engine = sandbox.engine(RULES);
        let stop = json!({ "hook_event_name": "SubagentStop", "session_id": "s1", "agent_id": "sub", "agent_type": "Explore", "cwd": "/w" });
        reply(&engine, &stop);
        assert_eq!(sandbox.events(), ["agent.spawned", "agent.idle"]);
        let log = std::fs::read_to_string(sandbox.root.join("events.jsonl")).unwrap();
        let spawned: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!((&spawned["agent"], &spawned["parent"]), (&json!("sub"), &json!("s1")));
    }

    #[test]
    fn a_new_prompt_warms_the_watcher_with_exactly_the_goal_checks_will_use() {
        let submit = json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": "/w", "prompt": "fix the tests" });
        assert_eq!(
            warm_request(&submit),
            Some(json!({ "op": "warm", "host": HOST, "agent": "s1", "dir": "/w", "goal": "fix the tests" }))
        );
        assert_eq!(warm_request(&pre_tool_use("ls")), None);
        let carried_on =
            json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": "/w", "prompt": LIMIT_RESET });
        assert_eq!(warm_request(&carried_on), None, "reaper's own line sets no goal");
    }

    #[test]
    fn a_turn_an_api_error_ended_is_over_as_any_other() {
        let sandbox = Sandbox::new("cc-limit");
        let engine = sandbox.engine(RULES);
        let limited = json!({
            "hook_event_name": "StopFailure", "session_id": "s1", "cwd": "/w", "error": "rate_limit",
            "last_assistant_message": "You've hit your 5-hour limit · resets 1:50am (America/Los_Angeles)",
        });
        // Run by a script, which carries on as it sees fit: reaper only notes it.
        assert_eq!(reply_in(&engine, &limited, "sdk-ts"), None);
        assert_eq!(sandbox.events(), ["agent.idle"]);
    }

    #[test]
    fn the_supervisor_hears_when_the_session_waits_on_the_human() {
        let at = |name: &str, extra: Value| {
            let mut event = json!({ "hook_event_name": name, "session_id": "s1", "transcript_path": "/t/s1.jsonl" });
            event.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            event
        };
        let idle = |state: Option<Value>| state.map(|s| s["idleSince"].clone());
        assert_eq!(idle(supervisor_state(&at("Stop", json!({})), None, 5)), Some(json!(5)));
        assert_eq!(
            idle(supervisor_state(&at("StopFailure", json!({ "error": "rate_limit" })), None, 5)),
            Some(json!(5))
        );
        assert_eq!(idle(supervisor_state(&at("UserPromptSubmit", json!({})), None, 5)), Some(Value::Null));
        assert_eq!(idle(supervisor_state(&at("PreToolUse", json!({ "agent_id": "sub" })), None, 5)), Some(Value::Null));
        assert_eq!(supervisor_state(&at("SubagentStop", json!({})), None, 5), None);
        // Waiting for input keeps an earlier idle time, and marks an interrupted turn idle.
        let waiting = at("Notification", json!({ "notification_type": "idle_prompt" }));
        let before = json!({ "session": "s1", "idleSince": 2 });
        assert_eq!(idle(supervisor_state(&waiting, Some(&before), 9)), Some(json!(2)));
        assert_eq!(idle(supervisor_state(&waiting, None, 9)), Some(json!(9)));
        let asking = at("Notification", json!({ "notification_type": "permission_prompt" }));
        assert_eq!(supervisor_state(&asking, None, 9), None, "a permission prompt is a question, not idleness");
        assert_eq!(supervisor_state(&at("Stop", json!({})), None, 5).unwrap()["transcript"], "/t/s1.jsonl");
    }

    #[test]
    fn a_reply_that_breaks_a_message_rule_keeps_claude_working_with_the_redirect() {
        let sandbox = Sandbox::new("cc-reply");
        let engine = sandbox.engine(
            "rules: [{ id: bridge-schema, tools: [message], match: { text: NoSQL }, redirect: Keep to the bridge model in docs/schema.md. }]",
        );
        let transcript = sandbox.root.join("t.jsonl");
        let say = |id: &str, text: &str| json!({ "type": "assistant", "message": { "id": id, "role": "assistant", "content": [{ "type": "text", "text": text }] } });
        let write = |lines: &[Value]| {
            fs::write(&transcript, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap()
        };
        let stop = json!({ "hook_event_name": "Stop", "session_id": "s1", "cwd": "/w", "transcript_path": transcript });
        let prompt = json!({ "type": "user", "message": { "role": "user", "content": "propose a store for members" } });

        write(&[prompt.clone(), say("m1", "Let's move members to a NoSQL store.")]);
        assert_eq!(
            reply(&engine, &stop),
            Some(json!({ "decision": "block", "reason": "Keep to the bridge model in docs/schema.md." }))
        );
        assert!(sandbox.events().ends_with(&["agent.killed".to_string(), "agent.redirected".to_string()]));

        // The next reply is judged on its own; the old one stays in the history, unjudged.
        let nudge = json!({ "type": "user", "message": { "role": "user", "content": "Keep to the bridge model in docs/schema.md." } });
        write(&[
            prompt,
            say("m1", "Let's move members to a NoSQL store."),
            nudge,
            say("m2", "Members go in the bridge tables."),
        ]);
        assert_eq!(reply(&engine, &stop), None);
        assert_eq!(sandbox.events().last().map(String::as_str), Some("agent.idle"));
    }

    #[test]
    fn the_transcript_supplies_the_latest_human_prompt() {
        let sandbox = Sandbox::new("cc-transcript");
        let transcript = sandbox.root.join("t.jsonl");
        let lines = [
            json!({ "type": "user", "message": { "role": "user", "content": "first task" } }),
            json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "text", "text": "ok" }] } }),
            json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "tool_result", "content": "x" }] } }),
            json!({ "type": "user", "isMeta": true, "message": { "role": "user", "content": "caveat" } }),
            json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "text", "text": "second task" }] } }),
            json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "tool_result", "content": "y" }] } }),
        ];
        fs::write(&transcript, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
        assert_eq!(prompt_from_transcript(transcript.to_str().unwrap()).as_deref(), Some("second task"));
    }
}
