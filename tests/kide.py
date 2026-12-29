"""Kodama's sources in a Kide folder on two devices: branches, conflicts,
merges, restore and the git mirror.

KIDE=/path/to/kide python3 tests/kide.py
"""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parents[1]
KIDE = os.environ["KIDE"]


def run(*args, fails=False, cwd=None):
    done = subprocess.run([str(a) for a in args], capture_output=True, text=True, cwd=cwd, timeout=60)
    assert (done.returncode != 0) == fails, (args, done.stdout, done.stderr)
    return done.stdout + done.stderr


class Device:
    def __init__(self, at):
        self.at, self.server = at, None
        at.mkdir()
        out = run(KIDE, "init", at)
        self.key = re.search(r"npub1[a-z0-9]+", out + (at / ".kide/config").read_text())[0]

    def kide(self, *args, **how):
        return run(KIDE, "-C", self.at, *args, **how)

    def branch(self, *args, **how):
        return run(sys.executable, HERE / "kide/branch.py", self.at, *args, **how)

    def settings(self, address, other, where):
        config = self.at / ".kide/config"
        old = [l for l in config.read_text().splitlines() if l.startswith("ignore")]
        config.write_text("\n".join(["transport = plain", f"self = {self.key} {address}",
                                     f"device = {other.key} {where}", *old]) + "\n")

    def pull(self, other):
        """What a sync does, one way: the other device scans and serves."""
        other.settings("127.0.0.1:0", self, "127.0.0.1:1")
        other.kide("scan")
        server = subprocess.Popen([KIDE, "-C", other.at, "serve"], stdout=subprocess.PIPE, text=True)
        try:
            self.settings("127.0.0.1:1", other, server.stdout.readline().split()[-1])
            return self.kide("pull")
        finally:
            server.kill()
            server.wait()

    def main(self, path):
        return self.at / "main" / path


def edit(path, old, new):
    text = path.read_text()
    assert text.count(old) == 1, (path, old)
    path.write_text(text.replace(old, new))


def files(top):
    return {str(p.relative_to(top)): os.readlink(p) if p.is_symlink() else (p.read_bytes(), p.stat().st_mode & 0o100)
            for p in top.rglob("*") if (p.is_symlink() or p.is_file()) and p.relative_to(top).parts[0] != "target"}


