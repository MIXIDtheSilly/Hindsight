//! The Usage tab: agent tokens and what they'd cost, by model, agent, project and day. The
//! desktop app's Usage page (apps/desktop/src/routes/(app)/usage, lib/usage.ts) on the web,
//! built from each day's rollup (`models`, `agents` and the per-project `tokens`).
//!
//! The range, the cache switch and the models' sort are in the address, like Home's range:
//! `/usage?range=90d&cache=off&sort=runs`. The one thing the web can't show is what your plan
//! cost, which only the app knows, so the panel counts the agent runs in its place.

use std::collections::HashMap;
use std::fmt::Write;

use chrono::NaiveDate;
use hindsight_core::pricing::Tokens;
use hindsight_core::rollup::UsageRow;

use super::model::{last, project_name, Day, Model};
use super::text::{day_month, esc, long_date, monday, short_day, thousands};
use super::views::{head, project_url, segmented};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageRange {
    Week,
    Month,
    Quarter,
    All,
}

impl UsageRange {
    const ALL: [UsageRange; 4] = [
        UsageRange::Week,
        UsageRange::Month,
        UsageRange::Quarter,
        UsageRange::All,
    ];

    /// 30 days unless the address says otherwise, as in the app.
    pub fn parse(s: Option<&str>) -> UsageRange {
        match s {
            Some("7d") => UsageRange::Week,
            Some("90d") => UsageRange::Quarter,
            Some("all") => UsageRange::All,
            _ => UsageRange::Month,
        }
    }

    fn id(self) -> &'static str {
        match self {
            UsageRange::Week => "7d",
            UsageRange::Month => "30d",
            UsageRange::Quarter => "90d",
            UsageRange::All => "all",
        }
    }

    fn label(self) -> &'static str {
        match self {
            UsageRange::Week => "7 days",
            UsageRange::Month => "30 days",
            UsageRange::Quarter => "90 days",
            UsageRange::All => "All time",
        }
    }

    fn days(self) -> Option<usize> {
        match self {
            UsageRange::Week => Some(7),
            UsageRange::Month => Some(30),
            UsageRange::Quarter => Some(90),
            UsageRange::All => None,
        }
    }
}

/// How the models are ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Cost,
    Tokens,
    Runs,
}

impl Sort {
    const ALL: [Sort; 3] = [Sort::Cost, Sort::Tokens, Sort::Runs];

    pub fn parse(s: Option<&str>) -> Sort {
        match s {
            Some("tokens") => Sort::Tokens,
            Some("runs") => Sort::Runs,
            _ => Sort::Cost,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Sort::Cost => "cost",
            Sort::Tokens => "tokens",
            Sort::Runs => "runs",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Sort::Cost => "Cost",
            Sort::Tokens => "Tokens",
            Sort::Runs => "Runs",
        }
    }
}

/// What the page is showing, and so what every link on it keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub range: UsageRange,
    /// Cache reads and writes counted in the token totals.
    pub cache: bool,
    pub sort: Sort,
}

impl Choice {
    /// The page's address, leaving out what's already the default.
    fn url(self) -> String {
        let mut parts = Vec::new();
        if self.range != UsageRange::Month {
            parts.push(format!("range={}", self.range.id()));
        }
        if !self.cache {
            parts.push("cache=off".into());
        }
        if self.sort != Sort::Cost {
            parts.push(format!("sort={}", self.sort.id()));
        }
        if parts.is_empty() {
            "/usage".into()
        } else {
            format!("/usage?{}", parts.join("&"))
        }
    }
}

// ---- the four kinds of token -----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    CacheRead,
    Input,
    CacheWrite,
    Output,
}

/// Cheapest per token first: how bars stack (from the base) and how the legend reads.
const BY_PRICE: [Kind; 4] = [Kind::CacheRead, Kind::Input, Kind::CacheWrite, Kind::Output];

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Kind::CacheRead => "cache_read",
            Kind::Input => "input",
            Kind::CacheWrite => "cache_write",
            Kind::Output => "output",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::CacheRead => "Cache read",
            Kind::Input => "Input",
            Kind::CacheWrite => "Cache write",
            Kind::Output => "Output",
        }
    }

    fn of(self, t: &Tokens) -> u64 {
        match self {
            Kind::CacheRead => t.cache_read,
            Kind::Input => t.input,
            Kind::CacheWrite => t.cache_write,
            Kind::Output => t.output,
        }
    }
}

