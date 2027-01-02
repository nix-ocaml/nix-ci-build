import test from "node:test";
import assert from "node:assert/strict";
import { diffDerivations, packageEvidence } from "./package-model.js";

const before = {
  drvPath: "/nix/store/a-libpq-17.drv",
  name: "libpq-17",
  system: "aarch64-darwin",
  status: "built",
  durationSeconds: 7,
  hasMetadata: true,
  dependencies: ["/nix/store/a-zlib.drv", "/nix/store/c-openssl.drv"],
  outputs: ["/nix/store/a-libpq-17"],
};

test("diffs exact, distinct paths even when package names are unchanged", () => {
  const after = {
    ...before,
    drvPath: "/nix/store/b-libpq-17.drv",
    dependencies: [
      "/nix/store/b-zlib.drv",
      "/nix/store/c-openssl.drv",
      "/nix/store/b-zlib.drv",
    ],
    outputs: ["/nix/store/b-libpq-17-dev", "/nix/store/b-libpq-17"],
    durationSeconds: 0,
  };
  const diff = diffDerivations(before, after);
  assert.deepEqual(diff, {
    changed: true,
    inputs: {
      added: ["/nix/store/b-zlib.drv"],
      removed: ["/nix/store/a-zlib.drv"],
      unchanged: 1,
    },
    outputs: {
      added: ["/nix/store/b-libpq-17", "/nix/store/b-libpq-17-dev"],
      removed: before.outputs,
      unchanged: 0,
    },
    seconds: -7,
  });
  const explanation = packageEvidence(after, diff);
  assert.match(explanation, /direct inputs such as .*zlib can explain/);
  assert.match(explanation, /miss cannot be confirmed/);
});

test("handles empty sets separately from absent or incomplete metadata", () => {
  assert.equal(diffDerivations(null, before), null);
  const empty = diffDerivations(before, { ...before, dependencies: [] });
  assert.deepEqual(empty.inputs.removed, before.dependencies);
  for (const current of [
    { ...before, dependencies: undefined, outputs: undefined },
    { ...before, hasMetadata: false, dependencies: [], outputs: [] },
  ]) {
    const diff = diffDerivations(before, current);
    assert.equal(diff.inputs, null);
    assert.equal(diff.outputs, null);
  }
  const changed = diffDerivations(before, { ...before, drvPath: "other.drv" });
  assert.match(packageEvidence(before, changed), /parameters may have changed/);
});

test("preserves derivation identity despite input order or duplicate evidence", () => {
  const diff = diffDerivations(before, {
    ...before,
    dependencies: [...before.dependencies, before.dependencies[1]].reverse(),
  });
  assert.deepEqual(diff.inputs, { added: [], removed: [], unchanged: 2 });
  assert.equal(diff.changed, false);
  assert.equal(diff.seconds, 0);
  assert.match(packageEvidence(before, diff), /derivation is unchanged/);
});

test("compares time only between like, measured activities", () => {
  for (const patch of [
    { durationSeconds: null },
    { durationSeconds: -1 },
    { durationSeconds: Infinity },
    { status: "downloaded" },
    { status: "cached" },
  ])
    assert.equal(
      diffDerivations(before, { ...before, ...patch }).seconds,
      null,
    );
  const downloaded = { ...before, status: "downloaded" };
  assert.equal(
    diffDerivations(downloaded, { ...downloaded, durationSeconds: 9 }).seconds,
    2,
  );
});

test("cache explanations use individual outcomes and keep mixed evidence visible", () => {
  const describe = (status, evidence = []) =>
    packageEvidence({ status, evidence }, null);
  assert.match(describe("built", ["build", "download"]), /Download activity/);
  assert.match(describe("downloaded"), /download completed/);
  assert.match(describe("success"), /obtained is unknown/);
  assert.match(describe("cached"), /reported as cached/);
  assert.match(describe("cached", ["build"]), /Build activity/);
  assert.match(
    packageEvidence({ status: "cached", cachedAtPlanning: true }, null),
    /planner found every requested output/,
  );
  for (const status of ["downloaded", "built"]) {
    const evidence = packageEvidence(
      { status, uncachedAtPlanning: true },
      null,
    );
    assert.match(evidence, /missing from the planner/);
    assert.match(
      evidence,
      status === "built" ? /build completed/ : /download completed/,
    );
  }
  assert.match(describe("failed", ["build"]), /reuse is unconfirmed/);
  assert.match(describe("planned"), /No package-level/);
});

test("one replacement of the same named input identifies the changed derivation", () => {
  const diff = diffDerivations(
    {
      drvPath: "before.drv",
      dependencies: [
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source.drv",
        "lib.drv",
      ],
    },
    {
      drvPath: "after.drv",
      dependencies: [
        "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-source.drv",
        "lib.drv",
      ],
    },
  );
  const evidence = packageEvidence(
    { status: "built", uncachedAtPlanning: true, missingOutputs: ["/out"] },
    diff,
  );
  assert.match(evidence, /One requested output was missing/);
  assert.match(evidence, /only direct input that changed was source/);
});
