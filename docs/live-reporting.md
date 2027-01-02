# Live GitHub builds

The [distributed workflow](https://github.com/nix-ocaml/nix-ci-build-action)
runs the planner and workers. This repository supplies the shared reporter,
protobuf contract, collector and dashboard.

## Connect a workflow

Install the [GitHub App](#connect-users-and-teams-with-a-github-app) on the
repository to see workflow starts, runner queues, steps and conclusions.
The collector uses the installation's Actions read access to import the plan
and finished workers as artifacts become available. It also checks the final
combined report. No dashboard variables or secrets are needed for this mode.

```yaml
name: Packages
on: [push, pull_request]
permissions:
  contents: read

jobs:
  packages:
    uses: nix-ocaml/nix-ci-build-action/.github/workflows/build.yml@main
    with:
      sets: |
        .#packages.x86_64-linux
        .#checks.x86_64-linux
```

For reproducible builds, pin the workflow to a commit that includes
[the reporting integration](https://github.com/nix-ocaml/nix-ci-build-action/pull/2).
For progress **inside** a job, set the repository variable
`NIX_CI_LIVE_ENDPOINT` to the trusted collector's HTTPS gRPC origin. Give
the caller `id-token: write` alongside `contents: read`. The bundled reporter
gets the dashboard link when it registers and adds it to the job summary.
Leave the endpoint unset to use artifacts alone.

**Live reporting automatically streams [unredacted derivation logs](#derivation-logs)
for trusted builds.** Keep secrets out of build output. Everyone with access
to the run on the dashboard can read and download these logs.

The Pipeline tab aligns GitHub's runner queue and steps with Nix phases and
package activity underneath. Drag across a row to zoom, double-click to reset,
or select a job for step timings and a link to its package waterfall. Path
imports include dependencies from existing caches. The count from other
workers includes only paths reported as published by a declared prerequisite
and imported by that consumer. Neither count estimates builds avoided.

The [demo](../.github/workflows/shared-plan-demo.yml) exercises the reporter
CLI directly. Its manual dispatch accepts `live-endpoint` and `report-url`.
The standalone reporter's `--report-url` option overrides the browser origin,
for example when tunneling to a local collector.

## Investigate a run

- **Pipeline** follows the last job to finish back through its latest finishing
  prerequisites. Select a job on the critical path to see its steps, or use
  **Only show path** to filter both the timeline and its concurrency chart.
  This uses declared dependencies and known barriers in the reusable workflow.
  Jobs without dependency evidence stand alone. The path can change during a
  live run. Queue time that overlaps earlier jobs counts once.
- **Impact** compares all requested roots by package set and attribute. The
  PR pipeline links to the report. Filter by change, set, attribute or cache
  state and open either version of a package. Totals count a derivation once
  across aliases. A moved alias or changed output selection takes precedence
  over unchanged aliases. Counts of downstream roots cover recorded edges
  only. Older plans may support only exact store path overlap.
- **Compare** separates initial runner wait from execution and breaks out
  planner setup, builder bootstrap, evaluation, workers and cache coverage.
  The automatic baseline is a successful earlier run of the same repository
  and workflow with the same timing source. A push at the PR base takes
  precedence, then an earlier attempt, the same PR, branch, default branch
  and latest success.
  Choose another baseline to pin it in the link. An increase of at least
  10 seconds **and** 10% between successful runs flags a possible regression.
  Medians use 3 to 10 recent successes. The timeline and job breakdowns
  overlap, so their times should not be summed.
- **Packages** searches by package, attribute or store path, including roots
  that never started a worker. Filter by **Uncached at planning** to find
  missing requested outputs, even if a worker later downloaded them. Older
  partial plans only have totals and cannot identify individual misses.
  Select a result to compare exact input and
  output paths, follow direct dependencies in either direction, or inspect
  the last ten runs of that workflow. History uses package set and
  attribute when recorded. Older reports use exact paths or a unique name
  or attribute on the same system. Ambiguous matches stay unresolved.
- **Graph** in package details follows inputs and consumers. Search for a
  reachable dependency to see a shortest recorded path, or choose **Trace
  changes** to follow changed inputs across revisions. Selectors distinguish
  outputs of the same derivation. Cached inputs can end traversal early.
  The view marks missing definitions and bounded or ambiguous comparisons.
  Copy the URL to share the current path with a teammate.
- **Diagnostics** links failed jobs to observed steps, package failures,
  downstream jobs and runner logs. Failures with the same derivation path
  are grouped. Package details show the earliest observed failure since the
  last known success in the history window and flag gaps in that history.
  A missing report or stale heartbeat stays separate from a confirmed failure.

The collector indexes graphs on demand for package views and impact checks.
A compressed SQLite cache holds up to 32 MiB of search data shared by identical
graphs. Cold reads can take longer while the collector indexes private object
storage in the background. Browsers request authorized pages and package
details through the collector. No public bucket access or workflow changes
are required.

## Start the local collector and visualizer

Run `nix develop` from the repository root for Node 24, Rust, Cargo and a
C compiler. The build compiles the Rust collector and the dashboard assets.
The collector runs as one native process. Node is used to build the React
assets and run the reporter.

```sh
npm --prefix live ci
npm --prefix live run build
NIX_CI_LIVE_REPOSITORIES=nix-ocaml/nix-ci-build,nix-ocaml/nix-overlays \
NIX_CI_LIVE_OIDC_AUDIENCE=nix-ci-build \
  npm --prefix live start
```

Open <http://127.0.0.1:8799>. The collector persists data in SQLite and exposes
gRPC on `127.0.0.1:50051`. Both listeners bind to loopback. Configuration:

| Variable | Purpose |
| --- | --- |
| `NIX_CI_LIVE_REPOSITORIES` | Required comma-separated repository allowlist in local mode; optional additional restriction in GitHub service mode. |
| `NIX_CI_LIVE_OIDC_AUDIENCE` | Required OIDC audience; the action defaults to `nix-ci-build`. |
| `NIX_CI_LIVE_DB` | SQLite file; defaults to `live/data/events.sqlite` in this checkout. |
| `NIX_CI_LIVE_HTTP_PORT` | Browser/read API port; default `8799`. |
| `NIX_CI_LIVE_GRPC_PORT` | Ingestion port; default `50051`. |
| `NIX_CI_LIVE_GITHUB_TOKEN` | Optional collector-side token with Actions read access for local job/step reconciliation. Service mode uses installation tokens instead. |

The dashboard shows repositories, workflow attempts, PRs, branches, commits,
the evolving matrix, and per-job build waterfalls. It uses Radix Themes for
the interface and TanStack Table for sorting and paging through activities.
These dependencies stay in the dashboard bundle. Browsers receive updates
over SSE and runners upload events to the collector over gRPC/protobuf.

With GitHub reconciliation enabled, the dashboard also has GitHub's runner
queues, steps, and final conclusions. The token stays on the collector. Without
it, the UI reports observed builder state and missing heartbeats; successful
builder invocations alone cannot establish the result of a whole workflow.

## Storage and graph access

GitHub Actions retains the original ZIP archives, including the complete build
logs. The collector imports structured evidence from archives and receives
derivation logs separately through live reporting. A fully cached run can still
have a large execution plan because it describes every requested root, its
inputs, output store paths and attributes, including the ones that need no work.

SQLite stores stream cursors, event metadata, workflow state and report summaries.
The plan, the combined report and the live stream can all describe the same
derivations. The collector stores large dictionaries once as content-addressed
Zstandard blocks and commits their references alongside the stream cursor.
Fallback timelines are compressed separately and read only when needed.
The collector streams each ZIP into a private temporary file. A background
task opens the ZIP and feeds the execution plan directly to the
[plan importer](../live/plan-import/src/lib.rs). The importer keeps root
requests and aliases in memory and spools individual graph records to an
anonymous file. It reads those records in canonical order to compute the
plan ID and in reporter order to emit compressed blocks. It emits at most
128 derivations per block. The collector checks the job identities and
commits only after the entire import succeeds.

The combined report often repeats the planner's execution plan. If its
SHA-256 digest matches the planner artifact for this run and attempt, the
collector reuses the stored graph and processes the remaining worker
evidence. A missing digest or changed plan triggers a fresh import.
The reporter and reusable workflow continue using the same artifact format.

The authenticated run detail API keeps small dictionaries in `derivations`.
For each entry in `derivationBlocks`, request the same run URL with
`?derivations=<id>` to get that JSON array. Each entry also lists its `count`.
The server checks repository access and block membership in the requested
run. Ordinary dashboard refreshes need no block downloads.

### Optional private object storage

The default installation keeps compressed blocks in SQLite. To move them to
S3 or Cloudflare R2, configure a dedicated private bucket or prefix. Keep it
separate from public package caches. **Graph and log storage share the same
credentials.** Give the collector read and write access to both `graphs/v1/`
and `logs/v1/` under the configured prefix. Runners and browsers need no
bucket credentials.

| Variable | Value |
| --- | --- |
| `NIX_CI_LIVE_GRAPH_URL` | HTTPS bucket URL including any prefix, e.g. `https://<account>.r2.cloudflarestorage.com/<bucket>/live` |
| `NIX_CI_LIVE_GRAPH_REGION` | Signing region, defaults to `auto` for R2 |
| `NIX_CI_LIVE_GRAPH_ACCESS_KEY_ID` | Dedicated access key with object read and write access under the prefix |
| `NIX_CI_LIVE_GRAPH_SECRET_ACCESS_KEY` | Secret for that key |

The background uploader uses conditional writes for graph blocks at
`graphs/v1/<sha256>.json.zst` and log blocks at `logs/v1/<sha256>.zst`.
It reads each block back and verifies the digest before releasing the
SQLite copy. Failed uploads retry with backoff. Ingestion and run summaries
work during an object store outage. An unavailable remote graph block returns
HTTP 503 on the individual graph request.

The collector limits the SQLite spool to **128 MiB of compressed log data**
across all runs. Verified remote blocks do not count toward this limit. With
local storage alone, or if uploads fall behind, the collector can discard
the beginnings of older logs to free space. The viewer flags incomplete
logs. There is no per-file size limit or age-based expiration.

Keep the prefix private and retain its objects for the lifetime of the
database. Restoring a database with offloaded blocks requires the same
prefix and its objects. Rotating credentials is safe. Changing the prefix or
disabling storage makes previously offloaded blocks unavailable.

On upgrade the collector packs old records in small transactions, with
automatic resumption on restart. The first run-list and detail requests wait
for compaction. Health checks and event ingestion continue. Check the
SQLite `page_count` and `freelist_count` pragmas to measure occupied versus
reusable space. The file can stay at its previous size as SQLite reuses
released pages for subsequent runs.

## Expose ingestion with ngrok

The project's Nix shell includes ngrok. Configure your account locally from
`nix develop`, then add the endpoint from
[`live/ngrok.example.yml`](../live/ngrok.example.yml) to your private ngrok v3
configuration, optionally setting your reserved domain, and start it:

```sh
nix develop -c ngrok start nix-ci-build
```

The endpoint forwards to `http://127.0.0.1:50051` with
`upstream.protocol: http2`. ngrok terminates TLS and forwards HTTP/2 cleartext
to the local gRPC server; ordinary HTTP/1.1 forwarding does not carry gRPC.
See ngrok's [HTTP/2 forwarding documentation](https://ngrok.com/docs/gateway/endpoints/http#http2-forwarding).

Use the resulting HTTPS address for `NIX_CI_LIVE_ENDPOINT`. GitHub supplies a
short-lived OIDC token with the configured audience; the collector verifies
the signature, issuer, expiry, repository, workflow attempt, and job identity.
There is no long-lived upload secret to add to repository settings. See the
[GitHub OIDC reference](https://docs.github.com/en/actions/reference/security/oidc).

## Delivery and lifecycle

The uploader writes binary protobuf batches to a local spool before sending
them. The collector acknowledges a contiguous sequence only after committing
the events to SQLite. Identical resends are safe; conflicting duplicates and
sequence gaps are rejected. Distinct invocation/stream identities prevent
parallel workers and retries from sharing a sequence space.

Metadata and plan dictionaries are sent when discovered. Progress and log
chunks travel in batches over a persistent gRPC connection with gzip
compression. Complete logs remain in the build's report artifact. The
collector skips log files while importing archives.

Reporting runs asynchronously and does not change the builder's exit code.
Connection failures cause retry/backoff, with a bounded final flush and pending
events retained in the report directory. A terminated runner can lose events
not yet written or uploaded; missing heartbeats remain visibly stale, rather
than being interpreted as success. GitHub reconciliation can establish the
actual cancellation or job failure separately.

### Derivation logs

The reporter streams logs automatically for pushes, same-repository pull
requests, manual dispatches and scheduled runs. It skips fork pull requests.
A standalone local build also streams logs when connected. The reporter
waits for the collector to advertise log support at registration. Older
collectors continue receiving structured events only.

Only newly created logs for observed derivations in the current build's
report directory qualify. The reporter sends the original bytes incrementally
in chunks of up to 128 KiB, then drains remaining output when the builder
exits. **These bytes are unredacted.** Treat the report artifact, pending
reporter spool, collector database and private object store accordingly.
The log API checks the viewer's access to the run's repository. In local
mode anyone who can reach the loopback dashboard can read the logs. Log
content stays out of ordinary run responses, SSE notifications and GitHub
checks.

Open **Logs** in package details or expand **Derivation log** on a failure or
activity. Follow live output, load earlier pages and filter the loaded lines.
**Compare logs** compares a bounded window of the current and baseline logs.
Use **Download log** or **Download baseline** for all retained bytes. If an
upload was interrupted or the collector's [local spool](#optional-private-object-storage)
filled up, check the original Actions artifact for missing output.

## Connect users and teams with a GitHub App

The same collector can run as a signed-in service. A user signs in with GitHub,
connects repositories through an App installation, and switches between personal
and organization workspaces in the dashboard. GitHub controls membership: each
viewer sees only the intersection of the installation's selected repositories
and their own repository access. Installing an App in an organization does not
give every member access to all of its builds.

Signed workflow webhooks create runs before the first builder starts. Runner
queueing, setup steps, failures, and cancellations remain visible even if the
reporter never runs. The collector joins the package plan, dynamic matrix dependencies and
measured Nix activity to that same attempt. A complete live stream takes
precedence over a saved report. An interrupted stream can be filled from its
report without changing the uploader's acknowledgement cursor.
All workflows observed in connected repositories are available; workflows that
never report Nix activity retain their GitHub job view.

On first connection, the dashboard imports the latest attempts of up to 30
runs. Subsequent scans page back to the previous successful scan with five
minutes of overlap. Each tick reads up to four pages for one repository.
SQLite records progress so recovery can continue across restarts. Discovery
fills gaps in the run list. Earlier attempts and expired reports may remain
unavailable. After an upgrade, the collector can recover missing package
identities from the latest retained PR and branch reports per workflow
within 14 days. This requires the original artifact ID and plan digest to
match. Recovery leaves the original worker timelines in place.

The collector reads only structured JSON and event files in recognized
workflow archives. It skips expired files and archives over 64 MiB, and
limits expanded evidence to 96 MiB per archive. The plan artifact can include
a large Nix store export. When it exceeds the limit, the smaller combined
report can still populate the dashboard after the workflow completes.
Missing reports remain visible alongside GitHub's job conclusions.

No App registration is required for local mode or the development tests. When
ready to connect a real App, copy [`live/github-app.env.example`](../live/github-app.env.example)
outside the checkout, fill in its values, and start from the repository root:

```sh
nix develop
npm --prefix live ci
npm --prefix live run build
node --env-file=/absolute/path/to/github-app.env live/server.mjs
```

| App setting | Value |
| --- | --- |
| Callback URL | `<NIX_CI_LIVE_PUBLIC_URL>/auth/github/callback` |
| Setup URL | `<NIX_CI_LIVE_PUBLIC_URL>/auth/github/installed` |
| Webhook URL | `<NIX_CI_LIVE_PUBLIC_URL>/webhooks/github` |
| Webhook secret | `NIX_CI_LIVE_GITHUB_WEBHOOK_SECRET` |
| Repository permissions | Actions (read), Metadata (read), Checks (read and write for PR impact checks) |
| Subscribed events | Workflow run, Workflow job |

Once the installation owner approves
[Checks (read and write)](https://docs.github.com/en/rest/checks/runs#create-a-check-run)
and the collector sees the grant, new same-repository PR runs automatically
qualify for the **Nix package impact** check. Approval never replays historical
runs. Read-only installations still support the dashboard. No workflow token
permission changes are needed.

The collector verifies the PR and commit with GitHub and uses a separate
single-repository token to publish a neutral check for eligible runs started
within the last day. Once both plans have stable identities, the check reports
counts and links to the comparison. It prefers a successful push at the PR
base SHA and labels any fallback to an earlier successful push on the base
branch. Pending checks retry independently of artifact import.

With a setup URL, leave **Request user authorization (OAuth) during
installation** disabled; users sign in through the dashboard. Installation and
repository-selection lifecycle events update the connections, and authorization
revocation invalidates the user's sessions. The setup callback refreshes the
user's actual GitHub permissions rather than trusting its `installation_id`
query parameter. See GitHub's [App setup URL documentation](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/about-the-setup-url)
and [user-accessible installation repositories endpoint](https://docs.github.com/en/rest/apps/installations#list-repositories-accessible-to-the-user-access-token).

| Variable | Purpose |
| --- | --- |
| `NIX_CI_LIVE_ACCESS_MODE` | `local` (default) or `github`. GitHub mode requires complete App configuration and OIDC reporter authentication. |
| `NIX_CI_LIVE_PUBLIC_URL` | Public HTTPS origin of the dashboard, OAuth callbacks, and webhooks. HTTP is accepted only for loopback development. |
| `NIX_CI_LIVE_GITHUB_APP_ID` | Numeric GitHub App ID. |
| `NIX_CI_LIVE_GITHUB_CLIENT_ID` | App OAuth client ID. |
| `NIX_CI_LIVE_GITHUB_CLIENT_SECRET` | App OAuth client secret. |
| `NIX_CI_LIVE_GITHUB_PRIVATE_KEY_FILE` | Path to the App's downloaded RSA PEM key. |
| `NIX_CI_LIVE_GITHUB_WEBHOOK_SECRET` | Webhook HMAC secret, at least 32 bytes. |
| `NIX_CI_LIVE_SESSION_SECRET` | Stable random secret, at least 32 bytes, used to encrypt stored GitHub credentials. Keep it with the database across restarts. |
| `NIX_CI_LIVE_ADMIN_IDS` | Optional comma-separated numeric GitHub user IDs for the sync health panel under Connections. |
| `NIX_CI_LIVE_BIND` | Defaults to `127.0.0.1`. Use `0.0.0.0` behind a TLS proxy with GitHub access mode, an HTTPS origin and OIDC. |

Both listeners default to loopback. Forward the public dashboard origin to
HTTP port 8799 through a TLS reverse proxy, and use a separate HTTP/2 endpoint
for gRPC port 50051 (or route the protobuf service path to that port).
The existing ingestion-only ngrok example does not route the browser or webhook
endpoints. Set `NIX_CI_LIVE_ENDPOINT` to the gRPC origin. The collector uses
`NIX_CI_LIVE_PUBLIC_URL` to build dashboard links. Runner uploads use GitHub
OIDC. Browser cookies and App secrets are never sent to the runner.

OAuth uses browser-bound, one-use state and PKCE. Session cookies are HttpOnly,
SameSite=Lax, and Secure on HTTPS. Connections and encrypted OAuth credentials
persist in the same SQLite database as builds. API responses and live events
are filtered by numeric repository ID. GitHub access is refreshed at most every
five minutes while viewing; signed installation changes invalidate it immediately.
If permission refresh fails, the service stops returning new private build data
until it can verify access again. Actions tokens are short-lived and scoped
to the repository being reconciled. A disconnected repository's historical data
stays in SQLite but is not visible through its former connection.

## Recovery after an interruption

Each reconciliation pass refreshes up to five workflow attempts. Queued and
running workflows go first. When completed attempts still need job or report
data, at least one slot goes to that backlog. Both queues rotate between
passes and skip attempts waiting for a retry.

At startup and every minute, the collector scans the App's
[delivery history](https://docs.github.com/en/rest/apps/webhooks) for failures
within the last 72 hours. It follows pagination, groups attempts by delivery
GUID, and requests up to ten redeliveries per pass with exponential backoff
and five attempts per GUID. Recovery requires a successful delivery in
GitHub's history. A queued retry still counts as outstanding.

The collector also checks installations at startup and every five minutes.
It uses a metadata-only token per installation to check repository selection.
Only a user's own OAuth grant can give that user access. An incomplete scan
leaves the previous inventory intact.

Administrators can open **Connections → GitHub sync health** to check the
last successful scans, delivery counts, and run discovery for repositories
they can access. Check **Advanced → Recent deliveries** in the GitHub App
settings if retries are exhausted. Recovery depends on GitHub retaining the
relevant runs, deliveries and artifacts.

## Deploy on Fly.io

The [Fly configuration](../live/fly.toml) runs one always-on Machine in
`iad` with one shared CPU, 1 GB RAM and a 1 GB encrypted volume for
`/data/events.sqlite`. Keep a single writer. A deploy briefly interrupts
the dashboard and reporter while the Machine restarts. Fly terminates TLS
for the dashboard on port 443 and [native HTTP/2](https://docs.fly.io/networking/services)
for gRPC on port 50051.

Use the app's HTTPS origin for the GitHub App settings above. Store the
completed environment file and PEM outside the checkout. With Node 24 and
`flyctl` signed in to the app's organization, run from the repository root

```sh
node live/ci/stage-fly-secrets.mjs ~/.config/nix-ci-build/fly/github-app.env
flyctl deploy --config live/fly.toml --remote-only --ha=false
flyctl checks list --app nix-ci-build-live
curl -fsS https://nix-ci-build-live.fly.dev/healthz
```

The staging command imports only the App credentials, admin IDs and session
secret via stdin. Fly writes the decoded PEM to `/run/github-app.pem` at boot.
The entrypoint grants the unprivileged Rust process access to the key and
volume. Keep the session secret stable across releases. The Rust binary opens
the existing SQLite database and uses the same session encryption, R2
namespaces and reporter acknowledgements. Keep the volume, bucket prefix,
GitHub App and public URL unchanged when upgrading. Verify that an existing
session can read a previous run and that a fresh workflow publishes events
and logs. To roll back, redeploy the previous image on the same volume.

Sign in and install the App on the selected repositories. For live reporting,
set `NIX_CI_LIVE_ENDPOINT` to `https://nix-ci-build-live.fly.dev:50051` and
grant the calling workflow job `id-token: write`.

After verifying the first deployment, enable automatic releases by setting the
repository variable `FLY_LIVE_DEPLOY` to `true`. Restrict the `fly-live` GitHub
environment to the `master` branch and store an app-scoped
[Fly deploy token](https://docs.fly.io/launch/continuous-deployment-with-github-actions)
there as `FLY_API_TOKEN`. The live reporting workflow tests changes, boots
the production image offline, then deploys successful pushes to `master`
that affect the service. Pull requests use disposable credentials in tests.

## Development

```sh
(cd live/plan-import && cargo fmt --check && cargo test --locked --release)
(cd live/collector && cargo fmt --check)
npm --prefix live run build
npm --prefix live test
```

To exercise the browser too, install Chromium with
`npm --prefix live exec -- playwright install chromium`, then run
`NIX_LIVE_BROWSER_TESTS=1 npm --prefix live test`. CI runs these checks and an
authenticated transport fixture using a real GitHub OIDC token.

For a real Nix run through the collector, use
`node live/real-smoke.mjs --builder /absolute/path/to/nix-ci-build --http-port 8799 --keep-running`
inside the development shell. It plans two fixture package sets, executes their
shared prerequisite once, and leaves the dashboard open with the collected
evidence. This uses local development credentials, separately from the OIDC test.

The root package exports the reporter for the TypeScript workflow adapter.
The [action repository](https://github.com/nix-ocaml/nix-ci-build-action)
pins it and checks that the committed bundle is reproducible. Preserve field
numbers when changing [`reporting.proto`](../proto/nix_ci_build/v1/reporting.proto).

Local integration tests use an explicitly enabled development authenticator
with a private token file. Production mode never falls back to development
authentication when OIDC configuration is missing.

The GitHub service tests simulate OAuth, App API responses, signed webhook
deliveries, and two users with different permissions in the same organization.
They exercise HTTP, SSE, OIDC/gRPC, revocation, and database restart,
without external credentials. The browser suite covers the sign-in and
connection flow alongside the existing live timeline interactions.
