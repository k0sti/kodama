#!/usr/bin/env python3
"""Lets agents work on Kodama, and takes what they propose into its main, which lives in Kide snapshots.

    integrate.py share DIR                     make a share that leaves build output alone
    integrate.py start MAIN GIT_REPO           the first snapshot of main, from the repository's last commit
    integrate.py work MAIN AGENT --by KEY TASK   an agent does a task on the newest main, and it is proposed
    integrate.py accept MAIN PRIVATE AGENT --from KEY   merge an agent's newest @proposed, if the checks pass
    integrate.py mirror MAIN BARE_REPO [--push REMOTE]  one git commit for each new snapshot of main

`start` and `accept` need --signer COMMAND, which signs main. `work` needs the agent's --signer, and `work --by`
and `mirror --key` the public key of main's signer in hex. KIDE and KODAMA are the programs, if they aren't on
the path. See README.md and DESIGN.md beside this file.
One key may sign for several agents: the message names the agent, after its share's folder.
Exit codes: 0 done, 1 failed, 3 refused: the agent has to change something, 4 main moved meanwhile.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile

KIDE = os.environ.get("KIDE", "kide")
IGNORE = [".git", "target", "result", "result-*", ".direnv", ".env", ".env.*"]
CHECKS = ["cargo fmt --all -- --check", "cargo clippy --locked --all-targets -- -D warnings", "cargo test --locked"]
LONGEST = 1800  # seconds for each check and for each agent's turn
ASK = """You work on the sources in this folder, on your own: nobody can answer questions. There is no git here
and no package can be downloaded. When you finish, the folder is proposed as it is, and taken if these pass:
{checks}
Run them before you finish. Change only what the task needs.
{conflicts}
The task: {task}"""


class Failed(Exception):
    code = 1


class Refused(Failed):
    code = 3


class Moved(Failed):
    code = 4


def kide(share, *args, may=()):
    done = subprocess.run([KIDE, "-C", share, *args, "--json"], capture_output=True, text=True)
    if done.returncode and done.returncode not in may:
        why = f"kide {args[0]}: {(done.stderr or done.stdout).strip()}"
        raise Moved(why) if done.returncode == 4 else Failed(why)
    return done.returncode, json.loads(done.stdout) if done.stdout.strip() else None


def key_of(signer):
    return subprocess.run([*shlex.split(signer), "pubkey"], capture_output=True, text=True, check=True).stdout.strip()


def newest(share, label, key):
    """The newest snapshot with this label that this key signed. A label alone proves nothing."""
    return kide(share, "show", "@" + label, "--by", key)[1]


def share(args):
    if (args.dir / ".kide").exists():
        raise Failed(f"{args.dir} is a share already")
    subprocess.run([KIDE, "init", args.dir], check=True, stdout=subprocess.DEVNULL)
    with open(args.dir / ".kide" / "config", "a") as config:
        config.writelines(f"ignore = {name}\n" for name in IGNORE)
    print(args.dir)


def start(args):
    with tempfile.TemporaryDirectory() as tmp:
        tar = subprocess.run(["git", "-C", args.repo, "archive", "HEAD"], capture_output=True, check=True).stdout
        subprocess.run(["tar", "-x", "-C", tmp], input=tar, check=True)
        first = kide(args.main, "snapshot", "--tree", tmp, "-m", "The sources as they were in git", "--name", "main",
                     "--parent", "none", "--expect", "none", "--signer", args.signer, "--by", key_of(args.signer))[1]
    print(first["id"])


def sandbox(folder, *more):
    """The start of a command that runs what somebody else wrote. It sees that folder, the tools and the packages
    that are here already: no keys, no shares, no home folder and, without `more`, no network."""
    box = ["bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--cap-drop", "ALL", "--clearenv",
           "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--dir", "/home/check"]
    for at in ("/nix/store", "/run/current-system", "/usr", "/bin", "/lib", "/lib64"):
        if os.path.exists(at):
            box += ["--ro-bind", at, at]
    for part in ("registry", "git"):
        at = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / part
        if at.is_dir():
            box += ["--ro-bind", at, f"/home/check/.cargo/{part}"]
    tools = [os.path.dirname(os.path.realpath(at)) for at in map(shutil.which, ("cargo", "rustc", "cc", "git")) if at]
    path = ":".join(dict.fromkeys([*tools, "/run/current-system/sw/bin", "/usr/bin", "/bin"]))
    for name, value in (("PATH", path), ("HOME", "/home/check"), ("CARGO_NET_OFFLINE", "true")):
        box += ["--setenv", name, value]
    return ["nice", *box, *more, "--bind", folder, "/src", "--chdir", "/src", "--"]


def check(folder, command):
    try:
        done = subprocess.run([*sandbox(folder), "sh", "-c", command], stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=LONGEST)
    except subprocess.TimeoutExpired:
        raise Refused(f"`{command}` took longer than {LONGEST} s") from None
    if done.returncode:
        told = done.stdout.decode(errors="replace").splitlines()[-40:]
        raise Refused(f"`{command}` failed:\n" + "\n".join("  " + line for line in told))


def kodama(folder, max_usd):
    """Kodama in the sandbox. It reaches the network and the model provider's key, and nothing else of ours."""
    program = os.path.realpath(shutil.which(os.environ.get("KODAMA", "kodama")) or "kodama")
    key = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "kodama/secrets/together-api-key"
    more = ["--share-net", "--ro-bind", program, "/run/kodama", "--ro-bind", key, "/run/provider-key"]
    for at in ("/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf"):
        if os.path.exists(at):
            more += ["--ro-bind", os.path.realpath(at), at]
    return [*sandbox(folder, *more), "/run/kodama", "run", "--key-file", "/run/provider-key",
            "--max-usd", str(max_usd), "-"]


