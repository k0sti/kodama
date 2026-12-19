# Kodama

A context-graph LLM agent harness: context as a view onto a shared file tree.

**Status: early prototype, design phase.** This repository contains the M0
project scaffold. The binary prints its version; the engine described below
is planned. See [ROADMAP.md](ROADMAP.md) for milestones and done-when criteria.

An agent opens and closes nodes in a tree of files. The harness renders its
view into model context. Unused nodes gradually fade; a cost rule decides when
rebuilding the context is worth the lost cache. Agents and people can share
the tree while keeping separate views.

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

## Engine and host

Kodama is a standalone engine over a folder tree. It will own views, rendering,
the agent loop, fading, file operations, parsers and an MCP client.

[Kide](https://github.com/k0sti/kide) is optional sync infrastructure for shared
files, history, change feeds and conflicts. A local directory should work without
it; any future Kide dependency belongs behind an optional feature.

Kota is one host: it can supply mounted folders and access rights, agent
lifecycle, provider configuration, messages and a context-tree UI. Kodama does
not depend on Kota. Host integration, provider adapters and MCP are future work.
Detailed design remains outside this repository; public implementation progress
belongs in the roadmap and issues.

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
cargo run --locked -- acp
```

By default, Kodama calls Together AI's `deepseek-ai/DeepSeek-V4.1-Flash` model,
reads the API key from `$KODAMA_TOGETHER_KEY_FILE`,
`$XDG_CONFIG_HOME/kodama/secrets/together-api-key`, or
`~/.config/kodama/secrets/together-api-key`, and enforces a hard `$1.00` total
spend cap in code.

See [CONTRIBUTING.md](CONTRIBUTING.md) for the short development loop and DCO
sign-off requirements.

## License

Copyright 2026 Kosti Rytkönen and Kodama contributors. Licensed under either
[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
