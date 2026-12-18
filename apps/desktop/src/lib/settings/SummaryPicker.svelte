<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { getSummaryAgents, type Settings, type SummaryAgents } from '$lib/api';
  import { preview } from './account.svelte';

  // Day summaries in one dropdown: which agent writes them, or off. Only agents installed on
  // this computer are offered, plus the one picked before if it's gone since. A list of our
  // own, as a native <select> opens the system's unstyled menu.
  let {
    settings,
    disabled = false,
    labelledby,
    onchange
  }: {
    settings: Settings;
    disabled?: boolean;
    labelledby: string;
    onchange: (patch: Partial<Settings>) => void;
  } = $props();

  let list = $state<SummaryAgents | null>(null);

  onMount(() => {
    if (preview) {
      const agent = (id: string, name: string, installed: boolean) => ({ id, name, installed });
      list = {
        agents: [
          agent('claude_code', 'Claude Code', true),
          agent('codex', 'Codex', true),
          agent('cursor', 'Cursor', false),
          agent('opencode', 'OpenCode', true),
          agent('gemini', 'Gemini CLI', false)
        ],
        automatic: 'claude_code'
      };
      return;
    }
    getSummaryAgents()
      .then((l) => (list = l))
      .catch(() => (list = null));
  });

  type Choice = { value: string; label: string; hint: string | null; rule?: boolean };

  const value = $derived(settings.summaries ? (settings.summary_agent ?? 'auto') : 'off');
  const nameOf = (id: string) => list?.agents.find((a) => a.id === id)?.name ?? null;
  const automatic = $derived(list?.automatic ? nameOf(list.automatic) : null);

  const choices = $derived.by<Choice[]>(() => {
    const agents = (list?.agents ?? []).filter((a) => a.installed || a.id === settings.summary_agent);
    return [
      { value: 'auto', label: 'Automatic', hint: automatic ? `Uses ${automatic}` : 'The one you use most' },
      ...agents.map((a) => ({ value: a.id, label: a.name, hint: a.installed ? null : 'Not installed' })),
      { value: 'off', label: 'Off', hint: null, rule: true }
    ];
  });

  /** What the button says. */
  const shown = $derived.by(() => {
    if (value === 'off') return 'Off';
    if (value === 'auto') return automatic ? `Automatic (${automatic})` : 'Automatic';
    return nameOf(value) ?? 'Loading…';
  });

  let open = $state(false);
  let up = $state(false);
  let active = $state(0);
  let root = $state<HTMLElement>();
  let button = $state<HTMLButtonElement>();
  let menu = $state<HTMLElement>();
  const uid = $props.id();

  async function show() {
    if (disabled) return;
    active = Math.max(0, choices.findIndex((c) => c.value === value));
    // Drops down unless the window ends first; then it opens upward.
    const r = button!.getBoundingClientRect();
    const height = choices.length * 44 + 24;
    up = r.bottom + height > window.innerHeight - 12 && r.top > height;
    open = true;
    await tick();
    menu?.focus();
  }

  function hide(refocus = true) {
    open = false;
    if (refocus) button?.focus();
  }

  function choose(c: Choice) {
    hide();
    if (c.value === value) return;
    if (c.value === 'off') onchange({ summaries: false });
    else onchange({ summaries: true, summary_agent: c.value === 'auto' ? null : c.value });
  }

  function onButtonKey(e: KeyboardEvent) {
    if (['ArrowDown', 'ArrowUp', 'Enter', ' '].includes(e.key)) {
      e.preventDefault();
      void show();
    }
  }

  function onMenuKey(e: KeyboardEvent) {
    const last = choices.length - 1;
    if (e.key === 'ArrowDown') active = active >= last ? 0 : active + 1;
    else if (e.key === 'ArrowUp') active = active <= 0 ? last : active - 1;
    else if (e.key === 'Home') active = 0;
    else if (e.key === 'End') active = last;
    else if (e.key === 'Enter' || e.key === ' ') choose(choices[active]);
    else if (e.key === 'Escape') hide();
    else if (e.key === 'Tab') return hide(false);
    else return;
    e.preventDefault();
  }

  // A click anywhere else closes it.
  $effect(() => {
    if (!open) return;
    const away = (e: PointerEvent) => {
      if (!root?.contains(e.target as Node)) hide(false);
    };
    document.addEventListener('pointerdown', away, true);
    return () => document.removeEventListener('pointerdown', away, true);
  });
</script>

<div class="picker" bind:this={root}>
  <button bind:this={button} type="button" class="st-input trigger" class:open data-disabled={disabled} {disabled}
    aria-haspopup="listbox" aria-expanded={open} aria-controls="{uid}-menu" aria-labelledby="{labelledby} {uid}-value"
    onclick={() => (open ? hide() : show())} onkeydown={onButtonKey}>
    <span id="{uid}-value" class="value">{shown}</span>
    <svg class="st-chevron" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m6 9 6 6 6-6" /></svg>
  </button>

  {#if open}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <ul bind:this={menu} id="{uid}-menu" class="st-menu menu" class:up role="listbox" tabindex="0" aria-labelledby={labelledby}
      aria-activedescendant="{uid}-opt-{active}" onkeydown={onMenuKey}>
      {#each choices as c, i (c.value)}
        {#if c.rule}<li class="st-menu-rule" role="presentation"></li>{/if}
        <!-- svelte-ignore a11y_click_events_have_key_events -->
        <li id="{uid}-opt-{i}" role="option" class="st-option" class:active={i === active} aria-selected={c.value === value}
          onclick={() => choose(c)} onpointermove={() => (active = i)}>
          <span class="st-option-text">
            <span class="st-option-label">{c.label}</span>
            {#if c.hint}<span class="st-option-hint">{c.hint}</span>{/if}
          </span>
          {#if c.value === value}
            <svg class="st-option-check" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20 6 9 17l-5-5" /></svg>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
</div>

<style>
  .picker {
    position: relative;
  }

  .trigger {
    width: auto;
    min-width: 200px;
    max-width: 280px;
    height: 40px;
    min-height: 40px;
    gap: 8px;
    font: inherit;
    font-size: 15px;
    text-align: left;
    cursor: pointer;
  }

  .trigger:disabled {
    cursor: default;
  }

  .trigger:focus-visible {
    outline: 0;
  }

  .trigger.open {
    border-color: var(--accent);
    box-shadow: 0 0 0 3px var(--accent-tint);
  }

  .value {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }

  .st-chevron {
    transition: transform 160ms var(--ease);
  }

  .trigger.open .st-chevron {
    transform: rotate(180deg);
  }

  .menu {
    position: absolute;
    top: calc(100% + 6px);
    right: 0;
    z-index: 50;
    min-width: 100%;
    transform-origin: 100% 0;
  }

  .menu.up {
    top: auto;
    bottom: calc(100% + 6px);
    transform-origin: 100% 100%;
  }

  @media (prefers-reduced-motion: reduce) {
    .st-chevron {
      transition: none;
    }
  }
</style>
