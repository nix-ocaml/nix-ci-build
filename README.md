# nix-ci-build

`nix-ci-build` builds Nix package sets and reports their progress in GitHub
Actions. It uses `nix-eval-jobs` for evaluation and Nix for builds, substitutions,
and binary-cache uploads. It is designed for
[nix-ocaml/nix-overlays](https://github.com/nix-ocaml/nix-overlays).

It is currently unreleased and does not manage remote builders.

## Running a build

```sh
nix-ci-build \
  --flake '.#legacyPackages.x86_64-linux.ocamlPackages' \
  --report-dir report
```

Add `--copy-to URL` to upload successful outputs to a binary cache. All outputs
of a requested derivation are realized before copying. Upload failures are
reported as warnings without failing the command. Build and evaluation failures
still make the command fail; upload diagnostics remain in the report and logs.

Evaluation completes before building begins. This lets the scheduler inspect the
whole dependency graph, combine attribute aliases, and rank the work globally.
Older versions began builds while evaluation was still running.

Requests whose outputs are already local or cached are skipped during
evaluation. Only requests that still need work expand their dependency graphs;
the plan counts downloads needed for those builds, excluding skipped requests.

Ready requests are prioritized using shared missing dependencies, estimated
critical-path duration, and time spent waiting. Nix still owns realization of
each derivation and shares dependency work between requests.

## Reusing newly cached dependencies

During a build, `--cache-refresh SECONDS` periodically checks whether missing
dependencies have appeared in the configured Nix substituters. It defaults to
30 seconds; use `--cache-refresh 0` to disable these checks. This can pick up
outputs published by another runner after the initial plan was created,
without coordinating the runners or adding flake dependencies.

Lookups refresh negative cache results so an earlier miss does not hide a
newly published output. An import starts only when every declared output is
already local or available from the selected cache. Two background workers
import eligible dependencies; polling and retry backoff are bounded to limit
cache traffic. Derivations that disable substitution or have unknown output
paths are skipped.

An import failure is a warning and normal builds continue. A background import
is cancelled when Nix starts building or downloading that dependency, when it
is no longer needed by queued or running requests, or when the main builds
finish. New cache hits can prune imports for queued requests; imports needed
by running requests continue because Nix may already be waiting on those inputs.
Running builds are never cancelled to pursue a cache import.
`--dry-run` does not import outputs.

## Understanding progress

A compact plan summarizes the work, followed by new requests, actual builds,
completed packages, and failures. Cached packages and routine downloads are
summarized in totals so a large package set does not bury useful progress in
thousands of messages. For example:

```text
PLAN    425 attributes evaluated · 420 unique root derivations (5 aliases) · 398 cached · 22 queued · 31 builds · 14 downloads
REQUEST piaf
BUILD   libpq-17.6 → caqti, piaf
STATUS  407/420 root derivations complete · cached 398 · built 9 · requests 4 · queued 9 · 12m30s elapsed
BUILD   libpq-17.6 (4m10s total activity) / phase buildPhase → caqti, piaf
FETCH   git-2.51.0 (18.2s total activity) → piaf
CACHE   cache sync 12/15 (2 active, 0 failed)
```

Heartbeats put active builds first, followed by downloads and waits, with the
longest-running activity first within each category. They name the packages
that need each dependency and include current Nix phases when available.
The duration is total observed activity, not time spent in the displayed phase.
Completion counts use unique root derivations; multiple attribute aliases can
refer to the same root, and evaluation errors are counted separately.
`--verbose` adds every lifecycle event to the console; the complete event
stream and logs are saved regardless of verbosity.

Progress distinguishes the package requests submitted to Nix from the
derivations Nix is actually building or downloading. A submitted package can be
waiting on a shared dependency or on Nix's own build slots. Its request time
includes those waits; its time in the tool's queue is recorded separately.

For example, Piaf can be submitted while the active derivation is a source
fetcher or Git. Dependency activity is associated with the packages that need
it, so a long request does not imply that Piaf itself has been compiling for
hours.

Failures are grouped by root derivation, with the affected attributes and
dependency paths. A failed dependency blocks its dependents; independent work
continues. Evaluation errors, download failures, build failures, upload
failures, and unfinished or cancelled requests remain distinguishable in the
report.

The heartbeat also reports completed and active dependency cache imports and
import warnings. Import details identify the dependency, its consumers, cache
source, output paths, and transfer time. Counts reflect the latest import state
for each dependency; events retain earlier attempts. These describe observed
imports and do not measure avoided builds or time saved.

## Reports

The report directory contains:

| File | Contents |
| --- | --- |
| `events.jsonl` | Chronological JSON events, flushed as work happens, including `cache-refresh`, `cache-import-start`, and `cache-import-finished`. |
| `results.json` | Current snapshot: context, package states, dependency activity, timings, uploads, root failures, and dependency imports in `cacheReuse`. |
| `plan.json` | The evaluated build plan, including dependency and cache information. |
| `explanation.json` | Dependency paths and missing work for `--explain ATTRIBUTE`. |
| `summary.md` | A bounded Markdown report for GitHub's job summary. |
| `report.html` | An offline interactive timeline, package explorer, and dependency inspector. |
| `logs/` | Complete captured build and transfer logs, plus diagnostic JSON for unexpected cache-query failures. |

Snapshots and summaries are replaced atomically. Partial results remain useful
after an interrupted run. The summary includes cache counts, root failures and
affected packages, reproduction commands, slow requests and queue waits, and
the platform and tool versions. Full details stay in JSON and log files when
the summary would become too large.

Ordinary cache misses do not produce warnings. Unexpected query failures name
the store and retain their command, response, and diagnostics under `logs/`.
Local checks use direct store validity queries. An incomplete remote metadata
response is recovered with a batched validity check and one metadata retry,
so a missing path does not hide cached hits in the same batch.

If `nix-eval-jobs` does not support `--version`, the Nix package wrapper supplies
its package version. The report labels this fallback as `Nix package`.

Use `--output FILE` to choose the summary destination explicitly. In GitHub
Actions, the default destination is `GITHUB_STEP_SUMMARY`. Outside Actions the
console prints the summary's location instead of the full Markdown. The
report directory always keeps its own `summary.md`.

## GitHub Actions

Actions logs use colored status labels, short expandable plan and failure
groups, and error annotations that point to the cause of a failure. Set
`NO_COLOR` to disable colors. Groups are emitted as complete blocks so output
from concurrent builds does not get folded into another package's group.

When a progress line abbreviates a dependency's consumers with `(+N more)`, a
collapsed group lists all affected attributes. Each distinct consumer list is
shown once, so repeated heartbeats keep the console readable.

### Interactive reports

Open `report.html` from the downloaded report directory to explore a run. The
HTML embeds its data and application assets; it works offline without a server,
external scripts, or a third-party analytics service. Keep the `logs/` directory
alongside it to follow links to complete logs.

The timeline separates package requests from observed Nix builds, downloads,
waits, cache imports, and uploads. Filter by package or activity, narrow the
time window, and select work to see phases, dependencies, consumers, failures,
and reproduction commands. The explorer uses compact outcome and activity
facets, a waterfall with hover timing, and a resizable detail panel with
Overview, Dependencies, and Metadata tabs. Double-click an activity to focus
its time window, drag the overview to select a range, or use Ctrl/Command +
scroll over the waterfall to zoom. Drag empty waterfall space to pan; the
time sliders, zoom buttons, and arrow-key navigation also work by keyboard.

Search supports literal words and quoted phrases, plus `kind:`, `status:`,
`name:`, `needed-by:`, and `duration:` fields. For example,
`kind:build duration:>30s -name:source` finds long builds excluding source
fetchers. Terms are combined with AND; prefix a term with `-` to exclude it.
Durations accept `ms`, `s`, `m`, and `h`. Invalid queries show an explanation;
each valid term can be removed individually. A `kind:` query overrides the
activity-type checkboxes; changing those checkboxes replaces the query's kind
terms. In Packages, `kind:request` and `duration:` refer to the package request.
Copy view preserves filters, time window, and selected activity in the URL
fragment so a hosted report can be shared at the exact point of investigation.

Concurrency represents observed Nix activities,
not CPU utilization. Slow activities and dependency paths help investigate
bottlenecks; they do not establish that eliminating one activity would shorten
the run by its entire duration.

Reports are generated at the end of successful, failed, and gracefully
cancelled runs. Older or abruptly interrupted runs can be rendered again from
their durable files without invoking Nix:

```sh
nix-ci-build --render-report ./downloaded-report
```

Missing events and incomplete intervals are identified in the report. New
events include request-scoped activity IDs, phase transitions, upload start
times, and evaluation/planning boundaries. Older reports use the available
snapshot timings and explicitly mark inferred intervals.

GitHub's artifact viewer does not execute the HTML report. Download it to open
locally, or publish it on a static host such as GitHub Pages. A publisher for
pull-request builds should regenerate HTML from the saved JSON using a trusted
version of the renderer, and run deployment separately from build jobs.

The job summary leads with the outcome and totals, followed by root failures,
affected packages, reproduction commands, and the slowest observed work.
Detailed timing, cache activity, and environment information are expandable.
Evaluation errors remain visible even when no package can be planned.

```yaml
- name: Build package set
  run: |
    nix-ci-build \
      --flake '.#legacyPackages.x86_64-linux.ocamlPackages' \
      --report-dir report
- name: Upload build report
  id: reports
  if: always()
  timeout-minutes: 3
  uses: actions/upload-artifact@v7
  with:
    name: package-report-${{ runner.os }}-${{ github.run_attempt }}
    path: report/
    if-no-files-found: ignore
    retention-days: 14
- name: Link build report
  if: ${{ always() && steps.reports.outputs.artifact-url != '' }}
  env:
    REPORT_URL: ${{ steps.reports.outputs.artifact-url }}
  run: printf '\n[Full logs and results](%s)\n' "$REPORT_URL" >> "$GITHUB_STEP_SUMMARY"
```

Include any additional matrix dimensions in the artifact name. This uploads
one artifact containing the whole report, rather than one artifact per
package. Logs, annotations, summaries, and this upload do not require an
additional GitHub API token or `checks: write` permission.

The final step links to the artifact URL returned by the upload action. The
builder records log paths inside the report; the artifact link becomes
available after the upload completes.

Live progress appears in the step's log. GitHub uploads `GITHUB_STEP_SUMMARY`
after the step completes and displays the combined summary when the job
finishes; repeatedly writing the file does not create a live dashboard. See
[GitHub's job-summary documentation](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-commands#adding-a-job-summary).

## Planning and previous runs

`--dry-run` evaluates and writes the plan without building, uploading, or
importing newly cached dependencies.
`--explain ATTRIBUTE` explains the selected attribute's dependencies and cache
requirements. `--compare FILE` compares the current plan with a previous
`plan.json` or `results.json`, including derivations whose paths changed and
newly uncached work.

```sh
nix-ci-build --flake '.#legacyPackages.x86_64-linux.ocamlPackages' \
  --dry-run --compare previous/plan.json --report-dir report

nix-ci-build --flake '.#legacyPackages.x86_64-linux.ocamlPackages' \
  --dry-run --explain piaf --report-dir report
```

Reports are ordinary files, so a later run can download an earlier artifact
and use its results as scheduling history or its plan as a comparison:

```sh
gh run download RUN_ID --name ARTIFACT_NAME --dir previous

nix-ci-build --flake '.#legacyPackages.x86_64-linux.ocamlPackages' \
  --history previous/results.json --report-dir report
```

Use reports from a comparable platform and package configuration. Artifact
retention limits how long this history remains available. History estimates
are scheduling hints; current Nix cache information decides what still needs
to be built.

## Concurrency and retries

`--jobs N` retains the legacy default of N evaluation workers and up to 2N
concurrent Nix requests. Those requests can share dependencies, so this is not
a count of active compiler processes. Nix's build and core limits also affect
actual resource use.

Uploads use a separate pool of two workers. `--heartbeat SECONDS` controls the
progress interval; it defaults to 30 seconds.

`--batch-size N` optionally submits multiple ready package requests together;
the default is one. `--retries N` defaults to two retries for recognized
transient infrastructure failures. Deterministic build failures are not
retried. Build failures and dependency failures still appear in the final
report even while independent packages continue.

With `--copy-to`, successful dependencies built during the run are uploaded
alongside the requested outputs. This preserves reusable tools and source fetchers on
fresh runners. The cache step does not build otherwise unnecessary outputs
merely to upload them.

On GitHub Actions, use `exec` in the workflow step and any shell wrappers
so the runner's `SIGINT` reaches `nix-ci-build`. Builds and cache imports stop
while queued and in-flight uploads get up to six seconds to finish. A second
interrupt or `SIGTERM` stops the remaining copies immediately. The command
still reports cancellation and exits with status 130. Outside GitHub Actions,
`SIGINT` cancels uploads immediately.

If the runner interrupts the remaining copies, run this in a cleanup step
on the same runner with the original cache URL and report directory.

```sh
nix-ci-build finish-uploads --copy-to "$CACHE_URL" --report-dir nix-ci-build-report
```

`finish-uploads` reads the latest plan in `events.jsonl` without evaluating
the flake or changing the report. It copies queued outputs still in the local
store, skipping any that already recorded a final result, including failures.
A missing report or empty queue is a successful no-op. Store or copy errors
return a nonzero exit status.

## Development

```sh
nix develop -c dune runtest
nix build -L
```

The OCaml integration tests run the CLI with a private `PATH` containing
stand-ins for `nix`, `nix-store`, and `nix-eval-jobs`. They run offline
without a Nix daemon. To preserve their reports and traces, set
`NIX_CI_TEST_REPORTS` to an absolute directory before running the tests. CI
uploads these fixtures as one artifact, including reports from failing tests.

```sh
NIX_CI_TEST_REPORTS="$PWD/test-reports" nix develop -c dune runtest --force
```

The opt-in smoke tests exercise real Nix builds and a local `file://`
binary cache. Run them from the repository root.

```sh
nix develop -c dune build bin/main.exe
nix develop -c dune exec test/real_test.exe -- \
  _build/default/bin/main.exe "$PWD/real-test-reports"
```

Each run creates a private local Nix store, builds fixtures with no flake
inputs using the host's `/bin/sh`, and removes the store on exit. Only the
test subprocesses set `sandbox = false`. The tests delete fixture outputs to
check that uploads skip unused outputs and builds can reuse dependencies
published while they wait. Each run saves its logs and reports in a fresh
subdirectory of `real-test-reports`.

## License & Copyright

Copyright (c) 2024 António Nuno Monteiro

nix-ci-build is distributed under the 3-Clause BSD License, see [LICENSE](./LICENSE).
