# Developing Kodama over Kide

Independent agents, each with a key and a [Kide](https://github.com/k0sti/kide) share of its own, propose
snapshots of the sources. An integrator merges them, runs the checks and moves `main`. git gets a mirror.
[DESIGN.md](DESIGN.md) tells why it is so. `integrate.py` needs Python 3, `git`, `bwrap` and a `kide` with
snapshots (folder format 9); `KIDE` names the program if it isn't on the path.

## An agent

```sh
integrate.py share ~/alice                      # once: a share that leaves build output alone
integrate.py work MAIN ~/alice --by "$BOSS" --signer "$SIGNER" -m 'What it does' 'The task'
```

`work` checks out the newest `main`, lets Kodama do the task there and proposes the result. The agent runs in
a sandbox with that folder, the network and the model provider's key (`--max-usd`, 0.25 at first). It sees no
other key, share or home folder, and `SIGNER` signs outside, after it has finished. It could still send the
provider's key somewhere, so use one with a low limit. If it fails, its folder stays and the message says where.

Refused? Give the reason as the next task. `work` goes on from the waiting proposal, brings in the newest
`main` and tells the agent which conflicts to settle. `--anew` drops the proposal and begins again.

Anything else that can use `kide` may take part too: `fetch` main, `checkout`, change, `snapshot --name
proposed --parent MAIN_ID`. After a conflict, `merge` into an empty folder and give both as `--parent`. There
is one waiting proposal at a time, so `drop` one that is given up. Always name the integrator's key with
`--by`: anybody can label a snapshot `main`.

## On studio

`dev` knows where everything is: `~/kodama-kide`, with the programs in `bin/`, `main`, the integrator's private
share, `agents/NAME`, `work/NAME` and the bare git repository. The two keys are in
`~/.config/kodama/secrets`: one signs for all of Kodama's agents, the other only `main`.

```sh
dev work NAME [-m MESSAGE] TASK     # a Kodama agent does it and proposes the result
dev take NAME                       # or: the newest main in work/NAME, to change it yourself
dev propose NAME MESSAGE            #     and propose that folder
dev diff NAME                       # what NAME proposes
dev accept NAME                     # check it, take it into main and push the mirror to GitHub
```

Don't push to `main` on GitHub: the mirror stops if anything else is there. `bin/` holds copies, so that a
change to the integrator counts only once a person or their agent has read it and copied it there.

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
Passing checks are not a review: a proposal can change the tests too. So `accept` also shows what changed in
`main`. Look it over: a file that an agent emptied by mistake is no conflict.

`mirror` makes one commit for each state of `main`, on top of the commit that `main` began from. It never
fetches and never forces, and stops if somebody else has written there. git holds no empty folders.

An earlier state is one `kide checkout ID FOLDER` away; proposed again, it undoes what came after.

The test plays two agents and an integrator: `KIDE=/path/to/kide python3 tests/kide.py`.

## Two people in one space

```sh
kide/shared-space/run KIDE_CHECKOUT
```

This demo has two people, each with a computer, a personal Space and a Kodama agent, and a group Space that
they share. The agents are real Kodama sessions with a scripted model, so it costs nothing. The computers are
folders here that meet over authenticated sockets. It shows and checks that:

- only members connect, and a personal draft stays private until it is published;
- both agents work apart, and their edits are merged and signed with the names of the person and the agent;
- a conflict keeps both versions until an agent settles it: side by side in prose, as a copy beside code;
- viewers, editors and agents keep to their rights, and a removed member's work waits for an admin;
- where signatures are optional, a stranger may write without a name, and others may still sign.
