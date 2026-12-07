// Types for @rune-sh/ai-sdk.
//
// The harness types below describe the `harness-v1` adapter contract as the
// AI SDK documents it, reduced to what this adapter reads and produces, so the
// package type-checks without the SDK installed. With `@ai-sdk/harness`
// installed, a `RuneHarness` is assignable to its `HarnessV1`.

export type HarnessPermissionMode = "allow-reads" | "allow-edits" | "allow-all";

export type JSONValue = null | boolean | number | string | JSONValue[] | { [key: string]: JSONValue | undefined };

export interface HarnessFinishReason {
  unified: "stop" | "length" | "content-filter" | "tool-calls" | "error" | "interrupted" | "other";
  raw: string | undefined;
}

export interface HarnessUsage {
  inputTokens: { total: number | undefined; noCache: number | undefined; cacheRead: number | undefined; cacheWrite: number | undefined };
  outputTokens: { total: number | undefined; text: number | undefined; reasoning: number | undefined };
}

export type HarnessMetadata = Record<string, Record<string, JSONValue>>;

/** The stream parts this adapter emits during a turn. */
export type HarnessStreamPart =
  | { type: "stream-start"; modelId?: string }
  | { type: "text-start" | "text-end" | "reasoning-start" | "reasoning-end"; id: string }
  | { type: "text-delta" | "reasoning-delta"; id: string; delta: string }
  | {
      type: "tool-call";
      toolCallId: string;
      toolName: string;
      /** JSON-encoded input. */
      input: string;
      providerExecuted?: boolean;
      dynamic?: boolean;
      providerMetadata?: HarnessMetadata;
    }
  | { type: "tool-approval-request"; approvalId: string; toolCallId: string }
  | { type: "tool-result"; toolCallId: string; toolName: string; result: NonNullable<JSONValue>; isError?: boolean; dynamic?: boolean }
  | { type: "finish-step"; finishReason: HarnessFinishReason; usage: HarnessUsage; harnessMetadata?: HarnessMetadata }
  | { type: "finish"; finishReason: HarnessFinishReason; totalUsage: HarnessUsage; harnessMetadata?: HarnessMetadata }
  | { type: "error"; error: unknown }
  | { type: "raw"; rawValue: unknown };

export interface HarnessSkill {
  readonly name: string;
  readonly description: string;
  readonly content: string;
  readonly files?: ReadonlyArray<{ readonly path: string; readonly content: string }>;
}

export interface HarnessToolSpec {
  readonly name: string;
  readonly description?: string;
  readonly inputSchema?: Record<string, unknown>;
}

export interface HarnessTurnSettings {
  readonly model?: string;
  readonly skills: ReadonlyArray<HarnessSkill>;
  readonly instructions?: string;
  readonly tools: ReadonlyArray<HarnessToolSpec>;
}

/** A plain string or one user message, as the SDK's `UserModelMessage`. */
export type HarnessPrompt =
  | string
  | {
      role: "user";
      content:
        | string
        | Array<
            | { type: "text"; text: string }
            | { type: "image"; image: string | Uint8Array | ArrayBuffer | URL; mediaType?: string }
            | { type: "file"; data: string | Uint8Array | ArrayBuffer | URL; mediaType: string; filename?: string }
          >;
    };

export interface HarnessResponseFormat {
  readonly type: "text" | "json";
  readonly schema?: Record<string, unknown>;
}

export interface HarnessPromptTurnOptions extends HarnessTurnSettings {
  readonly prompt: HarnessPrompt;
  readonly responseFormat?: HarnessResponseFormat;
  readonly abortSignal?: AbortSignal;
  readonly emit: (part: HarnessStreamPart) => void;
}

export interface HarnessContinueTurnOptions extends HarnessTurnSettings {
  readonly responseFormat?: HarnessResponseFormat;
  readonly abortSignal?: AbortSignal;
  readonly emit: (part: HarnessStreamPart) => void;
}

export interface HarnessPromptControl {
  submitToolResult(input: { toolCallId: string; output: unknown; isError?: boolean; toolResult?: { output?: unknown } }): PromiseLike<void>;
  submitToolApproval(input: { approvalId: string; approved: boolean; reason?: string }): PromiseLike<void>;
  submitUserMessage(text: string): PromiseLike<void>;
  readonly done: PromiseLike<void>;
}

export interface RuneLifecycleData {
  /** The rune session the conversation is saved under. */
  runeSessionId: string | null;
  cwd: string;
}

