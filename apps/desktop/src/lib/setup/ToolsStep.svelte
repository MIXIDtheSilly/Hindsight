<script lang="ts">
  import { onMount } from 'svelte';
  import { connectTools, getConnections, type ToolSetup } from '$lib/api';
  import { preview } from '$lib/settings/account.svelte';
  import { next, say } from './flow.svelte';

  // Each row is one tool as people know it; some are two things `connect` sets up (Cursor's
  // agent hooks and the extension in Cursor). `parts` are the names `connect` prints, `conn`
  // the ids `/v1/connections` uses for each part, in the same order (the fallback in a
  // development build).
  const tools = [
    { id: 'claude', name: 'Claude Code', icon: 'claude-icon.svg', parts: ['Claude Code'], conn: ['claude_code'] },
    { id: 'codex', name: 'Codex', icon: 'openai-icon.svg', parts: ['Codex'], conn: ['codex'] },
    { id: 'cursor', name: 'Cursor', icon: 'cursor-icon.svg', parts: ['Cursor agent', 'Cursor'], conn: ['cursor_agent', 'cursor_editor'] },
    { id: 'vscode', name: 'VS Code', icon: 'visual-studio-code.svg', parts: ['VS Code'], conn: ['vscode'] },
    { id: 'copilot', name: 'Copilot', icon: 'github.svg', parts: ['Copilot'], conn: ['copilot'] },
    { id: 'antigravity', name: 'Antigravity', icon: 'antigravity.svg', parts: ['Antigravity agent', 'Antigravity'], conn: ['antigravity_agent', 'antigravity_editor'] },
    { id: 'gemini', name: 'Gemini CLI', icon: 'gemini.svg', parts: ['Gemini CLI'], conn: ['gemini_cli'] },
    { id: 'opencode', name: 'OpenCode', icon: 'opencode-icon.svg', parts: ['OpenCode'], conn: ['opencode'] },
    { id: 'zed', name: 'Zed', icon: 'zedindustries.svg', parts: ['Zed'], conn: ['zed_agent'] }
  ];

  /** A tool that failed is tried this many times, 2 s apart, before it's shown as needing a hand. */
  const TRIES = 3;

  let results = $state<ToolSetup[] | null>(null);
  let failedRuns = $state<Record<string, number>>({});
  let error = $state<string | null>(null);
  /** Rows tick over one by one as the first answer comes in, so each check reads as its own. */
  let revealed = $state(0);

  type State = 'checking' | 'done' | 'stuck' | 'missing';
  type Row = (typeof tools)[number] & { state: State; detail: string | null };

  const rows = $derived.by<Row[]>(() => {
    return tools.map((t) => {
      if (!results) return { ...t, state: 'checking', detail: null };
      const mine = results.filter((r) => t.parts.includes(r.tool));
      const present = mine.filter((r) => r.state !== 'missing');
      if (present.length === 0) return { ...t, state: 'missing', detail: null };
      const skipped = present.find((r) => r.state === 'skipped');
      if (skipped) return { ...t, state: 'stuck', detail: skipped.detail };
      const failed = present.find((r) => r.state === 'failed');
      if (failed) {
        return (failedRuns[t.id] ?? 0) >= TRIES
          ? { ...t, state: 'stuck', detail: failed.detail }
          : { ...t, state: 'checking', detail: null };
      }
      return { ...t, state: 'done', detail: null };
    });
  });

  const found = $derived(rows.filter((r) => r.state !== 'missing'));
  const missing = $derived(results ? rows.filter((r) => r.state === 'missing') : []);
  /** What a row shows: still spinning until its turn in the reveal comes. */
  const shown = (r: Row, i: number): State => (i < revealed ? r.state : 'checking');
  const settled = $derived(!!results && revealed >= found.length && found.every((r) => r.state === 'done' || r.state === 'stuck'));
  const anyStuck = $derived(found.some((r) => r.state === 'stuck'));

  // Continue stays grey while tools connect. Clicking it anyway turns it red and asks
  // "Skip?"; a second click skips. Left alone, it goes back to grey.
  let armed = $state(false);
  let disarm: ReturnType<typeof setTimeout> | undefined;

  function proceed() {
    clearTimeout(disarm);
    if (settled || armed) return next();
    armed = true;
    disarm = setTimeout(() => (armed = false), 4000);
  }

  $effect(() => {
    if (settled) armed = false;
  });

  $effect(() => {
    if (armed) say('dumb', 'Skip it? Anything still connecting won’t count until it’s set up.');
    else if (!settled) say('agent', 'Hang on, I’m connecting to your tools. This only takes a moment.');
    else if (found.length === 0) say('agent', 'I couldn’t find any agents or editors yet. Once you install one, I’ll connect to it the next time Hindsight starts.');
    else if (anyStuck) say('agent', 'I couldn’t connect everything by myself, but that’s okay. Everything with a check is ready to go.');
    else say('agent', 'All connected! Every prompt you send from now on shows up on your timeline.');
  });

  // The browser preview acts it out: Codex needs one retry, Cursor isn't installed.
  let previewRun = 0;
  function sample(): ToolSetup[] {
    previewRun += 1;
    const ok = (tool: string): ToolSetup => ({ tool, state: 'connected', detail: null });
    const no = (tool: string): ToolSetup => ({ tool, state: 'missing', detail: null });
    return [
      ok('Claude Code'),
      previewRun > 1 ? ok('Codex') : { tool: 'Codex', state: 'failed', detail: 'hooks.json is locked' },
      ok('OpenCode'), ok('VS Code'), no('Cursor'), no('Cursor agent'), no('Antigravity'), no('Antigravity agent'), no('Gemini CLI'), no('Copilot'), no('Zed')
    ];
  }

  /** A development build has no daemon of its own to connect: read what's there instead.
   * An editor is listed only when it's on this computer, so one listed without the
   * extension is there but not connected; an agent not connected counts as not there. */
  async function fromConnections(): Promise<ToolSetup[]> {
    const list = await getConnections();
    return tools.flatMap((t) =>
      t.conn.map((id, i): ToolSetup => {
        const c = list.find((x) => x.id === id);
        const editor = id === 'vscode' || id.endsWith('_editor');
        const state = c?.connected ? 'connected' : editor && c ? 'failed' : 'missing';
        return { tool: t.parts[i], state, detail: state === 'failed' ? (c?.detail ?? null) : null };
      })
    );
  }

  async function check(): Promise<void> {
    try {
      const got = preview ? (await new Promise((r) => setTimeout(r, 900)), sample()) : ((await connectTools()) ?? (await fromConnections()));
      for (const t of tools) {
        if (got.some((r) => t.parts.includes(r.tool) && r.state === 'failed')) failedRuns[t.id] = (failedRuns[t.id] ?? 0) + 1;
      }
      results = got;
      error = null;
    } catch (e) {
      error = String(e);
    }
  }

  onMount(() => {
    let alive = true;
    let reveal: ReturnType<typeof setInterval> | undefined;
    void (async () => {
      await check();
      reveal = setInterval(() => {
        revealed += 1;
        if (revealed >= tools.length) clearInterval(reveal);
      }, 350);
      // Every 2 s, while anything is still being set up.
      while (alive && !found.every((r) => r.state !== 'checking')) {
        await new Promise((r) => setTimeout(r, 2000));
        if (alive) await check();
      }
    })();
    return () => {
      alive = false;
      clearInterval(reveal);
      clearTimeout(disarm);
    };
  });

  function hint(r: Row, s: State): string {
    if (s === 'checking') return 'Connecting…';
    if (s === 'stuck') return 'I couldn’t connect this one by myself';
    return 'Connected';
  }
