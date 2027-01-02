# Shared dependency builds

Several package sets can need the same compiler, source fetcher, or native
library. Starting each set on an independent runner can build that derivation
several times before any runner publishes it. A shared plan assigns each
missing derivation to one execution group before the runners start.

The planner evaluates the sets once, checks the read caches, and emits two
matrices: shared prerequisites and package work. Workers import the saved
derivations, fetch their required outputs, and run the existing scheduler,
uploader, and reports. They do not evaluate the original flakes again.

## Configure the sets and runners

Create a JSON file such as `ci-sets.json`:

```json
{
  "sets": [
    {
      "id": "native-5.4",
      "flake": ".#hydraJobs.x86_64-linux.build_5_4"
    },
    {
      "id": "musl-5.4",
      "flake": ".#hydraJobs.x86_64-linux.musl_5_4"
    },
    {
      "id": "musl-5.6",
      "flake": ".#hydraJobs.x86_64-linux.musl_5_6"
    }
  ],
  "runners": {
    "x86_64-linux": "ubuntu-latest",
    "aarch64-linux": ["self-hosted", "linux", "arm64"]
  }
}
```

Use the actual attribute paths exposed by your flake. Set IDs must be unique.
For GitHub Actions, runner entries can be a label or an array of labels. The map is
keyed by the derivation's **build system**, so a cross compilation job normally
runs on the machine that executes its compiler, not on its output target.
Configure runner capacity, Nix system features, sandbox policy, and any remote
builders separately. The planner does not discover those capabilities.
Omit `runners` when using the local executor; the execution plan is independent
of GitHub's matrix format.

Plan the work:

```sh
nix-ci-build \
  --plan-sets ci-sets.json \
  --copy-from https://cache.example.org \
  --copy-from https://cache.nixos.org \
  --report-dir shared-plan
```

`--copy-from` is repeatable. When provided, the list replaces the configured
read caches for planning and execution. With no explicit list, the configured
Nix substituters are used. The planner counts remote availability; an output
present only on the planning machine still needs an owner or a shared cache.

For simple attribute paths from one flake, the planner uses
`nix-eval-jobs --select` to evaluate up to four sets together when supported.
Batches share the `--jobs` worker budget, with 1,536 MiB per evaluation
worker on supported versions. Different flakes and
complex selectors keep their individual evaluations. When the configured
substituters match the read caches, a shallow cache check can confirm
remote outputs during evaluation. The planner checks any remaining outputs
directly, including local outputs of partially cached derivations.

The directory contains:

| Path | Purpose |
| --- | --- |
| `execution-plan.json` | Versioned graph, exact output selections, group ownership, prerequisites, and evaluated attributes. |
| `matrix-shared.json` | With GitHub runners configured, one entry per shared prerequisite group. |
| `matrix-packages.json` | With GitHub runners configured, one entry per package execution group. |
| `evaluation.json` | Evaluated attributes and evaluation errors. |
| `store/` | A portable file binary cache containing the derivation and source closure. |
| `summary.md`, `logs/` | The human-readable plan and planning diagnostics. |

Transfer the **whole directory**, including `store/`, to every worker. A JSON
plan alone does not contain the recipes or source paths that Nix needs.
Evaluation errors stop planning and remain in `evaluation.json`.

## Execute a group

Use a group ID from either matrix:

```sh
nix-ci-build \
  --execute-plan shared-plan \
  --group GROUP_ID \
  --copy-from https://cache.example.org \
  --copy-from https://cache.nixos.org \
  --copy-to 's3://example-nix-cache' \
  --report-dir report
```

`--copy-to` is required for workers. The destination must be readable by later
workers through their read caches. Configure the usual Nix cache credentials,
trusted public keys, and signing settings on the runners; the tool does not
provision them. Production builds retain Nix's normal signature verification.

Before building, a worker imports the saved recipes and required prerequisite
outputs, then checks the current missing work against its assigned ownership.
An unavailable prerequisite fails the group before it can be rebuilt there.
Cache availability is refreshed on the worker; the planner's cache results do
not authorize skipping work. Build requests name the selected outputs rather
than requesting every output of each derivation.

