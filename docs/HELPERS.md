# Helper agents

In `gila code`, the model can hand a task to a helper: a separate `newt` agent
with its own copy of the repository and only the permissions the model lists.
gila itself runs with your full permissions. A helper doesn't.

## What you need

- **newt**, a release whose `newt headless --help` lists `--grants` and
  `--require-fence`. gila uses the one on your `PATH`, or the one `GILA_NEWT`
  names.
- **A Git repository** with at least one commit.
- **macOS, or Linux with Landlock.** newt can't confine the programs a helper
  runs on Windows yet, so there are no helpers there.

When one of these is missing, `gila code` says which and starts without helpers.

## What a helper can do

| | By default |
|---|---|
| Change files | Only in its own copy of the repository. The model can narrow this to some paths |
| Read files | Everything you can read |
| Run programs | Any, held to the same write limits. The model can list specific ones |
| Use the network | Not at all, apart from newt's own connection to your model. The model can name hosts |

On Linux, programs are kept off the network only if your kernel's Landlock
supports it. macOS always does it, but it can't limit a program to particular
hosts.

A helper uses your newt configuration and default model. It can't start helpers
of its own. Up to four run at once.

## Watch them

Run `gila matrix` in another terminal. It lists the helpers of every open
session, with their state and how long they have run. Enter shows what one
prints, and `x` stops it.

## What happens to its work

A helper starts from your last commit, so it doesn't see uncommitted changes.
When it ends, the model gets a diff and a patch file, and applies the patch with
`git apply` if you want it. Nothing else reaches your files.

Helpers stop when your session ends. Their files stay in
`~/.gila/helpers/session-*/` (or under `GILA_HOME`) until you delete them:

- `task.md` and `grants.json`: what the helper was told and allowed
- `output.log` and `events.jsonl`: what it did
- `tree/`: its copy of the repository
- `changes.patch`: its changes, once the model has asked for them

After deleting a session folder, run `git worktree prune` in the repository.

## Shepherd a whole plan

gila can also hand each step of a plan to a helper, called a member, and have a
second one review it:

1. `/flock shepherd on`
2. `/mode plan`, then describe the work.
3. Approve the plan.

Each member works in its own worktree, confined by newt, and newt runs each
step's checks. Accepted steps land on a new branch, not in your checkout. A plan
agreed in an ordinary chat isn't shepherded: gila does that work itself.

This needs a newt that has `newt member-check`. Without one, `gila code` says so
when it starts.

_Model: claude-opus-5-6 | Harness: Claude Code | Operator: Shawn Hartsock | Date: 2027-01-01_
