# llmherd — dev-flow playbook

<!-- Operator-owned and tracked: a change rides a docs flow and a PR. -->

## global

```flow
defaultBranch = master
```

```flow-guard
protect config :: live backend credentials (untracked, real keys) — never echo or edit them without the operator
```

```flow-jira
site = dmarchevsky.atlassian.net
cloudId = dcb9e8c8-b86a-4826-a000-acea77076734
project = OLM
issueTypes = Bug, Task, Feature, Issue, PR, Story
status.Bug.plan = Plan
status.Bug.implement = Implement
status.Bug.pre-release = Verify
status.Bug.release = Release
status.Bug.done = Done
status.Bug.dropped = Dropped
status.Task.plan = Plan
status.Task.implement = Implement
status.Task.pre-release = Verify
status.Task.release = Release
status.Task.done = Done
status.Task.dropped = Dropped
status.Feature.plan = Plan
status.Feature.implement = Implement
status.Feature.pre-release = Verify
status.Feature.release = Release
status.Feature.done = Done
status.Feature.dropped = Dropped
status.Issue.plan = Plan
status.Issue.implement = Implement
status.Issue.pre-release = Verify
status.Issue.release = Release
status.Issue.done = Done
status.Issue.dropped = Dropped
status.PR.plan = Plan
status.PR.implement = Implement
status.PR.pre-release = Verify
status.PR.release = Release
status.PR.done = Done
status.PR.dropped = Dropped
status.Story.plan = Plan
status.Story.implement = Implement
status.Story.pre-release = Verify
status.Story.release = Release
status.Story.done = Done
status.Story.dropped = Dropped
answerers = 557058:1361862d-a99f-4253-85e3-cc326f703ee4
```

## plan

```flow
specs = openspec
```

- [ ] (ui) rendered mockups attached for every changed screen

Any change to a `src/web` screen or the dashboard is a UI flow: start it with `flow start <slug> --ui` so Approve? demands mockups from the start (retrofitting `--ui`
later means re-running the flow start).

OpenSpec delta rules `flow spec check` enforces: a requirement name may appear in only ONE delta block per change — after a RENAMED block do not repeat a MODIFIED or REMOVED block of the same name; REMOVED blocks are names-only plus **Reason** and **Migration**; every requirement text stays ≤500 chars (put detail in its scenarios); a flow-verify step for a name two capabilities share writes it `<capability>/<name>`.

flow-verify `test:` steps name a Rust test by its bare function name — the module-qualified path (`module::tests::name`) is refused.

The OLM Jira workflow allows only one-hop forward moves (To Do → Plan → Implement → Verify → Release; Done and Dropped from anywhere), so the `flow-jira` map above advances one stage at a time: `plan` names `Plan` only. Leaving issues in To Do makes every later stage move fail with "no transition leads to Implement".

## implement

```flow
test = cargo clippy --all-targets --locked -- -D warnings && node --check src/web/app.js && node --check src/web/demo.js && node --check src/web/login.js && cargo test
build = cargo build --release
run = cargo run
healthWait = 0
```

```flow-check health
cargo build --release -q || exit 1
cfg="$(git rev-parse --path-format=absolute --git-common-dir)/../config/appconf.yaml"
port=""; for p in $(seq 8100 8119); do ss -ltn | grep -q ":$p " && continue
port=$p
target/release/llmherd --no-tui -c "$cfg" --port "$port" >/tmp/devflow-health.log 2>&1 & pid=$!
for i in $(seq 1 15); do curl -fs "http://127.0.0.1:$port/health" >/dev/null && break; sleep 1; done
curl -fs "http://127.0.0.1:$port/health"; rc=$?
kill $pid 2>/dev/null; for i in 1 2 3 4 5; do kill -0 $pid 2>/dev/null || break; sleep 1; done
kill -9 $pid 2>/dev/null; wait $pid 2>/dev/null
[ $rc -eq 0 ] && break; done
[ -n "$port" ] || { echo "no free port in 8100-8119"; exit 1; }
exit $rc
```

