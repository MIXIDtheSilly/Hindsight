//! The website's Settings page: the app's Settings tabs that belong to the account rather than
//! to one computer. Each tab is its own address (`/settings?tab=setup`); the forms and switches
//! save through the same API the app uses (`website/assets/dashboard.js`, "settings").

use std::fmt::Write;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use super::text::esc;
use super::views::{avatar, head, Viewer, DOWNLOAD, ICON_BACK};
use crate::apikeys::KeyRow;
use crate::oauth::{AppRow, GrantRow, USER_APP_SCOPES};
use crate::profile::DeviceRow;

/// What the Settings tabs show besides the profile, loaded for the tab being drawn.
#[derive(Debug, Default)]
pub struct SettingsData {
    pub devices: Vec<DeviceRow>,
    pub keys: Vec<KeyRow>,
    /// Apps the user let in (Connections).
    pub grants: Vec<GrantRow>,
    /// OAuth apps the user made (Developer).
    pub apps: Vec<AppRow>,
}

/// The tabs. The app has a Tracking tab too; its settings belong to each computer, so the
/// website leaves it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Profile,
    Appearance,
    Setup,
    Connections,
    Privacy,
    Keys,
    Apps,
}

impl SettingsTab {
    const ALL: [(SettingsTab, &'static str, &'static str); 7] = [
        (SettingsTab::Profile, "profile", "Profile"),
        (SettingsTab::Appearance, "appearance", "Appearance"),
        (SettingsTab::Setup, "setup", "Setup"),
        (SettingsTab::Connections, "connections", "Connections"),
        (SettingsTab::Privacy, "privacy", "Privacy"),
        (SettingsTab::Keys, "keys", "API keys"),
        (SettingsTab::Apps, "apps", "OAuth apps"),
    ];

    pub fn parse(s: Option<&str>) -> Self {
        // Keys and apps shared one Developer tab once; its old links land on the apps.
        let s = if s == Some("developer") {
            Some("apps")
        } else {
            s
        };
        Self::ALL
            .iter()
            .find(|(_, id, _)| Some(*id) == s)
            .map_or(SettingsTab::Profile, |(t, _, _)| *t)
    }
}

/// Which part of OAuth apps is open: the list, the form for a new one, or one app's own page.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AppView {
    #[default]
    List,
    New,
    One(uuid::Uuid),
}

impl AppView {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("new") => AppView::New,
            Some(id) => id.parse().map_or(AppView::List, AppView::One),
            None => AppView::List,
        }
    }
}

/// What Settings shows: a tab, and on OAuth apps, which part.
#[derive(Debug, Clone, Copy)]
pub struct Open {
    pub tab: SettingsTab,
    pub app: AppView,
}

impl From<SettingsTab> for Open {
    fn from(tab: SettingsTab) -> Self {
        Open {
            tab,
            app: AppView::List,
        }
    }
}

const CHEVRON_DOWN: &str = r#"<svg class="ds-st-chev" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m6 9 6 6 6-6"/></svg>"#;
// Lucide monitor and laptop (lucide.dev, ISC licence), as in the app.
/// Lucide's chevron-right (lucide.dev, ISC licence): a row that opens a page of its own.
const CHEVRON_RIGHT: &str = r#"<svg class="ds-st-go" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m9 18 6-6-6-6"/></svg>"#;
/// Lucide's camera (lucide.dev, ISC licence): the badge on an app's picture you can change.
const ICON_CAMERA: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M13.997 4a2 2 0 0 1 1.76 1.05l.486.9A2 2 0 0 0 18.003 7H20a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V9a2 2 0 0 1 2-2h1.997a2 2 0 0 0 1.759-1.048l.489-.904A2 2 0 0 1 10.004 4z"/><circle cx="12" cy="13" r="3"/></svg>"#;

/// An app's picture, or its initial on ink as the consent page draws it.
fn app_picture(name: &str, logo_url: Option<&str>) -> String {
    match logo_url {
        Some(u) => format!(r#"<img src="{}" alt="" width="44" height="44">"#, esc(u)),
        None => format!(
            r#"<span>{}</span>"#,
            esc(&name
                .trim()
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "?".into()))
        ),
    }
}

const ICON_MONITOR: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="20" height="14" x="2" y="3" rx="2"/><line x1="8" x2="16" y1="21" y2="21"/><line x1="12" x2="12" y1="17" y2="21"/></svg>"#;
const ICON_LAPTOP: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M18 5a2 2 0 0 1 2 2v8.526a2 2 0 0 0 .212.897l1.068 2.127a1 1 0 0 1-.9 1.45H3.62a1 1 0 0 1-.9-1.45l1.068-2.127A2 2 0 0 0 4 15.526V7a2 2 0 0 1 2-2z"/><path d="M20.054 15.987H3.946"/></svg>"#;

