<script lang="ts">
  import { onMount } from 'svelte';
  import {
    loginCancel,
    loginOpen,
    loginStart,
    loginState,
    logout,
    setProfile,
    type LoginState,
    type ProfileChange
  } from '$lib/api';
  import { refresh } from '$lib/live.svelte';
  import { account, keepProfile, preview, profile, reachable, signedIn, wait } from './account.svelte';
  import { countries, countryName, localZone, timeIn, zoneCity, zones } from './places';
  import Select from './Select.svelte';

  const p = $derived(profile());
  const isIn = $derived(signedIn());
  const canAct = $derived(reachable());

  // ---- the picture ----
  let pictureFailed = $state(false);
  $effect(() => {
    void p?.avatar_url;
    pictureFailed = false;
  });
  const shownName = $derived(p?.display_name?.trim() || p?.username || null);

  // The clock in the chosen zone, ticking each minute.
  let now = $state(new Date());
  onMount(() => {
    const id = setInterval(() => (now = new Date()), 30_000);
    return () => clearInterval(id);
  });
  const zone = $derived(p?.timezone || localZone());

  // ---- sign in ----
  let login = $state<LoginState>({ state: 'idle' });
  let loginBusy = $state(false);
  let accountError = $state<string | null>(null);
  let pollId: ReturnType<typeof setInterval> | null = null;

  function stopPolling() {
    if (pollId) clearInterval(pollId);
    pollId = null;
  }

  function pollLogin() {
    stopPolling();
    pollId = setInterval(async () => {
      try {
        const next = await loginState();
        login = next;
        if (next.state === 'waiting') return;
        stopPolling();
        if (next.state === 'failed') accountError = next.error;
        await refresh();
      } catch {
        // the daemon restarting: try again on the next tick
      }
    }, 2000);
  }

  async function signIn() {
    loginBusy = true;
    accountError = null;
    if (preview) {
      login = { state: 'waiting', user_code: 'BCDF-2468', verification_uri: '', expires_at: new Date(Date.now() + 15 * 60_000).toISOString() };
      loginBusy = false;
      setTimeout(() => {
        if (login.state !== 'waiting') return;
        login = { state: 'idle' };
        account.previewSignedIn = true;
      }, 4000);
      return;
    }
    try {
      login = await loginStart();
      pollLogin();
    } catch (e) {
      accountError = String(e);
    } finally {
      loginBusy = false;
    }
  }

  async function cancelSignIn() {
    stopPolling();
    login = { state: 'idle' };
    if (!preview) await loginCancel().catch(() => {});
  }

  // ---- sign out ----
  let confirmingSignOut = $state(false);
  let signingOut = $state(false);

  async function signOut() {
    signingOut = true;
    accountError = null;
    try {
      if (preview) {
        await wait(700);
        account.previewSignedIn = false;
      } else {
        await logout();
        await refresh();
      }
      confirmingSignOut = false;
    } catch (e) {
      accountError = String(e);
    } finally {
      signingOut = false;
    }
  }

  // ---- the details form ----
  // Each field starts from the profile and is compared with it, so Save lights up only when
  // something changed.
  let draft = $state({ display_name: '', username: '', country: '', timezone: '' });
  let loadedFor = $state<string | null>(null);
  $effect(() => {
    if (!p) return;
    const key = JSON.stringify(p);
    if (key === loadedFor) return;
    loadedFor = key;
    draft = {
      display_name: p.display_name ?? '',
      username: p.username,
      country: p.country ?? '',
      timezone: p.timezone ?? ''
    };
  });

  const changed = $derived.by(() => {
    if (!p) return {} as ProfileChange;
    const c: ProfileChange = {};
    if (draft.display_name.trim() !== (p.display_name ?? '')) c.display_name = draft.display_name.trim();
    if (draft.username.trim().toLowerCase() !== p.username) c.username = draft.username.trim().toLowerCase();
    if (draft.country !== (p.country ?? '')) c.country = draft.country;
    if (draft.timezone !== (p.timezone ?? '')) c.timezone = draft.timezone;
    return c;
  });
  const dirty = $derived(Object.keys(changed).length > 0);

  const lockedUntil = $derived(
    p?.username_locked_until ? new Date(p.username_locked_until) : null
  );
  const lockedLabel = $derived(
    lockedUntil?.toLocaleDateString('en-GB', { day: 'numeric', month: 'long' }) ?? null
  );

  let errors = $state<{ display_name?: string; username?: string }>({});
  let saving = $state(false);
  let status = $state<{ text: string; kind: 'ok' | 'error' | 'busy' } | null>(null);
  let usernameInput = $state<HTMLInputElement>();
  let nameInput = $state<HTMLInputElement>();

  /** Checked on Save, never while typing; the server checks the same again. */
  function check(): boolean {
    const next: typeof errors = {};
    const name = draft.display_name.trim();
    if ([...name].length > 48) next.display_name = 'Display names are at most 48 characters.';
    const u = draft.username.trim().toLowerCase();
    if ('username' in changed) {
      if (u.length < 2) next.username = 'Usernames are at least 2 characters.';
      else if (u.length > 32) next.username = 'Usernames are at most 32 characters.';
      else if (!/^[a-z0-9](?:[a-z0-9]|[-_](?=[a-z0-9]))*$/.test(u))
        next.username = 'Use lowercase letters, numbers, - and _, not at the start or end.';
    }
    errors = next;
    if (next.display_name) nameInput?.focus();
    else if (next.username) usernameInput?.focus();
    return !next.display_name && !next.username;
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!dirty || !check()) {
      if (Object.keys(errors).length) status = { text: Object.keys(errors).length === 1 ? 'One field needs a fix.' : 'Two fields need a fix.', kind: 'error' };
      return;
    }
    saving = true;
    const slow = setTimeout(() => (status = { text: 'Saving…', kind: 'busy' }), 300);
    try {
      if (preview) {
        await wait(500);
        keepProfile({ ...p!, ...changed, display_name: changed.display_name ?? p!.display_name, country: changed.country === undefined ? p!.country : changed.country || null, timezone: changed.timezone === undefined ? p!.timezone : changed.timezone || null });
      } else {
        keepProfile(await setProfile(changed));
      }
      status = { text: 'Saved.', kind: 'ok' };
      setTimeout(() => {
        if (status?.kind === 'ok') status = null;
      }, 2400);
    } catch (err) {
      const msg = String(err);
      // The server names the username when that's what it turned down.
      if (/username/i.test(msg)) {
        errors = { username: msg };
        usernameInput?.focus();
        status = { text: 'One field needs a fix.', kind: 'error' };
      } else {
        status = { text: msg, kind: 'error' };
      }
    } finally {
      clearTimeout(slow);
      saving = false;
    }
  }

  function discard() {
    loadedFor = null; // the effect fills the draft from the profile again
    errors = {};
    status = null;
  }

  const countryOptions = [{ value: '', label: 'Not set' }, ...countries().map((c) => ({ value: c.code, label: c.name }))];
  const zoneOptions = [
    { value: '', label: 'Your browser’s, wherever you are' },
    ...zones().map((g) => ({ label: g.region, options: g.zones.map((z) => ({ value: z.id, label: z.label })) }))
  ];
  const here = localZone();

  onMount(() => {
    if (!preview) {
      // A sign in started earlier (another visit to this page) is picked up where it is.
      loginState()
        .then((s) => {
          login = s;
          if (s.state === 'waiting') pollLogin();
        })
        .catch(() => {});
    }
    return stopPolling;
  });