/// The kind with the most tokens in `t`: always drawn, however small the bar.
fn biggest(t: &Tokens) -> Kind {
    BY_PRICE
        .into_iter()
        .reduce(|a, k| if k.of(t) > a.of(t) { k } else { a })
        .unwrap_or(Kind::Output)
}

fn strip(t: &Tokens) -> Tokens {
    Tokens {
        cache_read: 0,
        cache_write: 0,
        ..*t
    }
}

/// Share of prompt tokens served from the cache: reads over everything the model was sent.
fn hit_rate(t: &Tokens) -> Option<f64> {
    let sent = t.input + t.cache_read + t.cache_write;
    (sent > 0).then(|| t.cache_read as f64 / sent as f64)
}

fn sum_some(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

// ---- the numbers -----------------------------------------------------------------------------

/// A model, agent or project with its runs and tokens over the range.
#[derive(Debug, Clone, PartialEq)]
struct Line {
    key: String,
    label: String,
    runs: u64,
    tokens: Tokens,
    total: u64,
    /// `None` when nothing here has a known price.
    cost: Option<f64>,
    /// Of every token in the range.
    share: f64,
}

/// Rows of every day added up by key, in the order they first showed up.
fn lines(
    rows: impl IntoIterator<Item = (String, u64, Tokens, Option<f64>)>,
    label: impl Fn(&str) -> String,
    total: u64,
) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for (key, runs, tokens, cost) in rows {
        let i = *at.entry(key.clone()).or_insert_with(|| {
            out.push(Line {
                label: label(&key),
                key,
                runs: 0,
                tokens: Tokens::default(),
                total: 0,
                cost: None,
                share: 0.0,
            });
            out.len() - 1
        });
        let l = &mut out[i];
        l.runs += runs;
        l.tokens.add(&tokens);
        l.cost = sum_some(l.cost, cost);
    }
    for l in &mut out {
        l.total = l.tokens.total();
        l.share = if total > 0 {
            l.total as f64 / total as f64
        } else {
            0.0
        };
    }
    out
}

struct View<'a> {
    days: &'a [Day],
    tokens: Tokens,
    total: u64,
    /// Every token, cache included, whatever the switch says: an empty range is empty either way.
    full_total: u64,
    runs: u64,
    /// At API prices, for the models with a price.
    cost: f64,
    /// Tokens from models without a price, which `cost` leaves out.
    unpriced: u64,
    /// What cache reads saved against the input price; `None` when no priced model read it.
    saved: Option<f64>,
    hit_rate: Option<f64>,
    models: Vec<Line>,
    agents: Vec<Line>,
    projects: Vec<Line>,
}

fn view(m: &Model, c: Choice) -> View<'_> {
    let days = last(&m.days, c.range.days());
    let count = |t: &Tokens| if c.cache { *t } else { strip(t) };
    let mut full = Tokens::default();
    let mut tokens = Tokens::default();
    let mut cost = 0.0;
    let mut saved = None;
    for d in days {
        full.add(&d.tokens);
        tokens.add(&count(&d.tokens));
        cost += d.cost_usd;
        for r in d.models.values() {
            saved = sum_some(saved, r.cache_saved_usd);
        }
    }
    let total = tokens.total();
    let rows = |pick: fn(&Day) -> &std::collections::BTreeMap<String, UsageRow>| {
        days.iter()
            .flat_map(move |d| pick(d).iter())
            .map(|(k, r)| (k.clone(), u64::from(r.runs), count(&r.tokens), r.cost_usd))
            .collect::<Vec<_>>()
    };
    let models = lines(rows(|d| &d.models), model_label, total);
    let agents = lines(rows(|d| &d.agents), agent_label, total);
    let projects: Vec<Line> = lines(
        days.iter().flat_map(|d| {
            d.projects.iter().map(|p| {
                (
                    project_name(&p.project).to_string(),
                    0,
                    count(&p.tokens),
                    Some(p.cost_usd),
                )
            })
        }),
        str::to_string,
        total,
    )
    .into_iter()
    .filter(|p| p.total > 0)
    .collect();
    View {
        days,
        tokens,
        total,
        full_total: full.total(),
        runs: models.iter().map(|l| l.runs).sum(),
        cost,
        unpriced: models
            .iter()
            .filter(|l| l.cost.is_none())
            .map(|l| l.total)
            .sum(),
        saved,
        hit_rate: hit_rate(&full),
        models,
        agents,
        projects,
    }
}

// ---- names -----------------------------------------------------------------------------------

