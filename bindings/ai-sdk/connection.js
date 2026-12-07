// Newline-delimited JSON-RPC 2.0 over a child's standard streams, plus the two
// ways this package starts `rune acp`: as a process on this machine, or through
// the sandbox session the harness framework hands the adapter.

import { spawn } from "node:child_process";
import { accessSync, constants, statSync } from "node:fs";
import { delimiter, extname, isAbsolute, join, resolve } from "node:path";

/** Bytes of standard error kept for error messages. */
const STDERR_TAIL = 8 * 1024;

/** An error `rune acp` answered a request with, or a transport failure. */
export class RuneAcpError extends Error {
  constructor(message, { code, data, cause } = {}) {
    super(message, cause === undefined ? undefined : { cause });
    this.name = "RuneAcpError";
    this.code = code;
    this.data = data;
  }
}

/**
 * Finds the binary to run on this machine: the `bin` option, then `RUNE_BIN`,
 * then `rune` on `PATH`. A configured source that is unusable is an error
 * rather than a silent fallback.
 */
export function resolveRuneBinary(bin, env = process.env) {
  if (bin !== undefined) {
    if (typeof bin !== "string" || bin === "") {
      throw new TypeError("the bin option must be a non-empty string");
    }
    const found = executable(bin) ?? (bin.includes("/") || bin.includes("\\") ? null : searchPath(bin, env));
    if (found === null) throw new RuneAcpError(`${bin} is not an executable file`, { code: "BINARY_NOT_FOUND" });
    return found;
  }
  const fromEnv = env.RUNE_BIN;
  if (fromEnv) {
    const found = executable(fromEnv);
    if (found === null) {
      throw new RuneAcpError(`RUNE_BIN is set to ${fromEnv}, which is not an executable file`, {
        code: "BINARY_NOT_FOUND",
      });
    }
    return found;
  }
  const found = searchPath("rune", env);
  if (found === null) {
    throw new RuneAcpError("no rune executable was found: pass the bin option, set RUNE_BIN, or put rune on PATH", {
      code: "BINARY_NOT_FOUND",
    });
  }
  return found;
}

function executable(candidate) {
  const path = isAbsolute(candidate) ? candidate : resolve(candidate);
  const names = process.platform === "win32" && extname(path) === "" ? [path, `${path}.exe`] : [path];
  for (const name of names) {
    try {
      if (!statSync(name).isFile()) continue;
      if (process.platform !== "win32") accessSync(name, constants.X_OK);
      return name;
    } catch {
      // Not this one.
    }
  }
  return null;
}

function searchPath(name, env) {
  for (const directory of (env.PATH ?? env.Path ?? "").split(delimiter)) {
    if (!directory) continue;
    const found = executable(join(directory, name));
    if (found !== null) return found;
  }
  return null;
}

/** Quotes one word for a POSIX shell command line. */
function shellWord(word) {
  return /^[A-Za-z0-9_./:=@%+-]+$/.test(word) ? word : `'${word.replace(/'/g, "'\\''")}'`;
}

/**
 * Starts `rune acp` on this machine.
 *
 * @returns {{ lines: AsyncIterable<string>, write(line: string): void, end(): void, kill(): void, exited: Promise<number|null>, stderr(): string }}
 */
export function startHostProcess({ bin, args, cwd, env }) {
  const child = spawn(bin, [...args, "acp"], {
    cwd,
    env,
    stdio: ["pipe", "pipe", "pipe"],
    windowsHide: true,
  });
  let stderr = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-STDERR_TAIL);
  });
  child.stdin.on("error", () => {});
  const exited = new Promise((resolveExit) => {
    child.on("close", (code) => resolveExit(code));
    child.on("error", (error) => {
      stderr = `${stderr}${error.message}\n`.slice(-STDERR_TAIL);
      resolveExit(null);
    });
  });
  async function* lines() {
    child.stdout.setEncoding("utf8");
    yield* splitLines(child.stdout);
  }
  return {
    lines: lines(),
    write(line) {
      if (child.stdin.writable) child.stdin.write(line);
    },
    end() {
      child.stdin.end();
    },
    kill() {
      if (child.exitCode === null && child.signalCode === null) child.kill();
    },
    exited,
    stderr: () => stderr,
  };
}

/**
 * Starts `rune acp` through a sandbox session's `spawn`, so it runs wherever
 * the sandbox runs.
 */
export async function startSandboxProcess({ sandboxSession, command, args, cwd, env, abortSignal }) {
  const line = [command, ...args, "acp"].map(shellWord).join(" ");
  const child = await sandboxSession.spawn({
    command: line,
    workingDirectory: cwd,
    env,
    stdin: true,
    abortSignal,
  });
  if (child.stdin === undefined) {
    throw new RuneAcpError("the sandbox session cannot keep standard input open, which rune acp needs");
  }
  const writer = child.stdin.getWriter();
  const encoder = new TextEncoder();
  let stderr = "";
  (async () => {
    const decoder = new TextDecoder();
    try {
      for await (const chunk of iterate(child.stderr)) {
        stderr = (stderr + decoder.decode(chunk, { stream: true })).slice(-STDERR_TAIL);
      }
    } catch {
      // The process is gone; its exit is reported through wait().
    }
  })();
  const exited = Promise.resolve(child.wait()).then(
    (result) => result?.exitCode ?? null,
    () => null,
  );
  async function* lines() {
    const decoder = new TextDecoder();
    async function* text() {
      for await (const chunk of iterate(child.stdout)) yield decoder.decode(chunk, { stream: true });
    }
    yield* splitLines(text());
  }
  let ended = false;
  return {
    lines: lines(),
    write(text) {
      if (!ended) writer.write(encoder.encode(text)).catch(() => {});
    },
    end() {
      if (ended) return;
      ended = true;
      writer.close().catch(() => {});
    },
    kill() {
      Promise.resolve(child.kill()).catch(() => {});
    },
    exited,
    stderr: () => stderr,
  };
}

