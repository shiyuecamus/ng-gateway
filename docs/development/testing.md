# 本地测试指南

在仓库根目录使用 [Rust 工具链](../../rust-toolchain.toml)。准备好 `cargo-nextest` 和 CI 指定的 `cargo-deny 0.22.3`。本机 Cargo 并行度限制为 2，沿用仓库根目录的 `target/`。

## 运行 S1.1 的工作区检查

```bash
export CARGO_BUILD_JOBS=2
cargo fmt --all -- --check
cargo deny --locked check
cargo check --workspace --locked --all-targets -j 2
cargo nextest list --workspace --lib --build-jobs 2
cargo nextest run --locked --profile ci-pr --lib --build-jobs 2 -j 2 \
  -p ng-gateway-models -p ng-gateway-contracts \
  -p ng-gateway-runtime -p ng-gateway-xtask
```

逐条检查退出码。保留依赖告警以便比较。`nextest list` 只列举库测试，`nextest run` 在这里执行四个包的库测试。查看 [nextest 配置](../../.config/nextest.toml) 确认过滤条件和重试策略。

## 单独检查 IEC 61850 模式

```bash
cargo test --locked -p ng-proto-iec61850 --test schema_smoke -j 2
```

检查 [schema_smoke.rs](../../ng-gateway-protocols/iec61850/tests/schema_smoke.rs) 的四组 SCL 和三组 NSD 测试。每组合法输入应通过，非法输入应返回对应的拒绝原因。引擎不可用会导致失败。打包阶段不再启动网关执行这些探针。

## 选择工程命令

| 任务 | 命令 |
|---|---|
| 本地构建，跳过前端构建 | `cargo xtask build --preset standard --without-ui` |
| 装配已有 web-antd 产物 | `cargo xtask stage-ui --dist-dir ng-gateway-ui/apps/web-antd/dist --out-dir ng-gateway-web/ui-dist` |
| 只读检查已选 UI 产物 | `cargo xtask stage-ui --check --out-dir ng-gateway-web/ui-dist` |
| 查看版本和打包参数 | `cargo xtask package version`、`cargo xtask package stage --help`、`cargo xtask package nfpm --help` |
| 检查协议对端状态 | `cargo xtask peers status` |

`openapi export` 和 `openapi check` 依赖后续 Web 阶段提供的 `ng-openapi-export`。S1.1 不以这两个命令作为验收条件。

## 准备独立测试进程

协议用例按[独立对端指南](../../tools/test-peers/README.md)选择 Compose 服务或本机产物。运行被忽略的用例时核对测试名称、实际执行数和协议响应。仅启动容器或匹配到零个用例都无法证明互操作成功。

需要校验器故障注入、Linux hostapd 或配额日志观察的测试，先在同一终端准备测试辅助程序。

```bash
cargo build --locked -j 2 -p ng-gateway-test-support --example gateway-fixture
export NG_GATEWAY_TEST_FIXTURE="$PWD/target/debug/examples/gateway-fixture"
NG_GATEWAY_TEST_FIXTURE_SHA256="$(shasum -a 256 "$NG_GATEWAY_TEST_FIXTURE" | cut -d' ' -f1)"
export NG_GATEWAY_TEST_FIXTURE_SHA256
```

重新构建后刷新摘要。程序仅供隔离测试使用。

运行 web-antd 工作簿导入、点位约束和节点导出用例时，在对应测试进程中指定以下独立的工作簿工具。

```bash
cargo build --locked -j 2 -p ng-gateway-test-support --example workbook-fixture
export NG_GATEWAY_VERIFICATION_PEER="$PWD/target/debug/examples/workbook-fixture"
NG_GATEWAY_VERIFICATION_PEER_SHA256="$(shasum -a 256 "$NG_GATEWAY_VERIFICATION_PEER" | cut -d' ' -f1)"
export NG_GATEWAY_VERIFICATION_PEER_SHA256
```

文档变更后另行执行 `./scripts/check-docs-hygiene.sh`。
