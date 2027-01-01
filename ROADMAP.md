# Gilamonster Agent — the 0.x version line

> Gilamonster is primarily a **UX surface that binds multiple newt-agents
> together in panes.** newt-agent is the airframe (chat, agentic coding,
> identity, tools); gila is the cockpit that seats many of them side by side,
> under one authority map, in front of one human.

This roadmap turns that sentence into a release line: **v0.3.1 → v0.3.12**, one
tagged version per ratchet milestone, all under the **`v0.3.x` cockpit line**
(so a twelve-step epic doesn't burn through twelve minors). The engineering
spine is the merged cockpit design
([docs/design/cockpit-tmux-multiplexer.md](docs/design/cockpit-tmux-multiplexer.md),
PR #37) — its phases 0–10 map to v0.3.1–v0.3.10 — and the line is capped by the
**pane-drive** capstone (v0.3.11–v0.3.12): the point where agents themselves
become first-class operators of the panes. The version numbers have since moved
on (see the renumbering note), and the next epic is
[v0.6.0](#next-release-v060).

> **Numbering note.** Milestone _N_ is `v0.3.N` (patch = milestone number).
> Milestones 1 & 2 shipped before this scheme and remain tagged **`v0.1.0`**
> (≡ v0.3.1) and **`v0.2.0`** (≡ v0.3.2) as historical facts; the live
> `v0.3.N` tag series runs from `v0.3.3` (Layout) onward.

> **Renumbering note (2026-07-29).** The `0.4.x` line opens **early**, ahead
> of the pane-drive capstone: the newt airframe re-pin (0.7.5-line main,
> +1,150 commits — the `[patch.crates-io]` era ended, MSRV 1.88, the
> `Option`-shaped backend config, the partial-trajectory turn contract) plus
> the `gila chain` LangChain surface are a bigger platform step than any
> single cockpit milestone, and the manifest/tag drift (Cargo.toml pinned at
> 0.1.0 through v0.3.3) needed a clean break. Tags v0.1.0/v0.2.0/v0.3.3 stand
> as history; the **unshipped cockpit milestones (v0.3.4–v0.3.12 above)
> continue unchanged inside `0.4.x`** — read "v0.3.N" below as "the Nth
> milestone", now landing as 0.4.x patch/minor bumps.

## Next release: v0.6.0

Tracked in [epic #103](https://github.com/Gilamonster-Foundation/gilamonster-agent/issues/103)
and the [v0.6.0 milestone](https://github.com/Gilamonster-Foundation/gilamonster-agent/milestone/1).

gila becomes one place to work with agents and watch what they are doing. It
runs with the operator's own authority, hands work to confined newt helpers,
connects to other agents over Agent Mesh, draws its own monitoring displays and
can be spoken to.

| Milestone | Result | Issue | Depends on |
|---|---|---|---|
| **M0** | gila runs on newt 0.9.x and builds with Rust 1.98 | #104 | #101, #102 |
| **M1** | gila builds without agent-bridle confinement | #105 | M0, a newt change |
| **M2** | gila starts newt helper agents, each confined by its own agent-bridle | #106 | M0 |
| **M3** | The model gets `bash` on Windows, macOS and Linux, provided by Brush | #107 | M0 |
| **M4a** | gila shares its session and joins others, including from Android | #108 | M0, [newt-agent#3928](https://github.com/Gilamonster-Foundation/newt-agent/pull/3928) |
| **M4b** | One gila docks sessions from several agents | #109 | M4a |
| **M5a** | A btop-style Monty screen, defined by a display file | #110 | M0 |
| **M5b** | The model writes displays in Python, run by [Pydantic's Monty](https://github.com/pydantic/monty) | #111 | M5a, M3 packaging |
| **M5c** | Working displays are cached, and the agent fits them to the situation | #112 | M5b |
| **M6** | Push-to-talk and spoken replies, processed locally | #113 | M0, [agent-voice#10](https://github.com/Gilamonster-Foundation/agent-voice/pull/10) for push-to-talk |

These milestones are parts of one release, so they share the v0.6.0 tag.

**Status on 2027-01-01.** The code for every milestone is written, and the
[changelog](CHANGELOG.md) lists it. Left before the release:

- a newt release with [newt-agent#4021](https://github.com/Gilamonster-Foundation/newt-agent/pull/4021),
  [newt-agent#4022](https://github.com/Gilamonster-Foundation/newt-agent/pull/4022),
  [newt-agent#4023](https://github.com/Gilamonster-Foundation/newt-agent/pull/4023)
  and [newt-agent#4026](https://github.com/Gilamonster-Foundation/newt-agent/pull/4026),
  which v0.9.1 lacks (M0)
- a check of the release packages, which are built only for a tag (M3, M5b)
- a session with a physical phone (M4a)
- speech with a real microphone and speaker on each platform (M6). `gila code`
  has no dictation key until
  [newt-agent#3819](https://github.com/Gilamonster-Foundation/newt-agent/pull/3819)
- the recorded demo in the epic

Decisions for this release:

- **agent-bridle belongs to the helpers.** It applies only inside the newt
  processes gila starts, never to gila itself.
- **Approved remote prompts drive gila directly**, with the operator's
  authority. The operator approves each peer and can revoke it.
- **Displays are scripts that can only read data and describe a screen.** gila
  draws them and caches the ones that work.

The unshipped cockpit milestones below stay on the roadmap and are not part of
v0.6.0, except that M4b delivers the remote-peer view planned in #35.

## Ambient product contract (2026-08-13, OCAP removed 2026-11-04)

Gila has a deliberate trust-posture split from its airframe: every `gila`
surface runs under the operator's own ambient authority with native host
command execution. Newt remains the confined airframe. The 2026-08-13 line kept
`--ocap` as an opt-in rollback; v0.4.0 removes it, the bundled `newt-net-guard`,
and the direct agent-bridle dependency. The decision record is
[`docs/decisions/ambient_native_shell_default.md`](docs/decisions/ambient_native_shell_default.md).

This is a cross-cutting launch contract, not a renumbering of the cockpit
milestones below. Observer panes (follow, hotseat, companion) stay read-only as
a product posture — a zero tool budget — not as confinement.

## Baseline: newt-agent 0.8.0

The line drives off the **newt-agent 0.8.0** airframe — the release carrying
the multi-conversation system (`/start` / `/resume` / `/end`, `live_owners`
claims) and the #1030 "Plans within Plans" roadmap tree
(`Roadmap→Phase→Plan→Task`, objective evaluators, headless `TreeDriver` /
`/roadmap drive`). Gila consumes newt over pinned git revs (four crates
lockstep: `newt-tui` / `newt-core` / `newt-identity` / `newt-mcp-client`);
"0.8.0" here means *that rev line*, adopted deliberately by the ambient-first
launch change and still bumped only through reviewed lockstep revisions.

Upstream seam PRs (small, FleetView-4a/4b-style) run as a parallel track in
newt-agent and gate only the milestones that name them:
`TurnDriver::with_tools` (gates v0.3.6), turn delta channel (upgrade whenever
it lands), channel `PermissionGate` (gates the modal half of v0.3.8),
non-blocking cancel (deletes the reaper workaround whenever it lands).

## The version line

| Version | Milestone | Design phase | Depends on / closes |
|---|---|---|---|
| **v0.3.1** _(tagged v0.1.0)_ | **Keys & doctrine.** Cockpit ADR split from the design doc + `keys.rs` (pure prefix-table dispatcher, key-string parser, crossterm variance matrix). Versioning discipline starts here: tag + `Cargo.toml` bump + CHANGELOG on every milestone merge. | 0 + 1 | extends #11 |
| **v0.3.2** _(tagged v0.2.0)_ | **Kill the leak.** Dispatcher wired into the existing cowork loop before `encode_key`; `Ctrl+B` no longer writes `0x02` into the user's shell. | 2 | part of #10 |
| **v0.3.3** | **Layout.** `layout.rs` arena tree, split/resize/zoom algorithms, presets; proptest invariant suite. | 3 | — |
| **v0.3.4** | **Cockpit + authority — first light.** `run_cockpit` with tabs; N concurrent companion chat panes (one `TurnDriver` per tab — *this is the first release that binds multiple newt-agents into panes*); ambient shell pane with the observe-only guarantee proven three ways; `authority.rs` lands in the same PR as the first driver; follow-me. `gila cowork` becomes a preset alias. | 4 | closes #10; extends #11, #24 |
| **v0.3.5** | **MCP actor.** Per-tab `mcp_actor` + `McpProxy`, honestly reporting "tools: pending upstream" over `NoMcp`. | 5 | extends #20 |
| **v0.3.6** | **Workbench panes on newt 0.8.x.** `PaneKind::Workbench`: grant-display modal, `workspace_caveats()`, default-deny rendering; ambient expansion is limited to this typed pane kind. | 6 | upstream `with_tools`; extends #11, #20 |
| **v0.3.7** | **Jupyter + browser.** `jupyter.rs` venv/port/runtime-file management + status pane; `browser.rs` open chokepoint with `token=` pre-scrub. | 7 | — |
| **v0.3.8** | **Copy/scroll + escalation.** Copy mode, vt100 scrollback, OSC 52 yank with paste-buffer fallback; permission-escalation modal (grants meet the pane ceiling, expire per request). | 8 | upstream `PermissionGate` (modal half splits out if it lags) |
| **v0.3.9** | **Save & resume.** `Ctrl+B d` confirm + session serde; `--resume` via `with_transcript`; fresh PTYs; honest modal copy. | 9 | — |
| **v0.3.10** | **Fleet tab.** `Tab::Fleet(FleetModel)`; `gila matrix` aliases `cockpit --layout fleet`. The parallel FleetView track (#31–#36) converges here. | 10 | closes #21 |
| **v0.3.11** | **pane-drive tool-set.** The agent-facing pane API, exposed as cockpit MCP tools: `pane_open` / `pane_read_screen` / `pane_write` / `pane_wait_for` / `pane_status` / `pane_rename` / `pane_close`. Every hand-maintained guard in newt's `tmux-drive` skill becomes a structural guarantee: handles are returned at creation (never "active pane" lookup), self-targeting and ambient-shell writes are unrepresentable, `wait_for` replaces sleep-and-capture polling, panes open unfocused. The tmux-drive gotcha list ships as the adversarial regression suite. | capstone | builds on v0.3.4–v0.3.6 |
| **v0.3.12** | **pane-drive skill + capstone.** Bundled `pane-drive` skill (derived from tmux-drive; the "one rule that will bite you" section shrinks to *"the API won't let you"*). Multi-newt orchestration demo: a roadmap-driving newt (`/roadmap drive`, TreeDriver) dispatches Blocked nodes to worker newts seated in cockpit panes via pane-drive. The story this line was built to tell, working end to end. | capstone | v0.3.11 |

## The capstone story (why the line ends where it does)

`tmux-drive` (newt's bundled skill) taught an agent to operate TTY programs
through real tmux — and every one of its hard-won rules is a *convention* the
agent must remember: never target your own pane, guard empty `-t`, sleep
before capture, don't steal focus. The cockpit's whole thesis is converting
those conventions into *structure*: the authority lattice decides which panes
accept agent writes, the non-`Clone` `PtyWriter` makes observe-only a type-level
fact, and the pane API can't express the mistakes the skill warns about.

v0.3.11 builds that API; v0.3.12 teaches agents to use it and closes the loop —
multiple newt-agents, bound together in panes, one of them driving the roadmap
tree that scheduled the others. Gilamonster's diff against tmux-drive *is* the
evidence for the authority-first design.

## Working agreements

- One milestone = one version = a short stack of one-issue/one-PR ratchets;
  tag `v0.3.N` when milestone _N_'s last PR merges. A fix between milestones
  folds into the next milestone's release (the patch slots are the milestones);
  a true can't-wait hotfix takes the next patch number and the pending
  milestones shift up by one.
- Branch lifetime hours-to-days; merge-on-green; delete after merge.
- Pure-function core, thin raw loop; 80% coverage floor; zero warnings.
- This file states *what and why*; the design doc owns *how*. When they
  disagree, fix one of them in the same PR that exposed the disagreement.

---

<!-- markdownlint-disable-next-line MD013 -->
Model: OpenAI GPT-5 | Harness: Codex | Operator: Shawn Hartsock | Time: 19:34 EDT | Date: 2026-08-13
