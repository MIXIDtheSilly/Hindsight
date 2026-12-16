#!/usr/bin/env node
// A pretend program site that signs people in with Hindsight, to see the OAuth flow and what
// an app can read. No dependencies: `node examples/oauth-demo/server.mjs`, then open
// http://localhost:3000. See README.md beside this file and https://hindsight.mixidthesilly.dev/docs/developers/api/oauth.
//
// It does what a real program site would: the authorization code flow with PKCE, the token
// exchange with its client secret, /oauth/userinfo and /api/v1/my/*, refreshing, and revoking.
// Every request it makes to Hindsight is listed on the page, with tokens shortened.

import http from 'node:http';
import { randomBytes, createHash } from 'node:crypto';
import { readFileSync, writeFileSync, rmSync } from 'node:fs';

const HINDSIGHT = (process.env.HINDSIGHT_URL || 'http://localhost:8080').replace(/\/$/, '');
const PORT = Number(process.env.PORT || 3000);
const SELF = `http://localhost:${PORT}`;
const REDIRECT_URI = `${SELF}/callback`;
// The app's client id and secret, pasted in on the page; kept out of git (.gitignore).
const CONFIG = new URL('./.demo-app.json', import.meta.url);

const SCOPES = [
  ['profile', 'Username, name and picture'],
  ['email', 'Email address'],
  ['projects:read', 'Projects and the time on each'],
  ['time:read', 'Time, work sessions and time per day'],
];

// What the page calls once signed in, whatever was granted, so a missing scope shows as a 403.
const CALLS = [
  ['userinfo', '/oauth/userinfo', 'profile or email'],
  ['projects', '/api/v1/my/projects', 'projects:read'],
  ['time', '/api/v1/my/time', 'time:read'],
  ['days', '/api/v1/my/days', 'time:read'],
];

let app = (() => {
  try { return JSON.parse(readFileSync(CONFIG, 'utf8')); } catch { return null; }
})();

/** One per browser: the flow in progress, the tokens, what the API said, and the log. */
const sessions = new Map();

const esc = (v) => String(v ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);
const b64url = (buf) => buf.toString('base64url');
const short = (t) => (typeof t === 'string' && t.length > 16 ? `${t.slice(0, 12)}…` : t);
const SECRET_KEYS = new Set(['access_token', 'refresh_token', 'code', 'code_verifier', 'client_secret', 'token']);

function redact(v) {
  if (!v || typeof v !== 'object') return v;
  return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, SECRET_KEYS.has(k) ? short(x) : x]));
}

function dur(seconds) {
  const m = Math.round((seconds || 0) / 60);
  return m >= 60 ? `${Math.floor(m / 60)}h ${String(m % 60).padStart(2, '0')}m` : `${m}m`;
}

function session(req, res) {
  const sid = /(?:^|;\s*)demo_sid=([a-f0-9]{32})/.exec(req.headers.cookie || '')?.[1];
  if (sid && sessions.has(sid)) return sessions.get(sid);
  const id = randomBytes(16).toString('hex');
  const s = { id, log: [], tokens: null, oldRefresh: null, results: null };
  sessions.set(id, s);
  // Cookies on localhost are shared by every port, so the name is the demo's own.
  res.setHeader('Set-Cookie', `demo_sid=${id}; Path=/; HttpOnly; SameSite=Lax`);
  return s;
}

const redirect = (res, to) => { res.writeHead(303, { Location: to }); res.end(); };

async function readForm(req) {
  let body = '';
  for await (const chunk of req) body += chunk;
  return new URLSearchParams(body);
}

async function parse(r) {
  const text = await r.text();
  try { return JSON.parse(text); } catch { return text; }
}

