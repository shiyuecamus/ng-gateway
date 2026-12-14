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

## 浏览器验收

交互排查本地页面、查看布局和复现操作时优先用 Codex 内置浏览器。正式验收由 Playwright 执行并核对测试报告。Gateway 的采集、投递、完整浏览器套件和 `web-antd` 的 `test:e2e` 默认使用锁文件对应的 Chromium Headless Shell。运行时保持 `headless: true` 并省略 `channel`，指定 `chromium` 会切换到完整浏览器。

在 UI 依赖安装完成后，从主仓根目录安装一次。Linux CI 另加 `--with-deps`。缺少对应版本时安装该版本，禁止探测系统 Chrome 或自动回退。

```bash
pnpm --dir ng-gateway-ui/apps/web-antd exec playwright install --only-shell chromium
```

浏览器程序可复用 Playwright 的版本缓存。每次正式运行单独创建临时目录，隔离用户资料、下载和测试输出。每条用例使用新的非持久化 BrowserContext，不连接已有调试端口，不导入个人登录状态。通过、失败、超时或取消时只回收本次进程和临时目录。保留正式摘要，禁止按名称关闭浏览器或批量删除其他会话的文件。

仅在明确需要系统 Chrome 兼容性验证时，使用单次命令设置 `NG_PLAYWRIGHT_CHANNEL=chrome`。下例需要已构建的 Release 制品和上文的 UI、XSD 环境。兼容性结果单独报告，不替代正式验收。不要把该变量写入 shell 配置或 CI。

```bash
NG_TEST_NATIVE_ARTIFACT_DIR="$(cargo xtask cohort-dir --profile release)" \
NG_PLAYWRIGHT_CHANNEL=chrome \
  pnpm --dir ng-gateway-ui/apps/web-antd exec playwright test tests/e2e/user-page.spec.ts
```

## 系统与性能

```bash
python3.13 -B ng-gateway-xtask/tests/build_reference_peers.py --output target/reference-peers
export NG_GATEWAY_MODBUS_REFERENCE_PEER="$PWD/target/reference-peers/libmodbus-3.2.0-peer"
python3.13 -m venv target/reference-peers/python
target/reference-peers/python/bin/python -m pip install -r ng-gateway-xtask/verification/system/requirements.txt
cargo xtask verify system --suite all
cargo xtask verify browser
cargo xtask verify performance --suite all
```

`system` 支持 `foundation`、`lifecycle`、`collection`、`delivery`。生命周期需要 Linux 用户服务管理器。在 Linux 上直接使用本机管理器。单独记录 macOS 上的资格时，执行 `cargo xtask verify job system-lifecycle -- --systemd-machine <已运行的机器名>`。在 macOS 上，干净检出可以通过 `cargo xtask verify system --suite all --systemd-machine <已运行的机器名>` 选择 OrbStack Linux 虚拟机。此路径需要 Buildx、可读取工作区的 Linux 用户和 Python 3.11 或更新版本。工具会从同一对冻结提交构建匹配架构的 Linux 宿主和校验器，再执行四条独立的服务管理用例。缺少服务、机器或制品身份会使套件失败。采集和投递使用实际网关、独立对端、浏览器及 Broker。各套件运行条件不同，不能仅按测试数量互相替代。

`performance` 支持 `components` 和 `gateway`。限定 `--comparison` 的整机运行只覆盖指定对照。使用 `NG_GATEWAY_COMPARISON_RESUME_FROM` 恢复允许重测的生命周期固定变化时，同时指定新的 `NG_GATEWAY_CURRENT_WORKER_ROOT`。原始窗口、终端、锁文件、对端和制品身份必须可以重新核对。

## 独立架构验收

```bash
cargo xtask verify architecture --qualify
```

这条命令会重新构建并测试工作区，采集 Native 行为和 HIR 证据，检查 Clippy、UI 与契约，并执行架构和函数职责检查。它需要上述真实 UI、编译器源码、独立协议对端和容器环境。运行期间保持主仓和 UI 内容不变。结果写入 `target/architecture/current-results.json`，不能用于签收整机性能、外部系统或正式发行。