def work(args):
    own = key_of(args.signer)
    main = newest(args.main, "main", args.by)
    kide(args.agent, "fetch", args.main, main["id"])
    taken = {s["id"] for s in kide(args.agent, "snapshots", main["id"])[1]}
    waiting = [s for s in kide(args.agent, "snapshots")[1]
               if (s["name"], s["signer"]) == ("proposed", own) and s["id"] not in taken]
    if waiting and args.anew:
        kide(args.agent, "drop", *(s["id"] for s in waiting))
        waiting = []
    # Outside a `with`, so that what the agent did is still there if something fails.
    top = Path(tempfile.mkdtemp(prefix="kodama-work-"))
    tree, parents, conflicts = top / "tree", [main["id"]], ""
    try:
        if waiting:
            old = newest(args.agent, "proposed", own)["id"]
            if main["id"] in {s["id"] for s in kide(args.agent, "snapshots", old)[1]}:
                kide(args.agent, "checkout", old, tree)
                parents = [old]
            else:
                _, result = kide(args.agent, "merge", old, main["id"], tree, may=(3,))
                parents = [old, main["id"]]
                if result["conflicts"]:
                    conflicts = "\nOthers changed the same places meanwhile. Settle these so that both changes hold:\n"
                    conflicts += "".join(f"  {c['path']} ({c['kind']})\n" for c in result["conflicts"])
        else:
            kide(args.agent, "checkout", main["id"], tree)
        ask = ASK.format(checks="\n".join("  " + c for c in CHECKS), conflicts=conflicts, task=args.task)
        command = [*sandbox(tree), "sh", "-c", args.run_instead] if args.run_instead else kodama(tree, args.max_usd)
        done = subprocess.run(command, input=ask.encode(), stdout=sys.stderr, timeout=LONGEST)
        if done.returncode:
            raise Failed(f"the agent didn't finish; what it did is in {tree}")
        made = kide(args.agent, "snapshot", "--tree", tree, "-m", f"{args.message or args.task}\n\nAgent: {args.agent.resolve().name}", "--name", "proposed",
                    *(x for p in parents for x in ("--parent", p)), "--signer", args.signer)[1]
        if made["tree"] == main["tree"]:
            kide(args.agent, "drop", made["id"])
            raise Failed(f"the agent changed nothing; its folder is {tree}")
    except subprocess.TimeoutExpired:
        raise Failed(f"the agent took longer than {LONGEST} s; what it did is in {tree}") from None
    shutil.rmtree(top)
    print(made["id"])