/** POST /oauth/token (or /oauth/revoke), as the app: its secret in a Basic header. */
async function asApp(s, title, path, params) {
  const body = new URLSearchParams(params);
  const headers = { 'Content-Type': 'application/x-www-form-urlencoded', Accept: 'application/json' };
  if (app.client_secret) {
    headers.Authorization = `Basic ${Buffer.from(`${app.client_id}:${app.client_secret}`).toString('base64')}`;
  } else {
    body.set('client_id', app.client_id);
  }
  let r, got;
  try {
    r = await fetch(HINDSIGHT + path, { method: 'POST', headers, body });
    got = await parse(r);
  } catch (err) {
    s.log.push({ title, method: 'POST', url: path, status: 'failed', note: `Couldn't reach Hindsight at ${HINDSIGHT}: ${err.message}` });
    return { ok: false, json: null };
  }
  s.log.push({
    title, method: 'POST', url: path, status: r.status,
    sent: { ...(app.client_secret ? { Authorization: 'Basic (client_id:client_secret)' } : {}), ...redact(Object.fromEntries(body)) },
    got: redact(got),
  });
  return { ok: r.ok, json: got };
}

/** Every API call the page shows, with the access token. */
async function callAll(s) {
  s.results = {};
  for (const [key, path] of CALLS) {
    try {
      const r = await fetch(HINDSIGHT + path, { headers: { Authorization: `Bearer ${s.tokens.access_token}` } });
      const json = await parse(r);
      s.results[key] = { status: r.status, json };
      s.log.push({ title: `Read ${path}`, method: 'GET', url: path, status: r.status, sent: { Authorization: `Bearer ${short(s.tokens.access_token)}` }, got: r.ok ? undefined : json });
    } catch (err) {
      s.results[key] = { status: 'failed', json: { error: err.message } };
    }
  }
}

function keepTokens(s, json) {
  s.tokens = { ...json, got_at: Date.now() };
}

// ---- routes -------------------------------------------------------------------------------