A producer checks publication at the destination and verifies the archives
needed by other workers through the configured read caches. This extra read
applies only to outputs passed between groups. Consumers import and pin their
own prerequisites. Both operations try alternate caches and retry outstanding
paths after 1, 2 and 4 seconds. If no cache can supply a path, the worker fails
and retains the per-attempt logs. Consumers never take over a missing build.

### Diagnosing missing archives

A cache can still serve a `.narinfo` after its referenced archive expires.
The ordinary builder reports a warning and an `unexpected-build` event if
Nix builds a derivation scheduled for download. Check the affected path on
the consumer's endpoint with `nix store verify --store URL STORE_PATH`.
Metadata checks alone can succeed even when the archive is gone.

Try another trusted read cache or restore the missing object from a known
good copy. Match both the uncompressed NAR hash and the compressed file hash
and size in the original signed metadata before restoring its exact URL.
Verify the path again from the read endpoint. Plain `nix copy` may skip paths
when their metadata is present. Multiple metadata records can refer to one
archive, so age-based expiration can break newer records.

## Run the plan locally

The local executor starts a group as soon as its own prerequisites have
succeeded and published their outputs:

```sh
nix-ci-build \
  --run-plan shared-plan \
  --workers 4 \
  --copy-from https://cache.example.org \
  --copy-from https://cache.nixos.org \
  --copy-to 's3://example-nix-cache' \
  --report-dir shared-reports
```

`--workers` limits concurrent groups. `--jobs` controls the build concurrency
inside each worker. Unrelated groups continue after a failure; descendants of
a failed group are recorded as blocked. Every worker uses the saved derivations
and the same publication checks as an explicitly invoked `--execute-plan`.

This adapter runs child processes on the current machine. It accepts systems
listed in Nix's `system` and `extra-platforms` configuration; it does not create
remote machines or discover a runner fleet. Concurrent groups share the local
Nix store, while the publication cache provides the explicit handoff between
their assigned work.

The report directory retains scheduler events and run state, with worker
attempts under `runs/RUN/GROUP/ATTEMPT/`. The executor also creates an aggregate
report under `aggregate/`. This provides durable evidence of what happened;
automatic resume, leases, and coordination between separate runs are not yet
implemented.

## Combine worker reports

Collect the plan and the reports from every worker, including failed attempts:

```sh
nix-ci-build \
  --aggregate-plan shared-plan \
  --reports downloaded-reports \
  --report-dir combined-report
```

Report discovery is recursive, so each downloaded artifact can keep its own
directory. The combined report relates execution attempts to plan ownership,
prerequisites, and observed outcomes. Worker execution traces time recipe
imports, cache refresh, prerequisite imports, execution, and publication.
Per-derivation activity remains available in the original worker reports.

Bootstrap work outside the executable can be recorded in `bootstrap.json` in
an attempt's report directory. Include `groupId`, `runId`, `attemptId`, `status`,
`startedAt`, `finishedAt` (Unix seconds), and `durationSeconds`; include `error`
when bootstrap fails. The planner can place its own bootstrap metadata at
`shared-plan/bootstrap.json`.

Export `NIX_CI_BUILD_RUN_ID` and `NIX_CI_BUILD_ATTEMPT_ID` before invoking
`--execute-plan`, and use those exact values in the bootstrap JSON. Use one run
ID across its groups and a new attempt ID for each retry. Without these
variables, the worker chooses its own IDs, so independently chosen bootstrap
IDs would describe a separate attempt.

## GitHub Actions

The [reusable build workflow](github-actions.md) packages this setup for callers.
Use it for a package-set integration; the details below describe its underlying
matrix protocol and the separate low-level demo.

The planner appends `shared`, `packages`, `has-shared`, and `has-packages` to
`GITHUB_OUTPUT`. Outside Actions, use `--github-output FILE` to write the same
values. Both matrix values are compact JSON objects with an `include` array;
entries contain `group`, `system`, `runner`, and `consumers`.

The [runnable demo](../.github/workflows/shared-plan-demo.yml) uses four stages:
one planner, a shared-prerequisite matrix, a package matrix, and an always-run
aggregate report. Its fixture has
two named sets that share different outputs of one tool, two private branches,
and an attribute alias. The fixture uses shell builtins rather than a real
compiler. Builder ledgers verify that the shared tool runs once and that each
package runner builds only its owned derivations.

