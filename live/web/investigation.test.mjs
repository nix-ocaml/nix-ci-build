import assert from "node:assert/strict";
import test from "node:test";
import { groupFailures } from "./failures.js";
import { failureRange } from "./package-model.js";

test("a repeated failing path groups jobs while identical names alone do not", () => {
  const failure = (path) => ({ packages: [{ name: "lib", path }] });
  const a = failure("a.drv"),
    b = failure("a.drv");
  const groups = groupFailures([a, b, failure("b.drv"), failure(), failure()]);
  assert.equal(groups.length, 1);
  assert.deepEqual(groups[0].jobs, [a, b]);
});

test("observed failure history keeps unknown gaps distinct from successful builds", () => {
  const entry = (status) => ({ package: { status } });
  const first = entry("failed"),
    lastSuccess = entry("built");
  const history = [
    entry("cached"),
    first,
    { package: null },
    lastSuccess,
    entry("failed"),
  ];
  assert.deepEqual(failureRange(entry("failed"), history), {
    first,
    lastSuccess,
    gap: true,
  });
  assert.equal(failureRange(lastSuccess, history), null);
});
