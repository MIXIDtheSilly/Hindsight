<script lang="ts">
  import { onMount } from 'svelte';
  import {
    byteDismiss,
    byteSkip,
    byteSubmit,
    getBytePrompt,
    inTauri,
    onBytePrompt,
    type BytePrompt
  } from '$lib/api';

  // Demo prompts so the UI can be checked in a plain browser tab (`npm run dev`):
  // /byte, /byte?mode=note, /byte?mode=info, /byte?mode=error
  const demos: Record<string, BytePrompt> = {
    question: {
      mode: 'question',
      id: null,
      text: 'What is the agent working on right now?',
      mood: 'nerd',
      project: 'hindsight'
    },
    note: { mode: 'note', id: null, text: 'What do you want to note?', mood: 'wave', project: null },
    info: { mode: 'info', id: null, text: 'Snapshot saved.', mood: 'happy', project: null },
    error: {
      mode: 'info',
      id: null,
      text: 'Could not save that: cannot reach the Hindsight daemon',
      mood: 'dumb',
      project: null
    }
  };

  let prompt = $state<BytePrompt | null>(null);
  let shown = $state(0); // bumps on every new prompt so the entrance plays again
  let answer = $state('');
  let busy = $state(false);
  let field = $state<HTMLInputElement>();
  let dismissTimer: ReturnType<typeof setTimeout> | undefined;
  /** When the current prompt appeared (`performance.now()`). */
  let shownAt = 0;
  /**
   * Enter does nothing this soon after a prompt appears. A question waits until you pause
   * typing before it takes the keyboard, but if you pick up again right then (say a short
   * command and Enter), that Enter must not send the command as your answer.
   */
  const ENTER_GRACE_MS = 1000;

  const sendLabel = $derived(prompt?.mode === 'note' ? 'Save note' : 'Send note');
  const skipLabel = $derived(prompt?.mode === 'note' ? 'Cancel' : 'Skip');

  function show(p: BytePrompt) {
    clearTimeout(dismissTimer);
    prompt = p;
    shown += 1;
    shownAt = performance.now();
    answer = '';
    busy = false;
    if (p.mode === 'info') {
      // Errors stay a little longer: they're worth reading.
      dismissTimer = setTimeout(() => void dismiss(), p.mood === 'dumb' ? 6000 : 2500);
    } else {
      queueMicrotask(() => field?.focus());
    }
  }

  /** After a command, show whatever Rust says is current (e.g. an error notice), else clear. */
  async function settle() {
    const next = inTauri() ? await getBytePrompt().catch(() => null) : null;
    if (next) show(next);
    else prompt = null;
  }

  async function send() {
    const text = answer.trim();
    if (!text || busy) return;
    busy = true;
    try {
      if (inTauri()) await byteSubmit(text);
    } finally {
      await settle();
    }
  }

  async function skip() {
    if (busy) return;
    busy = true;
    try {
      if (inTauri()) await byteSkip();
    } finally {
      await settle();
    }
  }

  async function dismiss() {
    clearTimeout(dismissTimer);
    if (inTauri()) await byteDismiss();
    prompt = null;
  }

  function onKey(e: KeyboardEvent) {
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      if (performance.now() - shownAt < ENTER_GRACE_MS) return;
      void send();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      void (prompt?.mode === 'info' ? dismiss() : skip());
    }
  }

  onMount(() => {
    // The window is transparent; the page must not paint a background of its own.
    document.documentElement.style.background = 'transparent';
    document.body.style.background = 'transparent';

    let unlisten: (() => void) | undefined;
    if (inTauri()) {
      void getBytePrompt().then((p) => p && show(p));
      void onBytePrompt(show).then((u) => (unlisten = u));
    } else {
      const mode = new URLSearchParams(location.search).get('mode') ?? 'question';
      show(demos[mode] ?? demos.question);
      if (prompt?.mode === 'info') clearTimeout(dismissTimer); // keep demos on screen
    }
    return () => {
      unlisten?.();
      clearTimeout(dismissTimer);
    };
  });
</script>

<svelte:window onkeydown={(e) => prompt?.mode === 'info' && e.key === 'Escape' && dismiss()} />

