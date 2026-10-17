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
  <a href="https://www.rust-lang.org">Rust 1.70+</a> · Tokio 异步运行时 · 运行时可插拔南向驱动 & 北向插件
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
  -p 8978:5678 \
  -p 8979:5679 \
  -v gateway-data:/app/data \
  -v gateway-drivers:/app/drivers/custom \
  -v gateway-plugins:/app/plugins/custom \
  shiyuecamus/ng-gateway:latest
```

- **Web UI**：`http://localhost:8978/`
- **API**：`http://localhost:8978/api`
- **默认账号**：`system_admin` / `system_admin`（建议首次登录后修改）

## 🛠️ 从源码运行

> 完整的开发工作流（`cargo xtask` / UI dev server / 代理联调）见文档：[本地开发](https://ng-gateway.com/dev/local-dev)

在仓库根目录：

IEC 61850 原件导入及对应测试需要通过完整 schema 能力探针的 XSD 后端。先用 Python 3、CMake 与本机 C 工具链构建固定校验器（下例为 Apple Silicon；Linux 使用相应 `aarch64-unknown-linux-gnu` 或 `x86_64-unknown-linux-gnu`）：

```bash
python3 scripts/build-xsd-validator.py --target aarch64-apple-darwin --output target/xsd-validator/aarch64-apple-darwin
export NG__GENERAL__ENGINEERING__VALIDATOR_PATH="$PWD/target/xsd-validator/aarch64-apple-darwin/xmllint"
```

该变量是已有 `[general.engineering].validator_path` 的环境配置入口，必须指向绝对路径；测试与宿主均实际执行 schema 正／反校验，旧系统后端不能自动替代。离线原包及明确交叉工具链的使用方法见 [Linux 打包说明](deploy/linux/README.md)。

```bash
# 构建后端 + drivers/plugins（开发期建议跳过 UI build）
cargo xtask build --profile debug --without-ui

# 运行（默认配置文件为 gateway.toml）
./target/debug/ng-gateway-bin --config ./gateway.toml
```

启动 Web UI（开发期推荐 dev server + HMR）：

```bash
cd ng-gateway-ui
pnpm install
pnpm dev:antd
```

时间语义的原生端到端回归位于 `ng-gateway-ui/apps/web-antd/e2e/time-semantics.spec.ts`，覆盖监控、MQTT 和独立 OPC UA 读取。测试专用环境变量：

- `NG_TEST_NATIVE_ARTIFACT_DIR`：同批构建的主程序及驱动、插件所在绝对目录；未设置时使用 `target/release`，避免并行验收互相覆盖制品。
- `NG_TIME_OPCUA_PYTHON`：安装了固定版本 `asyncua==1.1.5` 的 Python 可执行文件绝对路径，供独立 OPC UA 参考客户端使用。
- `NG_MODBUS_REFERENCE_PEER`、`NG_IEC104_REFERENCE_PEER_BIN`：从仓库对应测试夹具及固定参考库构建的独立对端程序；缺少对端或 Python 环境时，这两条原生旅程明确跳过。
- Kafka/Pulsar 真实链路使用 `e2e/fixtures/time-brokers.compose.yaml`：在项目根目录执行 `docker compose -f ng-gateway-ui/apps/web-antd/e2e/fixtures/time-brokers.compose.yaml up -d --wait`，测试结束执行相同命令的 `down`。实例只绑定本机回环地址，测试会停止并重启带专属标签的实例；请勿复用业务 broker。
- `NG_TIME_BROKER_PYTHON`：安装 `e2e/fixtures/broker-time-requirements.txt` 中固定依赖的独立 Python 环境，包含 Kafka 默认 LZ4 压缩的解码器。配合 `NG_TIME_KAFKA_BOOTSTRAP=127.0.0.1:39092`、`NG_TIME_KAFKA_CONTAINER=ng-time-broker-kafka-1`、`NG_TIME_PULSAR_URL=pulsar://127.0.0.1:36650`、`NG_TIME_PULSAR_CONTAINER=ng-time-broker-pulsar-1`，扩展同一旅程，验证四种消息格式和 broker 离线期间的状态变化在恢复后仍保留原始时间。五项必须一起设置；全部未设置时仅运行原有 MQTT/OPC UA 旅程。
- broker 重启旅程固定南向首次断连后的状态，并为 Pulsar 配置 60 秒总关闭预算，以容纳测试机上的真实 JVM 重启。原生关闭仍必须收到 broker 确认；无 ACK 或超出预算时严格失败，不将断开连接当成确认成功。

## 🧩 驱动 / 插件二开

- **南向驱动开发**：[南向驱动开发](https://ng-gateway.com/dev/driver-dev)
- **北向插件开发**：[北向插件开发](https://ng-gateway.com/dev/plugin-dev)

## 🧪 性能与基准

仓库提供 `ng-gateway-bench` 用于做基准测试与回归对比（建议在相同硬件与固定配置下对比）。

## 🗺️ Roadmap & 参与贡献

- Roadmap：[ng-gateway.com 路线图](https://ng-gateway.com/guide/introduction/roadmap)
- Issue / 讨论：建议在 GitHub 发起，并附上日志/指标/复现步骤
