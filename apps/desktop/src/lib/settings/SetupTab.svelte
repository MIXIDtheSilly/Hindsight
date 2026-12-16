<script lang="ts">
  import { onMount } from 'svelte';
  import { goto } from '$app/navigation';
  import { getVersion } from '@tauri-apps/api/app';
  import {
    ago,
    getDevices,
    getStartAtLogin,
    openDownload,
    renameDevice,
    revokeDevice,
    setStartAtLogin,
    syncNow,
    type Device
  } from '$lib/api';
  import { live, refresh } from '$lib/live.svelte';
  import { preview, reachable, sampleDevices, signedIn, wait } from './account.svelte';
  import { restart } from '$lib/setup/flow.svelte';

  /** Walk through first-run setup with Byte again, from the welcome. */
  function runSetup() {
    restart();
    void goto('/welcome');
  }

  const isIn = $derived(signedIn());
  const canAct = $derived(reachable());
  const status = $derived(preview ? null : live.status);

  // ---- versions ----
  let appVersion = $state<string | null>(null);
  const trackerVersion = $derived(preview ? '0.1.0' : (status?.version ?? null));
  const lastSync = $derived(preview ? ago(new Date(Date.now() - 4 * 60_000).toISOString()) : ago(status?.last_sync_at ?? null));
  const pending = $derived(preview ? 0 : (status?.pending_events ?? 0));

  // ---- sync now ----
  let syncing = $state(false);
  let syncNote = $state<{ text: string; error: boolean } | null>(null);

  async function runSync() {
    syncing = true;
    syncNote = null;
    try {
      if (preview) {
        await wait(600);
        syncNote = { text: 'Uploaded 12 events.', error: false };
      } else {
        const r = await syncNow();
        await refresh();
        syncNote = {
          text: r.uploaded_events === 0 ? 'Up to date.' : `Uploaded ${r.uploaded_events} ${r.uploaded_events === 1 ? 'event' : 'events'}.`,
          error: false
        };
      }
    } catch (e) {
      syncNote = { text: String(e), error: true };
    } finally {
      syncing = false;
    }
  }

  // ---- start at login ----
  /** Null when this build can't start at login (a development build). */
  let startAtLogin = $state<boolean | null>(null);
  let startBusy = $state(false);
  let startError = $state<string | null>(null);

  async function toggleStart() {
    if (startAtLogin === null) return;
    const next = !startAtLogin;
    if (preview) {
      startAtLogin = next;
      return;
    }
    startBusy = true;
    startError = null;
    try {
      startAtLogin = await setStartAtLogin(next);
      if (startAtLogin !== next) startError = 'Your system didn’t take the change.';
    } catch (e) {
      startError = String(e);
    } finally {
      startBusy = false;
    }
  }

  // ---- your computers ----
  let devices = $state<Device[] | null>(null);
  let devicesError = $state<string | null>(null);

  async function loadDevices() {
    if (preview) {
      devices = sampleDevices.map((d) => ({ ...d }));
      return;
    }
    try {
      devices = await getDevices();
      devicesError = null;
    } catch (e) {
      devicesError = String(e);
    }
  }

  const thisDevice = $derived(devices?.find((d) => d.this_device) ?? null);

  let renaming = $state<string | null>(null);
  let renameValue = $state('');
  let renameBusy = $state(false);
  let rowError = $state<{ id: string; text: string } | null>(null);
  let confirming = $state<string | null>(null);
  let revoking = $state(false);
  let renameInput = $state<HTMLInputElement>();

  function startRename(d: Device) {
    renaming = d.id;
    renameValue = d.name;
    confirming = null;
    rowError = null;
    queueMicrotask(() => renameInput?.select());
  }

  async function saveRename(e: SubmitEvent, d: Device) {
    e.preventDefault();
    const name = renameValue.trim();
    if (!name) {
      rowError = { id: d.id, text: 'Give the computer a name.' };
      renameInput?.focus();
      return;
    }
    if (name === d.name) {
      renaming = null;
      return;
    }
    renameBusy = true;
    try {
      if (preview) await wait(400);
      else await renameDevice(d.id, name);
      d.name = name;
      renaming = null;
      rowError = null;
    } catch (err) {
      rowError = { id: d.id, text: String(err) };
    } finally {
      renameBusy = false;
    }
  }

  async function revoke(d: Device) {
    revoking = true;
    try {
      if (preview) await wait(600);
      else await revokeDevice(d.id);
      devices = devices?.filter((x) => x.id !== d.id) ?? null;
      confirming = null;
    } catch (err) {
      rowError = { id: d.id, text: String(err) };
    } finally {
      revoking = false;
    }
  }

  const platformName = (p: string) =>
    ({ windows: 'Windows', macos: 'macOS', linux: 'Linux' })[p] ?? 'Computer';

  function seen(d: Device): string {
    if (d.this_device) return 'Active now';
    if (!d.last_seen_at) return 'Never synced';
    const days = Math.floor((Date.now() - new Date(d.last_seen_at).getTime()) / 86_400_000);
    if (days < 1) return `Last seen ${ago(d.last_seen_at)}`;
    if (days === 1) return 'Last seen yesterday';
    return `Last seen ${days} days ago`;
  }

  // ---- download ----
  let downloadError = $state<string | null>(null);
  async function download() {
    downloadError = null;
    if (preview) {
      window.open('https://github.com/hackclub/Hindsight/releases', '_blank', 'noopener');
      return;
    }
    try {
      await openDownload();
    } catch (e) {
      downloadError = String(e);
    }
  }

  onMount(() => {
    if (preview) {
      appVersion = '0.1.0';
      startAtLogin = true;
    } else {
      getVersion().then((v) => (appVersion = v)).catch(() => {});
      getStartAtLogin().then((on) => (startAtLogin = on)).catch(() => (startAtLogin = null));
    }
  });

  $effect(() => {
    if (isIn && canAct && devices === null) void loadDevices();
    if (!isIn) devices = null;
  });
