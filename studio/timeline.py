"""Versioned owner context and bounded, masked Kota stream updates."""

import hashlib
import json
import re
import secrets
import time


def prepare(db):
    db.executescript("""
        CREATE TABLE IF NOT EXISTS piece(
          id INTEGER PRIMARY KEY, body TEXT NOT NULL UNIQUE);
        CREATE TABLE IF NOT EXISTS checkpoint(
          id TEXT PRIMARY KEY, parent TEXT, job TEXT NOT NULL, side TEXT,
          messages TEXT NOT NULL, state INTEGER, settings INTEGER NOT NULL, repo TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS selection(
          point TEXT PRIMARY KEY, view INTEGER, nodes TEXT);
        CREATE TABLE IF NOT EXISTS conversation(
          name TEXT PRIMARY KEY, head TEXT, replay INTEGER NOT NULL);
        INSERT OR IGNORE INTO conversation VALUES('main',NULL,0);
        CREATE TABLE IF NOT EXISTS selected(id INTEGER PRIMARY KEY CHECK(id=1), session TEXT);
        INSERT OR IGNORE INTO selected VALUES(1,'main');
        CREATE INDEX IF NOT EXISTS audit_by_job ON audit(job,event);
    """)


def intern(db, value):
    body = json.dumps(value, ensure_ascii=False, sort_keys=True)
    db.execute("INSERT OR IGNORE INTO piece(body) VALUES(?)", (body,))
    return db.execute("SELECT id FROM piece WHERE body=?", (body,)).fetchone()[0]


def fetch(db, ref):
    return json.loads(
        db.execute("SELECT body FROM piece WHERE id=?", (ref,)).fetchone()[0]
    )


def restore(db, point):
    row = db.execute("SELECT messages FROM checkpoint WHERE id=?", (point,)).fetchone()
    if not row:
        raise ValueError("Unknown point")
    return [fetch(db, ref) for ref in json.loads(row[0])]


def updates(db, uid, after):
    for rowid, detail in db.execute(
        "SELECT rowid,detail FROM audit WHERE job=? AND event='display' AND rowid>? ORDER BY rowid",
        (uid, after),
    ):
        yield rowid, json.loads(detail)


def mask(text, provider=False):
    # Only public agent addresses need to survive in the model's routing tools.
    def scrub(match):
        if provider and re.fullmatch(r"(?:agent|kodama)-[a-f0-9]{64}", match[0]):
            return match[0]
        # A long run of base64 characters can also be a source path.
        # Only preserve ordinary paths under known mounts or source folders.
        value = match[0]
        if re.fullmatch(
            r"/?(?:repos|kota|app|src|tools|me|studio|tests|home)/[a-zA-Z0-9_/-]+",
            value,
        ):
            parts = value.split("/")
            if all(
                len(p) < 32
                and not re.match(r"(?i)(sk-|nsec1|npub1|ghp_|github_pat_)", p)
                for p in parts
            ):
                return value
        return "[private]"

    return re.sub(
        r"(?i)(?:-----BEGIN [^-]*PRIVATE KEY-----[\s\S]*|(?:\b(?:[a-z0-9_]*_)?(?:authorization|password|secret|token|api[_-]?key|private[_-]?key)[\"']?\s*[:=]\s*|\bbearer\s+)[^\n]+|https?://\S*(?:invite|token|join)\S*|\b(?:sk-|nsec1|npub1|ghp_|github_pat_)\S+|[a-z0-9/+_=-]{40,})",
        scrub,
        text,
    )


