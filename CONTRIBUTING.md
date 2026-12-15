# Contributing to Kodama

Kodama is an early prototype in the design phase. Open an issue before a large
change so it can be shaped with the roadmap and engine/host boundary in mind.

## Build and test

```sh
nix develop           # stable Rust, Cargo, clippy, rustfmt, rust-analyzer
cargo build --locked
cargo test --locked   # the small pre-commit gate
```

Without Nix, use stable Rust. While working, run only tests for the code you
change. Keep tests small and fast; discuss expensive suites before adding them.
CI checks formatting, clippy and tests:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## Code and scope

- Start with one crate; split only when a second consumer needs it.
- Keep the engine independent of Kota; Kide sync is optional.
- Prefer concise Rust and few dependencies. Discuss new dependencies in an issue.
- Add a failing test first for a non-trivial behavior change.
- Keep real user data, credentials and private paths out of the repository.
- Update public documentation when behavior or milestone scope changes.

## Commits and sign-off

Use one change per commit and a conventional message (`feat: …`, `fix: …`,
`docs: …`). Run the small build/test gate before committing.

Kodama is licensed under either the Apache License, Version 2.0 or the MIT
license, at your option. Unless you explicitly state otherwise, any contribution
intentionally submitted for inclusion in Kodama by you, as defined in the
Apache-2.0 license, shall be dual licensed as above, without additional terms
or conditions.

Every commit carries a `Signed-off-by` line certifying the
[Developer Certificate of Origin](https://developercertificate.org): you wrote
the change or otherwise have the right to submit it under these licenses.
`git commit -s` adds the name and email from your git configuration:

```text
Signed-off-by: Your Name <you@example.org>
```

Agents must use their own identity and sign-off, never the owner's identity.