## 完整基础验收

```bash
cargo xtask verify bindings
cargo xtask verify engineering
cargo xtask verify foundation
cargo xtask verify foundation --recheck
```

完整流程先取得同源 Release、正式 Native 测试、编译上下文和 HIR 结果，再运行 `cargo xtask verify architecture --format json` 与 `cargo xtask verify architecture --format json --require-reviewed` 等入口。独立运行架构命令时，缺少本次证明会返回非零。`bindings` 只检查源码对应关系。`engineering` 执行六项共享检查，`foundation` 包含这六项和基础整机对照。两者择一执行。`foundation --recheck` 要求当次源码、工具链和嵌入 UI 与实测一致。

完整基础验收、四套系统、真实整机性能及 SDK 双平台验装分别签收。公开发布需单独授权。对照缺失、未执行的测试和跳过的任务不能生成通过结论。

## 分工与签收

运行 `cargo xtask verify browser` 前先完成当前检出的 `system --suite collection`，保留同一份 Native 制品。浏览器程序从 Cargo 事件选取 OPC UA 写入客户端，独立构建 Logix、MMS 和 TLS 对端，核对 IEC 命名空间来源。启动前用实际解释器核对 `system/requirements.txt` 和命名类型代理。该代理使用 pyasn1 0.6.4，独立生成关联参考向量的 0.6.1 环境单独维护。Playwright 先发现完整的 37 个文件、90 个旅程，再逐项核对 ID、源码、标题与唯一执行结果。缺项、重复、跳过、意外通过或重试均失败。

在干净检出上使用 `cargo xtask verify job <名称>` 记录本次命令、退出码、耗时、源码树、UI gitlink、锁文件、工具链、验证器和分项结果。Actions 自动提供运行标识与尝试次数。本地按批运行时，通过 `NG_GATEWAY_QUALIFICATION_RUN` 为整次执行设置唯一标识。各任务的制品清单和摘要必须来自同一次执行。

| 任务 | 覆盖范围 |
|---|---|
| `engineering` | Release、四种严格 Clippy、Native、HIR、UI 及六项基础门禁，包含基础 System |
| `system-lifecycle`、`system-collection`、`system-delivery` | 真实系统业务、独立协议栈、服务管理器 |
| `browser` | 与采集系统使用同一 Native 制品树的完整浏览器验收 |
| `components` | 状态、投递和编码的 37 个组件坐标，每个五轮 |
| `gateway-foundation`、`gateway-lifecycle`、`gateway-collection`、`gateway-delivery` | 四组独立的同机交替配对，按组保留基线修正与拒绝原因 |
| `sdk` | 在 `--` 后提供 SDK 本地验装参数，必须包含 `--local-archive`，禁止用此入口发布 |

零规则延迟按候选与基线的 p99 中位数比较，1.10 为优化目标。常规吞吐和适用的独立 Broker 确认各自保留至少 95%。基础与生命周期的三处历史限制保留 3、1、0 个原始有效对，当前仅报告候选实测。采集对照使用独立的修正基线，不继承这些限制。

同一执行批次只运行一次工程验证。它包含 Release、四种 Clippy 组合、两个合法 bench 测试和两个非法 feature 组合的指定拒绝。CI 将该任务验证过的 UI 树以同次工作流制品传给系统与测量任务，接收端重算归档 SHA-256 和树身份。主仓、子模块、三个锁文件、真实工作区字节、执行位及本次工具链共同参与签收。

常规推送执行工具、跨目标、契约夹具和工程验证。完整资格由主分支的手动工作流触发。整机任务使用 `ng-gateway-thermal` 组的独占 Linux x64 runner，要求所有在线 CPU 提供内核热节流计数器。工作流会在构建前读取计数器，测量时再次核对。对照不可与同机其他构建竞争资源。远端汇总要求上游全部成功，再执行 `cargo xtask verify signoff target/qualification` 复核 11 项证据。缺项、重名、取消、错版本和跨次拼接均不签收。
