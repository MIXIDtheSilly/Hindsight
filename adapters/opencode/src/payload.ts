// Turns OpenCode events into the JSON `hindsight-daemon emit --source opencode` reads.
//
// Privacy: the daemon turns what is sent here into lengths, counts and keyed hashes and
// stores nothing else. This file narrows it further: the text of a prompt is sent (the
// daemon needs it to count and hash it), but shell commands, file reads and tool output are
// never sent, and file contents only for the three tools that write files. Nothing here is
// logged or written to disk.

export interface Usage {
  model?: string;
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
}

export interface Payload {
  hook_event_name: "UserPromptSubmit" | "AgentRunStart" | "PostToolUse" | "Stop";
  session_id: string;
  cwd?: string;
  prompt?: string;
  tool_name?: string;
  tool_input?: Record<string, unknown>;
  duration_ms?: number;
  agent_usage?: Usage;
}

/** The part of an OpenCode event this file reads. Real events fit it. */
export interface LooseEvent {
  type: string;
  location?: { directory?: string };
  data?: unknown;
}

export const EVENT_TYPES = [
  "session.inbox.enqueued",
  "session.inbox.delivered",
  "session.inbox.cancelled",
  "session.execution.started",
  "session.execution.succeeded",
  "session.execution.failed",
  "session.execution.interrupted",
  "session.step.started",
  "session.step.ended",
] as const;

/**
 * The tool inputs the daemon counts lines in and hashes the path of. These are OpenCode 2's
 * own field names (`packages/core/src/tool/plugin/{edit,write,patch}.ts`); it has no
 * multi-edit tool.
 */
const FILE_TOOLS: Record<string, readonly string[]> = {
  edit: ["path", "oldString", "newString"],
  write: ["path", "content"],
  patch: ["patchText"],
};

const MAX_TRACKED = 500;
/** Payloads kept per session while its location is unknown; the oldest go first. */
const MAX_WAITING = 50;
/** Prompts kept per session between being enqueued and delivered. */
const MAX_PENDING = 20;
/** How long a tool call waits for its run's start to be sent before it is sent anyway. */
export const TOOL_HOLD_MS = 2_000;

type Obj = Record<string, unknown>;

const obj = (v: unknown): Obj | undefined =>
  typeof v === "object" && v !== null ? (v as Obj) : undefined;

const num = (v: unknown): number =>
  typeof v === "number" && Number.isFinite(v) && v > 0 ? Math.floor(v) : 0;

/** Insert into a map, dropping the oldest entry beyond `MAX_TRACKED`. */
function remember<K, V>(map: Map<K, V>, key: K, value: V): void {
  map.delete(key);
  map.set(key, value);
  if (map.size > MAX_TRACKED) {
    const oldest = map.keys().next();
    if (!oldest.done) map.delete(oldest.value);
  }
}

/** Append to a bounded list, dropping the oldest items beyond `max`. */
function pushBounded<T>(list: T[], items: T[], max: number): void {
  list.push(...items);
  if (list.length > max) list.splice(0, list.length - max);
}

const emptyUsage = (): Usage => ({ input: 0, output: 0, cache_read: 0, cache_write: 0 });

export interface ToolCall {
  tool: string;
  sessionID: string;
  id: string;
  input: unknown;
  failed: boolean;
}

interface Session {
  usage: Usage;
  /** User prompts enqueued but not delivered yet, by inbox id. Memory only. */
  pending: Map<string, string>;
  /** Whether the daemon has been told a run (or a prompt's part of one) began. */
  open: boolean;
  /** `execution.started` arrived while a prompt was pending: that prompt starts the run. */
  awaitingPrompt: boolean;
  /** Tool calls that finished before their run's start was sent, with when they finished. */
  heldTools: { at: number; payload: Payload }[];
}

