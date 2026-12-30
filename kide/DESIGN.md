# Independent agents on Kodama's sources over Kide

Status: 2026-12-30. In use on studio, with Kide's snapshots still on its `dev` branch. One key signs for all
agents and the message names the agent; another key signs `main`.

**Goal.** Several Kodama agents, each with its own key, folder and computer or sandbox, develop Kodama
together over Kide shares. Kide holds the history. GitHub is only a mirror that nobody works in.

## Shares

| Share | Who writes | Who reads | Holds |
|---|---|---|---|
| `kodama` | The integrator | Every agent | Snapshots of `main`, the accepted sources. No working files |
| `kodama-NAME`, one per agent | That agent | The integrator, and other agents | Its working tree and its snapshots |

An agent can't change `main` or another agent's tree: Kide refuses the write, and no prompt is relied on.
Agents work offline and go on when they are connected again.

The integrator also has a private share, into which it fetches proposals. Only what is accepted goes on to
`kodama`, so refused work isn't kept there or sent to everyone. The first version runs on studio alone.

## Snapshot

What a commit is in git: an immutable record of a whole tree. Kide defines the format.

| Field | |
|---|---|
| `tree` | Sorted paths with kind, content and size, without history or times. Equal files give equal ids for everyone |
| `parents` | Snapshot ids: none for the first, two after a merge |
| `name` | An optional label, such as `main` |
| `time`, `message` | As told by the author. Order comes from `parents`, never from the time |
| `credits` | Who took part, with their roles |
| `signature` | By a key, through a command outside the agent's sandbox. Kide never reads the key |

Files, executable files, links and empty folders are kept. The id is the hash of the record.

`@main` is the newest snapshot labelled `main`. A label proves nothing by itself, as an agent can write it
too. So everyone who reads `main` also names the integrator's key, and only what that key signed counts.

Decided on 2026-12-30: one lasting AI key signs for all of Kodama's agents and the message names the agent. The integrator has a key of its own.

## How a change goes

1. An agent checks out the newest `main` and works there.
2. It runs the checks and makes a snapshot labelled `proposed` in its own share.
3. The integrator fetches it into its private share, verifies it, and merges three ways into an empty folder.
4. It runs the checks itself, in a copy of the merged folder and in a sandbox without the signing command or
   other shares: a proposal is code that somebody else wrote, and the checks may change files.
5. If they pass, it makes a snapshot of the untouched merged folder, labelled `main`, with the old `main` and
   the proposal as parents, only if `main` is still the one it began with. Otherwise `main` stays and the
   agent is told why. The agent merges `main` into its tree and proposes again.
6. The mirror writes one git commit for each new snapshot of `main`, with the snapshot id in the message.

Code is never merged silently by sync: with one writer to each share, conflict copies don't come up.

## Who builds what

| Kide: generic, for any project | Kodama: policy |
|---|---|
| The snapshot record, its signature and labels | Starting an agent with its key, share and sandbox |
| `snapshot`, `log`, `diff`, `checkout` and `merge` of snapshots | Which checks must pass, and who integrates |
| `gc` keeps snapshots and their files | Proposals, and telling agents the result |
| Write rights to each share, by Spaces | The git mirror |

## Done when

Two Kodama agents with different keys, in separate folders, each make a real change to Kodama at the same
time, one of them offline for a while. Both arrive in `main` through the integrator with passing checks. A
conflicting change and one with failing checks are refused and leave `main` as it was. An agent's attempt to
write to `main` fails, and a snapshot that it labels `main` itself is never taken for it.
An earlier snapshot can be restored, and the GitHub mirror shows each snapshot of `main` as a commit.

`tests/kide.py` shows all of this with a script in place of the agents. On 2026-12-30 two real Kodama agents
also did it on studio with trial keys: they fixed two flaws in the command line at the same time, and the one
who was late was refused, settled the conflict and was taken. Development moved there the same day.
