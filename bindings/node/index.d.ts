/**
 * Typings for the Node binding that drives the `rune` binary as a subprocess.
 *
 * `AbortSignal` and the other Node globals require `@types/node`.
 */

/** Reasoning effort names accepted by `rune`. */
export type RuneEffort =
  | "auto"
  | "none"
  | "minimal"
  | "low"
  | "medium"
  | "high"
  | "xhigh"
  | "max";

/**
 * Failure codes carried by `RuneError.code`.
 *
 * - `BINARY_NOT_FOUND`: no executable through the option, `RUNE_BIN`, or `PATH`,
 *   and no release to download when `download` was set.
 * - `OPTIONS`: options that cannot be combined, such as `checkpoints` with `noSave`, or a
 *   `cwd` that is no folder.
 * - `EXIT`: the binary exited non-zero.
 * - `OUTPUT`: invalid result output or a malformed JSONL stream.
 * - `OUTPUT_LIMIT`: combined output exceeded `maxOutputBytes` or a record exceeded `maxEventBytes`.
 * - `TIMEOUT`: the process was killed after `timeoutMs`.
 * - `ABORTED`: the caller aborted through `signal`.
 * - `SIGNALED`: the process was terminated by another signal.
 * - `REQUEST`: a session request Rune refused, as a `RuneRequestError`.
 * - `CLOSED`: a request after `close()`.
 * - `TOO_LARGE`: a prompt over the 8 MiB Rune takes in one message.
 */
export type RuneErrorCode =
  | "BINARY_NOT_FOUND"
  | "OPTIONS"
  | "EXIT"
  | "OUTPUT"
  | "OUTPUT_LIMIT"
  | "TIMEOUT"
  | "ABORTED"
  | "SIGNALED"
  | "REQUEST"
  | "CLOSED"
  | "TOO_LARGE";

/** One executable location considered during lookup. */
export interface BinaryCandidate {
  /** `bin` for the option, `RUNE_BIN` for the environment variable, `PATH` for the search. */
  source: "bin" | "RUNE_BIN" | "PATH";
  /** The value considered, or null when that source was not set. */
  value: string | null;
}

/** Token counts. A count the provider did not report is absent. */
export interface AskUsage {
  input_tokens?: number;
  output_tokens?: number;
  cache_read_tokens?: number;
}

/** How a run ended, as `rune ask --json` reports it. */
export type AskStopReason =
  | "end_turn"
  | "max_model_turns"
  | "max_output_tokens"
  | "time_limit"
  | "spend_limit"
  | "objective_token_budget"
  | "provider_error"
  | "refused"
  | "content_filter"
  | "stalled"
  | "cancelled";

/** One tool call made during the run. */
export interface AskToolCall {
  name: string;
  status: "success" | "error";
}

/**
 * The object `rune ask --json` prints.
 *
 * Field names match the wire format; `error` and `error_code` are present only
 * on a failed run.
 */
export interface AskResult {
  /** Assistant text produced during the request. */
  output: string;
  /** The completed final response, or an empty string. */
  final_output: string;
  /** Process exit code the run used. */
  exit_code: number;
  /** Model identifier that served the request. */
  model: string;
  /** Upstream provider that served it, when the endpoint reported one. */
  resolved_provider: string | null;
  /** Session identifier, empty when the run was not saved. */
  session_id: string;
  /** Model steps taken. */
  steps: number;
  /** Token counts. */
  usage: AskUsage;
  /** Tool calls made, in order. */
  tool_calls: AskToolCall[];
  /** How the run ended; null for a failure before the first request. */
  stop_reason?: AskStopReason | null;
  /** Whether a check ran after the last change to a file, when files changed. */
  verification?: string;
  /** Files the run changed, when it changed any. */
  changed_files?: number;
  /** Whether the run changed test files, when files changed. */
  tests_modified?: boolean;
  /** Failure detail, present only when the run failed. Text, usage, steps and
   * tool calls still describe everything that completed before it. */
  error?: string;
  /** Stable failure code from the binary, present only when the run failed. */
  error_code?: string;
  /** Structured failure context, present when the binary has some. */
  error_detail?: Record<string, unknown>;
}

