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

    def test_engine_tree(self):
        path = "kota/kodama/Design/Agent loop.md"
        file = a.HOME / "kota/personal/kodama/Design/Agent loop.md"
        file.parent.mkdir(parents=True)
        file.write_text("# Loop\nOne special line.\nOther line\n")
        scripts = [
            f"open '{path}'",
            f"search {{path: '{path}', filter: 'special'}}",
            f"pin '{path}'",
            f"close '{path}'",
            "print kota.list_agents {}",
        ]
        steps = [
            reply(body) for s in scripts for body in ("```echo\n" + s + "\n```", "ok")
        ]
        with (
            patch.object(a, "kota", return_value={"data": {"agents": []}}),
            patch.object(a, "model", side_effect=steps) as model,
        ):
            for i in range(len(scripts)):
                self.assertEqual(
                    a.job(self.db, str(i), "test", a.LIMIT, True)[0], "done"
                )
        inputs = [
            "\n".join(m["content"] for m in call.args[0])
            for call in model.call_args_list
        ]
        self.assertIn("[pinned] tools/echo", inputs[0])
        self.assertIn("kota.list_agents", inputs[0])
        self.assertIn("[open] " + path, inputs[1])
        self.assertIn("One special line.", inputs[2])
        self.assertNotIn("Other line", inputs[4])
        self.assertIn("[pinned] " + path, inputs[6])
        self.assertNotIn("One special line.", inputs[8])
        updates = [u["kodama"] for _, u in a.timeline.updates(self.db, "3", 0)]
        self.assertIn("closed", [u["tree"]["state"] for u in updates if "tree" in u])
        self.assertNotIn(
            "failed",
            [u["kodama"]["status"] for _, u in a.timeline.updates(self.db, "4", 0)],
        )

    def test_branch_restores_selected_file_and_respects_revocation(self):
        path = "repos/kodama/report.md"
        file = a.WORK / "report.md"
        file.write_text("original data")
        script = "```echo\nopen 'repos/kodama/report.md'\n```"
        with patch.object(
            a,
            "model",
            side_effect=[
                reply(script),
                reply("selected"),
                reply("branch"),
                reply("next"),
                reply("blocked"),
            ],
        ) as model:
            self.assertEqual(a.job(self.db, "a", "read", a.LIMIT, True)[0], "done")
            events = [u["kodama"] for _, u in a.timeline.updates(self.db, "a", 0)]
            point = next(e["point"] for e in events if e["name"] == "Assistant")
            file.write_text("updated data")
            a.job(self.db, "b", "/branch " + point, a.LIMIT, True)
            a.job(self.db, "c", "reply", a.LIMIT, True)
            self.assertIn("original data", str(model.call_args_list[-1].args[0]))
            self.assertNotIn("updated data", str(model.call_args_list[-1].args[0]))
            a.job(self.db, "d", "reply", a.LIMIT, True)
            self.assertIn("updated data", str(model.call_args_list[-1].args[0]))
            a.job(self.db, "back", "/branch " + point, a.LIMIT, True)
            with patch.object(a, "permitted", return_value=False):
                a.job(self.db, "e", "reply", a.LIMIT, True)
            self.assertNotIn("updated data", str(model.call_args_list[-1].args[0]))
            self.assertNotIn("original data", str(model.call_args_list[-1].args[0]))
            rows = [
                u["kodama"]["tree"]
                for _, u in a.timeline.updates(self.db, "e", 0)
                if "tree" in u["kodama"]
            ]
            self.assertEqual(
                next(r["state"] for r in rows if r["path"] == path), "dropped"
            )

    def test_injection_survives_error_and_large_pins_fit(self):
        for name in ("a", "b", "c"):
            (a.WORK / name).write_text("sample " + name + "\n" + "word " * 3000)
        (a.WORK / ".env").write_text("must not reach model")
        (a.WORK / "link").symlink_to(".env")
        script = "```echo\npin 'repos/kodama/a'\npin 'repos/kodama/b'\nopen 'repos/kodama/c'\nopen 'repos/kodama/link'\n```"
        with patch.object(
            a, "model", side_effect=[reply(script), reply("selected"), reply("ok")]
        ) as model:
            self.assertEqual(a.job(self.db, "1", "test", a.LIMIT, True)[0], "done")
            feedback = model.call_args_list[-1].args[0][-1]["content"]
            self.assertIn("Excluded target", feedback)
            self.assertIn("sample c", feedback)
            self.assertNotIn("must not reach model", feedback)
            a.job(self.db, "2", "close", a.LIMIT, True)
            size = sum(
                len(m["content"].encode()) for m in model.call_args_list[-1].args[0]
            )
            self.assertLess(size, 40000)

    def test_selection_paths_survive_masking(self):
        path = "repos/kota/app/ui/src/components/documentEditor.mjs"
        self.assertEqual(a.timeline.mask(path), path)
        trace = a.timeline.Timeline(self.db, "test", True, {})
        rows = [
            {"path": "kota/" + ch * 64, "state": "open", "kind": "file", "body": "ok"}
            for ch in ["a", "b"]
        ]
        trace.tree({"saved": {}, "rows": rows})
        self.assertEqual(len(trace.rows), 2)
        self.assertNotIn("a" * 64, str(trace.rows))

    def test_agent_directory_space_shapes(self):
        agents = [
            {"name": "agent", "agent_id": "id", "space": s}
            for s in ("first", {"id": "second"}, None)
        ]
        with patch.object(a, "kota", return_value={"data": {"agents": agents}}):
            rows = a.action("list_agents", {}, a.Workspace())
            self.assertIn("space:first", rows)
            self.assertIn("space:second", rows)

    def test_pinned_examples_parse_and_call_the_intended_tools(self):
        import json

        lines = [line.split("  — ")[0] for line in a.echo_reference().splitlines()]
        script = "```echo\n" + "\n".join(lines) + "\n```"
        frames = [
            {
                "systemPrompt": "test",
                "model": "test",
                "history": "",
                "text": "test",
                "tools": [
                    {"name": n, "summary": v, "input": "map"}
                    for n, v in a.COMMANDS.items()
                ],
            },
            {"ok": True, "data": reply(script)},
        ]
        frames.extend({"ok": True, "data": {"text": "ok"}} for _ in lines)
        frames.append({"ok": True, "data": reply("end")})
        output = a.sp.check_output(
            [a.ENGINE, "mounted"],
            input="".join(json.dumps(f) + "\n" for f in frames),
            text=True,
        )
        calls = [json.loads(line) for line in output.splitlines()][1:-2]
        self.assertEqual([item["name"] for item in calls], list(a.COMMANDS))
        self.assertTrue(all(isinstance(item["input"], dict) for item in calls))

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
        for location in ("Kota repository", "app/ui/src/shell.mjs", "codex-kota"):
            self.assertIn(location, inputs[1])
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
        text = "```echo\nprint run {command: 'false'}\n```"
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
        self.assertIn("before", w.file("one").read_text())
        a.action("replace_text", {"path": "one", "old": "before", "new": "after"}, w)
        self.assertEqual((repo / "one").read_text(), "before")
        self.assertEqual((w.path / "one").read_text(), "after")
        self.assertIn("nothing found", a.action("grep", {"pattern": "absent"}, w))
        (w.path / "escape").symlink_to(repo / "one")
        with self.assertRaises(ValueError):
            a.action(
                "replace_text", {"path": "escape", "old": "before", "new": "bad"}, w
            )
        with self.assertRaises(ValueError):
            w.select("../kota")
        self.assertIn("after", w.file("one").read_text())
        self.assertIn(
            "nothing found", a.action("run", {"command": "git grep deploy"}, w)
        )
        text = "```echo\nopen 'repos/kota/one'\n```"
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

    def test_owner_timeline_and_restore(self):
        def answer(text):
            return reply(text + "\nOpen: " + text + "\nRuled out: none\nNext: check")

        script = "```echo\nprint run {command: 'echo hello'}\n```"
        with (
            patch.object(a, "action", return_value="exit 0 · echo hello\nhello"),
            patch.object(
                a,
                "model",
                side_effect=[
                    reply(script),
                    answer("first"),
                    answer("second"),
                    answer("third"),
                    answer("fourth"),
                    answer("last"),
                ],
            ) as model,
        ):
            a.job(self.db, "j1", "question one", a.LIMIT, True)
            events = [e["kodama"] for _, e in a.timeline.updates(self.db, "j1", 0)]
            self.assertTrue(
                {"instructions", "tool_call", "thinking", "result", "state", "message"}
                <= {e["kind"] for e in events}
            )
            point = next(e["point"] for e in events if e["name"] == "User")
            first = next(e["point"] for e in events if e["name"] == "Assistant")
            expected = model.call_args_list[0].args[0]
            self.assertEqual(a.timeline.restore(self.db, point), expected)
            a.job(self.db, "j2", "question two", a.LIMIT, True)
            left = a.remaining(self.db)
            self.assertEqual(
                a.job(self.db, "j3", "/branch " + point, a.LIMIT, True)[2], 0
            )
            self.assertEqual(left, a.remaining(self.db))
            a.job(self.db, "j4", "new direction", a.LIMIT, True)
            self.assertEqual(model.call_args_list[-1].args[0][:-1], expected)
            self.assertEqual(
                a.job(self.db, "j5", "/switch main", a.LIMIT, True)[0], "done"
            )
            a.job(self.db, "j5b", "more", a.LIMIT, True)
            self.assertIn("question two", str(model.call_args_list[-1].args[0]))
            self.assertIn("second", str(model.call_args_list[-1].args[0]))
            self.assertEqual(
                a.job(self.db, "j6", "/rewind " + first, a.LIMIT, True)[0], "done"
            )
            a.job(self.db, "j7", "now", a.LIMIT, True)
            self.assertIn("first", str(model.call_args_list[-1].args[0]))
            self.assertNotIn("second", str(model.call_args_list[-1].args[0]))
            self.assertEqual(a.timeline.restore(self.db, point), expected)

    def test_timeline_masks_and_isolates(self):
        secret = "a" * 64
        with patch.object(a, "model", side_effect=[reply("hi"), reply("nothing")]):
            a.job(self.db, "u1", "token=" + secret, a.LIMIT, True)
            events = list(a.timeline.updates(self.db, "u1", 0))
            self.assertTrue(events)
            self.assertNotIn(secret, str(events))
            self.assertIn("[private]", str(events))
            count = self.db.execute("SELECT COUNT(*) FROM checkpoint").fetchone()[0]
            a.job(self.db, "u2", "/switch main", a.LIMIT, False)
            self.assertEqual(
                count, self.db.execute("SELECT COUNT(*) FROM checkpoint").fetchone()[0]
            )
            self.assertNotIn("point", str(list(a.timeline.updates(self.db, "u2", 0))))

    def test_rewind_lists_git_effects_without_undo(self):
        def git(*args):
            a.sp.run(["git", *args], cwd=a.WORK, capture_output=True, check=True)

        git("init", "-q", "-b", "kodama-jobs")
        git("config", "user.name", "Test")
        git("config", "user.email", "test@example.com")
        git("commit", "--allow-empty", "-qm", "start")
        script = "```echo\nprint run {command: 'echo hello > proof && git add proof && git commit -qm saved'}\n```"
        with patch.object(
            a, "model", side_effect=[reply("ready"), reply(script), reply("edited")]
        ):
            a.job(self.db, "1", "hello", a.LIMIT, True)
            point = self.db.execute(
                "SELECT head FROM conversation WHERE name='main'"
            ).fetchone()[0]
            a.job(self.db, "2", "save a proof", a.LIMIT, True)
            status, answer, cost = a.job(
                self.db, "3", "/rewind " + point, a.LIMIT, True
            )
            self.assertEqual((status, cost), ("done", 0))
            self.assertIn("git commit", answer)
            self.assertIn(a.observe(a.WORK)["head"], answer)
            self.assertEqual((a.WORK / "proof").read_text(), "hello\n")

    def test_interrupted_effects_and_delta(self):
        with patch.object(a, "model", return_value=reply("OK")):
            a.job(self.db, "start", "save here", a.LIMIT, True)
        point = self.db.execute(
            "SELECT head FROM conversation WHERE name='main'"
        ).fetchone()[0]
        trace = a.timeline.Timeline(self.db, "unfinished", True, {})
        with self.db:
            trace.point("user", None)
        a.record(
            self.db, "unfinished", "start", ["run", {"command": "git commit -m sample"}]
        )
        effects = trace.effects(trace.head, point)
        self.assertIn("git commit", effects[0])
        self.assertIn("unknown", effects[0])
        with patch.object(a, "write") as send:
            a.finish(None, self.db, "x", "done", "DB_PASSWORD=short\nAPI_TOKEN=more", 0)
        self.assertNotIn("short", str(send.call_args_list))
        self.assertNotIn("more", str(send.call_args_list))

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