The planner builds this revision of `nix-ci-build` once and exports its exact
store closure as an artifact. Every worker imports that closure and executes
the same binary. Tool compilation and tool import timings are recorded
separately from package work. This avoids asking every fresh runner to build
the builder itself before it can execute its assigned group.
All demo runners are `x86_64-linux`. For heterogeneous runners, publish a builder
closure for each build system and select the matching artifact on each worker.

The demo passes tiny `file://` output caches through artifacts from the same
workflow run. It needs no external cache credentials. It disables sandboxing
for its host-shell fixture and signature checking on its temporary worker
runners. The latter is set in the Nix installation configuration, before the
daemon opens its store; a per-step `NIX_CONFIG` override is insufficient.
Those settings are not a production cache configuration. The ordinary
derivation bundle is separate from the built-output cache artifacts.

For a package-set workflow, keep the job and matrix structure, replace the
fixture setup with your sets JSON, and pass your durable cache URLs to both
stages. The cache upload/download artifact steps are then unnecessary; retain
the execution-plan artifact and the per-group reports. No additional flake
input or coordination service is required.

Keep these workflow rules when adapting it:

- Guard each matrix with its `has-*` output. GitHub evaluates the job condition
  before expanding its matrix, so an empty prerequisite stage can be skipped.
- Set `fail-fast: false` on both matrices. Keep build failures as failures;
  do not use `continue-on-error` on the build jobs.
- Let packages run after a failed or skipped prerequisite stage with
  `!cancelled() && needs.plan.result == 'success'` and the package guard.
  Each worker checks its own required outputs, so unaffected groups can finish.
- Upload reports with `if: always()` and unique group names, including reports
  from failed groups. A failed producer remains visible as a failed job.
- Run aggregation with `if: always()` after all stages, downloading the plan
  and all available worker reports. A missing report must remain visible;
  aggregation does not convert a failed worker into a successful build.

