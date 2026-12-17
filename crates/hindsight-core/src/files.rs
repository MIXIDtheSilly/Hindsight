//! Time per file: which file each credited second went to, so a reviewer can see where the
//! time was spent.
//!
//! A credited second goes to the file last touched in its project, if that was at most
//! [`FILE_STALE_SECS`] before: by you in the editor (an edit, a review, opening it to read)
//! or by the agent (a tool call naming it, [`crate::EventMeta::file_path`]). The next file
//! touched in the project takes over from there. Time with no file touched recently goes to
//! no file (`path: None`).
//!
//! This only splits time that [`crate::attention`] already credited, and never changes it:
//! a project's files, with its time on no file, add up to its credited time.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::attention::{CreditKind, CreditedInterval};
use crate::event::{Event, EventKind};

/// How long touching a file keeps the time on it, unless another file is touched first.
/// The same as the reach of a contribution: long enough to read the agent's change and
/// think about it.
pub const FILE_STALE_SECS: i64 = 5 * 60;

/// Credited time on one file of a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTime {
    pub project: Option<String>,
    /// Relative to the project's root, `/` between folders. `None` for the project's time
    /// with no file touched recently.
    pub path: Option<String>,
    pub hands_on_s: u64,
    pub watching_s: u64,
}

impl FileTime {
    pub fn total_s(&self) -> u64 {
        self.hands_on_s + self.watching_s
    }
}

/// Whether `e` says which file was being worked on.
fn touched_file(e: &Event) -> Option<&str> {
    let kind = matches!(
        e.kind,
        EventKind::ToolUsed | EventKind::EditorActivity | EventKind::DiffReviewed
    );
    kind.then_some(e.meta.file_path.as_deref()).flatten()
}

/// `(start, end, path)` in milliseconds, sorted and disjoint: each file touched holds the
/// time until the next one is touched, or for at most [`FILE_STALE_SECS`].
type Stretch<'a> = (i64, i64, &'a str);

fn stretches(mut touches: Vec<(i64, &str)>) -> Vec<Stretch<'_>> {
    touches.sort_by_key(|&(t, _)| t);
    let stale = FILE_STALE_SECS * 1000;
    let mut out = Vec::with_capacity(touches.len());
    for (i, &(t, path)) in touches.iter().enumerate() {
        let next = touches.get(i + 1).map_or(i64::MAX, |&(u, _)| u);
        let end = t.saturating_add(stale).min(next);
        if end > t {
            out.push((t, end, path));
        }
    }
    out
}

/// (project, path) -> (hands-on ms, watching ms).
type Totals<'a> = HashMap<(Option<&'a str>, Option<&'a str>), (i64, i64)>;

