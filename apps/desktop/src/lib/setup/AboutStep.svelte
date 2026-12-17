<script lang="ts">
  import { setProfile, type ProfileChange } from '$lib/api';
  import { keepProfile, preview, profile, reachable, signedIn, wait } from '$lib/settings/account.svelte';
  import { countries, localZone, timeIn, zoneCity, zones } from '$lib/settings/places';
  import Select from '$lib/settings/Select.svelte';
  import { go, next, say } from './flow.svelte';

  const p = $derived(profile());
  const isIn = $derived(signedIn());
  const canAct = $derived(reachable());
  const here = localZone();

  // Starts from the profile; a time zone not set yet starts as this computer's.
  let draft = $state({ display_name: '', country: '', timezone: '' });
  let filledFor = $state<string | null>(null);
  $effect(() => {
    if (!p || filledFor === p.username) return;
    filledFor = p.username;
    draft = { display_name: p.display_name ?? '', country: p.country ?? '', timezone: p.timezone || here };
  });

  const changed = $derived.by(() => {
    if (!p) return {} as ProfileChange;
    const c: ProfileChange = {};
    if (draft.display_name.trim() !== (p.display_name ?? '')) c.display_name = draft.display_name.trim();
    if (draft.country !== (p.country ?? '')) c.country = draft.country;
    if (draft.timezone !== (p.timezone ?? '')) c.timezone = draft.timezone;
    return c;
  });
  const dirty = $derived(Object.keys(changed).length > 0);

  let nameError = $state<string | null>(null);
  let error = $state<string | null>(null);
  let saving = $state(false);
  let nameInput = $state<HTMLInputElement>();

  $effect(() => {
    if (!isIn) say('dumb', 'I can only fill this in once you’re signed in. Hop back a step and we’ll sort it out.');
    else if (error) say('dumb', 'Hmm, the server didn’t like that. There’s a note under the form saying why.');
    else say('wave', 'Your time zone matters more than you’d think. It decides when each of your days starts and ends.');
  });

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!dirty) return next();
    if ([...draft.display_name.trim()].length > 48) {
      nameError = 'Display names are at most 48 characters.';
      nameInput?.focus();
      return;
    }
    nameError = null;
    error = null;
    saving = true;
    try {
      if (preview) {
        await wait(400);
        keepProfile({
          ...p!,
          display_name: changed.display_name ?? p!.display_name,
          country: changed.country === undefined ? p!.country : changed.country || null,
          timezone: changed.timezone === undefined ? p!.timezone : changed.timezone || null
        });
      } else {
        keepProfile(await setProfile(changed));
      }
      next();
    } catch (err) {
      error = String(err);
    } finally {
      saving = false;
    }
  }

  const countryOptions = [{ value: '', label: 'Not set' }, ...countries().map((c) => ({ value: c.code, label: c.name }))];
  const zoneOptions = [
    { value: '', label: 'Each computer’s own clock' },
    ...zones().map((g) => ({ label: g.region, options: g.zones.map((z) => ({ value: z.id, label: z.label })) }))
  ];
</script>

<form class="su-step" aria-labelledby="about-h" onsubmit={save} novalidate>
  <header class="su-head">
    <h1 id="about-h" class="su-title">Tell us a bit about you</h1>
    <p class="su-lede">This is how you’ll show up on your profile. You can change it whenever you like.</p>
  </header>

  <div class="su-body">
    {#if !isIn}
      <div class="st-card">
        <p class="st-label">You’ll need to sign in first</p>
        <p class="st-hint">Your profile is part of your Hack Club account.</p>
        <div class="st-panel-actions signin">
          <button class="btn btn--sm" type="button" onclick={() => go(1)}>Go back and sign in</button>
        </div>
      </div>
    {:else if !p}
      <p class="st-status" role="status">{canAct ? 'Loading your profile…' : 'Waiting for the tracker…'}</p>
    {:else}
      <div class="st-fields">
        <div class="st-field">
          <label for="su-name">Display name</label>
          <span class="st-input" data-invalid={!!nameError}>
            <input id="su-name" bind:this={nameInput} bind:value={draft.display_name} autocomplete="nickname" maxlength="60"
              placeholder={p.username} aria-invalid={!!nameError} aria-describedby={nameError ? 'su-name-error' : 'su-name-hint'} />
          </span>
          {#if nameError}
            <span id="su-name-error" class="st-field-error">{nameError}</span>
          {:else}
            <span id="su-name-hint" class="st-hint">If you leave this blank, you’ll show up as <span class="mono">@{p.username}</span>.</span>
          {/if}
        </div>

        <div class="st-field">
          <label for="su-country" id="su-country-label">Country</label>
          <Select id="su-country" labelledby="su-country-label" bind:value={draft.country} options={countryOptions} />
        </div>

        <div class="st-field wide">
          <label for="su-zone" id="su-zone-label">Time zone</label>
          <Select id="su-zone" labelledby="su-zone-label" bind:value={draft.timezone} options={zoneOptions} />
          <span class="st-hint">
            {#if draft.timezone}It’s <span class="mono">{timeIn(draft.timezone)}</span> in {zoneCity(draft.timezone)} right now.{:else}Your days will follow whichever computer you’re on.{/if}
          </span>
        </div>
      </div>
    {/if}

    {#if error}<p class="st-status st-status--error" role="alert">{error}</p>{/if}
  </div>

  <footer class="su-foot">
    <button class="btn btn--primary" type="submit" disabled={saving || (isIn && !p)}>
      {saving ? 'Saving…' : dirty ? 'Save and continue' : 'Continue'}
    </button>
  </footer>
</form>

<style>
  .wide {
    grid-column: 1 / -1;
  }

  .signin {
    margin-top: var(--s-3);
  }
</style>
