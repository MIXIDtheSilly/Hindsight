//! Codex: its CLI, desktop app and editor extension, through the hooks in Codex's
//! `hooks.json` (installed by `connect`).
//!
//! The hooks use Claude Code's event and field names, so `hook::map_hook` turns them into
//! events. What differs is the tokens. Codex's transcript "isn't a stable interface", but
//! every model request ends with a `PostModelRequest` hook carrying that request's
//! `token_usage`, so the daemon adds them up per run (in the db's key-value table) and puts
//! the total on the run's end: `Stop`, or `Interrupt` when you stop it.
//!
//! A headless `codex exec` runs the same hooks (once they're trusted), and so does a session
//! an app forks off to ask the model something itself. Their prompts come from a program,
//! not from you, so they start runs but aren't prompts: see [`prompt_is_headless`].
//!
//! **Privacy:** only the token counts and the model id are read from these hooks, and only
//! the session's `source` from the first line of its transcript.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use anyhow::Result;
use hindsight_core::pricing::Tokens;
use serde_json::Value;

use crate::db::Db;
use crate::hook::HookInput;

/// Most bytes read for the transcript's first line, which carries the base instructions
/// (about 22 kB in Codex 0.172).
const MAX_FIRST_LINE: u64 = 1024 * 1024;

/// Whether a prompt was sent by a program rather than typed, from the hook's
/// `transcript_path`. Codex keeps no transcript of a session nobody will come back to, and
/// says so with a null path: `codex exec --ephemeral` (T3 Code's titles, commit messages and
/// branch names) and `thread/sample`, which an app forks off a chat to ask the model
/// something on its own (T3 Code's prompt suggestions, after every turn, each in a new
/// session). A chat you type into has one, with one exception: the CLI's temporary side
/// chat (`/side`, unless saved) is ephemeral too, so its prompts aren't counted. Nothing in
/// the hook tells it from a program's, and missing those beats counting dozens a day that
/// nobody typed. Otherwise see [`is_headless`].
pub fn prompt_is_headless(transcript: Option<&str>) -> bool {
    match transcript.filter(|p| !p.is_empty()) {
        None => true,
        Some(p) => is_headless(Path::new(p)),
    }
}

/// Whether the session is a headless `codex exec`. No hook field or environment variable
/// says so, but Codex starts every transcript with a `session_meta` line whose `source` is
/// `exec` for `codex exec` (`originator: codex_exec`), and `cli` or `vscode` for the
/// terminal UI, the desktop app and the editor extension. Codex writes it itself; the hook
/// payload only says where the file is. An unreadable transcript counts as attended.
pub fn is_headless(transcript: &Path) -> bool {
    let Ok(file) = std::fs::File::open(transcript) else {
        return false;
    };
    let mut line = String::new();
    if BufReader::new(file.take(MAX_FIRST_LINE))
        .read_line(&mut line)
        .is_err()
    {
        return false;
    }
    is_exec_session(&line)
}

/// Whether a transcript's first line is the `session_meta` of a `codex exec` session. A
/// subagent's session has `{"subagent": ...}` as its source, which isn't `exec`.
fn is_exec_session(line: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    v["type"] == "session_meta" && v["payload"]["source"] == "exec"
}

/// The tokens one model request used, from its `token_usage`. Codex counts cached input
/// inside `input_tokens` (OpenAI's convention) and reasoning inside `output_tokens`, while
/// [`Tokens::input`] excludes cache reads, as Anthropic counts them.
pub fn usage(v: &Value) -> Tokens {
    let n = |key: &str| v.get(key).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = n("cached_input_tokens");
    Tokens {
        input: n("input_tokens").saturating_sub(cache_read),
        output: n("output_tokens"),
        cache_read,
        cache_write: n("cache_write_input_tokens"),
    }
}

/// Where a session's running totals are kept.
fn session_prefix(session_hash: Option<&str>) -> String {
    format!("codex_usage:{}:", session_hash.unwrap_or("none"))
}

/// The key a running total is kept under. The main agent's is per turn, because the hooks
/// of a request you cancelled and of the `Interrupt` run at the same moment: a late request
/// then can't add to the next run. A subagent's is per subagent: Codex 0.172 runs only
/// `PostModelRequest` (and `PostToolUse`) for a subagent, under the session that spawned it
/// but in a turn of its own, and never a `Stop`, so its tokens go to the run that spawned it.
fn key(session_hash: Option<&str>, input: &HookInput) -> String {
    let prefix = session_prefix(session_hash);
    match input.agent_id.as_deref() {
        Some(agent) => format!("{prefix}sub:{agent}"),
        None => format!(
            "{prefix}{}:main",
            input.turn_id.as_deref().unwrap_or("none")
        ),
    }
}

