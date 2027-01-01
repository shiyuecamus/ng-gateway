# Conventional Commits Specification (`ng-gateway`)

All pull request titles and squash commits on `refactor/v1` and `main` MUST follow [Conventional Commits 1.0.0](https://www.conventionalcommits.org/). Reviewers check titles during Stage 0. The release design uses `semantic-pull-request` for title checks, `git-cliff` for release notes and `release-plz` for SDK versioning.

## Format

```text
<type>(<optional-scope>)[!]: <short imperative summary in English (<= 72 chars)>

[optional body explaining WHY, not just WHAT]

[optional footer(s): BREAKING CHANGE: ..., Closes #123]
```

## Allowed Types

| Type | SemVer Impact | Changelog Group | When to Use |
| :--- | :---: | :--- | :--- |
| `feat` | **Minor** | Features / 新特性 | User-visible new capability, protocol support, or API endpoint |
| `fix` | **Patch** | Bug Fixes / 问题修复 | Production bug fix or security vulnerability remediation |
| `perf` | **Patch** | Performance / 性能优化 | Measurable throughput, latency, or memory improvement |
| `refactor` | None | Refactoring / 架构重构 | Internal code restructuring with no behavior or API change |
| `docs` | None | Documentation / 文档更新 | Documentation, ADRs, comments, or `AGENTS.md` updates |
| `test` | None | *(omitted)* | Adding or fixing unit/integration/interop/E2E tests |
| `build` | None | Build & Packaging / 构建打包 | Cargo workspace, Dockerfile, nfpm, Helm, or Homebrew changes |
| `ci` | None | *(omitted)* | GitHub Actions workflows, Renovate, or lint configuration |
| `chore` | None | *(omitted)* | Dependency bumps (`chore(deps): ...`), tooling, housekeeping |
| `revert` | Patch | Reverts / 回滚 | Reverting a previous commit (include reverted SHA in body) |

- Append **`!`** after `<type>(<scope>)` AND add a **`BREAKING CHANGE:`** footer for any breaking change (**Major** bump after `1.0.0`).
- **Do NOT put emojis in commit prefixes** (e.g. write `feat(modbus): support FC02`, NOT `✨ feat: ...`); `git-cliff` renders clean formatting automatically.

## Recommended Scopes

- **Core crates**: `types`, `macros`, `spi`, `plugin-sdk`, `common`, `storage`, `core`, `web`, `bin`, `netd`, `iec61850-lint`, `xtask`
- **Protocols / Connectors**: `modbus`, `s7`, `mc`, `dlt645`, `cjt188`, `iec104`, `iec61850`, `dnp3`, `eip`, `opcua`, `thingsboard`, `opcua-server`, `pulsar`, `kafka`
- **Cross-cutting**: `proto`, `ui`, `security`, `deploy`, `deps`, `release`
