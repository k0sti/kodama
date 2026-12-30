"""Two agents and an integrator develop one project over Kide shares.

KIDE=/path/to/kide python3 tests/kide.py
"""
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parents[1]
KIDE = os.environ["KIDE"]


def run(*args, code=0):
    done = subprocess.run([str(a) for a in args], capture_output=True, text=True, timeout=120)
    assert done.returncode == code, (args, done.returncode, done.stdout, done.stderr)
    return done.stdout + done.stderr


def tool(*args, **how):
    return run(sys.executable, HERE / "kide/integrate.py", *args, **how)


class Who:
    """Somebody with a key and a share. In use the key is out of an agent's reach."""

    def __init__(self, top, name):
        self.top, self.name, self.share = top, name, top / name
        key = top / f"{name}.key"
        key.touch(0o600)
        key.write_text(secrets.token_hex(32))
        self.signer = f"{KIDE} sign {key}"
        self.key = run(*self.signer.split(), "pubkey").strip()
        tool("share", self.share)

    def kide(self, *args, **how):
        return run(KIDE, "-C", self.share, *args, **how)

    def take(self, main, folder, integrator):
        """Work on the newest main, in a folder of one's own."""
        self.kide("fetch", main)
        at = self.newest(main, integrator)
        self.kide("checkout", at, self.top / folder)
        return self.top / folder, at

    def newest(self, share, who, label="main"):
        return json.loads(run(KIDE, "-C", share, "show", f"@{label}", "--by", who.key, "--json"))["id"]

    def propose(self, folder, message, *parents, label="proposed"):
        self.kide("snapshot", "--tree", folder, "-m", message, "--name", label, "--signer", self.signer,
                  *(x for p in parents for x in ("--parent", p)))


def change(path, old, new):
    text = path.read_text()
    assert text.count(old) == 1, (path, old)
    path.write_text(text.replace(old, new))