</script>

<!-- Icons: Lucide monitor, laptop and download (lucide.dev, ISC licence). -->
{#snippet glyph(platform: string)}
  {#if platform === 'macos'}
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M18 5a2 2 0 0 1 2 2v8.526a2 2 0 0 0 .212.897l1.068 2.127a1 1 0 0 1-.9 1.45H3.62a1 1 0 0 1-.9-1.45l1.068-2.127A2 2 0 0 0 4 15.526V7a2 2 0 0 1 2-2z" /><path d="M20.054 15.987H3.946" /></svg>
  {:else}
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="20" height="14" x="2" y="3" rx="2" /><line x1="8" x2="16" y1="21" y2="21" /><line x1="12" x2="12" y1="17" y2="21" /></svg>
  {/if}
{/snippet}

<div class="st-stack">
  <section class="st-group" aria-labelledby="this-h">
    <h2 id="this-h" class="st-group-title">This computer</h2>
    <div class="st-card st-card--rows">
      <div class="this-head">
        <span class="st-glyph">{@render glyph(thisDevice?.platform ?? (/Mac/i.test(navigator.userAgent) ? 'macos' : 'windows'))}</span>
        <div class="st-row-text">
          <span class="st-label">{thisDevice?.name ?? 'This computer'}</span>
          <span class="st-hint">
            {#if !canAct}The tracker isn’t running{:else if isIn}Counting{#if lastSync}, synced {lastSync}{/if}{:else}Not signed in{/if}
          </span>
        </div>
      </div>

      <div class="st-row">
        <span class="st-label">Version</span>
        <span class="st-value">App <span class="mono">{appVersion ?? '–'}</span><span class="sep" aria-hidden="true">·</span>Tracker <span class="mono">{trackerVersion ?? '–'}</span></span>
      </div>

      {#if isIn}
        <div class="st-row">
          <div class="st-row-text">
            <span class="st-label">Sync</span>
            {#if pending > 0}<span class="st-hint">{pending} waiting to upload</span>{/if}
          </div>
          <div class="st-control">
            {#if syncNote}<span class="st-status" class:st-status--error={syncNote.error} role="status">{syncNote.text}</span>{/if}
            <button class="btn btn--sm" type="button" disabled={!canAct || syncing} onclick={runSync}>{syncing ? 'Syncing…' : 'Sync now'}</button>
          </div>
        </div>
      {/if}

      {#if startAtLogin !== null}
        <div class="st-row">
          <span class="st-label" id="login-label">Start at login</span>
          <div class="st-control">
            <button type="button" role="switch" class="st-switch" aria-checked={startAtLogin} aria-labelledby="login-label" disabled={startBusy} onclick={toggleStart}><span class="knob"></span></button>
          </div>
        </div>
      {/if}
      {#if startError}<p class="st-status st-status--error" role="alert">{startError}</p>{/if}

      <div class="st-row">
        <div class="st-row-text">
          <span class="st-label">Setup</span>
          <span class="st-hint">Go through setup with Byte again.</span>
        </div>
        <div class="st-control">
          <button class="btn btn--sm" type="button" onclick={runSetup}>Run setup again</button>
        </div>
      </div>
    </div>
  </section>

  <section class="st-group" aria-labelledby="devices-h">
    <h2 id="devices-h" class="st-group-title">Your computers</h2>
    <div class="st-card st-card--rows">
      {#if isIn}
        {#if devicesError}
          <p class="st-status st-status--error list-note" role="alert">{devicesError}</p>
        {:else if devices === null}
          <p class="st-status list-note" role="status">{canAct ? 'Loading your computers…' : 'Start the tracker to see your computers.'}</p>
        {:else}
          <ul class="devices">
            {#each devices as d (d.id)}
              <li class="device">
                <span class="st-glyph">{@render glyph(d.platform)}</span>

                {#if renaming === d.id}
                  <form class="rename" onsubmit={(e) => saveRename(e, d)}>
                    <label class="visually-hidden" for="rename-{d.id}">Name for {d.name}</label>
                    <span class="st-input" data-invalid={rowError?.id === d.id}>
                      <input id="rename-{d.id}" bind:this={renameInput} bind:value={renameValue} maxlength="64" autocomplete="off"
                        onkeydown={(e) => e.key === 'Escape' && (renaming = null)} />
                    </span>
                    <button class="btn btn--primary btn--sm" type="submit" disabled={renameBusy}>Save name</button>
                    <button class="btn btn--quiet btn--sm" type="button" disabled={renameBusy} onclick={() => (renaming = null)}>Cancel</button>
                  </form>
                {:else}
                  <div class="st-row-text">
                    <span class="device-name">
                      <span class="name-text">{d.name}</span>
                      {#if d.this_device}<span class="st-pill st-pill--accent">This computer</span>{/if}
                    </span>
                    <span class="st-hint">{platformName(d.platform)} · {seen(d)}</span>
                  </div>
                  <div class="device-actions">
                    <button class="btn btn--quiet btn--sm" type="button" onclick={() => startRename(d)} aria-label="Rename {d.name}">Rename</button>
                    {#if !d.this_device}
                      <button class="btn btn--sm" type="button" onclick={() => { confirming = d.id; rowError = null; }} aria-label="Sign out {d.name}">Sign out</button>
                    {/if}
                  </div>
                {/if}

                {#if confirming === d.id}
                  <div class="st-panel device-panel" role="group" aria-labelledby="revoke-{d.id}">
                    <p id="revoke-{d.id}" class="st-panel-title">Sign out {d.name}?</p>
                    <p class="st-hint">Its hours stay on your account.</p>
                    <div class="st-panel-actions">
                      <button class="btn btn--danger" type="button" disabled={revoking} onclick={() => revoke(d)}>{revoking ? 'Signing out…' : 'Sign it out'}</button>
                      <button class="btn" type="button" disabled={revoking} onclick={() => (confirming = null)}>Cancel</button>
                    </div>
                  </div>
                {/if}

                {#if rowError?.id === d.id}<p class="st-field-error device-error" role="alert">{rowError.text}</p>{/if}
              </li>
            {/each}
          </ul>
        {/if}
      {/if}

      <div class="st-row">
        <div class="st-row-text">
          <span class="st-label">Add another computer</span>
          <span class="st-hint">Windows, macOS and Linux</span>
        </div>
        <div class="st-control">
          <button class="btn btn--primary btn--sm" type="button" onclick={download}>
            <svg class="dl-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 15V3" /><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" /><path d="m7 10 5 5 5-5" /></svg>
            Download
          </button>
        </div>
      </div>
      {#if downloadError}<p class="st-status st-status--error" role="alert">{downloadError}</p>{/if}
    </div>
  </section>
</div>

<style>
  .this-head {
    display: flex;
    align-items: center;
    gap: var(--s-4);
    min-height: 72px;
    padding: 14px 0;
  }

  .sep {
    margin: 0 8px;
    color: var(--faint);
  }

  .list-note {
    padding: 18px 0;
  }

  .devices {
    display: flex;
    flex-direction: column;
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .device {
    display: grid;
    grid-template-columns: 44px minmax(0, 1fr) auto;
    align-items: center;
    gap: var(--s-2) var(--s-4);
    min-height: 72px;
    padding: 14px 0;
    border-top: 1px solid var(--line);
  }

  .device:first-child {
    border-top: 0;
  }

  .device-name {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
    font-size: 15px;
    font-weight: 500;
  }

  .name-text {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .device-actions {
    display: flex;
    gap: var(--s-2);
  }

  .rename {
    grid-column: 2 / -1;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--s-2);
  }

  .rename .st-input {
    flex: 1 1 220px;
    min-height: 40px;
  }

  .rename .st-input input {
    height: 38px;
  }

  .device-panel,
  .device-error {
    grid-column: 2 / -1;
  }

  .device-panel {
    margin-top: 0;
  }

  @container (max-width: 560px) {
    .device {
      grid-template-columns: 44px minmax(0, 1fr);
    }

    .device-actions {
      grid-column: 2;
    }
  }

  .dl-icon {
    width: 16px;
    height: 16px;
  }
</style>