/** Options for `ask`. */
export interface AskOptions {
  /** Path to the executable, relative to `cwd`, or a name to find on `PATH`. */
  bin?: string;
  /** Provider override for this run; non-empty string passed before the command name. */
  provider?: string;
  /** Pass `--offline` before the command name when true; defaults to false. */
  offline?: boolean;
  /** Model override for this run, passed before the command name. */
  model?: string;
  /** Reasoning effort override for this run, passed before the command name. */
  effort?: RuneEffort;
  /** Working directory for the process and relative `bin` paths; defaults to the current directory. */
  cwd?: string;
  /** Extra environment variables merged over the current environment. */
  env?: Record<string, string>;
  /** Pass `--no-save` so the run creates no session. */
  noSave?: boolean;
  /** Kill the process after this many milliseconds; finite, positive, and at most 2147483647. */
  timeoutMs?: number;
  /** Combined stdout/stderr capture cap in bytes; positive safe integer, defaults to 8388608 (8 MiB). */
  maxOutputBytes?: number;
  /** Kill the process when this signal aborts. */
  signal?: AbortSignal;
  /** Pass `--network` so sandboxed shell commands may use the network. */
  network?: boolean;
  /**
   * Pass `--checkpoints` so the workspace is snapshotted before and after the
   * run; needs a saved session, so it cannot be combined with `noSave`.
   */
  checkpoints?: boolean;
  /** Limit overrides, each passed as `--limit name=value`; a value is a non-negative integer or `"off"`. */
  limits?: Record<string, number | "off">;
  /** Pass `--allow-unsandboxed` so commands run where the host has no sandbox. */
  allowUnsandboxed?: boolean;
  /** Permission mode for the run, passed as `--permission-mode`. */
  permissionMode?: "ask" | "auto" | "full-access";
  /**
   * When no executable is found through `bin`, `RUNE_BIN` or `PATH`, download
   * the release archive of this package's version, check it against the
   * release's `SHA256SUMS`, cache it, and run it. Defaults to false.
   */
  download?: boolean;
}

/** Options for the pull-based JSONL event iterator. */
export interface AskStreamOptions extends AskOptions {
  /** Per-record byte cap including newline; positive integer at most 1048576, the default. */
  maxEventBytes?: number;
}

/**
 * Wire events emitted by `rune ask --jsonl`. Times are UTC, and a count the
 * provider did not report is null. A later version may send types that are not
 * listed here; they are yielded as they came, so ignore what you do not know.
 */
export type AskEvent =
  | {
      type: "start";
      schema: number;
      session_id: string;
      model: string;
      provider: string;
      cwd: string;
      version: string;
      ts: string;
    }
  | { type: "prompt"; text: string; ts: string }
  | { type: "step_start"; step: number; ts: string }
  | { type: "step_restart"; step: number }
  | { type: "text_delta"; step: number; delta: string }
  | { type: "reasoning"; step: number; text: string; truncated: boolean }
  | {
      type: "step_finish";
      step: number;
      finish: string;
      usage: {
        input_tokens: number | null;
        cached_tokens: number | null;
        cache_write_tokens: number | null;
        output_tokens: number | null;
        reasoning_tokens: number | null;
      };
      cost_usd?: string;
      ts: string;
    }
  | { type: "tool_call"; step: number; id: string; name: string; arguments: unknown; ts: string }
  | {
      type: "tool_result";
      step: number;
      id: string;
      ok: boolean;
      executed: boolean;
      elapsed_ms: number;
      bytes: number;
      preview: string;
      ts: string;
    }
  | {
      type: "retry";
      step: number;
      attempt: number;
      wait_ms: number;
      retry_at: string;
      kind: string;
      ts: string;
    }
  | { type: "context_pruned"; results: number; tokens_freed: number }
  | { type: "notice"; text: string }
  | { type: "compaction"; before_tokens: number; after_tokens: number; ts: string }
  | {
      type: "plan_updated";
      update: {
        version: number;
        explanation: string | null;
        plan: { step: string; status: "pending" | "in_progress" | "completed" }[];
      };
    }
  | { type: "final"; result: AskResult };

