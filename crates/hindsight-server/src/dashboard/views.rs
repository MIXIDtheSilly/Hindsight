//! The dashboard's pages as HTML: the desktop app's Home, Today, Projects, Recaps, Snapshots
//! and Settings. Every control that changes what a page shows is a link, so each view has its
//! own address; `website/assets/dashboard.js` only adds hover readouts, the live project search
//! and the snapshot viewer on top.

use std::collections::HashMap;
use std::fmt::Write;

use chrono::{DateTime, Datelike, NaiveDate, Timelike};
use chrono_tz::Tz;
use hindsight_core::rollup::MarkerKind;

use crate::profile::Profile;

use super::model::{
    self, last, overview, project_detail, project_list, project_name, recaps, snapshots, streaks,
    sum_maps, timeline_weeks, tokens_of, top_by, with_other, Day, LogDay, LogEntry, Model,
    ProjectRow, Range, Share, Snapshot, Unit,
};
use super::text::{
    add_days, clock_minutes, compact_number, day_month, days_between, dollars, dur, esc,
    format_day, hhmm, iso, last_active, long_date, monday, one_place, pct, plural, ratio, share,
    short_day, thousands, url_part,
};

/// Who is looking, and when.
pub struct Viewer {
    pub username: String,
    /// Their display name, else the username.
    pub name: String,
    pub picture: Option<String>,
    pub now: DateTime<Tz>,
    /// The admin panel's address, for an admin (`ADMIN_HCA_IDS`); `None` for everyone else.
    pub admin_url: Option<String>,
    /// Everything Settings shows about them.
    pub profile: Profile,
}

impl Viewer {
    pub fn new(profile: Profile, now: DateTime<Tz>, admin_url: Option<String>) -> Self {
        let name = profile
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(&profile.username)
            .to_string();
        Viewer {
            username: profile.username.clone(),
            name,
            picture: profile.avatar_url.clone(),
            now,
            admin_url,
            profile,
        }
    }

    /// Someone with nothing set but a username, for tests.
    #[cfg(test)]
    pub fn sample(username: &str) -> Self {
        let profile = Profile {
            username: username.into(),
            display_name: None,
            avatar_url: None,
            slack_id: None,
            email: None,
            country: None,
            timezone: None,
            public_profile: false,
            username_locked_until: None,
        };
        Viewer::new(profile, chrono::Utc::now().with_timezone(&Tz::UTC), None)
    }

    fn first_name(&self) -> &str {
        self.name
            .split_whitespace()
            .next()
            .unwrap_or(&self.username)
    }

    fn greeting(&self) -> &'static str {
        match self.now.hour() {
            h if h < 5 => "Up late",
            h if h < 12 => "Good morning",
            h if h < 18 => "Good afternoon",
            _ => "Good evening",
        }
    }
}

fn f(n: u64) -> f64 {
    n as f64
}

// ---- addresses --------------------------------------------------------------------------------

pub fn home_url(range: Range) -> String {
    match range {
        Range::Week => "/".into(),
        r => format!("/?range={}", r.id()),
    }
}