async function route(req, res) {
  const url = new URL(req.url, SELF);
  const s = session(req, res);
  const post = req.method === 'POST';

  if (url.pathname === '/' && req.method === 'GET') return page(res, s);

  if (url.pathname === '/setup' && post) {
    const f = await readForm(req);
    const client_id = f.get('client_id')?.trim();
    const client_secret = f.get('client_secret')?.trim() || null;
    if (client_id) {
      app = { client_id, client_secret };
      writeFileSync(CONFIG, JSON.stringify(app, null, 2));
    }
    return redirect(res, '/');
  }

  if (url.pathname === '/forget' && post) {
    app = null;
    rmSync(CONFIG, { force: true });
    Object.assign(s, { log: [], tokens: null, oldRefresh: null, results: null });
    return redirect(res, '/');
  }

  if (!app) return redirect(res, '/');

  // 1. Send them to Hindsight, keeping the PKCE verifier and the state here.
  if (url.pathname === '/login' && post) {
    const f = await readForm(req);
    const scopes = f.getAll('scope');
    s.state = b64url(randomBytes(16));
    s.verifier = b64url(randomBytes(32));
    const to = new URL('/oauth/authorize', HINDSIGHT);
    to.search = new URLSearchParams({
      response_type: 'code',
      client_id: app.client_id,
      redirect_uri: REDIRECT_URI,
      scope: scopes.join(' '),
      state: s.state,
      code_challenge: b64url(createHash('sha256').update(s.verifier).digest()),
      code_challenge_method: 'S256',
    });
    Object.assign(s, { log: [], tokens: null, oldRefresh: null, results: null });
    s.log.push({
      title: '1. Send you to Hindsight to sign in and allow the app',
      method: 'GET', url: `${to.pathname}${to.search}`, status: 'redirect',
      note: 'The app keeps the PKCE verifier and the state; Hindsight only sees the verifier’s SHA-256 (code_challenge).',
    });
    return redirect(res, to.href);
  }

  // 2. Back from Hindsight: a code, or why not. 3. Swap the code for tokens.
  if (url.pathname === '/callback') {
    const q = url.searchParams;
    if (q.get('error')) {
      s.log.push({ title: '2. Back from Hindsight without a code', method: 'GET', url: `/callback${url.search}`, status: 'error', got: Object.fromEntries(q) });
      return redirect(res, '/');
    }
    if (!s.state || q.get('state') !== s.state) {
      s.log.push({ title: '2. Back with a state this browser didn’t start', method: 'GET', url: '/callback', status: 'error', note: 'A real app stops here: it could be someone else’s code.' });
      return redirect(res, '/');
    }
    s.log.push({ title: '2. Back from Hindsight with a code', method: 'GET', url: '/callback', status: 'ok', got: redact(Object.fromEntries(q)), note: 'The state matches the one this browser started with.' });
    s.state = null;
    const t = await asApp(s, '3. Swap the code for tokens', '/oauth/token', {
      grant_type: 'authorization_code',
      code: q.get('code'),
      redirect_uri: REDIRECT_URI,
      code_verifier: s.verifier,
    });
    if (t.ok) {
      keepTokens(s, t.json);
      await callAll(s);
    }
    return redirect(res, '/');
  }

  if (!s.tokens) return redirect(res, '/');

  if (url.pathname === '/call' && post) {
    await callAll(s);
    return redirect(res, '/');
  }

  if (url.pathname === '/refresh' && post) {
    const old = s.tokens.refresh_token;
    const t = await asApp(s, 'Refresh: a new access token and a new refresh token', '/oauth/token', { grant_type: 'refresh_token', refresh_token: old });
    if (t.ok) {
      keepTokens(s, t.json);
      s.oldRefresh = old;
    }
    return redirect(res, '/');
  }

  // Replaying a used refresh token looks like theft: Hindsight revokes the whole chain.
  if (url.pathname === '/replay' && post && s.oldRefresh) {
    await asApp(s, 'Replay the old refresh token (as a thief would)', '/oauth/token', { grant_type: 'refresh_token', refresh_token: s.oldRefresh });
    s.oldRefresh = null;
    await callAll(s);
    return redirect(res, '/');
  }

  if (url.pathname === '/revoke' && post) {
    await asApp(s, 'Revoke the tokens (signing out of the app properly)', '/oauth/revoke', { token: s.tokens.access_token });
    await callAll(s);
    return redirect(res, '/');
  }

  if (url.pathname === '/signout' && post) {
    Object.assign(s, { tokens: null, oldRefresh: null, results: null });
    return redirect(res, '/');
  }

  res.writeHead(404, { 'Content-Type': 'text/plain' });
  res.end('Not found');
}

// ---- the page -----------------------------------------------------------------------------

function status(st) {
  const kind = st === 200 || st === 'ok' ? 'ok' : st === 'redirect' ? 'info' : 'bad';
  return `<span class="st st--${kind}">${esc(st)}</span>`;
}

function errorText(json) {
  if (!json || typeof json !== 'object') return String(json ?? '');
  return json.error_description || json.message || json.error || JSON.stringify(json);
}

function card(title, need, result, body) {
  let inner;
  if (!result) inner = '<p class="muted">Not read yet.</p>';
  else if (result.status !== 200) inner = `<p class="denied">${esc(errorText(result.json))}</p>`;
  else inner = body(result.json);
  return `<section class="card">
  <header class="card__head"><h2>${esc(title)}</h2>${result ? status(result.status) : ''}<span class="need mono">${esc(need)}</span></header>
  ${inner}
  ${result ? `<details><summary>Raw JSON</summary><pre>${esc(JSON.stringify(result.json, null, 2))}</pre></details>` : ''}
</section>`;
}

function profile(j) {
  const pic = j.picture ? `<img class="avatar" src="${esc(j.picture)}" alt="">` : '<span class="avatar avatar--none"></span>';
  const who = j.username
    ? `<strong>${esc(j.name)}</strong><span class="muted">@${esc(j.username)}</span>`
    : '<span class="muted">No profile scope: only your account id.</span>';
  const email = 'email' in j ? `<span>${j.email ? esc(j.email) : '<span class="muted">No email on file yet</span>'}</span>` : '';
  return `<div class="who">${pic}<div class="who__text">${who}${email}<span class="mono muted small">sub ${esc(j.sub)}</span></div></div>`;
}

