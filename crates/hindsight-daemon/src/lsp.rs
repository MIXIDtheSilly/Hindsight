//! `hindsight-daemon lsp`: a language server that counts your typing, for Zed.
//!
//! Zed gives extensions no way to watch edits, so the Zed extension (`adapters/zed`)
//! attaches this server to every language, and Zed tells it about each change to an open
//! file (`textDocument/didChange`). It offers no completions, hovers or diagnostics: it only
//! listens.
//!
//! It judges each change with the VS Code extension's rules (`crate::typing`), batches the
//! counts per file, and every 15 seconds, on save and on exit, stores them as editor
//! reports (`crate::editor::record`), straight into the daemon's database, the way `emit`
//! does. So edits count even while the daemon isn't running.
//!
//! It also remembers which lines you typed (`crate::typing::LineTracker`) and passes their
//! text to the daemon's `lines` reports, so a commit can tell your lines from the agent's.
//!
//! **Privacy:** Zed sends file contents to every language server. This one keeps a copy of
//! each open file in memory, to know how many characters an edit replaced and what the
//! lines you typed say, and never writes it anywhere. Like the VS Code extension, it
//! reports the file's path to the daemon, which hashes it and stores only counts, and the
//! lines you typed, which it key-hashes and keeps on this computer only.
//!
//! stdout carries the protocol and nothing else; diagnostics go to stderr, which Zed shows
//! in its language server log.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::{json, Value};

use crate::config::Config;
use crate::db::Db;
use crate::editor::{self, EditorReport, ReportKind};
use crate::typing::{visible_len, Change, EditBatch, KeystrokeCounter, LineEdit, LineTracker};

/// Edits are stored this often while you type, so consecutive ones stay within the daemon's
/// 35 second attention window.
const FLUSH_EVERY: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_secs(2);
/// Reports that couldn't be stored (the database busy) are retried until they are this old;
/// the daemon refuses older ones.
const MAX_REPORT_AGE_MS: i64 = 9 * 60_000;
/// The largest message read; a bigger one ends the server rather than eating memory.
const MAX_MESSAGE: usize = 256 * 1024 * 1024;

/// How positions count characters within a line: Zed and the LSP default count UTF-16 code
/// units; UTF-8 bytes when both sides agree on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16,
}

/// The byte offset of an LSP position in `text`. Past the end of a line means its end, past
/// the last line means the end of the text, as the protocol asks.
pub fn offset(text: &str, line: u64, character: u64, enc: Encoding) -> usize {
    let mut start = 0;
    for _ in 0..line {
        match text[start..].find('\n') {
            Some(i) => start += i + 1,
            None => return text.len(),
        }
    }
    let end = text[start..].find('\n').map_or(text.len(), |i| start + i);
    let mut units = 0u64;
    for (i, ch) in text[start..end].char_indices() {
        if units >= character {
            return start + i;
        }
        units += match enc {
            Encoding::Utf8 => ch.len_utf8() as u64,
            Encoding::Utf16 => ch.len_utf16() as u64,
        };
    }
    end
}

fn position(v: &Value) -> (u64, u64) {
    (
        v["line"].as_u64().unwrap_or(0),
        v["character"].as_u64().unwrap_or(0),
    )
}

/// Where one `contentChanges` entry lands in `text`, before it is applied, by line. `None`
/// for a change without a range: it replaces the whole text.
pub fn line_edit<'a>(text: &str, change: &'a Value, enc: Encoding) -> Option<LineEdit<'a>> {
    let range = change.get("range").filter(|r| r.is_object())?;
    let (sl, sc) = position(&range["start"]);
    let (el, ec) = position(&range["end"]);
    let mut s = offset(text, sl, sc, enc);
    let mut e = offset(text, el, ec, enc);
    if e < s {
        std::mem::swap(&mut s, &mut e);
    }
    let line_start = text[..s].rfind('\n').map_or(0, |i| i + 1);
    let line_end = text[e..].find('\n').map_or(text.len(), |i| e + i);
    let start_line = text[..s].matches('\n').count();
    Some(LineEdit {
        start_line,
        end_line: start_line + text[s..e].matches('\n').count(),
        text: change["text"].as_str().unwrap_or(""),
        replaced: text[s..e].chars().count(),
        around: Some((
            visible_len(&text[line_start..s]),
            visible_len(&text[e..line_end]),
        )),
    })
}