pub fn project_url(name: &str, range: Range) -> String {
    let base = format!("/projects/{}", url_part(name));
    match range {
        Range::Month => base,
        r => format!("{base}?range={}", r.id()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Recent,
    Time,
    Name,
}

impl Sort {
    pub fn parse(s: Option<&str>) -> Sort {
        match s {
            Some("time") => Sort::Time,
            Some("name") => Sort::Name,
            _ => Sort::Recent,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Sort::Recent => "recent",
            Sort::Time => "time",
            Sort::Name => "name",
        }
    }
}

pub fn projects_url(sort: Sort, q: &str) -> String {
    let mut parts = Vec::new();
    if sort != Sort::Recent {
        parts.push(format!("sort={}", sort.id()));
    }
    if !q.trim().is_empty() {
        parts.push(format!("q={}", url_part(q.trim())));
    }
    if parts.is_empty() {
        "/projects".into()
    } else {
        format!("/projects?{}", parts.join("&"))
    }
}

pub fn recaps_url(unit: Unit, back: i64) -> String {
    let mut parts = Vec::new();
    if unit == Unit::Month {
        parts.push("unit=month".to_string());
    }
    if back > 0 {
        parts.push(format!("back={back}"));
    }
    if parts.is_empty() {
        "/recaps".into()
    } else {
        format!("/recaps?{}", parts.join("&"))
    }
}

fn snapshots_url(by_project: bool, project: Option<&str>) -> String {
    match (project, by_project) {
        (Some(p), _) => format!("/snapshots?project={}", url_part(p)),
        (None, true) => "/snapshots?view=projects".into(),
        (None, false) => "/snapshots".into(),
    }
}

fn picture_url(p: i64, file: &str) -> String {
    format!("/api/v1/snapshots/{p}/{file}")
}

// ---- shared pieces ----------------------------------------------------------------------------

pub(super) const ICON_BACK: &str = r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M13 8H3M7 4 3 8l4 4"/></svg>"#;
const ICON_ARROW: &str = r#"<svg class="ds-chev" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 8h10M9 4l4 4-4 4"/></svg>"#;
const ICON_LEFT: &str = r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M10 3.5 5.5 8l4.5 4.5"/></svg>"#;
pub(super) const ICON_RIGHT: &str = r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 3.5 10.5 8 6 12.5"/></svg>"#;
const ICON_GLASS: &str = r#"<svg class="ds-glass" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" aria-hidden="true"><circle cx="9" cy="9" r="5.5"/><path d="m13.2 13.2 3.3 3.3"/></svg>"#;
pub(super) const DOWNLOAD: &str = "https://github.com/hackclub/Hindsight/releases";

/// A row of choices, each a link; the current one is marked.
pub(super) fn segmented(label: &str, items: &[(String, &str, bool)]) -> String {
    let mut out = format!(
        r#"<div class="ds-seg" role="group" aria-label="{}">"#,
        esc(label)
    );
    for (href, text, on) in items {
        let _ = write!(
            out,
            r#"<a href="{}"{}>{}</a>"#,
            esc(href),
            if *on { r#" aria-current="true""# } else { "" },
            esc(text)
        );
    }
    out.push_str("</div>");
    out
}

/// A page's heading. `eyebrow` and `actions` are HTML.
pub(super) fn head(eyebrow: &str, title: &str, actions: &str) -> String {
    format!(
        r#"<header class="ds-head"><div><span class="ds-eyebrow">{eyebrow}</span><h1 class="ds-title">{}</h1></div>{}</header>"#,
        esc(title),
        if actions.is_empty() {
            String::new()
        } else {
            format!(r#"<div class="ds-actions">{actions}</div>"#)
        }
    )
}

fn project_link(name: &str, inner: &str) -> String {
    if name == "No project" {
        format!(r#"<span class="ds-none">{inner}</span>"#)
    } else {
        format!(
            r#"<a class="ds-plink" href="{}">{inner}</a>"#,
            esc(&project_url(name, Range::Month))
        )
    }
}

/// Bars of effort per project, split into hands-on and watching.
fn bars(rows: &[(String, u64, u64)], limit: usize) -> String {
    let mut sorted: Vec<&(String, u64, u64)> = rows.iter().filter(|r| r.1 + r.2 > 0).collect();
    sorted.sort_by_key(|r| std::cmp::Reverse(r.1 + r.2));
    if sorted.is_empty() {
        return r#"<p class="ds-empty">No effort yet. Projects show up here as you work.</p>"#
            .into();
    }
    let shown = &sorted[..sorted.len().min(limit)];
    let max = shown.iter().map(|r| r.1 + r.2).max().unwrap_or(1).max(1);
    let mut out = String::from(r#"<ul class="ds-bars" data-hover-list>"#);
    for (name, hand, ai) in shown.iter().copied() {
        let total = hand + ai;
        let _ = write!(
            out,
            r#"<li{}><span class="ds-bars__name">{}<span class="ds-bars__share">{}% hands-on</span></span><span class="ds-bars__track"><span class="ds-bars__bar" style="width:{}%" role="img" aria-label="{} hands-on, {} watching">{}{}</span></span><span class="ds-bars__dur mono">{}</span></li>"#,
            if name != "No project" {
                r#" class="linked""#
            } else {
                ""
            },
            project_link(name, &esc(name)),
            share(*hand, total),
            f(total) / f(max) * 100.0,
            dur(f(*hand)),
            dur(f(*ai)),
            if *hand > 0 {
                format!(r#"<span class="hand" style="flex-grow:{hand}"></span>"#)
            } else {
                String::new()
            },
            if *ai > 0 {
                format!(r#"<span class="ai" style="flex-grow:{ai}"></span>"#)
            } else {
                String::new()
            },
            dur(f(total)),
        );
    }
    out.push_str("</ul>");
    if sorted.len() > shown.len() {
        let _ = write!(
            out,
            r#"<a class="ds-pill" href="/projects">Show all {} {ICON_RIGHT}</a>"#,
            sorted.len()
        );
    }
    out
}

/// The time ring: hands-on, watching and (hatched, not counted) unattended.
fn donut(hand: u64, ai: u64, away: u64, size: u32) -> String {
    let r = 50.0;
    let c = 2.0 * std::f64::consts::PI * r;
    let (total, counted) = (hand + ai + away, hand + ai);
    let p = |v: u64| share(v, counted);
    let slices = [
        (
            "hand",
            "Hands-on",
            hand,
            format!("{}% of effort", p(hand)),
            "dk-hand",
        ),
        (
            "ai",
            "Watching",
            ai,
            format!("{}% of effort", p(ai)),
            "dk-ai",
        ),
        (
            "away",
            "Unattended",
            away,
            "Not counted".to_string(),
            "dk-away",
        ),
    ];
    let shown: Vec<_> = slices.iter().filter(|s| s.2 > 0).collect();
    let gap = if shown.len() > 1 { 1.6 } else { 0.0 };
    let mut off = 0.0;
    let mut arcs = String::new();
    for (key, _, value, _, _) in shown.iter().copied() {
        let len = f(*value) / f(total) * c;
        let _ = write!(
            arcs,
            r#"<circle cx="60" cy="60" r="{r}" class="seg seg--{key}" data-k="{key}"{} stroke-dasharray="{} {c}" stroke-dashoffset="{}" transform="rotate(-90 60 60)"/>"#,
            if *key == "away" {
                r#" style="stroke:url(#ds-hatch)""#
            } else {
                ""
            },
            (len - gap).max(0.5),
            -off,
        );
        off += len;
    }
    let mut legend = String::new();
    for (key, label, value, note, sw) in &slices {
        let _ = write!(
            legend,
            r#"<li class="{}" data-k="{key}" data-v="{value}" data-label="{label}"><span class="sw {sw}" aria-hidden="true"></span><span class="ds-legend__label">{label}<span class="ds-legend__note">{note}</span></span><span class="ds-legend__dur mono">{}</span></li>"#,
            if *key == "away" { "away" } else { "" },
            dur(f(*value)),
        );
    }
    format!(
        r#"<div class="ds-donut" data-donut style="--size:{size}px" data-total="{counted}">
    <div class="ds-donut__ring">
      <svg viewBox="0 0 120 120" role="img" aria-label="{} hands-on, {} watching, {} unattended">
        <defs><pattern id="ds-hatch" width="5" height="5" patternUnits="userSpaceOnUse" patternTransform="rotate(45)"><rect width="5" height="5" class="hatch-bg"/><line x1="0" y1="0" x2="0" y2="5" class="hatch-line"/></pattern></defs>
        <circle cx="60" cy="60" r="{r}" class="track"/>{arcs}
      </svg>
      <div class="ds-donut__centre" aria-hidden="true"><span class="ds-donut__value">{}</span><span class="ds-donut__what">effort</span></div>
    </div>
    <ul class="ds-legend">{legend}</ul>
  </div>"#,
        dur(f(hand)),
        dur(f(ai)),
        dur(f(away)),
        dur(f(counted)),
    )
}

/// Languages or tools, largest first, as shares of `total`.
fn ranks(rows: &[Share], total: u64) -> String {
    if rows.is_empty() {
        return r#"<p class="ds-sub">Nothing counted in this range.</p>"#.into();
    }
    let peak = rows.iter().map(|r| r.seconds).max().unwrap_or(1).max(1);
    let mut out = String::from(r#"<ul class="ds-ranks">"#);
    for (i, r) in rows.iter().enumerate() {
        let _ = write!(
            out,
            r#"<li{}><span class="ds-ranks__name">{}</span><span class="ds-ranks__track"><span class="ds-ranks__bar" style="width:{}%"></span></span><span class="ds-ranks__pct mono">{}%</span><span class="ds-ranks__dur mono">{}</span></li>"#,
            if i == 0 { r#" class="first""# } else { "" },
            esc(&r.name),
            f(r.seconds) / f(peak) * 100.0,
            share(r.seconds, total),
            dur(f(r.seconds)),
        );
    }
    out.push_str("</ul>");
    out
}

/// A square per day since tracking started, as in the app; days before `from` are faded.
fn calendar(days: &[(NaiveDate, u64)], from: Option<NaiveDate>, end: NaiveDate) -> String {
    let by_date: HashMap<NaiveDate, u64> = days.iter().copied().collect();
    let tracking = days
        .iter()
        .find(|d| d.1 > 0)
        .or(days.first())
        .map_or(end, |d| d.0);
    let mut first = tracking;
    while first.weekday() != chrono::Weekday::Mon {
        first = add_days(first, -1);
    }
    struct Cell {
        date: NaiveDate,
        seconds: u64,
        future: bool,
        tracked: bool,
        level: u8,
    }
    let mut weeks: Vec<Vec<Cell>> = Vec::new();
    let mut d = first;
    while d <= end || d.weekday() != chrono::Weekday::Mon {
        if d.weekday() == chrono::Weekday::Mon {
            weeks.push(Vec::new());
        }
        let s = by_date.get(&d).copied().unwrap_or(0);
        let h = f(s) / 3600.0;
        if let Some(w) = weeks.last_mut() {
            w.push(Cell {
                date: d,
                seconds: s,
                future: d > end,
                tracked: d >= tracking && by_date.contains_key(&d),
                level: if s == 0 {
                    0
                } else if h < 1.0 {
                    1
                } else if h < 2.0 {
                    2
                } else if h < 3.5 {
                    3
                } else {
                    4
                },
            });
        }
        d = add_days(d, 1);
    }
    let counted = days.iter().filter(|d| d.1 > 0).count();
    let since = days_between(tracking, end) + 1;
    let mut grid = String::from("<span></span>");
    for w in &weeks {
        let month = w
            .iter()
            .find(|c| c.date.day() == 1)
            .map(|c| c.date.format("%b").to_string())
            .unwrap_or_default();
        let _ = write!(grid, r#"<span class="ds-cal__mo">{month}</span>"#);
    }
    for (row, label) in ["Mon", "", "Wed", "", "Fri", "", ""].iter().enumerate() {
        let _ = write!(grid, r#"<span class="ds-cal__wd">{label}</span>"#);
        for w in &weeks {
            match w.get(row) {
                Some(c) if !c.future && c.tracked => {
                    let _ = write!(
                        grid,
                        r#"<span class="ds-day l{}{}" data-d="{}" data-s="{}"></span>"#,
                        c.level,
                        if from.is_some_and(|f| c.date < f) {
                            " out"
                        } else {
                            ""
                        },
                        iso(c.date),
                        c.seconds
                    );
                }
                c => {
                    let _ = write!(
                        grid,
                        r#"<span class="ds-day blank{}"></span>"#,
                        if c.is_some_and(|c| !c.future) {
                            " before"
                        } else {
                            ""
                        }
                    );
                }
            }
        }
    }
    let idle = format!("<b>{counted}</b> of {since} days with counted time");
    format!(
        r#"<div class="ds-cal" data-cal data-idle="{}">
    <div class="ds-cal__scroll"><div class="ds-cal__grid" style="--weeks:{}" role="img" aria-label="{counted} days with counted time since {}">{grid}</div></div>
    <div class="ds-cal__foot"><span class="ds-cal__readout" aria-live="polite">{idle}</span><span class="ds-cal__scale" aria-hidden="true">Less <span class="ds-day l0"></span><span class="ds-day l1"></span><span class="ds-day l2"></span><span class="ds-day l3"></span><span class="ds-day l4"></span> More</span></div>
  </div>"#,
        esc(&idle),
        weeks.len(),
        short_day(tracking),
    )
}

/// Small effort columns inside a dark panel: a day each, or a week each past two months.
fn effort_columns(rows: &[(NaiveDate, u64, u64, u64)]) -> String {
    struct Bucket {
        date: NaiveDate,
        hand: u64,
        ai: u64,
        away: u64,
        label: String,
    }
    let by_week = rows.len() > 62;
    let mut buckets: Vec<Bucket> = Vec::new();
    for &(date, hand, ai, away) in rows {
        if by_week {
            let mon = monday(date);
            if buckets.last().is_none_or(|b| b.date != mon) {
                buckets.push(Bucket {
                    date: mon,
                    hand: 0,
                    ai: 0,
                    away: 0,
                    label: format!("Week of {}", day_month(mon)),
                });
            }
            if let Some(b) = buckets.last_mut() {
                b.hand += hand;
                b.ai += ai;
                b.away += away;
            }
        } else {
            buckets.push(Bucket {
                date,
                hand,
                ai,
                away,
                label: short_day(date),
            });
        }
    }
    let peak = buckets
        .iter()
        .map(|b| b.hand + b.ai + b.away)
        .max()
        .unwrap_or(1)
        .max(1);
    let busiest = top_by(buckets.iter(), |b| b.hand + b.ai);
    let idle = match busiest {
        Some(b) => format!(
            "Busiest {}: <b>{}</b>, {}",
            if by_week { "week" } else { "day" },
            esc(&b.label),
            dur(f(b.hand + b.ai))
        ),
        None => r#"<span class="muted">Nothing counted in this range</span>"#.into(),
    };
    let mut cols = String::new();
    for (i, b) in buckets.iter().enumerate() {
        let t = b.hand + b.ai + b.away;
        let read = format!(
            "<b>{}</b>, {}{}",
            esc(&b.label),
            dur(f(b.hand + b.ai)),
            if b.away > 0 {
                format!(" · {} unattended", dur(f(b.away)))
            } else {
                String::new()
            }
        );
        let inner = if t == 0 {
            r#"<span class="zero"></span>"#.to_string()
        } else {
            format!(
                // --i staggers the columns' grow (dashboard.css), as in the app.
                r#"<span class="stack" style="height:{}%;--i:{i}">{}{}{}</span>"#,
                f(t) / f(peak) * 100.0,
                if b.away > 0 {
                    format!(
                        r#"<span class="away dk-hatched" style="flex-grow:{}"></span>"#,
                        b.away
                    )
                } else {
                    String::new()
                },
                if b.ai > 0 {
                    format!(r#"<span class="ai" style="flex-grow:{}"></span>"#, b.ai)
                } else {
                    String::new()
                },
                if b.hand > 0 {
                    format!(r#"<span class="hand" style="flex-grow:{}"></span>"#, b.hand)
                } else {
                    String::new()
                },
            )
        };
        let _ = write!(
            cols,
            r#"<span class="ds-ecol" data-read="{}">{inner}</span>"#,
            esc(&read)
        );
    }
    let first = buckets.first().map_or(String::new(), |b| {
        if by_week {
            day_month(b.date)
        } else {
            short_day(b.date)
        }
    });
    format!(
        r#"<div class="ds-ecols" data-ecols data-idle="{}">
    <p class="ds-ecols__read" aria-live="polite">{idle}</p>
    <div class="ds-ecols__cols{}" role="img" aria-label="Effort per {}">{cols}</div>
    <div class="ds-ecols__axis mono" aria-hidden="true"><span>{}</span><span>{}</span></div>
  </div>"#,
        esc(&idle),
        if buckets.len() > 20 { " dense" } else { "" },
        if by_week { "week" } else { "day" },
        esc(&first),
        if by_week { "This week" } else { "Today" },
    )
}

// ---- Home -------------------------------------------------------------------------------------

pub fn home(m: &Model, v: &Viewer, range: Range) -> String {
    let o = overview(m, range);
    let st = streaks(m);
    let hand_pct = share(o.hand, o.counted);
    let top_project = top_by(
        o.projects.iter().map(|p| (p.name.as_str(), p.hand + p.ai)),
        |p| p.1,
    );
    let top_language = top_by(o.languages.iter().filter(|l| !l.other), |l| l.seconds);
    let top_tool = top_by(o.tools.iter(), |l| l.seconds);
    let period = match range {
        Range::All => format!("Since {}", long_date(m.since)),
        _ => format!(
            "{} to today",
            o.slice.first().map_or(String::new(), |d| short_day(d.date))
        ),
    };
    let s = &o.steering;
    let trend = match (s.reprompts, s.reprompts_before) {
        (Some(now), Some(then)) if now != then => {
            format!(
                "{} from {}",
                if now < then { "↓" } else { "↑" },
                one_place(then)
            )
        }
        _ => String::new(),
    };
    let fact = |dt: &str, dd: String, sub: String| {
        format!(
            r#"<div><dt>{dt}</dt><dd class="ds-fact">{dd}</dd><dd class="ds-fact-sub mono">{sub}</dd></div>"#
        )
    };
    let ranges: Vec<(String, &str, bool)> = Range::ALL
        .iter()
        .map(|r| (home_url(*r), r.label(), *r == range))
        .collect();
    let projects: Vec<(String, u64, u64)> = o
        .projects
        .iter()
        .map(|p| (p.name.clone(), p.hand, p.ai))
        .collect();
    let cal_days: Vec<(NaiveDate, u64)> = m.days.iter().map(|d| (d.date, d.effort())).collect();
    let weekday_name = chrono_weekday_long(st.weekday);
    format!(
        r#"{}
  <section class="ds-hero" aria-labelledby="ds-hero-label">
    <div class="ds-hero__total">
      <span class="ds-hero__label" id="ds-hero-label">Effort, {}</span>
      <span class="ds-hero__value">{}</span>
      <span class="ds-split ds-hero__split" role="img" aria-label="{hand_pct}% hands-on, {}% watching"><span class="hand" style="flex-grow:{}"></span><span class="ai" style="flex-grow:{}"></span></span>
      <span class="ds-hero__key"><span><i class="dk-hand"></i>{hand_pct}% hands-on</span><span><i class="dk-ai"></i>{}% watching</span></span>
    </div>
    <dl class="ds-facts">
      {}
      {}
      {}
      {}
    </dl>
  </section>
  <div class="ds-duo">
    <section class="ds-card" aria-labelledby="h-proj"><div class="ds-card__head"><h2 id="h-proj" class="ds-card__title">Projects</h2><span class="ds-key" aria-hidden="true"><i class="dk-hand"></i>Hands-on <i class="dk-ai"></i>Watching</span></div>{}</section>
    <section class="ds-card" aria-labelledby="h-split"><div class="ds-card__head"><div><h2 id="h-split" class="ds-card__title">Where the time went</h2><span class="ds-sub">{} active day{}, {} on each</span></div></div>{}</section>
  </div>
  <div class="ds-duo ds-duo--even">
    <section class="ds-card" aria-labelledby="h-lang"><div class="ds-card__head"><h2 id="h-lang" class="ds-card__title ds-card__title--sm">Languages</h2></div>{}</section>
    <section class="ds-card" aria-labelledby="h-tools"><div class="ds-card__head"><h2 id="h-tools" class="ds-card__title ds-card__title--sm">Tools</h2></div>{}</section>
  </div>
  <div class="ds-duo ds-duo--cal">
    <section class="ds-card" aria-labelledby="h-cal"><div class="ds-card__head"><h2 id="h-cal" class="ds-card__title">Every day</h2></div>{}</section>
    <section class="ds-card ds-habits" aria-labelledby="h-habits"><div class="ds-card__head"><h2 id="h-habits" class="ds-card__title ds-card__title--sm">Habits</h2></div>
      <div class="ds-streak"><span class="ds-streak__value">{}</span><span class="ds-streak__label">day{} in a row</span></div>
      <dl class="ds-kv"><div><dt>Longest run</dt><dd class="mono">{}</dd></div><div><dt>Busiest day</dt><dd>{}</dd></div><div><dt>Typical {weekday_name}</dt><dd class="mono">{}</dd></div></dl>
    </section>
  </div>
  <div class="ds-duo ds-duo--even">
    <section class="ds-card" aria-labelledby="h-steer"><div class="ds-card__head"><h2 id="h-steer" class="ds-card__title ds-card__title--sm">How you steer</h2></div>
      <div class="ds-lead" title="Prompts after the first, per agent session"><span class="ds-lead__value">{}</span><span class="ds-lead__label">reprompts per session{}</span></div>
      <dl class="ds-kv">
        <div title="AI-written lines still there a week later"><dt>AI code kept</dt><dd class="mono">{}</dd></div>
        <div title="Share of committed lines you typed yourself"><dt>Code by you</dt><dd class="mono">{}</dd></div>
        <div title="Times you sent a file back to the agent"><dt>Rework rounds</dt><dd class="mono">{}</dd></div>
        <div title="A tool call failed, you told the agent what to do, and it then worked"><dt>Failures you steered through</dt><dd class="mono">{}</dd></div>
        <div title="Check-ins answered for Byte"><dt>Check-ins</dt><dd class="mono">{}</dd></div>
      </dl>
    </section>
    <section class="ds-card" aria-labelledby="h-tokens"><div class="ds-card__head"><h2 id="h-tokens" class="ds-card__title ds-card__title--sm">Tokens and cost</h2><a class="ds-more" href="/usage">By model and day{ICON_RIGHT}</a></div>
      {}
      <dl class="ds-kv"><div><dt>Tokens</dt><dd class="mono">{}</dd></div><div><dt>Per active day</dt><dd class="mono">{}</dd></div></dl>
    </section>
  </div>"#,
        head(
            &esc(&period),
            &format!("{}, {}", v.greeting(), v.first_name()),
            &segmented("Date range", &ranges)
        ),
        esc(&range.label().to_lowercase()),
        dur(f(o.counted)),
        100 - hand_pct,
        o.hand,
        o.ai,
        100 - hand_pct,
        fact(
            "Top project",
            esc(top_project.map_or("–", |p| p.0)),
            top_project.map_or("nothing counted yet".into(), |p| dur(f(p.1)))
        ),
        fact(
            "Top language",
            esc(top_language.map_or("–", |l| l.name.as_str())),
            top_language.map_or("–".into(), |l| format!(
                "{}% of counted",
                share(l.seconds, o.counted)
            ))
        ),
        fact(
            "Top tool",
            esc(top_tool.map_or("–", |l| l.name.as_str())),
            top_tool.map_or("–".into(), |l| format!(
                "{}% of counted",
                share(l.seconds, o.counted)
            ))
        ),
        fact(
            "Best day",
            o.best_day.map_or("–".into(), |d| short_day(d.date)),
            o.best_day.map_or("–".into(), |d| dur(f(d.effort())))
        ),
        bars(&projects, 6),
        o.active_days,
        if o.active_days == 1 { "" } else { "s" },
        dur(if o.active_days > 0 {
            f(o.counted) / o.active_days as f64
        } else {
            0.0
        }),
        donut(o.hand, o.ai, o.away, 168),
        ranks(&o.languages, o.counted),
        ranks(&o.tools, o.counted),
        calendar(
            &cal_days,
            if range == Range::All {
                None
            } else {
                o.slice.first().map(|d| d.date)
            },
            m.end
        ),
        st.current,
        if st.current == 1 { "" } else { "s" },
        plural(st.best, "day"),
        if st.typical > 0.0 {
            format!("{weekday_name}s")
        } else {
            "–".into()
        },
        dur(st.typical),
        s.reprompts.map_or("–".into(), one_place),
        if trend.is_empty() {
            String::new()
        } else {
            format!(r#" <span class="ds-trend">{trend}</span>"#)
        },
        s.kept_ai.map_or("–".into(), |p| format!("{p}%")),
        s.own_code.map_or("–".into(), |p| format!("{p}%")),
        s.rework,
        s.fix_loops,
        s.checkins,
        if o.tokens == 0 {
            r#"<p class="ds-sub">No agent tokens in this range.</p>"#.to_string()
        } else {
            format!(
                r#"<div class="ds-lead"><span class="ds-lead__value">{}</span><span class="ds-lead__label">at API prices</span></div>"#,
                dollars(o.cost)
            )
        },
        compact_number(o.tokens),
        dollars(if o.active_days > 0 {
            o.cost / o.active_days as f64
        } else {
            0.0
        }),
    )
}

fn chrono_weekday_long(w: chrono::Weekday) -> &'static str {
    match w {
        chrono::Weekday::Mon => "Monday",
        chrono::Weekday::Tue => "Tuesday",
        chrono::Weekday::Wed => "Wednesday",
        chrono::Weekday::Thu => "Thursday",
        chrono::Weekday::Fri => "Friday",
        chrono::Weekday::Sat => "Saturday",
        chrono::Weekday::Sun => "Sunday",
    }
}

// ---- Today ------------------------------------------------------------------------------------

fn marker_label(k: &hindsight_core::rollup::Marker) -> String {
    match k.kind {
        MarkerKind::Commit => format!(
            "Commit{}{}",
            k.commit
                .as_deref()
                .map_or(String::new(), |c| format!(" {c}")),
            if k.by_agent { " (agent)" } else { "" }
        ),
        MarkerKind::Note => "Note".into(),
        MarkerKind::Snapshot => "Snapshot".into(),
        MarkerKind::Checkin => "Check-in".into(),
    }
}

fn timeline(m: &Model, d: &Day, now: DateTime<Tz>) -> String {
    let tz = m.tz;
    let day_end = m.midnight(add_days(d.date, 1)) - 60_000;
    struct S {
        start: String,
        end: String,
        counted: bool,
        task: String,
        project: String,
        seconds: u64,
    }
    let sessions: Vec<S> = d
        .blocks
        .iter()
        .map(|b| S {
            start: hhmm(tz, b.start),
            end: hhmm(tz, b.end.min(day_end)),
            counted: b.counted,
            task: if b.prompts > 0 {
                plural(b.prompts, "prompt")
            } else {
                "At the computer".into()
            },
            project: project_name(&b.project).to_string(),
            seconds: b.seconds,
        })
        .collect();
    if sessions.is_empty() {
        return r#"<p class="ds-empty">Nothing on the timeline yet.</p>"#.into();
    }
    let now_s = now.format("%H:%M").to_string();
    let starts = sessions.iter().map(|s| clock_minutes(&s.start));
    let ends = sessions
        .iter()
        .map(|s| clock_minutes(&s.end))
        .chain([clock_minutes(&now_s)]);
    let first_h = (starts.fold(f64::INFINITY, f64::min) / 60.0).floor();
    let last_h = 24f64.min((first_h + 6.0).max((ends.fold(0.0, f64::max) / 60.0).ceil() + 1.0));
    let span = (last_h - first_h) * 60.0;
    let x = |min: f64| (min - first_h * 60.0) / span * 100.0;
    let hours: Vec<u32> = (first_h as u32..=last_h as u32).collect();
    let n = (hours.len() - 1).max(1) as f64;
    let now_x = x(clock_minutes(&now_s));

    let mut axis = String::new();
    let mut grid = String::new();
    for (i, h) in hours.iter().enumerate() {
        let cls = [
            if i % 2 == 1 { "odd" } else { "" },
            if i == 0 { "first" } else { "" },
            if i == hours.len() - 1 { "last" } else { "" },
        ]
        .iter()
        .filter(|c| !c.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
        let left = i as f64 / n * 100.0;
        let _ = write!(
            axis,
            r#"<span class="{cls}" style="left:{left}%">{h:02}</span>"#
        );
        let _ = write!(
            grid,
            r#"<span class="ds-tl__grid" style="left:{left}%"></span>"#
        );
    }
    let mut blocks = String::new();
    // The list reads newest first; each row keeps its block's index, so pointing pairs them.
    let mut rows: Vec<String> = Vec::new();
    for (i, s) in sessions.iter().enumerate() {
        let left = x(clock_minutes(&s.start));
        let width = x(clock_minutes(&s.end)) - left;
        let _ = write!(
            blocks,
            r#"<span class="ds-tl__block{}" data-i="{i}" style="left:{left}%;width:calc({width}% - 2px)">{}</span>"#,
            if s.counted { " counted" } else { " dk-hatched" },
            if s.counted && width > 7.0 {
                format!(r#"<span class="mono">{}</span>"#, dur(f(s.seconds)))
            } else {
                String::new()
            },
        );
        let what: String = if s.counted {
            esc(&s.task)
        } else {
            "Unattended, you were away".into()
        };
        rows.push(format!(
            r#"<li data-i="{i}" class="{}"><i class="ds-tl__chip{}" aria-hidden="true"></i><span class="mono">{}–{}</span><span class="what" title="{what}">{what}</span><span class="proj" title="{}">{}</span><span class="mono dur">{}{}</span></li>"#,
            if s.counted { "" } else { "away" },
            if s.counted { " counted" } else { " dk-hatched" },
            s.start,
            s.end,
            esc(&s.project),
            esc(&s.project),
            dur(f(s.seconds)),
            if s.counted {
                ""
            } else {
                r#"<span class="sr-only">, not counted</span>"#
            },
        ));
    }
    let list: String = rows.into_iter().rev().collect();
    let mut rail = String::new();
    for k in &d.markers {
        let at = hhmm(tz, k.ts);
        let _ = write!(
            rail,
            r#"<span class="ds-tl__mark {}" style="left:{}%" title="{at} · {}"></span>"#,
            if k.kind == MarkerKind::Commit {
                "commit"
            } else {
                "checkin"
            },
            x(clock_minutes(&at)),
            esc(&marker_label(k)),
        );
    }
    let counted: u64 = d
        .blocks
        .iter()
        .filter(|b| b.counted)
        .map(|b| b.seconds)
        .sum();
    format!(
        r#"<div class="ds-tl" data-tl>
    <div class="ds-tl__legend" aria-hidden="true"><span><i class="ds-tl__key counted"></i>Effort</span><span><i class="ds-tl__key dk-hatched"></i>Unattended, not counted</span><span><i class="ds-tl__key checkin"></i>Check-in</span><span><i class="ds-tl__key commit"></i>Commit</span></div>
    <div class="ds-tl__plot">
      <div class="ds-tl__axis mono" aria-hidden="true">{axis}</div>
      <div class="ds-tl__track" role="img" aria-label="{} counted between {} and {}. Details in the list below.">
        {grid}
        {blocks}
        {}
      </div>
      <div class="ds-tl__rail" aria-hidden="true">{rail}</div>
    </div>
    <div class="ds-scroll ds-scroll--sessions" data-scroll role="region" aria-label="Sessions today" tabindex="0"><ol class="ds-tl__list">{list}</ol></div>
  </div>"#,
        dur(f(counted)),
        sessions[0].start,
        sessions[sessions.len() - 1].end,
        if d.date == m.end && now_x <= 100.0 {
            format!(r#"<span class="ds-tl__now" style="left:{now_x}%"></span>"#)
        } else {
            String::new()
        },
    )
}

pub fn today(m: &Model, v: &Viewer) -> String {
    let empty;
    let d = match m.day(m.end) {
        Some(d) => d,
        None => {
            empty = Day {
                date: m.end,
                r: hindsight_core::rollup::DayRollup {
                    date: iso(m.end),
                    ..Default::default()
                },
            };
            &empty
        }
    };
    let counted: u64 = d
        .blocks
        .iter()
        .filter(|b| b.counted)
        .map(|b| b.seconds)
        .sum();
    let notes: Vec<_> = d.markers.iter().filter(|k| k.text.is_some()).collect();
    let projects: Vec<(String, u64, u64)> = d
        .projects
        .iter()
        .map(|p| (project_name(&p.project).to_string(), p.hand, p.ai))
        .collect();
    let notes_html = if notes.is_empty() {
        r#"<p class="ds-empty">No notes yet. Write them from Byte’s popup in the app.</p>"#
            .to_string()
    } else {
        let mut out = String::from(
            r#"<div class="ds-scroll ds-scroll--notes" data-scroll role="region" aria-label="Notes today" tabindex="0"><ul class="ds-notes">"#,
        );
        // Newest first.
        for n in notes.iter().rev() {
            let _ = write!(
                out,
                r#"<li><span class="mono">{}</span><span>{}</span></li>"#,
                hhmm(m.tz, n.ts),
                esc(n.text.as_deref().unwrap_or(""))
            );
        }
        out.push_str("</ul></div>");
        out
    };
    format!(
        r#"{}
  <div class="ds-duo ds-duo--today">
    <section class="ds-card" aria-labelledby="t-time"><div class="ds-card__head"><h2 id="t-time" class="ds-card__title">Time today</h2></div>{}</section>
    <section class="ds-card" aria-labelledby="t-proj"><div class="ds-card__head"><h2 id="t-proj" class="ds-card__title">Projects today</h2><span class="ds-key" aria-hidden="true"><i class="dk-hand"></i>Hands-on <i class="dk-ai"></i>Watching</span></div>{}</section>
  </div>
  <div class="ds-duo ds-duo--tl">
    <section class="ds-card" aria-labelledby="t-tl"><div class="ds-card__head"><div class="ds-titlegroup"><h2 id="t-tl" class="ds-card__title">Timeline</h2><span class="mono ds-counted">{} counted</span></div></div>
      {}
      <dl class="ds-stats"><div><dt>prompts</dt><dd>{}</dd></div><div><dt>diffs reviewed</dt><dd>{}</dd></div><div><dt>check-ins</dt><dd>{}</dd></div><div><dt>commits</dt><dd>{}</dd></div><div><dt>agent running</dt><dd>{}</dd></div></dl>
    </section>
    <section class="ds-card ds-byte" aria-labelledby="t-notes">
      <div class="ds-byte__line"><img src="/img/byte-happy.png" alt="" width="88" height="84"><p>{}</p></div>
      <div><h2 id="t-notes" class="ds-byte__title">Your notes today</h2>
        {notes_html}
      </div>
    </section>
  </div>"#,
        head(&format_day(m.end), "Today", ""),
        donut(d.hand, d.ai, d.away, 176),
        bars(&projects, 6),
        dur(f(counted)),
        if m.detailed {
            timeline(m, d, v.now)
        } else {
            r#"<p class="ds-empty">The timeline didn’t load just now. Reload in a minute to see it.</p>"#.into()
        },
        d.prompts,
        d.diffs_reviewed,
        d.checkins,
        d.commits,
        dur(f(d.agent_seconds)),
        esc(&model::byte_line(m)),
    )
}

// ---- Projects ---------------------------------------------------------------------------------

pub fn projects(m: &Model, sort: Sort, q: &str) -> String {
    let all = project_list(m);
    let count = all.len() as u64;
    let since = m.since.format("%-d %B %Y").to_string();
    let sorts: Vec<(String, &str, bool)> = [
        (Sort::Recent, "Recent"),
        (Sort::Time, "Most time"),
        (Sort::Name, "A–Z"),
    ]
    .iter()
    .map(|(s, label)| (projects_url(*s, q), *label, *s == sort))
    .collect();
    let body = if all.is_empty() {
        r#"<p class="ds-empty">Projects show up here once something counts.</p>"#.to_string()
    } else {
        format!(
            r#"<section class="ds-card" aria-label="All projects">
    <div class="ds-tools">
      <form class="ds-search" role="search" action="/projects" method="get" data-search>{ICON_GLASS}<label class="sr-only" for="ds-search">Search projects</label><input id="ds-search" name="q" type="search" placeholder="Name, language or tool" autocomplete="off" spellcheck="false" value="{}"><kbd aria-hidden="true">/</kbd>{}</form>
      {}
    </div>
    <p class="sr-only" role="status" data-match-status></p>
    <div data-plist>{}</div>
  </section>"#,
            esc(q),
            if sort == Sort::Recent {
                String::new()
            } else {
                format!(r#"<input type="hidden" name="sort" value="{}">"#, sort.id())
            },
            segmented("Sort projects", &sorts),
            project_rows(m, all, sort, q),
        )
    };
    format!(
        "{}\n  {body}",
        head(
            &format!("{} since {since}", plural(count, "project")),
            "Projects",
            ""
        )
    )
}

/// The table of projects matching `q`, grouped by when they were last worked on.
pub fn project_rows(m: &Model, all: Vec<ProjectRow>, sort: Sort, q: &str) -> String {
    let ql = q.trim().to_lowercase();
    let total = all.len();
    let mut list: Vec<ProjectRow> = if ql.is_empty() {
        all
    } else {
        all.into_iter()
            .filter(|p| {
                p.name.to_lowercase().contains(&ql)
                    || p.stack.iter().any(|s| s.to_lowercase().contains(&ql))
            })
            .collect()
    };
    match sort {
        Sort::Time => list.sort_by_key(|p| std::cmp::Reverse(p.total_seconds)),
        Sort::Name => list.sort_by_key(|p| p.name.to_lowercase()),
        Sort::Recent => list.sort_by(|a, b| {
            b.last_ts
                .unwrap_or(0)
                .cmp(&a.last_ts.unwrap_or(0))
                .then(b.total_seconds.cmp(&a.total_seconds))
        }),
    }
    let status = if ql.is_empty() {
        String::new()
    } else {
        format!("{} of {total} projects match", list.len())
    };
    if list.is_empty() {
        return format!(
            r#"<div class="ds-nomatch" data-status="{}"><p>No project matches “{}”.</p><a class="btn btn--secondary" href="{}">Clear the search</a></div>"#,
            esc(&status),
            esc(q.trim()),
            esc(&projects_url(sort, "")),
        );
    }
    let idle = |p: &ProjectRow| {
        p.last_ts.map_or(i64::MAX, |t| {
            days_between(super::text::local(m.tz, t).date_naive(), m.end)
        })
    };
    let groups: Vec<(&str, Vec<&ProjectRow>)> = match sort {
        Sort::Recent => [
            (
                "This week",
                list.iter().filter(|p| idle(p) < 7).collect::<Vec<_>>(),
            ),
            (
                "This month",
                list.iter().filter(|p| (7..30).contains(&idle(p))).collect(),
            ),
            ("Earlier", list.iter().filter(|p| idle(p) >= 30).collect()),
        ]
        .into_iter()
        .filter(|g| !g.1.is_empty())
        .collect(),
        Sort::Time => vec![("By total time", list.iter().collect())],
        Sort::Name => vec![("By name", list.iter().collect())],
    };
    let weeks = timeline_weeks(m);
    let peak = list
        .iter()
        .flat_map(|p| p.weeks.iter().copied())
        .max()
        .unwrap_or(1)
        .max(1);
    let from_label = day_month(add_days(m.end, -(weeks as i64) * 7 + 1));
    let mark = |name: &str| -> String {
        if ql.is_empty() {
            return esc(name);
        }
        match name.to_lowercase().find(&ql) {
            // Lowercasing can change a name's length; mark only when it didn't.
            Some(at)
                if name.to_lowercase().len() == name.len()
                    && name.is_char_boundary(at)
                    && name.is_char_boundary(at + ql.len()) =>
            {
                format!(
                    "{}<mark>{}</mark>{}",
                    esc(&name[..at]),
                    esc(&name[at..at + ql.len()]),
                    esc(&name[at + ql.len()..])
                )
            }
            _ => esc(name),
        }
    };
    let mut out = format!(
        r#"<div class="ds-plist" data-status="{}">
    <div class="ds-prow ds-prow--head" aria-hidden="true"><span>Project</span><span>Weekly since {from_label}</span><span class="num">Last 7 days</span><span class="num">Total</span><span class="num">Last active</span></div>"#,
        esc(&status)
    );
    for (label, items) in groups {
        let _ = write!(
            out,
            r#"<section class="ds-pgroup" aria-label="{label}, {}"><h3 class="ds-pgroup__title">{label} <span class="mono">{}</span></h3><ul>"#,
            plural(items.len() as u64, "project"),
            items.len()
        );
        for p in items {
            let linked = p.name != "No project";
            let mut wk = String::new();
            for (i, w) in p.weeks.iter().enumerate() {
                let _ = write!(
                    wk,
                    r#"<span class="wk{}{}" style="height:{}px" title="Week of {}: {}"></span>"#,
                    if *w == 0 { " empty" } else { "" },
                    if i == weeks - 1 { " now" } else { "" },
                    if *w == 0 {
                        2.0
                    } else {
                        (f(*w) / f(peak) * 24.0).max(3.0)
                    },
                    day_month(add_days(m.end, -((weeks - i) as i64) * 7 + 1)),
                    dur(f(*w * 60)),
                );
            }
            let _ = write!(
                out,
                r#"<li class="ds-prow{}">
        <span class="who">{}{}</span>
        <span class="weeks" role="img" aria-label="{}">{wk}</span>
        <span class="num mono{}">{}</span>
        <span class="num total"><span class="mono">{}</span><span class="ds-split" title="{}% hands-on, {}% watching"><span class="hand" style="flex-grow:{}"></span><span class="ai" style="flex-grow:{}"></span></span></span>
        <span class="num last"><span class="when">{}{}</span>{}</span>
      </li>"#,
                if linked { " linked" } else { "" },
                if linked {
                    format!(
                        r#"<a class="ds-prow__link" href="{}">{}</a>"#,
                        esc(&project_url(&p.name, Range::Month)),
                        mark(&p.name)
                    )
                } else {
                    format!(r#"<b class="ds-none">{}</b>"#, esc(&p.name))
                },
                if p.stack.is_empty() {
                    String::new()
                } else {
                    format!(
                        r#"<span class="stack">{}</span>"#,
                        esc(&p.stack.join(" · "))
                    )
                },
                plural(p.active_days as u64, "active day"),
                if p.week_seconds > 0 { "" } else { " zero" },
                if p.week_seconds > 0 {
                    dur(f(p.week_seconds))
                } else {
                    "–".into()
                },
                dur(f(p.total_seconds)),
                p.hand_share,
                100 - p.hand_share,
                p.hand_share,
                100 - p.hand_share,
                esc(&last_active(m.tz, now_of(m), p.last_ts)),
                if linked { ICON_ARROW } else { "" },
                if p.today_seconds > 0 {
                    format!(
                        r#"<span class="today mono">{} today</span>"#,
                        dur(f(p.today_seconds))
                    )
                } else {
                    String::new()
                },
            );
        }
        out.push_str("</ul></section>");
    }
    out.push_str("</div>");
    out
}

/// "Now" for a model drawn just now.
fn now_of(m: &Model) -> DateTime<Tz> {
    chrono::Utc::now().with_timezone(&m.tz)
}

// ---- one project ------------------------------------------------------------------------------

pub fn project(m: &Model, name: &str, range: Range) -> String {
    let back = format!(r#"<a class="ds-back" href="/projects">{ICON_BACK}Projects</a>"#);
    let Some(p) = project_detail(m, name) else {
        return format!(
            r#"<header class="ds-head"><div>{back}<h1 class="ds-title">{}</h1></div></header><section class="ds-card"><h2 class="ds-card__title ds-card__title--sm">Nothing recorded for {}</h2><p class="ds-sub">No time counted on this project yet.</p></section>"#,
            esc(name),
            esc(name)
        );
    };
    let span = range.days();
    let first_work = p.rows.iter().position(|r| r.p.hand + r.p.ai > 0);
    let slice = match span {
        Some(_) => last(&p.rows, span),
        None => &p.rows[first_work.unwrap_or(0)..],
    };
    let sum = |f: &dyn Fn(&model::ProjectDayRow) -> u64, rs: &[&model::ProjectDayRow]| {
        rs.iter().map(|r| f(r)).sum::<u64>()
    };
    let sl: Vec<&model::ProjectDayRow> = slice.iter().collect();
    let hand = sum(&|r| r.p.hand, &sl);
    let ai = sum(&|r| r.p.ai, &sl);
    let away = sum(&|r| r.p.away, &sl);
    let counted = hand + ai;
    let active_days = sl.iter().filter(|r| r.p.hand + r.p.ai > 0).count();
    let kept_rows: Vec<&model::ProjectDayRow> = match span {
        Some(n) => {
            let (lo, hi) = (add_days(m.end, -(n as i64) - 6), add_days(m.end, -7));
            p.rows
                .iter()
                .filter(|r| r.date >= lo && r.date <= hi)
                .collect()
        }
        None => p.rows.iter().collect(),
    };
    let own = sum(&|r| r.p.own_lines, &sl);
    let agent = sum(&|r| r.p.agent_lines, &sl);
    let tokens = sum(&|r| tokens_of(&r.p.tokens), &sl);
    let cost: f64 = sl.iter().map(|r| r.p.cost_usd).sum();
    let reprompts = ratio(sum(&|r| r.p.reprompts, &sl), sum(&|r| r.p.tasks, &sl));
    let kept = pct(
        sum(&|r| r.p.ai_lines_kept, &kept_rows),
        sum(&|r| r.p.ai_lines_checked, &kept_rows),
    );
    let own_pct = pct(own, own + agent);
    let hand_pct = share(hand, counted);
    let langs = sum_maps(p.rows.iter().map(|r| &r.p.languages));
    let tool = sum_maps(p.rows.iter().map(|r| &r.p.tools))
        .into_iter()
        .next();
    let mut stack: Vec<String> = langs.iter().take(2).map(|s| s.name.clone()).collect();
    stack.extend(tool.map(|t| t.name));
    let stack = stack.join(" · ");
    let lines = |n: u64| plural(n, "line");
    let ranges: Vec<(String, &str, bool)> = Range::ALL
        .iter()
        .map(|r| (project_url(name, *r), r.label(), *r == range))
        .collect();
    let cols: Vec<(NaiveDate, u64, u64, u64)> = sl
        .iter()
        .map(|r| (r.date, r.p.hand, r.p.ai, r.p.away))
        .collect();
    let cal_days: Vec<(NaiveDate, u64)> =
        p.rows.iter().map(|r| (r.date, r.p.hand + r.p.ai)).collect();
    format!(
        r#"<header class="ds-head"><div class="ds-titlecol">{back}<h1 class="ds-title">{}</h1>
      <p class="ds-meta">{}<span>{} · last active {}</span></p></div>
    <div class="ds-actions">{}</div></header>
  <section class="ds-hero ds-hero--project" aria-labelledby="p-hero">
    <div class="ds-hero__total">
      <span class="ds-hero__label" id="p-hero">Effort, {}</span>
      <span class="ds-hero__value">{}</span>
      <span class="ds-split ds-hero__split" role="img" aria-label="{hand_pct}% hands-on, {}% watching">{}</span>
      <span class="ds-hero__key"><span><i class="dk-hand"></i>{hand_pct}% hands-on</span><span><i class="dk-ai"></i>{}% watching</span>{}</span>
    </div>
    {}
    <dl class="ds-facts ds-facts--row">
      <div><dt>Active days</dt><dd class="ds-fact mono">{active_days}<span class="of"> of {}</span></dd></div>
      <div><dt>Prompts</dt><dd class="ds-fact mono">{}</dd></div>
      <div><dt>Commits</dt><dd class="ds-fact mono">{}</dd></div>
      <div><dt>Average active day</dt><dd class="ds-fact mono">{}</dd></div>
    </dl>
  </section>
  <div class="ds-duo">
    <section class="ds-card ds-card--log" aria-labelledby="p-log"><div class="ds-card__head"><h2 id="p-log" class="ds-card__title">Recent work</h2></div>{}</section>
    <section class="ds-card" aria-labelledby="p-steer"><div class="ds-card__head"><h2 id="p-steer" class="ds-card__title ds-card__title--sm">How you steer it</h2></div>
      <div class="ds-lead" title="Prompts after the first, per agent session"><span class="ds-lead__value">{}</span><span class="ds-lead__label">reprompts per session</span></div>
      <dl class="ds-kv">
        <div title="AI-written lines still there a week later"><dt>AI code kept</dt><dd class="mono">{}</dd></div>
        <div title="Times you sent a file back to the agent"><dt>Rework rounds</dt><dd class="mono">{}</dd></div>
        <div title="A tool call failed, you told the agent what to do, and it then worked"><dt>Failures you steered through</dt><dd class="mono">{}</dd></div>
        <div title="Check-ins answered for Byte"><dt>Check-ins</dt><dd class="mono">{}</dd></div>
      </dl>
      <div class="ds-authors"><div class="ds-authors__head"><h3>Who wrote the code</h3><span class="mono">{}</span></div>
        {}
      </div>
    </section>
  </div>
  <div class="ds-trio">
    <section class="ds-card" aria-labelledby="p-lang"><div class="ds-card__head"><h2 id="p-lang" class="ds-card__title ds-card__title--sm">Languages</h2></div>{}</section>
    <section class="ds-card" aria-labelledby="p-tools"><div class="ds-card__head"><h2 id="p-tools" class="ds-card__title ds-card__title--sm">Tools</h2></div>{}</section>
    <section class="ds-card" aria-labelledby="p-tok"><div class="ds-card__head"><h2 id="p-tok" class="ds-card__title ds-card__title--sm">Tokens and cost</h2></div>
      {}
    </section>
  </div>
  <section class="ds-card" aria-labelledby="p-cal"><div class="ds-card__head"><h2 id="p-cal" class="ds-card__title">Every day on {}</h2></div>{}</section>"#,
        esc(name),
        if stack.is_empty() {
            String::new()
        } else {
            format!(r#"<span class="mono">{}</span>"#, esc(&stack))
        },
        first_work.map_or("Nothing counted yet".into(), |i| format!(
            "Since {}",
            long_date(p.rows[i].date)
        )),
        esc(&last_active(m.tz, now_of(m), p.last_ts).to_lowercase()),
        segmented("Date range", &ranges),
        esc(&range.label().to_lowercase()),
        dur(f(counted)),
        100 - hand_pct,
        if counted > 0 {
            format!(
                r#"<span class="hand" style="flex-grow:{hand}"></span><span class="ai" style="flex-grow:{ai}"></span>"#
            )
        } else {
            r#"<span class="none"></span>"#.into()
        },
        if counted > 0 { 100 - hand_pct } else { 0 },
        if away > 0 {
            format!(
                r#"<span><i class="dk-away dk-hatched"></i>{} unattended</span>"#,
                dur(f(away))
            )
        } else {
            String::new()
        },
        effort_columns(&cols),
        sl.len(),
        thousands(sum(&|r| r.p.prompts, &sl)),
        thousands(sum(&|r| r.p.commits, &sl)),
        dur(if active_days > 0 {
            f(counted) / active_days as f64
        } else {
            0.0
        }),
        work_log(&p.log, m.end),
        reprompts.map_or("–".into(), one_place),
        kept.map_or("–".into(), |k| format!("{k}%")),
        sum(&|r| r.p.rework_rounds, &sl),
        sum(&|r| r.p.fix_loops, &sl),
        sum(&|r| r.checkins, &sl),
        own_pct.map_or("–".into(), |p| format!("{p}% yours")),
        if own + agent > 0 {
            format!(
                r#"<span class="ds-split ds-authors__split" role="img" aria-label="{} typed by you, {} by the agent or pasted">{}{}</span>
        <dl class="ds-authors__key"><div><dt><i class="dk-hand"></i>Typed by you</dt><dd class="mono">{}</dd></div><div><dt><i class="dk-ai"></i>Agent or pasted</dt><dd class="mono">{}</dd></div></dl>"#,
                lines(own),
                lines(agent),
                if own > 0 {
                    format!(r#"<span class="hand" style="flex-grow:{own}"></span>"#)
                } else {
                    String::new()
                },
                if agent > 0 {
                    format!(r#"<span class="ai" style="flex-grow:{agent}"></span>"#)
                } else {
                    String::new()
                },
                lines(own),
                lines(agent),
            )
        } else {
            r#"<p class="ds-sub">No commits yet.</p>"#.into()
        },
        ranks(
            &with_other(sum_maps(sl.iter().map(|r| &r.p.languages)), counted, 6),
            counted
        ),
        ranks(
            &sum_maps(sl.iter().map(|r| &r.p.tools))
                .into_iter()
                .take(6)
                .collect::<Vec<_>>(),
            counted
        ),
        if tokens == 0 {
            r#"<p class="ds-sub">No agent tokens in this range.</p>"#.to_string()
        } else {
            format!(
                r#"<div class="ds-lead"><span class="ds-lead__value">{}</span><span class="ds-lead__label">at API prices, {} tokens</span></div><dl class="ds-kv"><div><dt>Per active day</dt><dd class="mono">{}</dd></div></dl>"#,
                dollars(cost),
                compact_number(tokens),
                dollars(if active_days > 0 {
                    cost / active_days as f64
                } else {
                    0.0
                }),
            )
        },
        esc(name),
        calendar(
            &cal_days,
            if span.is_some() {
                slice.first().map(|r| r.date)
            } else {
                None
            },
            m.end
        ),
    )
}

fn log_day_label(d: NaiveDate, end: NaiveDate) -> String {
    if d == end {
        "Today".into()
    } else if d == add_days(end, -1) {
        "Yesterday".into()
    } else {
        short_day(d)
    }
}

fn log_entry(e: &LogEntry<'_>) -> String {
    match e {
        LogEntry::Session {
            at,
            end,
            seconds,
            counted: true,
            prompts,
        } => format!(
            r#"<span class="main"><b class="mono">{}</b> session</span><span class="sub mono">{at}–{end}{}</span>"#,
            dur(f(*seconds)),
            if *prompts > 0 {
                format!(" · {}", plural(*prompts, "prompt"))
            } else {
                String::new()
            }
        ),
        LogEntry::Session { seconds, .. } => format!(
            r#"<span class="main quiet">Agent ran alone for {}</span><span class="sub">Not counted: nobody was there</span>"#,
            dur(f(*seconds))
        ),
        LogEntry::Marker { marker: k, .. } => match k.kind {
            MarkerKind::Commit => format!(
                r#"<span class="main">Commit <code class="mono">{}</code>{}</span>{}"#,
                esc(k
                    .commit
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .unwrap_or("without a hash")),
                if k.by_agent {
                    r#"<span class="tag">agent</span>"#
                } else {
                    ""
                },
                if k.lines_added.is_some() || k.lines_removed.is_some() {
                    format!(
                        r#"<span class="sub mono"><span class="plus">+{}</span> <span>−{}</span></span>"#,
                        k.lines_added.unwrap_or(0),
                        k.lines_removed.unwrap_or(0)
                    )
                } else {
                    String::new()
                }
            ),
            MarkerKind::Snapshot => format!(
                r#"<span class="main">Snapshot on <b>{}</b></span><span class="sub mono">{} changed{}</span>"#,
                esc(k
                    .branch
                    .as_deref()
                    .filter(|b| !b.is_empty())
                    .unwrap_or("a detached head")),
                plural(u64::from(k.files_changed.unwrap_or(0)), "file"),
                k.commit
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .map_or(String::new(), |c| format!(" · {}", esc(c)))
            ),
            kind => match k.text.as_deref().filter(|t| !t.is_empty()) {
                Some(t) => format!(
                    r#"<span class="main note">{}</span><span class="sub">{}</span>"#,
                    esc(t),
                    if kind == MarkerKind::Note {
                        "Note"
                    } else {
                        "Check-in"
                    }
                ),
                None => format!(
                    r#"<span class="main">{}</span>"#,
                    if kind == MarkerKind::Note {
                        "Wrote a note"
                    } else {
                        "Answered a check-in"
                    }
                ),
            },
        },
    }
}

fn log_kind(e: &LogEntry<'_>) -> String {
    match e {
        LogEntry::Session { counted, .. } => {
            format!("g-session{}", if *counted { "" } else { " g-away" })
        }
        LogEntry::Marker { marker, .. } => format!(
            "g-{}",
            match marker.kind {
                MarkerKind::Checkin => "checkin",
                MarkerKind::Note => "note",
                MarkerKind::Snapshot => "snapshot",
                MarkerKind::Commit => "commit",
            }
        ),
    }
}

/// What happened in one project, newest first: the app's ProjectLog. The days scroll in a window
/// as tall as the card; the pills (dashboard.js) jump to the start of the day they name.
fn work_log(log: &[LogDay<'_>], end: NaiveDate) -> String {
    if log.is_empty() {
        return r#"<p class="ds-sub">Sessions, commits and check-ins show up here as you work on it.</p>"#.into();
    }
    let mut days = String::new();
    for day in log {
        let _ = write!(
            days,
            r#"<li class="day" data-label="{}" data-dur="{}"><h3 class="day-head"><span>{}</span><span class="mono day-total">{}</span></h3><ol class="entries">"#,
            esc(&log_day_label(day.date, end)),
            if day.seconds > 0 {
                dur(f(day.seconds))
            } else {
                String::new()
            },
            log_day_label(day.date, end),
            if day.seconds > 0 {
                dur(f(day.seconds))
            } else {
                "nothing counted".into()
            },
        );
        for e in day.entries.iter().rev() {
            let at = match e {
                LogEntry::Session { at, .. } | LogEntry::Marker { at, .. } => at,
            };
            let _ = write!(
                days,
                r#"<li class="entry"><span class="at mono">{at}</span><span class="glyph {}" aria-hidden="true"></span><span class="body">{}</span></li>"#,
                log_kind(e),
                log_entry(e)
            );
        }
        days.push_str("</ol></li>");
    }
    format!(
        r#"<div class="ds-log" data-log>
    <div class="ds-log__scroller" tabindex="0" role="region" aria-label="Recent work, newest day first"><ol class="ds-log__days">{days}</ol></div>
    <div class="ds-log__top is-hidden" inert><button type="button" class="ds-jump" data-logjump="prev"></button></div>
    <div class="ds-log__fade is-hidden" inert><button type="button" class="ds-jump" data-logjump="next"></button></div>
  </div>"#
    )
}

// ---- Recaps -----------------------------------------------------------------------------------

pub fn recaps_page(m: &Model, unit: Unit, back: i64) -> String {
    let (from, to) = model::period(unit, back, m.end);
    let can_back = from > m.since;
    let recs = recaps(m, from, to);
    let by_date: HashMap<NaiveDate, &model::Recap> = recs.iter().map(|r| (r.date, r)).collect();
    let total: u64 = recs.iter().map(|r| r.effort()).sum();
    let hand: u64 = recs.iter().map(|r| r.hand).sum();
    let active = recs.iter().filter(|r| r.effort() > 0).count();
    let ceiling = (recs.iter().map(|r| r.effort()).max().unwrap_or(1).max(1) as f64 / 3600.0)
        .ceil()
        .max(1.0)
        * 3600.0;
    let unit_word = if unit == Unit::Week { "week" } else { "month" };
    let mut delta: Option<i64> = None;
    if !recs.is_empty() {
        let (pf, _) = model::period(unit, back + 1, m.end);
        let same = recaps(m, pf, add_days(pf, recs.len() as i64 - 1));
        if same.len() >= recs.len() {
            delta = Some(total as i64 - same.iter().map(|r| r.effort()).sum::<u64>() as i64);
        }
    }
    let mut pm: Vec<(String, u64)> = Vec::new();
    for r in &recs {
        for (name, s) in &r.projects {
            match pm.iter_mut().find(|p| &p.0 == name) {
                Some(p) => p.1 += s,
                None => pm.push((name.clone(), *s)),
            }
        }
    }
    pm.sort_by_key(|p| std::cmp::Reverse(p.1));
    let shown = &pm[..pm.len().min(6)];
    let top_p = pm.first().map_or(1, |p| p.1).max(1);
    let same_month = from.month() == to.month() && from.year() == to.year();
    let range_label = match unit {
        Unit::Month => from.format("%B %Y").to_string(),
        Unit::Week => format!(
            "{} – {}",
            if same_month {
                from.format("%-d").to_string()
            } else {
                day_month(from)
            },
            to.format("%-d %b %Y")
        ),
    };
    let name = match (back, unit) {
        (0, _) => format!("This {unit_word}"),
        (1, _) => format!("Last {unit_word}"),
        (_, Unit::Week) => format!("Week of {}", day_month(from)),
        (_, Unit::Month) => from.format("%B").to_string(),
    };

    // Newest first, runs of quiet days folded into one line.
    enum Entry<'a> {
        Day(&'a model::Recap),
        Quiet {
            id: NaiveDate,
            from: NaiveDate,
            to: NaiveDate,
            n: u32,
        },
    }
    let mut entries: Vec<Entry<'_>> = Vec::new();
    for r in recs.iter().rev() {
        if r.effort() > 0 {
            entries.push(Entry::Day(r));
            continue;
        }
        if let Some(Entry::Quiet { from, n, .. }) = entries.last_mut() {
            if *from == add_days(r.date, 1) {
                *from = r.date;
                *n += 1;
                continue;
            }
        }
        entries.push(Entry::Quiet {
            id: r.date,
            from: r.date,
            to: r.date,
            n: 1,
        });
    }
    // Where each day's column jumps to: its own entry, or the quiet run holding it.
    let mut target: HashMap<NaiveDate, NaiveDate> = HashMap::new();
    for e in &entries {
        match e {
            Entry::Day(r) => {
                target.insert(r.date, r.date);
            }
            Entry::Quiet { id, from, to, .. } => {
                let mut d = *from;
                while d <= *to {
                    target.insert(d, *id);
                    d = add_days(d, 1);
                }
            }
        }
    }

    let mut cols = String::new();
    let mut d = from;
    while d <= to {
        let label = if unit == Unit::Week {
            d.format("%a").to_string()
        } else {
            d.day().to_string()
        };
        match by_date.get(&d) {
            None => {
                let _ = write!(
                    cols,
                    r#"<span class="col none" aria-hidden="true"><span class="stack"></span><span class="day mono">{label}</span></span>"#
                );
            }
            Some(r) => {
                let s = r.effort();
                let _ = write!(
                    cols,
                    r##"<a class="col" href="#rday-{}" aria-label="{}: {}. Show the day." title="{}: {} ({} hands-on, {} watching)"><span class="stack" style="height:{}%">{}{}</span><span class="day mono{}">{label}</span></a>"##,
                    iso(target.get(&d).copied().unwrap_or(d)),
                    short_day(d),
                    dur(f(s)),
                    short_day(d),
                    dur(f(s)),
                    dur(f(r.hand)),
                    dur(f(r.ai)),
                    f(s) / ceiling * 100.0,
                    if r.ai > 0 {
                        format!(r#"<span class="ai" style="flex-grow:{}"></span>"#, r.ai)
                    } else {
                        String::new()
                    },
                    if r.hand > 0 {
                        format!(r#"<span class="hand" style="flex-grow:{}"></span>"#, r.hand)
                    } else {
                        String::new()
                    },
                    if d == m.end { " today" } else { "" },
                );
            }
        }
        d = add_days(d, 1);
    }

    let mut days_html = String::new();
    for e in &entries {
        match e {
            Entry::Day(r) => {
                let mut chips = String::new();
                if !r.projects.is_empty() {
                    chips.push_str(r#"<ul class="chips" aria-label="Projects">"#);
                    for (name, s) in r.projects.iter().take(4) {
                        if name == "No project" {
                            let _ = write!(
                                chips,
                                r#"<li><span class="chip none">{} <span class="mono">{}</span></span></li>"#,
                                esc(name),
                                dur(f(*s))
                            );
                        } else {
                            let _ = write!(
                                chips,
                                r#"<li><a class="chip" href="{}">{} <span class="mono">{}</span></a></li>"#,
                                esc(&project_url(name, Range::Month)),
                                esc(name),
                                dur(f(*s))
                            );
                        }
                    }
                    if r.projects.len() > 4 {
                        let _ = write!(
                            chips,
                            r#"<li class="chip-more">+{}</li>"#,
                            r.projects.len() - 4
                        );
                    }
                    chips.push_str("</ul>");
                }
                let _ = write!(
                    days_html,
                    r#"<li id="rday-{}" class="entry">
        <span class="when"><span class="dnum">{}</span><span class="wd">{}</span></span>
        <div class="body"><p class="summary">{}</p>
          {chips}
          <span class="meta">{} hands-on · {} watching{}{}</span></div>
        <span class="sum"><span class="mono">{}</span><span class="ds-split" aria-hidden="true"><span class="hand" style="flex-grow:{}"></span><span class="ai" style="flex-grow:{}"></span></span></span>
      </li>"#,
                    iso(r.date),
                    r.date.day(),
                    if r.date == m.end {
                        "Today".to_string()
                    } else {
                        r.date.format("%a").to_string()
                    },
                    esc(&r.summary),
                    dur(f(r.hand)),
                    dur(f(r.ai)),
                    if r.checkins > 0 {
                        format!(" · {}", plural(r.checkins, "check-in"))
                    } else {
                        String::new()
                    },
                    if r.away > 0 {
                        format!(" · {} unattended", dur(f(r.away)))
                    } else {
                        String::new()
                    },
                    dur(f(r.effort())),
                    r.hand,
                    r.ai,
                );
            }
            Entry::Quiet { id, from, to, n } => {
                let label = if *n == 1 {
                    from.format("%a %-d %b").to_string()
                } else {
                    format!("{} – {}", from.format("%a %-d"), to.format("%a %-d %b"))
                };
                let _ = write!(
                    days_html,
                    r#"<li id="rday-{}" class="quiet"><span>{label}</span><span class="rule" aria-hidden="true"></span><span>{}</span></li>"#,
                    iso(*id),
                    if *n == 1 {
                        "Nothing tracked".to_string()
                    } else {
                        format!("{n} days, nothing tracked")
                    }
                );
            }
        }
    }

    let step = |dir: i64, label: &str, icon: &str, on: bool| {
        if on {
            format!(
                r#"<a href="{}" aria-label="{label}" data-step="{dir}">{icon}</a>"#,
                esc(&recaps_url(unit, back - dir))
            )
        } else {
            format!(r#"<span aria-disabled="true" aria-label="{label}" class="off">{icon}</span>"#)
        }
    };
    let units: Vec<(String, &str, bool)> = vec![
        (recaps_url(Unit::Week, 0), "Week", unit == Unit::Week),
        (recaps_url(Unit::Month, 0), "Month", unit == Unit::Month),
    ];
    let actions = format!(
        r#"<div class="ds-stepper" role="group" aria-label="Period">{}<span class="ds-stepper__name">{}</span>{}</div>{}"#,
        step(-1, &format!("Previous {unit_word}"), ICON_LEFT, can_back),
        esc(&name),
        step(1, &format!("Next {unit_word}"), ICON_RIGHT, back > 0),
        segmented("Range", &units),
    );
    let mut where_html = String::new();
    if pm.is_empty() {
        let _ = write!(
            where_html,
            r#"<p class="ds-sub">Nothing counted in this {unit_word}.</p>"#
        );
    } else {
        where_html.push_str(r#"<ul class="ds-rproj">"#);
        for (name, s) in shown {
            let _ = write!(
                where_html,
                r#"<li><span class="pname">{}<span class="mono">{}</span></span><span class="pbar" aria-hidden="true"><span style="width:{}%"></span></span></li>"#,
                project_link(name, &esc(name)),
                dur(f(*s)),
                f(*s) / f(top_p) * 100.0
            );
        }
        where_html.push_str("</ul>");
        if pm.len() > shown.len() {
            let _ = write!(
                where_html,
                r#"<p class="ds-sub">{} more, {}</p>"#,
                pm.len() - shown.len(),
                dur(f(pm[shown.len()..].iter().map(|p| p.1).sum()))
            );
        }
    }
    let delta_html = match delta {
        Some(dl) if dl != 0 || total > 0 => format!(
            r#"<span class="ds-delta">{} {}</span>"#,
            if dl == 0 {
                "Same".to_string()
            } else {
                format!(
                    "{}{}",
                    if dl > 0 { "+" } else { "−" },
                    dur(dl.unsigned_abs() as f64)
                )
            },
            if back == 0 {
                format!("on this point last {unit_word}")
            } else {
                format!("on the {unit_word} before")
            }
        ),
        _ => String::new(),
    };
    format!(
        r#"{}
  <div class="ds-duo ds-duo--recap">
    <section class="ds-card ds-effort" aria-labelledby="r-chart">
      <div class="ds-figures">
        <div class="lead"><h2 id="r-chart" class="ds-sub">Effort</h2><span class="ds-figure">{}</span>{delta_html}</div>
        <div><span class="ds-sub">Active days</span><span class="ds-figure ds-figure--sm">{active}<span class="of">&nbsp;of {}</span></span></div>
        <div><span class="ds-sub">Per active day</span><span class="ds-figure ds-figure--sm">{}</span></div>
        <div><span class="ds-sub">Hands-on</span><span class="ds-figure ds-figure--sm">{}%</span></div>
      </div>
      <div class="ds-rchart{}"><span class="ds-rchart__ceil mono" aria-hidden="true">{}</span>
        <div class="ds-rchart__cols">{cols}</div>
      </div>
      <div class="ds-key" aria-hidden="true"><i class="dk-hand"></i>Hands-on <i class="dk-ai"></i>Watching</div>
    </section>
    <section class="ds-card" aria-labelledby="r-where"><h2 id="r-where" class="ds-card__title ds-card__title--sm">Where the time went</h2>
      {where_html}
    </section>
  </div>
  <section class="ds-card" aria-labelledby="r-days"><div class="ds-card__head"><h2 id="r-days" class="ds-card__title">Day by day</h2></div>
    {}
  </section>"#,
        head(&esc(&range_label), "Recaps", &actions),
        dur(f(total)),
        recs.len(),
        dur(if active > 0 {
            f(total) / active as f64
        } else {
            0.0
        }),
        share(hand, total),
        if unit == Unit::Month { " month" } else { "" },
        dur(ceiling),
        if entries.is_empty() {
            format!(r#"<p class="ds-sub">Nothing tracked yet in this {unit_word}.</p>"#)
        } else {
            format!(r#"<ol class="ds-rdays">{days_html}</ol>"#)
        },
    )
}

// ---- Snapshots --------------------------------------------------------------------------------

fn snap_ref(s: &Snapshot<'_>) -> String {
    if s.commit.is_empty() {
        format!("Session {}", s.window)
    } else {
        format!(
            "{} · {}",
            if s.branch.is_empty() {
                "detached"
            } else {
                s.branch
            },
            s.commit
        )
    }
}

fn snap_files(n: u32) -> String {
    if n == 0 {
        "Clean".into()
    } else {
        format!("{} changed", plural(u64::from(n), "file"))
    }
}

/// A snapshot's picture in its frame; the commit (or the time) stands in when it has none.
fn snap_frame(s: &Snapshot<'_>, large: bool) -> String {
    let cls = format!(
        "ds-frame{}{}",
        if large { " ds-frame--lg" } else { "" },
        if s.picture.is_some() { " has-pic" } else { "" }
    );
    match s.picture {
        None => format!(
            r#"<span class="{cls}" aria-hidden="true"><span class="mono">{}</span></span>"#,
            esc(if s.commit.is_empty() { &s.at } else { s.commit })
        ),
        Some(p) => format!(
            r#"<span class="{cls}"><img src="{}" alt="{}"{} decoding="async" draggable="false"></span>"#,
            picture_url(p, if large { "full.jpg" } else { "thumb.jpg" }),
            esc(&format!(
                "Your screen on {} at {}, {}",
                format_day(s.date),
                s.at,
                s.project
            )),
            if large { "" } else { r#" loading="lazy""# }
        ),
    }
}

/// Opens the snapshot in the viewer (dashboard.js); without the script, a picture opens on its own.
fn shot_open(s: &Snapshot<'_>, class: &str, label: Option<&str>, inner: &str) -> String {
    let aria = label.map_or(String::new(), |l| format!(r#" aria-label="{}""#, esc(l)));
    match s.picture {
        Some(p) => format!(
            r#"<a class="{class}" href="{}" data-shot="{}"{aria}>{inner}</a>"#,
            picture_url(p, "full.jpg"),
            s.ts
        ),
        None => format!(
            r#"<button type="button" class="{class}" data-shot="{}"{aria}>{inner}</button>"#,
            s.ts
        ),
    }
}

/// The snapshots the viewer steps through, for dashboard.js.
fn viewer_data(list: &[&Snapshot<'_>]) -> String {
    let rows: Vec<serde_json::Value> = list
        .iter()
        .map(|s| {
            serde_json::json!({
                "ts": s.ts,
                "picture": s.picture,
                "verified": s.verified,
                "project": s.project,
                "day": format_day(s.date),
                "at": s.at,
                "frame": snap_frame(s, true),
                "ref": snap_ref(s),
                "files": if s.commit.is_empty() { None } else { Some(snap_files(s.files)) },
                "window": s.window,
            })
        })
        .collect();
    // `<` never appears outside a string in JSON, so this keeps `</script>` out of the page.
    serde_json::Value::Array(rows)
        .to_string()
        .replace('<', "\\u003c")
}

pub fn snapshots_page(m: &Model, by_project: bool, project: Option<&str>) -> String {
    let all = snapshots(m);
    let week_from = monday(m.end);
    let this_week = all.iter().filter(|s| s.date >= week_from).count();
    let mut projects: Vec<(&str, Vec<&Snapshot<'_>>)> = Vec::new();
    for s in &all {
        match projects.iter_mut().find(|p| p.0 == s.project) {
            Some(p) => p.1.push(s),
            None => projects.push((&s.project, vec![s])),
        }
    }
    let active = project.filter(|p| projects.iter().any(|x| x.0 == *p));
    let list: Vec<&Snapshot<'_>> = all
        .iter()
        .filter(|s| active.is_none_or(|a| s.project == a))
        .collect();
    let actions = if projects.len() > 1 && active.is_none() {
        segmented(
            "Show snapshots by",
            &[
                (snapshots_url(false, None), "Days", !by_project),
                (snapshots_url(true, None), "Projects", by_project),
            ],
        )
    } else {
        String::new()
    };
    let body = if all.is_empty() {
        r#"<section class="ds-snap-empty"><img src="/img/byte-nerd.png" alt="" width="96" height="92"><h2 class="ds-card__title">Catch it while it works</h2><p>A snapshot keeps the branch and commit you were on, with a picture of your screen. Take one from the app and it shows up here. Only you can see the pictures.</p></section>"#.to_string()
    } else {
        let mut chips = String::new();
        if projects.len() > 1 {
            let _ = write!(
                chips,
                r#"<div class="ds-chips" role="group" aria-label="Project"><a class="chip" href="{}"{}>All projects<span class="mono">{}</span></a>"#,
                snapshots_url(by_project, None),
                if active.is_none() {
                    r#" aria-current="true""#
                } else {
                    ""
                },
                all.len()
            );
            for (name, items) in &projects {
                let _ = write!(
                    chips,
                    r#"<a class="chip" href="{}"{}>{}<span class="mono">{}</span></a>"#,
                    esc(&snapshots_url(false, Some(name))),
                    if active == Some(*name) {
                        r#" aria-current="true""#
                    } else {
                        ""
                    },
                    esc(name),
                    items.len()
                );
            }
            chips.push_str("</div>");
        }
        if by_project && active.is_none() {
            let mut out = format!(r#"{chips}<ul class="ds-shots">"#);
            for (name, items) in &projects {
                let cover = items
                    .iter()
                    .find(|s| s.picture.is_some())
                    .unwrap_or(&items[0]);
                let _ = write!(
                    out,
                    r#"<li><a class="ds-shot" href="{}"><span class="ds-stackframe" data-depth="{}">{}</span><span class="meta"><span class="top"><b>{}</b><span class="mono">{}</span></span><span class="ref mono">Last {} · {}</span></span></a></li>"#,
                    esc(&snapshots_url(false, Some(name))),
                    items.len().min(3),
                    snap_frame(cover, false),
                    esc(name),
                    items.len(),
                    short_day(items[0].date),
                    items[0].at,
                );
            }
            out.push_str("</ul>");
            out
        } else {
            let latest = list[0];
            let title = |s: &Snapshot<'_>| {
                if active.is_some() {
                    (if s.branch.is_empty() {
                        "detached"
                    } else {
                        s.branch
                    })
                    .to_string()
                } else {
                    s.project.clone()
                }
            };
            let sub = |s: &Snapshot<'_>| {
                if active.is_some() {
                    if s.commit.is_empty() {
                        format!("Session {}", s.window)
                    } else {
                        format!("{} · {}", s.commit, snap_files(s.files))
                    }
                } else {
                    snap_ref(s)
                }
            };
            let mut by_day: Vec<(NaiveDate, Vec<&Snapshot<'_>>)> = Vec::new();
            for s in &list[1..] {
                match by_day.iter_mut().find(|d| d.0 == s.date) {
                    Some(d) => d.1.push(s),
                    None => by_day.push((s.date, vec![s])),
                }
            }
            let mut days = String::new();
            for (date, items) in &by_day {
                let _ = write!(
                    days,
                    r#"<section class="ds-snapday" aria-labelledby="sd-{0}"><h2 id="sd-{0}" class="ds-snapday__title">{1}<span class="mono">{2}</span></h2><ul class="ds-shots">"#,
                    iso(*date),
                    format_day(*date),
                    items.len()
                );
                for s in items {
                    let inner = format!(
                        r#"{}<span class="meta"><span class="top"><b>{}</b><span class="mono">{}</span></span><span class="ref mono">{}</span></span>"#,
                        snap_frame(s, false),
                        esc(&title(s)),
                        s.at,
                        esc(&sub(s))
                    );
                    let _ = write!(days, "<li>{}</li>", shot_open(s, "ds-shot", None, &inner));
                }
                days.push_str("</ul></section>");
            }
            format!(
                r#"{chips}<section class="ds-card ds-latest" aria-labelledby="s-latest">{}
        <div class="facts"><div><span class="when mono">{} · {}</span><h2 id="s-latest" class="ds-card__title">{}</h2></div>
          <dl class="ds-kv"><div><dt>Branch</dt><dd class="mono">{}</dd></div><div><dt>Commit</dt><dd class="mono">{}</dd></div><div><dt>Working tree</dt><dd>{}</dd></div><div><dt>Session</dt><dd class="mono">{}</dd></div>{}</dl>
          {}</div></section>
        {days}
        <script type="application/json" id="ds-snaps">{}</script>"#,
                shot_open(
                    latest,
                    "ds-latest__open",
                    Some("Open the latest snapshot"),
                    &snap_frame(latest, true)
                ),
                format_day(latest.date),
                latest.at,
                esc(&latest.project),
                esc(if !latest.branch.is_empty() {
                    latest.branch
                } else if !latest.commit.is_empty() {
                    "detached"
                } else {
                    "–"
                }),
                esc(if latest.commit.is_empty() {
                    "–"
                } else {
                    latest.commit
                }),
                if latest.commit.is_empty() {
                    "–".to_string()
                } else {
                    snap_files(latest.files)
                },
                latest.window,
                if latest.verified {
                    r#"<div><dt>Picture</dt><dd>Verified at capture time</dd></div>"#
                } else {
                    ""
                },
                if latest.picture.is_some() {
                    ""
                } else {
                    r#"<p class="ds-sub">No picture of this one yet. The app uploads it within a minute of taking it.</p>"#
                },
                viewer_data(&list),
            )
        }
    };
    let eyebrow = format!(
        "{this_week} this week{}",
        if projects.len() > 1 && active.is_none() {
            format!("&ensp;·&ensp;{}", plural(projects.len() as u64, "project"))
        } else {
            String::new()
        }
    );
    format!("{}{body}", head(&eyebrow, "Snapshots", &actions))
}

// ---- Settings and the empty state -------------------------------------------------------------

pub fn avatar(v: &Viewer, large: bool) -> String {
    let initial = v
        .name
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into());
    let cls = if large {
        "ds-avatar ds-avatar--lg"
    } else {
        "ds-avatar"
    };
    match &v.picture {
        Some(src) => format!(
            r#"<span class="{cls}" data-initial="{}" aria-hidden="true"><img src="{}" alt="" width="52" height="52" referrerpolicy="no-referrer" decoding="async"></span>"#,
            esc(&initial),
            esc(src)
        ),
        None => format!(
            r#"<span class="{cls}" aria-hidden="true">{}</span>"#,
            esc(&initial)
        ),
    }
}

/// Nothing has been counted on any computer yet.
pub fn start(m: &Model, v: &Viewer) -> String {
    format!(
        r#"{}<section class="ds-start"><div><h2>Nothing counted yet</h2><p>Install the app and sign in there with this same Hack Club account. Your hours show up here a few minutes after you start working.</p><div class="btn-row"><a class="btn btn--primary" href="{DOWNLOAD}">Download the beta</a></div></div><img src="/img/byte-wave.png" alt="" width="180" height="172"></section>"#,
        head(
            &format_day(m.end),
            &format!("{}, {}", v.greeting(), v.first_name()),
            ""
        ),
    )
}

/// The server couldn't put the page together.
pub fn trouble() -> String {
    r#"<p class="ds-status">The server didn’t answer just now. Reload in a minute to see your hours.</p>"#.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use hindsight_core::api::{HistoryDay, HistoryProject, HistoryResponse, RollupsResponse};
    use hindsight_core::rollup::{Block, DayRollup, Marker};

    fn marker(ts: i64, kind: MarkerKind, project: &str) -> Marker {
        Marker {
            ts,
            kind,
            project: Some(project.into()),
            text: (kind == MarkerKind::Note).then(|| "<b>tests</b> green".into()),
            branch: (kind == MarkerKind::Snapshot).then(|| "main".into()),
            commit: matches!(kind, MarkerKind::Snapshot | MarkerKind::Commit)
                .then(|| "abc1234".into()),
            files_changed: Some(3),
            lines_added: Some(10),
            lines_removed: Some(2),
            by_agent: kind == MarkerKind::Commit,
        }
    }

    /// A busy Thursday in Warsaw: two sessions (one with nobody there), a commit, a note and
    /// a snapshot, with a picture.
    fn busy() -> (Model, Viewer) {
        let tz: Tz = "Europe/Warsaw".parse().unwrap();
        let at = |h: u32, m: u32| {
            tz.with_ymd_and_hms(2026, 11, 26, h, m, 0)
                .unwrap()
                .timestamp_millis()
        };
        let day = DayRollup {
            date: "2026-11-26".into(),
            prompts: 12,
            tasks: 4,
            reprompts: 2,
            languages: [("Rust".to_string(), 3000)].into(),
            tools: [("Claude Code".to_string(), 3600)].into(),
            blocks: vec![
                Block {
                    start: at(9, 0),
                    end: at(10, 30),
                    counted: true,
                    project: Some("my <app>".into()),
                    prompts: 12,
                    seconds: 5400,
                },
                Block {
                    start: at(10, 40),
                    end: at(11, 0),
                    counted: false,
                    project: Some("my <app>".into()),
                    prompts: 0,
                    seconds: 1200,
                },
            ],
            markers: vec![
                marker(at(9, 30), MarkerKind::Commit, "my <app>"),
                marker(at(9, 45), MarkerKind::Note, "my <app>"),
                marker(at(10, 0), MarkerKind::Snapshot, "my <app>"),
            ],
            ..DayRollup::default()
        };
        let history = HistoryResponse {
            days: vec![HistoryDay {
                date: "2026-11-26".into(),
                projects: vec![HistoryProject {
                    project: Some("my <app>".into()),
                    human_seconds: 3000,
                    ai_assisted_seconds: 2400,
                    unattended_seconds: 1200,
                    checkins: 1,
                }],
            }],
            kept: None,
            summaries: Vec::new(),
        };
        let today = NaiveDate::from_ymd_opt(2026, 11, 26).unwrap();
        let m = model::build(
            tz,
            today,
            &history,
            Some(&RollupsResponse { days: vec![day] }),
            vec![crate::snapshots::Picture {
                ts: at(10, 0) + 2000,
                verified: true,
            }],
        );
        let mut v = Viewer::sample("orpheus");
        v.name = "Orpheus Dino".into();
        v.now = tz.with_ymd_and_hms(2026, 11, 26, 12, 0, 0).unwrap();
        (m, v)
    }

    #[test]
    fn today_lists_the_newest_session_first() {
        let (m, v) = busy();
        let page = today(&m, &v);
        let row = |i: usize| page.find(&format!(r#"<li data-i="{i}" class="#)).unwrap();
        assert!(
            row(1) < row(0),
            "the 10:40 session lists above the 09:00 one"
        );
    }

    #[test]
    fn every_page_draws_a_busy_day() {
        let (m, v) = busy();
        let home = home(&m, &v, Range::Week);
        assert!(home.contains("Good afternoon, Orpheus"));
        assert!(home.contains("1h 30m"));
        assert!(home.contains("my &lt;app&gt;"));
        assert!(!home.contains("my <app>"));

        let today = today(&m, &v);
        assert!(today.contains("09:00–10:30"));
        assert!(today.contains("Unattended, you were away"));
        assert!(today.contains("&lt;b&gt;tests&lt;/b&gt; green"));
        assert!(today.contains(r#"class="ds-tl__now""#));

        let page = project(&m, "my <app>", Range::Month);
        assert!(page.contains("Commit <code class=\"mono\">abc1234</code>"));
        assert!(page.contains("Agent ran alone for 20m"));
        assert!(page.contains("/projects/my%20%3Capp%3E?range=7d"));

        let recaps = recaps_page(&m, Unit::Week, 0);
        assert!(recaps.contains(r##"href="#rday-2026-11-26""##));
        assert!(recaps.contains(r#"id="rday-2026-11-26""#));

        let snaps = snapshots_page(&m, false, None);
        assert!(snaps.contains("/api/v1/snapshots/"));
        assert!(snaps.contains(r#"id="ds-snaps""#));
        assert!(!snaps.contains("<b>tests"));
        assert!(snaps.contains("Verified at capture time"));
        assert!(snaps.contains(r#""verified":true"#));

        let list = projects(&m, Sort::Recent, "APP");
        assert!(list.contains("my &lt;<mark>app</mark>&gt;"));
        assert!(projects(&m, Sort::Name, "nothing like it").contains("No project matches"));
        assert!(project(&m, "elsewhere", Range::Week).contains("Nothing recorded for elsewhere"));
    }

    #[test]
    fn addresses_keep_only_what_differs_from_the_default() {
        assert_eq!(home_url(Range::Week), "/");
        assert_eq!(home_url(Range::All), "/?range=all");
        assert_eq!(projects_url(Sort::Recent, " "), "/projects");
        assert_eq!(
            projects_url(Sort::Time, "a b"),
            "/projects?sort=time&q=a%20b"
        );
        assert_eq!(recaps_url(Unit::Week, 0), "/recaps");
        assert_eq!(recaps_url(Unit::Month, 2), "/recaps?unit=month&back=2");
        assert_eq!(snapshots_url(true, None), "/snapshots?view=projects");
    }
}