fn encode(t: &Tokens) -> String {
    format!(
        "{},{},{},{}",
        t.input, t.output, t.cache_read, t.cache_write
    )
}

fn decode(s: &str) -> Tokens {
    let mut n = s.split(',').map(|p| p.trim().parse::<u64>().unwrap_or(0));
    let mut next = || n.next().unwrap_or(0);
    Tokens {
        input: next(),
        output: next(),
        cache_read: next(),
        cache_write: next(),
    }
}

/// `PostModelRequest`: add this request's tokens to the run's total.
pub fn add_request(db: &Db, session_hash: Option<&str>, input: &HookInput) -> Result<()> {
    let Some(u) = input.token_usage.as_ref().map(usage) else {
        return Ok(());
    };
    if u.total() == 0 {
        return Ok(());
    }
    let key = key(session_hash, input);
    let mut total = db.kv_get(&key)?.as_deref().map(decode).unwrap_or_default();
    total.add(&u);
    db.kv_set(&key, &encode(&total))
}

/// `Stop` or `Interrupt`: the run's total, which is then forgotten. The main agent's run
/// also takes its subagents' tokens (including a subagent's from an earlier turn that was
/// still working when that turn ended), and drops what's left of earlier turns: requests
/// that landed after you stopped them.
pub fn take_run(db: &Db, session_hash: Option<&str>, input: &HookInput) -> Result<Tokens> {
    let key = key(session_hash, input);
    if input.agent_id.is_some() {
        let Some(total) = db.kv_get(&key)? else {
            return Ok(Tokens::default());
        };
        db.kv_delete(&key)?;
        return Ok(decode(&total));
    }
    let subagents = format!("{}sub:", session_prefix(session_hash));
    let mut run = Tokens::default();
    for (k, v) in db.kv_take_prefix(&session_prefix(session_hash))? {
        if k == key || k.starts_with(&subagents) {
            run.add(&decode(&v));
        }
    }
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cached_input_is_taken_out_of_input() {
        let t = usage(&json!({
            "input_tokens": 15484, "cached_input_tokens": 12288,
            "cache_write_input_tokens": 0, "output_tokens": 298,
            "reasoning_output_tokens": 20, "total_tokens": 15782
        }));
        assert_eq!(
            t,
            Tokens {
                input: 3196,
                output: 298,
                cache_read: 12288,
                cache_write: 0
            }
        );
        assert_eq!(t.total(), 15782);
    }

    #[test]
    fn odd_usage_counts_as_nothing_rather_than_failing() {
        assert_eq!(usage(&json!({"input_tokens": "lots"})), Tokens::default());
        assert_eq!(usage(&json!(null)), Tokens::default());
        // More cached than input would underflow; it counts as no plain input.
        assert_eq!(
            usage(&json!({"input_tokens": 5, "cached_input_tokens": 9})).input,
            0
        );
    }

    fn request(turn: &str, agent: Option<&str>, input: u64, output: u64) -> HookInput {
        HookInput {
            hook_event_name: Some("PostModelRequest".into()),
            turn_id: Some(turn.into()),
            agent_id: agent.map(str::to_string),
            token_usage: Some(json!({"input_tokens": input, "output_tokens": output})),
            ..HookInput::default()
        }
    }

    fn end(turn: &str) -> HookInput {
        HookInput {
            hook_event_name: Some("Stop".into()),
            turn_id: Some(turn.into()),
            ..HookInput::default()
        }
    }

    #[test]
    fn a_runs_requests_add_up_and_are_forgotten_once_it_ends() {
        let db = Db::open_in_memory().unwrap();
        let s = Some("session");
        add_request(&db, s, &request("t1", None, 100, 10)).unwrap();
        add_request(&db, s, &request("t1", None, 50, 5)).unwrap();
        add_request(&db, Some("other"), &request("t9", None, 1000, 1000)).unwrap();
        let run = take_run(&db, s, &end("t1")).unwrap();
        assert_eq!((run.input, run.output), (150, 15));
        assert_eq!(take_run(&db, s, &end("t1")).unwrap(), Tokens::default());
        // Another session is counted apart.
        assert_eq!(
            take_run(&db, Some("other"), &end("t9")).unwrap().input,
            1000
        );
    }

    #[test]
    fn a_subagents_tokens_go_to_the_run_that_spawned_it() {
        let db = Db::open_in_memory().unwrap();
        let s = Some("session");
        // As Codex 0.172 sends them: the subagent in a turn of its own, and no `Stop` for it.
        add_request(&db, s, &request("t1", None, 100, 10)).unwrap();
        add_request(&db, s, &request("sub-turn", Some("sub-1"), 7, 7)).unwrap();
        add_request(&db, s, &request("sub-turn-2", Some("sub-2"), 3, 3)).unwrap();
        let run = take_run(&db, s, &end("t1")).unwrap();
        assert_eq!((run.input, run.output), (110, 20));

        // A subagent still working when its run ended counts toward the next one.
        add_request(&db, s, &request("sub-turn", Some("sub-1"), 5, 5)).unwrap();
        add_request(&db, s, &request("t2", None, 1, 1)).unwrap();
        assert_eq!(take_run(&db, s, &end("t2")).unwrap().input, 6);

        // Should Codex ever end a subagent's run itself, that run takes only its own.
        add_request(&db, s, &request("sub-turn", Some("sub-1"), 4, 4)).unwrap();
        add_request(&db, s, &request("t3", None, 2, 2)).unwrap();
        let sub = HookInput {
            agent_id: Some("sub-1".into()),
            ..end("sub-turn")
        };
        assert_eq!(take_run(&db, s, &sub).unwrap().input, 4);
        assert_eq!(take_run(&db, s, &end("t3")).unwrap().input, 2);
    }

    #[test]
    fn a_request_that_lands_after_you_stopped_the_run_is_not_the_next_ones() {
        let db = Db::open_in_memory().unwrap();
        let s = Some("session");
        add_request(&db, s, &request("t1", None, 100, 10)).unwrap();
        take_run(&db, s, &end("t1")).unwrap(); // Interrupt
        add_request(&db, s, &request("t1", None, 40, 4)).unwrap(); // its cancelled request
        add_request(&db, s, &request("t2", None, 9, 1)).unwrap();
        let next = take_run(&db, s, &end("t2")).unwrap();
        assert_eq!((next.input, next.output), (9, 1));
    }

    #[test]
    fn only_a_codex_exec_session_is_headless() {
        // First lines as Codex 0.172 writes them (instructions shortened).
        let exec = r#"{"timestamp":"2026-11-29T01:53:49.000Z","type":"session_meta","payload":{"session_id":"01a2","originator":"codex_exec","cli_version":"0.172.0","source":"exec","thread_source":"user","base_instructions":{"text":"You are Codex"}}}"#;
        let app =
            r#"{"type":"session_meta","payload":{"originator":"Codex Desktop","source":"vscode"}}"#;
        let subagent = r#"{"type":"session_meta","payload":{"originator":"Codex Desktop","source":{"subagent":{"other":"guardian"}}}}"#;
        assert!(is_exec_session(exec));
        assert!(!is_exec_session(app));
        assert!(!is_exec_session(subagent));
        assert!(!is_exec_session(
            r#"{"type":"response_item","payload":{"source":"exec"}}"#
        ));
        assert!(!is_exec_session("not json"));

        let dir = std::env::temp_dir().join(format!("hindsight-codex-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout.jsonl");
        std::fs::write(&path, format!("{exec}\n{{\"type\":\"turn_context\"}}\n")).unwrap();
        assert!(is_headless(&path));
        std::fs::write(&path, format!("{app}\n")).unwrap();
        assert!(!is_headless(&path));
        assert!(!is_headless(&dir.join("missing.jsonl")));

        // A prompt in a session with no transcript (`codex exec --ephemeral`, an app's
        // `thread/sample`) was sent by a program. One in a chat with a transcript wasn't,
        // even before Codex has written the file, unless it's a `codex exec`.
        assert!(prompt_is_headless(None));
        assert!(prompt_is_headless(Some("")));
        assert!(!prompt_is_headless(Some(
            &dir.join("missing.jsonl").to_string_lossy()
        )));
        std::fs::write(&path, format!("{app}\n")).unwrap();
        assert!(!prompt_is_headless(Some(&path.to_string_lossy())));
        std::fs::write(&path, format!("{exec}\n")).unwrap();
        assert!(prompt_is_headless(Some(&path.to_string_lossy())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn totals_survive_the_round_trip_through_the_key_value_table() {
        let t = Tokens {
            input: 1,
            output: 22,
            cache_read: 333,
            cache_write: 4444,
        };
        assert_eq!(decode(&encode(&t)), t);
        assert_eq!(decode("garbage"), Tokens::default());
    }
}