function projects(j) {
  const rows = (j.projects || []).slice().sort((a, b) => b.effort_s - a.effort_s);
  if (!rows.length) return '<p class="muted">No projects yet.</p>';
  return `<table><thead><tr><th>Project</th><th class="num">Effort</th><th class="num">Hands-on</th><th>Last worked</th></tr></thead><tbody>${rows.slice(0, 12).map((p) => `<tr><td>${esc(p.name || 'Unnamed')}</td><td class="num mono">${dur(p.effort_s)}</td><td class="num mono">${dur(p.hands_on_s)}</td><td class="muted">${new Date(p.last_minute).toLocaleDateString()}</td></tr>`).join('')}</tbody></table>${rows.length > 12 ? `<p class="muted small">and ${rows.length - 12} more</p>` : ''}`;
}

function time(j) {
  const t = j.total || {};
  return `<div class="stats">
  <div><span class="big mono">${dur(t.effort_s)}</span><span class="muted small">effort</span></div>
  <div><span class="big mono">${dur(t.hands_on_s)}</span><span class="muted small">hands-on</span></div>
  <div><span class="big mono">${dur(t.unattended_s)}</span><span class="muted small">unattended</span></div>
</div>
<p class="muted small">${new Date(j.start).toLocaleDateString()} to ${new Date(j.end).toLocaleDateString()} · ${j.final ? 'final' : 'still settling'} · rules ${esc(j.rules_version)}</p>`;
}

function days(j) {
  const b = j.buckets || [];
  if (!b.length) return '<p class="muted">No days.</p>';
  const max = Math.max(1, ...b.map((d) => d.total.effort_s));
  return `<div class="bars">${b.map((d) => `<div class="bar" title="${esc(d.date)}: ${dur(d.total.effort_s)}"><span style="height:${Math.round((d.total.effort_s / max) * 100)}%"></span><em>${esc(d.date.slice(5))}</em></div>`).join('')}</div><p class="muted small">Time zone ${esc(j.tz)}</p>`;
}

function setup() {
  return `<section class="card card--setup">
  <h2>Register this app in Hindsight</h2>
  <ol>
    <li>Open <a href="${esc(HINDSIGHT)}/settings?tab=apps&amp;app=new" target="_blank" rel="noopener">Settings → OAuth apps → New app</a> in Hindsight.</li>
    <li>Name it anything, and give it this redirect URI:<br><code class="copy">${esc(REDIRECT_URI)}</code></li>
    <li>Paste the client id and secret it shows you:</li>
  </ol>
  <form method="post" action="/setup" class="setup">
    <label>Client id<input name="client_id" class="mono" placeholder="hsc_…" required autocomplete="off"></label>
    <label>Client secret<input name="client_secret" class="mono" placeholder="hss_…" autocomplete="off"></label>
    <button class="btn btn--primary">Save</button>
  </form>
</section>`;
}

function signIn() {
  return `<section class="card card--signin">
  <h2>Sign in to Test Program</h2>
  <p class="muted">Pick what the app asks for; Hindsight’s consent page lists exactly these.</p>
  <form method="post" action="/login">
    <fieldset>${SCOPES.map(([name, what]) => `<label class="scope"><input type="checkbox" name="scope" value="${name}" checked><span><b class="mono">${name}</b><span class="muted">${esc(what)}</span></span></label>`).join('')}</fieldset>
    <button class="btn btn--hindsight"><span class="mark" aria-hidden="true"></span>Sign in with Hindsight</button>
  </form>
</section>`;
}