/// `claude_code` -> `Claude Code`; a source we don't know keeps its key.
fn agent_label(key: &str) -> String {
    match key {
        "claude_code" => "Claude Code",
        "codex" => "Codex",
        "cursor_agent" => "Cursor",
        "antigravity_agent" => "Antigravity",
        "gemini_cli" => "Gemini CLI",
        "copilot" => "Copilot",
        "zed_agent" => "Zed",
        "opencode" => "OpenCode",
        other => other,
    }
    .to_string()
}

/// A model id as people say it: `claude-opus-5-5-20261101[1m]` -> `Opus 5.5 · 1M`,
/// `gpt-6.2-sol` -> `GPT-6.2 Sol`, `deepseek-v4.1-flash-free` -> `DeepSeek V4.1 Flash Free`.
fn model_label(id: &str) -> String {
    if id == "unknown" {
        return "Not reported".into();
    }
    let raw = id.trim();
    if let Some(name) = claude_label(raw) {
        return name;
    }
    let word = |w: &str| match w.to_ascii_lowercase().as_str() {
        "gpt" => "GPT".to_string(),
        "deepseek" => "DeepSeek".into(),
        "glm" => "GLM".into(),
        "qwen" => "Qwen".into(),
        "xai" => "xAI".into(),
        _ => {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        }
    };
    // Drop a provider prefix (`openai/gpt-6`) and a trailing date.
    let mut base = raw.rsplit('/').next().unwrap_or(raw);
    if let Some((head, tail)) = base.rsplit_once('-') {
        if is_date(tail) {
            base = head;
        }
    }
    let words: Vec<&str> = base
        .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .collect();
    let Some((first, rest)) = words.split_first() else {
        return raw.to_string();
    };
    // GPT keeps its version joined on: GPT-6.2.
    if first.eq_ignore_ascii_case("gpt") {
        if let Some((v, more)) = rest.split_first() {
            if v.starts_with(|c: char| c.is_ascii_digit()) {
                return std::iter::once(format!("GPT-{v}"))
                    .chain(more.iter().map(|w| word(w)))
                    .collect::<Vec<_>>()
                    .join(" ");
            }
        }
    }
    words.iter().map(|w| word(w)).collect::<Vec<_>>().join(" ")
}

fn is_date(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit())
}

/// `claude-<family>-<major>[-<minor>][-<date>][[1m]]`, else `None`.
fn claude_label(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let (body, long) = match lower.strip_suffix("[1m]") {
        Some(b) => (b, true),
        None => (lower.as_str(), false),
    };
    let mut parts = body.split('-');
    if parts.next()? != "claude" {
        return None;
    }
    let family = parts.next()?;
    let major = parts.next()?;
    if family.is_empty()
        || !family.bytes().all(|b| b.is_ascii_alphabetic())
        || major.is_empty()
        || !major.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut minor = None;
    let mut rest: Vec<&str> = parts.collect();
    if let Some(m) = rest.first() {
        if (1..=2).contains(&m.len()) && m.bytes().all(|b| b.is_ascii_digit()) {
            minor = Some(*m);
            rest.remove(0);
        }
    }
    match rest.as_slice() {
        [] => {}
        [d] if is_date(d) => {}
        _ => return None,
    }
    let mut name = format!("{}{} {major}", family[..1].to_uppercase(), &family[1..]);
    if let Some(m) = minor {
        let _ = write!(name, ".{m}");
    }
    if long {
        name.push_str(" · 1M");
    }
    Some(name)
}

// ---- formatting ------------------------------------------------------------------------------

/// `3_412_000` -> `3.4M`, `48_200` -> `48.2K`, `912` -> `912`.
fn compact(n: u64) -> String {
    let one = |v: f64| {
        if v >= 100.0 {
            format!("{}", v.round())
        } else {
            let s = format!("{v:.1}");
            s.strip_suffix(".0").map_or(s.clone(), str::to_string)
        }
    };
    let f = n as f64;
    if f >= 1e9 {
        format!("{}B", one(f / 1e9))
    } else if f >= 1e6 {
        format!("{}M", one(f / 1e6))
    } else if f >= 1e3 {
        format!("{}K", one(f / 1e3))
    } else {
        n.to_string()
    }
}

/// API dollars; no known price shows as a dash, never `$0`.
fn usd(v: Option<f64>) -> String {
    match v {
        None => "–".into(),
        Some(v) if v > 0.0 && v < 0.01 => "<$0.01".into(),
        Some(v) if v < 100.0 => format!("${v:.2}"),
        Some(v) => format!("${}", thousands(v.round().max(0.0) as u64)),
    }
}

fn percent(v: Option<f64>, digits: usize) -> String {
    v.map_or("–".into(), |v| format!("{:.*}%", digits, v * 100.0))
}

