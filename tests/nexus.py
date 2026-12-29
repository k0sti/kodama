"""After cargo build --locked, run python tests/nexus.py on Linux with bwrap."""
import json
from pathlib import Path
import subprocess
import tempfile


def send(data):
    p.stdin.write(json.dumps(data) + "\n")
    p.stdin.flush()


def receive(kind):
    data = json.loads(p.stdout.readline())
    assert data["type"] == kind, data
    return data


def start():
    global p
    p = subprocess.Popen(command, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    send(dict(systemPrompt="brief", model="pinned", history="previous", text="update",
              tools=[dict(name=n, summary="fixture", input={"type": "object"})
                     for n in ["read_note", "edit_note"]]))
    body = receive("model")["body"]
    assert body["stream"] is False and body["max_tokens"] > 0 and body["model"] == "pinned"
    assert body["messages"][0] == {"role": "system", "content": "brief"}
    assert "read_note" in body["messages"][1]["content"]
    assert body["messages"][-2]["content"].endswith("previous")


def answer(text):
    send(dict(ok=True, data={"choices": [{"message": {"content": text}}]}))


def done(text):
    assert receive("done")["text"] == text
    assert p.wait(timeout=3) == 0 and p.stdout.read() == ""


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp) / "root"
    subprocess.run(["nexus/prepare", "target/debug/kodama", root], check=True)
    command = ["prlimit", "--as=536870912", "--cpu=30", "--core=0", "--", "bwrap",
               "--unshare-all", "--die-with-parent", "--new-session", "--cap-drop", "ALL",
               "--clearenv", "--ro-bind", root, "/", "--chdir", "/", "--", "/kodama", "nexus"]
    start()
    answer("""```echo
note = read_note {path: 'card'}
print edit_note {path: note.items[0].path, text: 'updated'}
```""")
    assert receive("tool") == dict(type="tool", name="read_note", input={"path": "card"})
    send(dict(ok=True, data={"text": "fallback", "data": {"items": [{"path": "card"}]}}))
    assert receive("tool") == dict(type="tool", name="edit_note", input={"path": "card", "text": "updated"})
    send(dict(ok=True, data={"text": "saved", "data": None}))
    assert "saved" in receive("model")["body"]["messages"][-1]["content"]
    for script in ["import io", "from os import command", "koto.run '1'", "io.open 'file'",
                   "run 'sh'", "read 'file'", "ask 'prompt'", "send_message()", "budget()"]:
        answer("```echo\n" + script + "\n```")
        assert "Error:" in receive("model")["body"]["messages"][-1]["content"], script
    answer("```echo\nread_note {path: 'secrets'}\n```")
    receive("tool")
    send(dict(ok=False, error="permission denied"))
    assert "permission denied" in receive("model")["body"]["messages"][-1]["content"]
    answer("finished")
    done("finished")
    for tool in (True, False):
        start()
        if tool:
            answer("```echo\nread_note()\nedit_note()\n```")
            receive("tool")
        send(dict(ok=False, error="budget"))
        done("Turn budget exhausted.")
    start()
    p.stdin.close()
    assert p.wait(timeout=3) != 0
    start()
    answer("```echo\nloop\n  x = 1\n```")
    p.stdin.close()
    assert p.wait(timeout=3) != 0
