<script lang="ts">
  import { page } from '$app/state';
  import { formatDuration, localDate } from '$lib/api';
  import { dashboard, historyMessage } from '$lib/live.svelte';
  import { addDays, compactNumber, dollars, lastActive, pct, ratio, sumMaps, type ProjectDayRow } from '$lib/dashboard';
  import * as mock from '$lib/mock';
  import ActivityCalendar from '$lib/components/ActivityCalendar.svelte';
  import EffortColumns from '$lib/components/EffortColumns.svelte';
  import ProjectLog from '$lib/components/ProjectLog.svelte';
  import Ranks from '$lib/components/Ranks.svelte';

  // One project: its effort over a range, what happened in it, how the agent work landed.
  const name = $derived(page.url.searchParams.get('name') ?? '');
  const d = $derived(dashboard());
  const p = $derived(d && name ? d.project(name) : null);

  let range = $state<mock.Range>('30d');
  const span = $derived(mock.ranges.find((r) => r.id === range)?.days ?? null);
  const rangeLabel = $derived(mock.ranges.find((r) => r.id === range)?.label.toLowerCase() ?? '');

  const sum = (rows: ProjectDayRow[], f: (r: ProjectDayRow) => number) => rows.reduce((t, r) => t + f(r), 0);

  const v = $derived.by(() => {
    if (!p || !d) return null;
    const firstWork = p.days.findIndex((r) => r.hand + r.ai > 0);
    // "All time" starts at the project's first counted day, not when tracking began.
    const slice = span ? p.days.slice(-span) : p.days.slice(Math.max(0, firstWork));
    const hand = sum(slice, (r) => r.hand);
    const ai = sum(slice, (r) => r.ai);
    const own = sum(slice, (r) => r.own_lines);
    const cost = sum(slice, (r) => r.cost_usd ?? 0);
    const allCost = sum(slice, (r) => r.dayCost);
    const agent = sum(slice, (r) => r.agent_lines);
    // Kept code is judged a week after it was written, as on Home.
    const keptRows = span
      ? p.days.filter((r) => r.date >= addDays(d.end, -span - 6) && r.date <= addDays(d.end, -7))
      : p.days;
    return {
      since: firstWork >= 0 ? p.days[firstWork].date : null,
      activity: slice.map((r) => ({ date: r.date, hand: r.hand, ai: r.ai, away: r.away })),
      hand,
      ai,
      away: sum(slice, (r) => r.away),
      counted: hand + ai,
      activeDays: slice.filter((r) => r.hand + r.ai > 0).length,
      days: slice.length,
      prompts: sum(slice, (r) => r.prompts),
      commits: sum(slice, (r) => r.commits),
      reprompts: ratio(sum(slice, (r) => r.reprompts), sum(slice, (r) => r.tasks)),
      rework: sum(slice, (r) => r.rework_rounds),
      checkins: sum(slice, (r) => r.checkins),
      kept: pct(sum(keptRows, (r) => r.ai_lines_kept), sum(keptRows, (r) => r.ai_lines_checked)),
      own,
      agent,
      ownPct: pct(own, own + agent),
      tokens: {
        total: sum(slice, (r) => (r.tokens ? r.tokens.input + r.tokens.output + r.tokens.cache_read + r.tokens.cache_write : 0))
      },
      cost,
      // The plan spread over the range's days (as on Home), times this project's share of
      // what every project's tokens cost in it.
      paid:
        d.planMonthlyUsd === null || allCost <= 0
          ? null
          : ((d.planMonthlyUsd * slice.length) / 30.4) * (cost / allCost),
      languages: sumMaps(slice.map((r) => r.languages)).slice(0, 6),
      tools: sumMaps(slice.map((r) => r.tools)).slice(0, 6)
    };
  });

  const handPct = $derived(v && v.counted ? Math.round((v.hand / v.counted) * 100) : 0);
  const fromDate = $derived(v && span ? (v.activity[0]?.date ?? null) : null);
  const allTime = $derived(p ? p.days.map((r) => ({ date: r.date, hand: r.hand, ai: r.ai, away: r.away })) : []);
  const longDate = (iso: string) => localDate(iso).toLocaleDateString('en-GB', { day: 'numeric', month: 'long' });
  const stack = $derived.by(() => {
    if (!p) return '';
    const all = sumMaps(p.days.map((r) => r.languages)).slice(0, 2).map((s) => s.name);
    const tool = sumMaps(p.days.map((r) => r.tools))[0]?.name;
    return [...all, ...(tool ? [tool] : [])].join(' · ');
  });
  const lines = (n: number) => `${n.toLocaleString('en-GB')} line${n === 1 ? '' : 's'}`;
</script>

<svelte:head><title>{name || 'Project'} · Hindsight</title></svelte:head>