/// Apply one `contentChanges` entry to `text`, returning how many characters it replaced.
pub fn apply(text: &mut String, change: &Value, enc: Encoding) -> usize {
    let new = change["text"].as_str().unwrap_or("");
    let Some(range) = change.get("range").filter(|r| r.is_object()) else {
        let replaced = text.chars().count();
        *text = new.to_string();
        return replaced;
    };
    let (sl, sc) = position(&range["start"]);
    let (el, ec) = position(&range["end"]);
    let mut s = offset(text, sl, sc, enc);
    let mut e = offset(text, el, ec, enc);
    if e < s {
        std::mem::swap(&mut s, &mut e);
    }
    let replaced = text[s..e].chars().count();
    text.replace_range(s..e, new);
    replaced
}

/// The local path of a `file:` URI. Other schemes (untitled buffers, remote files) have none.
pub fn uri_path(uri: &str, windows: bool) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    // `file:///home/x`, or `file://host/share` (a UNC path, kept as `//host/share`).
    let path = match rest.find('/') {
        Some(0) => rest,
        Some(_) if windows => {
            return percent_decode(&format!("//{rest}")).map(|p| p.replace('/', "\\"))
        }
        _ => return None,
    };
    let path = percent_decode(path)?;
    if windows {
        // `/C:/Users/x` → `C:\Users\x`
        let p = path
            .strip_prefix('/')
            .filter(|p| p.as_bytes().get(1) == Some(&b':'))
            .unwrap_or(&path);
        return Some(p.replace('/', "\\"));
    }
    Some(path)
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The workspace folder holding `file`: the deepest one that contains it.
pub fn workspace_of<'a>(folders: &'a [String], file: &str, windows: bool) -> Option<&'a str> {
    let sep = if windows { '\\' } else { '/' };
    let norm = |s: &str| {
        if windows {
            s.to_lowercase()
        } else {
            s.to_string()
        }
    };
    let file = norm(file);
    folders
        .iter()
        .filter(|f| {
            let f = norm(f.trim_end_matches(sep));
            file.strip_prefix(&f)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(sep))
        })
        .max_by_key(|f| f.len())
        .map(String::as_str)
}

// ---- framing ---------------------------------------------------------------------------

