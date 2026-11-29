/** Duration strings for CLI and tool input. */

const UNITS: Readonly<Record<string, number>> = {
  ms: 1,
  s: 1_000,
  m: 60_000,
  h: 3_600_000,
  d: 86_400_000,
};

/**
 * Parse a positive duration such as `30m`, `1h` or `7d`. The result is milliseconds.
 * Fractions and bare numbers are rejected: an age must name its unit.
 */
export function parseDurationMs(value: string): number {
  const match = /^(\d+)(ms|s|m|h|d)$/.exec(value.trim());
  if (!match) {
    throw new Error(`invalid duration ${JSON.stringify(value)}; use a value such as 30m, 1h or 7d`);
  }
  const amount = Number(match[1]);
  const unit = match[2] as keyof typeof UNITS;
  const ms = amount * UNITS[unit]!;
  if (!Number.isSafeInteger(ms) || ms <= 0) {
    throw new Error(`invalid duration ${JSON.stringify(value)}; it must be positive`);
  }
  return ms;
}
