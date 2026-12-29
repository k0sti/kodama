#!/usr/bin/env python3
"""Branches, merges and a one-way git mirror for sources that live in a Kide folder.

    branch.py ROOT start [GIT_REPO]        make the folder, with the repository's last commit in main/
    branch.py ROOT new NAME                copy main/ to branches/NAME/tree
    branch.py ROOT diff NAME               what the branch changes
    branch.py ROOT update NAME             bring main into the branch; conflicts are marked there
    branch.py ROOT merge NAME -m TEXT --by WHO   bring the branch into main
    branch.py ROOT drop NAME               remove a branch without merging it
    branch.py ROOT conflicts               files Kide kept side by side
    branch.py ROOT mirror BARE_REPO [--branch main] [--push REMOTE]

Everything is ordinary files, so Kide carries branches and merges between
devices, also while they are offline. See README.md beside this file.
"""
import argparse
from datetime import datetime, timezone
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile

# Never part of the source: neither branched, merged nor mirrored. `start`
# tells Kide to leave the same names alone.
SKIP = {".git", ".kide", "target", "result", ".direnv", ".env", ".branch-part"}
COPY = re.compile(r"\.kide-conflict-[0-9a-f]{12}(\.[^/]*)?$")
MARK = re.compile(rb"^(<{7} |={7}$|>{7} )", re.M)


class Refused(Exception):
    pass


def skipped(name):
    return name in SKIP or name.startswith((".env.", "result-"))


def read(top):
    """Every file below `top`: {path: (git mode, content)}."""
    found = {}

    def walk(at, prefix):
        for entry in sorted(os.scandir(at), key=lambda e: e.name):
            if skipped(entry.name):
                continue
            path = prefix + entry.name
            if entry.is_symlink():
                found[path] = ("120000", os.readlink(entry.path).encode())
            elif entry.is_dir():
                walk(entry.path, path + "/")
            elif entry.is_file():
                with open(entry.path, "rb") as f:
                    run = os.fstat(f.fileno()).st_mode & stat.S_IXUSR
                    found[path] = ("100755" if run else "100644", f.read())
            else:
                raise Refused(f"{path} is neither a file nor a link")

    if top.is_symlink() or not top.is_dir():
        raise Refused(f"there is no folder {top}")
    walk(top, "")
    return found


def one(top, path):
    """One file as `read` gives it, or None."""
    at = top / path
    if at.is_symlink():
        return "120000", os.readlink(at).encode()
    if not at.is_file():
        return None
    return "100755" if at.stat().st_mode & stat.S_IXUSR else "100644", at.read_bytes()


def inside(top, path):
    """`path` below `top`, unless a folder on the way is a link elsewhere."""
    at = top
    for part in path.split("/")[:-1]:
        at = at / part
        if at.is_symlink():
            raise Refused(f"{at} is a link")
    return top / path


def write(root, top, now, want):
    """Turn the files `now` of `top` into `want`. A file that changed
    meanwhile stops this; what is done stays, and doing it again goes on."""
    changed = [p for p in sorted(set(now) | set(want)) if now.get(p) != want.get(p)]
    for path in changed:
        if one(top, path) != now.get(path):
            raise Refused(f"{top.name}/{path} changed meanwhile; run this again")
    for path in changed:
        if path not in want:
            at = inside(top, path)
            at.unlink()
            for folder in at.parents:
                if folder == top or any(folder.iterdir()):
                    break
                folder.rmdir()
    part = root / ".branch-part"
    for path in changed:
        if path in want:
            mode, data = want[path]
            at = inside(top, path)
            at.parent.mkdir(parents=True, exist_ok=True)
            part.unlink(missing_ok=True)
            if mode == "120000":
                part.symlink_to(os.fsdecode(data))
            else:
                part.write_bytes(data)
                part.chmod(0o755 if mode == "100755" else 0o644)
            if one(top, path) != now.get(path):
                part.unlink()
                raise Refused(f"{top.name}/{path} changed meanwhile; run this again")
            part.replace(at)
    return changed


def text(entry):
    return entry[0] != "120000" and b"\0" not in entry[1]


