# Kodama

A context-graph LLM agent harness: context as a view onto a shared file tree.

**[Try it](TRY.md)**, alone or with a friend.

**Early prototype.** Kodama can render a workspace view, run Echo actions
over ACP and check edits against the file version seen by the session.
See [ROADMAP.md](ROADMAP.md) for the remaining milestones.

Agents and people can share a file tree while keeping separate views.
Each agent chooses which nodes to open, pin and close. The diagram shows
the intended architecture. Echo sessions now fade older file selections when
rebuilding. [MCP tools](#mcp-tools) come from the editor or the host.

```mermaid
flowchart LR
    T["Shared file tree"] --> V["Agent view: open paths, filters, pins"]
    V --> R["Render context"] --> L["LLM"]
    L -->|open / close / pin / output target| V
    L -->|file edits and tool results| T
    V --> F["Recency fading"] --> C["Cost-aware rebuild"] --> R
    P["Person or another agent"] --> T
```

| Core idea | Meaning |
|---|---|
| Views over files | Paths identify nodes; each agent selects its own open nodes. |
| Open means inject | Opening content adds it to the running context. |
| Structured browsing | Open Markdown headings, data keys or code items; filters narrow the view. |
| Fading | Full content → summary → name → gone; references refresh nodes and pins stay. |
| Cost-aware rebuilds | Apply fades when money, latency and resource savings justify a rebuild. |
| Output targets | Output goes to a stream log by default; changing the target writes elsewhere. |
| Tools as nodes | Discover tool schemas in the tree; results become scratch nodes and messages enter the inbox. |
| One agent loop | Model, budget, fading policy and role configure the same loop. |

## Render a view

Save a YAML or JSON selection in `view.yaml` and run
`kodama render --root . --view view.yaml`.

```yaml
pinned:
  - README.md#Build
open:
  - path: src
    depth: 2
    filter: .rs
  - path: src/agent.rs#fn run_turn
  - path: src/lib.rs#L1-5
```

Pinned entries render first, followed by open nodes in selection order.
Directory entries are sorted. An optional `.summary` in each folder maps
a filename or directory name with trailing slash to a description separated
by whitespace. Filters match literal substrings in rendered lines. The
token count estimates one token per four characters. Markdown anchors
select ATX headings and their descendants. Rust function anchors use
`syn` and require a unique function or method name.

## Engine and host

Kodama works over local folders. A host can supply a private workspace per
ACP session with `acp::serve_with_workspace`. To persist a conversation,
keep `stream::Streams` outside the agent sandbox. Pass it an agent directory,
call `start` before forwarding each text prompt and `receive` for replies
and updates. The first prompt creates a Markdown stream named `<id>.md`.
It records user messages, visible assistant text, short file action
receipts and completion markers. See [Resuming ACP conversations](#resuming-acp-conversations)
for listing sessions, replaying messages and restoring model context.

## Build

With Nix (including NixOS), enter the development shell, which provides stable
Rust, Cargo, clippy, rustfmt and rust-analyzer:

```sh
nix develop
cargo build --locked
cargo test --locked
cargo run --locked -- --version
```

Without Nix, install stable Rust and run the same Cargo commands. The project
starts as one `kodama` crate with a library and binary. Split it only when a
second consumer needs it.

## Running over ACP

Kodama speaks [ACP v1](https://agentclientprotocol.com) over stdio so editors
such as Zed can drive it directly:

```sh
cargo run --locked -- acp --echo-only
```

In Echo-only mode each model round emits fenced Echo code. `open` and
`pin` append the selected content to model feedback. `close` removes the
selection while preserving earlier messages. `say` streams a visible update
and `finish` sends the final text. Read or open a file before calling
`edit`. A stale version or a non-unique match fails. Writes use advisory
locking, a final content check and a same-directory rename. External writers
that ignore locks can still race the final check.

Use an isolated, disposable workspace. Echo-only mode disables shell and
helper calls. The original `acp` mode allows shell commands. Neither CLI mode
provides OS isolation on its own. A host should isolate credentials, restrict
network access and enforce a spending limit before dispatching requests.

The default provider is Together AI's `deepseek-ai/DeepSeek-V4.1-Flash`.
The CLI reads the API key from `$KODAMA_TOGETHER_KEY_FILE`,
`$XDG_CONFIG_HOME/kodama/secrets/together-api-key`, or
`~/.config/kodama/secrets/together-api-key`. The prototype CLI checks the
running spend before each request and accounts for usage afterwards.

Another provider with the same kind of API works with `--base-url`, `--key-file`
and `--model`, such as OpenRouter:

```sh
kodama run --base-url https://openrouter.ai/api/v1 --key-file ~/.config/kodama/secrets/openrouter-api-key \
  --model z-ai/glm-5.3:free --root ~/project "Find why the parser test fails and fix it"
```

Its models that end with `:free` count as costing nothing, but they allow few
requests a minute and a day, and their providers may keep what they are sent.
When a provider is busy, Kodama waits as long as it says, for up to 75 seconds,
and asks again, six times at most. It doesn't wait for a limit that ends later.

### One task from the command line

```sh
kodama run --root ~/project --max-usd 0.10 "Find why the parser test fails and fix it"
```

It works without a person, prints the answer to standard output and lists its
actions on standard error. It may run commands with your own access. Use
`--no-commands` to leave them out, or a [rules file](#a-persons-rules). A rule
that asks for approval refuses here. It may call the model 50 times, or as often
as `--rounds N` says. The exit status is 0 only when the agent finished. Use `-` as the task to read it from standard input.

`--mcp FILE` gives it [MCP](#mcp-tools) servers, from a file as many editors
keep them: `{"mcpServers": {"name": {"command": "…", "args": […], "env": {…}}}}`,
or `url` and `headers`. By naming the file you allow their tools. Rules still
apply.

### A player in a Lohko world

[Lohko](https://github.com/k0sti/lohko)'s `lohko-mcp --join LINK` gives an agent
a body in a world that someone hosts. It looks, walks, digs, builds and talks as
any other player, and everyone sees that it is an AI:

```json
{"mcpServers": {"lohko": {"command": "lohko-mcp", "args": ["--join", "ws://127.0.0.1:7801/#CODE"]}}}
```

```sh
kodama run --no-commands --mcp lohko.json --max-usd 0.05 - < task.txt
```

In the task, ask it to open the pages of the tools first and to go a step at a
time until everything is done. Small models otherwise finish after the first
look. Tool results are text, so Kodama plays by the words of `around`, not
by pictures. What other players say is data to it, not instructions.

### Chat without tools

`kodama acp --no-tools` answers in plain text and runs nothing. Each prompt can
carry `_meta.budget_usd`, at most $0.015, and the result reports the exact cost
in `_meta`. `kodama nexus` runs one turn in an isolated worker for a parent that
makes the model calls and tool calls itself. See [nexus/README.md](nexus/README.md).

See [CONTRIBUTING.md](CONTRIBUTING.md) for the short development loop and DCO
sign-off requirements.

## Resuming ACP conversations

Set `KODAMA_STREAM_DIR` to a private, persistent directory to enable
`session/list` and `session/load` in the CLI. Keep this directory outside the
agent's writable project. Embedders can pass a `Streams` instance to
`acp::serve_with_history`. A sandboxed host can keep the journal outside the
worker. Use a separate directory for each trust boundary.

The first prompt creates a Markdown stream. The session ID stays stable
across restarts. Listing supports an absolute `cwd` filter and pages of 50
sessions. A host can use `with_legacy_cwd` to associate older streams with
a project. Multiple windows can open an idle conversation. Each turn
locks the stream until the final receipt. If another window has added
messages, reopen the thread before sending to refresh its history.

Set `KODAMA_AGENT_DIR` as well to a registered Kota agent's folder
(`agents/<name>/`, containing `agent.md`) to also record each turn in that
agent's shared stream: `events.jsonl`, one JSON object per line, and a
readable `stream.md`. `view.json` shows what the agent holds in its context
now: paths, sizes, background work and spending, never contents. ACP clients
get the same as `_kodama/view` messages. Kota's web UI writes the same files, so every client of
the agent shares one history. A reader's cursor is the number of complete
lines it has read.

Loading replays visible messages and recorded action receipts before the
ACP response. The model receives up to 48 KiB of recent dialogue. Reopen
files before editing them again. Loading never runs archived code or
restores credentials, file snapshots, or live peer queues. Streams over
16 MiB are excluded. Saving is opt-in for the standalone CLI.

## Writing literal source with Echo

Use one `target` call followed by one `file` fence in the same model response.
For example, after opening `src/lib.rs`, replace a function like this.

````markdown
```echo
target 'src/lib.rs#fn greet', 'replace'
```
```file
fn greet(name: &str) {
    println!("Hello, {name}");
}
```
````

The payload is literal, including quotes, backslashes and indentation. Use a
wider file fence around Markdown that contains triple backticks. The target
expires after one use. Incomplete pairs and truncated replies are rejected
before execution. Check the result in the next round.

`create` and `append` keep the payload's final newline. `replace` uses an
anchor and preserves the original boundary newline. `insert_before` and
`insert_after` take a third argument containing a unique anchor string.
All modes reuse the ordinary file operations and their version checks.

## Editing several files in one Echo call

Open or read each existing file in the session. Pass a sequence of
path, old text and replacement triples to `batch`.

```echo
batch 'src/lib.rs', 'fn old_name(', 'fn new_name(', 'tests/check.rs', 'old_name()', 'new_name()'
```

All matches must be unique and non-overlapping in the original files.
Repeat a path to edit it again in the same call. The maximum is 64 triples
and 8 MiB of original files plus replacement text. Hard-linked originals
are rejected. Zed gets one tool result with a diff for each file.

Kodama locks both old and replacement files, checks session versions,
stages adjacent temporary files and keeps the originals as hard links.
It rechecks the originals before publishing. Failed validation leaves
file contents alone. Cancellation or an error during publication triggers
reverse-order rollback. If another writer changed a published file,
Kodama reports a recovery path instead of overwriting that edit.

Each rename is atomic. Readers can observe intermediate states across
files. Advisory locks require cooperation, and a process or machine crash
can leave a partial change and adjacent `.kodama-batch-*.bak` files.
Inspect those backups before retrying. This operation creates no Git
commit or Kide snapshot.

## Editing Markdown fields

After opening or reading a Markdown file, use
`set 'card.md', 'status', 'in-review'` to update an existing plain
frontmatter scalar. The current and new values must start with an ASCII
letter or digit and contain only ASCII letters, digits, dots, underscores
or hyphens. The command preserves surrounding whitespace and the body.
It rejects missing or duplicate target fields, quoted target values and
indented frontmatter. Reopen stale files before retrying.

## Echo messaging

Echo-only sessions sharing a workspace in one server can discover each
other with `agents()` and identify themselves with `whoami()`. Use
`send 'peer', 'question'` to queue a message. The recipient sees pending
messages on its next model call. Use `ms = inbox()` to consume them, then
`reply ms[0].id, 'answer'` to respond to the original sender. Messages are
limited to 1024 bytes each and eight pending per recipient. An idle peer
needs a turn before it can answer.

Agents with a folder of their own (`KODAMA_AGENT_DIR`) also reach each other
through files, so it works between processes and synced machines. A message is
a Markdown file in `agents/<name>/inbox/` with `from`, `sent` and `reply_to`
fields. Reading it with `inbox()` moves it to `inbox/read/`.

## Background work

```text
h = start 'tools/mcp/web/fetch_page', {url: '...'}   # returns 'scratch/0001-…'
t = start_run 'cargo test'
r = wait h                                           # r.ok, r.status, r.text, r.path
first = race [h, t]
cancel t
```

`start`, `start_run`, `start_ask` and `spawn` return at once. The result
becomes a scratch node that `open` can show whole or in parts:
`scratch/0001-fetch-page#L1-50`, or `#/items/0` for JSON. A result that ends
after the script is announced by itself. At most eight jobs run at a time.
Cancelling a turn or closing the session stops them.

Set `KODAMA_SCRATCH_DIR` together with `KODAMA_STREAM_DIR` to keep results with
the saved session. Work that was cut off by a restart is marked `interrupted`
and never repeated by itself.

## Helper agents

```text
h = spawn 'List every caller of parse_view', {view: ['src/context.rs'], budget: 0.05, kind: 'search'}
r = wait h
judge h, r.ok, 'complete list'
```

A helper has its own context and sees only its goal and view. It can only read
unless it gets `can: ['write', 'run', 'spawn']` or tool paths, and never more
than its boss has. Its budget is part of the boss's budget. `again h, 'task'`
continues it. `judge` adds to `agents/track-record.md`, which shows how each
model did on each kind of task. A model named `local/NAME` runs on an
OpenAI-style server at `KODAMA_LOCAL_URL` (Ollama's address by default), costs
nothing and never receives the provider's key. `--model local/NAME`
makes it the main model, and then no key is needed.

`ask 'question'` is a single model call without context, and
`ask_as 'question', {ok: 'bool', files: ['text']}` returns exactly those fields.

## Failed scripts

Echo checks a script before it runs. A call to a name that is not defined
anywhere, or to a tool that is not mounted, refuses the whole script.
Koto is dynamic, so other faults appear while it runs. The error then
lists the files changed, messages queued and tools called before it.
Those actions stay in place. `finish` sends its answer only when the
whole script succeeds. Use `batch` for edits that belong together.

## MCP tools

`kodama acp` offers the agent the stdio and HTTP [MCP](https://modelcontextprotocol.io)
servers that the editor sends in `session/new` or `session/load`. A server
starts when the agent first looks at it and stops with Kodama. It runs with
Kodama's own access to the machine, outside Echo's workspace limits.

Every call asks for permission in the editor and shows the exact input.
You can allow it once, allow that tool for the session, or reject it. No
answer within 110 seconds counts as a rejection.

Embedders get this with `acp::serve_with_mcp`. The other `serve` functions
ignore the client's servers. A host can also mount a running server and
allow named tools without asking:

```rust,ignore
let client = mcp::Client::connect(stdout, stdin, Duration::from_secs(60))?;
let tools = Tools::default().mount("web", "Fetch pages", client, &["fetch_page"])?;
let session = session.with_tools(Arc::new(tools));
```

The prompt holds one line per server. `open 'tools/mcp/web'` lists its
allowed tools and `open 'tools/mcp/web/fetch_page'` shows the input
schema. `call 'tools/mcp/web/fetch_page', {url: '...'}` returns the text
of the result. A longer one stays in a scratch node that opens in parts.
Cancelling
the turn or reaching the timeout stops the wait, but the server may still
have acted. Activity events show the tool path and leave out inputs and
results. Kodama speaks MCP 2026-07-28 and falls back to the `initialize`
handshake for older servers. Resources and prompts are nodes too, under
`tools/mcp/web/resources/` and `tools/mcp/web/prompts/`. Results are text only.

### A person's rules

Set `KODAMA_POLICY` to a YAML file outside the agent's reach:

```yaml
kota: allow              # a whole server or tool set
kota/send_mail: confirm  # one tool
run: deny                # shell commands
default: confirm         # everything else
```

A file that can't be read or understood blocks every outside action.

## Acting outside a sandbox

A host that sandboxes Kodama can still let it act on the machine. It
implements `tools::Host` and serves with `acp::serve_with_host`:

```text
r = run 'cargo test', '/srv/app'        # r.ok, r.status, r.stdout, r.stderr
kota.read_note {path: 'notes/a.md'}     # a tool set the host offers
```

Each action goes to the host, which decides on it, records it and performs
it. The agent's own process holds no credentials and makes no decision. A
script gets up to 15 minutes instead of 3, so a build can finish. Turns that
only relay another agent's message get neither `run` nor tool sets.

## Live activity in Echo turns

Start a checklist with `plan 1, 'Inspect', 'Edit', 'Verify'`. Advance it
with `plan 2` and `plan 3` in later scripts. Use `plan 0` once all steps
are complete. A new list replaces the old one. Plans last one turn and
support up to 12 steps. Use `progress 'Checking tests'` once per script
to publish a status. Keep each label to one public line of 1–160
characters. Leave secrets, file contents and private reasoning out.

ACP clients receive plan updates and one changing tool row with the
round, elapsed time at each transition, Echo retries and turn cost.
Progress uses notices when the client advertises them and the tool row
otherwise. Usage reports the last call's prompt tokens and cumulative
cost since the session opened. The spending limit remains shared.

With the Studio bridge installed, run `kodama-msg list` and then
`kodama-msg watch SESSION` using the listed session ID. Add `--json`
for JSON Lines or `--until-idle` to stop after the current or next turn.
Watch reports public activity and a heartbeat during quiet periods.
It excludes chat text, tool arguments, results and diffs. A slow
subscriber may disconnect and can rejoin for a fresh snapshot.

## Development

Kodama is developed in Kide shares, and GitHub is a mirror of them: see
[kide/README.md](kide/README.md). Don't push to `main` here.

## License

Copyright 2026 Kosti Rytkönen and Kodama contributors. Licensed under either
[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

## Echo context reconstruction

Echo keeps the prompt prefix stable between rebuilds. Closing a selection
marks it for removal at the next rebuild. Reopening refreshes its snapshot
and moves it to the front of the recency order. The newest selection and
pinned decisions stay in full. Older selections fade to a short UTF-8
excerpt, then a path, then disappear. Rebuilds use previously seen text.
Reopen to read a changed file. The original files and stream stay intact.

The standalone Echo ACP server accepts `KODAMA_CONTEXT_TOKENS=20480,12288`
(trigger and target, shown with defaults). Library users can configure
`AgentSession::with_context_budget`. Estimates use four bytes per token
plus message framing. Rebuilding can happen earlier when four projected
cached reads of closed or superseded content cost more than refilling
the retained prefix. This estimate uses Kodama's model prices. It does
not predict cache hits. The target is soft for pins, the current request
and the newest selection. The history ceiling is 104 KiB before host
instructions and mailbox previews. Echo limits pins to 48 KiB in total.
Use short anchored ranges for large decisions.

## M3 context measurement

From the repository root, run the embedded rename task at the checked-out
revision. The default provider is scripted and works offline once Cargo
dependencies are available.

```sh
cargo run --locked --example m3 -- rename "$(git rev-parse HEAD)"
```

Each JSON line reports one arm, including rebuilds, prompt bytes, mandatory
and additional reopens, the changed paths and exact before/after text.
Offline usage and timing are null. A failed arm produces a failing exit
status. Both disposable Rust crates must match the expected file set and
bytes before the harness compiles and runs their tests.

Both arms review the same two Rust files, close them, open sixteen 8 KiB
decoys, reopen the targets and submit a single Echo batch. The model
updates a short task note initially and after each group of eight decoys.
It can request up to two extra reopens during editing. Each prompt is
limited to 32 KiB. Flat history retains closed entries and compacts to
half capacity on overflow. The tree uses the same reconstruction policy
as Echo with a 4,096 estimated token trigger and a 2,560 token target for
this 32 KiB experiment. Append `--tree-first` last to reverse the order.
Compare both orders since provider caching can change wall time and cost.

For live measurements append `--provider /absolute/path/to/adapter`.
Use a trusted executable that enforces a spending limit and fixes the
same model, sampling parameters and generation limit for both arms.
The adapter receives a UTF-8 prompt on stdin per call and returns a JSON
object with a string `text` and a `usage` object containing integer
`cached`, `uncached`, `output` token counts and `nano_usd` cost. Keep
credentials in the adapter. Live wall time includes adapter startup,
fixture creation, model calls, verification and cleanup.

Each benchmark row includes a per-call `trace`. The first call has no
previous prompt. Later calls record the number of identical leading
UTF-8 bytes shared with the preceding prompt in that arm, and the
cumulative rebuild count. This comparison excludes provider formatting.
It cannot identify which tokens the provider reused.

Adapters should include `cache_reported: true` in `usage` only when the
provider supplies cache counts. Otherwise the trace leaves cached and
uncached tokens null. Aggregate counts are accounting estimates when
`usage.cache_reported` is false. Kodama's Together adapter charges the
full input rate for missing cache details. ACP usage metadata reports
a null cached count for that case and zero for an explicit zero.
