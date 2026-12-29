# Developing Kodama in a Kide folder

`branch.py` gives a source tree in a [Kide](https://github.com/k0sti/kide)
folder what Kide leaves to applications: branches, a three-way merge of code
and a one-way git mirror. It needs Python 3 and git, and keeps no state besides
ordinary files, so Kide carries everything between devices.

```sh
kide init ~/kodama-kide
python3 kide/branch.py ~/kodama-kide start ~/src/kodama   # main/ from the last commit
python3 kide/branch.py ~/kodama-kide new my-change        # work in branches/my-change/tree
python3 kide/branch.py ~/kodama-kide diff my-change
python3 kide/branch.py ~/kodama-kide merge my-change -m 'What it does' --by me
```

On a second device run `kide init` and `start` without a repository, exchange
the `device` lines as Kide's README says, and pull.

| Path | What |
|---|---|
| `main/` | The sources |
| `branches/NAME/tree/` | A full copy to build and change |
| `branches/NAME/base.tar` | What the branch started from, for the merge |
| `merged/*.json` | Who merged what, when and why |

**Conflicts.** `merge` changes nothing when `main` and the branch changed the
same lines. `update NAME` brings `main` into the branch and marks the
conflicts there; settle them and merge again. If a code file in `main` changed on two
devices while they were apart, Kide keeps both as `*.kide-conflict-*`.
`conflicts` lists them, and `new`, `update`, `merge` and `mirror` refuse until
someone has chosen. Work in branches makes this rare.

**Restore.** `kide log PATH` and `kide restore-tree ROOT --replace` bring an
earlier state back as a new change. `restore-tree` covers the whole folder,
branches included.

**Mirror.** `mirror BARE_REPO --push REMOTE` commits `main/` byte for byte,
without git's ignore rules or line-ending conversions, on top of what the bare
repository holds. It never fetches and never forces: if somebody pushed to the
remote, the push is refused and a person has to look. git holds no empty
folders. Build output, `.env` and `.env.*` are never mirrored.

**Limits.** Kide's guard refuses a scan that loses at least 10 files and more
than half of the folder. Ending several branches at once can trip it; check,
then run `kide confirm`. Merges are not signed: `--by` is only what was typed.

The test runs two Kide devices: `KIDE=/path/to/kide python3 tests/kide.py`.
