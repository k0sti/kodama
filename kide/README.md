# Developing Kodama over Kide

Independent agents, each with a key and a [Kide](https://github.com/k0sti/kide) share of its own, propose
snapshots of the sources. An integrator merges them, runs the checks and moves `main`. git gets a mirror.
[DESIGN.md](DESIGN.md) tells why it is so. `integrate.py` needs Python 3, `git`, `bwrap` and a `kide` with
snapshots (folder format 9); `KIDE` names the program if it isn't on the path.

## An agent

```sh
integrate.py share ~/alice                      # once: a share that leaves build output alone
kide -C ~/alice fetch MAIN                      # the newest main and its history
kide -C ~/alice checkout "$(kide -C ~/alice show @main --by "$BOSS" --json | jq -r .id)" ~/work
# change and check ~/work
kide -C ~/alice snapshot --tree ~/work -m 'What it does' --name proposed --parent MAIN_ID --signer "$SIGNER"
```

- Always name the integrator's key with `--by`. Anybody can label a snapshot `main`.
- If `main` changed the same places, `fetch` it, `merge` your proposal with it into an empty folder, settle
  what is marked and propose that, with both as `--parent`.
- To begin anew after a refusal, `drop` the old proposal first. There is one at a time.
- `SIGNER` is a command that signs for the agent. Keep the key itself out of the agent's reach.

## The integrator

```sh
integrate.py share MAIN; integrate.py share PRIVATE
integrate.py start MAIN GIT_REPO --signer "$SIGNER"                       # once
integrate.py accept MAIN PRIVATE ~/alice --from "$ALICE" --signer "$SIGNER"
integrate.py mirror MAIN BARE_REPO --key "$BOSS" --push REMOTE
```

`accept` takes the agent's newest `@proposed`. It refuses with exit code 3 and the reason if there are
conflicts or a check fails, and then `main` stays as it was. Checks run without network, keys, shares or a
home folder, on a copy, with the crates that this computer has: whoever brings a new one runs `cargo fetch`.
Passing checks are not a review: a proposal can change the tests too.

`mirror` makes one commit for each state of `main`, on top of the commit that `main` began from. It never
fetches and never forces, and stops if somebody else has written there. git holds no empty folders.

An earlier state is one `kide checkout ID FOLDER` away; proposed again, it undoes what came after.

The test plays two agents and an integrator: `KIDE=/path/to/kide python3 tests/kide.py`.