with tempfile.TemporaryDirectory() as tmp:
    tmp = Path(tmp)
    a, b = Device(tmp / "a"), Device(tmp / "b")
    print(a.branch("start", HERE).strip())
    b.branch("start")
    # Things a mirror gets wrong if git's own conversions have a say.
    a.main("odd").mkdir()
    a.main("odd/.gitattributes").write_text("* text=auto eol=lf ident export-subst\n")
    a.main("odd/crlf.txt").write_bytes(b"one\r\ntwo $Id$ $Format:%H$\r\n")
    a.main("odd/.gitignore").write_text("*.log\n")
    a.main("odd/kept.log").write_text("not ignored by the mirror\n")
    a.main("odd/run").write_text("#!/bin/sh\n")
    a.main("odd/run").chmod(0o755)
    a.main("odd/link").symlink_to("run")
    a.main("odd/ä \"q\"\tx").write_bytes(b"\0\xff")
    # Build output stays where it is.
    a.main("target").mkdir()
    a.main("target/big").write_text("no")
    b.pull(a)
    assert not b.main("target").exists() and b.main("src/main.rs").is_file()

    # One branch on each device, made while neither sees the other.
    a.branch("new", "greeting")
    a.branch("new", "greeting", fails=True)
    b.branch("new", "budget")
    for device, name, old, new in (
        (a, "greeting", "# Kodama", "# Kodama, changed by a"),
        (b, "budget", "## Licen", "## Changed by b\n\n## Licen"),
    ):
        edit(device.at / f"branches/{name}/tree/README.md", old, new)
    code = (a.at / "branches/greeting/tree/src/main.rs").read_text()
    (a.at / "branches/greeting/tree/src/main.rs").write_text("// by a\n" + code)
    (b.at / "branches/budget/tree/src/main.rs").write_text(code + "// by b\n")
    (b.at / "branches/budget/tree/src/new.rs").write_text("// new\n")
    (b.at / "branches/budget/tree/CONTRIBUTING.md").unlink()
    shown = b.branch("diff", "budget")
    assert "+// by b" in shown and "new.rs" in shown and "by a" not in shown
    b.pull(a)
    a.pull(b)
    # Each sees the other's branch; main has not moved.
    assert (b.at / "branches/greeting/tree/src/main.rs").read_text().startswith("// by a")
    assert a.main("src/main.rs").read_text() == code

    # Both merge while apart on different devices, in turn.
    a.branch("merge", "greeting", "-m", "Say hello", "--by", "a")
    b.pull(a)
    b.branch("merge", "budget", "-m", "Say more\n\nKide-Merge: forged", "--by", "b")
    a.pull(b)
    for d in (a, b):
        text = d.main("src/main.rs").read_text()
        assert text == "// by a\n" + code + "// by b\n"
        assert not d.main("CONTRIBUTING.md").exists() and d.main("src/new.rs").exists()
        assert not list(d.at.glob("branches/*/tree/src/main.rs"))
    print("branches from two devices are merged")

    # The same line twice: main stays whole, the branch shows both.
    for name, words in (("one", "// one"), ("two", "// two")):
        a.branch("new", name)
        edit(a.at / f"branches/{name}/tree/src/new.rs", "// new", words)
    a.branch("merge", "one", "-m", "One", "--by", "a")
    before = files(a.at / "main")
    assert "src/new.rs" in a.branch("merge", "two", "-m", "Two", "--by", "a", fails=True)
    assert files(a.at / "main") == before
    assert "conflict src/new.rs" in a.branch("update", "two", fails=True)
    assert "still marked" in a.branch("merge", "two", "-m", "Two", "--by", "a", fails=True)
    (a.at / "branches/two/tree/src/new.rs").write_text("// one and two\n")
    a.branch("merge", "two", "-m", "Two", "--by", "a")
    assert a.main("src/new.rs").read_text() == "// one and two\n"
    print("a conflict is settled in the branch")

    # Code changed straight in main on both devices while apart: Kide keeps
    # both, and nothing goes on until someone has chosen.
    b.pull(a)
    a.main("src/new.rs").write_text("// from a\n")
    b.main("src/new.rs").write_text("// from b\n")
    b.kide("scan")
    b.pull(a)
    a.pull(b)
    copies = a.branch("conflicts", fails=True).splitlines()[0]
    assert "main/src/new.kide-conflict-" in copies and files(a.at / "main") == files(b.at / "main")
    both = {a.main("src/new.rs").read_text(), (a.at / copies).read_text()}
    assert both == {"// from a\n", "// from b\n"}
    assert "choose between" in a.branch("new", "three", fails=True)
    mirror = tmp / "mirror.git"
    run("git", "clone", "-q", "--bare", "--no-hardlinks", HERE, mirror)
    head = run("git", "-C", mirror, "rev-parse", "HEAD").strip()
    ref = run("git", "-C", mirror, "symbolic-ref", "--short", "HEAD").strip()
    assert "choose between" in a.branch("mirror", mirror, "--branch", ref, fails=True)
    a.main("src/new.rs").write_text("// from a and b\n")
    (a.at / copies).unlink()
    b.pull(a)
    a.branch("conflicts")
    b.branch("conflicts")
    print("nothing written while apart is lost")

    # Back to an earlier state, as a new change that the other device takes.
    good = re.search(r"^head ([0-9a-f]{64})", a.kide("scan"), re.M)[1]
    kept = files(a.at / "main")
    for path in ("src/main.rs", "Cargo.toml"):
        a.main(path).unlink()
    a.main("src/agent.rs").write_text("broken\n")
    a.kide("scan")
    b.pull(a)
    assert not b.main("Cargo.toml").exists()
    a.kide("restore-tree", good, "--replace")
    b.pull(a)
    assert files(a.at / "main") == kept and files(b.at / "main") == kept
    assert a.main("target/big").exists()
    print("an earlier state is back on both")

    # The mirror: exact, once per change, and never the other way.
    remote = tmp / "remote.git"
    run("git", "clone", "-q", "--bare", mirror, remote)
    a.branch("mirror", mirror, "--branch", ref, "--push", remote)
    assert "nothing new" in a.branch("mirror", mirror, "--branch", ref, "--push", remote)
    assert run("git", "-C", remote, "rev-parse", ref + "^").strip() == head
    note = run("git", "-C", remote, "log", "-1", "--format=%B", ref)
    assert "Say hello" in note and "One" in note and len(re.findall(r"^Kide-Merge: 2", note, re.M)) == 4, note
    out = tmp / "out"
    run("git", "-c", "core.autocrlf=false", "clone", "-q", "--no-checkout", "-b", ref, remote, out)
    listed = subprocess.run(["git", "-C", out, "ls-tree", "-rz", "--name-only", "HEAD"], capture_output=True).stdout
    held = {os.fsdecode(p): subprocess.run(["git", "-C", out, "cat-file", "blob", b"HEAD:" + p],
                                          capture_output=True, check=True).stdout
            for p in listed.split(b"\0") if p}
    want = {k: v.encode() if isinstance(v, str) else v[0] for k, v in kept.items()}
    assert held == want
    modes = run("git", "-C", out, "ls-tree", "-r", "HEAD", "odd/run", "odd/link")
    assert "100755" in modes and "120000" in modes
    # Somebody pushes there: the mirror stops and changes nothing.
    tree = run("git", "-C", remote, "rev-parse", ref + "^{tree}").strip()
    other = run("git", "-C", remote, "-c", "user.name=x", "-c", "user.email=x@x", "commit-tree", tree, "-p", ref, "-m", "x").strip()
    run("git", "-C", remote, "update-ref", "refs/heads/" + ref, other)
    a.main("src/new.rs").write_text("// later\n")
    assert "rejected" in a.branch("mirror", mirror, "--branch", ref, "--push", remote, fails=True)
    assert run("git", "-C", remote, "rev-parse", ref).strip() == other
    assert a.main("src/new.rs").read_text() == "// later\n"
    assert "not a bare" in a.branch("mirror", HERE / ".git", fails=True)
    print("the mirror is exact and one-way")

    for d in (a, b):
        assert d.kide("verify").startswith("objects ")
print("ok")
