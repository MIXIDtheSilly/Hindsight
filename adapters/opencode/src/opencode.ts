// The part of OpenCode 2's plugin API (`@opencode/plugin` 2.x) this plugin uses, copied from
// its type declarations. Depending on the real package only to check these few types would
// install some 270 packages (an AWS SDK, Redis and npm clients among them).

import type { EVENT_TYPES, LooseEvent } from "./payload.ts";

export interface Registration {
  dispose(): Promise<void>;
}

interface ToolCall {
  readonly tool: string;
  readonly sessionID: string;
  readonly id: string;
  readonly input: unknown;
}

interface ToolHooks {
  "execute.before": ToolCall;
  "execute.after": ToolCall & { readonly status: "completed" | "error" };
}

export interface Context {
  /** Where this plugin instance is loaded. OpenCode starts one instance per location. */
  readonly location: { readonly directory: string };
  readonly options: Readonly<Record<string, unknown>>;
  readonly event: {
    /** Every location's events, not only this instance's. */
    subscribe(options: {
      types: (typeof EVENT_TYPES)[number][];
      signal: AbortSignal;
    }): AsyncIterable<LooseEvent>;
  };
  readonly tool: {
    hook<Name extends keyof ToolHooks>(
      name: Name,
      callback: (event: ToolHooks[Name]) => Promise<void> | void,
    ): Promise<Registration>;
  };
}

export interface Plugin {
  readonly id: string;
  readonly setup: (ctx: Context) => Promise<(() => Promise<void> | void) | void>;
}
