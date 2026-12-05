//! Carrying a Claude Code session on once the usage limit it stopped at resets. A turn the
//! account's limit ended ("You've hit your 5-hour limit · resets 1:50am") leaves the session
//! waiting for someone to ask again, often hours later and with nobody there. Where reaper can
//! type into it (see `inject`), its hook leaves a waiter beside it (`reaper wait claude-code
//! PID`, a few MB) that does that once the limit has reset, unless someone carried it on first.
//! Claude Code writes when the limit resets into the transcript, with the refusal.

use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

use reaper_core::events::now;
use serde_json::{Value, json};

use super::{HOST, inject};
use crate::engine::LIMIT_RESET;
use crate::engine::store::Store;
use crate::hosts::process;

/// How often the waiter looks: whether Claude Code is still there, and whether someone carried
/// the session on.
const TICK: Duration = Duration::from_secs(10);
/// After the reset, before carrying on: the limit is the server's, and its clock may be behind.
const MARGIN_MS: i64 = 60_000;
/// The transcript may not have the refusal in it yet when the hook runs.
const GRACE_MS: i64 = 30_000;
/// Enough of the transcript's end to hold its latest message: a refusal is short, and so is
/// what Claude Code writes after it.
const TAIL_BYTES: u64 = 256 << 10;

fn lock(note: &Path) -> Option<File> {
    File::options().create(true).truncate(false).write(true).open(note.with_extension("lock")).ok()
}