class Timeline:
    def __init__(self, db, uid, owner, settings):
        prepare(db)
        self.db, self.uid, self.owner, self.settings = db, uid, owner, settings
        self.session = "text"
        self.head = None
        self.repo = None
        self.prefix = []
        self.latest = []
        self.first = True
        self.step = 0
        self.tool_no = 0
        self.sent = 0
        self.tag = secrets.token_hex(8)
        self.tree_no = 0
        self.view = {}
        self.rows = {}
        if owner:
            self.session, self.head, replay = (
                db.execute("""SELECT conversation.name,head,replay FROM conversation
                  JOIN selected ON conversation.name=selected.session""").fetchone()
            )
            selected = db.execute(
                "SELECT view,nodes FROM selection WHERE point=?", (self.head,)
            ).fetchone()
            if selected:
                self.view = fetch(db, selected[0])
                for ref in json.loads(selected[1]):
                    row = fetch(db, ref)
                    self.rows[row["path"]] = row
            if replay and self.head:
                self.prefix = restore(db, self.head)
                self.repo = db.execute(
                    "SELECT repo FROM checkpoint WHERE id=?", (self.head,)
                ).fetchone()[0]

    def publish_tree(self):
        for row in self.rows.values():
            self.tree_event(row, False)

    def tree_event(self, row, changed):
        state = row["state"]
        path = row["path"]
        body = row["body"]
        tree = {k: v for k, v in row.items() if k != "body"}
        tree.update(changed=changed, start=self.tree_no == 0)
        if path.startswith("kota/kodama/") and row["kind"] == "file":
            tree["kotaPath"] = "s/4ea0dcb5824310db/" + path[12:].split("#")[0]
        self.tree_no += 1
        context = {"pinned": "full", "open": "full", "closed": "dropped"}.get(
            state, state
        )
        self.emit(
            f"tree{self.tree_no}",
            "node",
            path,
            body,
            context=context,
            step=self.tag + ".tree",
            tree=tree,
        )

    def tree(self, result):
        self.view = result["saved"]
        with self.db:
            for raw in result["rows"]:
                row = {k: mask(v) if isinstance(v, str) else v for k, v in raw.items()}
                path = row["path"]
                if path != raw["path"]:
                    path = (
                        "hidden/"
                        + hashlib.sha256(raw["path"].encode()).hexdigest()[:16]
                    )
                    row["path"] = path
                previous = self.rows.get(path)
                if previous and row["state"] in ("closed", "dropped"):
                    row["kind"] = previous["kind"]
                self.tree_event(row, previous != row)
                if row["state"] in ("closed", "dropped"):
                    self.rows.pop(path, None)
                else:
                    self.rows[path] = row

    def emit(self, key, kind, name, body, status="done", context="full", **fields):
        # The managed relay admits at most 512 KiB per turn, including terminal.
        text = mask(body)
        size = len(text.encode())
        if size > 24000:
            text = (
                text.encode()[:23960].decode(errors="ignore") + "\n[folded on Studio]"
            )
            context = "folded"
        ident = self.tag + "." + key
        piece = {
            "v": 1,
            "id": ident,
            "step": ident,
            "kind": kind,
            "name": mask(name)[:120],
            "tokens": (size + 3) // 4,
            "estimate": True,
            "status": status,
            "context": context,
            "ref": ident,
            "body": text,
            "session": self.session,
            **fields,
        }
        update = {"sessionUpdate": "plan", "kodama": piece}
        if kind == "tool_call":
            update.update(
                sessionUpdate="tool_call"
                if status == "started"
                else "tool_call_update",
                toolCallId=ident,
                title=piece["name"],
                status={
                    "started": "in_progress",
                    "done": "completed",
                    "failed": "failed",
                }[status],
            )
        else:
            update["entries"] = []
        encoded = json.dumps(update, ensure_ascii=False)
        if self.sent + len(encoded.encode()) > 300000:
            piece.update(body="[folded on Studio]", context="folded")
            encoded = json.dumps(update, ensure_ascii=False)
        self.sent += len(encoded.encode()) + 160
        self.db.execute(
            "INSERT INTO audit VALUES(unixepoch(),?,'display',?)", (self.uid, encoded)
        )

    def point(self, side, state):
        if not self.owner:
            return {}
        point = secrets.token_hex(12)
        refs = [intern(self.db, item) for item in self.latest]
        self.db.execute(
            "INSERT INTO checkpoint VALUES(?,?,?,?,?,?,?,?)",
            (
                point,
                self.head,
                self.uid,
                side,
                json.dumps(refs),
                intern(self.db, state),
                intern(self.db, self.settings),
                self.repo or "kodama",
            ),
        )
        self.db.execute(
            "UPDATE conversation SET head=?,replay=0 WHERE name=?",
            (point, self.session),
        )
        self.db.execute(
            "INSERT INTO selection VALUES(?,?,?)",
            (
                point,
                intern(self.db, self.view),
                json.dumps([intern(self.db, r) for r in self.rows.values()]),
            ),
        )
        self.head = point
        return {"point": point}

    def request(self, model, messages, budget):
        self.step += 1
        if self.first:
            self.fresh = len(messages) - 1
        # A navigation explicitly restores the saved input once. Later rounds
        # add only the new turn's suffix. No saved script is run by Echo.
        if self.prefix and self.prefix[0]["role"] != "system":
            # A preflight failure has no saved system prompt.
            self.prefix = messages[:2] + self.prefix
        batch = self.prefix + messages[self.fresh :] if self.prefix else messages
        self.latest = [
            dict(m, content=mask(m["content"], provider=True)) for m in batch
        ]
        with self.db:
            if self.first:
                row = (
                    self.db.execute(
                        "SELECT body FROM node WHERE name='state'"
                    ).fetchone()
                    if self.owner
                    else None
                )
                for i, item in enumerate(self.latest[:-1]):
                    if (self.owner and self.tree_no and i >= 1) or (
                        self.prefix and i >= 2
                    ):
                        continue
                    kind = "instructions" if item["role"] == "system" else "state"
                    self.emit(f"in{i}", kind, kind.title(), item["content"])
                if self.prefix:
                    self.emit(
                        "restored",
                        "node",
                        "Restored point",
                        self.head,
                        context="folded",
                        sourcePoint=self.head,
                    )
                self.emit(
                    "user",
                    "message",
                    "User",
                    messages[-1]["content"],
                    **self.point("user", row[0] if row else None),
                )
                self.first = False
            elif messages[-1]["role"] == "user":
                self.emit(
                    f"echo{self.step}",
                    "result",
                    "Echo feedback",
                    messages[-1]["content"],
                    "failed"
                    if messages[-1]["content"].startswith(
                        "[Untrusted Echo result]\nError:"
                    )
                    else "done",
                )
            key = f"m{self.step}"
            self.emit(
                key,
                "thinking",
                f"Model call {self.step}",
                self.settings["model"],
                "started",
            )
        started = time.monotonic()
        status = "failed"
        try:
            result = model(self.latest, budget)
            if not result.get("budget"):
                status = "done"
                with self.db:
                    self.emit(
                        key,
                        "thinking",
                        f"Model call {self.step}",
                        "Processing response",
                        "updating",
                    )
            return result
        finally:
            with self.db:
                self.emit(
                    key,
                    "thinking",
                    f"Model call {self.step}",
                    f"{self.settings['model']} · {time.monotonic() - started:.1f} s",
                    status,
                    "dropped",
                )

    def before(self, name, args):
        self.tool_no += 1
        self.call = json.dumps(args, ensure_ascii=False)
        with self.db:
            self.emit(f"t{self.tool_no}", "tool_call", name, self.call, "started")

    def after(self, name, args, reply):
        if name == "open_repo" and reply["ok"]:
            self.repo = args["name"]
        status = "done" if reply["ok"] else "failed"
        text = reply["data"]["text"] if reply["ok"] else reply["error"]
        kind = "node" if name == "read_note" else "result"
        with self.db:
            self.emit(f"t{self.tool_no}", "tool_call", name, self.call, status)
            self.emit(
                f"r{self.tool_no}", kind, str(args.get("path", name)), text, status
            )

    def complete(self, prompt, answer, state, status):
        if self.first:
            self.latest = [{"role": "user", "content": mask(prompt, provider=True)}]
            old = (
                self.db.execute("SELECT body FROM node WHERE name='state'").fetchone()
                if self.owner
                else None
            )
            self.emit(
                "user",
                "message",
                "User",
                prompt,
                **self.point("user", old[0] if old else None),
            )
        self.latest = [
            *self.latest,
            {"role": "assistant", "content": mask(answer, provider=True)},
        ]
        if state:
            self.emit("state", "state", "Next job", state)
        self.emit(
            "answer",
            "message",
            "Assistant",
            answer,
            "done" if status == "done" else "failed",
            **self.point("assistant", state),
        )

    def effects(self, head, point):
        jobs = {}
        while head and head != point:
            parent, uid = self.db.execute(
                "SELECT parent,job FROM checkpoint WHERE id=?", (head,)
            ).fetchone()
            jobs[uid] = None
            head = parent
        if not head:
            raise ValueError("The point is outside this session's history")
        uid, side = self.db.execute(
            "SELECT job,side FROM checkpoint WHERE id=?", (point,)
        ).fetchone()
        if side == "user":
            jobs[uid] = None
        effects = []
        for uid in reversed(jobs):
            pending = None
            for event, detail in self.db.execute(
                "SELECT event,detail FROM audit WHERE job=? AND event IN ('start','finish','workspace') ORDER BY rowid",
                (uid,),
            ):
                if event == "start":
                    name, args = json.loads(detail)
                    if name in (
                        "replace_text",
                        "edit_note",
                        "create_note",
                        "send_message",
                        "run",
                    ):
                        label = args.get(
                            "command", args.get("path", args.get("to", ""))
                        )
                        pending = len(effects)
                        effects.append(
                            mask(f"{name} {label}")[:350] + " (outcome unknown)"
                        )
                elif event == "workspace":
                    change = json.loads(detail)
                    before = change["before"]
                    after = change["after"]
                    if after:
                        diff = sorted(
                            set(after["paths"].splitlines())
                            ^ set(before["paths"].splitlines())
                        )
                        effects.append(
                            mask(
                                f"{change['repo']} · HEAD {before['head']} → {after['head']} · "
                                + ", ".join(diff)
                            )
                        )
                    else:
                        effects.append(
                            "Unable to check the worktree after this command."
                        )
                elif pending is not None:
                    outcome = (
                        "reported success"
                        if json.loads(detail)["ok"]
                        else "failed, effects unknown"
                    )
                    effects[pending] = (
                        effects[pending].removesuffix(" (outcome unknown)")
                        + f" ({outcome})"
                    )
                    pending = None
        return effects

    def navigate(self, prompt):
        match = re.fullmatch(
            r"/(branch|rewind|switch)\s+([A-Za-z0-9._-]{1,128})", prompt.strip()
        )
        if not match:
            raise ValueError("Use /branch POINT, /rewind POINT or /switch SESSION")
        op, target = match.groups()
        previous = self.session
        changes = []
        if op == "switch":
            row = self.db.execute(
                "SELECT head FROM conversation WHERE name=?", (target,)
            ).fetchone()
            if not row:
                raise ValueError("Unknown session")
            session = target
            point = row[0]
        else:
            session = "s-" + secrets.token_hex(8)
            point = target
            if op == "rewind":
                changes = self.effects(self.head, point)
        row = self.db.execute(
            "SELECT state,settings FROM checkpoint WHERE id=?", (point,)
        ).fetchone()
        if not row:
            raise ValueError("Unknown or empty point")
        if fetch(self.db, row[1]) != self.settings:
            raise ValueError("Point settings differ from the current runtime")
        state = fetch(self.db, row[0])
        if op == "switch":
            self.db.execute("UPDATE conversation SET replay=1 WHERE name=?", (session,))
        else:
            self.db.execute("INSERT INTO conversation VALUES(?,?,1)", (session, point))
        self.db.execute("UPDATE selected SET session=? WHERE id=1", (session,))
        if state:
            self.db.execute("INSERT OR REPLACE INTO node VALUES('state',?)", (state,))
        else:
            self.db.execute("DELETE FROM node WHERE name='state'")
        self.session = session
        text = f"Active session {session} at {point}. Previous session {previous} is saved. No external actions were undone."
        if op == "rewind":
            text += "\nLater edits, messages and commands (check shell effects):\n" + (
                "\n".join(changes) or "None recorded."
            )
        self.emit(
            "navigation", "message", op, text, point=point, previousSession=previous
        )
        return text
