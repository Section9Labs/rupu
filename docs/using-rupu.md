# Using rupu

> See also: [agent-format.md](agent-format.md) · [workflow-format.md](workflow-format.md) · [development-flows.md](development-flows.md) · [examples/README.md](../examples/README.md)

---

## What rupu is for

`rupu` is a local-first CLI for running coding agents and orchestrating them as workflows.

Use it when you want:

- checked-in agent prompts under version control
- repeatable multi-step engineering flows
- SCM / issue integration through one tool surface
- transcripts and run history for auditability
- human approval gates at meaningful boundaries

---

## Project layout

Inside a repo, `rupu` looks for:

```text
<repo>/.rupu/
  agents/
  contracts/
  workflows/
  config.toml
```

Global state lives under:

```text
~/.rupu/
  agents/
  contracts/
  workflows/
  config.toml
  auth.json
  repos/
  autoflows/
  transcripts/
  runs/
```

Project-local agents and workflows shadow global ones with the same `name:`.

---

## First-time setup

### 1. Bootstrap a repo

```sh
rupu init --with-samples --git
```

This creates `.rupu/agents/`, `.rupu/workflows/`, `.rupu/netflow/` (a self-ignoring ledger
directory for `rupu`'s own outbound-HTTP audit trail — see "Netflow ledger retention" below),
`.rupu/config.toml`, and the sample set also seeds `.rupu/contracts/`.

### 2. Authenticate at least one model provider

```sh
rupu auth login --provider anthropic --mode sso
```

Other common variants:

```sh
rupu auth login --provider openai --mode api-key --key sk-...
rupu auth login --provider gemini --mode api-key --key ...
rupu auth login --provider copilot --mode sso
```

On a machine with no browser (a server, a VM, an SSH session), log in from a browser on
another machine instead:

```sh
rupu auth login --provider openai --mode device
```

rupu prints a URL and a code (or a URL and a paste-the-code prompt, depending on the vendor),
you finish the login elsewhere, and the credential lands in the account's `sso` entry, so
`rupu auth status` shows it as `sso`. Which vendors support it and what each flow looks like:
[providers.md](providers.md#device-login---mode-device).

Check status:

```sh
rupu auth status
```

### 3. Configure SCM defaults if you will use PR or issue tools

Add this to `~/.rupu/config.toml` or `<repo>/.rupu/config.toml`:

```toml
[scm.default]
platform = "github"
owner = "your-org"
repo = "your-repo"

[issues.default]
tracker = "github"
project = "your-org/your-repo"
```

### 4. Attach the repo if you want autonomous issue ownership

Autoflows need a repo-to-local-checkout binding:

```sh
rupu repos attach github:your-org/your-repo .
```

Manual local-checkout commands also auto-track the current repo when `origin` is parseable:

- `rupu run ...`
- `rupu workflow run ...`
- `rupu issues ...`

Use `rupu repos attach` or `rupu repos prefer` when you want to seed the binding explicitly or switch the preferred checkout.

Optional autonomous defaults:

```toml
[autoflow]
enabled = true
repo = "github:your-org/your-repo"
permission_mode = "bypass"
strict_templates = true

[triggers]
poll_sources = [
  { source = "github:your-org/your-repo", poll_interval = "2m" }
]
```

`rupu autoflow ...` accepts only `permission_mode = "bypass"` or `permission_mode = "readonly"`. `ask` and any other value are rejected.

Use `[triggers].poll_sources` when you want `autoflow.wake_on` to react before the next `reconcile_every` deadline. If you run `rupu webhook serve`, mapped webhook deliveries are also recorded as wake hints for tracked repos and picked up by the next `rupu autoflow tick`.

Use a bare string source when every event tick should poll that repo:

```toml
[triggers]
poll_sources = ["github:your-org/your-repo"]
```

Use an inline table when one repo should poll more slowly:

```toml
[triggers]
poll_sources = [
  { source = "github:hot-org/hot-repo", poll_interval = "1m" },
  { source = "github:slow-org/archive", poll_interval = "30m" },
]
```

`poll_interval` affects only source cadence. Workflow matching stays the same.

### 5. Install the stock security fleet (for security engagements)

```sh
rupu fleet install
```

This materializes the **stock security-assessment fleet** — the generic,
scope-parameterized agents and workflows the built-in engagement profiles name
in their `[bundle]` — into the global `~/.rupu/agents` and `~/.rupu/workflows`,
so any engagement (in any project) has a ready fleet to draw on without
hand-authoring an agent per engagement. It ships, for example:

- `network` → `recon`, `service-analyst`, `exploit-verifier` + the
  `network-assessment` workflow
- `web` → `crawler`, `appsec-tester` + `web-assessment`
- `api` → `api-tester` + `api-assessment`
- `redteam` → `redteam-operator`
- `code` / `sca` / `secrets` / `iac` / `binary` / `firmware` / `cloud` /
  `container` / `mobile` / `threat-model` → one specialist agent each
- a generic `assessment-lead` (in the `network`, `web`, `api`, `pentest` and
  `redteam` bundles) written to be an agentiflow's `lead:`

See `rupu fleet list` for the full set (18 agents, 3 workflows) and
[engagement-profiles.md](engagement-profiles.md#the-stock-fleet) for the
profile-by-profile table and how to run them. Existing files are kept (your edits
win); pass `--force` to re-seed them, or `--project` to install into the
current project's `.rupu/` instead of the global root. The agents request the
full tool set (`tools: ["*"]`, plus the coverage/findings tools) and run in
`bypass` mode; each reads its authorized scope from the task prompt / engagement
scope and stays strictly inside it, so they are generic — point them at a target
by giving them scope, not by editing the agent.

---

## Day-to-day commands

### Run a single agent

```sh
rupu run review-diff "check staged changes for bugs and missing tests"
```

`rupu run pause <run-id>` / `rupu run resume <run-id>` act on workflow runs only. A standalone
agent run has no pause boundary, so pausing one is refused with an error rather than marking it
paused while the agent keeps going.

An agent on `provider: openai` can run under an OpenAI Daybreak access program:

```sh
rupu run recon --cyber daybreak_red "enumerate the exposed services"
```

`--cyber <program>` takes `standard`, `daybreak_blue` or `daybreak_red` and overrides the agent's
`cyber:` frontmatter and the `cyber` default on the provider's model entry. It selects a program
rather than granting one: the organization and project behind the credential must already be
approved, and the value must match the model, or OpenAI answers with `invalid_access_program`.
`rupu run --continue` restores the flag with the rest of the original command. See
[providers/openai.md](providers/openai.md#openai-daybreak-cyber-access) and
[agent-format.md](agent-format.md#cyber).

### Run an agent against a PR target

```sh
rupu run scm-pr-review github:your-org/your-repo#42
```

### Run a workflow with inputs

```sh
rupu workflow run review-changed-files --input files=$'src/lib.rs\nsrc/main.rs'
```

### Run an issue-target workflow

```sh
rupu workflow run issue-to-spec-and-plan github:your-org/your-repo/issues/42
```

### Run an issue-target workflow that also needs inputs

```sh
rupu workflow run phase-delivery-cycle github:your-org/your-repo/issues/42 --input phase=phase-1
```

Important:

- `rupu issues run` is a convenience wrapper for issue-target workflows
- it does not expose extra `--input` flags
- when you need both an issue target and additional inputs, use `rupu workflow run`

### Run a workflow from a file outside the catalog

```sh
rupu workflow run --file ./drafts/triage-sweep.yaml --input target=src/
```

`--file <path>` runs a workflow straight from a YAML file instead of looking a name up
in `.rupu/workflows/` or `~/.rupu/workflows/`. The file is not copied into the catalog,
and the run is named by the file's own `name:`. It stands in for the workflow name, so
it can't be combined with a name or with a run target (`github:owner/repo#42`);
`--input`, `--mode` and the other run flags work as usual, and the agents its steps name
resolve from the usual agent directories.

### Run a workflow under an engagement profile

```sh
rupu workflow run network-sweep --engagement-profile network
rupu workflow run app-assessment --engagement-profile network,web   # or repeat the flag
```

`--engagement-profile <id>` (alias `--engagement-profiles`; repeatable or
comma-separated) selects the asset domain(s) every agent step's findings are validated
against — the same selection `rupu run --engagement-profile` makes for a single agent.
With no flag the run takes the native `code` path, exactly as before. An unknown profile
id fails the command before any run state is created. The selection is recorded on the
run (`engagement_profiles` in its `run.json`), so every resume continues under it —
`rupu workflow resume`, `rupu workflow approve`, an in-view approve-resume, and a gate
approved in the control plane (which `rupu cp serve` resumes). A resume re-resolves the
recorded ids against the run's workspace and refuses to start if one no longer resolves,
rather than falling back to the `code` path. Runs recorded before this was stored resume
on the `code` path. Remote units (`host:` / `distribute:`) run under the selection too:
it reaches the host as `rupu run --engagement-profile`, and a host too old to honour it
is refused rather than run on the `code` path. Profiles, asset kinds and the built-in catalog:
[engagement-profiles.md](engagement-profiles.md).

### Watch a workflow run (the live dashboard)

In a terminal, `rupu workflow run` (and `rupu workflow resume`) opens a full-screen
dashboard on the alternate screen:

- **Header** — the workflow name and the run's codename, status and elapsed time, a `step N/M`
  progress bar, and a meter row (tokens, cost, findings, provider/model) once the run
  has produced them.
- **Structure** — the workflow as a live DAG: every step with its state, fan-out units
  under their step, sub-agents under their unit. This is the pane you navigate.
- **Stream** — the transcript of whatever is selected in the structure pane (by default
  it follows the newest activity).
- **Firehose** — one arrival-ordered feed of events across the whole run, every unit
  and sub-agent included.
- **Footer** — the keys that apply right now.

| Key | Action |
|---|---|
| `↑` `↓` / `j` `k` | move the selection (structure) or scroll (stream / firehose) |
| `Enter` / `→` / `l` | drill in: run → step → fan-out unit → sub-agent |
| `←` / `Backspace` / `h` | back out one level |
| `a` | follow the newest activity again (back to the run level) |
| `/` | with the structure pane focused, cycle the fan-out unit filter: all → running → failed → done |
| `Tab` / `Shift-Tab` | move focus between structure, stream and firehose |
| `PgUp` / `PgDn` | page the focused stream or firehose |
| `Esc` | ask the run to pause at its next safe boundary (what `rupu workflow pause` does); resume it later with `rupu workflow resume <run-id>` |
| `q` / `Ctrl-C` | close the dashboard |
| `Ctrl-L` | repaint the screen |

When the run parks at an approval gate the gate is focused and the footer changes:
`a` approves it, `r` rejects it (running its `on_reject` cleanup), and `v` / `Enter`
toggles the gate's details (the findings it is gating). The decision is the same one
`rupu workflow approve|reject` records, and the dashboard keeps following the run
while it resumes. `q` at a gate leaves the run parked for a later approve or reject.

Mid-run, closing the dashboard with `q` does not stop the run: the command keeps
running the workflow and prints the completion summary when it ends. Use
`rupu workflow cancel <run-id>` from another terminal to stop it.

The dashboard is the default whenever stdout is a terminal. Pass `--plain` (on
`workflow run` and `workflow resume`) or set `RUPU_LIVE_VIEW=0` for the line printer
instead; output that is not a terminal always gets the line printer, and `--view
focused|full` sets its density.

### Resuming interrupted work

A workflow run whose process died — a closed laptop, a killed terminal, a crash, an
out-of-memory kill — or that you paused, cancelled or that failed, is picked up with:

```sh
rupu workflow resume run_01J...
rupu workflow resume run_01J... --restart-interrupted
```

Steps and `for_each` units with a recorded result are skipped. An agent that was
mid-flight is **continued** from its transcript rather than started over (or, if it had
in fact finished, its answer is **recovered** without a model call); the live view marks
those `↩ continued` / `↩ recovered`. `--restart-interrupted` starts every interrupted
step and unit over from its prompt instead. A run still marked running whose runner
process is gone is marked failed first, so the CLI can recover it alone. `parallel:` /
`panel:` members, loop members and remote (`host:` / `distribute:`) units still restart.
The full rules are in
[workflow-format.md](workflow-format.md#resuming-an-interrupted-run).

A single agent run continues the same way:

```sh
rupu run review-diff --continue run_01J...                       # interrupted: pick it up
rupu run review-diff --continue run_01J... --model <other-model>  # failed on a refusal / cut-off: try another model
rupu run review-diff --continue run_01J... "now fix the first one"  # any ended run: tell it something new
```

Run it from the same directory as the original run. A continue restores every flag
of the original command; a flag you pass replaces just that one. Which failures can be continued, and
on what, is covered in [response-outcomes.md](response-outcomes.md#continuing-a-failed-run-on-another-model)
and [agent-format.md](agent-format.md#continuing-an-interrupted-run).

### Run control by id: `rupu run pause|resume|list|show`

`rupu run` also takes four control words in place of an agent name. They act on
the run store under `~/.rupu/runs/` (every workflow run, and the record each
standalone `rupu run` writes):

```sh
rupu run list                         # newest first; --limit N, --status <status>
rupu --format json run list           # the full row shape the control plane serves
rupu run show run_01J...              # one run's detail (JSON)
rupu run pause run_01J...             # same as `rupu workflow pause`
rupu run resume run_01J...            # same as `rupu workflow resume`
rupu run resume run_01J... --restart-interrupted   # also: --mode <mode>, --plain
```

`--status` matches one status exactly (`running`, `paused`, `completed`,
`failed`, `awaiting_approval`, …). `show` accepts the same id fragments as
`rupu workflow show-run` (a unique suffix or prefix). `pause` and `resume` are
the workflow primitives: pause takes effect at the run's next safe boundary,
and resume follows the rules in [Resuming interrupted work](#resuming-interrupted-work).
To pick up an interrupted *standalone agent* run, use
`rupu run <agent> --continue <run-id>` instead.

Because these words are reserved, an agent literally named `pause`, `resume`,
`list` or `show` can't be launched with `rupu run <name>`.

### Codenames

Every run, session, step, fan-out unit and sub-agent gets a human codename alongside
its ULID:

| What | Codename |
|---|---|
| a workflow run (its *crew*) | `cobalt-harbor` |
| a step's agent | `cobalt-harbor/heron` |
| fan-out unit 412 of that step | `cobalt-harbor/heron#412` |
| a sub-agent that unit dispatched | `cobalt-harbor/heron#412>lynx#3` |
| a retry of the unit | `cobalt-harbor/heron#412.2` |
| a standalone `rupu run` / a session | `amber-lantern/heron` |

The crew (`color-noun`) is derived from the top-level run or session id; the role
(an animal) is derived from the agent's name, so the same agent keeps the same role
across runs. Names are minted once and stored on the records; runs from before
codenames existed get the same names derived on read. They show in the start line
(`▶ cobalt-harbor  (run_01J…)`), the live view, the `NAME` column of
`rupu workflow runs`, `rupu session list` and `rupu transcript list`, and throughout the
control-plane UI.

A crew name works wherever a run or session id does — `rupu workflow show-run
cobalt-harbor`, `rupu workflow resume cobalt-harbor`, `rupu transcript show …`,
`rupu session show …`. Crew names can repeat over time: a crew resolves to its most
recent run, and if others used the same crew in the last 30 days a note on stderr lists
their ids.

### Re-attach to a run

```sh
rupu watch run_01J...
```

Replay a finished run:

```sh
rupu watch run_01J... --replay --pace=20
```

When attached to a terminal, `rupu watch` now uses the same retained workflow screen as
`rupu workflow run`, including resize-safe reflow and `--view focused|compact|full`. Replay mode
keeps the existing line-stream contract, but `--view` still controls assistant/tool density there.

### Inspect a transcript snapshot

```sh
rupu transcript show run_01J...
rupu transcript show run_01J... --view compact
rupu transcript show run_01J... --view full --pager
```

`rupu transcript show` now renders a retained static transcript snapshot instead of the older
pretty line-stream dump. Use `--view focused|compact|full` to control payload density while keeping
the same transcript timeline structure, and use `--no-color`, `--pager`, or `--no-pager` to
override the configured UI preferences for a single invocation. Structured `json` and `jsonl`
output are unchanged.

### Inspect a session snapshot

```sh
rupu session show ses_01J...
rupu session show ses_01J... --view compact
rupu session show ses_01J... --view full --pager
```

`rupu session show` now renders a retained static session snapshot instead of the older flat
key/value dump. The human terminal surface keeps the session route/workspace/usage summary and a
recent-runs timeline on screen together. Use `--view focused|compact|full` to control how much run
detail is shown: `focused` keeps run summaries only, `compact` adds run metadata, and `full`
expands the retained transcript content inline under each recent run. Use `--no-color`, `--pager`,
or `--no-pager` to override the configured UI preferences for a single invocation. Structured
`json` output is unchanged.

In an interactive session the status header ends with a context gauge, `ctx 52K/200K 26%`: the
last turn's prompt size against the model's input limit, and the percentage, which changes color
as it nears the session's compaction threshold and again once it reaches it. It appears once the input limit is
known and a turn has completed.

### Inspect an issue snapshot

```sh
rupu issues show github:your-org/your-repo/issues/42
rupu issues show github:your-org/your-repo/issues/42 --no-color
rupu issues show github:your-org/your-repo/issues/42 --pager
```

`rupu issues show` now renders a retained static issue snapshot instead of the older flat
key/value dump. The human terminal surface keeps issue metadata and the highlighted body together
on one screen. Use `--no-color`, `--pager`, or `--no-pager` to override the configured UI
preferences for a single invocation. Structured `json` output is unchanged.

### Inspect workflow run history

```sh
rupu workflow runs
rupu workflow show-run run_01J...
rupu workflow show-run run_01J... --view compact
```

`rupu workflow show-run` now uses the same retained workflow timeline language as the live
workflow runner, so completed runs render as a static graph/timeline snapshot instead of the old
flat sideband summary. Use `--view focused|compact|full` to control payload density while keeping
the same workflow structure on screen. In `compact` and `full`, runtime inputs and usage now render
as compact tables instead of dense inline rows.

### Inspect a workflow definition

```sh
rupu workflow show review-changed-files
rupu workflow show review-changed-files --view compact
rupu workflow show review-changed-files --view full --pager
```

`rupu workflow show` now renders a retained static workflow-definition snapshot instead of only
printing highlighted YAML. The human terminal surface keeps workflow summary metadata together with
a graph-style step preview. Use `--view focused|compact|full` to control how much definition
detail is shown. When `--view` is omitted, `workflow show` defaults to `full`. `focused` keeps the
summary plus graph, `compact` adds declared inputs/outputs and step details in table form, and
`full` adds the raw highlighted YAML below the definition snapshot.

### Approve or reject a paused workflow

```sh
rupu workflow approve run_01J...
rupu workflow reject run_01J... --reason "not ready"
```

The run must be in `awaiting_approval` status. Both subcommands accept
`--mode ask|bypass|readonly` (`approve` only, to override the permission mode for the
resumed run) and `--gate <step-id>`.

`--gate` targets one specific parked approval gate by step id. It is required once a
run has more than one gate parked at once — a concurrent DAG run where several gate
steps land in the same batch-park wave, so the run is `awaiting_approval` with multiple
gates open simultaneously and there is no single "the" gate to resolve. Omit `--gate`
for the ordinary single-gate case; the sole parked gate resolves exactly as before.

Resolving one gate of several leaves the others parked:

```sh
rupu workflow approve run_01J... --gate review-gate
rupu workflow reject run_01J... --gate security-gate --reason "missing tests"
```

A gate decision affects only that gate's own path. Approving a gate runs its branch
now; the other gates stay parked and approvable, and their branches wait for their own
decisions. Rejecting a gate prunes only what is reachable solely through it and runs
*that gate's* own `on_reject` cleanup chain; every other branch — including a join it
shares with the rejected one — carries on. If a branch is still executing when you
decide another gate, the process already running the workflow picks the decision up
(it never starts a second copy of the run). The run stays `awaiting_approval` while any
gate is parked; once everything is decided and finished it ends `completed` if any
branch ran to its end, or `rejected` if every branch ended at a rejected gate. (A
linear workflow parks one gate at a time; rejecting it ends the run `rejected`, as
before.)

### Browse issues

```sh
rupu issues list --repo github:your-org/your-repo
rupu issues show github:your-org/your-repo/issues/42
```

### Inspect and run autoflows

```sh
rupu autoflow list
rupu autoflow list --repo github:your-org/your-repo
rupu autoflow show issue-supervisor-dispatch
rupu autoflow show issue-supervisor-dispatch --repo github:your-org/your-repo
rupu autoflow run issue-supervisor-dispatch github:your-org/your-repo/issues/42
rupu autoflow run tracker-controller jira:ENG/issues/42 --repo github:your-org/your-repo
rupu autoflow tick
rupu autoflow serve --repo github:your-org/your-repo
rupu autoflow serve --repo github:your-org/your-repo --worker team-mini-01
rupu autoflow serve --repo github:your-org/your-repo --quiet
rupu autoflow monitor --repo github:your-org/your-repo
rupu --format json autoflow monitor --repo github:your-org/your-repo
rupu autoflow history --repo github:your-org/your-repo
rupu --format csv autoflow history --repo github:your-org/your-repo --event run_launched
rupu autoflow wakes --repo github:your-org/your-repo
rupu autoflow explain github:your-org/your-repo/issues/42
rupu autoflow explain linear:eng-team/issues/42 --repo github:your-org/your-repo
rupu autoflow doctor --repo github:your-org/your-repo
rupu autoflow repair github:your-org/your-repo/issues/42
rupu autoflow requeue github:your-org/your-repo/issues/42 --event github.issue.reopened --not-before 10m
rupu autoflow status
rupu autoflow status --repo github:your-org/your-repo
rupu autoflow claims
rupu autoflow claims --repo github:your-org/your-repo
rupu --format json autoflow claims --repo github:your-org/your-repo
rupu --format csv autoflow wakes --repo github:your-org/your-repo
```

`rupu autoflow list`, `show`, `status`, and `claims` inspect tracked repos, not just the current working directory. Use `rupu repos attach` first if you want to inspect autoflows from outside a checkout, and pass `--repo` when you want to narrow output to one tracked repo. `rupu autoflow show` now renders a compact summary first and then the raw workflow YAML, so it reads like the other `show` commands instead of a metadata dump.

`rupu autoflow run ...` does not steal a live or blocked claim from another autoflow cycle. If the issue is already owned, let `rupu autoflow tick` reconcile it or release the claim first.

For tracker-native issues such as Linear or Jira, `rupu autoflow run` and `rupu autoflow explain` resolve the bound repo from visible autoflows. Pass `--repo` when more than one repo is bound to the same tracker source.

`rupu autoflow claims` now surfaces the tracker source, tracker state, bound repo, and active branch for each claim. `rupu autoflow status` includes the same tracker-native context for contested issues so you can see why a claim is attached before dropping into `explain`.

`rupu autoflow serve` now opens an interactive operator console by default when attached to a terminal. The live screen keeps an issue list and a selected-issue detail pane on screen together, so you can see which issues are active, blocked, queued, or complete and inspect the selected issue’s workflow timeline without leaving the worker. The selected issue pane shows repo/branch/PR routing, run/usage/change summaries, and the workflow stage canvas with live transcript rows nested under the current step. Use `Tab` to switch focus between the issue list and detail pane, `Enter` to pin/unpin the current issue, `Space` to jump back to the hottest issue, `f` to cycle `focused → compact → full`, and the usual scroll keys (`↑/↓`, `j/k`, `PgUp/PgDn`, `g`, `G`) in the detail pane. Use `--quiet` when you want the old daemon-style behavior with no live screen. `rupu autoflow monitor --watch` now uses the same operator-console layout in a read-only mode, so you can inspect the same issue list, selected issue timeline, and queue pressure without running a worker. Plain `rupu autoflow monitor` in a terminal now renders the same issue-list + selected-issue snapshot instead of the old summary frame, and `--view focused|compact|full` applies there too. `rupu autoflow history --watch` uses the same retained layout, but the selected issue detail pane shows the durable history timeline for that issue, optionally alongside the current workflow canvas when the issue is still active. Plain `rupu autoflow history` in a terminal now renders the same issue-list + selected-issue snapshot instead of the old flat history table, and `--view focused|compact|full` applies there too. Use `rupu --format json autoflow monitor` or `rupu --format json autoflow history` when you want structured output for automation.

`rupu autoflow history` is the durable event stream over the same cycle records. Use it when you need to answer what happened recently, export recent run launches or retries, or isolate one issue / worker / source over time.

`rupu autoflow explain` now includes the most recent cycle events for one issue, a direct `rupu watch <run_id>` handoff when a last run exists, and the same execution summary data surfaced in the live timeline: routing, branch/PR, agents/models, message/tool counts, tokens/cost, workspace diff, and merge target. `rupu autoflow claims` and `rupu autoflow status` also surface recent change context so operators can see the last event without leaving the summary views.

### Inspect usage and structured reports

```sh
rupu usage
rupu usage --group-by workflow
rupu usage --repo github:your-org/your-repo
rupu usage --issue github:your-org/your-repo/issues/42
rupu usage --provider anthropic --model claude-sonnet-4-6
rupu usage runs --worker worker_local_cli --backend local_checkout --trigger run_cli
rupu usage backfill
rupu usage runs --failed
rupu usage runs --top-cost 20
rupu --format json usage
rupu --format csv usage --group-by repo
rupu --format json repos tracked
```

Default `rupu usage` shows the last 30 days, total input/output/cached tokens, total cost, and top providers/models/agents, then a breakdown table grouped by `provider + model + agent`.

`CACHED` is prompt-cache reads, a subset of input; prompt-cache writes are reported as
`cache_write_tokens` in `--format json` only. Both are priced at the model's cache rates
(see [providers.md](providers.md#usage-and-cost-accounting)). Narrow the window with
`--since` / `--until` (RFC-3339, or relative: `--since 7d`, `24h`, `30m`) and the set with
`--workflow <name>` or `--agent <name>`.

`rupu usage` folds the runs' transcripts, joined with workflow-run metadata. The control
plane reads each workflow run's usage ledger first (`runs/<run_id>/usage.jsonl`, one
row per LLM call as it happens, dispatched sub-agents included), so its Usage page and
run views show a running run's tokens and cost live.

Breakdowns support:

- `--group-by provider`
- `--group-by model`
- `--group-by agent`
- `--group-by workflow`
- `--group-by repo`
- `--group-by day`

Run-level views support:

- `rupu usage runs --failed`
- `rupu usage runs --status completed`
- `rupu usage runs --top-cost 20`

Metadata-backed filters support:

- `--repo github:your-org/your-repo`
- `--issue github:your-org/your-repo/issues/42`
- `--worker worker_local_cli`
- `--backend local_checkout`
- `--trigger run_cli`

If older standalone `rupu run` transcripts predate sidecars, backfill them with:

- `rupu usage backfill`
- `rupu --format json usage backfill`

Structured output now follows one shared contract:

- `table` — default human view
- `json` — structured detail or collection report
- `csv` — collection/report views with stable row shapes

Collection views that support `--format json|csv`:

- `rupu agent list`
- `rupu auth status`
- `rupu cleanup`
- `rupu cron list`
- `rupu cron events`
- `rupu issues list`
- `rupu models list`
- `rupu repos list`
- `rupu repos tracked`
- `rupu session list`
- `rupu transcript list`
- `rupu usage`
- `rupu workflow list`
- `rupu workflow runs`
- `rupu autoflow list`
- `rupu autoflow wakes`
- `rupu autoflow status`
- `rupu autoflow claims`
- `rupu autoflow history`
- `rupu autoflow doctor`
- `rupu ui themes`

Detail views that support `--format json`:

- `rupu agent show`
- `rupu auth backend`
- `rupu issues show`
- `rupu session show`
- `rupu workflow show`
- `rupu workflow show-run`
- `rupu transcript show`
- `rupu autoflow show`
- `rupu autoflow explain`
- `rupu ui theme show`
- `rupu ui theme validate`
- `rupu ui theme import`

Event/timeline views use a separate contract:

- `rupu transcript show`
  - `pretty` (default retained transcript snapshot)
  - `json`
  - `jsonl`
- `rupu workflow show-run`
  - `pretty` (default retained workflow snapshot)
  - `json`

Snapshot views with a custom structured surface:

- `rupu auth backend` (`table` and `json`)
- `rupu workflow show` (`table` and `json`)
- `rupu issues show` (`table` and `json`)
- `rupu autoflow monitor` (`table` and `json`)

Persistent agent sessions:

- `rupu session start <agent> [target] [prompt] [--provider <account> --model <id>] [--idle] [--skill-preset rupu-session-v1|none]`
- `rupu session list [--all|--archived]`
- `rupu session show <session-id>`
- `rupu session send <session-id> <prompt>`
- `rupu session attach <session-id>`
- `rupu session stop <session-id>`
- `rupu session hibernate <session-id>` / `rupu session hibernate --idle`
- `rupu session compact <session-id> [--window <tokens>]`
- `rupu session usage-timeline <session-id>`
- `rupu session archive <session-id>`
- `rupu session restore <session-id>`
- `rupu session delete <session-id> --force`
- `rupu session prune [--older-than 30d] [--dry-run]`

Sessions keep agent conversation state across multiple turns. A session turn runs in a
child `rupu` worker process, so `attach` can be interrupted without killing the active
turn. Re-attach later with `rupu session attach <session-id>`.

While attached:

- start typing, or press `Enter`, to compose the next prompt; `Enter` sends it (while a
  turn is running the full-screen view queues it for the worker; the plain line view
  reports `session busy` instead)
- press `Tab` with a `/` prompt open to complete slash commands; arrows move through the
  menu, `Enter` accepts, `Esc` closes it
- press `Ctrl-U` to clear the prompt and `Ctrl-W` to delete its last word
- press `Esc` with no prompt open to cancel the active turn (see below)
- press `Ctrl-F` to cycle the transcript view, `Up`/`Down`, `PageUp`/`PageDown`, `Home`/`End`
  to scroll (scrolling up loads older history)
- press `Ctrl-D` or `Ctrl-]` to detach without stopping the worker
- press `Ctrl-C` to quit the viewer
- press `F1` for attach help
- prompt input also accepts slash commands:
  - `/help`
  - `/status`
  - `/history`
  - `/runs`
  - `/transcript`
  - `/cancel` (asks the running turn to stop; see below)
  - `/compact` (summarize older turns now; see below; the session must be idle)
  - `/coverage` (the session's coverage progress: concerns complete and gap files;
    only for an agent with a `concerns:` block, after its first turn)
  - `/stop`
  - `/detach`
  - `/quit` (or `/exit`)
  - read-only CLI views, routed inline: `/workflow list|show|show-run|runs …`,
    `/session list|show …`, `/transcript list|show …`, `/issues list|show …` (for
    example `/workflow show-run current --view full`). Other subcommands are not
    accepted. These work in the full-screen attach view only; the plain line view
    says so instead.

**Cancelling a turn.** `/cancel` and `Esc` do not kill the worker. They write a cancel
request addressed to the active run, under the session directory, and the turn that owns
that run picks it up: any running tool finishes, the turn ends at a safe boundary with a
`run_complete` of `aborted` ("turn cancelled by operator") in its transcript, the
conversation so far is kept, and the worker goes back to idle for the next prompt. The
viewer shows `cancel requested`, not `cancelled`, because the request is acknowledged
before the turn ends; press `Enter` once the status is idle to send the next prompt. A
request can only ever cancel the run it names, never a later turn. A worker started by a
rupu that predates cooperative cancel still has to be stopped after its current turn
(`rupu session stop <id>`) to gain it. The same cancel is available over HTTP as
`POST /api/sessions/:id/commands` with `{"command": "/cancel", "expected_run_id": "<run>"}`
(contract: [session-command-api.md](session-command-api.md); routes:
[cp-api.md](cp-api.md#sessions)).

### Stopping, hibernating and upgrading sessions

**Stop is cancellation.** `rupu session stop <id>` ends the session's worker and
the turn it is running (recorded `aborted`), drops every queued turn and leaves the
session's message space. A stopped session refuses `rupu session send` (and the CP's
send answers 409) until `rupu session attach <id>` reactivates it.

**Hibernate cancels nothing.** `rupu session hibernate <id>` releases an idle
session's worker process now: the session stays `idle`, keeps its queue and its
place in its message space (peers can still message it), and its next send starts a
fresh worker. It refuses (exit 1, with the reason) while a turn runs, turns are queued
or claimed, or for a session in `ask` permission mode, whose next worker needs a
fresh approval handoff. `rupu session hibernate --idle` does this for every active
session that qualifies and skips the rest. Over HTTP it is
`POST /api/sessions/:id/hibernate`; over MCP, `sessions.hibernate`.

Idle workers also hibernate on their own after `[session].worker_idle_timeout_secs`
(default 30 minutes; `0` turns it off; `ask` sessions are exempt) — see
[configuration.md](configuration.md#session). An idle worker checks its session and
queue with a `stat` and backs off to one poll a second, so a new turn can take up to
a second to start once a worker has been idle for a while.

**Upgrades.** A worker runs the `rupu` binary it was started from. When the binary
on disk is newer, the next send replaces an idle worker; a worker that is busy with a
turn is never replaced (that would lose the turn): it finishes its work and then
retires itself, and the next send starts one on the new binary.

### Built-in session (`rupu-session`)

`rupu-session` is a session agent compiled into the binary, so a project needs no agent
file, stock fleet or specialist to open a session on it:

```sh
rupu session start rupu-session --prompt "explain how the login flow works"
rupu session start rupu-session --provider openai --model gpt-5 --prompt "review the diff"
rupu session start rupu-session --idle
```

- The name is reserved: it resolves before any agent file in `.rupu/agents/` or
  `~/.rupu/agents/`, including a broken or same-named one.
- It is `readonly` by default: reads and rupu's own bookkeeping (coverage, findings) are
  allowed, workspace writes and external effects are denied, and children it dispatches are
  capped at readonly. Pass `--mode bypass` to let it write. `ask` is refused, as for every
  session.
- Its provider, model and auth are unpinned, with `fallbacks: []`, so the selection you
  make is the one the session runs on. `--provider <account>` (which requires `--model`)
  and `--model <id>` freeze the selection into the session's settings before the first
  turn; with neither, the normal config resolution applies. Both flags work for any agent.
- Its tool list is the core file tools, the catalog reads (`agents.*`, `workflows.*`,
  `catalog.search`), `dispatch`/`join`/`workflows.generate`, `coverage.*`, `findings.*`,
  `assets.mark` and the SCM/issue connector namespaces, resolved against the services the
  run has and the ordinary permission policy. Three bundled concerns (correctness,
  verification, security and data boundaries) give it a coverage ledger of its own.
- `--idle` creates the session record with zero turns, prints `session: <id>` and starts
  no worker and no model call. It conflicts with a target, a prompt and `--into`. Send the
  first turn later with `rupu session send`.
- `--skill-preset rupu-session-v1|none` chooses the session's skill preset; it is only
  accepted for `rupu-session`. The default is the preset. See
  [skills.md](skills.md#session-skill-preset).
- The project root is the current directory, canonicalized, even when it has no `.rupu/`
  marker; the session never borrows an ancestor project's agents or configuration.

The control plane starts the same session with `POST /api/projects/:ws_id/sessions`
(features `session.builtin_harness` and, for `idle`, `session.idle_harness`), and the
operator MCP as `projects.start_session`. Contract:
[session-harness-2026-11-06.md](session-harness-2026-11-06.md); routes:
[cp-api.md](cp-api.md#projects-and-code).

### Runtime settings

A session's provider, model and declared tools can be changed for its next turn without a
new session. The settings are revisioned: `GET /api/sessions/:id/settings` returns the
frozen `defaults`, the current `settings` with their `revision`, the permission mode and
the tool catalog, and `PUT` to the same path takes the settings object back with that
revision (a stale revision is a 409; reload and retry). A write needs a writable
`rupu cp serve` on the host that owns the session; an archived session and a remote host
are refused. The worker reads the settings at the start of each turn (`applies:
next_turn`), so a running turn keeps the provider it started on. An explicit model or
provider turns the agent's and config's fallback chain off, even when it names the
original model; a tools-only edit keeps the chain. After a model change, `rupu session
compact` needs an explicit `--window`. `rupu session start --provider/--model` writes the
same settings at revision 1. Contract:
[session-runtime-controls.md](session-runtime-controls.md); routes:
[cp-api.md](cp-api.md#sessions).

### Orchestration

A session can opt into the lead coordination tools an agentiflow lead has, without
becoming a flow run and without widening its permission mode. `GET`/`PUT
/api/sessions/:id/orchestration` carry exactly `{"revision": n, "enabled": true|false}`
(stale revision: 409); the change applies on the next turn. Enabling grants the session
`dispatch`/`join`, `workflows.generate`, `board.*`, `msg.send`, the catalog reads and
`findings.report`, over the shared launcher, board, mailbox and catalog services.
`goal.status`, `goal.coverage` and `budget.status` are deliberately absent: an ordinary
session has no supervising agentiflow envelope to answer them. Scheduling is turn-bound.
Nothing runs between turns: children still unfinished when a turn ends are checkpointed
as interrupted through the normal launcher, and the next enabled turn reopens and
continues them, even across a worker restart; completed children come back as results
without rerunning. Disabling suspends that continuation and keeps the records. Contract:
[session-orchestration.md](session-orchestration.md); routes:
[cp-api.md](cp-api.md#sessions).

### Sessions and workflow runs

A session can hold links to workflow runs in its project:

- **Launch from a session.** `POST /api/workflows/:name/run` with `session_id`, the
  definition's `scope_kind`/`scope_id`, its `expected_revision` and the registered
  `workspace_id` runs the workflow as an ordinary workflow run and records a durable link
  on the session, pinned to that saved revision. The receipt carries the `association`.
  The run is not a session turn and gets no invented parent.
- **Attach an existing run.** `POST /api/sessions/:id/workflows` with `{"run_id": "…"}`
  links an active or archived run from the same project without executing it. The run's
  records stay byte-for-byte unchanged; the link carries `origin: "attached"` and no
  source revision, since the historical source is unknown.
- **List the links.** `GET /api/sessions/:id/workflows` returns them with their recorded
  status; a linked run deleted later shows `status: "unavailable"`.
- **Project history.** `GET /api/projects/:id/workflow-history?offset=&limit=&q=` lists
  the project's active and archived workflow runs, newest first, with a plain substring
  `q` over run id, workflow name and codename.

A built-in `rupu-session` sees its linked runs on each turn as bounded reference context
(run id, workflow name, origin, recorded status and where the records live), never their
inputs, events or transcripts. The features are `workflow.session_link`,
`workflow.session_attach` and `workflow.session_history`; the operator MCP tools are
`sessions.workflows`, `sessions.attach_workflow` and `projects.workflow_history`.
Contract: [plans/2026-11-06-session-workflow-links-design.md](plans/2026-11-06-session-workflow-links-design.md)
and [harness-2026-11-06/historical-workflow-contract.md](harness-2026-11-06/historical-workflow-contract.md);
routes: [cp-api.md](cp-api.md#sessions).

The attach header shows the session's token totals, `Cov <complete>/<total>` when
the agent declares `concerns:`, and a **context gauge**: the last turn's input
tokens as a percentage of the model's input limit (the resolved model limit, else
the agent's `contextWindowTokens`). It is green well below the compaction point,
amber within 15 points of it, and red at or past it. The compaction point is the
model's `compact_at_percent` (default 80%; an agent can set `compactAtPercent`).
The gauge is hidden until a turn has completed or when no input limit is known.

**Compacting a session.** A long session's stored conversation can be summarized
on demand:

```sh
rupu session compact ses_01J...
rupu session compact ses_01J... --window 1000000   # size against an explicit input limit
```

It summarizes the older turns so the history fits under the same threshold a run
compacts at, and stores the result as the session's history. It refuses a session
that is running (stop it, or `/cancel` the turn, first), does nothing when the
history has fewer than four messages, and needs a known input limit: when the
model's limits are unknown and the agent pins no `contextWindowTokens`, pass
`--window`. `/compact` in the attach view queues the same thing for the worker.

**Per-turn usage.** `rupu session usage-timeline <session-id>` prints one row per
turn across every run the session recorded, including sub-agents those runs
dispatched (turn, run id, tokens in / out / cached); `--format json|csv` are supported.

Lifecycle notes:

- `archive` hides the session from the default `session list` view and moves its owned
  transcripts out of the active transcript set
- `restore` brings an archived session and its owned transcripts back into the active set
- `delete --force` permanently removes the session and its owned transcripts
- a running session must be stopped before it can be archived or deleted

Standalone transcript lifecycle:

- `rupu transcript list [--limit 50] [--all|--archived]` — newest first; the limit bounds how many transcripts are read in full, so raise it deliberately on a large workspace
- `rupu transcript archive <run-id>`
- `rupu transcript delete <run-id> --force`
- `rupu transcript prune [--older-than 30d] [--dry-run]`
- `rupu cleanup [--older-than 30d] [--dry-run] [--sessions|--transcripts]`
- `rupu cleanup --stats [--sessions|--transcripts]`

Install shell completion with `rupu completions install` to get dynamic
tab-completion for session ids and transcript run ids.

For a man page, `rupu man` prints one in roff to stdout, generated from the
binary's own command definitions (so it never describes a flag the binary
lacks): `rupu man > ~/.local/share/man/man1/rupu.1`, or view it directly with
`rupu man | man -l -`. Packaged installs ship it as `rupu.1`.

Transcript archive/delete is only available for standalone runs. If a transcript is owned
by a session, manage it through `rupu session archive|delete` instead.

A standalone run that never finished (a failed pre-flight, a killed run) leaves
`$RUPU_HOME/runs/<run-id>/` holding only its coverage stream, with no `run.json`. That
directory follows the transcript: `archive` moves it to `$RUPU_HOME/runs-archive/`, and
`delete`, `prune` and `cleanup` remove it.

Retention defaults:

- if `--older-than` is omitted, archived session prune uses `[storage].archived_session_retention`
- if `--older-than` is omitted, archived transcript prune uses `[storage].archived_transcript_retention`
- both fall back to `30d` when unset

`rupu cleanup` is the operator shortcut over both archived resource types:

- default: clean archived sessions and archived standalone transcripts together
- `--sessions`: only archived sessions
- `--transcripts`: only archived standalone transcripts
- `--stats`: show resource counts and byte totals instead of deleting
- `--dry-run`: preview deletions without removing files

Example global config:

```toml
[storage]
archived_session_retention = "30d"
archived_transcript_retention = "14d"
```

Netflow ledger retention:

- `rupu netflow prune [--older-than 30d] [--dry-run]` deletes per-run netflow ledgers
  (`<netflow_dir>/<run_id>.jsonl` — the audit trail of every host rupu's own outbound HTTP
  reached during a run) older than the cutoff
- omitting `--dry-run` deletes immediately, same direction as `transcript prune`; run
  `--dry-run` first to preview what would be removed and how many bytes would be reclaimed
- has **no `[storage]` config key of its own** — it does not read
  `archived_transcript_retention`/`archived_session_retention`, or any other retention
  default. When `--older-than` is omitted it falls back to a hardcoded `30d`.
- a ledger is matched by file mtime, but a ledger whose run is still live is never deleted,
  however long the run has been idle: a workflow run that hasn't finished (paused and
  awaiting-approval runs included, unless it is `running`/`pending` with a dead recorded runner
  pid) keeps its own, its steps', its fan-out units' and its sub-agents' ledgers, and a
  standalone `rupu run` whose process is alive keeps its own and its sub-agents'. These rows
  report `skipped_live`.
- regardless of `--older-than`, anything modified in roughly the last hour is never eligible —
  a fixed one-hour floor, not configurable, that exists specifically to keep a very short or
  mistaken cutoff from deleting a ledger a run is actively writing to right now
- sweeps both the project-local `.rupu/netflow/` (if it exists) and the global
  `~/.rupu/netflow/` root, deduplicated when they resolve to the same directory

UI themes:

- `rupu ui themes`
- `rupu ui theme show <name>`
- `rupu ui theme validate path/to/theme.toml`
- `rupu ui theme import path/or/url --from auto|rupu|base16`

Theme configuration is split between syntax highlighting and palette chrome:

```toml
[ui]
theme = "catppuccin-mocha"
```

That is the simple shared selector. It applies the same named theme across syntax and
palette when both exist. If the shared name only maps directly to one side, `rupu`
falls back to the palette theme's syntax hint.

```toml
[ui]
color = "always"
pager = "never"
live_view = "focused"

[ui.syntax]
theme = "Solarized (dark)"

[ui.palette]
theme = "tokyo-night"
```

Notes:

- Built-in parity names include `catppuccin-mocha`, `tokyo-night`, `dracula`,
  `gruvbox-dark`, `github-dark`, `github-light`, `solarized-dark`, and
  `solarized-light`.
- `[ui].theme` is the simple shared selector; `[ui.syntax]` and `[ui.palette]` are the
  advanced override knobs.
- `[ui].live_view` sets the default live event density for:
  - `rupu run`
  - `rupu transcript show`
  - `rupu session attach`
  - `rupu workflow run`
  - `rupu workflow show-run`
  - `rupu watch`
  - `rupu autoflow serve`
- `focused` keeps the graph/timeline and semantic summaries only.
- `compact` keeps the same timeline, shows assistant bodies, and trims tool payloads to previews.
- `full` keeps the same timeline and expands assistant/tool payloads fully with syntax highlighting.
- `--view focused|compact|full` overrides the config per command.
- Global custom themes live in `~/.rupu/themes/`.
- Project-local themes live in `<repo>/.rupu/themes/`.
- Phase 1 import supports native rupu theme files and Base16 themes.

---

## Targets and execution context

`rupu run` and `rupu workflow run` accept an optional target positional.

Common forms:

- `github:owner/repo`
- `github:owner/repo#42`
- `github:owner/repo/issues/123`
- `gitlab:group/project`
- `gitlab:group/project!7`
- `gitlab:group/project/issues/9`

Behavior:

- repo and PR / MR targets clone to a temp workspace for the run
- issue targets do not clone; the workflow runs in the current checkout and receives `{{ issue.* }}` metadata
- autoflow issue cycles prefer persistent worktrees under `~/.rupu/autoflows/worktrees/`

Practical implication:

- if an issue-target workflow needs to read or modify repo files, run it from the correct local checkout

---

## Recommended usage patterns

### Local coding assistant mode

Use checked-in project agents such as:

- `fix-bug`
- `add-tests`
- `review-diff`
- `scaffold`

Examples:

```sh
rupu run fix-bug "cargo test parser::tests::rejects_bad_token fails"
rupu run add-tests "cover parser::parse_config edge cases"
rupu run scaffold "add an IssueSummary struct in crates/rupu-scm/src/types.rs"
```

### Workflow mode

Use workflows when work crosses boundaries:

- multiple specialists
- approvals
- phase planning
- issue intake
- PR review loops

Examples are in [development-flows.md](development-flows.md) and [examples/README.md](../examples/README.md).

### Autoflow mode

Use autoflows when the same workflow should keep owning an issue over time.

Typical pattern:

- attach the repo once with `rupu repos attach`
- declare `autoflow:` and `contracts:` in the workflow YAML
- store schemas under `.rupu/contracts/`
- choose an operator mode:
  - `rupu autoflow tick` from an OS scheduler
  - `rupu autoflow serve` as one always-on local worker
- set `[autoflow].cleanup_after` if you want completed claims and their worktrees pruned automatically

Operational cleanup:

- `rupu autoflow release <issue-ref>` now removes the persisted claim and its managed worktree immediately
- terminal `complete` and `released` claims are pruned on later `rupu autoflow tick` runs once `cleanup_after` has elapsed

Examples:

```sh
rupu autoflow show issue-supervisor-dispatch
rupu autoflow show issue-supervisor-dispatch --repo github:your-org/your-repo
rupu autoflow run issue-supervisor-dispatch github:your-org/your-repo/issues/42
rupu autoflow tick
rupu autoflow serve --repo github:your-org/your-repo --worker laptop-01
```

Autoflow runtime model:

```mermaid
flowchart LR
    A[issue + repo policy] --> B[wake queue]
    C[cron poll] --> B
    D[webhook hint] --> B
    E[manual requeue] --> B
    B --> F[rupu autoflow tick]
    B --> G[rupu autoflow serve]
    F --> H[RunEnvelope]
    G --> H
    H --> I[local_worktree backend]
    I --> J[run store]
    I --> K[artifact manifest]
    I --> L[claim state]
```

Operational visibility:

- `rupu autoflow status` shows contested issues when more than one autoflow matches the same issue
- `rupu autoflow claims` shows the selected workflow priority and the losing contenders, for example `*issue-supervisor-dispatch[100], phase-ready-autoflow[50]`
- tracker-native claims include source and state context such as `linear:eng-team` / `In Review`, plus the bound repo and branch that will execute the work
- if a higher-priority autoflow starts matching later, `rupu autoflow tick` can hand ownership to it once the old claim is idle; active or approval-paused claims stay put until they finish or are released

Two useful shapes:

- controller autoflow: selects the next workflow and emits `dispatch`
- direct autoflow: owns one issue phase directly and returns `await_human` or `complete`

See [workflow-format.md](workflow-format.md) for the `autoflow:` and `contracts:` schema and [examples/README.md](../examples/README.md) for copyable controller and direct examples.

Operator recovery loop:

- `rupu autoflow serve --repo ...` shows the live issue lifecycle directly in one terminal when interactive
- `rupu autoflow monitor --repo ...` shows the same current workers, active claims, recent cycle activity, wake pressure, and compact per-run execution metrics as a read-only operator view
- `rupu autoflow history --repo ...` shows the recent durable event stream, with filters for issue, source, worker, and event kind
- `rupu autoflow wakes --repo ...` shows queued vs recently processed wakes
- `rupu autoflow explain <issue-ref>` shows the claim, last run, selected workflow, execution metrics, branch/PR routing, queued wakes, and pending dispatch for one issue
- `rupu autoflow doctor --repo ...` scans for mismatched claim/run state, missing worktrees, missing repo bindings, stale locks, and invalid queued wake payloads
- `rupu autoflow repair <issue-ref>` applies safe repairs such as rebuilding a missing worktree or dropping invalid queued wakes
- `rupu autoflow requeue <issue-ref>` injects one manual wake when an operator wants another reconciliation pass without waiting for the next external event

Typical operator session:

```sh
rupu autoflow monitor --repo github:your-org/your-repo
rupu autoflow history --repo github:your-org/your-repo --event run_launched
rupu autoflow status --repo github:your-org/your-repo
rupu autoflow wakes --repo github:your-org/your-repo
rupu autoflow explain github:your-org/your-repo/issues/42
rupu autoflow doctor --repo github:your-org/your-repo
rupu autoflow repair github:your-org/your-repo/issues/42
rupu autoflow requeue github:your-org/your-repo/issues/42 --event github.issue.reopened --not-before 5m
```

Deployment modes:

- **Laptop, no inbound internet**: use `[triggers].poll_sources` plus `rupu cron tick --only-events`, then run `rupu autoflow tick` on a schedule or keep `rupu autoflow serve` running locally for lower-latency claim execution.
- **Dedicated always-on machine**: run `rupu autoflow serve` continuously and optionally pair it with `rupu webhook serve` for faster wake hints.
- **Tunneled workstation**: advanced users can expose `rupu webhook serve` behind Tailscale, Cloudflare Tunnel, or ngrok, but this is optional and not the default local setup.
- **Future cloud relay**: long term, `rupu.cloud` can receive webhooks and dispatch the same workflow envelopes back to local or cloud workers. The workflow files do not change for that transition.

Typical commands by mode:

- **Solo laptop**

```sh
rupu repos attach github:your-org/your-repo .
rupu cron tick --only-events
rupu autoflow serve --repo github:your-org/your-repo --worker laptop-01
```

- **Dedicated worker machine**

```sh
rupu repos attach github:your-org/your-repo /srv/rupu/your-repo
RUPU_GITHUB_WEBHOOK_SECRET=... rupu webhook serve --addr 0.0.0.0:8080
RUPU_LINEAR_WEBHOOK_SECRET=... rupu webhook serve --addr 0.0.0.0:8080
rupu autoflow serve --repo github:your-org/your-repo --worker build-box-01
```

- **Tunneled workstation**

```sh
rupu repos attach github:your-org/your-repo .
rupu webhook serve --addr 127.0.0.1:8080
# expose the local port with your tunnel of choice
rupu autoflow serve --repo github:your-org/your-repo --worker tunnel-laptop-01
```

- **Future hybrid cloud / local dispatch**

```sh
# webhook ingress and scheduling happen in rupu.cloud
# a registered local worker still runs the same workflow files
rupu autoflow serve --repo github:your-org/your-repo --worker local-worker-01
```

---

## Portable runtime records

Plan 2 makes the local CLI the reference implementation of four portable records. Future Slice E / `rupu.cloud` services should consume these shapes rather than inventing a second runtime protocol.

### `RunEnvelope`

Stored per run as `run_envelope.json`.

```json
{
  "version": 1,
  "run_id": "run_01JXYZ",
  "kind": "workflow_run",
  "workflow": {
    "name": "phase-delivery-cycle",
    "source_path": ".rupu/workflows/phase-delivery-cycle.yaml",
    "fingerprint": "sha256:abc123"
  },
  "repo": {
    "repo_ref": "github:Section9Labs/rupu",
    "project_root": "/tmp/repo",
    "workspace_id": "ws_01",
    "workspace_path": "/tmp/repo"
  },
  "trigger": {
    "source": "autoflow",
    "wake_id": "wake_01",
    "event_id": "github.pull_request.merged"
  },
  "inputs": {
    "phase": "phase-2"
  },
  "context": {
    "issue_ref": "github:Section9Labs/rupu/issues/42",
    "target": "github:Section9Labs/rupu/issues/42",
    "event_present": true,
    "issue_present": true
  },
  "execution": {
    "backend": "local_worktree",
    "permission_mode": "bypass",
    "workspace_strategy": "managed_worktree",
    "strict_templates": true
  },
  "autoflow": {
    "name": "issue-supervisor-dispatch",
    "claim_id": "github:Section9Labs/rupu/issues/42",
    "priority": 100
  },
  "correlation": {
    "parent_run_id": "run_parent",
    "dispatch_group_id": "dispatch_01"
  },
  "worker": {
    "requested_worker": "local",
    "assigned_worker_id": "worker_local_cli"
  }
}
```

### `WakeRecord`

Stored under `~/.rupu/autoflows/wakes/queue/` or `processed/`.

```json
{
  "version": 1,
  "wake_id": "wake_01JXYZ",
  "source": "webhook",
  "repo_ref": "github:Section9Labs/rupu",
  "entity": {
    "kind": "issue",
    "ref": "github:Section9Labs/rupu/issues/42"
  },
  "event": {
    "id": "github.issue.labeled",
    "delivery_id": "delivery-123",
    "dedupe_key": "github:issue:labeled:42:delivery-123"
  },
  "payload_ref": "/Users/matt/.rupu/autoflows/wakes/payloads/wake_01JXYZ.json",
  "received_at": "2026-05-10T03:00:00Z",
  "not_before": "2026-05-10T03:00:00Z"
}
```

### `ArtifactManifest`

Stored per run as `artifact_manifest.json`.

```json
{
  "version": 1,
  "run_id": "run_01JXYZ",
  "backend_id": "local_worktree",
  "worker_id": "worker_local_cli",
  "generated_at": "2026-05-10T03:05:00Z",
  "artifacts": [
    {
      "id": "art_run",
      "kind": "run_record",
      "name": "run-record",
      "producer": "run",
      "local_path": "/tmp/runs/run_01/run.json"
    },
    {
      "id": "art_outcome",
      "kind": "summary",
      "name": "autoflow-outcome",
      "producer": "step.finalize",
      "inline_json": {
        "status": "await_human",
        "summary": "draft PR opened"
      }
    }
  ]
}
```

### `WorkerRecord`

Stored under `~/.rupu/autoflows/workers/`.

```json
{
  "version": 1,
  "worker_id": "worker_local_team-mini_cli",
  "kind": "cli",
  "name": "team-mini",
  "host": "team-mini.local",
  "capabilities": {
    "backends": ["local_worktree"],
    "scm_hosts": ["github"],
    "permission_modes": ["bypass", "readonly"]
  },
  "registered_at": "2026-05-10T03:00:00Z",
  "last_seen_at": "2026-05-10T03:22:00Z"
}
```

These records are the contract boundary for future cloud or hybrid execution. The local CLI already writes them, so any later control plane should treat them as the source of truth.

---

## Working with SCM and issues

### Review a PR

```sh
rupu run scm-pr-review github:your-org/your-repo#42
```

### Use the unified SCM / issue tool surface inside your own agents

Add tools such as:

```yaml
tools:
  - scm.prs.get
  - scm.prs.diff
  - scm.prs.create
  - issues.get
  - issues.comment
```

Or allow whole namespaces:

```yaml
tools: [scm.*, issues.*]
```

Keep reviewer agents read-only even if their `tools:` list names writable SCM tools; `permissionMode: readonly` will block writes.

The `findings.*` MCP tools are never offered to an agent, even under `tools: ["*"]`: they need the
run context only workflow `action:` steps have. Agents record, query and tag
findings with the `findings.report`, `findings.query` and `findings.tag` builtins.

---

## Triggers and long-running automation

### Cron-driven workflows

List what would be eligible:

```sh
rupu cron list
```

Tick cron and event pollers:

```sh
rupu cron tick
```

Typical crontab split:

```text
* * * * *   rupu cron tick --skip-events
*/5 * * * * rupu cron tick --only-events
```

Linear can also participate in the polled tier without a public webhook endpoint:

```toml
[triggers]
poll_sources = ["linear:72b2a2dc-6f4f-4423-9d34-24b5bd10634a"]
```

Authenticate once with:

```sh
rupu auth login --provider linear --mode api-key
```

The first poll warms a local snapshot for that team and emits zero events. Later polls diff the snapshot and emit `linear.issue.opened` plus normalized `linear.issue.updated` state-transition events.

Jira can participate in the same polled tier. Use the explicit source form when you want the config to be self-contained:

```toml
[triggers]
poll_sources = ["jira:acme.atlassian.net/ENG"]
```

Or set the site once and use short project keys:

```toml
[scm.jira]
base_url = "https://acme.atlassian.net"

[triggers]
poll_sources = ["jira:ENG"]
```

Authenticate with a Jira Cloud email and API token stored as one API-key credential:

```sh
printf '%s' 'matt@example.com:atlassian_api_token' | \
  rupu auth login --provider jira --mode api-key
```

The first poll warms a local snapshot for that project and emits zero events. Later polls emit `jira.issue.opened` and normalized `jira.issue.updated` events with workflow-state, priority, project, and sprint transitions.

### Webhook-driven workflows

```sh
RUPU_GITHUB_WEBHOOK_SECRET=... rupu webhook serve --addr 0.0.0.0:8080
RUPU_LINEAR_WEBHOOK_SECRET=... rupu webhook serve --addr 0.0.0.0:8080
RUPU_JIRA_WEBHOOK_SECRET=... rupu webhook serve --addr 0.0.0.0:8080
```

Use webhook mode when you want lower latency or event types that polling does not expose. Laptop users usually should not expose a local webhook receiver directly; start with polling and `rupu autoflow tick` or `rupu autoflow serve` instead.

`rupu webhook serve` now looks beyond the current checkout: it can load project workflows from tracked repos under `rupu repos ...`, and it dispatches the exact matched workflow file rather than resolving by bare workflow name from the server's cwd.

Linear issue webhooks are normalized before dispatch. Workflows can therefore target portable native tracker aliases such as `issue.state_changed` and `issue.entered_workflow_state` instead of manually unpacking Linear's raw `updatedFrom` structure in every `filter:`.

Jira Cloud issue webhooks are normalized too. `jira:issue_updated` changelog transitions become portable aliases such as `issue.entered_workflow_state.ready_for_review`, `issue.sprint_changed`, and `issue.priority_changed`.

GitHub Projects v2 item webhooks are normalized too. When an organization-level `projects_v2_item` event changes an issue item's `Status` field, workflows can target the same portable aliases such as `issue.entered_workflow_state.ready_for_review` and `issue.state_changed.todo.to.in_progress`.

If the webhook delivery is sparse, `rupu webhook serve` can enrich the payload through the configured GitHub credential. That restores project titles, issue numbers, repository names, and select/iteration field names before alias matching, so the same workflow filters keep working even when GitHub omits those names from the delivery body.

Current boundary:

- Linear supports both webhook and `poll_sources = ["linear:<team-id>"]`.
- Jira supports both webhook and `poll_sources = ["jira:<site>/<project>"]` or `poll_sources = ["jira:<project>"]` when `[scm.jira].base_url` is configured.
- GitHub Projects v2 native state mapping is webhook-only for now, through the standard GitHub webhook receiver and the `projects_v2_item` organization webhook event. GitHub still marks Projects webhooks as public preview, but `rupu webhook serve` now hydrates sparse deliveries when a GitHub auth token is configured.
- Both trackers now support tracker-native autoflow claim ownership while still executing repo-bound workflows and worktrees.

When the repo is tracked under `rupu repos ...`, `rupu webhook serve` also queues `autoflow.wake_on` hints. The webhook receiver does not run the autoflow itself; it records the hint and the next `rupu autoflow tick` or active `rupu autoflow serve` cycle consumes it.

---

## MCP mode

Expose `rupu` to another MCP client (Claude Code, Cursor, Claude Desktop) over HTTP:

```sh
rupu cp serve --no-web   # MCP at http://127.0.0.1:7878/mcp
claude mcp add --transport http rupu http://127.0.0.1:7878/mcp
```

The client gets operator tools (runs, workflows, agents, sessions, messages, `wait`) and the same unified repo / issue tools. See [mcp.md](mcp.md). `rupu mcp serve` (stdio) is deprecated.

---

## Control plane, remote hosts, and updates

### Local control-plane web UI

```sh
rupu cp serve
rupu cp serve --bind 0.0.0.0:7878 --token secret123
rupu cp serve --no-open
```

`rupu cp serve` starts a local HTTP server (default `127.0.0.1:7878`) that serves the
rupu web UI: run history, Live Events, workflow/agent authoring, and approval gates. It
is not just an HTTP server — while it runs, it also drives three in-process background
loops on a timer: the autoflow reconciler, the cron/event-trigger tick, and the gate
sweep (enforces gate `on_timeout` routing and reaps orphaned runs whose recorded
`runner_pid` has died). Each loop is independently gated by a `[cp]` config key
(`autoflow_reconcile_enabled`, `cron_tick_enabled`, `gate_sweep_enabled`; all default
`true` at a 60s interval — see [configuration.md](configuration.md#cp)), so a `cp serve`
process can stand in for a separate `rupu autoflow serve` / `rupu cron tick` cron
entry / gate-timeout watcher.

`--token` gates `/api/*` behind `Authorization: Bearer <token>`; the web UI itself and
`/healthz` stay open on localhost regardless. Without `--no-open`, the served URL opens
in a browser automatically when run from an interactive terminal; the URL is always
printed either way.

### Remote hosts (`rupu host`)

```sh
rupu host add prod --url https://cp.example.com --token-stdin
rupu host add build-box --ssh build-box.local
rupu host add archive --bucket s3://my-bucket --prefix rupu/host-1
rupu host list
rupu host remove host_01J...
```

`rupu host` registers additional `rupu-cp` instances the local CLI/UI can reach,
alongside the always-present local instance. Three transports, mutually exclusive per
host: `--url` (a remote `rupu cp serve` reached over HTTP, with an optional bearer
token), `--ssh` (a `user@host` destination or `~/.ssh/config` alias, with optional
`--port` / `--identity`), and `--bucket` (an object-store dead-drop — `s3://`, `gs://`,
or `file://` — with an optional `--prefix`; credentials come from the environment /
cloud credential chain and are never stored by rupu).

### Dial-home tunnel nodes (`rupu node`)

```sh
rupu node enroll build-box-01 --cp-url wss://cp.example.com
# prints a one-time token + a `rupu node --cp-url ... --token-stdin` command
# to run ON the remote box

rupu node pull --bucket s3://my-bucket --prefix rupu/host-1
rupu node pull --bucket s3://my-bucket --once
```

`rupu node enroll` (run on the CP machine) registers a new tunnel node and prints a
copy-paste command for the remote box — the enrollment token is shown once and is never
persisted to disk. Running bare `rupu node --cp-url wss://... --token-stdin` on that box
opens a WebSocket dial-home tunnel to the CP's `/api/node/connect` endpoint so the node
can be dispatched work without inbound connectivity. `rupu node pull` is the
bucket-transport counterpart: it polls an object-store dead-drop, atomically claims
queued jobs, runs them locally, and writes results back — `--once` drains
currently-available jobs and exits instead of looping forever (`--interval` controls the
loop-mode poll cadence, default 15s).

### Updating the binary (`rupu update`)

```sh
rupu update --check              # report only, install nothing
rupu update                      # install the latest release for the configured channel
rupu update --channel beta       # override the channel for this run
rupu update --force              # reinstall even if already up to date, or downgrade
rupu update --rollback           # restore the previously-installed binary from backup
```

`rupu update` downloads and installs the latest release for the channel configured at
`[update].channel` (`stable` by default; see [configuration.md](configuration.md#update)),
verifying a sha256 checksum before an atomic in-place binary swap with a backup for
`--rollback`. `[update].check` (default `true`) controls whether ordinary commands print
a passive "update available" notice. The notice goes to stderr, is read from a local
cache (refreshed in the background at most once a day, never blocking the command), and
is printed only when stderr is a terminal and no `--format` other than `table` is given (never by
`rupu update` itself). Setting `RUPU_NO_UPDATE_CHECK` to anything other than empty, `0`
or `false` turns it off for that process, as `[update].check = false` does (so
`RUPU_NO_UPDATE_CHECK=0` leaves it on).

---

## Practical safety rules

- treat checked-in agents like code
- keep reviewer agents read-only
- keep implementers narrow and scoped
- use `ask` mode when editing locally
- add approval gates before risky side effects
- prefer one phase per PR for larger efforts

---

## A good adoption path for a team

1. check in a few narrow project agents
2. use them manually with `rupu run`
3. promote repeated multi-step work into workflows
4. add issue-target workflows
5. add panel review and approval gates
6. attach the repo and add autoflows only after manual workflows are solid
7. add cron or webhook wakeups only after the autonomous loop is stable

That path keeps the system observable and avoids automating a weak process.