The health probe builds first (`flow check` runs no build, and a fresh worktree has no binary), reads the
main checkout's untracked `config/` through `git rev-parse --git-common-dir` (worktrees carry no config),
picks a free port ≥ 8100 at run time and retries the next port if the probe still fails (a parallel
flow may grab the same port in between — fixed ports on this host get squatted by other projects and by
stale deleted-exe instances), waits up to 15 s for readiness, and stops its instance with TERM, then
KILL — a bare `kill` once left a zombie holding its probe port that answered a later probe for the
wrong build. It retries itself, hence `healthWait = 0`.

The repo is not rustfmt-clean under the pinned toolchain (a `cargo fmt` drive-by reformats ~17 files):
hand-format new code to the surrounding style and never run a `cargo fmt` sweep inside a feature flow.

Host toolchain: rustup lives in `~/.cargo`; `cargo` is reachable there via a `~/.local/bin` symlink, but
`rust-analyzer` is not on PATH — start cargo shells with `export PATH=$HOME/.cargo/bin:$PATH` or every
Rust write comes back unconfirmed; `marksman` is not installed, so markdown writes never confirm. An "unconfirmed — no primary language
server" write result means nothing type-checked that file; it is not an advisory hint. Only
`cargo clippy --all-targets` + `cargo test` (and `node --check` for the web JS) judge edits — run them
before believing a change.

`flow check` cost: every check runs the full clippy + `cargo test` + release build even when only web
assets or docs changed, and a fresh worktree pays a cold build (up to ~12 min) inside its first check.
Expect it; a slow first check is not a regression.

Shell and git discipline:
- `pkill -f <pattern>` matches the calling shell's own command line and kills it (exit 143, no output).
  Use a bracket pattern (`pkill -f '[l]lmherd'`) or `fuser -k <port>/tcp`.
- Never `git stash` inside a flow: the stash list is shared by every worktree, and another flow's worker
  can pop your stale stash and silently revert its own edits.
- Do not blanket-disable hooks (`--no-verify`): the repo's only hook blocks direct master commits, which
  a worktree branch passes anyway.
- A `cargo test <name>` filter that matches no test still exits green ("running 0 tests"). When
  spot-checking one test, pass `--lib` and read the pass count, never the exit code.

- [ ] (ui) visual pass in light **and** dark at 390px and 1280px: no overflows, no stray scrollbars, legible contrast
- [ ] app runs locally against real backends (not `?demo`); primary views walked with live data
- [ ] test instances killed before `flow finish` — `pgrep -a llmherd` is empty (walk ports are picked at run time)

Visual-pass recipe: use the installed python playwright (`python3 -c "import playwright"` works;
chromium lives in `~/.cache/ms-playwright/chromium-1208`) — do not hand-roll headless-shell/CDP scripts
and do not glob for `chrome-headless_shell` builds: the globs pick the wrong build and hand-rolled
drivers time out. Screenshotting the *served* app still crashes the shell (zygote socket errors) —
render the static bundle instead: `file://<worktree>/src/web/index.html?demo`.
Seed UI state (List/Details, Active/All) via `localStorage` on a fresh `--user-data-dir` profile per
state (open a tiny `localStorage.setItem('omq.reqView','details');…` page once, then the demo).
Dark mode (post-Primer): colours flip through `data-color-mode` and `light-dark()`. The pre-Primer
recipe — copy `app.css`, rewrite `prefers-color-scheme: dark` to `min-width: 0` — no longer matches
anything, and `--force-dark-mode` does nothing. Flip `document.documentElement.dataset.colorMode =
'dark'` (or the blink dark emulation) and prove it by reading `--bgColor-default` / `color-scheme`,
never the old `--bg #0f1218` proof.
Stable shots: under `--virtual-time-budget` a live page is a frame lottery — serialize the live DOM
and screenshot that frozen copy instead of the live page.