function signedIn(s) {
  const t = s.tokens;
  const left = Math.max(0, Math.round((t.got_at + t.expires_in * 1000 - Date.now()) / 60000));
  const r = s.results || {};
  return `<section class="card">
  <header class="card__head"><h2>Tokens</h2><span class="st st--ok">signed in</span></header>
  <dl class="kv">
    <dt>Granted</dt><dd>${String(t.scope || '').split(' ').filter(Boolean).map((x) => `<span class="pill mono">${esc(x)}</span>`).join(' ') || '<span class="muted">nothing</span>'}</dd>
    <dt>Access token</dt><dd class="mono">${esc(short(t.access_token))} <span class="muted">· ${left > 0 ? `expires in ${left} min` : 'expired'}</span></dd>
    <dt>Refresh token</dt><dd class="mono">${esc(short(t.refresh_token))}</dd>
  </dl>
  <div class="actions">
    <form method="post" action="/call"><button class="btn">Read again</button></form>
    <form method="post" action="/refresh"><button class="btn">Refresh tokens</button></form>
    ${s.oldRefresh ? '<form method="post" action="/replay"><button class="btn btn--warn">Replay old refresh token</button></form>' : ''}
    <form method="post" action="/revoke"><button class="btn btn--warn">Revoke</button></form>
    <form method="post" action="/signout"><button class="btn btn--quiet">Forget tokens</button></form>
  </div>
</section>
${card('Profile', 'GET /oauth/userinfo · profile, email', r.userinfo, profile)}
${card('Projects', 'GET /api/v1/my/projects · projects:read', r.projects, projects)}
${card('Time, last year', 'GET /api/v1/my/time · time:read', r.time, time)}
${card('Last 7 days', 'GET /api/v1/my/days · time:read', r.days, days)}`;
}

function logView(s) {
  if (!s.log.length) return '<p class="muted">Nothing yet. Every request the app makes to Hindsight shows up here.</p>';
  return `<ol class="log">${s.log.map((e) => `<li>
  <div class="log__head">${status(e.status)}<span class="log__title">${esc(e.title)}</span></div>
  <div class="mono small log__req">${esc(e.method)} ${esc(e.url)}</div>
  ${e.note ? `<p class="muted small">${esc(e.note)}</p>` : ''}
  ${e.sent ? `<details><summary>Sent</summary><pre>${esc(JSON.stringify(e.sent, null, 2))}</pre></details>` : ''}
  ${e.got !== undefined ? `<details${e.status !== 200 ? ' open' : ''}><summary>Got</summary><pre>${esc(typeof e.got === 'string' ? e.got : JSON.stringify(e.got, null, 2))}</pre></details>` : ''}
</li>`).join('')}</ol>`;
}