def accept(args):
    own = key_of(args.signer)
    if own == args.sender:
        raise Failed("the agent and the integrator need different keys")
    main = newest(args.main, "main", own)
    proposal = newest(args.agent, "proposed", args.sender)
    if proposal["id"] in {s["id"] for s in kide(args.main, "snapshots", main["id"])[1]}:
        print("nothing new")
        return
    # Refused work stays in the private share.
    kide(args.private, "fetch", args.main, main["id"])
    kide(args.private, "fetch", args.agent, proposal["id"])
    with tempfile.TemporaryDirectory() as tmp:
        merged, copy = Path(tmp) / "merged", Path(tmp) / "copy"
        code, result = kide(args.private, "merge", main["id"], proposal["id"], merged, may=(3,))
        if not result["bases"]:
            raise Refused("the proposal doesn't come from main")
        if code == 3:
            told = "\n".join(f"  {c['path']} ({c['kind']})" for c in result["conflicts"])
            raise Refused(f"main changed the same places; merge {main['id'][:12]} into yours and settle:\n{told}")
        # A check may change files, so what is recorded is never what it ran in.
        shutil.copytree(merged, copy, symlinks=True)
        for command in args.check or CHECKS:
            check(copy, command)
        kide(args.main, "fetch", args.private, proposal["id"])
        taken = kide(args.main, "snapshot", "--tree", merged, "-m", proposal["message"], "--name", "main",
                     "--parent", main["id"], "--parent", proposal["id"], "--expect", main["id"],
                     "--by", own, "--signer", args.signer, "--credit", f"{args.sender}:author")[1]
    # What main got, which a merge can make differ from what was proposed. It is for a person to look over.
    subprocess.run([KIDE, "-C", args.main, "diff", main["id"], taken["id"]], stdout=sys.stderr, check=True)
    print(taken["id"])


def read(top):
    """Every file below `top`: {path: (git mode, content)}."""
    found = {}
    for at, folders, files in os.walk(top):
        links = [f for f in folders if os.path.islink(os.path.join(at, f))]
        for name in files + links:
            path = os.path.join(at, name)
            how = os.lstat(path).st_mode
            if stat.S_ISLNK(how):
                entry = "120000", os.fsencode(os.readlink(path))
            else:
                entry = "100755" if how & stat.S_IXUSR else "100644", Path(path).read_bytes()
            found[os.path.relpath(path, top)] = entry
    return found