/// Read one message. `None` at the end of the input.
fn read_message(r: &mut impl BufRead) -> Result<Option<Value>> {
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let header = line.trim_end();
        if header.is_empty() {
            if length.is_some() {
                break;
            }
            continue; // Stray blank line between messages.
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .context("bad Content-Length")?,
                );
            }
        }
    }
    let length = length.unwrap_or(0);
    anyhow::ensure!(
        length <= MAX_MESSAGE,
        "message of {length} bytes is too large"
    );
    let mut body = vec![0; length];
    r.read_exact(&mut body)?;
    // A message we can't parse is skipped, not fatal.
    Ok(Some(serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

fn write_message(w: &mut impl Write, v: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(v)?;
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()
}

// ---- the server ------------------------------------------------------------------------

struct Doc {
    text: String,
    counter: KeystrokeCounter,
    lines: LineTracker,
}

/// Stores reports in the daemon's database, opened on first use.
struct Store {
    cfg: Config,
    db: Option<Db>,
    /// Reports the database couldn't take yet.
    retry: Vec<EditorReport>,
}

impl Store {
    fn save(&mut self, mut reports: Vec<EditorReport>) {
        reports.append(&mut self.retry);
        let cutoff = Utc::now().timestamp_millis() - MAX_REPORT_AGE_MS;
        reports.retain(|r| r.ts.is_some_and(|t| t >= cutoff));
        if reports.is_empty() {
            return;
        }
        if self.db.is_none() {
            match Db::open(&self.cfg.db_path()) {
                Ok(db) => self.db = Some(db),
                Err(e) => {
                    eprintln!(
                        "hindsight: can't open {}: {e:#}",
                        self.cfg.db_path().display()
                    );
                    self.retry = reports;
                    return;
                }
            }
        }
        let Some(db) = &self.db else { return };
        for chunk in reports.chunks(editor::MAX_REPORTS) {
            match editor::record(db, chunk, Utc::now()) {
                // So the language server log shows it working. Counts only, no paths.
                Ok(n) => {
                    let typed: u64 = chunk.iter().map(|r| u64::from(r.typed_chars)).sum();
                    let other: u64 = chunk.iter().map(|r| u64::from(r.other_chars)).sum();
                    let s = if n == 1 { "" } else { "s" };
                    eprintln!("hindsight: recorded {n} edit{s}: {typed} typed, {other} other");
                }
                // Refused: retrying wouldn't help.
                Err(e) if e.0.is_client_error() => {
                    eprintln!("hindsight: {} report(s) refused: {}", chunk.len(), e.1);
                }
                Err(_) => {
                    eprintln!(
                        "hindsight: database busy; will retry {} report(s)",
                        chunk.len()
                    );
                    self.retry.extend(chunk.iter().map(clone_report));
                }
            }
        }
    }
}

fn clone_report(r: &EditorReport) -> EditorReport {
    EditorReport {
        kind: r.kind,
        ts: r.ts,
        file: r.file.clone(),
        workspace: r.workspace.clone(),
        typed_chars: r.typed_chars,
        other_chars: r.other_chars,
        deleted_keys: r.deleted_keys,
        app: r.app.clone(),
        lines: r.lines.clone(),
    }
}

struct Server {
    encoding: Encoding,
    folders: Vec<String>,
    docs: HashMap<String, Doc>,
    batch: EditBatch,
    store: Store,
    last_flush: Instant,
    shutting_down: bool,
}

/// What handling a message asks of the loop.
enum Next {
    Continue,
    Exit,
}

impl Server {
    fn flush(&mut self) {
        self.last_flush = Instant::now();
        let mut reports = self.batch.drain();
        reports.extend(self.typed_lines());
        if !reports.is_empty() || !self.store.retry.is_empty() {
            self.store.save(reports);
        }
    }

    fn initialize(&mut self, params: &Value) -> Value {
        let offered = &params["capabilities"]["general"]["positionEncodings"];
        let utf8 = offered
            .as_array()
            .is_some_and(|a| a.iter().any(|e| e == "utf-8"));
        self.encoding = if utf8 {
            Encoding::Utf8
        } else {
            Encoding::Utf16
        };
        let windows = cfg!(windows);
        let mut folders: Vec<String> = params["workspaceFolders"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f["uri"].as_str())
            .filter_map(|u| uri_path(u, windows))
            .collect();
        if folders.is_empty() {
            folders.extend(
                params["rootUri"]
                    .as_str()
                    .and_then(|u| uri_path(u, windows))
                    .or_else(|| params["rootPath"].as_str().map(str::to_string)),
            );
        }
        self.folders = folders;
        json!({
            "capabilities": {
                "positionEncoding": if utf8 { "utf-8" } else { "utf-16" },
                "textDocumentSync": {
                    "openClose": true,
                    "change": 2, // incremental
                    "save": { "includeText": false },
                },
            },
            "serverInfo": { "name": "hindsight", "version": env!("CARGO_PKG_VERSION") },
        })
    }

    /// A `lines` report for each open file with lines you typed since the last one.
    fn typed_lines(&mut self) -> Vec<EditorReport> {
        let windows = cfg!(windows);
        let now = Utc::now().timestamp_millis();
        let mut out = Vec::new();
        for (uri, doc) in &mut self.docs {
            if doc.lines.is_empty() {
                continue;
            }
            let text: Vec<&str> = doc
                .text
                .split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .collect();
            let lines = doc.lines.take_typed(|i| text.get(i).copied());
            if lines.is_empty() {
                continue;
            }
            let file = uri_path(uri, windows);
            let workspace = file
                .as_deref()
                .and_then(|f| workspace_of(&self.folders, f, windows))
                .map(str::to_string);
            out.push(EditorReport {
                kind: ReportKind::Lines,
                ts: Some(now),
                file,
                workspace,
                typed_chars: 0,
                other_chars: 0,
                deleted_keys: None,
                app: None,
                lines,
            });
        }
        out
    }

    fn did_change(&mut self, params: &Value) {
        let Some(uri) = params["textDocument"]["uri"].as_str() else {
            return;
        };
        // Opened before we were told (shouldn't happen): nothing to measure against.
        let Some(doc) = self.docs.get_mut(uri) else {
            return;
        };
        let changes = params["contentChanges"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut edits = Vec::with_capacity(changes.len());
        let replaced: Vec<usize> = changes
            .iter()
            .map(|c| {
                edits.push(line_edit(&doc.text, c, self.encoding));
                apply(&mut doc.text, c, self.encoding)
            })
            .collect();
        let changes: Vec<Change> = changes
            .iter()
            .zip(replaced)
            .map(|(c, replaced)| Change {
                text: c["text"].as_str().unwrap_or(""),
                replaced,
            })
            .collect();
        let now = Utc::now().timestamp_millis();
        let counts = doc.counter.add(&changes, now);
        for edit in &edits {
            match edit {
                Some(e) => doc.lines.apply(e, counts.typed > 0),
                None => doc.lines.clear(),
            }
        }
        let windows = cfg!(windows);
        let file = uri_path(uri, windows);
        let workspace = file
            .as_deref()
            .and_then(|f| workspace_of(&self.folders, f, windows));
        self.batch.add(uri, file.as_deref(), workspace, counts, now);
    }

    /// Handle one message; `out` receives any response.
    fn handle(&mut self, msg: &Value, out: &mut impl Write) -> io::Result<Next> {
        let method = msg["method"].as_str();
        let id = msg.get("id").filter(|id| !id.is_null());
        let params = &msg["params"];
        let reply = |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
        match (method, id) {
            (Some("initialize"), Some(_)) => {
                let result = self.initialize(params);
                write_message(out, &reply(result))?;
            }
            (Some("shutdown"), Some(_)) => {
                self.flush();
                self.shutting_down = true;
                write_message(out, &reply(Value::Null))?;
            }
            (Some("exit"), None) => {
                self.flush();
                return Ok(Next::Exit);
            }
            (Some("textDocument/didOpen"), None) => {
                let doc = &params["textDocument"];
                if let (Some(uri), Some(text)) = (doc["uri"].as_str(), doc["text"].as_str()) {
                    if uri.starts_with("file:") {
                        self.docs.insert(
                            uri.to_string(),
                            Doc {
                                text: text.to_string(),
                                counter: KeystrokeCounter::default(),
                                lines: LineTracker::default(),
                            },
                        );
                    }
                }
            }
            (Some("textDocument/didChange"), None) => self.did_change(params),
            (Some("textDocument/didSave"), None) => self.flush(),
            (Some("textDocument/didClose"), None) => {
                if let Some(uri) = params["textDocument"]["uri"].as_str() {
                    self.docs.remove(uri);
                }
            }
            // Any other request: we offer nothing else.
            (Some(m), Some(id)) => write_message(
                out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": if self.shutting_down { -32600 } else { -32601 },
                        "message": format!("hindsight doesn't handle {m}"),
                    },
                }),
            )?,
            // Other notifications, and replies to requests we never make.
            _ => {}
        }
        Ok(Next::Continue)
    }
}

