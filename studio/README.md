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

**Trust boundary.** Commands have the user's access. They start on the
`kodama-jobs` branch in `~/kota/repositories/kodama-jobs`. The branch is checked
before dispatch, and shell commands can leave it. Local Kota operations use the
enrolled device. A command could alter private logs or policy. Never use this for
untrusted work. The optional permissions file beside the registered agent can block
groups. Ask rules and unsupported restrictions fail closed.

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
the current three-line state. A new worker sees only that state. A job stops after
10 model calls or 12 tool calls. The service reserves at most $0.015 per job,
tracks the existing $1 lifetime limit alongside Kota's allowance and charges
unknown outcomes conservatively. Never delete or reset the ledger to retry a job.