/**
 * Follows OpenCode's sessions and says what to tell Hindsight about each event: a prompt
 * and the run it starts, runs nobody prompted, tool calls, and a run's end with its tokens.
 *
 * A prompt counts from when OpenCode delivers it to the agent, not when you send it: a
 * prompt sent mid-run waits for a step boundary (`steer`) or for the work in hand to finish
 * (`queue`), and one execution can take several prompts in turn. A run that starts with no
 * prompt waiting (a finished background task) is a bare run start.
 *
 * OpenCode starts one plugin instance per location (a desktop window's home folder, each
 * project), and every instance's event stream carries every location's events. Tool hooks
 * only run in the session's own location, so an instance keeps the events of its location
 * and leaves the rest to theirs; otherwise each prompt and run is counted once per location.
 * Prompts and steps name the session's location, but a run's start and end don't, so until
 * an event or a tool call places the session its payloads wait.
 */
export class Tracker {
  private readonly sessions = new Map<string, Session>();
  private readonly toolStarts = new Map<string, number>();
  /** Whether each session is in this instance's location, once an event has said. */
  private readonly mine = new Map<string, boolean>();
  /** Payloads of sessions whose location isn't known yet. */
  private readonly waiting = new Map<string, Payload[]>();

  private readonly directory: string;
  private readonly clock: () => number;

  constructor(directory: string, clock: () => number = Date.now) {
    this.directory = directory;
    this.clock = clock;
  }

  event(e: LooseEvent): Payload[] {
    const session = obj(e.data)?.sessionID;
    if (typeof session !== "string") return [];
    const where = e.location?.directory;
    const earlier = where !== undefined ? this.place(session, where === this.directory) : [];
    if (this.mine.get(session) === false) return [];
    return [...earlier, ...this.release(session, this.handle(e, session))];
  }

  toolStarted(callID: string): void {
    remember(this.toolStarts, callID, this.clock());
  }

  /** A finished tool call: sent after its run's start, or held until that start is sent. */
  toolFinished(call: ToolCall): Payload[] {
    const started = this.toolStarts.get(call.id);
    this.toolStarts.delete(call.id);
    const payload: Payload = {
      hook_event_name: "PostToolUse",
      session_id: call.sessionID,
      cwd: this.directory,
      tool_name: call.tool,
    };
    if (started !== undefined) payload.duration_ms = Math.max(0, this.clock() - started);
    // A failed edit wrote nothing, so there are no lines to count.
    const keep = call.failed ? undefined : FILE_TOOLS[call.tool];
    const input = obj(call.input);
    if (keep && input) {
      const picked: Obj = {};
      for (const k of keep) if (typeof input[k] === "string") picked[k] = input[k];
      payload.tool_input = picked;
    }
    // Tool hooks only run in the session's own location: this call places the session.
    const out = this.place(call.sessionID, true);
    const s = this.state(call.sessionID);
    if (s.open) out.push(payload);
    else pushBounded(s.heldTools, [{ at: this.clock(), payload }], MAX_WAITING);
    return out;
  }

  /**
   * Held tool calls whose run start never came in time (or all of them, when the plugin
   * unloads): send them rather than lose them.
   */
  overdue(all = false): Payload[] {
    const now = this.clock();
    const out: Payload[] = [];
    for (const s of this.sessions.values()) {
      while (s.heldTools.length > 0 && (all || now - s.heldTools[0].at >= TOOL_HOLD_MS)) {
        out.push(s.heldTools.shift()!.payload);
      }
    }
    return out;
  }

  /** Record where a session is. Once it is known to be here, its waiting payloads go out. */
  private place(session: string, here: boolean): Payload[] {
    remember(this.mine, session, here);
    const earlier = this.waiting.get(session) ?? [];
    this.waiting.delete(session);
    if (!here) {
      this.sessions.delete(session);
      return [];
    }
    return earlier;
  }

