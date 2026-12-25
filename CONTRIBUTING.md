# Contributing

## Local quality checks

Run the same deterministic checks used by CI before opening a pull request:

```bash
mise run ci
```

The underlying static-analysis entrypoint can also be run without mise:

```bash
bash scripts/static-analysis.sh
```

That gate runs formatting and Clippy with warnings denied. The deterministic test suite and package verification are available directly as:

```bash
cargo test --all-targets --all-features --locked
cargo package --locked
```

Install and run the dependency audit locally when changing dependencies:

```bash
cargo install cargo-audit --locked
mise run audit
```

For fuzzing, install the same pinned nightly toolchain and `cargo-fuzz` version used by CI:

```bash
rustup toolchain install nightly-2026-08-12
cargo install cargo-fuzz --version 0.13.2 --locked
mise run fuzz-ai-build
mise run fuzz-ai
```

See `docs/testing.md` for the test pyramid, fuzzing policy, and AI-specific testing guidance.

## Safety boundary

Changes that can mutate the filesystem require:

- explicit dry-run behavior;
- reversible execution unless a separately reviewed design says otherwise;
- isolated filesystem and database tests;
- documented failure and recovery behavior;
- no arbitrary shell command construction.

Do not test cleanup behavior against a real home directory or production filesystem.

Fuzz targets must operate on pure parsing/validation boundaries or isolated synthetic state. Reproduce any fuzz-discovered failure as a deterministic regression test before merging a fix.

AI-facing tests must treat model output as untrusted input. Required CI must not depend on a live model provider or grant model-controlled code mutation authority.

## Pull requests

Keep pull requests focused and describe:

- the user-visible behavior;
- safety and recovery implications;
- tests added or updated;
- known limitations and deferred work.

Use these exact job names from the CI workflow when configuring required checks for `main`.

- `Rust quality`
- `Dependency audit`
- `Fuzz harnesses`
- `Nix flake`

On pull requests, `Fuzz harnesses` builds all maintained fuzz targets. Coverage-guided fuzzing runs on a schedule or by manual dispatch.

The Linux bundle and binary distribution workflows run only on selected pull request paths. Keep those checks out of the requirements for every pull request while the path filters are in place. Release qualification still requires the Linux bundle check on the exact `main` commit.