def three_way(base, ours, theirs, names):
    """`theirs` brought into `ours`: the files, and those in conflict. A text
    in conflict carries marks; anything else stays as in `ours`."""
    out, conflicts = {}, []
    for path in sorted(set(base) | set(ours) | set(theirs)):
        b, o, t = base.get(path), ours.get(path), theirs.get(path)
        if o == t or t == b:
            result = o
        elif o == b:
            result = t
        elif o and t and text(o) and text(t) and (b is None or text(b)):
            data, bad = merge_text(b[1] if b else b"", o[1], t[1], names)
            # The one that changed the mode decides it.
            mode = t[0] if b and o[0] == b[0] else o[0]
            result = mode, data
            if bad or (not b and o[0] != t[0]):
                conflicts.append(path)
        else:
            result = o
            conflicts.append(path)
        if result:
            out[path] = result
    # A file on one side and a folder of that name on the other.
    for path in list(out):
        above = path
        while "/" in above:
            above = above.rsplit("/", 1)[0]
            if above in out:
                raise Refused(f"{above} is a file on one side and a folder on the other; rename one")
    return out, conflicts


def merge_text(base, ours, theirs, names):
    with tempfile.TemporaryDirectory() as tmp:
        files = []
        for name, data in zip(("ours", "base", "theirs"), (ours, base, theirs)):
            files.append(Path(tmp) / name)
            files[-1].write_bytes(data)
        labels = [x for name in (names[0], "before", names[1]) for x in ("-L", name)]
        done = subprocess.run(["git", "merge-file", "-p", *labels, *files], capture_output=True)
    if done.returncode < 0 or done.returncode > 127:
        raise Refused(f"git merge-file: {done.stderr.decode(errors='replace').strip()}")
    return done.stdout, done.returncode > 0


def pack(root, at, tree):
    """What the branch started from, as one file: a branch then holds no more
    files than main, and Kide's guard against lost folders lets one end."""
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for path, (mode, data) in sorted(tree.items()):
            entry = tarfile.TarInfo(path)
            entry.mode = 0o755 if mode == "100755" else 0o644
            if mode == "120000":
                entry.type, entry.linkname = tarfile.SYMTYPE, os.fsdecode(data)
                tar.addfile(entry)
            else:
                entry.size = len(data)
                tar.addfile(entry, io.BytesIO(data))
    part = root / ".branch-part"
    part.unlink(missing_ok=True)
    part.write_bytes(out.getvalue())
    part.replace(at / "base.tar")


def unpack(at):
    tree = {}
    with tarfile.open(at / "base.tar", mode="r:") as tar:
        for entry in tar:
            if entry.issym():
                tree[entry.name] = "120000", os.fsencode(entry.linkname)
            else:
                tree[entry.name] = "100755" if entry.mode & 0o100 else "100644", tar.extractfile(entry).read()
    return tree


def branch(root, name):
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]{0,63}", name):
        raise Refused("a branch name has small letters, digits and hyphens")
    return root / "branches" / name


def opened(root, name):
    at = branch(root, name)
    if not (at / "tree").is_dir() or not (at / "base.tar").is_file():
        raise Refused(f"there is no branch {name}")
    if list(at.glob("base.kide-conflict-*")):
        raise Refused(f"{name} was updated on two devices apart; keep one base.tar and delete the copy")
    return at


def settled(*trees):
    """Refuse files that Kide kept side by side: someone has to choose."""
    copies = [p for tree in trees for p in tree if COPY.search(p)]
    if copies:
        raise Refused("choose between these first, then delete the copy:\n  " + "\n  ".join(copies))


def start(root, args):
    if (root / "main").exists():
        raise Refused(f"{root / 'main'} is already there")
    (root / "main").mkdir(parents=True)
    if args.repo:
        data = subprocess.run(["git", "-C", args.repo, "ls-tree", "-rz", "HEAD"],
                              capture_output=True, check=True).stdout
        tree = {}
        for row in filter(None, data.split(b"\0")):
            head, path = row.split(b"\t", 1)
            mode, kind, blob = head.decode().split()
            path = os.fsdecode(path)
            if kind != "blob":
                raise Refused(f"{path} is a submodule")
            if any(map(skipped, path.split("/"))):
                raise Refused(f"{path} has a name that stays out of the sources")
            tree[path] = mode, subprocess.run(["git", "-C", args.repo, "cat-file", "blob", blob],
                                              capture_output=True, check=True).stdout
        write(root, root / "main", {}, tree)
    config = root / ".kide" / "config"
    if config.is_file():
        folders = ("main", "branches/*/tree")
        lines = [".branch-part"] + [f"{f}/{n}" for f in folders
                                    for n in sorted(SKIP - {".branch-part"}) + [".env.*", "result-*"]]
        old = config.read_text()
        config.write_text(old.rstrip("\n") + "\n" + "".join(
            f"ignore = {line}\n" for line in lines if f"ignore = {line}\n" not in old))
    else:
        print("run `kide init` here, then `start` in a new folder, so that Kide leaves build output alone")
    print(f"{len(read(root / 'main'))} files in main")


