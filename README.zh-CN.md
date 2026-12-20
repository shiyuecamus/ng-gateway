<div align="center">
  <a href="https://github.com/shiyuecamus/ng-gateway">
    <img alt="NG Gateway Logo" width="215" src="https://i.postimg.cc/MTkKmT2b/image.png">
  </a>
  <br /><br />
</div>

<p align="center">
  <b>NG Gateway · 基于 Rust 的工业物联网边缘网关</b>
</p>

<p align="center">
  高并发 · 高吞吐 · 低时延 · 强可靠 · 可观测 · 可扩展
</p>

<p align="center">
  <a href="https://www.rust-lang.org">Rust 1.99.1</a> · Tokio 异步运行时 · 运行时可插拔南向驱动 & 北向插件
</p>

<p align="center">
  <a href="./README.md">English</a> · <b>简体中文</b>
</p>

---

---

<p align="center">
  <img alt="NG Gateway Web UI - Dashboard" width="900" src="https://i.postimg.cc/QMSmdkgX/ng-home.png" />
  <br />
  <br />
  <img alt="NG Gateway Web UI - Channel Observability" width="900" src="https://i.postimg.cc/2yMJFFbn/ng_channel.png" />
</p>

---

## 🌐 文档

- **官网文档**：[ng-gateway.com](https://ng-gateway.com)
- **快速开始（Docker）**：[安装 / 快速开始](https://ng-gateway.com/install/)
- **路线图**：[Roadmap](https://ng-gateway.com/guide/introduction/roadmap)

## ✨ Features

- **运行时可插拔的南向驱动（cdylib）**：支持安装 / Probe 探测 / 按需启用
- **运行时可插拔的北向插件（cdylib）**：支持安装 / Probe 探测 / 按需启用，并按 App 隔离 runtime
- **Backpressure-first 数据管线**：全链路有界队列 + 明确失败语义，避免无界堆积导致 OOM 与雪崩
- **协议内生批量规划（Planner）**：通过批处理读写减少 RTT 与设备压力（如 Modbus / S7 / MC）
- **可观测性**：Prometheus 指标（`/metrics`）+ Web UI + 实时快照（Monitor）
- **运行时调参与日志治理**：运行时调参 + per-channel/app 日志级别 TTL 覆盖

## 🎯 项目定位

NG Gateway 面向工业现场/边缘侧部署：在多协议设备与云/私有平台之间，提供高吞吐采集、可靠交付与可观测运维的网关底座。

典型场景：

- 多协议设备采集（PLC/电表/OPC UA 服务器等）→ 汇聚 → 上行到平台/消息系统
- 弱网/抖动下持续运行：可控重试/退避、背压隔离、明确失败语义
- 需要二开扩展协议/平台：通过驱动/插件扩展，尽量不改核心仓库

## 🚀 30 秒起跑

> 完整图文版请看文档：[快速开始](https://ng-gateway.com/install/)

```bash
docker run -d --name ng-gateway \
  --privileged=true \
  --restart unless-stopped \
  --stop-timeout 301 \
  -p 8978:5678 \
  -p 8979:5679 \
  -v gateway-data:/app/data \
  -v gateway-drivers:/app/drivers/custom \
  -v gateway-plugins:/app/plugins/custom \
  shiyuecamus/ng-gateway:latest
```

- **Web UI**：`http://localhost:8978/`
- **API**：`http://localhost:8978/api`
- **首次管理员凭据**：首次启动在受保护身份目录生成一次性凭据，具体 `bootstrap-admin.json` 位置见启动日志

## 🛠️ 从源码运行

[工程验证入口](ng-gateway-xtask/verification/README.md) · [架构规范](docs/architecture/engineering.md) · [发行资格](docs/release/qualification.md)

> 完整的开发工作流（`cargo xtask` / UI dev server / 代理联调）见文档：[本地开发](https://ng-gateway.com/dev/local-dev)

在仓库根目录：

IEC 61850 原件导入及对应测试需要通过完整 schema 能力探针的 XSD 后端。使用固定的 Rust 工具链、CMake 与目标 C 编译器构建校验器。下例适用于 Apple Silicon。Linux 请选择对应的 `aarch64-unknown-linux-gnu` 或 `x86_64-unknown-linux-gnu`。

```bash
cargo xtask package xsd --target aarch64-apple-darwin --output target/xsd-validator/aarch64-apple-darwin
export NG__GENERAL__ENGINEERING__VALIDATOR_PATH="$PWD/target/xsd-validator/aarch64-apple-darwin/xmllint"
```

该变量是已有 `[general.engineering].validator_path` 的环境配置入口，必须指向绝对路径；测试与宿主均实际执行 schema 正／反校验，旧系统后端不能自动替代。离线原包及明确交叉工具链的使用方法见 [Linux 打包说明](deploy/linux/README.md)。

```bash
# 构建后端 + drivers/plugins（开发期建议跳过 UI build）
cargo xtask build --profile debug --without-ui

# 仅首次在选定运行目录初始化空库。
cohort="$(cargo xtask cohort-dir --profile debug)"
"$cohort/ng-gateway-bin" --init-empty --config ./gateway.toml

# 启动或重新启动已安装的网关。
"$cohort/ng-gateway-bin" --config ./gateway.toml
```

启动 Web UI（开发期推荐 dev server + HMR）：

```bash
cd ng-gateway-ui
pnpm install
pnpm dev:antd
```

时间语义的原生端到端回归位于 `ng-gateway-ui/apps/web-antd/e2e/time-semantics.spec.ts`，覆盖监控、MQTT 和独立 OPC UA 读取。测试专用环境变量：

- `NG_TEST_NATIVE_ARTIFACT_DIR`：同批主程序、驱动和插件的发布目录。`pnpm test:e2e` 自动传入本次构建的目录。直接运行 Playwright 时，从项目根目录用 `cargo xtask cohort-dir --profile release` 解析已发布目录并设置该变量。
- `NG_TIME_OPCUA_PYTHON`：安装了固定版本 `asyncua==1.1.5` 的 Python 可执行文件绝对路径，供独立 OPC UA 参考客户端使用。
- `NG_MODBUS_REFERENCE_PEER`、`NG_IEC104_REFERENCE_PEER_BIN`：从仓库对应测试夹具及固定参考库构建的独立对端程序；缺少对端或 Python 环境时，这两条原生旅程明确跳过。
- Kafka/Pulsar 真实链路使用 `tests/e2e/fixtures/time-brokers.compose.yaml`：在项目根目录执行 `docker compose -f ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/time-brokers.compose.yaml up -d --wait`，测试结束执行相同命令的 `down`。实例只绑定本机回环地址，测试会停止并重启带专属标签的实例；请勿复用业务 broker。
- `NG_TIME_BROKER_PYTHON`：安装 `tests/e2e/fixtures/broker-time-requirements.txt` 中固定依赖的独立 Python 环境，包含 Kafka 默认 LZ4 压缩的解码器。配合 `NG_TIME_KAFKA_BOOTSTRAP=127.0.0.1:39092`、`NG_TIME_KAFKA_CONTAINER=ng-time-broker-kafka-1`、`NG_TIME_PULSAR_URL=pulsar://127.0.0.1:36650`、`NG_TIME_PULSAR_CONTAINER=ng-time-broker-pulsar-1`，扩展同一旅程，验证四种消息格式和 broker 离线期间的状态变化在恢复后仍保留原始时间。五项必须一起设置；全部未设置时仅运行原有 MQTT/OPC UA 旅程。
- broker 重启旅程固定南向首次断连后的状态，并为 Pulsar 配置 60 秒总关闭预算，以容纳测试机上的真实 JVM 重启。原生关闭仍必须收到 broker 确认；无 ACK 或超出预算时严格失败，不将断开连接当成确认成功。

## API JSON 入口

API JSON 契约在服务器构造时固定。`[web].management_json_bytes` 默认 `32768`，范围 `1024..=1048576`；`json_body_timeout_ms` 默认 `15000`，范围 `1..=300000`。对应环境变量为 `NG__WEB__MANAGEMENT_JSON_BYTES`、`NG__WEB__JSON_BODY_TIMEOUT_MS`。认证与 body 解析使用最初 API 入口时间，迟到的解析结果不能调用 handler。

物理控制资源使用 `general.control.max_request_bytes`，只有北向 app 配置的创建／更新使用 `general.northward.app_configuration.max_request_bytes`；身份权限与 IEC 工程保留各自资源限额及 count owner。超限返回 `413`，不支持的 JSON content type 返回 `415`，语法错误返回 `400`，原 JSON 读取期限超时返回 `408`；错误诊断不回显原始输入。这些边界本身不等于 decoder 分配峰值或聚合保留内存准入已经完成验证。

## 进程激活与退出

进程在激活后台工作之前保留唯一 supervisor。`[general].startup_timeout_ms` 默认 `120000`，合法范围 `1..=900000`；`shutdown_timeout_ms` 默认 `60000`，合法范围 `1..=300000`。对应环境变量为 `NG__GENERAL__STARTUP_TIMEOUT_MS`、`NG__GENERAL__SHUTDOWN_TIMEOUT_MS`。初始化、取消和回滚共用原始单调时间期限，不会自动开启替代尝试；完整进程 ready 后才开放 HTTP 入口。

退出时分别保留原始失败与数据库使用者的退出确认。只有实际 HTTP／stream 与 Gateway 使用者已经退出，且首次停止期限尚未过期，才能关闭数据库。未确认退出仍返回进程失败。

## 🧩 驱动 / 插件二开

- **南向驱动开发**：[南向驱动开发](https://ng-gateway.com/dev/driver-dev)
- **北向插件开发**：[北向插件开发](https://ng-gateway.com/dev/plugin-dev)

## 🧪 性能与基准

仓库提供 `ng-gateway-bench` 用于做基准测试与回归对比（建议在相同硬件与固定配置下对比）。

## 🗺️ Roadmap & 参与贡献

- Roadmap：[ng-gateway.com 路线图](https://ng-gateway.com/guide/introduction/roadmap)
- Issue / 讨论：建议在 GitHub 发起，并附上日志/指标/复现步骤

## TLS 材料准入

证书、CRL 与私钥文件按完整角色及数量准入。私钥文件必须只有一个未加密 PKCS#1、PKCS#8 或 SEC1 私钥；混合角色、未知块及块外非空白内容均拒绝。Web 材料限额独立于 HTTP body 限额：

```toml
[web.tls]
mode = "managed"
port = 5679
store = "./pki/web"
dns_names = ["localhost", "ng.local"]
ip_addresses = ["127.0.0.1"]

[web.tls.pem_limits]
max_encoded_bytes = 262144
max_der_block_bytes = 65536
max_der_total_bytes = 262144
max_certificates = 16
```

完整 encoded 文件限额为 1 KiB–1 MiB；单块 DER 至少 64 bytes 且不超过 encoded 限额。总 DER 限额介于单块与 encoded 限额之间；证书数为 1–64。环境覆盖依次为 `NG__WEB__TLS__PEM_LIMITS__MAX_ENCODED_BYTES`、`NG__WEB__TLS__PEM_LIMITS__MAX_DER_BLOCK_BYTES`、`NG__WEB__TLS__PEM_LIMITS__MAX_DER_TOTAL_BYTES`、`NG__WEB__TLS__PEM_LIMITS__MAX_CERTIFICATES`。私钥数量始终只能为一个。

身份锁忙、不完整文件对、不可读或空的原材料都会使 TLS 准备失败，已有材料保持原样。恢复原完整身份后再重试；启动不会把重新颁发 CA 当作恢复手段。

TLS 身份通过 `web.tls.mode = "disabled" | "provided" | "managed"` 显式选择。`provided` 从 `certificate` 与 `private_key` 指定的原文件读取身份，不写入原材料；`managed` 使用新的私有 store，不自动导入旧 CA 或 leaf 文件。保留既有身份时先选择 `provided` 并指向原证书和私钥；启用新的 managed 身份需要独立完成信任变更。旧 `web.ssl` 与 `general.ca_cert_path` / `general.ca_key_path` 字段会被拒绝。HTTP `web.port` 是独立监听配置，选择 TLS 身份不会关闭 HTTP。
