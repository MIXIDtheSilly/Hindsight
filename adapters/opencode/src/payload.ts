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
  "session.execution.started",
  "session.execution.succeeded",
  "session.execution.failed",
  "session.execution.interrupted",
  "session.step.started",
  "session.step.ended",
] as const;

/** The tool inputs the daemon counts lines in and hashes the path of. */
const FILE_TOOLS: Record<string, readonly string[]> = {
  edit: ["path", "oldString", "newString"],
  write: ["path", "content"],
  patch: ["patchText"],
};

const MAX_TRACKED = 500;
const MAX_WAITING = 20;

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

const emptyUsage = (): Usage => ({ input: 0, output: 0, cache_read: 0, cache_write: 0 });

export interface ToolCall {
  tool: string;
  sessionID: string;
  id: string;
  input: unknown;
  failed: boolean;
}

/**
 * Follows OpenCode's sessions and says what to tell Hindsight about each event: a prompt
 * and the run it starts, runs nobody prompted, tool calls, and a run's end with its tokens.
 *
 * OpenCode starts one plugin instance per location (a desktop window's home folder, each
 * project), and every instance's event stream carries every location's events. Tool hooks
 * only run in the session's own location, so an instance keeps the events of its location
 * and leaves the rest to theirs; otherwise each prompt and run is counted once per location.
 * Prompts and steps name the session's location, but a run's start and end don't, so those
 * wait until the session's location is known (its first step follows at once).
 */
export class Tracker {
  private readonly usage = new Map<string, Usage>();
  private readonly prompted = new Set<string>();
  private readonly toolStarts = new Map<string, number>();
  /** Whether each session is in this instance's location, once an event has said. */
  private readonly mine = new Map<string, boolean>();
  /** Events of sessions whose location isn't known yet. */
  private readonly waiting = new Map<string, LooseEvent[]>();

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
    if (where !== undefined) remember(this.mine, session, where === this.directory);
    const mine = this.mine.get(session);
    if (mine === undefined) {
      const queue = this.waiting.get(session) ?? [];
      if (queue.length < MAX_WAITING) queue.push(e);
      remember(this.waiting, session, queue);
      return [];
    }
    const earlier = this.waiting.get(session) ?? [];
    this.waiting.delete(session);
    if (!mine) return [];
    return [...earlier, e].flatMap((ev) => this.handle(ev, session));
  }

  private handle(e: LooseEvent, session: string): Payload[] {
    const data = obj(e.data);
    if (!data) return [];
    const base = { session_id: session, cwd: this.directory };

    switch (e.type) {
      case "session.inbox.enqueued": {
        const item = obj(data.item);
        // Compaction and move requests, and synthetic messages (a finished background
        // task), are the agent's own business, not you at the keyboard.
        if (item?.type !== "user") return [];
        const text = obj(item.payload)?.text;
        this.prompted.add(session);
        return [
          {
            ...base,
            hook_event_name: "UserPromptSubmit",
            prompt: typeof text === "string" ? text : "",
          },
        ];
      }
      case "session.execution.started": {
        this.usage.set(session, emptyUsage());
        // A prompt already told the daemon this run began.
        if (this.prompted.delete(session)) return [];
        return [{ ...base, hook_event_name: "AgentRunStart" }];
      }
      case "session.step.started": {
        const model = obj(data.model)?.id;
        if (typeof model === "string") {
          const u = this.usage.get(session) ?? emptyUsage();
          u.model = model;
          this.usage.set(session, u);
        }
        return [];
      }
      case "session.step.ended": {
        const t = obj(data.tokens);
        if (!t) return [];
        const u = this.usage.get(session) ?? emptyUsage();
        u.input += num(t.input);
        // Reasoning tokens are billed as output.
        u.output += num(t.output) + num(t.reasoning);
        u.cache_read += num(obj(t.cache)?.read);
        u.cache_write += num(obj(t.cache)?.write);
        this.usage.set(session, u);
        return [];
      }
      case "session.execution.succeeded":
      case "session.execution.failed":
      case "session.execution.interrupted": {
        const u = this.usage.get(session);
        this.usage.delete(session);
        this.prompted.delete(session);
        const spent = u && u.input + u.output + u.cache_read + u.cache_write > 0;
        return [{ ...base, hook_event_name: "Stop", ...(spent ? { agent_usage: u } : {}) }];
      }
      default:
        return [];
    }
  }

  toolStarted(callID: string): void {
    remember(this.toolStarts, callID, this.clock());
  }

  toolFinished(call: ToolCall): Payload {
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
    return payload;
  }
}