</script>

<section class="su-step" aria-labelledby="tools-h">
  <header class="su-head">
    <h1 id="tools-h" class="su-title">Here’s what I found</h1>
    <p class="su-lede">Hindsight connects to your agents and editors on its own, so there’s nothing for you to install.</p>
  </header>

  <div class="su-body">
    {#if error && !results}
      <p class="st-status st-status--error" role="alert">{error}</p>
    {/if}

    {#if !results}
      <p class="looking" role="status"><span class="spinner" aria-hidden="true"></span>Looking for your tools…</p>
    {:else if found.length}
      <ul class="tools st-card st-card--rows">
        {#each found as r, i (r.id)}
          {@const s = shown(r, i)}
          <li class="tool">
            <span class="st-brand"><img src="/icons/{r.icon}" alt="" width="24" height="24" /></span>
            <div class="st-row-text">
              <span class="st-label">{r.name}</span>
              <span class="st-hint" title={s === 'stuck' && r.detail ? r.detail : undefined}>{hint(r, s)}</span>
            </div>
            <span class="mark" role="img" aria-label={s === 'done' ? 'Connected' : s === 'stuck' ? 'Not connected' : 'Connecting'}>
              {#if s === 'done'}
                <span class="tick"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20 6 9 17l-5-5" /></svg></span>
              {:else if s === 'stuck'}
                <span class="warn" aria-hidden="true">!</span>
              {:else}
                <span class="spinner" aria-hidden="true"></span>
              {/if}
            </span>
          </li>
        {/each}
      </ul>
    {/if}

    {#if missing.length}
      <div class="missing">
        <span class="st-hint">Not installed on this computer</span>
        <ul>
          {#each missing as r (r.id)}
            <li><span class="chip-logo"><img src="/icons/{r.icon}" alt="" width="14" height="14" /></span>{r.name}</li>
          {/each}
        </ul>
      </div>
    {/if}
  </div>

  <footer class="su-foot">
    <button class="btn btn--primary" class:waiting={!settled && !armed} class:skip={armed} type="button" onclick={proceed}>
      {#key armed}<span class="label">{armed ? 'Skip?' : 'Continue'}</span>{/key}
    </button>
  </footer>
</section>

<style>
  /* Looks like a disabled button, but still takes the click that arms "Skip?". */
  .btn.waiting {
    background: var(--faint);
    color: var(--muted);
  }

  .btn.skip {
    background: var(--off);
    color: #fff;
    animation: nudge 360ms var(--ease-enter);
  }

  @media (hover: hover) and (pointer: fine) {
    .btn.waiting:hover {
      background: color-mix(in srgb, var(--faint) 80%, var(--ink));
      color: var(--muted);
    }

    .btn.skip:hover {
      background: color-mix(in srgb, var(--off) 88%, #000);
      color: #fff;
    }
  }

  .label {
    animation: label-in 200ms var(--ease-enter) both;
  }

  @keyframes label-in {
    from {
      opacity: 0;
      transform: translateY(4px);
    }
  }

  @keyframes nudge {
    20% {
      transform: translateX(-4px);
    }
    45% {
      transform: translateX(4px);
    }
    70% {
      transform: translateX(-2px);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .btn.skip,
    .label {
      animation: none;
    }
  }

  .tools {
    margin: 0;
    list-style: none;
  }

  .tool {
    display: grid;
    grid-template-columns: 44px minmax(0, 1fr) 28px;
    align-items: center;
    gap: var(--s-4);
    min-height: 72px;
    padding: 14px 0;
    border-top: 1px solid var(--line);
  }

  .tool:first-child {
    border-top: 0;
  }

  .looking {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 10px;
    min-height: 72px;
    font-size: 15px;
    color: var(--muted);
  }

  .mark {
    display: grid;
    place-items: center;
    width: 28px;
    height: 28px;
  }

  .spinner {
    width: 20px;
    height: 20px;
    border-radius: 50%;
    border: 2.5px solid var(--faint);
    border-top-color: var(--accent);
    animation: spin 900ms linear infinite;
  }

  .tick {
    display: grid;
    place-items: center;
    width: 26px;
    height: 26px;
    border-radius: 50%;
    background: var(--ok);
    color: #fff;
    animation: tick-in 320ms var(--ease-enter) both;
  }

  .tick svg {
    width: 15px;
    height: 15px;
  }

  .warn {
    display: grid;
    place-items: center;
    width: 26px;
    height: 26px;
    border-radius: 50%;
    background: color-mix(in srgb, var(--off) 14%, transparent);
    color: var(--off);
    font-size: 15px;
    font-weight: 700;
    animation: tick-in 320ms var(--ease-enter) both;
  }

  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }

  @keyframes tick-in {
    from {
      opacity: 0;
      transform: scale(0.5);
    }
    60% {
      transform: scale(1.12);
    }
  }

  .missing {
    display: grid;
    justify-items: center;
    gap: var(--s-2);
    padding: 0 2px;
  }

  .missing ul {
    display: flex;
    flex-wrap: wrap;
    justify-content: center;
    gap: var(--s-2);
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .missing li {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    height: 32px;
    padding: 0 12px 0 8px;
    border-radius: 999px;
    border: 1px solid var(--line);
    font-size: 13px;
    color: var(--muted);
  }

  /* A white tile in both themes, as `.st-brand`, so the black marks still show in dark. */
  .chip-logo {
    display: grid;
    place-items: center;
    width: 20px;
    height: 20px;
    border-radius: 6px;
    background: #fff;
  }

  .chip-logo img {
    width: 14px;
    height: 14px;
    object-fit: contain;
    filter: grayscale(1);
    opacity: 0.75;
  }
</style>
