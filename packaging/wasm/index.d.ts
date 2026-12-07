/**
 * Typings for the browser and Node package that runs the rune harness over
 * WebAssembly.
 */

/** A WHATWG fetch, or anything that answers like one. */
export type FetchLike = (
  url: string,
  init: { method: string; headers: [string, string][]; body?: string; signal?: AbortSignal },
) => Promise<Response>;

/** Where the model is and how to address it. */
export interface ModelOptions {
  /** Model identifier, sent in each request. */
  id: string;
  /** Base URL of the endpoint, such as `https://models.example.com/v1`. */
  baseUrl: string;
  /** Wire dialect; `chat_completions` by default. */
  dialect?: "chat_completions" | "anthropic" | "responses" | "gemini";
  /** Credential, sent as the dialect expects; empty by default. */
  apiKey?: string;
  /** Extra headers the endpoint requires. */
  headers?: Record<string, string> | [string, string][];
}

/** A tool the model may call, run by this program. */
export interface HostTool {
  /** 1 to 64 letters, digits, `_` or `-`; not a built-in tool name. */
  name: string;
  /** What it does, as the model reads it. */
  description: string;
  /** A JSON schema of type object; no arguments when absent. */
  inputSchema?: { type: "object"; [key: string]: unknown };
  /** Whether it only reads. */
  readOnly?: boolean;
  /** Returns the result; a non-string is sent as JSON, and a throw is a failed call. */
  handler(args: Record<string, unknown>): unknown | Promise<unknown>;
}

/** A call no rule decides, put to this program. */
export interface AskRequest {
  tool: string;
  target: string;
  reason: string;
}

export interface AgentOptions {
  /** Sends each model request. */
  fetch: FetchLike;
  /** The in-memory workspace, path to text, mounted at `/workspace`. */
  files?: Record<string, string>;
  /** Tools offered to the model beside the built-in ones. */
  tools?: HostTool[];
  model: ModelOptions;
  /** Text added after the built-in instructions. */
  instructions?: string;
  /** The module: a URL, bytes, a Response or a compiled module; `rune.wasm` beside this file by default. */
  wasm?: string | URL | ArrayBuffer | ArrayBufferView | Response | WebAssembly.Module;
  /** Steps one turn may take; 16 by default. */
  maxSteps?: number;
  /** Answers a call no rule allows, such as a shell command that writes; refused when absent. */
  onAsk?: (request: AskRequest) => boolean | Promise<boolean>;
  /** Receives what the module writes to standard output and standard error; the console by default. */
  onLog?: (stream: "stdout" | "stderr", line: string) => void;
}

/**
 * One event of a turn, as the harness reports it. `kind` names it: `step`,
 * `text`, `reasoning`, `tool_started`, `tool_output`, `tool_finished`,
 * `tool_denied`, `plan_updated`, `verification_requested`, `restarted`,
 * `notice`, `finished` or `error`, among others.
 */
export interface AgentEvent {
  kind: string;
  [field: string]: unknown;
}

/** How a prompt ended. */
export interface PromptResult {
  /** Whether the turn reached its end without a failure. */
  completed: boolean;
  /** Why the turn stopped, such as `end_turn`; `error` when it failed before finishing. */
  reason: string;
  /** Every piece of text the model streamed during the turn. */
  text: string;
  /** Model steps taken. */
  steps: number;
  /** Token counts the endpoint reported, or null when the turn did not finish. */
  usage: { inputTokens: number | null; outputTokens: number | null } | null;
  /** The failure, when there was one. */
  error: { code: string; message: string; hint: string | null } | null;
  /** Every event the turn reported, in order. */
  events: AgentEvent[];
}

export interface Agent {
  /** Runs one prompt to the end of its turn. One turn runs at a time. */
  prompt(text: string, onEvent?: (event: AgentEvent) => void): Promise<PromptResult>;
  /** The workspace files as they are now, path to text. */
  files(): Record<string, string>;
  /** Stops the running turn and the request it is waiting on. */
  cancel(): void;
  /** Queues a message for the running turn; false when it could not be queued. */
  steer(text: string): boolean;
  /** Forgets the conversation, keeping the files and the configuration. */
  reset(): void;
}

/** Loads the module, mounts the files and configures the session. */
export function createAgent(options: AgentOptions): Promise<Agent>;

/** Whether this runtime has JavaScript Promise Integration, which the module needs. */
export function supported(): boolean;

/** Where the workspace is mounted inside the module. */
export const WORKSPACE_ROOT: "/workspace";

/** The module that ships beside this file. */
export const DEFAULT_WASM: URL;

/** The lower-level loader the landing page's demo drives directly. */
export function createHarness(options: Record<string, unknown>): Promise<Record<string, unknown>>;
