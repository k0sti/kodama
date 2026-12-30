# Roadmap

Goal: an agent harness where context is a view onto a shared file tree,
cheaper and better than flat logs on long tasks, usable standalone and as a
Kota runtime. This is a prototype roadmap, not a release schedule.

Keep the project slim, measure early and keep the build/test loop short.

| Milestone | Done when |
|---|---|
| M0 — Project setup | Public repo with dual licensing, README, ROADMAP, CONTRIBUTING with DCO, Nix dev shell, one crate that builds and light CI. |
| M1 — Tree + renderer | A view file over a folder renders to compact text; Markdown and Rust open by heading/function (`path#anchor`); summaries come from `.summary` files. |
| M2 — Loop + file toolkit | An agent finishes a real small task with core operations: open injects, close marks, output targets, and `edit`/`set`/`batch` with version checks. One OpenAI-style provider supports local or external models and reports tokens and cache use. |
| M3 — Measure | The same long task runs with a flat log and Kodama; a table compares cached/uncached tokens, cost, wall time, re-opens and result quality. |
| M4 — Tools, MCP, messages | MCP servers supply `tools/` nodes with lazy schemas; calls produce scratch nodes, results can arrive asynchronously and inbox messages inject immediately. |
| M5 — Fading + cost rule | Fade levels apply at rebuilds; the cost rule controls rebuild timing using weights from M3 measurements. |
| M6 — Scouts + delegation | A parent agent spawns local scouts with goals and budgets, opens their result views and records their track record. |
| M7 — Kota host | Kodama runs as a Kota runtime: mounts follow space access, Kota operations use files and tool lines, each agent has its own connection and the agent UI shows its context tree. |

| M8 — Advanced Echo | Echo has a richer standard library, handles for background work, typed questions and one budget shared by helpers. |
| M9 — Kodama in Kide | Independent agents develop Kodama over Kide shares with signed snapshots, with a one-way mirror to GitHub. |
| M10 — Shared agent space | Two people with attached agents edit a personal and a shared space over Kide, including offline conflicts, roles and optional signatures. |

Order: M0 → M1 → M2 → M3. M4 and M5 can proceed in parallel after M3;
both feed M6, followed by M7. M0 to M6 and M8 are built. M7 is built on
Kodama's side. M9 is in use since 2026-12-30: agents propose Kide snapshots on
studio, and an integrator checks, merges and mirrors them to GitHub
([kide/](kide/README.md)). M10 has a demo that passes on one computer, with
scripted models ([kide/shared-space/](kide/shared-space)). Two real people with
real agents on two computers have not tried it yet.

## Later

| Item | Trigger |
|---|---|
| Vector embeddings / semantic filters | M3/M5 show agents wasting turns finding things. |
| Kota outbox files for verified messages and Questions | Kota adds support; until then use tool calls. |
| Kota agent roles on Kodama | M7 works for one real role. |
| Live voice agents | Kota live tools are mounted. |