</script>

<div class="st-stack">
  <!-- Who you are, at a glance -->
  <section class="st-card identity" aria-labelledby="who-h">
    <div class="who-row">
      <span class="avatar" aria-hidden="true">
        {#if isIn && p?.avatar_url && !pictureFailed}
          <img src={p.avatar_url} alt="" width="72" height="72" referrerpolicy="no-referrer" onerror={() => (pictureFailed = true)} />
        {:else if isIn && shownName}
          {shownName.slice(0, 1).toUpperCase()}
        {:else}
          <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.6"><circle cx="10" cy="7.5" r="3.2" /><path d="M3.8 17c.9-3 3.3-4.6 6.2-4.6s5.3 1.6 6.2 4.6" stroke-linecap="round" /></svg>
        {/if}
      </span>

      <div class="who-text">
        {#if isIn}
          <h2 id="who-h" class="who-name">{shownName ?? 'Signed in'}</h2>
          <p class="who-meta">
            {#if p}<span class="mono">@{p.username}</span>{/if}
            {#if p?.country}<span class="sep" aria-hidden="true">·</span><span>{countryName(p.country)}</span>{/if}
            <span class="sep" aria-hidden="true">·</span><span><span class="mono">{timeIn(zone, now)}</span> in {zoneCity(zone)}</span>
          </p>
        {:else}
          <h2 id="who-h" class="who-name">Not signed in</h2>
          <p class="who-meta">Sign in with Hack Club to count your hours.</p>
        {/if}
      </div>

      <div class="who-action">
        {#if isIn}
          {#if !confirmingSignOut}
            <button class="btn" type="button" disabled={!canAct} onclick={() => (confirmingSignOut = true)}>Sign out</button>
          {/if}
        {:else if login.state !== 'waiting'}
          <button class="btn btn--primary" type="button" disabled={!canAct || loginBusy} onclick={signIn}>
            {loginBusy ? 'Opening…' : 'Sign in with Hack Club'}
          </button>
        {/if}
      </div>
    </div>

    {#if isIn && confirmingSignOut}
      <div class="st-panel" role="group" aria-labelledby="signout-h">
        <p id="signout-h" class="st-panel-title">Sign out on this computer?</p>
        <p class="st-hint">Your hours stay on your account.</p>
        <div class="st-panel-actions">
          <button class="btn btn--danger" type="button" disabled={signingOut} onclick={signOut}>{signingOut ? 'Signing out…' : 'Sign out'}</button>
          <button class="btn" type="button" disabled={signingOut} onclick={() => (confirmingSignOut = false)}>Cancel</button>
        </div>
      </div>
    {/if}

    {#if !isIn && login.state === 'waiting'}
      <div class="st-panel" role="group" aria-labelledby="code-h">
        <p id="code-h" class="st-panel-title">Approve this code in your browser</p>
        <p class="code mono" aria-label="Sign-in code {login.user_code.split('').join(' ')}">{login.user_code}</p>
        <p class="waiting" role="status"><span class="spinner" aria-hidden="true"></span>Waiting for approval</p>
        <div class="st-panel-actions">
          <button class="btn" type="button" onclick={() => (preview ? null : loginOpen())}>Open the page again</button>
          <button class="btn btn--quiet" type="button" onclick={cancelSignIn}>Cancel</button>
        </div>
      </div>
    {/if}

    {#if accountError}<p class="st-status st-status--error account-error" role="alert">{accountError}</p>{/if}
  </section>

  {#if isIn}
    <section class="st-group" aria-labelledby="details-h">
      <h2 id="details-h" class="st-group-title">Your details</h2>
      <form class="st-card" aria-labelledby="details-h" onsubmit={save} novalidate>
  
        {#if !p}
          <p class="st-status" role="status">{canAct ? 'Loading your profile…' : 'Start the tracker to change your profile.'}</p>
        {:else}
          <div class="st-fields">
            <div class="st-field">
              <label for="display-name">Display name</label>
              <span class="st-input" data-invalid={!!errors.display_name}>
                <input
                  id="display-name"
                  bind:this={nameInput}
                  bind:value={draft.display_name}
                  autocomplete="nickname"
                  maxlength="60"
                  placeholder={p.username}
                  aria-invalid={!!errors.display_name}
                  aria-describedby={errors.display_name ? 'display-name-error' : undefined}
                />
              </span>
              {#if errors.display_name}
                <span id="display-name-error" class="st-field-error">{errors.display_name}</span>
              {/if}
            </div>
  
            <div class="st-field">
              <label for="username">Username</label>
              <span class="st-input" data-invalid={!!errors.username} data-disabled={!!lockedUntil}>
                <span class="st-prefix" aria-hidden="true">@</span>
                <input
                  id="username"
                  class="mono"
                  bind:this={usernameInput}
                  bind:value={draft.username}
                  autocomplete="username"
                  autocapitalize="none"
                  spellcheck="false"
                  maxlength="32"
                  disabled={!!lockedUntil}
                  aria-invalid={!!errors.username}
                  aria-describedby={errors.username ? 'username-error' : 'username-hint'}
                />
              </span>
              {#if errors.username}
                <span id="username-error" class="st-field-error">{errors.username}</span>
              {:else if lockedLabel}
                <span id="username-hint" class="st-hint">You can change it again on {lockedLabel}.</span>
              {:else}
                <span id="username-hint" class="st-hint">Once every 30 days.</span>
              {/if}
            </div>
  
            <div class="st-field">
              <label for="country" id="country-label">Country</label>
              <Select id="country" labelledby="country-label" bind:value={draft.country} options={countryOptions} />
            </div>
  
            <div class="st-field">
              <label for="timezone" id="timezone-label">Time zone</label>
              <Select id="timezone" labelledby="timezone-label" bind:value={draft.timezone} options={zoneOptions} />
              {#if draft.timezone !== here}
                <button type="button" class="st-link-btn" onclick={() => (draft.timezone = here)}>Use this computer’s ({zoneCity(here)})</button>
              {/if}
            </div>
          </div>
  
          <div class="st-form-foot">
            <p class="st-status" class:st-status--error={status?.kind === 'error'} class:st-status--ok={status?.kind === 'ok'} role="status">{status?.text ?? ''}</p>
            {#if dirty}
              <button type="button" class="btn btn--quiet" disabled={saving} onclick={discard}>Discard</button>
            {/if}
            <button type="submit" class="btn btn--primary" disabled={!dirty || saving || !canAct}>Save changes</button>
          </div>
        {/if}
      </form>
    </section>
  {/if}
</div>

<style>
  .identity {
    padding: var(--s-5);
  }

  .who-row {
    display: grid;
    grid-template-columns: 72px minmax(0, 1fr) auto;
    align-items: center;
    gap: var(--s-3) var(--s-5);
  }

  .avatar {
    display: grid;
    place-items: center;
    width: 72px;
    height: 72px;
    border-radius: 50%;
    background: var(--ink);
    color: var(--bg);
    font-size: 28px;
    font-weight: 600;
    overflow: hidden;
  }

  .avatar img {
    width: 100%;
    height: 100%;
    object-fit: cover;
  }

  .avatar svg {
    width: 34px;
    height: 34px;
  }

  .who-text {
    display: grid;
    gap: 4px;
    min-width: 0;
  }

  .who-name {
    font-size: 24px;
    font-weight: 600;
    line-height: 1.2;
    letter-spacing: -0.02em;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .who-meta {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 2px 8px;
    font-size: 14px;
    line-height: 1.5;
    color: var(--muted);
  }

  .who-meta .mono {
    font-size: 13px;
  }

  .sep {
    color: var(--faint);
  }

  @container (max-width: 560px) {
    .who-row {
      grid-template-columns: 56px minmax(0, 1fr);
    }

    .avatar {
      width: 56px;
      height: 56px;
      font-size: 22px;
    }

    .who-action {
      grid-column: 1 / -1;
    }
  }

  .code {
    font-size: 32px;
    font-weight: 500;
    letter-spacing: 0.12em;
    line-height: 1.2;
  }

  .waiting {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 14px;
  }

  .spinner {
    width: 14px;
    height: 14px;
    border-radius: 50%;
    border: 2px solid var(--faint);
    border-top-color: var(--accent);
    animation: spin 900ms linear infinite;
  }

  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }

  .account-error {
    margin-top: var(--s-3);
  }
</style>
