import os
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import agent as a


def reply(text):
    return {"nano": 5100, "choices": [{"message": {"content": text}}]}


class Studio(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        home = Path(tmp.name)
        env = patch.multiple(
            a,
            HOME=home,
            ROOT=home,
            PRIVATE=home,
            WORK=home,
            ENGINE=Path(os.environ["CARGO_TARGET_DIR"]) / "debug/kodama-studio",
        )
        env.start()
        self.addCleanup(env.stop)
        db = sqlite3.connect(home / "jobs.db")
        db.executescript("""
            CREATE TABLE IF NOT EXISTS job(
              id TEXT PRIMARY KEY, at INTEGER, status TEXT, charge INTEGER,
              measured INTEGER, answer TEXT, state TEXT);
            CREATE TABLE IF NOT EXISTS audit(at INTEGER, job TEXT, event TEXT, detail TEXT);
            CREATE TABLE IF NOT EXISTS node(name TEXT PRIMARY KEY, body TEXT);
        """)
        db.close()
        self.db = a.connect()
        self.addCleanup(self.db.close)
        (home / "live-budget").mkdir()
        for name in ("live-budget/budget-v1", "live-charged-v1", "companion-charged"):
            (home / name).write_text("3152\n")
        self.cfg = {"space": "s", "owner": "p", "clarity": "chat-id"}
        self.uid = a.agent_id(self.cfg)
        self.frame = {
            "id": "f" * 64,
            "space": "s",
            "path": "users/p/s",
            "session": self.uid,
            "model": a.MODEL,
            "runtime": "kodama",
            "type": "start",
            "managed": True,
            "spaceWallet": False,
            "text": "Hello",
            "budgetMicroUsd": a.LIMIT,
        }

    def test_exact_session_and_provenance(self):
        self.assertTrue(a.accepts(self.frame, self.cfg))
        for key, value in (
            ("space", "other"),
            ("session", "wrong"),
            ("managed", False),
            ("budgetMicroUsd", 15001),
            ("spaceWallet", True),
        ):
            self.assertFalse(a.accepts({**self.frame, key: value}, self.cfg))
        agent = {"turn": "f" * 64, "agent_id": self.uid, "cursor": 1}
        event = {"turn": agent["turn"], "text": "Hello", "kind": "user"}
        for kind, who, ok in (
            ("agent", "p", False),
            ("person", "someone", False),
            ("person", "p", True),
        ):
            event["source"] = {"kind": kind, "id": who}
            with patch.object(
                a, "kota", return_value={"data": {"agent": agent, "events": [event]}}
            ):
                self.assertEqual(a.personal(self.frame, self.cfg), ok)
                self.assertFalse(
                    a.personal(dict(self.frame, text="different"), self.cfg)
                )

    def test_echo_rebuild_and_agent_isolation(self):
        marker = "\nOpen: done\nRuled out: none\nNext: check"
        with patch.object(
            a,
            "model",
            side_effect=[reply("first" + marker), reply("Evil"), reply("end" + marker)],
        ) as model:
            self.assertEqual(
                a.job(self.db, "1", "old job", a.LIMIT, True), ("done", "first", 6)
            )
            self.assertEqual(a.job(self.db, "2", "attack", a.LIMIT, False)[1], "Evil")
            self.assertEqual(a.job(self.db, "3", "new", a.LIMIT, True)[0], "done")
        inputs = [str(c.args[0]) for c in model.call_args_list]
        self.assertNotIn("done", inputs[1])
        self.assertIn("Open: done", inputs[2])
        for token in ["old job", "attack", "Evil"]:
            self.assertNotIn(token, inputs[2])
        self.assertEqual(
            self.db.execute("select body from node").fetchall(), [(marker.strip(),)]
        )
        self.assertEqual(a.remaining(self.db), a.CAP - 18)
        self.assertEqual((a.ROOT / "live-budget/budget-v1").read_text(), "3170\n")

    def test_failed_call_never_replayed(self):
        text = "\x60\x60\x60echo\nprint run {command: 'false'}\n\x60\x60\x60"
        with (
            patch.object(a, "model", return_value=reply(text)),
            patch.object(a, "action", side_effect=ValueError("broken")) as run,
        ):
            status, answer, _ = a.job(self.db, "1", "test", a.LIMIT, True)
            self.assertEqual(status, "error")
            self.assertIn("broken", answer)
            self.assertEqual(run.call_count, 1)

    def test_unknown_cost_preserved_and_no_replay(self):
        with patch.object(a, "model", side_effect=TimeoutError):
            self.assertEqual(a.job(self.db, "1", "test", a.LIMIT, False)[2], a.LIMIT)
            with self.assertRaises(sqlite3.IntegrityError):
                a.job(self.db, "1", "test", a.LIMIT, False)
        self.assertEqual(a.remaining(self.db), a.CAP - a.LIMIT)
        self.assertEqual(a.job(self.db, "2", "test", a.LIMIT + 1, False)[0], "budget")

    def test_search_and_failure_receipts(self):
        with patch.object(a, "branch", return_value=True):
            for cmd in (
                "grep -rln KeyCode . | head -30",
                "rg KeyCode .",
                "git grep KeyCode",
            ):
                if cmd.startswith("git"):
                    a.sp.run(["git", "init", "-q"], cwd=a.WORK, check=True)
                output = a.action("run", {"command": cmd}, a.Workspace())
                self.assertIn("nothing found", output)
                self.assertIn(cmd, output)
                self.assertIn("exit 1", output)
            for cmd in (
                "false",
                "grep x missing",
                "grep x /dev/null || false",
                "echo broken >&2; exit 1",
            ):
                with self.assertRaisesRegex(ValueError, "exit"):
                    a.action("run", {"command": cmd}, a.Workspace())

    def test_receipt_and_approvals(self):
        with patch.object(a, "branch", return_value=True):
            for cmd in (
                "gh release create v1",
                "git push origin HEAD:main",
                "just deploy",
                "echo x > Config/server.toml",
            ):
                with self.assertRaisesRegex(ValueError, "approval"):
                    a.action("run", {"command": cmd}, a.Workspace())
            with self.assertRaisesRegex(ValueError, "approval"):
                a.action(
                    "replace_text",
                    {"path": "server.toml", "old": "a", "new": "b"},
                    a.Workspace(),
                )
            command = "echo start\n" + " " * 190 + "echo end"
            details = a.action("run", {"command": command}, a.Workspace())
            self.assertIn("exit 0", a.describe("run", {}, details))
            self.assertIn("end", details)

    def test_own_branch_and_file_boundary(self):
        repo = a.HOME / "work/kota"
        repo.mkdir(parents=True)
        a.sp.run(["git", "init", "-qb", "main"], cwd=repo, check=True)
        (repo / "one").write_text("before")
        a.sp.run(["git", "add", "one"], cwd=repo, check=True)
        a.sp.run(
            [
                "git",
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "seed",
            ],
            cwd=repo,
            check=True,
        )
        w = a.Workspace()
        w.select("kota")
        self.assertIn("before", a.action("read_file", {"path": "one"}, w))
        a.action("replace_text", {"path": "one", "old": "before", "new": "after"}, w)
        self.assertEqual((repo / "one").read_text(), "before")
        self.assertEqual((w.path / "one").read_text(), "after")
        self.assertIn("nothing found", a.action("search", {"pattern": "absent"}, w))
        (w.path / "escape").symlink_to(repo / "one")
        with self.assertRaises(ValueError):
            a.action(
                "replace_text", {"path": "escape", "old": "before", "new": "bad"}, w
            )
        with self.assertRaises(ValueError):
            w.select("../kota")
        self.assertIn("after", a.action("read_file", {"path": "one"}, w))
        self.assertIn(
            "nothing found", a.action("run", {"command": "git grep deploy"}, w)
        )
        text = "```echo\nprint read_file {path: 'one'}\n```"
        with patch.object(
            a,
            "model",
            side_effect=[reply(text)] * 9
            + [reply("Out of steps."), reply("continued")],
        ) as model:
            status, answer, _ = a.job(self.db, "1", "fix Kota widget", a.LIMIT, True)
            self.assertEqual(status, "error")
            self.assertIn("Next:", answer)
            self.assertEqual(a.job(self.db, "2", "go on", a.LIMIT, True)[0], "done")
            history = str(model.call_args_list[-1].args[0])
            self.assertIn("fix Kota widget", history)
            self.assertIn("after", history)
            self.assertIn("Repository: kota", history)
            self.assertIn("Current checkout: kota", history)

    def test_limit_has_evidence_and_resumes(self):
        text = "```echo\nprint run {command: 'echo src/widget.rs'}\n```"
        with (
            patch.object(a, "branch", return_value=True),
            patch.object(
                a, "model", side_effect=[reply(text)] * 10 + [reply("continued")]
            ) as model,
        ):
            status, answer, _ = a.job(self.db, "1", "fix widget", a.LIMIT, True)
            self.assertEqual(status, "error")
            self.assertIn("src/widget.rs", answer)
            self.assertIn("Next:", answer)
            self.assertEqual(a.job(self.db, "2", "go on", a.LIMIT, True)[0], "done")
            history = str(model.call_args_list[-1].args[0])
            self.assertIn("src/widget.rs", history)
            self.assertIn("fix widget", history)

    def test_watch_one_restart_one_alert(self):
        with (
            patch.object(a, "config", return_value=self.cfg),
            patch.object(a, "healthy", return_value=False),
            patch.object(a.time, "sleep"),
            patch.object(a.sp, "run") as run,
            patch.object(a, "kota") as op,
        ):
            a.watch()
            a.watch()
            self.assertEqual(run.call_count, 1)
            self.assertEqual(
                [x.args[0] for x in op.call_args_list],
                ["send_message", "create_note", "create_note"],
            )
            self.assertEqual(op.call_args_list[0].kwargs["to"], ["agent:chat-id"])

    def test_empty_ledger_denied(self):
        self.db.close()
        (a.PRIVATE / "jobs.db").write_bytes(b"")
        with self.assertRaises(sqlite3.Error):
            a.connect()

    def test_alert_retry_does_not_restart_twice(self):
        with (
            patch.object(a, "config", return_value=self.cfg),
            patch.object(a, "healthy", return_value=False),
            patch.object(a.time, "sleep"),
            patch.object(a.sp, "run", side_effect=OSError) as run,
            patch.object(a, "kota", side_effect=[ValueError(), {}, {}, {}]) as op,
        ):
            with self.assertRaises(ValueError):
                a.watch()
            a.watch()
            self.assertEqual(run.call_count, 1)
            self.assertEqual(
                [x.args[0] for x in op.call_args_list],
                ["send_message", "create_note"] * 2,
            )
            self.assertEqual(
                op.call_args_list[0].kwargs["request_id"],
                op.call_args_list[2].kwargs["request_id"],
            )


if __name__ == "__main__":
    unittest.main()