/// Credited time per file, within `[from, to)`: `credited` (from
/// [`crate::attention::credit`] over `events`) split by the files touched in `events`.
/// Most time first within each project; projects sorted by name.
pub fn file_time<'a>(
    events: impl IntoIterator<Item = &'a Event>,
    credited: &[CreditedInterval],
    (from, to): (DateTime<Utc>, DateTime<Utc>),
) -> Vec<FileTime> {
    let mut touches: HashMap<Option<&str>, Vec<(i64, &str)>> = HashMap::new();
    for e in events {
        if let Some(path) = touched_file(e) {
            touches
                .entry(e.project.as_deref())
                .or_default()
                .push((e.ts.timestamp_millis(), path));
        }
    }
    let stretches: HashMap<Option<&str>, Vec<Stretch>> = touches
        .into_iter()
        .map(|(project, t)| (project, stretches(t)))
        .collect();

    let mut acc: Totals = HashMap::new();
    let (lo, hi) = (from.timestamp_millis(), to.timestamp_millis());
    for iv in credited {
        let (s, e) = (
            iv.start.timestamp_millis().max(lo),
            iv.end.timestamp_millis().min(hi),
        );
        if e <= s {
            continue;
        }
        let project = iv.project.as_deref();
        let mut add = |path: Option<&'a str>, ms: i64| {
            let slot = acc.entry((project, path)).or_default();
            match iv.kind {
                CreditKind::HandsOn => slot.0 += ms,
                CreditKind::Watching => slot.1 += ms,
            }
        };
        let mut on_files = 0;
        if let Some(list) = stretches.get(&project) {
            let first = list.partition_point(|&(_, end, _)| end <= s);
            for &(start, end, path) in list[first..].iter().take_while(|&&(start, ..)| start < e) {
                let ms = end.min(e) - start.max(s);
                if ms > 0 {
                    add(Some(path), ms);
                    on_files += ms;
                }
            }
        }
        if e - s > on_files {
            add(None, e - s - on_files);
        }
    }

    let secs = |ms: i64| ((ms.max(0) + 500) / 1000) as u64;
    let mut out: Vec<FileTime> = acc
        .into_iter()
        .map(|((project, path), (h, w))| FileTime {
            project: project.map(str::to_string),
            path: path.map(str::to_string),
            hands_on_s: secs(h),
            watching_s: secs(w),
        })
        .filter(|f| f.total_s() > 0)
        .collect();
    out.sort_by(|a, b| {
        a.project
            .cmp(&b.project)
            .then(b.total_s().cmp(&a.total_s()))
            .then(a.path.cmp(&b.path))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attention::CreditKind::{HandsOn, Watching};
    use crate::event::Source;
    use chrono::TimeZone;

    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }
    fn touch(kind: EventKind, secs: i64, project: &str, path: &str) -> Event {
        let mut e =
            Event::new(ts(secs), Source::ClaudeCode, kind).with_project(Some(project.to_string()));
        e.meta.file_path = Some(path.to_string());
        e
    }
    fn iv(kind: CreditKind, start: i64, end: i64, project: &str) -> CreditedInterval {
        CreditedInterval {
            start: ts(start),
            end: ts(end),
            project: Some(project.to_string()),
            kind,
        }
    }
    fn all() -> (DateTime<Utc>, DateTime<Utc>) {
        (ts(0), ts(1_000_000))
    }
    /// `(path, hands-on, watching)` for project `p`.
    fn of(out: &[FileTime]) -> Vec<(Option<&str>, u64, u64)> {
        out.iter()
            .map(|f| (f.path.as_deref(), f.hands_on_s, f.watching_s))
            .collect()
    }

    #[test]
    fn time_goes_to_the_file_last_touched() {
        let events = [
            touch(EventKind::EditorActivity, 100, "p", "src/a.rs"),
            touch(EventKind::ToolUsed, 160, "p", "src/b.rs"),
        ];
        let credited = [iv(HandsOn, 100, 160, "p"), iv(Watching, 160, 220, "p")];
        let out = file_time(&events, &credited, all());
        assert_eq!(
            of(&out),
            [(Some("src/a.rs"), 60, 0), (Some("src/b.rs"), 0, 60)]
        );
    }

    #[test]
    fn a_file_stops_holding_the_time_after_a_while() {
        let events = [touch(EventKind::EditorActivity, 0, "p", "a.rs")];
        let credited = [iv(HandsOn, 0, FILE_STALE_SECS + 100, "p")];
        let out = file_time(&events, &credited, all());
        assert_eq!(
            of(&out),
            [(Some("a.rs"), FILE_STALE_SECS as u64, 0), (None, 100, 0)]
        );
    }

    #[test]
    fn files_add_up_to_the_credited_time() {
        let events = [
            touch(EventKind::ToolUsed, 50, "p", "x.rs"),
            touch(EventKind::DiffReviewed, 70, "p", "y.rs"),
            touch(EventKind::ToolUsed, 75, "p", "x.rs"),
        ];
        let credited = [iv(HandsOn, 0, 60, "p"), iv(Watching, 60, 1000, "p")];
        let out = file_time(&events, &credited, all());
        let total: u64 = out.iter().map(FileTime::total_s).sum();
        assert_eq!(total, 1000);
        // 0..50 no file; x 50..70 and 75..375; y 70..75; then no file to 1000.
        assert_eq!(
            of(&out),
            [
                (None, 50, 625),
                (Some("x.rs"), 10, 310),
                (Some("y.rs"), 0, 5)
            ]
        );
    }

    #[test]
    fn files_only_count_in_their_own_project() {
        let events = [touch(EventKind::ToolUsed, 0, "other", "a.rs")];
        let credited = [iv(HandsOn, 0, 60, "p")];
        let out = file_time(&events, &credited, all());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].project.as_deref(), Some("p"));
        assert_eq!(out[0].path, None);
    }

    #[test]
    fn only_the_window_counts() {
        let events = [touch(EventKind::EditorActivity, 0, "p", "a.rs")];
        let credited = [iv(HandsOn, 0, 200, "p")];
        let out = file_time(&events, &credited, (ts(100), ts(150)));
        assert_eq!(of(&out), [(Some("a.rs"), 50, 0)]);
    }

    #[test]
    fn events_that_cannot_name_a_file_are_ignored() {
        let mut prompt = touch(EventKind::ToolUsed, 0, "p", "a.rs");
        prompt.kind = EventKind::PromptSubmitted;
        let credited = [iv(HandsOn, 0, 60, "p")];
        assert_eq!(of(&file_time(&[prompt], &credited, all())), [(None, 60, 0)]);
    }
}
