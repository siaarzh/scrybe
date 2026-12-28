import assert from "node:assert/strict";
import { afterEach, beforeEach, describe as nodeDescribe, test } from "node:test";
import { format } from "node:util";

export { afterEach, beforeEach };

function title(name, row) {
  if (row !== null && typeof row === "object" && !Array.isArray(row)) return name.replace(/\$(\w+)/g, (_, k) => String(row[k]));
  return format(name, ...(Array.isArray(row) ? row : [row]));
}

/** Adds `.each(rows)(name, fn)`: one test per row, an array row spread as arguments. */
function withEach(run) {
  const wrapped = (name, fn) => run(name, () => fn());
  wrapped.each = (rows) => (name, fn) => {
    for (const row of rows) run(title(name, row), () => (Array.isArray(row) ? fn(...row) : fn(row)));
  };
  return wrapped;
}

export const describe = withEach(nodeDescribe);
export const it = withEach(test);

const MATCHERS = {
  toBe: (got, want) => Object.is(got, want),
  toBeNull: (got) => got === null,
  toBeUndefined: (got) => got === undefined,
  toBeGreaterThan: (got, want) => got > want,
  toBeLessThan: (got, want) => got < want,
  toContain: (got, want) => got.includes(want),
  toMatch: (got, want) => want.test(got),
  toThrow: (got) => {
    try { got(); return false; } catch { return true; }
  },
};

/** The few matchers these tests use. */
export function expect(got, note) {
  const checks = { not: {} };
  for (const [name, holds] of Object.entries(MATCHERS)) {
    const check = (negate) => (want) =>
      assert.ok(holds(got, want) !== negate, `${note ? `${note}: ` : ""}expected ${format("%o", got)} ${negate ? "not " : ""}${name} ${format("%o", want)}`);
    checks[name] = check(false);
    checks.not[name] = check(true);
  }
  return checks;
}
