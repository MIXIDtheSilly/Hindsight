<script lang="ts" module>
  export interface SelectOption {
    value: string;
    label: string;
  }

  export interface SelectGroup {
    label: string;
    options: SelectOption[];
  }
</script>

<script lang="ts">
  import { tick } from 'svelte';

  // A dropdown for long lists (countries, time zones). It's our own list, styled like the
  // summaries picker, because a native <select> opens the system's unstyled menu. The list
  // opens in the top layer, so the setup page's clipped column can't cut it off.
  let {
    id,
    value = $bindable(),
    options,
    labelledby,
    disabled = false
  }: {
    id: string;
    value: string;
    options: (SelectOption | SelectGroup)[];
    labelledby?: string;
    disabled?: boolean;
  } = $props();

  type Row = { group: SelectGroup | null; options: { option: SelectOption; index: number }[] };

  /** Options in display order, for the keys; rows keep the groups, for drawing. */
  const flat = $derived(options.flatMap((o) => ('options' in o ? o.options : [o])));
  const rows = $derived.by<Row[]>(() => {
    let index = 0;
    const out: Row[] = [];
    for (const o of options) {
      if ('options' in o) out.push({ group: o, options: o.options.map((option) => ({ option, index: index++ })) });
      else {
        const last = out.at(-1);
        const entry = { option: o, index: index++ };
        if (last && !last.group) last.options.push(entry);
        else out.push({ group: null, options: [entry] });
      }
    }
    return out;
  });

  const shown = $derived(flat.find((o) => o.value === value)?.label ?? '');

  let open = $state(false);
  let up = $state(false);
  let active = $state(0);
  let place = $state('');
  let button = $state<HTMLButtonElement>();
  let menu = $state<HTMLElement>();
  const uid = $props.id();

  const MAX = 320;

  async function show() {
    if (disabled || open) return;
    active = Math.max(0, flat.findIndex((o) => o.value === value));
    // Drops down unless there's more room above; either way it fits in the window.
    const r = button!.getBoundingClientRect();
    const below = window.innerHeight - r.bottom - 12;
    const above = r.top - 12;
    up = below < Math.min(MAX, 240) && above > below;
    const height = Math.min(MAX, (up ? above : below) - 6);
    const edge = up ? `bottom: ${window.innerHeight - r.top + 6}px` : `top: ${r.bottom + 6}px`;
    place = `${edge}; left: ${r.left}px; width: ${r.width}px; max-height: ${height}px`;
    open = true;
    await tick();
    menu?.showPopover?.();
    menu?.focus({ preventScroll: true });
    reveal('center');
  }

  function hide(refocus = true) {
    if (!open) return;
    open = false;
    typed = '';
    if (refocus) button?.focus();
  }

  function choose(i: number) {
    hide();
    value = flat[i].value;
  }

  // Scrolls the list by hand, so that inside a region the option stays clear of the region's
  // sticky heading, and nothing but the list scrolls (a scroll elsewhere closes it).
  function reveal(block: 'center' | 'nearest' = 'nearest') {
    const el = menu?.querySelector<HTMLElement>(`#${CSS.escape(`${uid}-opt-${active}`)}`);
    if (!menu || !el) return;
    const top = el.offsetTop; // from the list's top: the list is the offset parent
    const height = el.offsetHeight;
    const cover = el.closest('.group')?.querySelector<HTMLElement>('.heading')?.offsetHeight ?? 0;
    if (block === 'center') menu.scrollTop = top - (menu.clientHeight - height) / 2;
    else if (top - cover < menu.scrollTop) menu.scrollTop = top - cover;
    else if (top + height > menu.scrollTop + menu.clientHeight) menu.scrollTop = top + height - menu.clientHeight;
  }

  function move(to: number) {
    active = Math.max(0, Math.min(flat.length - 1, to));
    reveal();
  }

  // Typing jumps to the first option that starts with what was typed, like a native select.
  let typed = '';
  let typedAt = 0;
  /** Mid-word, a space is part of what's typed ("new y"); after a pause it picks again. */
  const typing = () => typed !== '' && Date.now() - typedAt <= 700;
  function typeahead(key: string) {
    const now = Date.now();
    typed = typing() ? typed + key : key;
    typedAt = now;
    // The same letter again steps through the options that start with it.
    const same = [...typed].every((c) => c === typed[0]);
    const needle = same ? typed[0] : typed;
    const from = same || typed.length === 1 ? active + 1 : active;
    for (let k = 0; k < flat.length; k++) {
      const i = (from + k) % flat.length;
      if (flat[i].label.toLowerCase().startsWith(needle)) return move(i);
    }
  }

  const printable = (e: KeyboardEvent) => e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey;

  async function onButtonKey(e: KeyboardEvent) {
    if (['ArrowDown', 'ArrowUp', 'Enter', ' '].includes(e.key)) {
      e.preventDefault();
      await show();
    } else if (printable(e)) {
      e.preventDefault();
      await show();
      typeahead(e.key.toLowerCase());
    }
  }

  function onMenuKey(e: KeyboardEvent) {
    const page = Math.max(1, Math.floor((menu?.clientHeight ?? MAX) / 36) - 1);
    if (e.key === 'ArrowDown') move(active + 1);
    else if (e.key === 'ArrowUp') move(active - 1);
    else if (e.key === 'PageDown') move(active + page);
    else if (e.key === 'PageUp') move(active - page);
    else if (e.key === 'Home') move(0);
    else if (e.key === 'End') move(flat.length - 1);
    else if (e.key === 'Enter' || (e.key === ' ' && !typing())) choose(active);
    else if (e.key === 'Escape') hide();
    else if (e.key === 'Tab') return hide(false);
    else if (printable(e)) typeahead(e.key.toLowerCase());
    else return;
    e.preventDefault();
  }

  // A click anywhere else closes it, and so does the page moving under it.
  $effect(() => {
    if (!open) return;
    const away = (e: PointerEvent) => {
      const t = e.target as Node;
      if (!menu?.contains(t) && !button?.contains(t)) hide(false);
    };
    const scrolled = (e: Event) => {
      if (e.target !== menu) hide(false);
    };
    const resized = () => hide(false);
    document.addEventListener('pointerdown', away, true);
    document.addEventListener('scroll', scrolled, true);
    window.addEventListener('resize', resized);
    return () => {
      document.removeEventListener('pointerdown', away, true);
      document.removeEventListener('scroll', scrolled, true);
      window.removeEventListener('resize', resized);
    };
  });