export interface HarnessResumeSessionState {
  readonly type: "resume-session";
  readonly harnessId: string;
  readonly specificationVersion: "harness-v1";
  readonly data: JSONValue;
  readonly continueFrom?: HarnessContinueTurnState;
}

export interface HarnessContinueTurnState {
  readonly type: "continue-turn";
  readonly harnessId: string;
  readonly specificationVersion: "harness-v1";
  readonly data: JSONValue;
}

/** The parts of the SDK's sandbox session this adapter uses (`runIn: "sandbox"`). */
export interface HarnessSandboxSession {
  spawn(options: {
    command: string;
    workingDirectory?: string;
    env?: Record<string, string>;
    stdin: true;
    abortSignal?: AbortSignal;
  }): PromiseLike<{
    readonly stdin: WritableStream<Uint8Array>;
    readonly stdout: ReadableStream<Uint8Array>;
    readonly stderr: ReadableStream<Uint8Array>;
    wait(): PromiseLike<{ exitCode: number }>;
    kill(): PromiseLike<void>;
  }>;
}

export interface HarnessStartOptions {
  readonly sessionId: string;
  readonly sessionWorkDir: string;
  readonly sandboxSession?: HarnessSandboxSession;
  readonly resumeFrom?: HarnessResumeSessionState;
  readonly continueFrom?: HarnessContinueTurnState;
  readonly permissionMode?: HarnessPermissionMode;
  readonly abortSignal?: AbortSignal;
  readonly headers?: Readonly<Record<string, string>>;
}

export interface RuneHarnessSession {
  readonly sessionId: string;
  readonly isResume: boolean;
  doPromptTurn(options: HarnessPromptTurnOptions): PromiseLike<HarnessPromptControl>;
  doContinueTurn(options: HarnessContinueTurnOptions): PromiseLike<HarnessPromptControl>;
  /** Always rejects: rune compacts on its own. */
  doCompact(customInstructions?: string): PromiseLike<void>;
  doSuspendTurn(): PromiseLike<HarnessContinueTurnState>;
  doDetach(): PromiseLike<HarnessResumeSessionState>;
  doStop(): PromiseLike<HarnessResumeSessionState>;
  doDestroy(): PromiseLike<void>;
}

/** A `harness-v1` adapter backed by `rune acp`. */
export interface RuneHarness {
  readonly specificationVersion: "harness-v1";
  readonly harnessId: "rune";
  readonly builtinTools: Record<string, never>;
  readonly supportsBuiltinToolApprovals: true;
  readonly supportsBuiltinToolFiltering: false;
  doStart(options: HarnessStartOptions): PromiseLike<RuneHarnessSession>;
}

export interface RuneHarnessSettings {
  /**
   * `host` (the default) runs the binary on this machine; `sandbox` runs it
   * through the sandbox session's `spawn`, so it must be installed there.
   */
  runIn?: "host" | "sandbox";
  /**
   * The binary. On the host: a path, else `RUNE_BIN`, else `rune` on `PATH`.
   * In a sandbox: the command to run, `rune` by default.
   */
  bin?: string;
  /** Arguments placed before `acp`. */
  args?: string[];
  /**
   * Environment for the process. On the host it is added to this process's
   * environment; in a sandbox it is added to the sandbox's.
   */
  env?: Record<string, string>;
  /** Working directory for the agent; the session's work directory by default. */
  cwd?: string;
  /**
   * How long rune waits for an approval before denying the call, in
   * milliseconds (`acp_permission_timeout_ms`; rune's default is two minutes).
   */
  approvalTimeoutMs?: number;
  /** Deadline for each protocol request other than a prompt, 30 seconds by default. */
  requestTimeoutMs?: number;
}

/** Creates the adapter; pass it as `harness` to `HarnessAgent`. */
export function createRune(settings?: RuneHarnessSettings): RuneHarness;

/** The adapter with default settings. */
export const rune: RuneHarness;

/** The identifier used in harness metadata and lifecycle state: `"rune"`. */
export const HARNESS_ID: "rune";

/** Finds the binary on this machine: `bin`, then `RUNE_BIN`, then `PATH`. */
export function resolveRuneBinary(bin?: string, env?: Record<string, string | undefined>): string;

/** Converts a harness prompt to protocol content blocks. */
export function promptBlocks(prompt: HarnessPrompt): Array<Record<string, unknown>>;

/** A failure reported by `rune acp` or by the connection to it. */
export class RuneAcpError extends Error {
  readonly code?: string | number;
  readonly data?: unknown;
}
