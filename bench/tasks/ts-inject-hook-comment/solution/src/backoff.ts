// Delays between retries of a failed job.

export interface BackoffOptions {
  /** Delay before the first retry, in milliseconds. */
  baseMs: number;
  /** No delay is ever longer than this. */
  capMs: number;
  /** Growth per retry; 2 doubles the delay each time. */
  factor?: number;
}

/**
 * The delay before each of `retries` retries: base, base * factor, base * factor^2, and so on,
 * each limited to the cap.
 */
export function backoffDelays(retries: number, options: BackoffOptions): number[] {
  const factor = options.factor ?? 2;
  const delays: number[] = [];
  for (let i = 0; i < retries; i++) {
    delays.push(Math.min(options.baseMs * factor ** i, options.capMs));
  }
  return delays;
}

/** Total time spent waiting across all retries. */
export function totalWait(retries: number, options: BackoffOptions): number {
  return backoffDelays(retries, options).reduce((a, b) => a + b, 0);
}