def new(root, args):
    at = branch(root, args.name)
    if at.exists():
        raise Refused(f"there is already a branch {args.name}")
    main = read(root / "main")
    settled(main)
    (at / "tree").mkdir(parents=True)
    write(root, at / "tree", {}, main)
    pack(root, at, main)
    print(at / "tree")


def diff(root, args):
    at = opened(root, args.name)
    # Their contents only, without a repository or its settings.
    with tempfile.TemporaryDirectory() as tmp:
        for name, tree in (("before", unpack(at)), ("branch", read(at / "tree"))):
            (Path(tmp) / name).mkdir()
            write(Path(tmp), Path(tmp) / name, {}, tree)
        done = subprocess.run(["git", "diff", "--no-index", "--no-ext-diff", "--no-textconv",
                               "--no-color", "--no-prefix", "before", "branch"], cwd=tmp,
                              env={**os.environ, "GIT_CONFIG_GLOBAL": os.devnull})
    if done.returncode > 1:
        raise Refused("the difference could not be made")


def update(root, args):
    at = opened(root, args.name)
    base, tree, main = unpack(at), read(at / "tree"), read(root / "main")
    settled(tree, main)
    merged, conflicts = three_way(base, tree, main, (args.name, "main"))
    write(root, at / "tree", tree, merged)
    pack(root, at, main)
    for path in conflicts:
        print("conflict", path)
    if conflicts:
        raise Refused(f"settle these in {at / 'tree'}; a file without marks was kept as the branch had it")
    print("up to date with main")


def merge(root, args):
    at = opened(root, args.name)
    base, tree, main = unpack(at), read(at / "tree"), read(root / "main")
    settled(tree, main)
    marked = [p for p, e in tree.items() if text(e) and len(MARK.findall(e[1])) >= 3
              and e != main.get(p)]
    if marked:
        raise Refused("conflicts are still marked in:\n  " + "\n  ".join(marked))
    merged, conflicts = three_way(base, main, tree, ("main", args.name))
    if conflicts:
        raise Refused("main changed the same places; run `update` first:\n  " + "\n  ".join(conflicts))
    changed = write(root, root / "main", main, merged)
    # What a stopped merge had already brought in counts too.
    changed = sorted(set(changed) | {p for p in set(base) | set(tree) if base.get(p) != tree.get(p)})
    if changed:
        now = datetime.now(timezone.utc)
        record = root / "merged" / f"{now:%Y%m%dT%H%M%S.%fZ}-{args.name}.json"
        record.parent.mkdir(exist_ok=True)
        record.write_text(json.dumps({"branch": args.name, "message": args.message, "by": args.by,
                                      "at": now.isoformat(), "changed": changed}, indent=2) + "\n")
    shutil.rmtree(at)
    print(f"{len(changed)} files merged")


def drop(root, args):
    at = branch(root, args.name)
    if at.is_symlink() or not at.is_dir():
        raise Refused(f"there is no branch {args.name}")
    shutil.rmtree(at)


def conflicts(root, args):
    found = [p.relative_to(root) for top in ("main", "branches", "merged")
             for p in sorted((root / top).rglob("*.kide-conflict-*")) if COPY.search(p.name)]
    for path in found:
        print(path)
    if found:
        raise Refused(f"{len(found)} to settle")