Automated UI pass (`tests/web/demo_check.driver.js`): the repo's only scripted UI assertion harness, and
nothing runs it by itself — `cargo test` never loads it. Copy `src/web/{index.html,app.css,app.js,demo.js,
login.js,vendor/}` to a scratch dir — `vendor/` (icons.js, primer.css) is not optional: without it the
copied app dies at boot. Splice the driver's body into the copied `index.html` as a `<script>` before
`</body>`, then run it and grep the console: `<headless-shell> --no-sandbox --disable-gpu
--enable-logging=stderr --virtual-time-budget=10000 --window-size=1280,800 --screenshot=out.png
"file://<copy>/index.html?demo=1" 2>&1 | grep ASSERT`. `--enable-logging=stderr` is what surfaces the
`ASSERT PASS/FAIL <name>` lines (the harness is silent without it); the virtual-time budget must exceed the
driver's 3 s timeline. It drives the log viewer (background scroll-lock, body scrollability, `≣` rail
stamps) and must open a turn that has stored text — a redacted turn legitimately has nothing to scroll,
so the body-scrollable check goes silently wrong once the demo carries a redacted turn first; the driver
skips rows marked `redacted` for exactly that reason. The shell's screenshot can still capture a stale frame
of the modal; the assertions are trustworthy, the PNG is a coin-flip.
Timing and reload rules: demo fixtures land at random latency, so an assert that fires at a fixed
millisecond flakes — poll for the expected state (retry with a deadline) inside the driver. A driver
spliced into the page is carried across a reload and double-fires its asserts (strip it before
reloading), and a driver that reloads the page loops forever under `--virtual-time-budget` — split it
into two runs sharing one `--user-data-dir` profile.
Gotchas: each shot starts at the page top-left (no scroll) — for a lower region hide what is
above with an inline `<style>`; a `--user-data-dir` profile persists between shots, so use a
fresh one per intended UI state; for a transient edit state (e.g. the inline key-label editor)
freeze repaints after opening it (`window.render=function(){}`) or the 1 s poll tears it down
before the shot — stub only after the demo data has loaded, or the page renders empty. For a
single component, render a static strip (tiny HTML linking `app.css`, just the markup) instead
of the whole demo app; embed mockups in plan.md only as `![alt](mockups/x.png)` and re-verify
every tag resolves to a file before Approve?.