/// The session `session` of the Claude Code `pid` stopped at its usage limit. Unless a waiter is
/// already there, one starts beside it, in a process group of its own, as `watch` does. Only
/// where reaper can type into it: Claude Code in an editor or app, on Linux.
pub fn start(store: &Store, pid: u32, session: &str, transcript: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        if !inject::reachable(pid) {
            return;
        }
        // Whole, as the waiter may be reading it: one already there reads it again.
        let path = store.limit_note(pid);
        let partial = path.with_extension(format!("json.{}", std::process::id()));
        let _ = fs::create_dir_all(path.parent().expect("runs/"));
        let noted = json!({ "session": session, "transcript": transcript }).to_string();
        if fs::write(&partial, noted).is_err() || fs::rename(&partial, &path).is_err() {
            return;
        }
        let Some(lock) = lock(&path) else { return };
        if lock.try_lock().is_err() {
            return;
        }
        drop(lock);
        let Ok(me) = env::current_exe() else { return };
        let _ = Command::new(me)
            .args(["wait", HOST, &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
    }
}

/// The session `session` started in the Claude Code `pid` (`/clear`, a new chat): a session
/// before it that waits on the limit is no longer the one reaper's line would reach.
pub fn started(store: &Store, pid: u32, session: &str) {
    forget_unless(&store.limit_note(pid), session);
}

fn forget_unless(note: &Path, session: &str) {
    let noted = fs::read(note).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    if noted.is_some_and(|n| n["session"] != session) {
        let _ = fs::remove_file(note);
    }
}

/// `reaper wait claude-code PID`.
pub fn run(args: &[String]) -> Result<ExitCode, String> {
    let pid = match args {
        [host, pid] if host == HOST => pid.parse::<u32>().map_err(|_| format!("not a process id: {pid}"))?,
        _ => return Err("usage: reaper wait claude-code PID".into()),
    };
    let note = Store::default().limit_note(pid);
    // One waiter per Claude Code: one started alongside leaves.
    let Some(lock) = lock(&note) else { return Ok(ExitCode::SUCCESS) };
    if lock.try_lock().is_err() {
        return Ok(ExitCode::SUCCESS);
    }
    if let Some((_, name)) = process(pid) {
        wait(pid, &name, &note);
    }
    let _ = fs::remove_file(note.with_extension("lock"));
    Ok(ExitCode::SUCCESS)
}

/// Until the session the note names has been carried on, by reaper or by someone else, or Claude
/// Code is gone. Known by its name too, so a process that takes its id later is never typed into.
fn wait(pid: u32, name: &str, note: &Path) {
    let alive = || process(pid).is_some_and(|(_, now)| now == name);
    let started = now();
    // Gone, unless a refusal since has noted it again.
    let forget = |seen: &[u8]| {
        if fs::read(note).is_ok_and(|now| now == seen) {
            let _ = fs::remove_file(note);
        }
    };
    while alive() {
        let Ok(seen) = fs::read(note) else { return };
        let transcript =
            serde_json::from_slice::<Value>(&seen).ok().and_then(|n| n["transcript"].as_str().map(PathBuf::from));
        match transcript.as_deref().and_then(tail).as_deref().and_then(resets_at) {
            Some(at) if now() >= at + MARGIN_MS => {
                inject::send(pid, LIMIT_RESET);
                forget(&seen);
                return;
            }
            Some(_) => {}
            None if now() - started < GRACE_MS => {}
            None => {
                forget(&seen);
                return;
            }
        }
        thread::sleep(TICK);
    }
    let _ = fs::remove_file(note);
}

/// The end of the transcript at `path`, from its first whole line.
fn tail(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(if start > 0 { text.split_once('\n').map_or("", |(_, rest)| rest).to_string() } else { text.into_owned() })
}

/// When the usage limit that ended the transcript's latest turn resets, in ms: its latest
/// message is Claude Code's refusal, made before the reset it names. A refusal made after it is
/// out of date (Claude Code says to check it against the clock), and carrying on would only be
/// refused again.
fn resets_at(transcript: &str) -> Option<i64> {
    let latest = transcript
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|entry| matches!(entry["type"].as_str(), Some("user" | "assistant")))?;
    (latest["apiError"] == "usage_limit_reached").then_some(())?;
    let resets = (latest["apiErrorParams"]["rate_limit_info"]["resetsAt"].as_f64()? * 1000.0) as i64;
    let made = latest["timestamp"].as_str()?.parse::<jiff::Timestamp>().ok()?.as_millisecond();
    (resets > made).then_some(resets)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};

    use super::*;

    /// Claude Code's refusal, as its transcript has it, made at `made` ms for a limit resetting
    /// at `resets` s.
    fn refusal(made: i64, resets: i64) -> String {
        let made = jiff::Timestamp::from_millisecond(made).unwrap();
        json!({
            "type": "assistant", "timestamp": made.to_string(), "isApiErrorMessage": true, "error": "rate_limit",
            "apiError": "usage_limit_reached",
            "apiErrorParams": { "rate_limit_info": { "status": "rejected", "resetsAt": resets, "rateLimitType": "five_hour" } },
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "You've hit your 5-hour limit · resets 1:50am (America/Los_Angeles)" }] },
        })
        .to_string()
    }

    fn transcript(lines: &[String]) -> String {
        lines.join("\n") + "\n"
    }

    #[test]
    fn the_reset_counts_while_the_refusal_is_the_latest_word() {
        let (made, resets) = (1_796_436_000_000, 1_796_436_600);
        let asked = json!({ "type": "user", "message": { "role": "user", "content": "fix it" } }).to_string();
        let queued = json!({ "type": "queue-operation", "operation": "enqueue" }).to_string();
        let limited = transcript(&[asked.clone(), refusal(made, resets), queued.clone(), "{\"cut".into()]);
        assert_eq!(resets_at(&limited), Some(resets * 1000));
        // Someone asked again: they have it in hand, or it was refused again and that refusal counts.
        assert_eq!(resets_at(&transcript(&[refusal(made, resets), queued, asked])), None);
        // Refused after the time it names: carrying on would be refused again.
        assert_eq!(resets_at(&transcript(&[refusal(resets * 1000 + 5_000, resets)])), None);
        let other = json!({ "type": "assistant", "isApiErrorMessage": true, "error": "server_error", "apiError": "connection_failed" });
        assert_eq!(resets_at(&transcript(&[other.to_string()])), None);
    }

    #[test]
    fn once_the_limit_resets_the_waiter_says_so_and_leaves() {
        if !Path::new("/proc/self/fd/0").exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("reaper-limit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // A script under Claude Code's name stands in for it: it reads a line and says what it got.
        // Builtins only, so it stays the process the waiter knows (and a multicall coreutils, which
        // goes by the name it's run under, never comes into it).
        let claude = dir.join("claude");
        fs::write(&claude, "IFS= read -r line\nprintf '%s\\n' \"$line\"\n").unwrap();
        let mut reader = Command::new("sh").arg(&claude).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (pid, name) = (reader.id(), process(reader.id()).unwrap().1);
        let (log, note) = (dir.join("s1.jsonl"), dir.join("1.limit.json"));
        let noted = json!({ "session": "s1", "transcript": log }).to_string();

        // Reset two minutes ago.
        let ago = now() - 120_000;
        fs::write(&log, transcript(&[refusal(ago - 3_600_000, ago / 1000)])).unwrap();
        fs::write(&note, &noted).unwrap();
        forget_unless(&note, "s1");
        assert!(note.exists(), "the same session again (resumed, compacted): still waiting");
        // Another chat started in it: the note is gone, and the waiter leaves without a word.
        forget_unless(&note, "s2");
        wait(pid, &name, &note);

        fs::write(&note, &noted).unwrap();
        wait(pid, &name, &note);
        let mut got = String::new();
        BufReader::new(reader.stdout.take().unwrap()).read_line(&mut got).unwrap();
        let _ = reader.wait();
        assert_eq!(serde_json::from_str::<Value>(&got).unwrap()["message"]["content"], LIMIT_RESET);
        assert!(!note.exists(), "carried on: nothing left to wait for");
        let _ = fs::remove_dir_all(dir);
    }
}