fn tokens_word(n: u64) -> String {
    format!("{} tokens", thousands(n))
}

/// One line per kind, priciest first, for a bar's tooltip.
fn breakdown(t: &Tokens) -> String {
    BY_PRICE
        .iter()
        .rev()
        .map(|k| format!("{}  {}", k.label(), thousands(k.of(t))))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---- the page --------------------------------------------------------------------------------

const PRICE_NOTE: &str = "API prices. Claude Code’s 1-hour cache writes are priced as 5-minute writes, so long sessions read slightly low.";

pub fn page(m: &Model, c: Choice) -> String {
    let v = view(m, c);
    let range_label = c.range.label().to_lowercase();
    let period = match (c.range, v.days.first()) {
        (UsageRange::All, _) | (_, None) => format!("Since {}", long_date(m.since)),
        (_, Some(d)) => format!("{} to today", short_day(d.date)),
    };
    let ranges: Vec<(String, &str, bool)> = UsageRange::ALL
        .iter()
        .map(|r| (Choice { range: *r, ..c }.url(), r.label(), *r == c.range))
        .collect();
    let switch = format!(
        r#"<a class="ds-ucache" href="{}" role="switch" aria-checked="{}" title="{}"><span>Cache</span><span class="ds-ucache__track" aria-hidden="true"><span class="knob"></span></span></a>"#,
        esc(&Choice {
            cache: !c.cache,
            ..c
        }
        .url()),
        c.cache,
        if c.cache {
            "Take cache reads and writes out of the token counts"
        } else {
            "Count cache reads and writes in the tokens"
        },
    );
    let actions = format!("{switch}{}", segmented("Date range", &ranges));
    let top = head(&esc(&period), "Usage", &actions);

    if !m.detailed {
        return format!(
            r#"{top}<p class="ds-status">Agent usage didn’t load just now. Reload in a minute to see it.</p>"#
        );
    }
    if v.full_total == 0 {
        let title = if c.range == UsageRange::All {
            "No agent tokens yet".to_string()
        } else {
            format!("No agent tokens in the last {range_label}")
        };
        let more = if c.range == UsageRange::All {
            String::new()
        } else {
            format!(
                r#"<a class="ds-pill ds-uempty__more" href="{}">Show all time {}</a>"#,
                esc(&Choice {
                    range: UsageRange::All,
                    ..c
                }
                .url()),
                super::views::ICON_RIGHT
            )
        };
        return format!(
            r#"{top}
  <section class="ds-card ds-uempty" aria-labelledby="u-empty"><h2 id="u-empty" class="ds-card__title ds-card__title--sm">{}</h2><p class="ds-sub ds-sub--body">Tokens come from finished agent runs: each one says which model it used and how many tokens it took.</p>{more}</section>"#,
            esc(&title)
        );
    }

    let kinds: Vec<Kind> = BY_PRICE
        .into_iter()
        .filter(|k| k.of(&v.tokens) > 0)
        .collect();
    let mut split = String::new();
    let mut key = String::new();
    for k in &kinds {
        let n = k.of(&v.tokens);
        let _ = write!(
            split,
            r#"<span class="tk-{}" style="flex-grow:{n}"></span>"#,
            k.key()
        );
        let _ = write!(
            key,
            r#"<span title="{}"><i class="tk tk-{}"></i>{} {}</span>"#,
            tokens_word(n),
            k.key(),
            k.label(),
            percent(Some(n as f64 / v.total.max(1) as f64), 0)
        );
    }
    let split_label = kinds
        .iter()
        .map(|k| {
            format!(
                "{} {}",
                percent(Some(k.of(&v.tokens) as f64 / v.total.max(1) as f64), 0),
                k.label().to_lowercase()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let fact = |dt: &str, dd: String, title: &str| {
        format!(
            r#"<div title="{}"><dt>{dt}</dt><dd class="ds-fact">{dd}</dd></div>"#,
            esc(title)
        )
    };
    let price_title = if v.unpriced > 0 {
        format!(
            "{PRICE_NOTE} {} are from models without a price.",
            tokens_word(v.unpriced)
        )
    } else {
        PRICE_NOTE.to_string()
    };
    let sorts: Vec<(String, &str, bool)> = Sort::ALL
        .iter()
        .map(|s| {
            (
                format!("{}#u-models", Choice { sort: *s, ..c }.url()),
                s.label(),
                *s == c.sort,
            )
        })
        .collect();
    let agents_shown = v.agents.len().max(3);
    let mut projects = v.projects.clone();
    projects.sort_by_key(|p| std::cmp::Reverse(p.total));

    format!(
        r#"{top}
  <section class="ds-hero" aria-labelledby="ds-hero-label">
    <div class="ds-hero__total">
      <span class="ds-hero__label" id="ds-hero-label">Tokens{}, {}</span>
      <span class="ds-hero__value" title="{}">{}</span>
      <span class="ds-split ds-hero__split ds-usplit" role="img" aria-label="{}">{split}</span>
      <span class="ds-hero__key">{key}</span>
    </div>
    <dl class="ds-facts">
      {}
      {}
      {}
      {}
    </dl>
  </section>
  <section class="ds-card" aria-labelledby="u-time"><div class="ds-card__head"><h2 id="u-time" class="ds-card__title">Tokens per {}</h2></div>{}</section>
  <section class="ds-card" id="u-models" aria-labelledby="u-models-title"><div class="ds-card__head"><h2 id="u-models-title" class="ds-card__title">Models</h2><div class="ds-useg">{}</div></div>{}</section>
  <div class="ds-duo ds-duo--even">
    <section class="ds-card" aria-labelledby="u-agents"><div class="ds-card__head"><h2 id="u-agents" class="ds-card__title ds-card__title--sm">Agents</h2></div>{}</section>
    <section class="ds-card" aria-labelledby="u-projects"><div class="ds-card__head"><h2 id="u-projects" class="ds-card__title ds-card__title--sm">Projects</h2></div>{}</section>
  </div>"#,
        if c.cache { "" } else { " without cache" },
        esc(&range_label),
        tokens_word(v.total),
        compact(v.total),
        esc(&split_label),
        fact("At API prices", usd(Some(v.cost)), &price_title),
        fact(
            "Agent runs",
            thousands(v.runs),
            "Finished agent runs that reported their tokens"
        ),
        fact(
            "Cache hit rate",
            percent(v.hit_rate, 0),
            "Cache reads over everything sent to the model: input, cache reads and cache writes"
        ),
        fact(
            "Cache savings",
            usd(v.saved),
            "What the cache reads would have cost at the input price, minus what they cost"
        ),
        if v.days.len() > 92 { "week" } else { "day" },
        columns(v.days, c.cache),
        segmented("Sort models by", &sorts),
        table(
            &v.models,
            "Model",
            c.sort,
            false,
            None,
            false,
            "These days were counted before models were kept."
        ),
        table(
            &v.agents,
            "Agent",
            Sort::Tokens,
            true,
            None,
            false,
            "These days were counted before agents were kept."
        ),
        table(
            &projects[..projects.len().min(agents_shown + 1)],
            "Project",
            Sort::Tokens,
            true,
            Some(agents_shown),
            true,
            "No project carried tokens in this range."
        ),
    )
}

/// Tokens per day (per week past three months), stacked by kind, cheapest per token at the
/// base. The legend under it doubles as the readout: the range's totals, or the exact numbers
/// of the day under the pointer (dashboard.js, `[data-ucols]`).
fn columns(days: &[Day], cache: bool) -> String {
    struct Bucket {
        date: NaiveDate,
        label: String,
        tokens: Tokens,
        cost: f64,
    }
    let by_week = days.len() > 92;
    let mut buckets: Vec<Bucket> = Vec::new();
    for d in days {
        let t = if cache { d.tokens } else { strip(&d.tokens) };
        let start = if by_week { monday(d.date) } else { d.date };
        match buckets.last_mut() {
            Some(b) if by_week && b.date == start => {
                b.tokens.add(&t);
                b.cost += d.cost_usd;
            }
            _ => buckets.push(Bucket {
                date: start,
                label: if by_week {
                    format!("Week of {}", day_month(start))
                } else {
                    short_day(d.date)
                },
                tokens: t,
                cost: d.cost_usd,
            }),
        }
    }
    let mut range = Tokens::default();
    for b in &buckets {
        range.add(&b.tokens);
    }
    let peak = buckets
        .iter()
        .map(|b| b.tokens.total())
        .max()
        .unwrap_or(0)
        .max(1);
    let best = buckets
        .iter()
        .filter(|b| b.tokens.total() > 0)
        .reduce(|a, b| {
            if b.tokens.total() > a.tokens.total() {
                b
            } else {
                a
            }
        });
    let used = buckets.iter().filter(|b| b.tokens.total() > 0).count();
    let unit = if by_week { "week" } else { "day" };
    let idle = best.map_or(String::new(), |b| {
        format!(
            r#"<span class="muted">Busiest {unit}</span> <b>{}</b> <span class="mono" title="{}">{} tokens</span> <span class="mono cost">{}</span>"#,
            esc(&b.label),
            tokens_word(b.tokens.total()),
            compact(b.tokens.total()),
            usd(Some(b.cost))
        )
    });

    let mut cols = String::new();
    for (i, b) in buckets.iter().enumerate() {
        let total = b.tokens.total();
        let read = format!(
            r#"<b>{}</b> <span class="mono">{}</span> <span class="mono cost">{}</span>"#,
            esc(&b.label),
            tokens_word(total),
            usd(Some(b.cost))
        );
        let inner = if total == 0 {
            r#"<span class="zero"></span>"#.to_string()
        } else {
            let mut segs = String::new();
            // Top to bottom, as the column draws them. A kind under ~2px of the column isn't
            // drawn (bar its biggest); the readout has its number.
            for k in BY_PRICE.iter().rev() {
                let n = k.of(&b.tokens);
                if n > 0 && (n as f64 / peak as f64 >= 0.012 || *k == biggest(&b.tokens)) {
                    let _ = write!(
                        segs,
                        r#"<span class="seg tk-{}" style="flex-grow:{n}"></span>"#,
                        k.key()
                    );
                }
            }
            format!(
                r#"<span class="stack" style="height:{}%;--i:{i}">{segs}</span>"#,
                total as f64 / peak as f64 * 100.0
            )
        };
        let _ = write!(
            cols,
            r#"<span class="ds-ucol" data-read="{}" data-k="{}">{inner}</span>"#,
            esc(&read),
            BY_PRICE
                .iter()
                .map(|k| k.of(&b.tokens).to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
    }

    let mut legend = String::new();
    for (i, k) in BY_PRICE.iter().enumerate() {
        let n = k.of(&range);
        if n == 0 {
            continue;
        }
        let _ = write!(
            legend,
            r#"<li data-i="{i}"><i class="tk tk-{}" aria-hidden="true"></i><span class="lbl">{}</span><span class="mono val" title="{}" data-idle="{}">{}</span></li>"#,
            k.key(),
            k.label(),
            tokens_word(n),
            compact(n),
            compact(n)
        );
    }
    let first = buckets.first().map_or(String::new(), |b| day_month(b.date));
    let density = match buckets.len() {
        n if n > 60 => " dense packed",
        n if n > 20 => " dense",
        _ => "",
    };
    format!(
        r#"<div class="ds-ucols" data-ucols data-idle="{}">
    <p class="ds-ucols__read" aria-live="polite">{idle}</p>
    <div class="ds-ucols__plot"><span class="ds-ucols__peak mono" aria-hidden="true">{}</span><div class="ds-ucols__cols{density}" role="img" tabindex="0" aria-label="Tokens per {unit}, {used} of {} with agent runs. Arrow keys read each {unit}.">{cols}</div></div>
    <div class="ds-ucols__axis mono" aria-hidden="true"><span>{}</span><span>{}</span></div>
    <ul class="ds-ucols__legend" aria-label="This range by kind">{legend}</ul>
  </div>"#,
        esc(&idle),
        compact(peak),
        buckets.len(),
        esc(&first),
        if by_week { "This week" } else { "Today" },
    )
}

/// Models, agents or projects, one row each: the name, a bar of its tokens split by kind (as
/// long as its share of the biggest row), then the numbers. The exact count of every kind is in
/// the bar's tooltip. `compact` (a half-width card) keeps tokens and cost. With `limit`, rows
/// past it are cut off under a fade, so the card ends level with its neighbour.
fn table(
    rows: &[Line],
    name: &str,
    sort: Sort,
    compact_cols: bool,
    limit: Option<usize>,
    link: bool,
    none: &str,
) -> String {
    if rows.is_empty() {
        return format!(r#"<p class="ds-empty">{}</p>"#, esc(none));
    }
    let mut sorted: Vec<&Line> = rows.iter().collect();
    sorted.sort_by(|a, b| match sort {
        Sort::Runs => b.runs.cmp(&a.runs).then(b.total.cmp(&a.total)),
        Sort::Tokens => b.total.cmp(&a.total),
        // By cost; rows with no price go last, biggest first: a dash isn't a small number.
        Sort::Cost => match (a.cost, b.cost) {
            (Some(x), Some(y)) => y.total_cmp(&x).then(b.total.cmp(&a.total)),
            (None, None) => b.total.cmp(&a.total),
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
        },
    });
    let peak = rows.iter().map(|r| r.total).max().unwrap_or(0).max(1);
    let cut = limit.filter(|l| sorted.len() > *l);
    let mut body = String::new();
    for r in &sorted {
        let label = esc(&r.label);
        let name_cell = if link && r.key != "No project" {
            format!(
                r#"<a class="ds-plink" href="{}">{label}</a>"#,
                esc(&project_url(&r.key, super::model::Range::Month))
            )
        } else {
            label
        };
        let mut bar = String::new();
        for k in BY_PRICE {
            let n = k.of(&r.tokens);
            // A kind too thin to see (under ~2px of the widest bar) isn't drawn, so a small row
            // reads as one bar; the tooltip still has its exact count.
            if n > 0 && (n as f64 / peak as f64 >= 0.006 || k == biggest(&r.tokens)) {
                let _ = write!(
                    bar,
                    r#"<span class="tk-{}" style="flex-grow:{n}"></span>"#,
                    k.key()
                );
            }
        }
        let share_digits = if r.share > 0.0 && r.share < 0.1 { 1 } else { 0 };
        let _ = write!(
            body,
            r#"<tr><th scope="row" class="name">{name_cell}</th><td class="bar-cell"><span class="bar" style="width:{}%" title="{}">{bar}</span></td>{}<td class="mono strong" title="{}">{}</td><td class="mono"{}>{}</td>{}</tr>"#,
            (r.total as f64 / peak as f64 * 100.0).max(1.0),
            esc(&breakdown(&r.tokens)),
            if compact_cols {
                String::new()
            } else {
                format!(r#"<td class="mono runs">{}</td>"#, thousands(r.runs))
            },
            tokens_word(r.total),
            compact(r.total),
            if r.cost.is_none() {
                r#" title="No API price for this model""#
            } else {
                ""
            },
            usd(r.cost),
            if compact_cols {
                String::new()
            } else {
                format!(
                    r#"<td class="mono share">{}</td>"#,
                    percent(Some(r.share), share_digits)
                )
            },
        );
    }
    format!(
        r#"<div class="ds-utable-wrap{}"{}><table class="ds-utable{}"><thead><tr><th scope="col" class="name">{}</th><th scope="col" class="bar-cell"><span class="sr-only">Tokens by kind</span></th>{}<th scope="col">Tokens</th><th scope="col">Cost</th>{}</tr></thead><tbody>{body}</tbody></table></div>"#,
        if cut.is_some() { " cut" } else { "" },
        cut.map_or(String::new(), |l| format!(r#" style="--rows:{l}""#)),
        if compact_cols { " compact" } else { "" },
        esc(name),
        if compact_cols {
            ""
        } else {
            r#"<th scope="col" class="runs">Runs</th>"#
        },
        if compact_cols {
            ""
        } else {
            r#"<th scope="col" class="share">Share</th>"#
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_read_as_people_say_them() {
        assert_eq!(model_label("claude-opus-5-5-20261101[1m]"), "Opus 5.5 · 1M");
        assert_eq!(model_label("claude-sonnet-5-5"), "Sonnet 5.5");
        assert_eq!(model_label("claude-haiku-4-20250101"), "Haiku 4");
        assert_eq!(model_label("gpt-6.2-sol"), "GPT-6.2 Sol");
        assert_eq!(
            model_label("deepseek-v4.1-flash-free"),
            "DeepSeek V4.1 Flash Free"
        );
        assert_eq!(model_label("openai/gpt-6-20260101"), "GPT-6");
        assert_eq!(model_label("unknown"), "Not reported");
        assert_eq!(agent_label("cursor_agent"), "Cursor");
        assert_eq!(agent_label("something_new"), "something_new");
    }

    #[test]
    fn numbers_are_compact_and_an_unknown_price_is_a_dash() {
        assert_eq!(compact(3_412_000), "3.4M");
        assert_eq!(compact(48_200), "48.2K");
        assert_eq!(compact(912), "912");
        assert_eq!(compact(2_000_000), "2M");
        assert_eq!(compact(150_400), "150K");
        assert_eq!(usd(None), "–");
        assert_eq!(usd(Some(0.004)), "<$0.01");
        assert_eq!(usd(Some(12.5)), "$12.50");
        assert_eq!(usd(Some(1234.4)), "$1,234");
    }

    #[test]
    fn the_address_keeps_only_what_differs_from_the_default() {
        let c = Choice {
            range: UsageRange::Month,
            cache: true,
            sort: Sort::Cost,
        };
        assert_eq!(c.url(), "/usage");
        assert_eq!(
            Choice {
                range: UsageRange::Quarter,
                cache: false,
                sort: Sort::Runs
            }
            .url(),
            "/usage?range=90d&cache=off&sort=runs"
        );
        assert_eq!(UsageRange::parse(Some("bogus")), UsageRange::Month);
    }

    #[test]
    fn rows_add_up_by_key_and_unpriced_stays_unpriced() {
        let t = |n| Tokens {
            input: n,
            ..Tokens::default()
        };
        let ls = lines(
            [
                ("a".to_string(), 1, t(10), Some(1.0)),
                ("b".to_string(), 2, t(30), None),
                ("a".to_string(), 1, t(10), None),
            ],
            str::to_string,
            50,
        );
        assert_eq!(ls.len(), 2);
        assert_eq!(ls[0].runs, 2);
        assert_eq!(ls[0].total, 20);
        assert_eq!(ls[0].cost, Some(1.0));
        assert_eq!(ls[1].cost, None);
        assert!((ls[1].share - 0.6).abs() < 1e-9);
    }

    /// Sixty days of two models, two agents and a few projects, every day with an hour counted.
    fn busy() -> Model {
        use hindsight_core::api::{HistoryDay, HistoryProject, HistoryResponse, RollupsResponse};
        use hindsight_core::rollup::{DayRollup, ProjectDay};
        let today = NaiveDate::from_ymd_opt(2026, 11, 26).unwrap();
        let mut history = Vec::new();
        let mut rollups = Vec::new();
        for back in 0..60u64 {
            let date = super::super::text::add_days(today, -(back as i64));
            let iso = super::super::text::iso(date);
            let n = (back * 7919 % 13 + 1) * 90_000;
            let tok = |scale: u64| Tokens {
                input: n * scale / 40,
                output: n * scale / 25,
                cache_read: n * scale,
                cache_write: n * scale / 12,
            };
            let row = |scale: u64, runs: u32, priced: bool| UsageRow {
                runs,
                tokens: tok(scale),
                cost_usd: priced.then_some(tok(scale).total() as f64 / 1e6),
                cache_saved_usd: priced.then_some(tok(scale).cache_read as f64 / 4e6),
            };
            let (opus, gpt) = (row(3, 4, true), row(1, 2, back % 3 != 0));
            let mut both = tok(3);
            both.add(&tok(1));
            let cost = opus.cost_usd.unwrap_or(0.0) + gpt.cost_usd.unwrap_or(0.0);
            let project = |name: &str, scale: u64| ProjectDay {
                project: Some(name.into()),
                tokens: tok(scale),
                cost_usd: tok(scale).total() as f64 / 1e6,
                ..ProjectDay::default()
            };
            rollups.push(DayRollup {
                date: iso.clone(),
                tokens: both,
                cost_usd: cost,
                models: [
                    ("claude-opus-5-5-20261101".to_string(), opus),
                    ("gpt-6.2-sol".to_string(), gpt),
                ]
                .into(),
                agents: [
                    ("claude_code".to_string(), opus),
                    ("codex".to_string(), gpt),
                ]
                .into(),
                projects: vec![
                    project("hindsight", 2),
                    project("my <app>", 1),
                    project("notes", 1),
                ],
                ..DayRollup::default()
            });
            history.push(HistoryDay {
                date: iso,
                projects: vec![HistoryProject {
                    project: Some("hindsight".into()),
                    human_seconds: 3600,
                    ai_assisted_seconds: 1800,
                    unattended_seconds: 0,
                    checkins: 0,
                }],
            });
        }
        let history = HistoryResponse {
            days: history,
            kept: None,
            summaries: Vec::new(),
        };
        super::super::model::build(
            chrono_tz::Tz::UTC,
            today,
            &history,
            Some(&RollupsResponse { days: rollups }),
            Vec::new(),
        )
    }

    #[test]
    fn the_page_draws_every_part_and_escapes_names() {
        let m = busy();
        let c = Choice {
            range: UsageRange::Month,
            cache: true,
            sort: Sort::Cost,
        };
        let page = page(&m, c);
        for part in [
            "Opus 5.5",
            "GPT-6.2 Sol",
            "Claude Code",
            "Codex",
            "Tokens per day",
            "data-ucols",
            r#"aria-checked="true""#,
            "/usage?cache=off",
            "my &lt;app&gt;",
        ] {
            assert!(page.contains(part), "missing {part}");
        }
        assert!(!page.contains("my <app>"));
        assert_eq!(page.matches(r#"class="ds-ucol""#).count(), 30);

        let off = super::page(
            &m,
            Choice {
                range: UsageRange::All,
                cache: false,
                ..c
            },
        );
        assert!(off.contains("Tokens without cache, all time"));
        assert!(!off.contains("tk-cache_read"));
    }
}
