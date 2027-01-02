# Studio device

This Linux user service answers one existing, personally funded Kota registration named
`kodama`. It connects as the enrolled Studio device. Kota allows one device socket per
owner. Other registrations and unmanaged turns are refused without a model call.
Leave the old global companion stopped. Do not clear any of its accounting records.

A person in the web client can authorize work. The host checks the active turn ID,
text and author against the private Kota event on every job. Missing proof and agent
messages take the text-only path, with no tool interpreter, state or previous turns.
For the first binding, use the authorized chat's full-ID message. Kota also allows
its owner. After binding, use `agent:kodama` or `agent:<full ID>` with
`send_message` and `wait=true`.

## Owner jobs

Kota agent chat requests start in the Kota source. `list_repos` discovers Git
repositories in `~/work` and `~/kota/repositories`. `open_repo` creates a
`kodama-jobs` worktree from the local HEAD on first use and reuses it, preserving
uncommitted edits. Check its base before starting unrelated work. The original
Kodama checkout stays at `~/kota/repositories/kodama-jobs`. Other checkouts live
in the device's private `worktrees/` folder. Search tracked files with `search`
and read line ranges with `read_file`. Both use paths relative to the selected
checkout. The owner can ask for a handoff to a named agent.

**Trust boundary.** Shell commands have the user's access. Direct file edits
check the branch and resolved path. The host checks for common release, server
settings and main push commands. These checks cannot confine an arbitrary
shell command or script. Never use this for untrusted jobs. Local Kota operations
use the enrolled device. Ask rules and unsupported restrictions in the agent's
optional permissions file fail closed.

The owner sees compact command receipts. The model gets the command, exit code
and bounded output. Empty search misses are distinguished from errors.
At the step limit the broker keeps the goal, recent evidence, edits and next
step, including when a summary call is unaffordable. “Go on” reopens the saved
checkout. Agent messages cannot use this state.

## Install on an already provisioned Studio

Use the existing provider setup, device profile, shared budget and private
`~/.local/share/space.kota.stream/kodama/` directory. Keep its `jobs.db` across
upgrades. Its `config.json` holds the registered space ID in `space`, the owner's
public identity in `owner` and the alert chat ID in `clarity`. No keys belong
in that file. Missing records require reconciliation before starting.

From the repository root, build and test in a low priority slot.

```sh
export CARGO_TARGET_DIR="$PWD/target" CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=2
nice -n 15 cargo build --locked --manifest-path studio/Cargo.toml
python3 -B studio/test_agent.py
studio/install
```

Check with `systemctl --user status kodama.service kodama-watch.timer`.
The timer checks the current process's websocket pong and runs a free local Echo
probe every three minutes. It reports a persistent failure once per outage.
To stop, use `systemctl --user disable --now kodama-watch.timer kodama.service`.

The database records action inputs, outcomes, per-job charges in microUSD and
the current state of fewer than ten lines. A new worker sees only that state. A job stops after
10 model calls or 12 tool calls. The service reserves at most $0.015 per job,
tracks the existing $1 lifetime limit alongside Kota's allowance and charges
unknown outcomes conservatively. Never delete or reset the ledger to retry a job.

## Context and saved points

Studio adds `update.kodama.v=1` to existing Kota plan and tool events. Read
`agent_stream` by cursor. Group updates by turn and step. Each piece carries a
masked body, status, context visibility, session and estimated token count
(one per four UTF-8 bytes). Model calls show activity and elapsed time.
A missing local event projection or one at 7 MiB pauses additional display
events to leave room for chat in Kota's 8 MiB projection. The local ledger
retains checkpoints. Pre-upgrade turns have no saved points.

Only owner messages and replies carry usable points. Send `/branch POINT`
to continue from a point or `/rewind POINT` for an ancestor of the active
session. Both preserve the original session. `/switch SESSION` reopens a
saved session. Navigation itself makes no model call. The next input reuses
the selected context and adds the new message. Nothing replays tool calls.
Rights are rechecked every turn. Sessions share the same worktrees, external
effects and spending limit. Rewind reports recorded writes, messages and
commands, plus observed Git changes. Shell effects outside the checkout
and changes to already dirty files may require manual verification.
