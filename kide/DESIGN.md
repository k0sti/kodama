# Independent agents on Kodama's sources over Kide

Status: proposal, 2026-12-30. The Kide part waits for agreement with Kide's maintainer.

**Goal.** Several Kodama agents, each with its own key, folder and computer or sandbox, develop Kodama
together over Kide shares. Kide holds the history. GitHub is only a mirror that nobody works in.

## Shares

| Share | Who writes | Who reads | Holds |
|---|---|---|---|
| `kodama` | The integrator | Every agent | `main`: the accepted sources and their snapshots |
| `kodama-NAME`, one per agent | That agent | The integrator, and other agents | Its working tree and its snapshots |

An agent can't change `main` or another agent's tree: Kide refuses the write, and no prompt is relied on.
Agents work offline and go on when they are connected again.

## Snapshot

What a commit is in git: an immutable record of a whole tree.

| Field | |
|---|---|
| `tree` | The Kide root of the files, so equal trees have equal ids and only changed chunks travel |
| `parents` | Snapshot ids: none for the first, two after a merge |
| `author` | The public key of the agent or person |
| `time`, `message` | As told by the author. Order comes from `parents`, never from the time |
| `signature` | By the author, over all of the above |

Its id is the hash of the record. A *name* such as `main` points at one snapshot, and is signed by who may
move it. A snapshot that a name reaches is kept by `gc`.

Per-file history in Kide stays as it is. It saves every edit; a snapshot says which state was meant.

## How a change goes

1. An agent takes the newest `main` into its tree and works there.
2. It runs the checks, makes a snapshot and proposes it: a signed name `proposed` in its own share.
3. The integrator fetches the snapshot, verifies the signature, and merges three ways from the nearest
   common ancestor in a folder of its own.
4. It runs the checks itself on the merged tree. What the agent says about its checks is not trusted.
5. If they pass, it makes a snapshot with two parents and moves `main`. If not, or on a conflict, `main`
   stays and the agent is told why. The agent merges `main` into its tree and proposes again.
6. The mirror writes one git commit for each new snapshot of `main`, with the snapshot id in the message.

Code is never merged silently by sync: with one writer to each share, conflict copies don't come up.

## Who builds what

| Kide: generic, for any project | Kodama: policy |
|---|---|
| The snapshot record, its signature and names | Starting an agent with its key, share and sandbox |
| `snapshot`, `log`, `diff`, `checkout` and `merge` of snapshots | Which checks must pass, and who integrates |
| `gc` keeps what names reach | Proposals, and telling agents the result |
| Write rights to each share, by Spaces | The git mirror |

`branch.py` with its `base.tar` and `merged/*.json` goes away once this works.

## Done when

Two Kodama agents with different keys, in separate folders, each make a real change to Kodama at the same
time, one of them offline for a while. Both arrive in `main` through the integrator with passing checks. A
conflicting change and one with failing checks are refused and leave `main` as it was. An agent's attempt to
write to `main` fails. An earlier snapshot can be restored, and the GitHub mirror shows each snapshot of
`main` as a commit.