  /** Payloads for a session here go out; for a session not placed yet they wait. */
  private release(session: string, payloads: Payload[]): Payload[] {
    if (this.mine.get(session) === true) return payloads;
    if (payloads.length > 0) {
      const queue = this.waiting.get(session) ?? [];
      // Dropping the oldest keeps the latest run whole: its start, tool calls and end.
      pushBounded(queue, payloads, MAX_WAITING);
      remember(this.waiting, session, queue);
    }
    return [];
  }

  private state(session: string): Session {
    let s = this.sessions.get(session);
    if (!s) {
      s = { usage: emptyUsage(), pending: new Map(), open: false, awaitingPrompt: false, heldTools: [] };
      remember(this.sessions, session, s);
    }
    return s;
  }

  /** The run (or a prompt's part of it) began: say so, then send the tool calls held for it. */
  private opened(s: Session, start: Payload): Payload[] {
    s.open = true;
    s.awaitingPrompt = false;
    const held = s.heldTools.map((h) => h.payload);
    s.heldTools = [];
    return [start, ...held];
  }

  private handle(e: LooseEvent, session: string): Payload[] {
    const data = obj(e.data);
    if (!data) return [];
    const base = { session_id: session, cwd: this.directory };
    const s = this.state(session);

    switch (e.type) {
      case "session.inbox.enqueued": {
        const item = obj(data.item);
        const id = data.inboxID;
        // Compaction and move requests, and synthetic messages (a finished background
        // task), are the agent's own business, not you at the keyboard.
        if (item?.type !== "user" || typeof id !== "string") return [];
        const text = obj(item.payload)?.text;
        s.pending.set(id, typeof text === "string" ? text : "");
        if (s.pending.size > MAX_PENDING) s.pending.delete(s.pending.keys().next().value!);
        return [];
      }
      case "session.inbox.cancelled": {
        const id = data.inboxID;
        if (typeof id === "string") s.pending.delete(id);
        if (s.pending.size === 0 && s.awaitingPrompt) {
          // The prompt the run was waiting for was withdrawn: the run goes on unprompted.
          return this.opened(s, { ...base, hook_event_name: "AgentRunStart" });
        }
        return [];
      }
      case "session.inbox.delivered": {
        const id = data.inboxID;
        if (typeof id !== "string" || !s.pending.has(id)) return [];
        const prompt = s.pending.get(id)!;
        s.pending.delete(id);
        // The daemon records a prompt as the start of a run, ending any part before it.
        return this.opened(s, { ...base, hook_event_name: "UserPromptSubmit", prompt });
      }
      case "session.execution.started": {
        s.usage = emptyUsage();
        // A waiting prompt is delivered first and starts the run itself.
        if (s.pending.size > 0) {
          s.awaitingPrompt = true;
          return [];
        }
        return this.opened(s, { ...base, hook_event_name: "AgentRunStart" });
      }
      case "session.step.started": {
        const model = obj(data.model)?.id;
        if (typeof model === "string") s.usage.model = model;
        return [];
      }
      case "session.step.ended": {
        const t = obj(data.tokens);
        if (!t) return [];
        s.usage.input += num(t.input);
        // Reasoning tokens are billed as output.
        s.usage.output += num(t.output) + num(t.reasoning);
        s.usage.cache_read += num(obj(t.cache)?.read);
        s.usage.cache_write += num(obj(t.cache)?.write);
        return [];
      }
      case "session.execution.succeeded":
      case "session.execution.failed":
      case "session.execution.interrupted": {
        const u = s.usage;
        s.usage = emptyUsage();
        s.open = false;
        s.awaitingPrompt = false;
        // Tool calls still held belong to this run, so they go before its end.
        const held = s.heldTools.map((h) => h.payload);
        s.heldTools = [];
        const spent = u.input + u.output + u.cache_read + u.cache_write > 0;
        return [...held, { ...base, hook_event_name: "Stop", ...(spent ? { agent_usage: u } : {}) }];
      }
      default:
        return [];
    }
  }
}