/** Base class for every failure the binding reports. */
export class RuneError extends Error {
  constructor(code: RuneErrorCode, message: string, options?: { cause?: unknown });
  /** Machine-readable failure code. */
  code: RuneErrorCode;
}

/** No executable was found through the option, `RUNE_BIN`, or `PATH`. */
export class RuneBinaryNotFoundError extends RuneError {
  constructor(candidates: BinaryCandidate[], detail: string | null);
  /** Every location considered, in lookup order. */
  candidates: BinaryCandidate[];
}

/** The binary exited non-zero. */
export class RuneExitError extends RuneError {
  constructor(exitCode: number, result: AskResult | null, stderr: string);
  /** Exit code reported by the process. */
  exitCode: number;
  /** The validated result object, or null when standard output held none. */
  result: AskResult | null;
  /** Everything the process wrote to standard error. */
  stderr: string;
}

/** Invalid result output or a malformed JSONL stream. */
export class RuneOutputError extends RuneError {
  constructor(stdout: string, stderr: string, detail?: string | null, format?: "result" | "jsonl");
  /** Captured standard output, or the offending JSONL record for streaming errors. */
  stdout: string;
  /** Everything the process wrote to standard error. */
  stderr: string;
}

/** Combined output or one streaming record exceeded its byte budget; the process is killed. */
export class RuneOutputLimitError extends RuneError {
  constructor(maxOutputBytes: number, stream: "stdout" | "stderr", scope?: "combined" | "record");
  /** Configured byte cap for the indicated scope. */
  maxOutputBytes: number;
  /** The stream whose next chunk exceeded the cap. */
  stream: "stdout" | "stderr";
  /** Whether the cap applies to total output or one JSONL record. */
  scope: "combined" | "record";
}

/**
 * Resolves the executable to run: the `bin` option, then `RUNE_BIN`, then an
 * executable named `rune` on `PATH` (also `rune.exe` on Windows).
 * Explicit relative `bin` paths resolve against `cwd`, or the current directory
 * when `cwd` is omitted.
 *
 * @throws {TypeError} When `bin` is not a non-empty string.
 * @throws {RuneBinaryNotFoundError} When no location holds an executable.
 */
export function resolveBinary(options?: { bin?: string; cwd?: string }): string;

/**
 * Runs one request and returns the parsed result object.
 *
 * @throws {TypeError} When an argument is outside its accepted range.
 * @throws {RuneBinaryNotFoundError} When the executable cannot be found or run.
 * @throws {RuneExitError} When the process exits non-zero.
 * @throws {RuneOutputError} When the process exits cleanly without a valid object;
 * missing or invalid fields are named in the message.
 * @throws {RuneOutputLimitError} When combined stdout and stderr exceed `maxOutputBytes`.
 * @throws {RuneError} With code `TIMEOUT`, `ABORTED`, or `SIGNALED`.
 */
export function ask(prompt: string, options?: AskOptions): Promise<AskResult>;

/**
 * Starts the process on first next() and yields events as the caller pulls them.
 * Successful completion yields a validated final result after process exit.
 * Failures throw the same errors as ask(); a failed final is in RuneExitError.result.
 * A malformed or incomplete JSONL stream throws RuneOutputError.
 * Total stdout/stderr bytes are capped by maxOutputBytes; each record is capped
 * by maxEventBytes. Early return or a for-await loop break kills the child.
 */
export function askStream(prompt: string, options?: AskStreamOptions): AsyncGenerator<AskEvent, void, unknown>;

/** An error Rune answered a session request with; `data.code` names it when known. */
export class RuneRequestError extends RuneError {
  readonly rpcCode: number | undefined;
  readonly data: { code?: string; [key: string]: unknown } | undefined;
}

