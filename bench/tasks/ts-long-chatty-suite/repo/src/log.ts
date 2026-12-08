/** Operational log: every stock movement is written out for the audit trail. */
export function log(event: string, details: Record<string, unknown>): void {
  const parts = Object.entries(details).map(([k, v]) => `${k}=${JSON.stringify(v)}`);
  console.log(`[inventory] ${new Date(0).toISOString()} ${event} ${parts.join(" ")}`);
}