These conditions follow GitHub's [job dependency and matrix rules](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax#jobsjob_idif)
and [status check functions](https://docs.github.com/en/actions/reference/workflows-and-actions/expressions#status-check-functions).
GitHub's [dynamic matrix example](https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/run-job-variations#using-an-output-to-define-two-matrices)
shows the same pattern of publishing JSON from a preceding job.

## Current boundaries

The first version groups connected missing shared dependencies into one
prerequisite job. It uses weakly connected components: dependencies connected
through their shared work stay together, even if a particular downstream
package needs only part of that component. This guarantees one owner without
introducing dependencies between prerequisite jobs, but a large shared
toolchain can become one large job.

In the GitHub template, package jobs wait for the entire shared matrix to finish. GitHub's static job
graph does not give individual dynamic matrix entries arbitrary `needs`
relationships. The plan records each group's real prerequisites, and workers
enforce those boundaries. The local executor instead dispatches according to
each group's individual prerequisites.

Shared components spanning incompatible build systems fail planning. Unknown
required output paths and missing graph nodes also fail rather than producing
a plan that another runner cannot execute. Cached work is pruned before shared
ownership is assigned. Sharing uses derivation identity, not package names or
similar source code; distinct compiler options or dependency paths remain
distinct builds.

GitHub limits a matrix to 256 jobs and limits the size of job outputs. Keep
large plan graphs in the artifact, with only the compact matrices in job
outputs. Split oversized sets into separate workflow runs if necessary. See
[GitHub's matrix limits](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax#jobsjob_idstrategymatrix).

Run the three smoke tests from the repository root. Each uses real Nix
with private stores and retains its logs in a fresh directory.

```sh
nix develop -c dune build bin/main.exe
nix develop -c dune exec test/shared_plan_real.exe -- \
  _build/default/bin/main.exe --directory "$PWD/shared-plan-test-reports"
nix develop -c dune exec test/shared_runner_real.exe -- \
  _build/default/bin/main.exe --directory "$PWD/shared-runner-test-reports"
nix develop -c dune exec test/shared_cancel_real.exe -- \
  _build/default/bin/main.exe --directory "$PWD/shared-cancel-test-reports"
```

## Bounded comparison with real packages

The [comparison workflow](../.github/workflows/shared-plan-benchmark.yml) builds
the unmodified OCaml 5.5 `fmt` and `astring` packages from this repository's
locked nix-overlays revision. Both consume the exact same `topkg` derivation.
It compares two independent package workers with a shared prerequisite worker
followed by two package workers. Each worker receives a fresh Linux chroot
store, preserving the original `/nix/store` identities.

The harness copies compiler, tools, libraries, and source archives from the
read caches into a private seed cache. It never builds those prerequisites. It
stops if any prerequisite is unavailable, if the seed exceeds 2 GiB of NAR
content, or if a plan or worker would build anything except the exact three
selected derivations. Only the independent workers receive separate output
caches; coordinated workers share a publication cache. Upstream caches cannot
supply the deliberately withheld outputs during either case.

Run it on Linux after building the tool:

```sh
nix build --accept-flake-config
nix develop -c dune exec test/shared_plan_benchmark.exe -- --self-test
_build/default/test/shared_plan_benchmark.exe result/bin/nix-ci-build \
  --directory "$PWD/shared-plan-benchmark"
```

The `musl-lwt` scenario compares two real package sets: OCaml 5.5 and 5.6 Lwt
cross compiled for musl. Both directly consume the same compiled `libev`
derivation. It withholds only those three derivations and uses the same fresh
stores, frozen seed, and ownership checks as the default comparison. The
expected count remains four builds independently and three with coordination.
Pass an immutable source from the exact nix-overlays checkout being tested:

```sh
overlay_snapshot=$(nix flake archive --json /path/to/nix-overlays | jq -r .path)
_build/default/test/shared_plan_benchmark.exe result/bin/nix-ci-build \
  --scenario musl-lwt --nix-overlays-ref "path:$overlay_snapshot" \
  --directory "$PWD/shared-musl-benchmark"
```

A full `github:nix-ocaml/nix-overlays/<40-character-commit>` reference is also
accepted. This scenario enforces the 2 GiB seed ceiling and a 20 minute work
deadline, followed by up to five seconds of process cleanup. It sends SIGTERM
to the command's process group before escalating to SIGKILL. Tool bootstrap
is outside that deadline and remains a separate workflow measurement. No
production cache receives these deliberately repeated builds.

The chosen directory must not exist. Nix's
[chroot stores](https://nix.dev/manual/nix/2.35/store/types/local-store#local-chroot-store)
require Linux mount and user namespaces; the Actions workflow runs this command
as root to create its private stores. It does not delete or rebuild paths in
the machine's ordinary store. Private cache artifacts are unsigned, with
signature checking disabled only in the harness's own Nix configuration.
Worker stores and build temporary directories use a fresh directory under
`/tmp`, outside the runner's private home. This lets sandboxed processes reach
their own store without inheriting host root permissions. The directory is
retained on failure and recorded as `workerStoreDirectory` in `benchmark.json`;
plans, logs, and reports stay in the chosen artifact directory.

`benchmark.json` and `summary.md` report observed completed build activities,
wall time, planning time, seed sizes, and published cache file sizes. The
expected result is four builds independently (`topkg` twice) and three with
coordination (`topkg` once); the experiment verifies this against worker
activity. It also retains the exact recipe identities, command logs,
preflight checks, phase timings, and combined reports. Cache sizes are bytes on
disk, not measured network traffic, and build activity is elapsed build time,
not CPU time. For these small packages, an extra worker handoff can outweigh
the avoided build; the report presents the measured tradeoff.

The [first successful Linux comparison](https://github.com/nix-ocaml/nix-ci-build/actions/runs/43441414870)
observed four builds independently and three with coordination: `topkg` ran
twice versus once. Total observed build activity fell from 13.59 s to 8.15 s,
while worker wall time rose from 12.04 s to 14.55 s. This is one small workload,
with seed and tool bootstrap costs excluded; it demonstrates avoided duplicate
work, not a general wall-time speedup. All five workers passed their ownership
and publication checks.