<header class="page-head">
  <div class="title-col">
    <a class="back" href="/projects">
      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M13 8H3M7 4 3 8l4 4" /></svg>
      Projects
    </a>
    <h1 class="page-title">{name || 'No project chosen'}</h1>
    {#if p && v}
      <p class="meta">
        {#if stack}<span class="mono">{stack}</span>{/if}
        <span>{v.since ? `Since ${longDate(v.since)}` : 'Nothing counted yet'} · last active {lastActive(p.lastTs).toLowerCase()}</span>
      </p>
    {/if}
  </div>
  {#if p}
    <div class="page-actions">
      <div class="segmented" role="group" aria-label="Date range">
        {#each mock.ranges as r (r.id)}
          <button type="button" aria-pressed={range === r.id} onclick={() => (range = r.id)}>{r.label}</button>
        {/each}
      </div>
    </div>
  {/if}
</header>

{#if !d}
  <p class="not-yet">{historyMessage()}</p>
{:else if !p || !v}
  <section class="card missing" aria-labelledby="missing-title">
    <h2 id="missing-title" class="card-title card-title--sm">
      {name ? `Nothing recorded for ${name}` : 'Pick a project to see its history'}
    </h2>
    <p class="card-sub">Projects get a page once time counts in them. Every project with counted time is on the Projects page.</p>
    <a class="btn" href="/projects">See all projects</a>
  </section>
{:else}
  <section class="hero" aria-labelledby="hero-title">
    <div class="total">
      <span class="hero-label" id="hero-title">
        Effort, {rangeLabel}
        {#if d.source === 'local'}<span class="sample sample--field" title="The server couldn’t be reached, so this computer counted it">This computer</span>{/if}
      </span>
      <span class="hero-value">{formatDuration(v.counted)}</span>
      <span class="split hero-split" role="img" aria-label="{handPct}% hands-on, {100 - handPct}% watching">
        {#if v.counted}
          <span class="hand" style:flex-grow={v.hand}></span>
          <span class="ai" style:flex-grow={v.ai}></span>
        {:else}
          <span class="none"></span>
        {/if}
      </span>
      <span class="hero-key">
        <span><i class="k-hand"></i>{handPct}% hands-on</span>
        <span><i class="k-ai"></i>{v.counted ? 100 - handPct : 0}% watching</span>
        {#if v.away}<span><i class="k-away hatched"></i>{formatDuration(v.away)} unattended</span>{/if}
      </span>
    </div>

    {#key range}
      <EffortColumns days={v.activity} />
    {/key}

    <dl class="facts">
      <div>
        <dt>Active days</dt>
        <dd class="fact mono">{v.activeDays}<span class="of">of {v.days}</span></dd>
      </div>
      <div>
        <dt>Prompts</dt>
        <dd class="fact mono">{v.prompts.toLocaleString('en-GB')}</dd>
      </div>
      <div>
        <dt>Commits</dt>
        <dd class="fact mono">{v.commits.toLocaleString('en-GB')}</dd>
      </div>
      <div>
        <dt>Average active day</dt>
        <dd class="fact mono">{formatDuration(v.activeDays ? v.counted / v.activeDays : 0)}</dd>
      </div>
    </dl>
  </section>

  <div class="duo">
    <section class="card log-card" aria-labelledby="log-title">
      <ProjectLog log={p.log} today={d.end}>
        {#snippet head()}
          <div>
            <h2 id="log-title" class="card-title">Recent work</h2>
            <span class="card-sub">Sessions, commits and check-ins, day by day</span>
          </div>
        {/snippet}
      </ProjectLog>
    </section>

    <section class="card steer-card" aria-labelledby="steer-title">
      <div class="card-head">
        <div>
          <h2 id="steer-title" class="card-title card-title--sm">How you steer it</h2>
          <span class="card-sub">The agent’s work on {p.name}, {rangeLabel}</span>
        </div>
      </div>
      <div class="steer">
        <div>
          <span class="steer-value">{v.reprompts === null ? '–' : v.reprompts.toFixed(1)}</span>
          <span class="steer-label">reprompts per session</span>
          <span class="steer-note">prompts after the first</span>
        </div>
        <div>
          <span class="steer-value">{v.rework}</span>
          <span class="steer-label">rework rounds</span>
          <span class="steer-note">times you sent a file back</span>
        </div>
        <div>
          <span class="steer-value">{v.kept === null ? '–' : `${v.kept}%`}</span>
          <span class="steer-label">AI code kept</span>
          <span class="steer-note">{v.kept === null ? 'checked a week after it’s written' : 'still there a week later'}</span>
        </div>
        <div>
          <span class="steer-value">{v.checkins}</span>
          <span class="steer-label">check-ins</span>
          <span class="steer-note">answered for Byte</span>
        </div>
      </div>

      <div class="authors">
        <div class="authors-head">
          <h3>Who wrote the code</h3>
          <span class="mono">{v.ownPct === null ? '–' : `${v.ownPct}% yours`}</span>
        </div>
        {#if v.own + v.agent > 0}
          <span class="split authors-split" role="img" aria-label="{lines(v.own)} by you, {lines(v.agent)} by the agent">
            {#if v.own}<span class="hand" style:flex-grow={v.own}></span>{/if}
            {#if v.agent}<span class="ai" style:flex-grow={v.agent}></span>{/if}
          </span>
          <dl class="authors-key">
            <div><dt><i class="k-hand"></i>You</dt><dd class="mono">{lines(v.own)}</dd></div>
            <div><dt><i class="k-ai"></i>The agent</dt><dd class="mono">{lines(v.agent)}</dd></div>
          </dl>
        {:else}
          <p class="card-sub">Counted from the lines your commits add, once you commit here.</p>
        {/if}
      </div>
    </section>
  </div>

  <div class="trio">
    <section class="card" aria-labelledby="lang-title">
      <div class="card-head">
        <h2 id="lang-title" class="card-title card-title--sm">Languages</h2>
      </div>
      <Ranks rows={v.languages} total={v.counted} none="Languages come from the files edited while time counts." />
    </section>
    <section class="card" aria-labelledby="tools-title">
      <div class="card-head">
        <h2 id="tools-title" class="card-title card-title--sm">Tools</h2>
      </div>
      <Ranks rows={v.tools} total={v.counted} none="Nothing counted in this range." />
    </section>
    <section class="card tokens-card" aria-labelledby="tokens-title">
      <div class="card-head">
        <div>
          <h2 id="tokens-title" class="card-title card-title--sm">Tokens and cost</h2>
          <span class="card-sub">Your agents, at API prices</span>
        </div>
      </div>
      {#if v.tokens.total === 0}
        <p class="card-sub">No agent tokens recorded on {p.name} in this range.</p>
      {:else}
        <div class="spend">
          <span class="steer-value">{dollars(v.cost)}</span>
          <span class="steer-label">for {compactNumber(v.tokens.total)} tokens</span>
        </div>
        <dl class="kv money">
          <div><dt>Per active day</dt><dd class="mono">{dollars(v.activeDays ? v.cost / v.activeDays : 0)}</dd></div>
          <div class="paid" title="Your plan over this range, by {p.name}’s share of what every project’s tokens cost">
            <dt>What you paid</dt>
            <dd class="mono">{#if v.paid !== null}{dollars(v.paid)}{:else}<a href="/settings">Set your plan</a>{/if}</dd>
          </div>
        </dl>
      {/if}
    </section>
  </div>

  <section class="card" aria-labelledby="cal-title">
    <div class="card-head">
      <div>
        <h2 id="cal-title" class="card-title">Every day on {p.name}</h2>
        <span class="card-sub">Since you started tracking. The selected range stays bright.</span>
      </div>
    </div>
    <ActivityCalendar days={allTime} from={fromDate} />
  </section>
{/if}

<style>
  /* ---- header ---- */

  .title-col {
    min-width: 0;
  }

  .back {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-height: 32px;
    margin: -6px 0 4px;
    font-family: var(--mono);
    font-size: 13px;
    color: var(--muted);
    text-decoration: none;
    transition: color var(--m-out) var(--ease);
  }

  .back svg {
    width: 14px;
    height: 14px;
    transition: transform var(--m-out) var(--ease);
  }

  @media (hover: hover) and (pointer: fine) {
    .back:hover {
      color: var(--ink);
      transition-duration: var(--m-in);
    }

    .back:hover svg {
      transform: translateX(-3px);
      transition-duration: var(--m-in);
    }
  }

  .page-title {
    overflow-wrap: anywhere;
  }

  .meta {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 14px;
    margin-top: 10px;
    font-size: 14px;
    color: var(--muted);
  }

  .meta .mono {
    font-size: 13px;
    color: var(--ink);
  }

  .missing {
    align-items: flex-start;
  }

  /* ---- the dark panel ---- */

  .hero {
    display: grid;
    grid-template-columns: minmax(240px, 0.8fr) minmax(0, 1.6fr);
    grid-template-areas:
      'total chart'
      'facts facts';
    gap: 32px 48px;
    padding: 32px;
    border-radius: var(--r-card);
    background: var(--field);
    color: var(--field-ink);
  }

  .hero :global(.chart) {
    grid-area: chart;
  }

  .total {
    grid-area: total;
    display: flex;
    flex-direction: column;
    justify-content: flex-end;
    gap: 10px;
    min-width: 0;
  }

  .hero-label {
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 14px;
    color: var(--field-muted);
  }

  .sample--field {
    background: var(--field-line);
    color: var(--field-muted);
  }

  .hero-value {
    font-size: clamp(48px, 6vw, 76px);
    line-height: 1;
    font-weight: 500;
    letter-spacing: -0.05em;
    font-variant-numeric: tabular-nums;
  }

  .hero-split {
    height: 10px;
    margin-top: 10px;
  }

  .hero-split > span {
    border-radius: 3px;
  }

  .hero .split .hand,
  .hero .k-hand {
    background: var(--field-ink);
  }

  .hero-split .none {
    flex: 1;
    background: var(--field-line);
  }

  .hero-key {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 18px;
    font-size: 13px;
    color: var(--field-muted);
  }

  .hero-key span {
    display: flex;
    align-items: center;
    gap: 7px;
  }

  .hero-key i,
  .authors-key i {
    width: 10px;
    height: 10px;
    border-radius: 3px;
  }

  .hero .k-away {
    --hatch: rgb(255 255 255 / 0.35);
    box-shadow: inset 0 0 0 1px var(--field-line);
  }

  .facts {
    grid-area: facts;
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    margin: 0;
    border-top: 1px solid var(--field-line);
  }

  .facts > div {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
    padding: 20px 20px 0 0;
  }

  .facts > div + div {
    padding-left: 20px;
    border-left: 1px solid var(--field-line);
  }

  .facts dt {
    font-size: 13px;
    color: var(--field-muted);
  }

  .facts dd {
    margin: 0;
  }

  .fact {
    font-size: 26px;
    font-weight: 500;
    letter-spacing: -0.03em;
    white-space: nowrap;
  }

  .of {
    margin-left: 6px;
    font-size: 14px;
    letter-spacing: 0;
    color: var(--field-muted);
  }

  /* ---- rows ---- */

  .duo {
    display: grid;
    grid-template-columns: minmax(0, 1.4fr) minmax(0, 1fr);
    gap: var(--s-4);
    /* The log card takes the steering card's height and scrolls inside it. */
    align-items: stretch;
  }

  .trio {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: var(--s-4);
  }

  /* ---- tokens ---- */

  .spend {
    display: flex;
    align-items: baseline;
    gap: 10px;
  }

  .money dt {
    color: var(--ink);
  }

  .money .paid dt {
    font-weight: 600;
  }

  .money .paid dd {
    color: var(--accent);
    font-weight: 500;
  }

  .k-hand {
    background: var(--ink);
  }

  .k-ai {
    background: var(--accent);
  }

  /* ---- steering ---- */

  .steer {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 20px 16px;
  }

  .steer > div {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .steer-value {
    font-size: 32px;
    line-height: 1.1;
    font-weight: 500;
    letter-spacing: -0.04em;
    font-variant-numeric: tabular-nums;
  }

  .steer-label {
    font-size: 14px;
    font-weight: 500;
  }

  .steer-note {
    font-size: 12px;
    color: var(--muted);
  }

  .authors {
    display: flex;
    flex-direction: column;
    gap: 12px;
    margin-top: 4px;
    padding-top: 16px;
    border-top: 1px solid var(--line);
  }

  .authors-head {
    display: flex;
    justify-content: space-between;
    align-items: baseline;
    gap: 12px;
  }

  .authors-head h3 {
    font-size: 14px;
    font-weight: 600;
  }

  .authors-head .mono {
    font-size: 13px;
  }

  .authors-split {
    height: 10px;
  }

  .authors-key {
    display: flex;
    flex-direction: column;
    margin: 0;
  }

  .authors-key > div {
    display: flex;
    justify-content: space-between;
    gap: 12px;
    padding: 6px 0;
    font-size: 14px;
  }

  .authors-key dt {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .authors-key dd {
    margin: 0;
    color: var(--muted);
    font-size: 13px;
  }

  /* ---- narrow windows ---- */

  @media (max-width: 1080px) {
    .hero {
      grid-template-columns: minmax(0, 1fr);
      grid-template-areas:
        'total'
        'chart'
        'facts';
      gap: 28px;
    }

    .duo {
      grid-template-columns: minmax(0, 1fr);
    }

    .trio {
      grid-template-columns: repeat(2, minmax(0, 1fr));
    }

    .tokens-card {
      grid-column: 1 / -1;
    }

    /* Stacked: the numbers come first, the log gets a window of its own. */
    .steer-card {
      order: -1;
    }

    .log-card {
      height: 480px;
    }
  }

  @media (max-width: 760px) {
    .trio {
      grid-template-columns: minmax(0, 1fr);
    }

    .facts {
      grid-template-columns: repeat(2, minmax(0, 1fr));
    }

    .facts > div:nth-child(3) {
      padding-left: 0;
      border-left: 0;
    }
  }

  @media (max-width: 640px) {
    .page-title {
      font-size: 34px;
    }

    .hero {
      padding: 24px 20px;
    }

    .card {
      padding: 20px;
    }

    .steer-value {
      font-size: 26px;
    }
  }
</style>