async function* iterate(stream) {
  const reader = stream.getReader();
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) return;
      yield value;
    }
  } finally {
    reader.releaseLock();
  }
}

async function* splitLines(chunks) {
  let buffered = "";
  for await (const chunk of chunks) {
    buffered += chunk;
    let newline = buffered.indexOf("\n");
    while (newline >= 0) {
      const line = buffered.slice(0, newline).trim();
      buffered = buffered.slice(newline + 1);
      if (line) yield line;
      newline = buffered.indexOf("\n");
    }
  }
  if (buffered.trim()) yield buffered.trim();
}

/**
 * One JSON-RPC peer. Requests from the other side go to `onRequest`, whose
 * return value (or thrown error) becomes the answer; notifications go to
 * `onNotification`.
 */
export class Connection {
  constructor(processHandle, { onRequest, onNotification, onClose }) {
    this.process = processHandle;
    this.onRequest = onRequest;
    this.onNotification = onNotification;
    this.nextId = 1;
    this.pending = new Map();
    this.closed = false;
    this.closeError = null;
    this.read = this.readLoop();
    this.process.exited.then((code) => {
      const detail = this.process.stderr().trim();
      const error = new RuneAcpError(
        `rune acp exited${code === null ? "" : ` with status ${code}`}${detail ? `: ${detail}` : ""}`,
        { code: "EXITED" },
      );
      this.closeError = error;
      this.closed = true;
      for (const waiter of this.pending.values()) waiter.reject(error);
      this.pending.clear();
      onClose?.(error);
    });
  }

  async readLoop() {
    try {
      for await (const line of this.process.lines) this.dispatch(line);
    } catch {
      // The exit handler reports the failure.
    }
  }

  dispatch(line) {
    let frame;
    try {
      frame = JSON.parse(line);
    } catch {
      return;
    }
    if (frame === null || typeof frame !== "object") return;
    if (frame.method === undefined) {
      const waiter = this.pending.get(frame.id);
      if (waiter === undefined) return;
      this.pending.delete(frame.id);
      if (frame.error) {
        waiter.reject(
          new RuneAcpError(`${waiter.method}: ${frame.error.message ?? "rune acp reported an error"}`, {
            code: frame.error.code,
            data: frame.error.data,
          }),
        );
      } else {
        waiter.resolve(frame.result ?? null);
      }
      return;
    }
    const params = frame.params ?? {};
    if (frame.id === undefined || frame.id === null) {
      this.onNotification(frame.method, params);
      return;
    }
    Promise.resolve()
      .then(() => this.onRequest(frame.method, params))
      .then(
        (result) => this.send({ jsonrpc: "2.0", id: frame.id, result: result ?? {} }),
        (error) =>
          this.send({
            jsonrpc: "2.0",
            id: frame.id,
            error: { code: error?.rpcCode ?? -32603, message: String(error?.message ?? error) },
          }),
      );
  }

  send(frame) {
    if (this.closed) return;
    this.process.write(`${JSON.stringify(frame)}\n`);
  }

  /** Sends a request; `timeoutMs` of 0 waits as long as it takes. */
  request(method, params, timeoutMs = 0) {
    if (this.closed) {
      return Promise.reject(this.closeError ?? new RuneAcpError("the rune acp connection is closed", { code: "CLOSED" }));
    }
    const id = this.nextId++;
    return new Promise((resolveRequest, rejectRequest) => {
      const timer =
        timeoutMs > 0
          ? setTimeout(() => {
              this.pending.delete(id);
              rejectRequest(new RuneAcpError(`rune acp did not answer ${method} within ${timeoutMs} ms`, { code: "TIMEOUT" }));
            }, timeoutMs)
          : null;
      this.pending.set(id, {
        method,
        resolve(value) {
          if (timer) clearTimeout(timer);
          resolveRequest(value);
        },
        reject(error) {
          if (timer) clearTimeout(timer);
          rejectRequest(error);
        },
      });
      this.send({ jsonrpc: "2.0", id, method, params });
    });
  }

  notify(method, params) {
    this.send({ jsonrpc: "2.0", method, params });
  }

  /** Ends standard input, then kills the process if it has not left in time. */
  async close(graceMs = 5000) {
    if (!this.closed) this.process.end();
    let timer;
    const killed = new Promise((resolveKill) => {
      timer = setTimeout(() => {
        this.process.kill();
        resolveKill();
      }, graceMs);
    });
    await Promise.race([this.process.exited, killed]);
    clearTimeout(timer);
    await this.process.exited;
  }
}