pub fn page(v: &Viewer, data: &SettingsData, open: Open) -> String {
    let tab = open.tab;
    let mut tabs = String::new();
    for (t, id, label) in SettingsTab::ALL {
        let href = if t == SettingsTab::Profile {
            "/settings".to_string()
        } else {
            format!("/settings?tab={id}")
        };
        // The current tab's underline is an element of its own, so it can slide to the next
        // tab across the page change, as the app's does (dashboard.css, view transitions).
        let (cur, bar) = if t == tab {
            (
                r#" aria-current="page""#,
                r#"<i class="ds-st-tabbar" aria-hidden="true"></i>"#,
            )
        } else {
            ("", "")
        };
        let _ = write!(tabs, r#"<a href="{href}"{cur}>{label}{bar}</a>"#);
    }
    let body = match tab {
        SettingsTab::Profile => profile(v),
        SettingsTab::Appearance => appearance(),
        SettingsTab::Setup => setup(v, &data.devices),
        SettingsTab::Connections => format!("{}{}", connections(v), connected(v, &data.grants)),
        SettingsTab::Privacy => privacy(v),
        SettingsTab::Keys => keys(v, &data.keys),
        SettingsTab::Apps => match open.app {
            AppView::List => app_list(&data.apps),
            AppView::New => new_app(),
            AppView::One(id) => match data.apps.iter().find(|a| a.id == id) {
                Some(a) => app_page(v, a),
                None => no_app(),
            },
        },
    };
    format!(
        r#"{}<div class="ds-st"><nav class="ds-st-tabs" aria-label="Settings">{tabs}</nav><div class="ds-st-stack">{body}</div></div>"#,
        head("Your account", "Settings", ""),
    )
}

fn profile(v: &Viewer) -> String {
    let p = &v.profile;
    let zone = v.now.timezone().name().to_string();
    let city = zone.rsplit('/').next().unwrap_or(&zone).replace('_', " ");
    let mut meta = format!(r#"<span class="mono">@{}</span>"#, esc(&p.username));
    if let Some(c) = &p.country {
        // dashboard.js puts the country's name in place of its code.
        let _ = write!(
            meta,
            r#"<span class="sep" aria-hidden="true">·</span><span data-country-name="{0}">{0}</span>"#,
            esc(c)
        );
    }
    let _ = write!(
        meta,
        r#"<span class="sep" aria-hidden="true">·</span><span><span class="mono">{}</span> in {}</span>"#,
        v.now.format("%H:%M"),
        esc(&city)
    );
    let locked = p
        .username_locked_until
        .map(|t| t.format("%-d %B").to_string());
    let username_hint = match &locked {
        Some(d) => format!("You can change it again on {d}."),
        None => "Once every 30 days.".into(),
    };
    let display = esc(p.display_name.as_deref().unwrap_or_default());
    let username = esc(&p.username);
    let country = esc(p.country.as_deref().unwrap_or_default());
    let tz = esc(p.timezone.as_deref().unwrap_or_default());
    let selected = |v: &str| {
        if v.is_empty() {
            String::new()
        } else {
            format!(r#"<option value="{v}" selected>{v}</option>"#)
        }
    };
    format!(
        r#"<section class="ds-card ds-st-who" aria-labelledby="st-who">
  {avatar}
  <div class="ds-st-who__text"><h2 id="st-who" class="ds-st-who__name">{name}</h2><p class="ds-st-who__meta">{meta}</p></div>
  <form method="post" action="/auth/logout"><button type="submit" class="btn btn--secondary">Sign out</button></form>
</section>
<section class="ds-st-group" aria-labelledby="st-details"><h2 id="st-details" class="ds-st-group__title">Your details</h2>
<form class="ds-card ds-st-form" data-profile-form novalidate aria-labelledby="st-details"
  data-initial-display_name="{display}" data-initial-username="{username}" data-initial-country="{country}" data-initial-timezone="{tz}">
  <div class="ds-st-fields">
    <div class="ds-st-field"><label for="st-display_name">Display name</label>
      <span class="ds-st-input"><input id="st-display_name" name="display_name" value="{display}" maxlength="60" autocomplete="nickname" placeholder="{username}" aria-describedby="st-display_name-note"></span>
      <span class="ds-st-note" id="st-display_name-note" data-note=""></span></div>
    <div class="ds-st-field"><label for="st-username">Username</label>
      <span class="ds-st-input"{disabled_attr}><span class="ds-st-prefix" aria-hidden="true">@</span><input id="st-username" class="mono" name="username" value="{username}" maxlength="32" autocomplete="username" autocapitalize="none" spellcheck="false"{disabled} aria-describedby="st-username-note"></span>
      <span class="ds-st-note" id="st-username-note" data-note="{hint}">{hint}</span></div>
    <div class="ds-st-field"><label for="st-country">Country</label>
      <span class="ds-st-input"><select id="st-country" name="country" data-fill="countries" data-value="{country}"><option value="">Not set</option>{country_option}</select>{CHEVRON_DOWN}</span></div>
    <div class="ds-st-field"><label for="st-timezone">Time zone</label>
      <span class="ds-st-input"><select id="st-timezone" name="timezone" data-fill="zones" data-value="{tz}"><option value="">Your browser’s, wherever you are</option>{tz_option}</select>{CHEVRON_DOWN}</span>
      <button type="button" class="ds-st-linkbtn" data-use-zone hidden>Use this browser’s</button></div>
    <div class="ds-st-field ds-st-field--wide"><label for="st-email">Email</label>
      <span class="ds-st-input" data-disabled="true"><input id="st-email" type="email" value="{email}" placeholder="Not shared yet" readonly aria-describedby="st-email-note"></span>
      <span class="ds-st-note" id="st-email-note" data-note="">{email_note}</span></div>
  </div>
  <div class="ds-st-foot"><p class="ds-st-status" role="status" data-status></p><button type="submit" class="btn btn--primary" data-save disabled>Save changes</button></div>
</form>
</section>"#,
        avatar = avatar(v, true),
        name = esc(&v.name),
        hint = esc(&username_hint),
        disabled = if locked.is_some() { " disabled" } else { "" },
        disabled_attr = if locked.is_some() {
            r#" data-disabled="true""#
        } else {
            ""
        },
        country_option = selected(&country),
        tz_option = selected(&tz),
        email = esc(p.email.as_deref().unwrap_or_default()),
        email_note = if p.email.is_some() {
            "From your Hack Club account. Never public: Hack Club reviewers use it to find your account."
        } else {
            "Copied from your Hack Club account the next time you sign in here. Never public."
        },
    )
}

/// One theme picture: the app drawn small, light, dark or split on a diagonal.
fn theme_choice(id: &str, label: &str) -> String {
    let mini = r#"<span class="mini"><span class="m-side"><i></i><i></i><i></i></span><span class="m-main"><b></b><span class="m-card"><em style="height:40%"></em><em style="height:70%"></em><em style="height:55%"></em><em class="a" style="height:85%"></em><em style="height:35%"></em></span></span></span>"#;
    let dark = if id == "light" {
        String::new()
    } else {
        format!(r#"<span class="half half--dark">{mini}</span>"#)
    };
    format!(
        r#"<label class="ds-st-theme"><input type="radio" name="theme" value="{id}" class="sr-only" data-theme-choice><span class="shot shot--{id}" aria-hidden="true"><span class="half half--light">{mini}</span>{dark}</span><span class="ds-st-theme__label"><span class="radio" aria-hidden="true"></span>{label}</span></label>"#
    )
}

fn appearance() -> String {
    format!(
        r#"<section class="ds-st-group" aria-labelledby="st-theme"><h2 id="st-theme" class="ds-st-group__title">Theme</h2>
  <div class="ds-card"><fieldset class="ds-st-themes"><legend class="sr-only">Theme</legend>{}{}{}</fieldset></div>
</section>"#,
        theme_choice("light", "Light"),
        theme_choice("dark", "Dark"),
        theme_choice("system", "System"),
    )
}

/// "Last seen 3 days ago".
fn seen(now: DateTime<Tz>, at: Option<DateTime<Utc>>) -> String {
    let Some(at) = at else {
        return "Never synced".into();
    };
    match (now.timestamp() - at.timestamp()) / 60 {
        m if m < 2 => "Active now".into(),
        m if m < 60 => format!("Last seen {m} min ago"),
        m if m < 24 * 60 => format!("Last seen {} h ago", m / 60),
        m if m < 48 * 60 => "Last seen yesterday".into(),
        m => format!("Last seen {} days ago", m / (24 * 60)),
    }
}

fn setup(v: &Viewer, devices: &[DeviceRow]) -> String {
    let mut rows = String::new();
    for d in devices {
        let platform = match d.platform.as_str() {
            "windows" => "Windows",
            "macos" => "macOS",
            "linux" => "Linux",
            _ => "Computer",
        };
        let icon = if d.platform == "macos" {
            ICON_LAPTOP
        } else {
            ICON_MONITOR
        };
        let id = d.id;
        let name = esc(&d.name);
        let _ = write!(
            rows,
            r#"<li class="ds-st-device" data-device="{id}">
  <span class="ds-st-glyph">{icon}</span>
  <div class="ds-st-device__text"><span class="ds-st-device__name" data-device-name>{name}</span><span class="ds-sub">{platform} · {seen}</span></div>
  <div class="ds-st-device__actions" data-device-actions><button type="button" class="btn btn--secondary btn--sm" data-rename-open aria-label="Rename {name}">Rename</button><button type="button" class="btn btn--secondary btn--sm" data-revoke-open aria-label="Sign out {name}">Sign out</button></div>
  <form class="ds-st-rename" data-rename hidden><label class="sr-only" for="rn-{id}">Name for {name}</label><span class="ds-st-input"><input id="rn-{id}" value="{name}" maxlength="64" autocomplete="off"></span><button type="submit" class="btn btn--primary btn--sm">Save name</button><button type="button" class="btn btn--secondary btn--sm" data-rename-cancel>Cancel</button></form>
  <div class="ds-st-panel" data-revoke hidden><p class="ds-st-panel__title">Sign out {name}?</p><p class="ds-sub ds-sub--body">Its hours stay on your account.</p><div class="btn-row"><button type="button" class="btn btn--danger btn--sm" data-revoke-yes>Sign it out</button><button type="button" class="btn btn--secondary btn--sm" data-revoke-no>Cancel</button></div></div>
  <p class="ds-st-error" data-row-error role="alert" hidden></p>
</li>"#,
            seen = seen(v.now, d.last_seen_at),
        );
    }
    let list = if devices.is_empty() {
        r#"<p class="ds-st-empty">No computer signed in yet.</p>"#.to_string()
    } else {
        format!(r#"<ul class="ds-st-devices">{rows}</ul>"#)
    };
    format!(
        r#"<section class="ds-st-group" aria-labelledby="st-devices"><h2 id="st-devices" class="ds-st-group__title">Your computers</h2>
  <div class="ds-card ds-card--rows">
  {list}
  <div class="ds-st-row"><div class="ds-st-row__text"><span class="ds-st-label">Add another computer</span><span class="ds-sub">Windows, macOS and Linux</span></div><a class="btn btn--primary btn--sm" href="{DOWNLOAD}">Download</a></div>
  </div>
</section>"#
    )
}

fn connections(v: &Viewer) -> String {
    let slack = match &v.profile.slack_id {
        Some(id) => format!(
            r#"<span class="ds-st-conn__name">Slack <span class="ds-st-pill ds-st-pill--accent">Linked</span></span><span class="ds-sub ds-sub--body"><span class="mono">{}</span>, through Hack Club.</span><p class="ds-st-status" data-status role="status"></p></div>
  <button type="button" class="btn btn--secondary btn--sm" data-slack-refresh>Use Slack name and picture</button>"#,
            esc(id)
        ),
        None => r#"<span class="ds-st-conn__name">Slack</span><span class="ds-sub ds-sub--body">No Slack on your Hack Club account.</span></div>"#.to_string(),
    };
    format!(
        r#"<section class="ds-st-group" aria-labelledby="st-conn"><h2 id="st-conn" class="ds-st-group__title">Accounts</h2>
  <div class="ds-card ds-card--rows">
  <div class="ds-st-conn"><span class="ds-st-brand"><img src="/assets/icons/slack.svg" alt="" width="24" height="24"></span><div class="ds-st-conn__text">{slack}</div>
  <div class="ds-st-conn"><span class="ds-st-brand"><img src="/assets/icons/github.svg" alt="" width="24" height="24"></span><div class="ds-st-conn__text"><span class="ds-st-conn__name">GitHub <span class="ds-st-pill">Coming soon</span></span><span class="ds-sub ds-sub--body">Matches the commits you push to you.</span></div>
    <button type="button" class="btn btn--secondary btn--sm" disabled>Connect GitHub</button></div>
  </div>
</section>"#
    )
}

fn privacy(v: &Viewer) -> String {
    format!(
        r#"<section class="ds-st-group" aria-labelledby="st-share"><h2 id="st-share" class="ds-st-group__title">Who sees what</h2>
  <div class="ds-card ds-card--rows">
  <div class="ds-st-row"><div class="ds-st-row__text"><span class="ds-st-label" id="st-public-l">Public stats</span><span class="ds-sub ds-sub--body" id="st-public-h">Anyone can see your hours at <span class="mono">@{}</span>.</span></div>
    <button type="button" role="switch" class="ds-st-switch" aria-checked="{}" aria-labelledby="st-public-l" aria-describedby="st-public-h" data-public><span class="knob"></span></button></div>
  <p class="ds-st-status" data-status role="status"></p>
  <div class="ds-st-row"><div class="ds-st-row__text"><span class="ds-st-label">Snapshot pictures</span><span class="ds-sub ds-sub--body">Set on each computer, in the app.</span></div></div>
  </div>
</section>"#,
        esc(&v.profile.username),
        v.profile.public_profile,
    )
}

fn connected(v: &Viewer, grants: &[GrantRow]) -> String {
    let mut rows = String::new();
    for g in grants {
        let name = esc(&g.name);
        let badge = if g.verified {
            r#" <span class="ds-st-pill ds-st-pill--accent">Verified</span>"#
        } else {
            ""
        };
        let scopes: String = g
            .scopes
            .iter()
            .map(|s| format!(r#"<span class="ds-st-pill mono">{}</span>"#, esc(s)))
            .collect();
        let _ = write!(
            rows,
            r#"<li class="ds-st-device" data-grant="{id}">
  <span class="ds-st-logo">{picture}</span>
  <div class="ds-st-device__text"><span class="ds-st-device__name"><span data-row-name>{name}</span>{badge}</span><span class="ds-sub">{used}</span><span class="ds-st-scopes">{scopes}</span></div>
  <div class="ds-st-device__actions" data-row-actions><button type="button" class="btn btn--secondary btn--sm" data-ask="disconnect" aria-label="Disconnect {name}">Disconnect</button></div>
  <div class="ds-st-panel" data-confirm hidden><p class="ds-st-panel__title" data-confirm-title></p><p class="ds-sub ds-sub--body" data-confirm-body></p><div class="btn-row"><button type="button" class="btn btn--danger btn--sm" data-confirm-yes></button><button type="button" class="btn btn--secondary btn--sm" data-confirm-no>Cancel</button></div></div>
  <p class="ds-st-error" data-row-error role="alert" hidden></p>
</li>"#,
            id = g.app_id,
            used = used(v.now, g.last_used_at),
            picture = app_picture(&g.name, g.logo_url.as_deref()),
        );
    }
    let body = if grants.is_empty() {
        r#"<p class="ds-st-empty">No apps connected. Program sites that offer “Sign in with Hindsight” show up here once you allow them.</p>"#.to_string()
    } else {
        format!(r#"<ul class="ds-st-devices">{rows}</ul>"#)
    };
    format!(
        r#"<section class="ds-st-group" aria-labelledby="st-apps"><h2 id="st-apps" class="ds-st-group__title">Connected apps</h2>
  <div class="ds-card ds-card--rows">{body}</div>
</section>"#
    )
}

const APPS: &str = "/settings?tab=apps";
const CONFIRM: &str = r#"<div class="ds-st-panel" data-confirm hidden><p class="ds-st-panel__title" data-confirm-title></p><p class="ds-sub ds-sub--body" data-confirm-body></p><div class="btn-row"><button type="button" class="btn btn--danger btn--sm" data-confirm-yes></button><button type="button" class="btn btn--secondary btn--sm" data-confirm-no>Cancel</button></div></div>
  <p class="ds-st-error" data-row-error role="alert" hidden></p>"#;

fn verified_pill(verified: bool) -> &'static str {
    if verified {
        r#"<span class="ds-st-pill ds-st-pill--accent">Verified</span>"#
    } else {
        r#"<span class="ds-st-pill">Unverified</span>"#
    }
}

/// OAuth apps: one row per app, each opening the app's own page.
fn app_list(apps: &[AppRow]) -> String {
    let mut rows = String::new();
    for a in apps {
        let _ = write!(
            rows,
            r#"<li class="ds-st-device ds-st-applink">
  <span class="ds-st-logo">{picture}</span>
  <div class="ds-st-device__text"><a class="ds-st-device__name" href="{APPS}&amp;app={id}">{name}</a><span class="ds-sub mono">{client}</span></div>
  <span class="ds-st-applink__end">{pill}{CHEVRON_RIGHT}</span>
</li>"#,
            id = a.id,
            name = esc(&a.name),
            client = esc(&a.client_id),
            picture = app_picture(&a.name, a.logo_url.as_deref()),
            pill = verified_pill(a.verified),
        );
    }
    let body = if apps.is_empty() {
        r#"<div class="ds-card ds-st-blank"><img src="/img/byte-nerd.png" alt="" width="96" height="92"><div class="ds-st-blank__text"><p class="ds-st-label">No apps yet</p><p class="ds-sub ds-sub--body">Make one to add “Sign in with Hindsight” to your program’s site.</p></div></div>"#.to_string()
    } else {
        format!(r#"<div class="ds-card ds-card--rows"><ul class="ds-st-devices">{rows}</ul></div>"#)
    };
    format!(
        r#"<section class="ds-st-group" aria-labelledby="st-apps-t"><div class="ds-st-group__head"><h2 id="st-apps-t" class="ds-st-group__title">Your OAuth apps</h2><a class="btn btn--primary btn--sm" href="{APPS}&amp;app=new">New app</a></div>
  {body}
  <p class="ds-st-aside">How sign-in works, step by step: <a href="https://hindsight.mixidthesilly.dev/docs/developers/api/oauth" target="_blank" rel="noopener noreferrer">the OAuth guide</a>.</p>
</section>"#
    )
}

/// The fields an app is made and changed with.
fn app_fields(name: &str, home: &str, uris: &str, locked: bool) -> String {
    let lock = if locked { " readonly" } else { "" };
    let lock_box = if locked {
        r#" data-disabled="true""#
    } else {
        ""
    };
    format!(
        r#"<div class="ds-st-fields">
      <div class="ds-st-field"><label for="st-app-name">Name</label><span class="ds-st-input"{lock_box}><input id="st-app-name" name="name" value="{name}" maxlength="64" autocomplete="off" placeholder="My program’s site" required{lock}></span></div>
      <div class="ds-st-field"><label for="st-app-home">Homepage</label><span class="ds-st-input"{lock_box}><input id="st-app-home" name="homepage_url" type="url" value="{home}" placeholder="https://"{lock}></span></div>
      <div class="ds-st-field ds-st-field--wide"><label for="st-app-uris">Redirect URIs</label><span class="ds-st-input ds-st-input--area"><textarea id="st-app-uris" name="redirect_uris" rows="3" placeholder="https://example.com/auth/hindsight/callback" aria-describedby="st-app-uris-note">{uris}</textarea></span><span class="ds-st-note" id="st-app-uris-note">One per line. http only for localhost.</span></div>
    </div>"#
    )
}

/// Making an app: its own page, so the list stays a list.
fn new_app() -> String {
    format!(
        r#"<a class="ds-back" href="{APPS}">{ICON_BACK}OAuth apps</a>
<section class="ds-st-group" aria-labelledby="st-new-t"><h2 id="st-new-t" class="ds-st-group__title">New OAuth app</h2>
  <form class="ds-card ds-st-form" data-app-form novalidate aria-labelledby="st-new-t">
    {fields}
    <div class="ds-st-foot"><p class="ds-st-status" role="status" data-status></p><a class="btn btn--secondary" href="{APPS}">Cancel</a><button type="submit" class="btn btn--primary">Create app</button></div>
  </form>
</section>"#,
        fields = app_fields("", "", "", false),
    )
}

fn no_app() -> String {
    format!(
        r#"<a class="ds-back" href="{APPS}">{ICON_BACK}OAuth apps</a>
<div class="ds-card ds-st-blank"><img src="/img/byte-dumb.png" alt="" width="96" height="92"><div class="ds-st-blank__text"><p class="ds-st-label">No app of yours here</p><p class="ds-sub ds-sub--body">It was deleted, or it belongs to someone else.</p></div></div>"#
    )
}

/// The link Test sign-in follows: the app's real consent page, as its maker.
fn test_link(a: &AppRow) -> String {
    let scopes: Vec<&str> = a
        .allowed_scopes
        .iter()
        .map(String::as_str)
        .filter(|s| USER_APP_SCOPES.contains(s))
        .collect();
    format!(
        "/oauth/authorize?client_id={}&amp;redirect_uri={}&amp;response_type=code&amp;scope={}&amp;test=1",
        super::text::url_part(&a.client_id),
        super::text::url_part(a.redirect_uris.first().map_or("", String::as_str)),
        super::text::url_part(&scopes.join(" ")),
    )
}

/// One app: who it is, its credentials, its details, and deleting it.
fn app_page(v: &Viewer, a: &AppRow) -> String {
    let name = esc(&a.name);
    let made = a
        .created_at
        .with_timezone(&v.now.timezone())
        .format("%-d %B %Y");
    let secret = if a.confidential {
        format!(
            r#"<li class="ds-st-device ds-st-device--plain" data-secret>
  <div class="ds-st-device__text"><span class="ds-st-device__name">Client secret</span><span class="ds-sub">Shown once, when it’s made. Keep it on your server.</span></div>
  <div class="ds-st-device__actions" data-row-actions><button type="button" class="btn btn--secondary btn--sm" data-ask="rotate">New secret</button></div>
  {CONFIRM}
</li>"#
        )
    } else {
        r#"<li class="ds-st-device ds-st-device--plain"><div class="ds-st-device__text"><span class="ds-st-device__name">No client secret</span><span class="ds-sub">A public app proves itself with PKCE instead.</span></div></li>"#.to_string()
    };
    let locked = a.verified;
    let lock_note = if locked {
        r#"<p class="ds-st-note">A verified app keeps the name and homepage an admin checked.</p>"#
    } else {
        ""
    };
    format!(
        r#"<a class="ds-back" href="{APPS}">{ICON_BACK}OAuth apps</a>
<section class="ds-card ds-st-who ds-st-apphead" aria-labelledby="st-app-t" data-app="{id}">
  <label class="ds-st-logo ds-st-logo--edit ds-st-logo--lg" title="Upload a picture"><input type="file" class="sr-only" accept="image/png,image/jpeg,image/webp" data-app-logo aria-label="Picture for {name}">{picture}<span class="ds-st-logo__badge" aria-hidden="true">{ICON_CAMERA}</span></label>
  <div class="ds-st-who__text"><h2 id="st-app-t" class="ds-st-who__name" data-app-name>{name}</h2><p class="ds-st-who__meta">{pill}<span>Made {made}</span></p></div>
  <a class="btn btn--primary" href="{test}">Test sign-in</a>
  <p class="ds-st-error" data-logo-error role="alert" hidden></p>
</section>
<section class="ds-st-group" aria-labelledby="st-cred-t"><h2 id="st-cred-t" class="ds-st-group__title">Credentials</h2>
  <div class="ds-card ds-card--rows"><ul class="ds-st-devices">
  <li class="ds-st-device ds-st-device--plain">
    <div class="ds-st-device__text"><span class="ds-st-device__name">Client id</span><code class="ds-sub mono">{client}</code></div>
    <div class="ds-st-device__actions"><button type="button" class="btn btn--secondary btn--sm" data-copy="{client}">Copy</button></div>
  </li>
  {secret}
  </ul></div>
</section>
<section class="ds-st-group" aria-labelledby="st-det-t"><h2 id="st-det-t" class="ds-st-group__title">Details</h2>
  <form class="ds-card ds-st-form" data-app-edit novalidate aria-labelledby="st-det-t">
    {fields}{lock_note}
    <div class="ds-st-foot"><p class="ds-st-status" role="status" data-status></p><button type="submit" class="btn btn--primary" data-save disabled>Save changes</button></div>
  </form>
</section>
<section class="ds-st-group" aria-labelledby="st-del-t"><h2 id="st-del-t" class="ds-st-group__title">Delete app</h2>
  <div class="ds-card ds-card--rows"><ul class="ds-st-devices">
  <li class="ds-st-device ds-st-device--plain" data-app-delete>
    <div class="ds-st-device__text"><span class="ds-st-device__name">Delete {name}</span><span class="ds-sub">It stops working, and everyone signed in through it is signed out.</span></div>
    <div class="ds-st-device__actions" data-row-actions><button type="button" class="btn btn--secondary btn--sm" data-ask="delete">Delete</button></div>
    {CONFIRM}
  </li>
  </ul></div>
</section>"#,
        id = a.id,
        client = esc(&a.client_id),
        picture = app_picture(&a.name, a.logo_url.as_deref()),
        pill = verified_pill(a.verified),
        test = test_link(a),
        fields = app_fields(
            &name,
            &esc(a.homepage_url.as_deref().unwrap_or_default()),
            &esc(&a.redirect_uris.join("\n")),
            locked,
        ),
    )
}

/// "Expires in 12 days", "Never expires".
fn expiry(now: DateTime<Tz>, at: Option<DateTime<Utc>>) -> String {
    let Some(at) = at else {
        return "Never expires".into();
    };
    match (at.timestamp() - now.timestamp()) / 86_400 {
        d if d < 1 => "Expires today".into(),
        1 => "Expires tomorrow".into(),
        d => format!("Expires in {d} days"),
    }
}

/// "Used 3 h ago", "Never used".
fn used(now: DateTime<Tz>, at: Option<DateTime<Utc>>) -> String {
    match at {
        None => "Never used".into(),
        Some(_) => seen(now, at)
            .replace("Last seen", "Used")
            .replace("Active now", "Used just now"),
    }
}

fn keys(v: &Viewer, keys: &[KeyRow]) -> String {
    let mut rows = String::new();
    for k in keys {
        let id = k.id;
        let name = esc(&k.name);
        let scopes = k
            .scopes
            .iter()
            .map(|s| format!(r#"<span class="ds-st-pill mono">{}</span>"#, esc(s)))
            .collect::<String>();
        let promoted = if k.promoted_at.is_some() {
            r#" <span class="ds-st-pill ds-st-pill--accent">Promoted</span>"#
        } else {
            ""
        };
        let _ = write!(
            rows,
            r#"<li class="ds-st-device ds-st-device--plain" data-key="{id}">
  <div class="ds-st-device__text"><span class="ds-st-device__name"><span data-row-name>{name}</span>{promoted}</span><span class="ds-sub"><span class="mono">{preview}</span> · {used} · {expires}</span><span class="ds-st-scopes">{scopes}</span></div>
  <div class="ds-st-device__actions" data-row-actions><button type="button" class="btn btn--secondary btn--sm" data-ask="revoke" aria-label="Revoke {name}">Revoke</button></div>
  <div class="ds-st-panel" data-confirm hidden><p class="ds-st-panel__title" data-confirm-title></p><p class="ds-sub ds-sub--body" data-confirm-body></p><div class="btn-row"><button type="button" class="btn btn--danger btn--sm" data-confirm-yes></button><button type="button" class="btn btn--secondary btn--sm" data-confirm-no>Cancel</button></div></div>
  <p class="ds-st-error" data-row-error role="alert" hidden></p>
</li>"#,
            preview = esc(&k.token_preview),
            used = used(v.now, k.last_used_at),
            expires = expiry(v.now, k.expires_at),
        );
    }
    let empty = if keys.is_empty() {
        r#"<p class="ds-st-empty" data-keys-empty>No API keys yet. A key lets your own scripts read your time.</p>"#
    } else {
        ""
    };
    // The form starts open only when there's nothing to list yet.
    let form_hidden = if keys.is_empty() { "" } else { " hidden" };
    format!(
        r#"<section class="ds-st-group" aria-labelledby="st-keys"><div class="ds-st-group__head"><h2 id="st-keys" class="ds-st-group__title">API keys</h2><button type="button" class="btn btn--primary btn--sm" data-key-new aria-expanded="{expanded}" aria-controls="st-key-form">New key</button></div>
  <form class="ds-card ds-st-form" id="st-key-form" data-key-form novalidate aria-label="New API key"{form_hidden}>
    <div class="ds-st-fields">
      <div class="ds-st-field"><label for="st-key-name">Name</label><span class="ds-st-input"><input id="st-key-name" name="name" maxlength="64" autocomplete="off" placeholder="My stats script" required></span></div>
      <div class="ds-st-field"><label for="st-key-exp">Expires</label><span class="ds-st-input"><select id="st-key-exp" name="expires_in_days" data-pick><option value="30">In 30 days</option><option value="90" selected>In 90 days</option><option value="365">In a year</option><option value="">Never</option></select>{CHEVRON_DOWN}</span></div>
    </div>
    <div class="ds-st-foot"><p class="ds-st-status" role="status" data-status></p><button type="button" class="btn btn--secondary" data-key-cancel>Cancel</button><button type="submit" class="btn btn--primary">Create key</button></div>
  </form>
  <div class="ds-card ds-card--rows">{empty}<ul class="ds-st-devices" data-keys>{rows}</ul></div>
</section>"#,
        expanded = keys.is_empty(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_parse_and_default_to_profile() {
        assert_eq!(SettingsTab::parse(Some("setup")), SettingsTab::Setup);
        assert_eq!(SettingsTab::parse(Some("nope")), SettingsTab::Profile);
        assert_eq!(SettingsTab::parse(None), SettingsTab::Profile);
    }

    #[test]
    fn every_tab_draws_and_escapes() {
        let mut v = Viewer::sample("orpheus");
        v.name = "<b>Orpheus</b>".into();
        v.profile.display_name = Some("<b>Orpheus</b>".into());
        v.profile.slack_id = Some("U062UG485EE".into());
        let data = SettingsData {
            grants: vec![GrantRow {
                app_id: uuid::Uuid::nil(),
                name: "<em>evil</em>".into(),
                homepage_url: None,
                logo_url: None,
                verified: false,
                scopes: vec!["profile".into()],
                granted_at: Utc::now(),
                last_used_at: None,
            }],
            apps: vec![AppRow {
                id: uuid::Uuid::nil(),
                client_id: "hsc_x".into(),
                name: "<em>mine</em>".into(),
                homepage_url: None,
                logo_url: Some("/oauth/apps/hsc_x/logo?v=1&\"x".into()),
                redirect_uris: vec!["https://x.dev/<cb>".into()],
                allowed_scopes: vec![],
                confidential: true,
                verified: false,
                created_at: Utc::now(),
            }],
            devices: vec![DeviceRow {
                id: uuid::Uuid::nil(),
                name: "my <pc>".into(),
                platform: "windows".into(),
                created_at: Utc::now(),
                last_seen_at: None,
                this_device: false,
            }],
            keys: vec![KeyRow {
                id: uuid::Uuid::nil(),
                name: "<script>".into(),
                token_preview: "hsk_abcd…wxyz".into(),
                scopes: vec!["self:read".into()],
                promoted_at: None,
                expires_at: None,
                last_used_at: None,
                created_at: Utc::now(),
            }],
        };
        let app = AppView::One(uuid::Uuid::nil());
        let mut opens: Vec<(Open, &str)> = SettingsTab::ALL
            .iter()
            .map(|(t, _, l)| ((*t).into(), *l))
            .collect();
        for view in [AppView::New, app, AppView::One(uuid::Uuid::max())] {
            opens.push((
                Open {
                    tab: SettingsTab::Apps,
                    app: view,
                },
                "OAuth apps",
            ));
        }
        for (o, label) in opens {
            let html = page(&v, &data, o);
            // The current tab carries its underline; the others are the label alone.
            assert!(
                html.contains(&format!(
                    r#"aria-current="page">{label}<i class="ds-st-tabbar""#
                )),
                "{label}"
            );
            assert_eq!(html.matches("ds-st-tabbar").count(), 1, "{label}");
            for (_, _, other) in SettingsTab::ALL {
                assert!(html.contains(&format!(">{other}")), "{label}: {other}");
            }
            assert!(
                !html.contains("<b>Orpheus</b>"),
                "{label}: name not escaped"
            );
            assert!(!html.contains("my <pc>"), "{label}: device not escaped");
            assert!(!html.contains("<script>"), "{label}: key not escaped");
            assert!(
                !html.contains("<em>") && !html.contains("<cb>"),
                "{label}: app not escaped"
            );
        }
        assert!(page(&v, &data, SettingsTab::Setup.into()).contains("Never synced"));
        let one = page(
            &v,
            &data,
            Open {
                tab: SettingsTab::Apps,
                app,
            },
        );
        assert!(
            one.contains("Test sign-in") && one.contains("test=1"),
            "{one}"
        );
        assert!(
            one.contains("redirect_uri=https%3A%2F%2Fx.dev%2F%3Ccb%3E"),
            "{one}"
        );
        assert!(page(
            &v,
            &data,
            Open {
                tab: SettingsTab::Apps,
                app: AppView::One(uuid::Uuid::max())
            }
        )
        .contains("No app of yours here"));
    }

    #[test]
    fn the_old_developer_tab_and_app_links_still_land() {
        assert_eq!(SettingsTab::parse(Some("developer")), SettingsTab::Apps);
        assert_eq!(AppView::parse(Some("new")), AppView::New);
        assert_eq!(AppView::parse(Some("nope")), AppView::List);
        assert_eq!(AppView::parse(None), AppView::List);
        let id = uuid::Uuid::max();
        assert_eq!(AppView::parse(Some(&id.to_string())), AppView::One(id));
    }
}