def test(top):
    git = lambda *args: run("git", "-C", top / "git", "-c", "user.name=T", "-c", "user.email=t@t.invalid", *args)
    (top / "git").mkdir()
    git("init", "-q", "-b", "main")
    (top / "git/code.txt").write_text("".join(f"line {n}\n" for n in range(30)))
    (top / "git/run").write_text("#!/bin/sh\ngrep -q 'line 0' code.txt\n")
    (top / "git/run").chmod(0o755)
    (top / "git/link").symlink_to("code.txt")
    git("add", "-A")
    git("commit", "-qm", "Before Kide")
    run("git", "clone", "-q", "--bare", top / "git", top / "mirror")

    boss, alice, bob = (Who(top, name) for name in ("boss", "alice", "bob"))
    main = top / "main"
    tool("share", main)
    first = tool("start", main, top / "git", "--signer", boss.signer).strip()

    def accept(who, code=0, check="./run"):
        return tool("accept", main, boss.share, who.share, "--from", who.key, "--signer", boss.signer,
                    "--check", check, code=code)

    # Both begin from the same main. Bob is away while Alice's work is taken.
    a, from_a = alice.take(main, "a", boss)
    b, from_b = bob.take(main, "b", boss)
    assert from_a == from_b == first
    change(a / "code.txt", "line 3\n", "line 3 by Alice\n")
    (a / "target").mkdir()
    (a / "target/output").write_text("built")
    alice.propose(a, "Alice's change", first)
    change(b / "code.txt", "line 25\n", "line 25 by Bob\n")
    bob.propose(b, "Bob's change", first)
    told = accept(alice)
    assert "+line 3 by Alice" in told, told
    second = told.split()[0]
    assert "nothing new" in accept(alice)
    accept(bob)
    both, now = alice.take(main, "both", boss)
    text = (both / "code.txt").read_text()
    assert "line 3 by Alice" in text and "line 25 by Bob" in text
    assert os.access(both / "run", os.X_OK) and os.readlink(both / "link") == "code.txt"
    assert not (both / "target").exists()

    # The same place changed by both: main stays until the one who is late has settled it.
    late, from_late = bob.take(main, "late", boss)
    change(both / "code.txt", "line 9\n", "line 9 by Alice\n")
    alice.propose(both, "Nine", now)
    change(late / "code.txt", "line 9\n", "line 9 by Bob\n")
    bob.propose(late, "Nine too", from_late)
    late_id = bob.newest(bob.share, bob, "proposed")
    third = accept(alice).split()[0]
    told = accept(bob, code=3)
    assert "code.txt (content)" in told, told
    assert boss.newest(main, boss) == third
    bob.kide("fetch", main)
    bob.kide("merge", late_id, third, top / "settled", code=3)
    lines = (top / "settled/code.txt").read_text()
    begin, end = lines.index("<<<<<<<"), lines.index("\n", lines.index(">>>>>>>")) + 1
    (top / "settled/code.txt").write_text(lines[:begin] + "line 9 by both\n" + lines[end:])
    bob.propose(top / "settled", "Nine, settled", late_id, third)
    accept(bob)

    # Checks that fail, change files or look around.
    bad, at = alice.take(main, "bad", boss)
    before = boss.newest(main, boss)
    change(bad / "code.txt", "line 0\n", "")
    alice.propose(bad, "Bad", at)
    assert "`./run` failed" in accept(alice, code=3)
    assert boss.newest(main, boss) == before
    # She begins anew instead of going on from it, so it has to go: there is one proposal at a time.
    alice.kide("drop", alice.newest(alice.share, alice, "proposed"))
    good, at = alice.take(main, "good", boss)
    (good / "new").write_text("new\n")
    alice.propose(good, "Good", at)
    accept(alice, code=3, check=f"cat {top}/boss.key")
    accept(alice, code=3, check="cat /etc/passwd")
    accept(alice, code=3, check=f"ls {Path.home()}")
    accept(alice, check="echo changed > code.txt")

    # Alice calls her own work main. Nobody who names the integrator's key takes it for that.
    real = boss.newest(main, boss)
    alice.kide("fetch", main)
    alice.propose(good, "Not main", real, label="main")
    fake = alice.newest(alice.share, alice)
    assert fake != real and alice.newest(alice.share, boss) == real
    run(KIDE, "-C", main, "fetch", alice.share, fake)
    (good / "more").write_text("more\n")
    alice.propose(good, "On top of the false one", real)
    accept(alice)
    # Nor is a proposal of hers taken for one of Bob's.
    now = boss.newest(main, boss)
    alice.kide("fetch", main)
    (good / "most").write_text("most\n")
    alice.propose(good, "Whose?", now)
    told = tool("accept", main, boss.share, alice.share, "--from", bob.key, "--signer", boss.signer)
    assert "nothing new" in told and boss.newest(main, boss) == now

    # git gets one commit for each state of main, on top of what it had.
    made = tool("mirror", main, top / "mirror", "--key", boss.key).split()
    log = run("git", "--git-dir", top / "mirror", "log", "--format=%s").split("\n")[:-1]
    assert log == ["On top of the false one", "Good", "Nine, settled", "Nine", "Bob's change",
                   "Alice's change", "Before Kide"], log
    assert len(made) == 6 and "nothing new" in tool("mirror", main, top / "mirror", "--key", boss.key)
    run("git", "clone", "-q", top / "mirror", top / "clone")
    newest, _ = bob.take(main, "newest", boss)
    run("diff", "-r", "--no-dereference", "--exclude=.git", newest, top / "clone")
    (top / "git/elsewhere").write_text("not from Kide\n")
    git("add", "-A")
    git("commit", "-qm", "From elsewhere")
    git("push", "-qf", top / "mirror", "main")
    assert "a person has to look" in tool("mirror", main, top / "mirror", "--key", boss.key, code=1)

    # An earlier state is still there.
    run(KIDE, "-C", main, "checkout", second, top / "earlier")
    assert "by Bob" not in (top / "earlier/code.txt").read_text()

    # An agent is started on the newest main, in a sandbox, and never signs anything itself.
    def work(who, command, *more, code=0):
        return tool("work", main, who.share, "The task", "--by", boss.key, "--signer", who.signer,
                    "--run", command, *more, code=code)

    work(alice, "sed -i 's/line 12$/line 12 by Alice/' code.txt", "--anew")
    work(bob, "sed -i 's/line 12$/line 12 by Bob/' code.txt", "--anew")
    accept(alice)
    assert json.loads(run(KIDE, "-C", main, "show", "@main", "--by", boss.key, "--json"))["message"] == "The task\n\nAgent: alice"
    assert "code.txt (content)" in accept(bob, code=3)
    # He is told what to settle, and goes on from what he had.
    assert "code.txt (content)" in work(bob, "cat; sed -i '/^<<<<<<</d;/^=======/d;/^>>>>>>>/d;/^|||||||/,/^line 12$/d' code.txt")
    accept(bob)
    done, now = alice.take(main, "done", boss)
    text = (done / "code.txt").read_text()
    assert "line 12 by Alice\n" in text and "line 12 by Bob\n" in text and "<<<" not in text and "|||" not in text, text
    # A refused proposal is mended by going on from it.
    work(alice, "sed -i '/line 0/d' code.txt")
    assert "`./run` failed" in accept(alice, code=3)
    work(alice, "sed -i '1i line 0 again' code.txt")
    accept(alice)
    now = boss.newest(main, boss)
    assert "changed nothing" in work(bob, "true", code=1)
    assert "didn't finish" in work(bob, "echo half > half; exit 1", code=1)
    for reach in (f"cat {top}/bob.key", f"ls {main}", f"ls {Path.home()}"):
        assert "didn't finish" in work(bob, reach, code=1)
    assert "nothing new" in accept(bob) and boss.newest(main, boss) == now


with tempfile.TemporaryDirectory(prefix="kodama-kide-") as tmp:
    os.environ["TMPDIR"] = tmp  # where an agent's folder stays if it fails
    test(Path(tmp))
print("ok")