def mirror(root, args):
    repo = Path(args.repo).resolve()

    def git(*command, data=None, env=None):
        done = subprocess.run(["git", "--git-dir", repo, *command], input=data, capture_output=True,
                              env={**os.environ, **(env or {})})
        if done.returncode:
            raise Refused(f"git {command[0]}: {done.stderr.decode(errors='replace').strip()}")
        return done.stdout

    if git("rev-parse", "--is-bare-repository").strip() != b"true":
        raise Refused(f"{repo} is not a bare repository; only this command may write to it")
    ref = "refs/heads/" + args.branch
    parent = git("for-each-ref", "--format=%(objectname)", ref).decode().strip()
    main = read(root / "main")
    settled(main)
    if not main:
        raise Refused("main is empty")
    with tempfile.TemporaryDirectory() as tmp:
        index = {"GIT_INDEX_FILE": str(Path(tmp) / "index")}
        rows = b""
        for path, (mode, data) in main.items():
            blob = git("hash-object", "-w", "--no-filters", "--stdin", data=data).strip()
            rows += mode.encode() + b" " + blob + b"\t" + os.fsencode(path) + b"\0"
        git("update-index", "-z", "--index-info", data=rows, env=index)
        tree = git("write-tree", env=index).decode().strip()
    if read(root / "main") != main:
        raise Refused("main changed meanwhile; run this again")
    if parent and git("rev-parse", parent + "^{tree}").decode().strip() == tree:
        print("nothing new")
    else:
        done = set(re.findall(r"^Kide-Merge: (\S+)$", git("log", "--format=%B", parent).decode(
            errors="replace") if parent else "", re.M))
        records = [p for p in sorted((root / "merged").glob("*.json"))
                   if p.name not in done and not COPY.search(p.name)]
        merges = [json.loads(p.read_text()) for p in records]
        title = merges[0]["message"].strip() if len(merges) == 1 else \
            f"Bring in {len(merges)} merges" if merges else "Bring in changes made in main"
        # A message can't pass for one of the lines that say what is done.
        body = "\n\n".join(f"{m['branch']}, by {m['by']}: {m['message'].strip()}" for m in merges)
        body = re.sub(r"^Kide-Merge:", " Kide-Merge:", body, flags=re.M)
        title = re.sub(r"^Kide-Merge:", " Kide-Merge:", title, flags=re.M)
        message = "\n\n".join(filter(None, [title, body, "\n".join(f"Kide-Merge: {p.name}" for p in records)]))
        who = {f"GIT_{x}_{k}": v for x in ("AUTHOR", "COMMITTER")
               for k, v in (("NAME", "Kide mirror"), ("EMAIL", "mirror@kide.invalid"))}
        commit = git("commit-tree", tree, *(["-p", parent] if parent else []),
                     data=message.encode(), env=who).decode().strip()
        git("update-ref", ref, commit, parent or "0" * 40)
        print(f"{commit} {len(main)} files")
    check(git, ref, main)
    if args.push:
        # Never forced: if somebody pushed there, a person has to look.
        git("push", "--porcelain", args.push, f"{ref}:{ref}")
        print("pushed")


def check(git, ref, main):
    """What git holds is exactly the files, byte for byte."""
    held = {}
    for row in filter(None, git("ls-tree", "-rz", ref).split(b"\0")):
        head, path = row.split(b"\t", 1)
        mode, _, blob = head.decode().split()
        held[os.fsdecode(path)] = mode, blob
    size = 40 if all(len(b) == 40 for _, b in held.values()) else 64
    kind = hashlib.sha1 if size == 40 else hashlib.sha256
    want = {p: (m, kind(b"blob %d\0" % len(d) + d).hexdigest()) for p, (m, d) in main.items()}
    if held != want:
        raise Refused("the mirror does not hold what main holds")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("root", type=Path)
    commands = parser.add_subparsers(required=True, dest="command")
    for run in (start, new, diff, update, merge, drop, conflicts, mirror):
        command = commands.add_parser(run.__name__)
        command.set_defaults(run=run)
        if run is start:
            command.add_argument("repo", nargs="?")
        elif run is mirror:
            command.add_argument("repo")
            command.add_argument("--branch", default="main")
            command.add_argument("--push")
        elif run is not conflicts:
            command.add_argument("name")
        if run is merge:
            command.add_argument("-m", "--message", required=True)
            command.add_argument("--by", required=True)
    args = parser.parse_args()
    try:
        args.run(args.root.resolve(), args)
    except Refused as why:
        sys.exit(f"{args.command}: {why}")


if __name__ == "__main__":
    main()