/** A tool the model may call, run by this program. */
export interface ToolDefinition {
  /** 1 to 64 letters, digits, `_` or `-`; not a built-in or MCP tool name. */
  name: string;
  description: string;
  /** A JSON schema of type object; defaults to no arguments. */
  parameters?: { type: "object"; [key: string]: unknown };
  /** Runs in plan mode and beside other reads. */
  readOnly?: boolean;
  /** Sends each call through `approve` first. */
  requiresApproval?: boolean;
  /**
   * Returns the result; a non-string is sent as JSON, and a throw is a failed call.
   * `signal` aborts when the user stops the turn: nobody waits for the result then.
   */
  execute(args: Record<string, unknown>, call: { signal: AbortSignal }): unknown | Promise<unknown>;
}

/** Checks a tool definition and returns it. @throws {TypeError} When it is malformed. */
export function tool(definition: ToolDefinition): Required<Omit<ToolDefinition, "execute">> & Pick<ToolDefinition, "execute">;

/** A call the model wants to make that needs this program's approval. */
export interface PermissionRequest {
  sessionId: string;
  tool: string;
  title: string;
  arguments: Record<string, unknown>;
}

/** `true` or `"once"` allows the call, `"always"` for the session, `false` or `"reject"` refuses it. */
export type Approval = boolean | "once" | "always" | "reject";

/** One thing that happened during a turn, with the update as Rune sent it. */
export interface SessionEvent {
  kind: "text" | "thought" | "tool_call" | "tool_update" | "plan" | "usage" | "mode" | "notice" | "other";
  data: Record<string, unknown>;
}

/** How a prompt ended. */
export interface TurnResult {
  stopReason: string;
  text: string;
  events: SessionEvent[];
  toolCalls: Record<string, unknown>[];
  /** The tokens of the turn, children and helpers included; absent when the provider counts none. */
  usage?: {
    inputTokens: number;
    outputTokens: number;
    totalTokens: number;
    cachedReadTokens?: number;
    cachedWriteTokens?: number;
    thoughtTokens?: number;
  };
  /** For a turn that changed files, whether a check passed after the last change. */
  verification?: string;
  /** What is known of that check. */
  verificationFacts?: Record<string, unknown>;
}

export interface SessionState {
  sessionId: string;
  cwd: string;
  model: string;
  mode: string;
  running: boolean;
  messages: number;
  usage: { inputTokens: number; outputTokens: number } | null;
}

/** A conversation in one workspace. */
export interface Session {
  readonly id: string;
  prompt(text: string, options?: { onEvent?: (event: SessionEvent) => void }): Promise<TurnResult>;
  /**
   * Yields each event, then the TurnResult. One turn runs at a time. Leaving the
   * loop before the result stops the turn.
   */
  stream(text: string): AsyncGenerator<SessionEvent | TurnResult, void, unknown>;
  /** Rejects with `data.code` `no_turn` when no turn is running. */
  steer(text: string): Promise<Record<string, never>>;
  cancel(): void;
  state(): Promise<SessionState>;
  fork(): Promise<Session>;
  setMode(mode: "ask" | "auto" | "full_access" | "plan"): Promise<unknown>;
  close(): Promise<void>;
}

export interface SessionOptions {
  cwd?: string;
  tools?: ToolDefinition[];
  /** Answers each call that needs approval; without it every such call is refused. */
  approve?: (request: PermissionRequest) => Approval | Promise<Approval>;
  mcpServers?: Record<string, unknown>[];
}

/** One `rune rpc` process, which can hold several sessions. */
export interface RuneProcess {
  /** The `initialize` result; `_meta.rune` lists the extensions this binary has. */
  readonly info: Record<string, unknown>;
  readonly stderr: string;
  session(options?: SessionOptions): Promise<Session>;
  close(): Promise<void>;
}

/** Starts `rune rpc` and initializes it. */
export function createRune(options?: {
  bin?: string;
  cwd?: string;
  env?: Record<string, string>;
  args?: string[];
  timeoutMs?: number;
}): Promise<RuneProcess>;