Live-walk recipe (test instance): the walk instance is LAN-bound and signed-in — `--host 0.0.0.0` and
`LLMHERD_UI_PASSWORD=password1234` (this is a test instance; the operator opens it from the LAN).
Without a dashboard password the web UI does not start at all and every `/ui/*` route answers a bare
404 (not 403) — that reads like a routing bug but is a config gap; if `/ui` 404s, grep the instance
log for `Web UI disabled` first. Pick the walk port at run time — do not hard-code 8081/8092/8099, they
are contested on this host by other projects and by stale instances; scan `ss -ltn` from ≥ 8100
(docker-compose also maps 8081:11435, so 8081 is production's anyway). Before starting, check
`ss -ltnp` / `pgrep -a llmherd`, and re-check if the UI shows stale behaviour —
a proxy left running pins the port after its worktree is rebuilt or deleted
(`exe -> …/llmherd (deleted)`) and silently serves the wrong build. Start it only after
implementation completes, kill it before `flow finish`. Run the worktree binary against the
repo's own config by absolute path: `-c "$(git rev-parse --path-format=absolute --git-common-dir)/../config/appconf.yaml"` —
`config/` is untracked, so worktrees carry no config of their own, and the file may hold real backends
but no tenants and no dashboard password; the env password above is what brings the UI up. The
`flow-check health` probe resolves the config the same way and picks its own free port.

**Log placement (since v0.23.1):** `request_log_path` resolves from the folder holding
appconf.yaml, so a local run starts from anywhere — including the main folder, as plain
`llmherd -c config/appconf.yaml`; the old `cd logs && …` launch convention is retired. The
ONE log folder is repo-root `logs/` for both worlds, reached by construction: appconf.yaml
(gitignored — set it once on this machine and on the production deploy) carries
`request_log_path: ../logs/llmherd-requests.jsonl`, and the container maps the same folder
via `./logs:/logs`. An install whose log still lives in an old cwd keeps using that file via
the legacy fallback (startup says `request log: writing … in the working directory`) until it
is moved. Confirm with `GET /ui/api/capture` that capture runs and where it writes.
Gotchas: never run container and native simultaneously (shared rotation chain; port 11435
collides anyway); `config/`, `logs/`, `logs*/` and `llmherd-requests.jsonl` are gitignored —
never commit runtime log state.

Review and rebase discipline: rebase onto `origin/master` early in implement and again after each
parallel flow merges — a late `flow verify` auto-rebase rewrites the review head and re-arms the whole
review. Batch review fixes into one commit *before* recording the review: any code commit after
`flow review done` invalidates it and forces a whole new review round (only plan/docs edits stay free).
If a finding is fixed inline after the review, the `flow review done` note must name the head the
reviewer actually saw — never claim coverage of commits nobody reviewed; re-run the reviewer when the
fixes are non-trivial.

Primer pin (`tools/vendor_primer.sh`): `@primer/css` 19.8.2 + `@primer/primitives` 8.2.3 are pinned
on purpose — v22's compiled bundle drops the legacy component classes this UI uses. Never bump blind;
the script should fail when a class it must provide is missing from the bundle (script hardening is a
code follow-up).

Persist as you go: draft findings, calibration constants and mid-stage decisions into
`plan/plan.md` (or a scratch file under the feature dir) as they happen, not only at stage
boundaries — long implement stages otherwise lose them to context compaction.

## pre-release

```flow
versionFile = Cargo.toml
versionTag = v{version}
```

Semver: minor for user-facing features, patch for chores/fixes. The version-bump commit must
include the refreshed `Cargo.lock` — a release commit that leaves the lock stale is incomplete.
`CHANGELOG.md` on master carries a `## Unreleased` heading: a merge-unreleased flow (`--no-version`,
any fold flow) adds its entry under `Unreleased` and bumps nothing — do not offer a version bump for
a docs-only capture, and never fold another flow's `Unreleased` entries into your release to get past
the gate.

Before Release?, catch up with master: `git merge origin/master` and resolve the release-file
collisions (`Cargo.toml`, `Cargo.lock`, `CHANGELOG.md`) keeping this branch's own bump — parallel
flows landing first otherwise die at squash-merge on exactly those files.

## release

```flow
merge = squash
artifact = docker buildx imagetools inspect ghcr.io/dmarchevsky/llmherd:{version}
preflight = docker build -q -t llmherd:preflight .
```

`preflight` builds the release image from the worktree before anything ships: the tag-triggered
`docker-release` build is otherwise the only check of the Cargo layout in the Dockerfile's cache stage,
and v0.27.0 broke it twice after tagging (#47, #48).

**No tag on red CI:** the local `test` command runs the same `cargo clippy --all-targets --locked
-- -D warnings` as the hosted `test` workflow, and `rust-toolchain.toml` pins the toolchain both
sides use — so lint fallout must surface at implement, never in CI. Still, the merge commit is the
first commit the hosted workflow actually runs on, and `docker-release` publishes from the tag
regardless of the `test` verdict: v0.22.0–v0.24.0 all shipped on red CI. So after the merge lands and
before tagging, wait for the `test` run on the merge commit and require green:
`concl=$(gh run list --workflow=test --branch master --commit "$(git rev-parse origin/master)" --json conclusion -q '.[0].conclusion // "no run"'); [ "$concl" = success ] || { echo "test workflow on the merge commit: $concl"; exit 1; }`
A red or missing run means fix-forward with a new PR (or abort the tag), never tag anyway.

- [ ] `test` workflow green on the merge commit before the tag — only when this release cuts a tag;
      a merge-unreleased (no-tag) release skips this item. Use the full 40-char SHA:
      `gh run list --workflow=test --branch master --commit "$(git rev-parse origin/master)" --json conclusion -q '.[0].conclusion // "no run"'`
      — an abbreviated SHA silently answers `[]`. An empty list means "not started yet, or wrong SHA
      form": wait in a bounded loop, never an unbounded one.

Release images are published to GHCR (`ghcr.io/dmarchevsky/llmherd`) by the tag-triggered
workflow; `release-done`'s artifact probe is the proof — never claim "published" before it
passes. Production runs from the deploy
checkout: `docker compose pull && docker compose up -d`, because compose tracks
`ghcr.io/dmarchevsky/llmherd:latest`, which CI publishes from the release tag.