def mirror(args):
    repo = args.repo.resolve()

    def git(*command, data=None, env=None):
        done = subprocess.run(["git", "--git-dir", repo, *command], input=data, capture_output=True,
                              env={**os.environ, **(env or {})})
        if done.returncode:
            raise Failed(f"git {command[0]}: {done.stderr.decode(errors='replace').strip()}")
        return done.stdout

    if git("rev-parse", "--is-bare-repository").strip() != b"true":
        raise Failed(f"{repo} is not a bare repository; only this command may write to it")
    ref = "refs/heads/" + args.branch
    known = {s["id"]: s for s in kide(args.main, "snapshots")[1]}
    # The states that main has had: always the first parent.
    line, at = [], newest(args.main, "main", args.key)
    while at:
        if (at["signer"], at["name"]) != (args.key, "main"):
            raise Failed(f"{at['id']} is not a main of this key")
        line.append(at)
        at = known[at["parents"][0]] if at["parents"] else None
    line.reverse()

    def tree_of(snapshot):
        with tempfile.TemporaryDirectory() as tmp:
            kide(args.main, "checkout", snapshot["id"], Path(tmp) / "tree")
            files = read(Path(tmp) / "tree")
            rows = b""
            for path, (mode, data) in files.items():
                blob = git("hash-object", "-w", "--no-filters", "--stdin", data=data).strip()
                rows += mode.encode() + b" " + blob + b"\t" + os.fsencode(path) + b"\0"
            index = {"GIT_INDEX_FILE": str(Path(tmp) / "index")}
            git("update-index", "-z", "--index-info", data=rows, env=index)
            return git("write-tree", env=index).decode().strip()

    tip = git("for-each-ref", "--format=%(objectname)", ref).decode().strip()
    todo = line
    if tip:
        said = git("log", "-1", "--format=%(trailers:key=Kide-Snapshot,valueonly)", tip).decode().split()
        ids = [s["id"] for s in line]
        if said and said[-1] in ids:
            todo = line[ids.index(said[-1]) + 1:]
        elif not said and git("rev-parse", tip + "^{tree}").decode().strip() == tree_of(line[0]):
            todo = line[1:]  # main began from this commit
        else:
            raise Failed("the mirror holds something that main didn't bring there; a person has to look")
    for snapshot in todo:
        message = re.sub(r"^(Kide-Snapshot:)", r" \1", snapshot["message"].strip() or "Change", flags=re.M | re.I)
        when = f"{snapshot['time']} +0000"
        who = {f"GIT_{x}_{k}": v for x in ("AUTHOR", "COMMITTER")
               for k, v in (("NAME", "Kide mirror"), ("EMAIL", "mirror@kide.invalid"), ("DATE", when))}
        commit = git("commit-tree", tree_of(snapshot), *(["-p", tip] if tip else []), env=who,
                     data=f"{message}\n\nKide-Snapshot: {snapshot['id']}\n".encode()).decode().strip()
        git("update-ref", ref, commit, tip or "0" * 40)
        tip = commit
        print(commit)
    if not todo:
        print("nothing new")
    if args.push:
        # Never forced: if somebody pushed there, a person has to look.
        git("push", "--porcelain", args.push, f"{ref}:{ref}")
        print("pushed")


def run():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    commands = parser.add_subparsers(required=True, dest="command")

    def command(what, *folders):
        made = commands.add_parser(what.__name__)
        made.set_defaults(run=what)
        for folder in folders:
            made.add_argument(folder, type=Path)
        return made

    command(share, "dir")
    command(start, "main", "repo").add_argument("--signer", required=True)
    working = command(work, "main", "agent")
    working.add_argument("task")
    working.add_argument("--by", required=True, metavar="KEY", help="who signs main, in hex")
    working.add_argument("--signer", required=True)
    working.add_argument("-m", "--message", help="what the proposal says that it does, instead of the task")
    working.add_argument("--anew", action="store_true", help="drop a waiting proposal instead of going on from it")
    working.add_argument("--max-usd", type=float, default=0.25)
    working.add_argument("--run", dest="run_instead", metavar="COMMAND", help="instead of Kodama, without network")
    taking = command(accept, "main", "private", "agent")
    taking.add_argument("--signer", required=True)
    taking.add_argument("--from", dest="sender", required=True, metavar="KEY", help="who signs the proposal, in hex")
    taking.add_argument("--check", action="append", help="instead of Kodama's own checks; can be there several times")
    showing = command(mirror, "main", "repo")
    showing.add_argument("--key", required=True)
    showing.add_argument("--branch", default="main")
    showing.add_argument("--push")
    args = parser.parse_args()
    try:
        args.run(args)
    except (Failed, subprocess.CalledProcessError, OSError) as why:
        print(f"{args.command}: {why}", file=sys.stderr)
        sys.exit(getattr(why, "code", 1))


if __name__ == "__main__":
    run()
