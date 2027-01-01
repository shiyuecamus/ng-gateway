# Contributing to ng-gateway

Read the [engineering guide](../AGENTS.md) and the relevant [architecture decisions](../docs/adr/).
They describe the v1 target. The [PR workflow](workflows/ci-pr.yml) defines the checks active today.

## Open a short-lived branch

Use trunk-based development. During the v1 redesign, both repositories integrate on `refactor/v1`.
Keep `main` releasable. Branch emergency 0.4.x fixes from `main` on `hotfix/0.4.x`.

1. Start with a clean checkout of the integration branch and its recorded submodule commit.
2. Create a short-lived branch for one independently verifiable change.
3. Target the same integration branch in your PR. Follow the [commit convention](commit-convention.md) for its title and squash commit.
4. Include the affected contracts, checks you ran, failures and any remaining migration work. Merge only after review and passing checks.

## Merge UI changes first

1. For an API change, update the UI consumer and generated types together once the OpenAPI exporter is available.
2. Merge the UI PR first. Verify the resulting commit is on the remote UI integration branch.
3. Update the gateway gitlink to that exact commit, then merge the gateway PR. Leave the gitlink unchanged for backend-only work.

## Verify Stage 0 locally

Use the [pinned Rust toolchain](../rust-toolchain.toml), cargo-deny 0.22.3 and cargo-nextest 0.9.154.
The [documentation check](../scripts/check-docs-hygiene.sh) uses Bash and the Python 3.9+ standard library.
Keep one persistent Cargo build directory at the repository root, `target/`. Never persist `CARGO_TARGET_DIR`.

Limit local Cargo builds to two jobs, including subprocesses. Nextest uses `--build-jobs` for compilation and `-j` for test threads.

```bash
export CARGO_BUILD_JOBS=2
./scripts/check-docs-hygiene.sh
cargo fmt --all -- --check
cargo deny check
cargo check --workspace --locked --all-targets -j 2
cargo nextest list --workspace --lib --build-jobs 2
cargo nextest run --locked --profile ci-pr --lib --build-jobs 2 -j 2 \
  -p ng-gateway-models -p ng-gateway-contracts -p ng-gateway-runtime
```

The PR suite runs fast library tests. Run the affected package's behavior tests as well.
Do not extend an advisory exception to make a build pass. Remove it when its dependency is fixed.
The PR workflow compares wildcard and duplicate declarations against the base commit.

## Follow the five v1 verification groups

Use the [five command groups](../AGENTS.md#4-golden-verification-commands) as their owners migrate.

1. Run formatting and supply-chain checks now. Strict workspace Clippy starts in S4.7. Include `cargo machete` for dependency changes.
2. Use nextest for unit and integration tests. Keep the local build limit above when running the full workspace.
3. Use `cargo xtask build --preset standard --without-ui` once the new build presets land.
4. In S4.5 and S4.6, regenerate OpenAPI types with `cargo xtask openapi export` and check drift with `cargo xtask openapi check`.
5. For UI changes, run `pnpm --dir ng-gateway-ui --filter @vben/web-antd run typecheck` and `pnpm --dir ng-gateway-ui test:unit`.