</script>

<button bind:this={button} {id} type="button" class="st-input trigger" class:open data-disabled={disabled} {disabled}
  aria-haspopup="listbox" aria-expanded={open} aria-controls="{uid}-menu"
  aria-labelledby={labelledby ? `${labelledby} ${uid}-value` : undefined}
  onclick={() => (open ? hide() : show())} onkeydown={onButtonKey}>
  <span id="{uid}-value" class="value">{shown}</span>
  <svg class="st-chevron" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m6 9 6 6 6-6" /></svg>
</button>

{#if open}
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <ul bind:this={menu} id="{uid}-menu" class="st-menu list" class:up popover="manual" style={place} role="listbox" tabindex="0"
    aria-labelledby={labelledby} aria-activedescendant="{uid}-opt-{active}" onkeydown={onMenuKey}>
    {#each rows as row, r (row.group?.label ?? `ungrouped-${r}`)}
      {#snippet items()}
        {#each row.options as { option, index } (option.value)}
          <!-- svelte-ignore a11y_click_events_have_key_events -->
          <li id="{uid}-opt-{index}" role="option" class="st-option" class:active={index === active}
            aria-selected={option.value === value} onclick={() => choose(index)} onpointermove={() => (active = index)}>
            <span class="st-option-text"><span class="st-option-label">{option.label}</span></span>
            {#if option.value === value}
              <svg class="st-option-check" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20 6 9 17l-5-5" /></svg>
            {/if}
          </li>
        {/each}
      {/snippet}
      {#if row.group}
        <li role="presentation">
          <ul role="group" class="group" aria-labelledby="{uid}-group-{r}">
            <li id="{uid}-group-{r}" role="presentation" class="heading">{row.group.label}</li>
            {@render items()}
          </ul>
        </li>
      {:else}
        {@render items()}
      {/if}
    {/each}
  </ul>
{/if}

<style>
  .trigger {
    width: 100%;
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

  /* A popover: placed by hand under (or over) the button, in the window's own coordinates. */
  .list {
    position: fixed;
    inset: auto;
    margin: 0;
    overflow-y: auto;
    overscroll-behavior: contain;
    transform-origin: 0 0;
  }

  .list.up {
    transform-origin: 0 100%;
  }

  .list .st-option {
    min-height: 36px;
  }

  .group {
    margin: 0;
    padding: 0;
    list-style: none;
  }

  /* The region a time zone is in, kept in view while its zones scroll by. */
  .heading {
    position: sticky;
    top: -4px;
    z-index: 1;
    padding: 10px 10px 4px;
    background: var(--raised);
    font-size: 12px;
    font-weight: 500;
    color: var(--muted);
  }

  @media (prefers-reduced-motion: reduce) {
    .st-chevron {
      transition: none;
    }
  }
</style>