<main>
  {#if prompt}
    {#key shown}
      <div class="scene" class:scene--info={prompt.mode === 'info'}>
        <img
          class="byte"
          src={`/byte/byte-${prompt.mood}.png`}
          alt=""
          width="84"
          height="80"
          draggable="false"
          data-tauri-drag-region
        />

        <section class="bubble" aria-live="polite" aria-labelledby="byte-text">
          {#if prompt.mode === 'info'}
            <button class="icon-btn close" type="button" onclick={dismiss} aria-label="Close">
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true"><path d="M4 4l8 8M12 4l-8 8" /></svg>
            </button>
          {:else}
            <div class="head" data-tauri-drag-region>
              <span class="label" data-tauri-drag-region>
                <b data-tauri-drag-region>{prompt.mode === 'note' ? 'Note' : 'Byte'}</b>
                {#if prompt.mode === 'question'}<span class="mono" data-tauri-drag-region>{prompt.project ?? 'agent running'}</span>{/if}
              </span>
              <button class="skip" type="button" onclick={skip} disabled={busy}>{skipLabel}</button>
            </div>
          {/if}

          <p id="byte-text" class="text" data-tauri-drag-region>{prompt.text}</p>

          {#if prompt.mode !== 'info'}
            <div class="entry">
              <input
                bind:this={field}
                bind:value={answer}
                onkeydown={onKey}
                type="text"
                placeholder={prompt.mode === 'note' ? 'Write it down' : 'In a sentence'}
                aria-labelledby="byte-text"
                disabled={busy}
              />
              <button class="btn btn--primary" type="button" onclick={send} disabled={busy || !answer.trim()}>
                {sendLabel}
              </button>
            </div>
          {/if}
        </section>
      </div>
    {/key}
  {/if}
</main>

<style>
  main {
    height: 100vh;
    overflow: hidden;
    padding: 12px;
    display: flex;
    flex-direction: column;
    justify-content: flex-end; /* the window sits in the screen corner: hug its bottom edge */
  }

  .scene {
    display: grid;
    grid-template-columns: 84px minmax(0, 1fr);
    align-items: end;
    column-gap: 6px;
  }

  /* ---- Byte ---- */

  .byte {
    width: 84px;
    height: auto;
    margin-bottom: -4px;
    cursor: grab;
    user-select: none;
    transform-origin: 50% 100%;
    animation: hop 420ms var(--ease-enter) both;
  }



  /* ---- the speech bubble ---- */

  .bubble {
    position: relative;
    margin-bottom: 22px;
    padding: 16px 20px 20px;
    background: var(--bg);
    border: 1px solid var(--line);
    border-radius: var(--r-card);
    box-shadow: var(--shadow-pop);
    display: flex;
    flex-direction: column;
    gap: 10px;
    transform-origin: 0% 100%;
    animation: pop 260ms 70ms var(--ease-enter) both;
  }

  /* The tail points down-left at Byte. */
  .bubble::after {
    content: '';
    position: absolute;
    left: -7px;
    bottom: 18px;
    width: 14px;
    height: 14px;
    background: var(--bg);
    border-left: 1px solid var(--line);
    border-bottom: 1px solid var(--line);
    border-bottom-left-radius: 3px;
    transform: rotate(45deg);
  }

  .head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    cursor: grab;
    user-select: none;
  }

  .label {
    display: flex;
    align-items: baseline;
    gap: 8px;
    min-width: 0;
    font-size: 14px;
  }

  .label b {
    font-weight: 600;
  }

  .label .mono {
    font-size: 12px;
    color: var(--muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .skip {
    padding: 4px 0;
    border: 0;
    background: none;
    font-size: 14px;
    color: var(--accent);
    text-decoration: underline;
    text-underline-offset: 3px;
  }

  @media (hover: hover) and (pointer: fine) {
    .skip:hover {
      color: var(--accent-hover);
    }
  }

  .close {
    position: absolute;
    top: 10px;
    right: 10px;
    width: 28px;
    height: 28px;
  }

  .scene--info .bubble {
    padding: 16px 44px 16px 20px;
  }

  .text {
    font-size: 17px;
    font-weight: 500;
    line-height: 1.4;
    letter-spacing: -0.01em;
    text-wrap: pretty;
    cursor: grab;
    user-select: none;
  }

  .scene--info .text {
    font-size: 15px;
  }

  .entry {
    display: flex;
    gap: 10px;
    margin-top: 4px;
  }

  input {
    flex: 1;
    min-width: 0;
    height: 44px;
    padding: 0 14px;
    font-size: 15px;
    border: 1px solid var(--line-strong);
    border-radius: var(--r-control);
    background: var(--bg);
    transition:
      border-color 140ms var(--ease),
      box-shadow 140ms var(--ease);
  }

  input::placeholder {
    color: var(--muted);
    opacity: 1;
  }

  input:focus {
    outline: none;
    border-color: var(--accent);
    box-shadow: 0 0 0 3px var(--accent-tint);
  }

  .entry .btn {
    padding: 0 16px;
  }

  @keyframes hop {
    from {
      opacity: 0;
      transform: translateY(18px) scale(0.96);
    }
  }

  @keyframes pop {
    from {
      opacity: 0;
      transform: translateY(6px) scale(0.96);
    }
  }
</style>
