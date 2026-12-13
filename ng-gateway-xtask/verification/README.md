# Gateway 工程验证

[工程规范](../../docs/architecture/engineering.md) · [构建与结果留存](../../docs/architecture/build-artifacts.md) · [发行资格](../../docs/release/qualification.md)

## 准备

采用 `rust-toolchain.toml` 固定的编译器和 Git 记录的 UI 提交，安装 Python 3.13、Node、pnpm、Docker Compose、Helm、Ruby、系统 C/C++ 工具链与 protoc。开发机使用仓库默认构建目录。

```bash
export CARGO_BUILD_JOBS=2
pnpm --dir ng-gateway-ui install --frozen-lockfile --ignore-scripts
pnpm --dir ng-gateway-ui run postinstall
pnpm --dir ng-gateway-ui run build:antd
cargo xtask stage-ui --dist-dir ng-gateway-ui/apps/web-antd/dist --out-dir target/e2e-ui
cargo xtask verify-ui --dir target/e2e-ui
export NG_UI_ARTIFACT_STORE="$PWD/target/e2e-ui"
export NG_UI_ARTIFACT_TREE="$(cat "$NG_UI_ARTIFACT_STORE/CURRENT")"
host="$(rustc -vV | sed -n 's/^host: //p')"
python3.13 scripts/build-xsd-validator.py --target "$host" --output "target/xsd-validator/$host"
export NG__GENERAL__ENGINEERING__VALIDATOR_PATH="$PWD/target/xsd-validator/$host/xmllint"
```

## 日常检查

```bash
cargo fmt --all -- --check
cargo test --locked -p ng-gateway-xtask
python3.13 -B -m unittest discover -s ng-gateway-xtask/tests
node --test ng-gateway-xtask/tests/*.mjs
cargo xtask verify contracts
cargo xtask verify schema
cargo xtask verify config
cargo xtask verify abi
cargo xtask sdk check
```

`contracts` 校验 Rust、HTTP、WebSocket 和方向性 Schema 生成的 TypeScript。`schema` 检查安装、完整性、同库恢复和查询计划。`config` 使用实际启动解析器及部署工具。它们都要求实际执行登记的测试。

## 系统与性能

```bash
python3.13 -B ng-gateway-xtask/tests/build_reference_peers.py --output target/reference-peers
export NG_GATEWAY_MODBUS_REFERENCE_PEER="$PWD/target/reference-peers/libmodbus-3.2.0-peer"
python3.13 -m venv target/reference-peers/python
target/reference-peers/python/bin/pip install asyncua==1.1.5 -r ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/broker-time-requirements.txt
pnpm --dir ng-gateway-ui/apps/web-antd exec playwright install chromium
cargo xtask verify system --suite all
cargo xtask verify performance --suite all
```

`system` 支持 `foundation`、`lifecycle`、`collection`、`delivery`。生命周期需要 Linux 用户服务管理器。在 Linux 上直接使用本机管理器。在 macOS 上，干净检出可以通过 `cargo xtask verify system --suite all --systemd-machine <已运行的机器名>` 选择 OrbStack Linux 虚拟机。此路径需要 Buildx、可读取工作区的 Linux 用户和 Python 3.11 或更新版本。工具会从同一对冻结提交构建匹配架构的 Linux 宿主和校验器，再执行四条独立的服务管理用例。缺少服务、机器或制品身份会使套件失败。采集和投递使用实际网关、独立对端、浏览器及 Broker。各套件运行条件不同，不能仅按测试数量互相替代。

`performance` 支持 `components` 和 `gateway`。限定 `--comparison` 的整机运行只覆盖指定对照。使用 `NG_GATEWAY_COMPARISON_RESUME_FROM` 恢复允许重测的生命周期固定变化时，同时指定新的 `NG_GATEWAY_CURRENT_WORKER_ROOT`。原始窗口、终端、锁文件、对端和制品身份必须可以重新核对。

## 独立架构验收

```bash
cargo xtask verify architecture --qualify
```

这条命令会重新构建并测试工作区，采集 Native 行为和 HIR 证据，检查 Clippy、UI 与契约，并执行架构和函数职责检查。它需要上述真实 UI、编译器源码、独立协议对端和容器环境。运行期间保持主仓和 UI 内容不变。结果写入 `target/architecture/current-results.json`，不能用于签收整机性能、外部系统或正式发行。

## 完整基础验收

```bash
python3.13 -B ng-gateway-xtask/verification/check.py --verify-bindings
python3.13 -B ng-gateway-xtask/verification/check.py --run
python3.13 -B ng-gateway-xtask/verification/check.py --require-complete
```

完整流程先取得同源 Release、正式 Native 测试、编译上下文和 HIR 结果，再运行 `cargo xtask verify architecture --format json` 与 `cargo xtask verify architecture --format json --require-reviewed` 等入口。独立运行架构命令时，缺少本次证明会返回非零。单独的 `--verify-bindings` 只能说明源码对应关系有效。

完整基础验收、四套系统、真实整机性能及 SDK 双平台验装分别签收。公开发布需单独授权。对照缺失、未执行的测试和跳过的任务不能生成通过结论。