function page(res, s) {
  const main = !app ? setup() : s.tokens ? signedIn(s) : signIn();
  const html = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Test Program</title>
<style>${CSS}</style>
</head>
<body>
<header class="top">
  <div class="top__in">
    <span class="logo"><span class="logo__mark" aria-hidden="true"></span>Test Program</span>
    <span class="muted small">A pretend YSWS site, signing in with <a href="${esc(HINDSIGHT)}">${esc(HINDSIGHT.replace(/^https?:\/\//, ''))}</a></span>
    ${app ? `<form method="post" action="/forget" class="top__end"><button class="btn btn--quiet btn--sm" title="${esc(app.client_id)}">Use another app</button></form>` : ''}
  </div>
</header>
<div class="layout">
  <main class="col">${main}</main>
  <aside class="col"><section class="card"><header class="card__head"><h2>What happened</h2></header>${logView(s)}</section></aside>
</div>
</body>
</html>`;
  res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store' });
  res.end(html);
}

const CSS = `
:root { color-scheme: light dark; --bg: #f6f6f4; --surface: #ffffff; --raised: #f0f0ee; --ink: #161616; --muted: #6b6b6b; --line: #e4e4e0; --accent: #3d6bff; --ok: #1f8a4c; --bad: #c4352b; --warn: #b4690e; --r: 14px; }
@media (prefers-color-scheme: dark) { :root { --bg: #111111; --surface: #1b1b1c; --raised: #252527; --ink: #f2f2f2; --muted: #9a9a9a; --line: #2c2c2e; --accent: #6b8fff; --ok: #4cc283; --bad: #f0675d; --warn: #e8a24a; } }
* { box-sizing: border-box; }
body { margin: 0; background: var(--bg); color: var(--ink); font: 15px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif; }
a { color: var(--accent); }
.mono, code, pre { font-family: ui-monospace, "Cascadia Mono", Consolas, monospace; }
.muted { color: var(--muted); }
.small { font-size: 13px; }
h2 { margin: 0; font-size: 16px; font-weight: 600; }
.top { border-bottom: 1px solid var(--line); background: var(--surface); }
.top__in { display: flex; flex-wrap: wrap; align-items: center; gap: 8px 16px; max-width: 1200px; margin: 0 auto; padding: 14px 16px; }
.top__end { margin-left: auto; }
.logo { display: inline-flex; align-items: center; gap: 10px; font-weight: 700; font-size: 17px; }
.logo__mark { width: 22px; height: 22px; border-radius: 7px; background: linear-gradient(135deg, #ec3750, #ff8c37); }
.layout { display: grid; grid-template-columns: minmax(0, 1.2fr) minmax(0, 1fr); gap: 20px; max-width: 1200px; margin: 0 auto; padding: 24px 16px 48px; align-items: start; }
@media (max-width: 900px) { .layout { grid-template-columns: minmax(0, 1fr); } }
.col { display: flex; flex-direction: column; gap: 16px; min-width: 0; }
aside .card { position: sticky; top: 16px; max-height: calc(100vh - 32px); overflow: auto; }
.card { display: flex; flex-direction: column; gap: 14px; padding: 20px; border: 1px solid var(--line); border-radius: var(--r); background: var(--surface); min-width: 0; }
.card__head { display: flex; flex-wrap: wrap; align-items: center; gap: 8px 10px; }
.need { margin-left: auto; font-size: 12px; color: var(--muted); }
.st { display: inline-flex; align-items: center; height: 22px; padding: 0 8px; border-radius: 999px; font: 600 12px/1 ui-monospace, Consolas, monospace; }
.st--ok { background: color-mix(in srgb, var(--ok) 15%, transparent); color: var(--ok); }
.st--bad { background: color-mix(in srgb, var(--bad) 15%, transparent); color: var(--bad); }
.st--info { background: color-mix(in srgb, var(--accent) 15%, transparent); color: var(--accent); }
.pill { display: inline-flex; height: 22px; align-items: center; padding: 0 8px; border-radius: 999px; background: var(--raised); font-size: 12px; }
.denied { margin: 0; padding: 12px 14px; border-radius: 10px; background: color-mix(in srgb, var(--bad) 10%, transparent); color: var(--bad); }
.btn { display: inline-flex; align-items: center; justify-content: center; gap: 10px; min-height: 40px; padding: 0 16px; border: 1px solid var(--line); border-radius: 10px; background: var(--raised); color: var(--ink); font: inherit; font-weight: 500; cursor: pointer; transition: transform 120ms ease, background-color 120ms ease, border-color 120ms ease; }
.btn:hover { border-color: color-mix(in srgb, var(--ink) 30%, transparent); }
.btn:active { transform: translateY(1px) scale(0.99); }
.btn--sm { min-height: 32px; padding: 0 12px; font-size: 13px; }
.btn--primary { background: var(--accent); border-color: transparent; color: #fff; }
.btn--primary:hover { background: color-mix(in srgb, var(--accent) 88%, black); border-color: transparent; }
.btn--warn { color: var(--warn); }
.btn--quiet { background: transparent; }
.btn--hindsight { align-self: flex-start; min-height: 48px; padding: 0 20px; background: var(--ink); color: var(--bg); border-color: transparent; font-weight: 600; }
.btn--hindsight:hover { background: color-mix(in srgb, var(--ink) 85%, var(--bg)); border-color: transparent; }
.mark { width: 18px; height: 18px; border-radius: 50%; border: 3px solid currentColor; border-right-color: transparent; }
:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
.actions { display: flex; flex-wrap: wrap; gap: 8px; }
.actions form { margin: 0; }
fieldset { display: grid; gap: 8px; margin: 0 0 16px; padding: 0; border: 0; }
.scope { display: flex; align-items: flex-start; gap: 12px; padding: 12px 14px; border: 1px solid var(--line); border-radius: 10px; cursor: pointer; }
.scope:has(input:checked) { border-color: color-mix(in srgb, var(--accent) 60%, transparent); background: color-mix(in srgb, var(--accent) 6%, transparent); }
.scope input { margin-top: 4px; accent-color: var(--accent); }
.scope > span { display: grid; gap: 2px; }
.setup { display: grid; gap: 12px; }
.setup label { display: grid; gap: 6px; font-weight: 500; font-size: 14px; }
.setup input { height: 44px; padding: 0 12px; border: 1px solid var(--line); border-radius: 10px; background: var(--raised); color: var(--ink); font-size: 14px; }
.setup button { justify-self: start; }
ol { margin: 0; padding-left: 20px; display: grid; gap: 10px; }
code.copy { display: inline-block; margin-top: 6px; padding: 6px 10px; border-radius: 8px; background: var(--raised); user-select: all; }
.kv { display: grid; grid-template-columns: max-content minmax(0, 1fr); gap: 10px 16px; margin: 0; }
.kv dt { color: var(--muted); }
.kv dd { margin: 0; overflow-wrap: anywhere; }
.who { display: flex; align-items: center; gap: 14px; }
.who__text { display: grid; gap: 2px; min-width: 0; }
.avatar { width: 52px; height: 52px; border-radius: 50%; object-fit: cover; background: var(--raised); flex: none; }
table { width: 100%; border-collapse: collapse; font-size: 14px; }
th { text-align: left; font-weight: 500; color: var(--muted); font-size: 12px; padding: 0 8px 8px 0; }
td { padding: 8px 8px 8px 0; border-top: 1px solid var(--line); }
.num { text-align: right; }
.stats { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 12px; }
.stats > div { display: grid; gap: 2px; padding: 12px 14px; border-radius: 10px; background: var(--raised); }
.big { font-size: 22px; font-weight: 600; }
.bars { display: grid; grid-auto-flow: column; grid-auto-columns: minmax(0, 1fr); gap: 8px; height: 130px; align-items: end; }
.bar { display: grid; grid-template-rows: 1fr auto; gap: 6px; height: 100%; }
.bar span { align-self: end; min-height: 3px; border-radius: 6px 6px 3px 3px; background: var(--accent); }
.bar em { font-style: normal; font-size: 11px; color: var(--muted); text-align: center; }
details summary { cursor: pointer; color: var(--muted); font-size: 13px; }
pre { margin: 8px 0 0; padding: 12px; border-radius: 10px; background: var(--raised); font-size: 12px; overflow: auto; max-height: 320px; }
.log { list-style: none; padding: 0; gap: 0; }
.log li { display: grid; gap: 4px; padding: 12px 0; border-top: 1px solid var(--line); }
.log li:first-child { border-top: 0; padding-top: 0; }
.log__head { display: flex; align-items: center; gap: 8px; }
.log__title { font-weight: 500; }
.log__req { color: var(--muted); overflow-wrap: anywhere; }
.log p { margin: 0; }
`;

http.createServer((req, res) => {
  route(req, res).catch((err) => {
    console.error(err);
    if (!res.headersSent) res.writeHead(500, { 'Content-Type': 'text/plain' });
    res.end(String(err));
  });
}).listen(PORT, '127.0.0.1', () => {
  console.log(`Test Program on ${SELF}, signing in with ${HINDSIGHT}`);
});