/// Serve the protocol on stdin/stdout until the editor says `exit` or closes stdin.
pub fn run(cfg: Config) -> Result<()> {
    eprintln!(
        "hindsight {}: counting typing into {}",
        env!("CARGO_PKG_VERSION"),
        cfg.db_path().display()
    );
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        let mut stdin = io::BufReader::new(io::stdin().lock());
        loop {
            match read_message(&mut stdin) {
                Ok(Some(msg)) => {
                    if tx.send(msg).is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(e) => {
                    eprintln!("hindsight: reading from the editor: {e:#}");
                    return;
                }
            }
        }
    });

    let mut server = Server {
        encoding: Encoding::Utf16,
        folders: Vec::new(),
        docs: HashMap::new(),
        batch: EditBatch::default(),
        store: Store {
            cfg,
            db: None,
            retry: Vec::new(),
        },
        last_flush: Instant::now(),
        shutting_down: false,
    };
    let mut stdout = io::stdout().lock();
    loop {
        match rx.recv_timeout(TICK) {
            Ok(msg) => {
                if let Next::Exit = server.handle(&msg, &mut stdout)? {
                    return Ok(());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                server.flush();
                return Ok(());
            }
        }
        if server.last_flush.elapsed() >= FLUSH_EVERY {
            server.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_count_utf16_units_or_bytes() {
        let text = "fn main() {\n    let é = \"😀\";\n}\n";
        assert_eq!(offset(text, 0, 3, Encoding::Utf16), 3);
        assert_eq!(offset(text, 1, 4, Encoding::Utf16), 16);
        // After `let é = "` the emoji takes two UTF-16 units, four bytes.
        let line1 = 12;
        assert_eq!(offset(text, 1, 13, Encoding::Utf16), line1 + 14);
        assert_eq!(offset(text, 1, 15, Encoding::Utf16), line1 + 18);
        assert_eq!(offset(text, 1, 18, Encoding::Utf8), line1 + 18);
        // Past the end of the line, or of the text.
        assert_eq!(offset(text, 0, 99, Encoding::Utf16), 11);
        assert_eq!(offset(text, 99, 0, Encoding::Utf16), text.len());
    }

    #[test]
    fn incremental_changes_apply_and_measure_what_they_replace() {
        let mut text = "hello\nworld\n".to_string();
        let typed = json!({"range": {"start": {"line": 1, "character": 5}, "end": {"line": 1, "character": 5}}, "text": "!"});
        assert_eq!(apply(&mut text, &typed, Encoding::Utf16), 0);
        assert_eq!(text, "hello\nworld!\n");
        let across = json!({"range": {"start": {"line": 0, "character": 2}, "end": {"line": 1, "character": 2}}, "text": "y"});
        assert_eq!(apply(&mut text, &across, Encoding::Utf16), 6);
        assert_eq!(text, "heyrld!\n");
        let full = json!({"text": "new"});
        assert_eq!(apply(&mut text, &full, Encoding::Utf16), 8);
        assert_eq!(text, "new");
    }

    #[test]
    fn file_uris_become_paths() {
        assert_eq!(
            uri_path("file:///home/me/My%20Code/a.rs", false).as_deref(),
            Some("/home/me/My Code/a.rs")
        );
        assert_eq!(
            uri_path("file:///c%3A/Users/me/a.rs", true).as_deref(),
            Some(r"c:\Users\me\a.rs")
        );
        assert_eq!(
            uri_path("file:///C:/Users/me/a.rs", true).as_deref(),
            Some(r"C:\Users\me\a.rs")
        );
        assert_eq!(uri_path("untitled:Untitled-1", false), None);
    }

    #[test]
    fn the_workspace_is_the_deepest_folder_holding_the_file() {
        let folders = vec!["/home/me/code".to_string(), "/home/me/code/app".to_string()];
        assert_eq!(
            workspace_of(&folders, "/home/me/code/app/src/a.rs", false),
            Some("/home/me/code/app")
        );
        assert_eq!(
            workspace_of(&folders, "/home/me/code/lib.rs", false),
            Some("/home/me/code")
        );
        assert_eq!(workspace_of(&folders, "/home/me/codex/a.rs", false), None);
    }

    fn frame(v: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        write_message(&mut out, v).unwrap();
        out
    }

    #[test]
    fn messages_round_trip_through_the_framing() {
        let a = json!({"jsonrpc": "2.0", "method": "initialized", "params": {}});
        let b = json!({"jsonrpc": "2.0", "id": 1, "method": "shutdown"});
        let mut bytes = frame(&a);
        bytes.extend(frame(&b));
        let mut r = io::Cursor::new(bytes);
        assert_eq!(read_message(&mut r).unwrap(), Some(a));
        assert_eq!(read_message(&mut r).unwrap(), Some(b));
        assert_eq!(read_message(&mut r).unwrap(), None);
    }

    fn server() -> Server {
        let dir = std::env::temp_dir().join(format!("hs-lsp-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        Server {
            encoding: Encoding::Utf16,
            folders: Vec::new(),
            docs: HashMap::new(),
            batch: EditBatch::default(),
            store: Store {
                cfg: Config {
                    data_dir: dir,
                    port: 0,
                    server_url: String::new(),
                },
                db: None,
                retry: Vec::new(),
            },
            last_flush: Instant::now(),
            shutting_down: false,
        }
    }

    fn notify(s: &mut Server, method: &str, params: Value) {
        let mut out = Vec::new();
        s.handle(
            &json!({"jsonrpc": "2.0", "method": method, "params": params}),
            &mut out,
        )
        .unwrap();
        assert!(out.is_empty(), "a notification got a reply");
    }

    #[test]
    fn typing_in_zed_is_stored_as_an_edit() {
        let mut s = server();
        let mut out = Vec::new();
        s.handle(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "capabilities": {"general": {"positionEncodings": ["utf-16"]}},
                "workspaceFolders": [{"uri": "file:///home/me/notes", "name": "notes"}],
            }}),
            &mut out,
        )
        .unwrap();
        let reply = String::from_utf8(out).unwrap();
        assert!(reply.contains("\"positionEncoding\":\"utf-16\""));
        assert!(reply.contains("\"change\":2"));
        let notes = if cfg!(windows) {
            r"\home\me\notes"
        } else {
            "/home/me/notes"
        };
        assert_eq!(s.folders, vec![notes.to_string()]);

        let uri = "file:///home/me/notes/todo.md";
        notify(
            &mut s,
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "markdown", "version": 0, "text": "# Todo\n"}}),
        );
        for (i, ch) in "- milk".chars().enumerate() {
            let pos = json!({"line": 1, "character": i});
            notify(
                &mut s,
                "textDocument/didChange",
                json!({
                    "textDocument": {"uri": uri, "version": i + 1},
                    "contentChanges": [{"range": {"start": pos, "end": pos}, "text": ch.to_string()}],
                }),
            );
        }
        // A paste: not typing.
        let pos = json!({"line": 1, "character": 6});
        notify(
            &mut s,
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": 9},
                "contentChanges": [{"range": {"start": pos, "end": pos}, "text": " and eggs"}],
            }),
        );
        assert_eq!(s.docs[uri].text, "# Todo\n- milk and eggs");
        // Mostly pasted: not a line you typed.
        assert!(s.typed_lines().is_empty());

        let reports = s.batch.drain();
        assert_eq!(reports.len(), 1);
        assert_eq!((reports[0].typed_chars, reports[0].other_chars), (6, 9));
        assert_eq!(reports[0].workspace.as_deref(), Some(notes));

        s.store.save(reports);
        assert!(s.store.retry.is_empty());
        let db = s.store.db.as_ref().unwrap();
        assert_eq!(
            db.recent_project(Utc::now() - chrono::Duration::minutes(5))
                .unwrap()
                .as_deref(),
            Some("notes")
        );
        let _ = std::fs::remove_dir_all(&s.store.cfg.data_dir);
    }

    #[test]
    fn lines_typed_in_zed_are_reported_with_their_text() {
        let mut s = server();
        let uri = "file:///home/me/notes/main.rs";
        notify(
            &mut s,
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "rust", "version": 0, "text": "fn main() {\n}\n"}}),
        );
        let typed = "let typed_in_zed = 1;";
        // Enter after `{`, then the line one key at a time.
        let mut version = 1;
        let mut change = |s: &mut Server, line: u64, ch: u64, text: &str| {
            let pos = json!({"line": line, "character": ch});
            version += 1;
            notify(
                s,
                "textDocument/didChange",
                json!({
                    "textDocument": {"uri": uri, "version": version},
                    "contentChanges": [{"range": {"start": pos, "end": pos}, "text": text}],
                }),
            );
        };
        change(&mut s, 0, 11, "\n    ");
        for (i, ch) in typed.chars().enumerate() {
            change(&mut s, 1, 4 + i as u64, &ch.to_string());
        }
        // The agent adds a line below it, which isn't yours.
        change(&mut s, 2, 0, "    let the_agent_wrote = 2;\n");
        assert_eq!(
            s.docs[uri].text,
            format!("fn main() {{\n    {typed}\n    let the_agent_wrote = 2;\n}}\n")
        );
        let reports = s.typed_lines();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].kind, ReportKind::Lines);
        assert_eq!(reports[0].lines, [typed]);
        // Reported once.
        assert!(s.typed_lines().is_empty());
    }

    #[test]
    fn unknown_requests_get_an_error_and_exit_ends_the_loop() {
        let mut s = server();
        let mut out = Vec::new();
        s.handle(
            &json!({"jsonrpc": "2.0", "id": 7, "method": "textDocument/hover", "params": {}}),
            &mut out,
        )
        .unwrap();
        assert!(String::from_utf8(out).unwrap().contains("-32601"));
        let mut out = Vec::new();
        assert!(matches!(
            s.handle(&json!({"jsonrpc": "2.0", "method": "exit"}), &mut out)
                .unwrap(),
            Next::Exit
        ));
    }
}
