# Archived plan: launcher parity and multi-agent terminal UI

Session objective (from operator): make the GitHub `gilamonster-agent` binary a
superset of BOTH (a) the pyenv-shim `gila` launcher AND (b) the planned RICH /
multi-pane multi-chat TUI for multiple simultaneous newt-agents.

This note preserves planning from 2026-08-12. Its checklists describe that session; current implementation status was not reassessed for this archive.

## Ground truth gathered

### Pyenv `gila` (from `gila --help`, operator-pasted)
Project-scoped launcher over a flat, git-ignored worktree-per-branch layout.

| Group       | Commands                                                        |
|-------------|------------------------------------------------------------------|
| Launch      | `gila`/`open`, `d`/`e`/`n`/`z`, `-w`, `recall`, `branch`, `issue N` |
| Nav         | `list`, `where`                                                  |
| Lifecycle   | `close`/`rm`, `purge`                                            |
| Maintenance | `check`, `clean`, `setup-claude`, `setup-settings`, `self-update` |
| Meta        | `version`, `help`                                                |

Key overlap: pyenv-`gila` spawns `newt` in worktree panes; gilamonster-agent's
cowork/FleetView/pane-drive are "spawn/watch N agent panes". Both converge on
one primitive: **Pane = (worktree, shell, label, scrollback)**.

### Open issues (operator-pasted `gh issue list`)
#62 Multi Tab Display; #54 v0.3.4 cockpit+authority first light; #39 pane-drive
capstone (v0.11/v0.12); #36–#31 FleetView Ph.3–6; #24 EnhancedRichTUI;
#23 treemd eval; #22 RICH model picker; #21 multi-pane workflow dashboard;
#20 newt-superset gap; #11 hotseat cockpit epic; #10 cowork PTY pane;
#6 scrybe surface; #2 text-mode dispatch + model probing.

## Development plan (phases)

- [ ] **Phase A — foundation**
  - [ ] A1 `gila-compat` module: implement launcher surface (`open`/`list`/`where`/
        `close`/`check`/`purge`/`version` + agent-letter shortcuts `d/e/n/z` + `-w`,
        `recall`, `branch`, `issue N`) on a git-worktree backend
  - [ ] A2 define the shared `Pane` primitive (worktree, shell, label, scrollback)
        — the spine for both launcher and cockpit
  - [ ] A3 close the newt-superset gap (#20): forward all inherited newt
        subcommands + global options
- [ ] **Phase B — cockpit core**
  - [ ] B1 v0.3.4 cockpit first light (#54): N companion chat panes, one
        TurnDriver per tab, reusing the Phase-A `Pane`
  - [ ] B2 multi-tab display (#62): tab strip across cockpit/authority/fleet
- [ ] **Phase C — authority + rich rendering**
  - [ ] C1 v0.3.5–3.6 authority panes: venv/pane capabilities + in-TUI pane editor
  - [ ] C2 v0.3.8 EnhancedRichTUI (#24, treemd eval #23); RICH model picker (#22)
        lands first as the thin edge
- [ ] **Phase D — crew visibility + capstone**
  - [ ] D1 v0.3.7 cowork N panes + crew-event seam (#31–33 upstream)
  - [ ] D2 FleetView Ph.4c–6 (#34–36) → v0.10.0 fleet tab; workflow dashboard #21
  - [ ] D3 pane-drive capstone v0.11–0.12 (#39): agent-facing pane API + bundled
        skill + multi-newt orchestration — the launcher becomes agent-scriptable

## Sequencing decision (RESOLVED 2026-08-12)
Operator picked **Option 1: launcher parity first** (Phase A before cockpit).
Driver: real-newt end-to-end worktree loops *now*, before the TUI exists —
and tmux-driven shells let us observe what a pane actually is (scrollback,
prompt state) before locking the `Pane` primitive into a rendered TUI.

## Testing method (operator directive)
Use the newt-agent **tmux-drive** skill to test as we build: shells already
live in tmux panes today; drive real `gila`/`newt` binaries end-to-end in
real worktrees. If tmux panes prove insufficient (scrollback/prompt state),
promote the surviving `win_tmux` split-pane TUI prototype as the test rig.

## Status
- 2026-08-12: plan authored; operator said GO on Option 1. Phase A starting:
  A1 pyenv-gila launcher parity (branch `feat/gila-compat-launcher`).

Model: GPT-6 | Harness: Codex | Operator: S Hartsock | Time: 08:02 EST | Date: 2026-11-13
