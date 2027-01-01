# 文档 13（下一阶段 P2 专项 Roadmap）：通用 MQTT v5 + Protobuf / Sparkplug B 3.0 北向插件、边缘断网续传 Store-and-Forward 与纯 Rust `rskafka` 演进路线图

> **文档定位**：`ng-gateway` 终极架构重构蓝图 · 下一阶段演进专项（**P2 Roadmap，本轮 Stage 0–6 不落地业务编码**）  
> **基准日期**：2026-12-31  
> **工作区基线**：`ng-gateway` 仓库根目录（只读架构设计，零代码改动）  
> **上游审计依据**：[维度 6：南北向驱动与工业协议栈审计](../reports/06-southward-northward-drivers-and-protocols.md)、[维度 12：拓展维度深度审计](../reports/12-architecture-extensions-ops-ui-observability.md)、[深潜专题 1：NSD CLI 与 ThingsBoard Checkpoint 拆出](../deep-dives/01-nsd-cli-and-thingsboard-checkpoint.md)

---

## 执行摘要（Executive Summary）

本轮核心重构（Stage 0–6）聚焦于“消除 30k+ LOC FFI/配额技术债、落地静态内置驱动与 gRPC-UDS 外部插件架构、完成 Axum 0.8 + SQLite WAL 底座升级以及 P0 工业协议现场缺陷根治”。在此坚实基座之上，本蓝图定义 `ng-gateway` 面向 **下一阶段（P2）** 的三大战略级北向与可靠性演进专项：

| 专项模块 | 归属阶段 | 核心战略目标 | 已锁定架构铁律（零偏差） |
| :--- | :---: | :--- | :--- |
| **模块 A：通用 `ng-plugin-mqtt`** | **P2**（Phase 2.1–2.3） | 填补全仓通用 **MQTT v5 + Protobuf / JSON + Sparkplug B 3.0（ISO/IEC 20237）** 空白，无缝对接自研 `ng` AIoT 平台与主流云/工业 Broker（EMQX / HiveMQ / VerneMQ / Mosquitto） | 底层锁定纯 Rust **`rumqttc-v5-next 0.35.0`**；标准/自定义模式下**高频遥测默认保留完整语义**（值 + 精确类型 + 质量位 + 源/收时间戳 + 新鲜度），`jaq-core 3.1.2` 承担自定义 JSON 重塑；Sparkplug B 3.0 原生按 ISO/IEC 20237 走数值 `alias` 紧凑 Protobuf 传输。 |
| **模块 B：边缘断网续传 Store-and-Forward** | **P2**（Phase 2.2–2.3） | 解决工厂弱网/断网数小时至数天时历史遥测永久丢失问题，满足能源抄表、碳排合规与新能源集控刚性诉求 | **零新增 KV 引擎（严禁引入 `redb`/`fjall`）**；首选自研**低写放大分段 WAL 环形文件**（WAF ≈ 1.1×，备选每 App 独立 SQLite WAL），与主配置库 `ng-gateway.db` 物理隔离于 `data/state/northward/<plugin>/app_<app_id>/buffer/`；按 App 开关 `latest_only \| disk_store_and_forward`，**在线零写盘快路径**，仅断网/背压溢写，重连令牌桶限速补传。 |
| **模块 C：纯 Rust `rskafka` 演进路线** | **P2**（Phase 2.3–2.4） | 破除 `ng-plugin-kafka` 对 C `librdkafka` + OpenSSL + `libsasl2` 的重型构建链依赖，解锁 ARM64/RISC-V/musl 零 C 依赖静态交叉编译 | 经 2026 生态核实，`rskafka 0.6.0` **尚不具备完全替换条件**（无 Kafka Consumer Group 协议、无 GSSAPI/Kerberos、无原生幂等生产者）；锁定 **Cargo Feature 双后端架构**（`kafka-pure-rust` 与 `kafka-rdkafka` 并行共存于统一 `KafkaTransportBackend` 抽象之后）。 |

> [!IMPORTANT]
> **本轮（Stage 0–6）强约束提醒**：虽然三大专项的完整编码实现排入 P2，但必须在 Stage 0–6 重构 `ng-gateway-spi`、北向插件运行时抽象、`data/state/northward/` 自治目录与 `jaq-core 3.1.2` 编解码底座时**一次性预留好精确 Trait、目录布局、序列化扩展点与配置 Schema 挂点**（详见[第四章预留点检查表](#42-本轮stage-06架构预留点强制检查表)），确保 P2 落地时**零破坏性变更、零数据库表重做、零 SPI 返工**。

---

## 第一章（模块 A）：通用 `ng-plugin-mqtt`（MQTT v5 + 自定义 JSON/Protobuf + Sparkplug B 3.0）详尽架构与分期 Roadmap

### 1.1 现网北向缺口实证与战略定位

根据全仓源码审计，当前北向协议栈在 MQTT 与二进制载荷维度存在 3 项结构性空白，直接制约网关接入自研 `ng` AIoT 平台与主流工业云/SCADA 生态：

1. **全仓无通用 MQTT v5 插件**：现网 [ng-gateway-northward/thingsboard/](../../../ng-gateway-northward/thingsboard/src/handle.rs#L1-L20) 是唯一基于 MQTT 的北向插件，其底层绑定 [Cargo.toml](../../../Cargo.toml#L483-L485) 的 `rumqttc-v4-next = "=0.34.0"`（**仅 MQTT 3.1.1**），且强耦合 ThingsBoard 私有 Gateway API（`v1/gateway/*`），无法面向 EMQX / HiveMQ / VerneMQ / Mosquitto / 工业统一命名空间（UNS）或 `ng` 平台提供标准 MQTT 5.0 通信。
2. **北向 Protobuf 编解码能力为零**：尽管根 [Cargo.toml](../../../Cargo.toml#L386-L387) 已引入 `prost = "0.14.4"`，但 [ng-gateway-northward-codec/src/payload/mod.rs](../../../ng-gateway-northward-codec/src/payload/mod.rs#L114-L143) 的 `UplinkPayloadConfig` 仅定义了 4 种 JSON 变体（`EnvelopeJson`、`Kv`、`TimeseriesRows`、`MappedJson`），全仓北向生产路径没有任何 Protobuf 载荷编码实现；ThingsBoard UI 甚至存在运行时必报错的伪 `protobuf` 选项（见[thingsboard/src/handle.rs](../../../ng-gateway-northward/thingsboard/src/handle.rs#L1-L40)及审计报告 06）。
3. **缺少工业 SCADA 互操作事实标准 Sparkplug B 3.0**：现代制造业与能源行业（Ignition SCADA、HiveMQ、EMQX、Kepware、Opto 22）已广泛采用 **Eclipse Sparkplug 3.0（国际标准 ISO/IEC 20237:2023）** 构建状态感知的 UNS 数据底座；缺少 Sparkplug B 原生支持将导致 `ng-gateway` 难以零集成对接海外及高端制造业 SCADA 生态。

因此，P2 规划新建独立内置北向插件 crate **`ng-plugin-mqtt`**（静态编译，支持 Cargo Feature `northward-mqtt` 及子特性 `sparkplug-b` 裁剪），作为 `ng-gateway` 对接 **`ng` 平台、通用 MQTT v5 Broker 与工业 Sparkplug B 3.0 SCADA** 的第一旗舰北向插件。

---

### 1.2 底层 MQTT v5 客户端选型对比与锁定决策（2026 生态实证）

结合 2026 年 Rust MQTT v5 生态调研与仓库基线（Tokio 1.53+、`rustls 0.23 + aws-lc-rs`、零 C 工具链交叉编译优先），对三大候选客户端进行硬核横评：

| 对比维度 | **`rumqttc-v5-next 0.35.0`**（含 `rumqttc-next` 门面） | **`ntex-mqtt 10.x`**（基于 `ntex 4`） | **`paho-mqtt 0.14.x`**（Eclipse 官方 Rust 包装） |
| :--- | :--- | :--- | :--- |
| **实现语言与交叉编译** | **100% 纯 Rust**，零 C 依赖，`aarch64-musl`/`riscv64` 一键编译 | 100% 纯 Rust | **包装 C 库 `paho-mqtt-c`** + OpenSSL + `cmake`，严重破坏零 C 依赖目标 |
| **异步运行时兼容性** | **原生 Tokio**，与主网关共享唯一多线程 Tokio Runtime，零额外运行时 tax | **绑定 `ntex` 自有单线程每核 Actor 运行时（`ntex-rt`）**，与网关 Tokio 生态割裂且需跨运行时桥接 | 内部起独立 C 回调线程 + Future 桥接，线程模型割裂 |
| **TLS 密码栈对齐** | 支持 `rustls`（`aws-lc-rs` / `ring`），与主仓 [Cargo.toml](../../../Cargo.toml#L389-L395) 的 `rustls 0.23 + aws-lc-rs` 100% 复用，无重复加密库 | `rustls` / `openssl`（但依赖 `ntex-tls` 栈） | 默认强依赖 OpenSSL / `openssl-sys` |
| **MQTT v5 核心特性完整度** | 完整支持 `Clean Start`、`Session Expiry Interval`、`Topic Alias`（`PublishProperties::topic_alias` + `set_topic_alias_max`）、`Payload Format Indicator`、`Content Type`、`Message Expiry Interval`、`Response Topic`、`Correlation Data`、`User Properties`、`Receive Maximum`、Reason Codes 与增强认证 `AUTH` | 完整支持 MQTT v5（强项在 Broker 服务端，客户端高层重连/会话持久封装较薄） | 完整支持 MQTT v5 |
| **持久化会话与手动 ACK** | 原生提供 **`SessionStore` Trait**（与现网 `thingsboard` 的 `rumqttc-v4-next 0.34.0` 一脉相承，含 `persistent_session_file_store_v5` 参考模式）及精细 `AckMode` 控制 | 无内置持久 `SessionStore`，需全量自研重传状态机 | 自带 C 侧文件持久化（难以与网关目录锁、损坏自愈与内存限额集成） |
| **团队学习与代码复用成本** | **最低**。可直接复用 `thingsboard` 中已验证的**双泳道调度（`Data`/`Reply`）**、**分包限流**与**本地单文件二进制原子 Checkpoint** 引擎 | 高（需维护两套异步框架心智模型） | 中高（需处理 C FFI 生命周期与构建链坑） |

**锁定选型结论**：明确锁定 **`rumqttc-v5-next 0.35.0`** 作为 `ng-plugin-mqtt` 的唯一底层客户端引擎，并在 P2 顺势抽提公共 `ng-mqtt-engine`（或内部共享模块）承接：
1. **双泳道优先级调度（复刻自 [thingsboard/src/handle.rs](../../../ng-gateway-northward/thingsboard/src/handle.rs#L130-L200)）**：`DeliveryLane::Data` 与 `DeliveryLane::Reply` 拥有独立信号量与队列窗口，保证遥测洪峰绝不饿死下行控制 RPC 响应；
2. **自治二进制原子会话检查点**：延续深潜专题 1 锁定方案，将 `rumqttc-v5-next::SessionStore` 落盘于 `data/state/northward/mqtt/app_<app_id>/mqtt_checkpoint.bin`（单文件二进制原子 `rename`，WAF ≈ 1.0×，完全不碰主配置 `ng-gateway.db`）；
3. **无锁路由分发器**：升级现网 [ng-gateway-sdk/src/mqtt/router.rs](../../../ng-gateway-sdk/src/mqtt/router.rs#L65-L160) 为编译期 Trie/前缀树路由器（消除现网 `RwLock<Vec>` 线性扫描）并透传 MQTT v5 `PublishProperties`（`response_topic`、`correlation_data`、`user_properties`、`message_expiry_interval`）。

---

### 1.3 MQTT 5.0 核心特性深度工程设计

在工业物联网高频采集与严格反控场景下，MQTT 5.0 绝不只是“换个协议版本号”，而是通过协议原生属性解决 MQTT 3.1.1 长期存在的**带宽浪费、过期指令误动、RPC 应答非标、链路背压失控**四大痛点。下表及后续小节给出全部 8 项特性的精确落地方案：

| MQTT v5 特性 | 协议报文与属性位 | 工业网关工程语义与默认配置 | 异常与边界护栏 |
| :--- | :--- | :--- | :--- |
| **1. `Clean Start` + `Session Expiry Interval`** | `CONNECT` Flags + Property `0x11` | **标准模式**：默认 `clean_start = false`、`session_expiry_interval = 3600s`（可配 `0`~`86400s`），支持短时网络抖动不断流。<br>**Sparkplug B 模式**：规范强制 `clean_start = true`、`session_expiry_interval = 0`（任何断连必须重走 `NBIRTH`/`DBIRTH`）。 | 检查 `CONNACK.session_present`：若预期恢复会话但 Broker 返回 `0`，立即触发本地 `mqtt_checkpoint.bin` 清理与订阅全量重建；配置 `scope`（Broker/ClientID/模式）变更时强制单次 `clean_start = true` 握手自愈。 |
| **2. `Topic Alias`** | `CONNECT`/`CONNACK` `0x22` + `PUBLISH` `0x23` | 面向 UNS 长层级 Topic（如 `factory/shanghai/line3/plc01/telemetry`），建立客户端→服务端 **LRU Topic Alias 映射表**，首条帧发完整 Topic + `alias = k`，后续高频帧仅发 `topic = ""` + `alias = k`。 | 严格遵守 `effective_max = min(local_cfg.topic_alias_max, connack.topic_alias_maximum)`；**每次 TCP 重连必须 100% 清空映射表重新注册**（MQTT 5.0 §3.3.2.3.4 硬规）；Sparkplug B 模式下 Topic 数有限且常需兼容老 Broker，提供显式开关（默认 `auto`：若 Broker 协商 `>= 16` 自动启用）。 |
| **3. `Payload Format Indicator` & `Content Type`** | `PUBLISH` `0x01` & `0x03` | - JSON 模式：`format_indicator = 1`（UTF-8），`content_type = "application/json"`；<br>- 标准 Protobuf：`format_indicator = 0`（Binary），`content_type = "application/x-protobuf; msg=ng_gateway.uplink.v1.UplinkEnvelope"`；<br>- Sparkplug B：`format_indicator = 0`，`content_type = "application/x-sparkplug-b"`。 | 接收下行时严格校验 `format_indicator`：若路由期望 JSON 但收到无效 UTF-8，直接走 `FailurePolicy` 拒绝并打指标，避免触发无谓解析分配。 |
| **4. `Message Expiry Interval`** | `PUBLISH` `0x02` | - **上行遥测**：按策略配置（如实时 `latest_only` 设 `60s`，断网补传 `Backfill` 设为剩余有效时长 `max_age - age`，避免陈旧遥测滞留 Broker）；<br>- **下行控制（关键安全！）**：平台发出的遥控/写点指令携带 `message_expiry_interval`（如 `10s`），网关入站时结合自身单调时钟计算 `effective_deadline = min(local_timeout, expiry_interval)`，**杜绝断网 10 分钟重连后一条过期“合闸/启动”指令滞后误动物理设备**！ | 若下行控制未携带 `message_expiry_interval`，强制叠加网关侧默认 `max_command_age_ms`（如 30s）与 `payload.timestamp` 偏斜保护；过期指令直接回写 `EXPIRED` 应答而不下发南向驱动。 |
| **5. `Response Topic` + `Correlation Data`** | `PUBLISH` `0x08` & `0x09` | 标准化同步 RPC / 写点 / 执行动作应答闭环（见下方详述与时序图）。平台在请求报文属性中指定任意回复 Topic 与二进制关联 ID，网关无需硬编码固定回复路径即可原样回传。 | 强制校验 `response_topic` 不含通配符 `+`/`#` 且命中可选白名单前缀（防止恶意 Broker/客户端构造 SSRF 式 Topic 放大攻击）；`correlation_data` 限制上限 `<= 256 B`。 |
| **6. `User Properties`** | `CONNECT`/`PUBLISH` `0x26` | 统一注入可观测与幂等元数据键值对：<br>- `ng-app-id`：应用 ID<br>- `ng-schema-version`：如 `ng.v1` / `spBv1.0`<br>- `ng-config-epoch` / `ng-session-epoch`：对齐 [SampleOrigin](../../../ng-gateway-models/src/sample/mod.rs#L121-L135) 防脑裂代次<br>- `ng-trace-id`：关联跨系统链路追踪<br>- `ng-replay`：`"true"`（仅模块 B 历史补传包携带）<br>- `ng-source`：南向通道/驱动标识（可选，低频开启） | 为控制高频遥测报文头开销，支持配置 `user_properties_profile = "minimal" | "standard" | "full"`；`minimal` 仅在异常/补传/控制报文携带，`standard` 携带 `ng-schema-version` + `ng-replay`（若补传）。 |
| **7. `Receive Maximum`** | `CONNECT`/`CONNACK` `0x21` | 双向端到端背压流控：<br>- 客户端发给 Broker 的 `receive_maximum`（默认 `64`）限制下行未确认 QoS 1/2 控制指令并发数；<br>- 尊重 Broker 返回的 `CONNACK.receive_maximum`，自动将上行 `Data` 泳道有效 inflight 裁剪为 `min(cfg_inflight, broker_recv_max - reply_reserved)`。 | 永远为 `Reply` 泳道保留至少 `max(4, broker_recv_max / 8)` 个 inflight 配额（当 `broker_recv_max >= 8`），确保流控收紧时控制应答仍能顺畅回传。 |
| **8. `Shared Subscriptions`** | `SUBSCRIBE` `$share/{group}/{filter}` | 面向多网关高可用冷/热备组或云端水平扩展的批量管理指令，支持订阅 `$share/<group_name>/<topic_filter>`，由 Broker 负载均衡分发至组内唯一在线成员。 | 仅允许在显式启用 `shared_group` 的下行路由上生效；**Sparkplug B 3.0 规范禁止对 Edge Node 自身 `NCMD`/`DCMD` 使用共享订阅**（必须独占接收），配置校验器在编译期直接拒绝冲突组合。 |

#### 1.3.1 Topic Alias 自动协商与带宽收益估算

以典型离散制造 UNS Topic `enterprise/plant-east/workshop-02/line-04/cnc-machine-18/telemetry`（65 字节）为例，在 100 Hz 周期上报 80 字节紧凑 Protobuf 遥测帧的场景下：
- **未开启 Topic Alias**：每包有效负载 80 B + Topic 65 B + 固定/可变头 ~7 B = **152 B/包**；
- **开启 Topic Alias**：首包携带 Topic(65 B) + Alias(3 B)，之后所有包 Topic 为空字符串 `""`（0 B）+ Alias Property(3 B) = **90 B/包**，**单包带宽直降 40.8%**！在 4G/5G 物联网卡按流量计费场景下收益极为可观。

客户端维护定长 LRU 槽位表 `TopicAliasTable { max_alias: u16, forward: HashMap<Arc<str>, u16>, lru: VecDeque<(u16, Arc<str>)> }`：
- 当 `topic` 命中表项且该 alias 在当前连接已确认发送（QoS 0 发出即视为已注册；QoS 1/2 需等待注册首帧收到 `PUBACK`/`PUBCOMP` 后才切换为纯空 Topic + Alias，**杜绝首帧丢包导致 Broker 报 `0x94 Topic Alias Invalid` 踢断连接**！）；
- 当槽位满时按 LRU 淘汰最久未用 alias `k`，复用编号 `k` 并重新随完整 Topic 发送一次覆盖注册。

#### 1.3.2 基于 `Response Topic` + `Correlation Data` 的标准化下行控制应答闭环

```mermaid
sequenceDiagram
    autonumber
    participant Cloud as ng 平台 / 外部业务系统
    participant Broker as MQTT v5 Broker<br/>(EMQX / HiveMQ / Mosquitto)
    participant Plugin as ng-plugin-mqtt<br/>(Downlink Router + Reply Lane)
    participant Core as ng-gateway-core<br/>(broker_ingress 幂等 + Control)
    participant Driver as 南向协议驱动<br/>(Modbus / S7 / IEC104 / OPC UA)

    Cloud->>Broker: PUBLISH topic="ng/v1/gw-01/cmd/write"<br/>QoS=1, MessageExpiry=15s<br/>ResponseTopic="ng/v1/reply/svc-a/node-2"<br/>CorrelationData=<16B req_uuid><br/>UserProps={ng-trace-id, ng-idempotency-key}
    Broker->>Plugin: 投递下行 PUBLISH（携带完整 MQTT v5 Properties）
    Plugin->>Plugin: 1. 校验 MessageExpiry（未过期）与 ResponseTopic 白名单<br/>2. 解码 Protobuf/JSON -> WritePoint / Command<br/>3. 绑定 reply_target=(ResponseTopic, CorrelationData)
    Plugin->>Core: submit_downlink_ingress(WritePoint / Command)<br/>写入宿主 broker_ingress 幂等防重放表
    Core-->>Plugin: 返回持久化注册回执 IngressReceipt
    Plugin->>Broker: 手动发送 PUBACK（确认接单，防 Broker 重发）
    Core->>Driver: 路由至目标设备执行物理写点/动作<br/>（继承剩余 deadline = min(local_timeout, msg_expiry)）
    Driver-->>Core: 返回执行结果（成功 / 协议异常 / 超时）
    Core-->>Plugin: 下发 WritePointResponse / CommandResponse<br/>（通过独立高优 DeliveryLane::Reply 提交！）
    Plugin->>Broker: PUBLISH topic=<原 ResponseTopic><br/>QoS=1, CorrelationData=<原样回传 16B><br/>UserProps={ng-trace-id, ng-status="ok|error"}<br/>Payload=DownlinkControlResponse (Proto/JSON)
    Broker->>Cloud: 投递同步应答，通过 CorrelationData O(1) 唤醒等待 Future
```

> [!TIP]
> **降级兼容**：若旧版平台未携带 MQTT v5 `Response Topic`，插件自动回退到路由表配置的静态 `default_reply_topic` 模板（例如 `ng/v1/{{app_id}}/reply/{{device_name}}`），并将 `correlation_id` 写入载荷体中，实现平滑兼容。

---

### 1.4 双载荷模式架构设计

`ng-plugin-mqtt` 通过顶层模式枚举 `MqttProtocolMode` 清晰分离两类截然不同的北向生态诉求：
- **模式 1：`CustomV5`（标准/自定义协议模式）**：面向自研 `ng` AIoT 平台、公有云 IoT Hub 与企业自建 UNS；
- **模式 2：`SparkplugB3`（Eclipse Sparkplug B 3.0 / ISO IEC 20237 模式）**：面向工业 SCADA / MES / 跨厂商互操作平台。

#### 1.4.1 模式 1：标准/自定义协议模式（`ng_gateway.uplink.v1` Protobuf + 完整语义 JSON + `jaq-core 3.1.2`）

##### （1）高频遥测“完整语义默认保留”原则

与部分精简网关“默认丢弃质量位与时间戳来源”的做法不同，`ng-plugin-mqtt` 在标准模式下严格遵循**完整语义保真默认原则**，与现网 [PointSample](../../../ng-gateway-models/src/sample/mod.rs#L229-L265) 和 [DataTimestamp](../../../ng-gateway-models/src/sample/time.rs#L97-L108) 的工业证据链对齐：
- **每个采样点默认保留**：精确数值与类型（区分 `Int32`/`UInt32`/`Int64`/`Float32`/`Float64`/`Int128` 等全部 15 种 [DataType](../../../ng-gateway-models/src/value/data_type.rs#L8-L25)）、`SourceQuality`（`validity` + `test` + 可选原始 `RawQuality` 字节）、`Freshness`（`Unknown`/`Current`/`Recovering`/`Stale`）、`DataTimestamp`（源时标 / 网关接收时标 / 状态变更时标及其回退证据 `DataTimeFallback`）、`SampleUpdateKind`（`Observation`/`Freshness`/`SourceGap`）；
- **带宽优化不靠阉割语义，而靠二进制 Protobuf + Topic Alias + 批量打包**：在 Proto3 编码下，未设定的冷字段（如 `raw_quality`、`time_quality`、`protocol_time`）占据 **0 字节**；同时 `DeviceTelemetryBatch` 将同设备同批次共用的 `device_id`/`device_name`/`channel_name`/`origin` 提取到批次头，单点体积可比完整 JSON 压缩 **65%–80%**，兼得工业级证据保真与低带宽！
- 若客户对接第三方云平台确实需要特定扁平 JSON（如 `{ "temp": 23.5, "ts": 1735632000000 }`），显式配置 **`MappedJson`（`jaq-core 3.1.2`）** 显式声明裁剪与重塑规则，避免默认静默丢数据语义。

##### （2）自研 `ng_gateway.uplink.v1` 完整 `.proto` 契约草图（对齐 `ng` 平台与 `prost 0.14`）

该契约在 P2 放入 `ng-gateway-northward-codec/proto/ng_gateway_uplink_v1.proto`（由 `prost-build` 生成纯 Rust 零额外运行时结构体）：

```protobuf
syntax = "proto3";

package ng_gateway.uplink.v1;

// Top-level uplink envelope published over MQTT v5 / Kafka / Pulsar.
message UplinkEnvelope {
  // Wire schema version (fixed to 1 for v1 contract).
  uint32 schema_version = 1;
  // Gateway unique instance or configured edge identifier.
  string gateway_id = 2;
  // Northward application identifier inside the gateway.
  int32 app_id = 3;
  // Monotonic publish sequence within the app for gap detection.
  uint64 sequence = 4;
  // Gateway emission UTC timestamp in nanoseconds since Unix epoch.
  int64 emitted_at_ns = 5;
  // True when replayed from disk Store-and-Forward buffer (Module B).
  bool is_replay = 6;
  // Optional distributed trace correlation identifier.
  string trace_id = 7;

  oneof body {
    TelemetryBatch telemetry = 10;
    AttributeBatch attributes = 11;
    DeviceLifecycleEvent lifecycle = 12;
    AlarmEvent alarm = 13;
    DownlinkControlResponse control_response = 14;
  }
}

// Logical value type aligned 1:1 with ng_gateway_models::value::data_type::DataType.
enum DataType {
  DATA_TYPE_BOOLEAN = 0;
  DATA_TYPE_INT8 = 1;
  DATA_TYPE_UINT8 = 2;
  DATA_TYPE_INT16 = 3;
  DATA_TYPE_UINT16 = 4;
  DATA_TYPE_INT32 = 5;
  DATA_TYPE_UINT32 = 6;
  DATA_TYPE_INT64 = 7;
  DATA_TYPE_UINT64 = 8;
  DATA_TYPE_FLOAT32 = 9;
  DATA_TYPE_FLOAT64 = 10;
  DATA_TYPE_STRING = 11;
  DATA_TYPE_BINARY = 12;
  DATA_TYPE_TIMESTAMP = 13;
  DATA_TYPE_INT128 = 14;
}

enum QualityValidity {
  QUALITY_VALIDITY_UNKNOWN = 0;
  QUALITY_VALIDITY_GOOD = 1;
  QUALITY_VALIDITY_QUESTIONABLE = 2;
  QUALITY_VALIDITY_INVALID = 3;
}

enum Freshness {
  FRESHNESS_UNKNOWN = 0;
  FRESHNESS_CURRENT = 1;
  FRESHNESS_RECOVERING = 2;
  FRESHNESS_STALE = 3;
}

enum SourceTimeStatus {
  SOURCE_TIME_NOT_OBSERVED = 0;
  SOURCE_TIME_NOT_PROVIDED = 1;
  SOURCE_TIME_NOT_BOUND = 2;
  SOURCE_TIME_PARTIAL = 3;
  SOURCE_TIME_UNINTERPRETED = 4;
  SOURCE_TIME_INVALID = 5;
  SOURCE_TIME_PROVIDED = 6;
}

enum DataTimeOrigin {
  DATA_TIME_ORIGIN_SOURCE = 0;
  DATA_TIME_ORIGIN_GATEWAY_RECEIVED = 1;
  DATA_TIME_ORIGIN_GATEWAY_STATE_CHANGED = 2;
}

enum SampleUpdateKind {
  SAMPLE_UPDATE_OBSERVATION = 0;
  SAMPLE_UPDATE_FRESHNESS = 1;
  SAMPLE_UPDATE_SOURCE_GAP = 2;
}

enum AttributeScope {
  ATTRIBUTE_SCOPE_CLIENT = 0;
  ATTRIBUTE_SCOPE_SHARED = 1;
  ATTRIBUTE_SCOPE_SERVER = 2;
}

message RawQuality {
  string protocol = 1;
  bytes raw_bytes = 2;
  uint32 bit_len = 3;
}

message SourceQuality {
  QualityValidity validity = 1;
  optional bool test = 2;
  // Omitted on wire unless raw protocol bit preservation is enabled.
  optional RawQuality raw = 3;
}

message TimeQuality {
  QualityValidity validity = 1;
  optional bool clock_failure = 2;
  optional bool clock_not_synchronized = 3;
  optional bool leap_seconds_known = 4;
  optional bool summer_time = 5;
  optional bool substituted = 6;
  optional uint32 accuracy = 7;
  optional RawQuality raw = 8;
}

message DataTimestamp {
  // Effective UTC timestamp in nanoseconds since Unix epoch.
  int64 time_ns = 1;
  DataTimeOrigin origin = 2;
  SourceTimeStatus source_status = 3;
  // Present only when origin fell back from source clock.
  string fallback_reason = 4;
}

message SampleOrigin {
  string source_id = 1;
  optional uint64 config_epoch = 2;
  optional uint64 session_epoch = 3;
  optional uint64 source_epoch = 4;
}

// Lossless typed value preserving exact integer widths, binary, timestamp, and i128.
message TypedValue {
  DataType data_type = 1;
  oneof value {
    bool bool_val = 2;
    sint64 int_val = 3;         // Int8 / Int16 / Int32 / Int64
    uint64 uint_val = 4;        // UInt8 / UInt16 / UInt32 / UInt64
    float float32_val = 5;
    double float64_val = 6;
    string string_val = 7;
    bytes binary_val = 8;
    int64 timestamp_ms = 9;     // Timestamp (epoch ms; ns precision in sample timestamps)
    bytes int128_be = 10;       // Exact 16-byte big-endian signed i128
  }
}

message PointSample {
  int32 point_id = 1;
  string point_key = 2;
  // Absent when uninitialized or source observation carries no value.
  optional TypedValue value = 3;
  SourceQuality source_quality = 4;
  Freshness freshness = 5;
  DataTimestamp data_time = 6;
  optional int64 source_time_ns = 7;
  optional int64 received_time_ns = 8;
  int64 state_changed_at_ns = 9;
  optional TimeQuality time_quality = 10;
  SampleUpdateKind update_kind = 11;
}

message TelemetryBatch {
  int32 device_id = 1;
  string device_name = 2;
  string device_type = 3;
  string channel_name = 4;
  // Batch-level shared origin metadata to avoid per-point duplication.
  SampleOrigin origin = 5;
  int64 batch_ts_ns = 6;
  repeated PointSample samples = 7;
}

message AttributeBatch {
  int32 device_id = 1;
  string device_name = 2;
  string device_type = 3;
  AttributeScope scope = 4;
  SampleOrigin origin = 5;
  int64 batch_ts_ns = 6;
  repeated PointSample samples = 7;
}

message DeviceLifecycleEvent {
  enum State {
    STATE_UNKNOWN = 0;
    STATE_CONNECTED = 1;
    STATE_DISCONNECTED = 2;
  }
  int32 device_id = 1;
  string device_name = 2;
  string device_type = 3;
  State state = 4;
  string reason = 5;
  int64 occurred_at_ns = 6;
}

message AlarmEvent {
  enum Severity {
    SEVERITY_INFO = 0;
    SEVERITY_WARNING = 1;
    SEVERITY_MINOR = 2;
    SEVERITY_MAJOR = 3;
    SEVERITY_CRITICAL = 4;
  }
  int32 device_id = 1;
  string device_name = 2;
  string alarm_type = 3;
  Severity severity = 4;
  string message = 5;
  bool cleared = 6;
  int64 occurred_at_ns = 7;
  // JSON-encoded structured details map for extensibility.
  bytes details_json = 8;
}

// ===== Downlink Control Request / Response (MQTT v5 Response Topic + Correlation Data) =====

message DownlinkControlRequest {
  string request_id = 1;
  // Caller-owned durable business key for broker_ingress idempotency.
  string idempotency_key = 2;
  int64 issued_at_ns = 3;
  optional uint64 timeout_ms = 4;

  oneof action {
    WritePointCommand write_point = 10;
    DeviceActionCommand device_action = 11;
  }
}

message WritePointCommand {
  int32 point_id = 1;
  // Optional semantic lookup when platform addresses by device + point key.
  string device_name = 2;
  string point_key = 3;
  TypedValue value = 4;
}

message DeviceActionCommand {
  optional int32 device_id = 1;
  string device_name = 2;
  string action_key = 3;
  // Structured parameters payload (UTF-8 JSON).
  bytes params_json = 4;
}

message DownlinkControlResponse {
  enum Status {
    STATUS_UNKNOWN = 0;
    STATUS_OK = 1;
    STATUS_REJECTED = 2;
    STATUS_TIMEOUT = 3;
    STATUS_EXPIRED = 4;
    STATUS_DEVICE_OFFLINE = 5;
    STATUS_EXECUTION_ERROR = 6;
  }
  string request_id = 1;
  string idempotency_key = 2;
  Status status = 3;
  string error_code = 4;
  string error_message = 5;
  int32 device_id = 6;
  string device_name = 7;
  string target_key = 8;
  int64 completed_at_ns = 9;
  // Optional JSON-encoded return payload for action execution.
  bytes result_json = 10;
}
```

##### （3）完整语义 JSON 与 `jaq-core 3.1.2` 自定义 JSON 重塑映射

本轮核心重构已锁定淘汰存在 fork 债务的 `third-party/jmespath`，迁移至纯 Rust、线程安全、性能与表达力远超 JMESPath 的 **`jaq-core 3.1.2`**（配合 `jaq-std`、`jaq-json`）。在 `ng-plugin-mqtt` 模式 1 中，JSON 编码复用统一升级后的 `ng-gateway-northward-codec`，提供 4 个清晰档位：

1. **`EnvelopeJson`（完整语义默认）**：直接流式输出与上述 `UplinkEnvelope` 同构的完整 JSON（零中间 `serde_json::Value` 树分配，延续 [PayloadBuffer](../../../ng-gateway-northward-codec/src/payload/mod.rs#L33-L108) 有界流式写入）。
2. **`Kv` / `TimeseriesRows`（标准结构化快模式）**：按 `include_meta` 保留 `data_type`/`quality`/`freshness`/`data_time`。
3. **`JaqMappedJson`（`jaq-core 3.1.2` 任意重塑模式）**：
   - **配置期预编译**：App 启动或配置热更新时，使用 `jaq_core::load::Loader` + `jaq_core::Compiler::default().with_funs(...)` 将用户提供的 `jq` 表达式编译为不可变线程安全过滤器 `Arc<CompiledJaqFilter>`；语法错误在保存配置时即被 422 拦截，运行时零解析开销。
   - **示例（将完整语义网关遥测映射为某公有云或自定义 UNS 格式）**：
     ```jq
     {
       "device": .device_name,
       "ts": (.batch_ts_ms),
       "metrics": (.samples | map({
         key: .point_key,
         value: {
           "v": .value,
           "q": .source_quality.validity,
           "t": .data_time.time_ms
         }
       }) | from_entries)
     }
     ```
   - **安全与资源护栏**：由于 `jq` 语言支持递归与笛卡尔积展开，执行器必须对每次求值强制施加三重有界限制：
     - 最大输出字节数 `max_output_bytes`（默认 `256 KiB`，由有界 `PayloadBuffer` 硬拦截）；
     - 单次求值最大产出结果数 `max_outputs = 1`（或允许 `split_array` 模式最多展开 `<= 64` 条子消息）；
     - 最大求值时间/迭代步数上限（如 `max_eval_steps = 10_000`），防止配置错误写出死循环表达式拖垮北向 Worker。

---

#### 1.4.2 模式 2：Eclipse Sparkplug B 3.0（ISO/IEC 20237:2023）工业互操作模式

Eclipse Sparkplug 3.0 已正式通过 ISO/IEC JTC 1 PAS 流程成为国际标准 **ISO/IEC 20237:2023**。它通过在 MQTT 之上强制规定 **Topic 命名空间、状态管理（Birth/Death/STATE）、有序序列号与紧凑二进制 `sparkplug_b.proto` 载荷**，实现边缘网关与 SCADA/IIoT 平台的“即插即用（Auto-Discovery）”互操作。

##### （1）Sparkplug B 3.0 规范 Topic 命名空间与角色映射

| Sparkplug 概念 | `ng-gateway` 映射实体 | 完整 Topic 格式 | MQTT QoS / Retain 规范铁律 |
| :--- | :--- | :--- | :--- |
| **Group ID (`group_id`)** | 北向 App 配置项（厂区/车间逻辑分组） | — | 不得含 `+`、`#`、`/` |
| **Edge Node (`edge_node_id`)** | 当前网关 App 实例（EOE / Edge Node） | `spBv1.0/{group_id}/NBIRTH/{edge_node_id}`<br>`spBv1.0/{group_id}/NDEATH/{edge_node_id}`<br>`spBv1.0/{group_id}/NDATA/{edge_node_id}`<br>`spBv1.0/{group_id}/NCMD/{edge_node_id}` | `NBIRTH`/`NDATA`/`NCMD`：**QoS 0**（规范推荐，依赖 `seq` 丢包检测 + Rebirth 修复），`retain = false`；<br>`NDEATH`：作为 MQTT **LWT（Last Will and Testament）** 在 `CONNECT` 时注册，**QoS 1**，`retain = false`。 |
| **Device (`device_id`)** | 南向子设备（`device.device_name` 经规范转义） | `spBv1.0/{group_id}/DBIRTH/{edge_node_id}/{device_id}`<br>`spBv1.0/{group_id}/DDEATH/{edge_node_id}/{device_id}`<br>`spBv1.0/{group_id}/DDATA/{edge_node_id}/{device_id}`<br>`spBv1.0/{group_id}/DCMD/{edge_node_id}/{device_id}` | `DBIRTH`/`DDATA`/`DDEATH`/`DCMD`：**QoS 0**，`retain = false`。 |
| **Primary Host (`STATE`)** | 主 SCADA/平台应用状态（可选配置 `primary_host_id`） | `spBv1.0/STATE/{primary_host_id}` | 订阅 **QoS 1**；Sparkplug 3.0 规定载荷为 **UTF-8 JSON** `{"online": true, "timestamp": 1735632000000}`（取代 2.2 的纯文本 `"ONLINE"`/`"OFFLINE"`！）。 |

##### （2）Sparkplug B 3.0 完整生命周期状态机（Mermaid 图）

```mermaid
stateDiagram-v2
    [*] --> Disconnected

    state "CONNECT 建连准备" as PrepConnect {
        [*] --> LoadBdSeq: 从 data/state/.../sparkplug_meta.bin 读取并递增 bdSeq (0..255回绕)
        LoadBdSeq --> BuildWill: 构造 NDEATH LWT (仅含 metric bdSeq, QoS=1, Retain=false)
        BuildWill --> Handshake: MQTT CONNECT (CleanStart=true, SessionExpiry=0, Will=NDEATH)
    }

    Disconnected --> PrepConnect: SupervisorLoop 触发建连
    PrepConnect --> Subscribed: 收到 CONNACK (Reason=0x00)
    PrepConnect --> Disconnected: 建连/认证失败（指数退避）

    state "控制与主站状态订阅" as Subscribed {
        [*] --> SubCmd: 订阅 NCMD/# 与 DCMD/# (QoS=1)
        SubCmd --> CheckHost: 是否配置 primary_host_id?
        CheckHost --> SubState: 是 -> 订阅 spBv1.0/STATE/{host_id}
        CheckHost --> ReadyToBirth: 否（无主站约束模式）
    }

    Subscribed --> WaitingHostOnline: 配置了 primary_host_id 且尚未收到 online=true
    WaitingHostOnline --> BirthSequence: 收到 STATE JSON {"online": true, "timestamp": T}
    WaitingHostOnline --> Disconnected: 链路断开 / 取消
    Subscribed --> BirthSequence: 未配置 primary_host_id

    state "Birth 证书发布期 (原子不可打断)" as BirthSequence {
        [*] --> ResetSeq: 重置 payload seq = 0，分配确定性 metric alias (u64)
        ResetSeq --> PubNBirth: 发布 NBIRTH (seq=0, bdSeq=当前值,<br/>含 Node Control/Rebirth, Next Server, bdSeq, 网关自检指标)
        PubNBirth --> PubDBirths: 遍历所有当前在线南向设备，依次发布 DBIRTH<br/>(seq=1..N, 每点携带 name + alias + datatype + 初始值 + MetaData/Quality)
        PubDBirths --> [*]
    }

    BirthSequence --> OnlineActive: 全部 DBIRTH 发布完成

    state "稳态在线运行期 (OnlineActive)" as OnlineActive {
        [*] --> SteadyIO
        SteadyIO --> SteadyIO: 南向点位变化 -> 发布 DDATA<br/>(仅带 alias + datatype + timestamp + value + Quality, seq=(seq+1)%256)
        SteadyIO --> SteadyIO: 模块 B 断网补传包 -> 发布 DDATA<br/>(标记 metric.is_historical = true!)
        SteadyIO --> SteadyIO: 南向设备上线 -> 发 DBIRTH；南向设备离线 -> 发 DDEATH
        SteadyIO --> SteadyIO: 收到 DCMD -> 通过 alias/name 反查 point_id -> 投递 WritePoint/Command
    }

    OnlineActive --> BirthSequence: 收到 NCMD [Node Control/Rebirth = true]<br/>（先发 NDEATH 或按 3.0 规范递增 bdSeq? 注：Rebirth 沿用当前连接 bdSeq 重置 seq=0 重发 NBIRTH+DBIRTH！）
    OnlineActive --> WaitingHostOnline: 收到 STATE JSON {"online": false}<br/>（停止发 DATA，进入模块 B 断网缓冲等待主站恢复，随后发新 Birth）
    OnlineActive --> GracefulShutdown: 收到网关停机/App停止信号
    OnlineActive --> Disconnected: TCP 断线 / KeepAlive 超时<br/>（Broker 自动向订阅方广播预注册的 NDEATH LWT！）

    state "优雅停机 (GracefulShutdown)" as GracefulShutdown {
        [*] --> PubDDeaths: 为所有在线子设备发布 DDEATH
        PubDDeaths --> PubNDeath: 主动发布 NDEATH (携带当前 bdSeq)
        PubNDeath --> SendDisconnect: 发送 MQTT v5 DISCONNECT (Reason=0x00 Normal, 不触发 Broker LWT)
        SendDisconnect --> [*]
    }

    GracefulShutdown --> [*]
```

> [!IMPORTANT]
> **Sparkplug 3.0（ISO/IEC 20237）极易踩坑的 5 条强制规范铁律（TCK 必考！）**：
> 1. **`bdSeq` 与 `seq` 严禁混淆**：`bdSeq` 是 **Birth/Death 会话关联号（`Int64`/`UInt64`，0..255 循环，每次新 MQTT `CONNECT` 前加 1 并持久化）**，必须同时出现在该连接的 `NDEATH` LWT 与 `NBIRTH` 中，确保旧连接的延迟 `NDEATH` 不会误杀新连接；`seq` 是 **Payload 帧序号（`uint64`，0..255 循环）**，`NBIRTH` **必须强制为 `0`**，随后每条 `DBIRTH`/`NDATA`/`DDATA`/`DDEATH` 递增 1（`255 -> 0`），**仅 `NDEATH` 不包含 `seq`**。
> 2. **收到 `Node Control/Rebirth = true` NCMD 时**：不要断开重连也不要改 `bdSeq`（保持与当前连接已注册 LWT 的 `bdSeq` 一致！），只需重置 `seq = 0`，立刻重发完整 `NBIRTH`（含当前 `bdSeq`）及所有在线子设备的 `DBIRTH`。
> 3. **Alias 声明与省略铁律**：在 `NBIRTH`/`DBIRTH` 中每个 Metric **必须同时携带 `name` 和唯一的 `alias`（`uint64`）**；随后的 `NDATA`/`DDATA` 中，使用 `alias` 时**必须省略 `name`**（仅传 `alias`），否则违反 TCK 带宽契约！
> 4. **`is_historical` 与断网续传（模块 B）的完美联动**：当启用了模块 B 的 `DiskStoreAndForward` 时，从本地 WAL 补传出的历史遥测在封装为 Sparkplug `DDATA` 时，**必须将每个 Metric 的 `is_historical = true`**，且**严禁在 `NBIRTH`/`DBIRTH` 完成前发送任何历史 `DDATA`**。SCADA 收到 `is_historical = true` 后会直接写入 Historian 时序库而不污染当前实时画面值！
> 5. **`STATE` 时间戳防乱序**：收到 `spBv1.0/STATE/{primary_host_id}` JSON 消息时，需校验其 `timestamp` 不早于上次已接受的 `STATE` 时间戳，防止旧离线消息覆盖新上线状态。

##### （3）`ng-gateway` `DataType` 到 Sparkplug B 3.0 `sparkplug_b.proto` `DataType` 完整映射表

对照现网 [ng-gateway-models/src/value/data_type.rs](../../../ng-gateway-models/src/value/data_type.rs#L8-L25) 的全部 15 种标量类型及 Sparkplug 3.0 官方 `sparkplug_b.proto`（`DataType` 1..34），精确映射如下：

| `ng-gateway` `DataType` | Sparkplug B 3.0 `DataType`（枚举值） | `Metric.value` Protobuf 承载字段 | 编码 / 解码无损与降级规则 |
| :--- | :--- | :--- | :--- |
| `Boolean (0)` | `Boolean (11)` | `boolean_value` (`bool`) | 1:1 严格无损 |
| `Int8 (1)` | `Int8 (1)` | `int_value` (`uint32` 低位补码转换) | 按 Sparkplug 3.0 规范，有符号 8/16/32 位均承载于 `int_value`（Wire `uint32`），接收端按 `datatype` 还原符号位 |
| `UInt8 (2)` | `UInt8 (5)` | `int_value` (`uint32`) | 1:1 严格无损 |
| `Int16 (3)` | `Int16 (2)` | `int_value` (`uint32`) | 1:1 严格无损 |
| `UInt16 (4)` | `UInt16 (6)` | `int_value` (`uint32`) | 1:1 严格无损 |
| `Int32 (5)` | `Int32 (3)` | `int_value` (`uint32`) | 1:1 严格无损 |
| `UInt32 (6)` | `UInt32 (7)` | `int_value` (`uint32`) | 1:1 严格无损 |
| `Int64 (7)` | `Int64 (4)` | `long_value` (`uint64`) | 1:1 严格无损（补码位透传） |
| `UInt64 (8)` | `UInt64 (8)` | `long_value` (`uint64`) | 1:1 严格无损 |
| `Float32 (9)` | `Float (9)` | `float_value` (`float`) | NaN/Inf 遵循 `is_null = true` + `Quality = 0 (BAD)` 防御，不发送非法浮点 |
| `Float64 (10)` | `Double (10)` | `double_value` (`double`) | 同上 |
| `String (11)` | `String (12)` | `string_value` (`string`) | UTF-8 1:1 无损（超长文本 `> 64 KiB` 可按需标为 `Text (14)`） |
| `Binary (12)` | `Bytes (17)` | `bytes_value` (`bytes`) | 1:1 严格无损 |
| `Timestamp (13)` | `DateTime (13)` | `long_value` (`uint64`, UTC epoch ms) | 1:1 毫秒级无损（若需纳秒精度，可选附加属性 `ng_ts_subms_ns`） |
| `Int128 (14)` | `String (12)`（默认）或 `Bytes (17)`（可配） | `string_value`（规范十进制字符串）或 `bytes_value`（16B BE） | Sparkplug 3.0 原生无 128 位整数类型；在 `DBIRTH` 中通过 `PropertySet` 附加 `ng_original_type = "int128"` 标识，避免精度截断为 `Double`！ |
| *（未来扩展）一维数组 `Array<T>`* | `Int8Array (22)` .. `DateTimeArray (34)` | `bytes_value`（连续小端序 packed binary） | 严格遵循 ISO/IEC 20237 数组编码规则：`BooleanArray (32)` 按 4B 元素计数 + bit-packed；`StringArray (33)` 按 NUL 终止 UTF-8 序列；数值/日期数组按定长 Little-Endian 紧密排列。 |

##### （4）工业质量位到 Sparkplug B `PropertySet` 映射表

Sparkplug B 3.0 推荐在 `Metric.properties`（`PropertySet`）中通过标准键 `"Quality"`（`DataType::Int32`）携带 OPC 兼容质量码，同时结合 `Metric.is_null` 表达空值：

| `ng-gateway` `Freshness` + `SourceQuality.validity` | Sparkplug `PropertySet["Quality"]`（`Int32`） | `Metric.is_null` | 说明 |
| :--- | :---: | :---: | :--- |
| `Current` + `Good`（或源协议无质量位 `Unknown` 且采集正常） | **`192`**（`GOOD`） | `false` | 正常有效数据（`DDATA` 若质量未变可省略以省带宽，质量变化必带） |
| `Current` + `Questionable` | **`64`**（`UNCERTAIN`） | `false` | 保留数值并标示不确定（如工程超限/传感器校准期） |
| `Current` + `Invalid` | **`0`**（`BAD`） | 若无值则 `true` | 保留原始坏值或置空，通知 SCADA 标红 |
| `Stale`（采集超时/南向通道断连） | **`500`**（`STALE`） | `false`（保末值） | 与 Ignition / HiveMQ Sparkplug 惯例 100% 兼容 |
| `Unknown` / `Recovering` | **`0`**（`BAD`） | `true` | 初始化或重连基线尚未就绪 |

---

### 1.5 模块 A 分期里程碑（Phase 2.1 → 2.3）

| 阶段 | 交付里程碑 | 核心交付内容 | 验收与测试标准 |
| :--- | :--- | :--- | :--- |
| **Phase 2.1** | **基础 MQTT v5 + 标准 Protobuf / JSON / `jaq`** | - 基于 `rumqttc-v5-next 0.35.0` 落地 `ng-plugin-mqtt` 核心会话循环、TLS（`rustls` + mTLS）、基础鉴权与单文件二进制 `SessionStore`；<br>- 落地 `ng_gateway.uplink.v1` `.proto` 编码、完整语义 JSON、`jaq-core 3.1.2` 自定义 JSON 映射；<br>- 落地 `Topic Alias` LRU 协商、`Payload Format Indicator`、`User Properties`、`Receive Maximum` 与双泳道隔离。 | - 对接 EMQX 5.x / HiveMQ / Mosquitto 2.x 集成测试全绿；<br>- 10 万点/秒遥测压测下启用 Topic Alias 较 3.1.1 带宽下降 ≥ 35%，Protobuf 载荷体积较 JSON 下降 ≥ 65%；<br>- `data/state/northward/mqtt/app_<id>/mqtt_checkpoint.bin` 断电模拟测试零损坏、不碰主库。 |
| **Phase 2.2** | **下行控制闭环与企业级特性** | - 落地 `Response Topic` + `Correlation Data` 同步 RPC / 写点 / 执行动作应答闭环；<br>- 落地 `Message Expiry Interval` 过期控制拦截、`broker_ingress` 幂等联动与 `$share/` 共享订阅；<br>- 与模块 B `OutboxBuffer` 联调 `ng-replay=true` 断网补传。 | - 断网 60s 后过期控制指令 100% 被拒（返回 `STATUS_EXPIRED`）不触达南向驱动；<br>- 遥测满载洪峰下 `Reply` 泳道 P99 响应延迟 < 50ms。 |
| **Phase 2.3** | **Eclipse Sparkplug B 3.0 + TCK 互操作认证** | - 引入官方 `sparkplug_b.proto`（`prost` 代码生成）；<br>- 落地完整 `NBIRTH`/`NDEATH`/`DBIRTH`/`DDEATH`/`NDATA`/`DDATA`/`NCMD`/`DCMD`/`STATE` 状态机、`bdSeq` 持久化、`alias` 压缩、Quality 属性与 `is_historical` 补传联动。 | - 通过 **Eclipse Sparkplug 3.0 TCK** Edge Node 全部规范测试项；<br>- 与 **Inductive Automation Ignition**（MQTT Engine）及 **EMQX Sparkplug 桥接**实机联调通过零配置自动发现、Rebirth 与 DCMD 反控。 |

---

## 第二章（模块 B）：边缘断网续传（Store-and-Forward / Disk Buffer，P2）完整工程设计

### 2.1 现网痛点与物理隔离架构铁律

根据 [维度 12 审计](../reports/12-architecture-extensions-ops-ui-observability.md#L168-L195) 源码实证，现网遥测数据进入 [LatestDelivery](../../../ng-gateway-core/src/northward/latest_delivery.rs#L112-L120) 后仅按点位覆盖单槽位 `latest: Option<Arc<CanonicalPointEntry>>`，而 [QueuePolicy](../../../ng-gateway-sdk/src/northward/model.rs#L676-L694) 中的 `buffer_enabled` 仅针对事件/回复使用内存 `VecDeque`。一旦工厂外网/4G 链路中断数小时，全部历史时序采样永久丢失。

针对边缘网关 512 MB–2 GB RAM + 8–32 GB eMMC Flash 的严苛硬件画像，P2 边缘断网续传严格遵守 **5 条不可违背的架构铁律**：

1. **与主配置库 `ng-gateway.db` 100% 物理隔离**：绝不向主配置 SQLite 写入任何高频断网缓存；Support Bundle（`PathGuard`）及未来离线配置备份天然排除 `data/state/`，避免诊断/备份体积爆炸与配置写锁抖动。
2. **零新增第三方嵌入式 KV 引擎**：严禁引入 `redb`、`fjall`、`sled` 或 `RocksDB`，避免 CoW B-Tree / LSM-Tree 后台 Compaction 在 eMMC 上产生不可控写放大及额外依赖膨胀。
3. **按 App 自治独立开关**：提供 `mode = "latest_only" | "disk_store_and_forward"`（默认 `latest_only` 兼容实时监控大屏 / OPC UA Server，能源抄表 / 环保合规 / 弱网光伏场站显式开启 `disk_store_and_forward`）；单 App 断网积压绝不牵连同网关其他北向 App。
4. **在线零写盘快路径（Zero-Wear Fast Path）**：北向连接健康且未发生背压积压时，数据**100% 走纯内存热路径直通插件，0 字节磁盘写入**，最大化延长工业 eMMC 使用寿命。
5. **重连限速防惊群**：恢复连接后必须通过双维度令牌桶限速 + 慢启动爬坡补传，绝不允许把积压数小时的百万数据瞬间倾泻给云端 Broker。

#### 每 App 物理自治目录布局

沿用统一运行态根目录 `data/state/northward/`，每 App 自治隔离：

```text
<installation_root>/
├── data/
│   ├── ng-gateway.db                                 # 主配置与控制审计 SQLite（WAL + FULL，纯净低频，纳入热备）
│   └── state/                                        # 易失/可重建本地运行态（配置备份显式排除!）
│       └── northward/
│           └── <plugin_type>/                        # 如 mqtt / thingsboard / kafka / pulsar
│               └── app_<app_id>/
│                   ├── .lock                         # 进程级 flock 独占锁（防重载过渡期/外部插件双写）
│                   ├── mqtt_checkpoint.bin           # （仅 MQTT 类）当前连接会话原子快照
│                   ├── sparkplug_meta.bin            # （仅 Sparkplug B）持久化 bdSeq (u64) + CRC32
│                   └── buffer/                       # [模块 B 专属] Store-and-Forward 磁盘缓冲目录
│                       ├── meta.json                 # 静态参数指纹（format_ver, segment_size, compression）
│                       ├── cursor.bin                # 64B 固定二进制消费游标（原子 rename 更新）
│                       ├── seg_00000001.wal          # 已写满待补传的只读分段（如 8 MiB）
│                       ├── seg_00000002.wal          # 已写满待补传的只读分段
│                       └── seg_00000003.wal          # 当前正在顺序追加的活跃尾段
```

---

### 2.2 在线零写盘双轨状态机（Mermaid 图）

为了同时达成“在线零写盘”与“断网零丢失平滑切换”，`AppActor` 内的 `StoreAndForwardCoordinator` 运行如下四态防抖状态机：

```mermaid
stateDiagram-v2
    [*] --> OnlineFastPath: 启动检测 buffer/ 为空

    [*] --> DrainingBackfill: 启动检测 buffer/ 存在未消费历史段<br/>（先等待北向连接就绪）

    state "OnlineFastPath (在线零写盘快路径)" as OnlineFastPath {
        [*] --> DirectPass
        DirectPass --> DirectPass: 收到上游批次 -> 直接 submit_delivery()<br/>0 磁盘 I/O，0 压缩开销
    }

    OnlineFastPath --> SpillingToDisk: 触发任一溢写条件：<br/>1. ConnectionState != Connected<br/>2. 插件返回 Backpressure / Timeout / NotConnected<br/>3. 内存 inflight 水位 >= high_watermark (默认 85%)

    state "SpillingToDisk (断网/背压攒批溢写)" as SpillingToDisk {
        [*] --> Accumulating
        Accumulating --> FlushCompressed: 内存攒批器达到阈值：<br/>• 累计 >= 64 KiB 或 >= 200 批次，或<br/>• 距首条入攒批 >= flush_interval_ms (默认 2000ms)
        FlushCompressed --> CheckDiskQuota: zstd (level=3) 块压缩 + CRC32C 封帧 -> 追加活跃段 WAL
        CheckDiskQuota --> EvictOrDrop: 超过 max_disk_mb 或 挂载点剩余 < 15%
        EvictOrDrop --> Accumulating: drop_oldest -> O(1) unlink 最旧整段<br/>drop_newest -> 丢弃本批并递增 dropped_total
        CheckDiskQuota --> Accumulating: 空间充足，更新指标 disk_buffer_bytes
    }

    SpillingToDisk --> DrainingBackfill: 满足恢复滞回条件：<br/>ConnectionState == Connected 持续 >= stable_window_ms (默认 3000ms)<br/>且插件探活/首包确认成功

    state "DrainingBackfill (重连限速双车道补传)" as DrainingBackfill {
        [*] --> DualLaneSched
        DualLaneSched --> DualLaneSched: Live-First 模式：<br/>• 新实时数据直通 Live 通道（优先发）<br/>• 空闲带宽按令牌桶读取 WAL 历史段补传（标记 is_replay=true）<br/>Strict-FIFO 模式：<br/>• 新实时数据继续顺序追加至 WAL 尾段<br/>• 补传协程按令牌桶严格 FIFO 消费追平
        DualLaneSched --> AdvanceCursor: 收到插件 DeliveryConfirmation::Confirmed<br/>-> 批量推进 cursor.bin（每 500ms 或每 64 帧原子刷盘）<br/>-> 整段消费完毕立即 O(1) unlink 释放磁盘！
    }

    DrainingBackfill --> SpillingToDisk: 重连后再次断网 / 连续 N 次发送失败 / 积压反弹超阈值
    DrainingBackfill --> OnlineFastPath: WAL 全部消费追平（pending_records == 0）<br/>且所有在途补传已确认 -> 删除空尾段，切回零写盘快路径！
```

> **防乒乓抖动（Hysteresis）设计**：从 `SpillingToDisk` 切入 `DrainingBackfill` 必须等待连接稳定维持 `stable_window_ms`（默认 3 秒），且若 `Live-First` 模式下实时通道再次发生背压，会立即暂停 `Backfill` 令牌发放（但不回退已提交游标），只有连接真实断开或实时通道连续失败才退回全量 `SpillingToDisk`。

---

### 2.3 两种零新增引擎存储底座深度设计对比与首选方案

严格遵守“零新增 KV 引擎（不引入 `redb`/`fjall`）”约束，深度设计并对比以下两种自研/复用底座：

#### 2.3.1 首选推荐：自研极简低写放大分段 WAL 环形文件（`RingWalBuffer`）

##### （1）磁盘段文件与二进制帧精确布局

每个分段文件（`seg_{segment_id:08}.wal`，默认上限 `8 MiB`，可配 `4..=16 MiB`）采用严格对齐的纯顺序追加结构：

```text
=========================== Segment File Header (32 Bytes) ===========================
Offset  Size  Field           Description
0x00    8B    magic           ASCII "NGWAL001"
0x08    2B    format_version  u16 LE = 1
0x0A    2B    header_flags    u16 LE (reserved = 0)
0x0C    4B    header_crc32c   u32 LE CRC32C over bytes [0x00..0x0C) + [0x10..0x20)
0x10    8B    segment_id      u64 LE monotonic segment sequence (matches filename)
0x18    8B    created_at_ms   i64 LE UTC epoch ms when segment was opened

=========================== Repeated Frame Records (Aligned) =========================
Offset  Size  Field           Description
+0x00   4B    payload_len     u32 LE compressed/raw payload byte length (hard cap <= 2 MiB)
+0x04   4B    frame_crc32c    u32 LE CRC32C over [flags..payload_end] (covers metadata + payload!)
+0x08   1B    codec           u8 (0 = Raw/Uncompressed, 1 = Zstd)
+0x09   1B    frame_kind      u8 (1 = TelemetryBatch, 2 = AttributeBatch, 3 = Lifecycle, 4 = Alarm)
+0x0A   2B    flags           u16 LE (bit0 = has_origin_epochs, bit1..15 reserved)
+0x0C   4B    record_count    u32 LE number of logical NorthwardData items packed in this batch
+0x10   8B    first_seq       u64 LE monotonic global sequence ID of first item in this frame
+0x18   8B    first_ts_ms     i64 LE earliest sample/event timestamp in batch (for age metrics)
+0x20   8B    max_expire_ms   i64 LE expiration deadline (0 = never expire; enables whole-segment skip)
+0x28   N B   payload         Serialized canonical batch bytes (prost binary or zstd-compressed block)
```

> **选型复用现有依赖**：CRC 校验直接复用主仓 [Cargo.toml](../../../Cargo.toml#L679-L686) 已引入的 `crc32fast = "=1.5.0"`（或硬件加速 CRC32C）与 `zstd-sys = "=2.1.2"`，**零新增任何外部 crate**！工业遥测批量块经 Zstd Level 3 压缩，压缩比稳定在 **4×–8×**（128 MiB 磁盘预算可缓存 **500 MiB–1 GiB** 原始遥测，足够支撑 500 点/秒的产线连续断网 **7–14 天**！）。

##### （2）独立原子消费游标 `cursor.bin`（64 字节固定长）

```text
=========================== Cursor File Layout (64 Bytes) ============================
Offset  Size  Field              Description
0x00    8B    magic              ASCII "NGCUR001"
0x08    2B    version            u16 LE = 1
0x0A    2B    reserved           u16 LE = 0
0x0C    4B    crc32              u32 LE CRC32 over bytes [0x00..0x0C) + [0x10..0x40)
0x10    8B    read_segment_id    u64 LE current segment being drained
0x18    8B    read_offset        u64 LE exact byte offset of next unread frame inside read_segment_id
0x20    8B    acked_seq          u64 LE highest global sequence confirmed by northward plugin
0x28    8B    updated_at_ms      i64 LE UTC epoch ms
0x30    16B   reserved_padding   Zero-filled for future extension
```

- **游标刷盘策略（极低写放大关键！）**：并非每确认 1 帧就 `fsync` 一次 `cursor.bin`！消费端在内存中推进 `acked_offset`，每满足“累计确认 ≥ 64 帧”或“距上次持久化 ≥ 500 ms”或“整段消费完成即将 `unlink` 旧段前”或“优雅关机”时，执行一次 `write("cursor.bin.tmp") -> sync_data() -> rename("cursor.bin.tmp", "cursor.bin")`。
- **最坏断电语义**：极端突然掉电时，最多重传最近 500 ms 内已确认但游标尚未落盘的极少数帧（标准 **At-Least-Once** 语义，配合云端按 `(device_id, point_id, timestamp)` 幂等覆盖或 `sequence` 去重完全安全）。

##### （3）断电崩溃截断恢复算法（启动期零损坏自愈）

网关异常掉电重启后，`RingWalBuffer::open(dir)` 执行确定性 4 步恢复流程（耗时通常 `< 5 ms`）：

1. **清理孤儿临时文件**：扫描 `buffer/` 目录，删除任何残余 `cursor.bin.tmp` 或空 0 字节段文件；
2. **校验并加载 `cursor.bin`**：
   - 若 `cursor.bin` 合法，提取 `(read_segment_id, read_offset, acked_seq)`；
   - 若 `cursor.bin` 缺失或 CRC 校验失败（极端文件系统元数据损坏），记录 `ERROR` 告警并降级定位到当前现存最小 `segment_id` 的偏移 `32`（`Header` 之后），以 At-Least-Once 重播所有尚存段；
3. **扫描并修剪分段列表**：
   - 按 `segment_id` 升序枚举全部 `seg_*.wal`，校验 32 字节文件头 Magic 与 CRC32C；
   - 自动 `unlink` 所有 `segment_id < read_segment_id` 的已消费残留段（上次崩溃恰好发生在更新游标后、`unlink` 旧段前）；
   - 若 `read_segment_id` 小于现存最小段（例如曾因满容量淘汰了旧段），自动快进游标至最小现存段的 `offset = 32`；
4. **活跃尾段顺序扫描与残缺尾帧截断**：
   - 从最新（最大 `segment_id`）分段 `offset = 32` 开始逐帧读取帧头并校验 `payload_len <= MAX_FRAME_BYTES`、`offset + 40 + payload_len <= file_len` 与 `frame_crc32c`；
   - 一旦遇到文件末尾不足一帧或 CRC 不匹配（掉电时正在写最后一帧），记录 `WARN` 日志（精确报告截断字节数），立即调用 `file.set_len(last_valid_end_offset)` 原地截断残缺尾帧并 `sync_data()`；
   - 重建内存索引（`total_bytes`、`segment_count`、每段 `max_expire_ms` 摘要），**全程不拖慢网关冷启动、绝不因缓冲损坏阻断网关启动**！

##### （4）eMMC Flash 写放大（WAF）与寿命量化核算

- **写放大（WAF）测算**：
  - 数据写入：内存攒批 64 KiB + Zstd 压缩 → 一次顺序 `write()` 追加到当前 `seg_*.wal`（仅在关段或每 5 秒 `fdatasync`），**写放大 ≈ 1.05×**；
  - 游标更新：每 500 ms 覆写 64 B（文件系统落盘 1 个 4 KiB 块），相对同期补传的数百 KiB–数 MiB 历史数据占比 `< 2%`；
  - 空间回收：整段消费完毕或满配额淘汰直接 `unlink("seg_XXXXXXXX.wal")`，**0 字节数据搬移、0 VACUUM 重写**；
  - **综合 WAF ≈ 1.1×**！
- **8 GB 工业 eMMC 寿命核算**：假设 8 GB 工业级 MLC/pSLC eMMC（保守按 3,000 P/E 周期计，总可写量 TBW ≈ `24 TB`），即便网关处于极端恶劣场景（每天断网 4 小时，以 50 KiB/s 压缩后速率持续溢写 = 720 MiB/天），年写入量仅 `~262 GB × 1.1 ≈ 288 GB/年`，**单块 eMMC 可连续稳定服役 > 80 年**（Flash 损耗完全可忽略）。

#### 2.3.2 备选方案：独立每 App SQLite WAL（`buffer_app_{id}.db`）对比与适用边界

若未来出现特定场景需要“按设备 ID/点位优先级筛选补传”或“极低频数据复用 SQL 索引”，`OutboxBuffer` Trait 亦支持挂载独立每 App SQLite WAL 后端（`PRAGMA journal_mode=WAL; synchronous=NORMAL; auto_vacuum=INCREMENTAL; busy_timeout=5000;`）。两者硬核对比如下：

| 对比维度 | **首选：分段 WAL 环形文件（`RingWalBuffer`）** | **备选：独立每 App SQLite WAL（`buffer_app_{id}.db`）** |
| :--- | :--- | :--- |
| **物理写放大（WAF）** | **≈ 1.1×**（纯顺序追加 + 批量游标） | **≈ 3.5× – 5.5×**（B-Tree 页分裂 + WAL 写 + Checkpoint 回写主库页 + 索引更新） |
| **满容量空间回收** | **O(1) 瞬时 `unlink` 最旧整段文件**，磁盘体积严格受控且零抖动 | `DELETE` 仅标记 freelist **不缩小文件体积**；必须周期执行 `PRAGMA incremental_vacuum` 或双库轮转，回收期存在 IO 尖刺 |
| **写吞吐与尾延迟** | 顺序 append + `zstd` 块压，单 App 轻松支撑 **> 100 MB/s**，P99 < 1 ms | 攒批事务写入可达 10–30 MB/s，WAL checkpoint 期间可能出现 20–100 ms 抖动 |
| **断电耐受性** | CRC32C 逐帧校验 + 自动截断残缺尾帧，0 损坏 | SQLite WAL 原生 ACID 崩溃恢复，0 损坏 |
| **按条件随机查询/删除** | 不支持（纯 FIFO 环形队列） | **支持**（如按 `device_id`/`priority` 检索） |
| **自研代码量与维护成本** | 约 **700–900 LOC** 纯安全 Rust（结构极简、易于通过模糊测试/掉电模拟测试） | 约 **400–500 LOC**（复用现有 `sqlx-sqlite`） |
| **推荐定位** | **通用默认唯一首选实现**（覆盖 99% 工业断网续传场景） | 仅作特殊多维查询/极低频抄表备选，P2 首期优先落地 `RingWalBuffer` |

---

### 2.4 重连防惊群补传策略与配置模型

断网 3 天可能积压数十万条压缩批帧，若恢复瞬间全速冲刷，不仅会把 Broker 限流打爆引发“重连 → 被踢 → 再重连”震荡，还会淹没当前实时监控数据。模块 B 设计四重精细调度机制：

1. **双车道调度模式（按 App 可选 `replay_order`）**：
   - **`LiveFirst`（默认推荐：大屏实时优先 + 历史后台补传）**：
     - 连接稳定恢复后，新采集的实时数据优先占用北向发送窗口（保证监控大屏 1 秒内恢复鲜活）；
     - 独立 `BackfillPump` 协程仅在实时 inflight 低于 `backfill_headroom_ratio`（如 60%）且持有令牌桶配额时，从 `RingWalBuffer` 顺序弹出历史批次并打上 `is_replay = true` 标记发送；
     - 云端时序数据库（TSDB）/ Sparkplug Historian 按每条样本携带的原始 `data_time` / `is_historical = true` 归档，完美兼顾实时性与历史完整度。
   - **`StrictFifo`（严格时序保序：计费/账单/因果状态机场景）**：
     - 在 `DrainingBackfill` 期间，新到达的实时批次不插队，直接顺序追加至 `RingWalBuffer` 尾段；
     - 单一消费流严格按 `seq` 从头到尾按限速消费，直至 `pending_records == 0` 且无新积压时无缝切回 `OnlineFastPath` 零写盘模式。
2. **双维度令牌桶 + 慢启动爬坡（Anti-Thundering-Herd）**：
   - 同时受限于 **`max_backfill_msg_per_sec`**（默认 `100` 批/秒）与 **`max_backfill_kb_per_sec`**（默认 `512` KiB/秒，按解压前或线缆字节计）；
   - 刚重连进入 `DrainingBackfill` 时启动 **30 秒线性慢启动爬坡（Slow-Start Ramp）**：0–10s 放行 25% 限额 → 10–20s 放行 50% → 20–30s 放行 100%，避免整个园区 500 台网关同时在运营商基站恢复瞬间把云端 Broker 击穿（外加 0–5s 随机抖动 `reconnect_backfill_jitter_ms`）。
3. **时间过期（`max_age_secs`）与整段快跳**：
   - 每帧携带 `max_expire_ms`（`= created_at + max_age_secs * 1000`），且内存段索引维护该段所有帧的最大过期时间 `segment_max_expire_ms`；
   - 若整段 `segment_max_expire_ms < now`，补传协程直接 **`unlink` 整段并计入 `expired_records_total`**，零解压开销；段内局部过期帧在读取解码后丢弃。
4. **三级磁盘容量防爆护栏**：
   - **单 App 硬上限**：`max_disk_mb`（默认 `128 MiB`，按硬件画像分档：低配 8GB eMMC 默认 `64 MiB`，高配默认 `512 MiB`）；
   - **全局总上限**：`gateway.toml` 中 `[northward.store_and_forward]` 设 `global_max_disk_mb`（默认 `512 MiB`），由 `DiskQuotaTracker` 原子维护所有 App 总占用；
   - **OS 挂载点安全水位**：每 10 秒通过 `statvfs` 检查 `data/state/` 所在分区剩余空间，若可用空间低于 `min_free_disk_percent = 15%`（或 `min_free_disk_mb = 256`），全局强制暂停溢写并触发高优告警 `DiskBufferLowSpace`，**绝对禁止把根文件系统写满导致 Linux/SQLite 瘫痪**！

---

### 2.5 与本轮 `LatestDelivery` / `NorthwardPluginHandle` 的 Trait 预留接口

为了保证 P2 接入断网续传时**零改动修改任何北向插件**，模块 B 完整收敛在 `ng-gateway-core` 的 `AppActor` 投递协调层与 `ng-gateway-spi` 公共契约之间：插件仍只感知 `NorthwardPluginHandle::submit_delivery(DeliveryRequest) -> DeliveryTicket`，无需关心数据来自实时内存还是磁盘 WAL！

```rust
//! Reserved SPI contracts for Phase 2 Store-and-Forward outbox buffering.
//! Stage 0-6 only reserves the policy enum and context hooks; concrete `RingWalBuffer` lands in P2.

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;

/// Per-app delivery durability mode configured on `NorthwardApp`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DeliveryPolicyMode {
    /// Keep only the latest state per point in memory (zero disk I/O, ideal for SCADA/OPC UA).
    LatestOnly,
    /// Zero-wear fast path while online; spill compressed batches to local disk on disconnect/backpressure.
    DiskStoreAndForward(StoreAndForwardPolicy),
}

impl Default for DeliveryPolicyMode {
    fn default() -> Self {
        Self::LatestOnly
    }
}

/// Replay scheduling order when draining buffered records after reconnection.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplayOrder {
    /// Deliver fresh real-time batches immediately while draining historical data at a throttled rate.
    #[default]
    LiveFirst,
    /// Preserve strict FIFO ordering by appending live arrivals to the WAL tail until drained.
    StrictFifo,
}

/// Eviction strategy when the app or global disk quota is reached.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BufferEvictionPolicy {
    /// Unlink the oldest completed WAL segment in O(1) to keep the freshest historical window.
    #[default]
    DropOldest,
    /// Preserve already-buffered history and reject newly arriving batches until space frees up.
    DropNewest,
}

/// Per-app configuration for P2 disk-backed Store-and-Forward.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoreAndForwardPolicy {
    /// Maximum disk space (MiB) reserved for this app's WAL segments.
    pub max_disk_mb: u32,
    /// Maximum retention age in seconds before buffered batches expire (0 = no expiration).
    pub max_age_secs: u64,
    /// Fixed target size (MiB) per WAL segment file (4..=16 MiB).
    pub segment_size_mb: u16,
    /// Maximum in-memory coalescing window (ms) before flushing a compressed batch to WAL.
    pub flush_interval_ms: u32,
    /// Eviction strategy upon reaching `max_disk_mb` or OS free-space guardrails.
    #[serde(default)]
    pub eviction: BufferEvictionPolicy,
    /// Replay scheduling order upon reconnection.
    #[serde(default)]
    pub replay_order: ReplayOrder,
    /// Token-bucket cap on historical backfill batches per second.
    pub max_backfill_msg_per_sec: u32,
    /// Token-bucket cap on historical backfill throughput in KiB/s.
    pub max_backfill_kb_per_sec: u32,
}

/// A single self-contained compressed frame stored in or popped from an `OutboxBuffer`.
#[derive(Debug, Clone)]
pub struct BufferedBatch {
    /// Monotonic global sequence assigned on append.
    pub sequence: u64,
    /// Logical batch kind discriminator (telemetry / attributes / lifecycle / alarm).
    pub frame_kind: u8,
    /// Number of logical items packed inside `payload`.
    pub record_count: u32,
    /// Earliest observation UTC timestamp in milliseconds.
    pub first_ts_ms: i64,
    /// Expiration UTC timestamp in milliseconds (0 = never expire).
    pub expire_at_ms: i64,
    /// Canonical encoded batch payload (decompressed upon read).
    pub payload: Bytes,
}

/// Snapshot metrics exported to Prometheus (`ng_gateway_northward_disk_buffer_*`) and Web UI.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutboxStats {
    pub total_bytes_on_disk: u64,
    pub pending_batches: u64,
    pub pending_records: u64,
    pub active_segments: u32,
    pub oldest_batch_ts_ms: Option<i64>,
    pub dropped_batches_total: u64,
    pub expired_batches_total: u64,
}

#[derive(Debug, Error)]
pub enum OutboxError {
    #[error("disk quota exceeded and eviction policy rejected new batch")]
    QuotaExceeded,
    #[error("filesystem free-space guardrail triggered")]
    LowDiskSpace,
    #[error("underlying buffer I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupted buffer metadata or frame: {reason}")]
    Corruption { reason: String },
}

/// Pluggable per-app durable outbox interface backing P2 Store-and-Forward.
///
/// Primary P2 implementation: `RingWalBuffer` (segmented append-only WAL, WAF ~1.1x).
/// Optional secondary implementation: `SqliteWalBuffer` (`buffer_app_{id}.db`, `synchronous=NORMAL`).
///
/// NOTE: Deliberately annotated with `#[async_trait]` instead of native Rust 2024 AFIT/RPITIT so
/// `OutboxBuffer` remains strictly **dyn-compatible** for runtime `Option<Box<dyn OutboxBuffer>>` /
/// `DeliveryEngine::StoreAndForward(Box<dyn OutboxBuffer>)` wiring (eliminates `E0038`). Because
/// disk outbox I/O executes strictly on the cold disconnect/backfill path (millisecond-scale I/O),
/// the ~20 ns `Box::pin` overhead is negligible.
#[async_trait]
pub trait OutboxBuffer: Send + Sync + 'static {
    /// Append one canonical batch into the durable ring buffer (internally coalesced & zstd-compressed).
    async fn append(&self, batch: BufferedBatch) -> Result<u64, OutboxError>;

    /// Peek up to `max_batches` (and `max_bytes`) unread batches without advancing durable cursor.
    /// Expired batches/segments are automatically skipped and accounted in metrics.
    async fn peek_next(
        &self,
        max_batches: usize,
        max_bytes: usize,
        now_ms: i64,
    ) -> Result<Vec<BufferedBatch>, OutboxError>;

    /// Acknowledge all batches up to `inclusive_seq` after the northward plugin returns `Confirmed`.
    /// Periodically persists `cursor.bin` and unlinks fully drained WAL segments in O(1).
    async fn commit_up_to(&self, inclusive_seq: u64) -> Result<(), OutboxError>;

    /// Force flush any in-memory write coalescing buffer and cursor state (called on graceful shutdown).
    async fn flush(&self) -> Result<(), OutboxError>;

    /// Read current lock-free/low-overhead statistics for observability.
    fn stats(&self) -> OutboxStats;

    /// Return the app-scoped physical directory backing this buffer.
    fn dir(&self) -> &PathBuf;
}
```

> **与 `LatestDelivery` 的协作边界**：在 `AppActor` 内部，当 `DeliveryPolicyMode::LatestOnly` 时，数据走本轮精简后的 `LatestDelivery`（零磁盘组件初始化）；当 `DeliveryPolicyMode::DiskStoreAndForward` 时，通过 `DeliveryEngine`（预留 `Option<Box<dyn OutboxBuffer>>` / `StoreAndForward(Box<dyn OutboxBuffer>)` 挂点，受益于 `#[async_trait]` 100% dyn-compatible）统一路由：在线正常直接提交 `NorthwardPlugin`，断网或背压时写入 `Box<dyn OutboxBuffer>`，并在构造投递上下文 `DeliveryMeta` 时设置预留字段 `is_replay: bool`，令 MQTT v5（`ng-replay`）、Sparkplug B（`is_historical`）、Kafka/Pulsar（Header `x-ng-replay`）自动识别历史补传包！

---

## 第三章（模块 C）：纯 Rust `rskafka` 替代/并行 C `librdkafka` 深度调研与零 C 依赖交叉编译 Roadmap

### 3.1 现网 `ng-plugin-kafka` 的 C 工具链债务与运行时痛点

核查 [ng-gateway-northward/kafka/Cargo.toml](../../../ng-gateway-northward/kafka/Cargo.toml#L26-L36)、[producer/mod.rs](../../../ng-gateway-northward/kafka/src/producer/mod.rs#L38-L130) 及 [consumer/mod.rs](../../../ng-gateway-northward/kafka/src/consumer/mod.rs#L1-L160)，现网 Kafka 插件存在 4 个突出的工程与交付负担：

1. **沉重的 C/C++ 原生构建链**：`rdkafka = "=0.39.0"` 启用了 `ssl-vendored`、`sasl`、`libz-static`、`zstd`，导致编译 `ng-gateway` 强制依赖系统级 `cmake`、C/C++ 编译器、`libsasl2-dev` 与大量 C 代码编译时间，且引入了**独立于主仓 `rustls + aws-lc-rs` 之外的第二套 TLS 加密栈（vendored OpenSSL）**，增大了安全 CVE 维护面与二进制体积（+4–6 MiB）。
2. **ARM64/RISC-V/musl 静态交叉编译障碍**：在面向低配边缘网关构建纯静态 `aarch64-unknown-linux-musl` 发行包时，`librdkafka` + `libsasl2` + `openssl-sys` 是全仓最顽固的交叉编译卡点。
3. **非原生 Tokio 异步与 1ms 轮询开销**：如 [producer/mod.rs](../../../ng-gateway-northward/kafka/src/producer/mod.rs#L39-L43) 所示，插件不得不为每个 App 额外派生独立 OS 线程（`ng-kafka-uplink-{app_id}` 与 `ng-kafka-downlink-{app_id}`）驱动 `BaseProducer`/`BaseConsumer`，并通过 `DELIVERY_POLL = 1ms` 周期性轮询 C 队列，既增加空闲 CPU 唤醒又引入最多 1ms 确认尾延迟。
4. **当前仅支持 JSON 编码**：尚未接入模块 A/公共编解码层的 `ng_gateway.uplink.v1` Protobuf 载荷，高吞吐时序入湖场景下网络与 Broker 磁盘占用偏高。

---

### 3.2 2026 年 `rskafka 0.6.0` vs `rdkafka 0.39.0` 实测能力全景横评

经 2026 年 crates.io 与 `influxdata/rskafka` 仓库实证核查：**`rskafka` 最新稳定版本为 `0.6.0`**（发布于 2025 年 3 月，截至 2026 年尚未发布 `0.7`）。其原始定位是 InfluxData 为 IOx 打造的“将 Kafka 用作分布式 WAL 的轻量纯 Rust 客户端”。以下是 10 大生产维度的精确能力对照：

| 评估维度 | **`rskafka 0.6.0`（纯 Rust）** | **`rdkafka 0.39.0`（C `librdkafka`）** | 对 `ng-gateway` 生产场景的影响判定 |
| :--- | :--- | :--- | :--- |
| **1. TLS / 密码栈** | **原生 `rustls`**，细粒度特性 `transport-tls-aws-lc-rs` / `transport-tls-ring` / `transport-tls-no-provider` | OpenSSL（`ssl-vendored`）或动态系统 OpenSSL | **`rskafka` 完胜**：直接复用主仓 `rustls 0.23 + aws-lc-rs`，消除第二套加密栈与 OpenSSL 漏洞风险。 |
| **2. SASL 认证** | `0.6.0` 已正式支持 **`PLAIN`**、**`SCRAM-SHA-256`**、**`SCRAM-SHA-512`** 及 **`OAUTHBEARER`**（通过 `SaslConfig`） | 全支持，含 **GSSAPI / Kerberos**、AWS MSK IAM 等 | **覆盖 95% 场景**（覆盖现网 [KafkaSaslMechanism](../../../ng-gateway-northward/kafka/src/config.rs#L218-L227) 全部 3 种机制！）；仅大型国企/金融强 Kerberos 集群仍需 `rdkafka`。 |
| **3. 消息压缩** | Cargo Feature 全支持 **`gzip` / `snappy` / `lz4` / `zstd`** | 全支持 `gzip` / `snappy` / `lz4` / `zstd` | **100% 对等**，完全匹配现网 [KafkaCompression](../../../ng-gateway-northward/kafka/src/config.rs#L305-L315)。 |
| **4. Partition 分区路由** | 仅暴露底层 `PartitionClient`（显式指定 `(topic, partition)`），**无内置 Key-Hash Partitioner** | 内置 `consistent_random` / `murmur2` 自动分区路由与元数据刷新 | **低门槛可补齐**：在网关适配层实现 ~150 LOC 的 `TopicPartitionRouter`（缓存 `list_topics` 分区数 + 标准 Kafka `murmur2(key) % num_partitions` + 遇到 `NotLeaderForPartition` 自动刷元数据重试）。 |
| **5. 高吞吐批发送与异步模型** | 提供 **`BatchProducer` + `RecordAggregator` + `with_linger`**，纯 Tokio 异步 Future 返回真实 Broker Offset，**零额外 OS 线程、零 1ms 轮询** | `BaseProducer` 需独立 OS 线程 + `1ms DELIVERY_POLL` | **上行异步体验 `rskafka` 显著更优**，且与网关统一多线程 Tokio Runtime 无缝融合。 |
| **6. 生产者幂等性（`enable.idempotence`）** | **不支持** Kafka PID/Epoch 序列号级幂等生产（仅支持基础 `acks = All` / `One` / `None`） | 原生支持 `enable.idempotence = true` + `max.in.flight <= 5` 严格单分区不乱序不重复（现网 [config.rs#L118](../../../ng-gateway-northward/kafka/src/config.rs#L118) 强制开启！） | **重要语义差异**：遥测上行天然幂等（按时间戳覆盖），可接受 `acks=all` 的 At-Least-Once；严格不可重复的金融/审计事件流则偏向 `rdkafka`。 |
| **7. Consumer Group / 下行控制消费** | **完全不支持！** 官方设计明确排除 Consumer Group 协议（无 `FindCoordinator` / `JoinGroup` / `SyncGroup` / `Heartbeat` / Broker 端 `OffsetCommit`） | 完整支持 Consumer Group Rebalance、分配监听与手动精准 `commit`（现网 [consumer/mod.rs](../../../ng-gateway-northward/kafka/src/consumer/mod.rs#L1-L160) 强依赖！） | **核心不可替代缺口！** 是决定当前不能一刀切废除 `rdkafka` 的决定性因素。 |
| **8. 事务（Transactions / EOS）** | 不支持 | 完整支持 | 网关当前未启用 Kafka 事务，短期无影响。 |
| **9. 交叉编译与二进制体积** | **极佳**：零 C 依赖，完美支持 `aarch64-unknown-linux-musl`、`riscv64`；增量构建快、二进制净减 ~4–5 MiB | 差：强绑 `cmake` + `libsasl2` + OpenSSL，musl 交叉编译极难维护 | **边缘硬件交付决定性优势**。 |
| **10. 社区活跃度与维护风险** | InfluxData 主导维护，核心 API 稳定但迭代聚焦 WAL 场景，不承诺补齐 Consumer Group | Confluent/社区顶级成熟度，覆盖所有 Kafka 协议边界与 KIP | 采取双后端隔离风险是最佳工程实践。 |

---

### 3.3 明确评估结论：Cargo Feature 双后端架构（拒绝激进一刀切替换）

基于上述 2026 实证评估，给出明确、务实的架构决策结论：

> **核心结论**：`rskafka 0.6.0` **不具备在 P2 阶段完全替换 `rdkafka` 的工程条件**——其缺失 Kafka Consumer Group 协议将直接破坏现网 `ng-plugin-kafka` 已落地的下行控制消费与 Broker 端位点提交闭环，且无法覆盖强 Kerberos/原生幂等生产需求。  
> **锁定演进方案**：采用 **统一抽象 `trait KafkaTransportBackend` + Cargo Feature 双后端共存架构**，兼顾“边缘盒子零 C 依赖静态交叉编译”与“企业级全功能 Kafka 兼容”：

1. **后端 A：`kafka-pure-rust`（基于 `rskafka 0.6.0` + `transport-tls-aws-lc-rs`）**
   - **目标发行版**：ARM64 / RISC-V / `musl` 全静态极简边缘固件包、纯上行数据入湖/入 TSDB 场景、安全合规要求禁 OpenSSL 的客户；
   - **上行能力**：100% 全功能支持（TLS + PLAIN/SCRAM-SHA-256/SCRAM-SHA-512 + Gzip/Snappy/LZ4/Zstd + 自研 Murmur2 分区路由 + `BatchProducer` 高吞吐攒批 + JSON/Protobuf 载荷）；
   - **下行能力（明确边界）**：
     - 默认面向“上行模式”（`downlink.enabled = false`），覆盖 85%+ 工业边缘 Kafka 场景；
     - 若需轻量单网关下行，提供可选的 **Direct-Partition Consumer 模式**（显式指定单分区或全分区消费，位点经原子文件保存在 `data/state/northward/kafka/app_<id>/offsets.bin` 并与宿主 `broker_ingress` 幂等表联动）；若用户配置要求多实例 `consumer_group` 协同消费，配置校验器直接返回明确错误码提示切换至 `kafka-rdkafka` 发行版，**绝不静默降级**！
2. **后端 B：`kafka-rdkafka`（基于 `rdkafka >= 0.39`）**
   - **目标发行版**：标准 Linux x86_64 / arm64 glibc 企业发行包、Docker 标准镜像；
   - **全功能支持**：完整保留 Consumer Group 下行控制、原生 `enable.idempotence = true` 严格单分区有序不重、以及未来企业 Kerberos/GSSAPI 认证。

#### Cargo Feature 编排与统一内部抽象草图

```toml
# ng-gateway-northward/kafka/Cargo.toml (P2 target feature design)
[features]
default = ["backend-rdkafka"]
# Zero-C-dependency pure Rust backend for musl / ARM64 / RISC-V edge builds.
backend-pure-rust = [
  "dep:rskafka",
  "rskafka/transport-tls-aws-lc-rs",
  "rskafka/compression-gzip",
  "rskafka/compression-snappy",
  "rskafka/compression-lz4",
  "rskafka/compression-zstd",
]
# Full enterprise backend (Consumer Group, idempotent producer, Kerberos).
backend-rdkafka = ["dep:rdkafka"]
```

```rust
//! Internal transport abstraction decoupling `ng-plugin-kafka` business/codec logic
//! from concrete `rdkafka` vs `rskafka` implementations (P2).
//!
//! Uses explicit RPITIT (`-> impl Future<Output = ...> + Send`) combined with compile-time static
//! enum dispatch (`KafkaTransportDispatcher`) instead of bare `async fn` in traits or dynamic
//! `Box<dyn ...>` dispatch. This guarantees 100% compatibility with multi-threaded `tokio::spawn`
//! under stable `rustc 1.99.1` (where Return Type Notation is still unstable) while achieving zero
//! per-message heap allocations on the 100k msg/s hot path.

use bytes::Bytes;
use ng_gateway_spi::error::NorthwardResult;
use std::{collections::BTreeMap, future::Future};

/// Encoded Kafka record ready for transport dispatch (backend-agnostic).
#[derive(Debug, Clone)]
pub struct EncodedKafkaRecord {
    pub topic: String,
    pub key: Option<Bytes>,
    pub payload: Bytes,
    pub headers: BTreeMap<String, Bytes>,
    pub timestamp_ms: Option<i64>,
}

/// Broker acknowledgement returned upon durable publish confirmation.
#[derive(Debug, Clone, Copy)]
pub struct KafkaPublishAck {
    pub partition: i32,
    pub offset: i64,
}

/// Capability advertisement so config validation and UI adapt cleanly per compiled backend.
#[derive(Debug, Clone, Copy)]
pub struct KafkaBackendCapabilities {
    pub supports_consumer_groups: bool,
    pub supports_idempotent_producer: bool,
    pub supports_kerberos: bool,
    pub pure_rust_zero_c: bool,
}

/// Unified asynchronous Kafka transport contract implemented by both backends.
///
/// Every async method explicitly bounds its returned future with `+ Send` (explicit RPITIT)
/// so generic callers can spawn tasks onto multi-threaded Tokio workers under stable Rust 1.99.1
/// without relying on unstable Return Type Notation (RTN).
pub trait KafkaTransportBackend: Send + Sync + 'static {
    /// Advertise compile-time and runtime capabilities of the active backend.
    fn capabilities(&self) -> KafkaBackendCapabilities;

    /// Probe broker cluster metadata to prove reachability before marking session Ready.
    fn check_connectivity(&self) -> impl Future<Output = NorthwardResult<()>> + Send;

    /// Produce one encoded record and resolve when broker acknowledgment arrives.
    fn produce(
        &self,
        record: EncodedKafkaRecord,
    ) -> impl Future<Output = NorthwardResult<KafkaPublishAck>> + Send;

    /// Gracefully flush in-flight batches and close broker connections.
    fn close(&self) -> impl Future<Output = NorthwardResult<()>> + Send;
}

/// Zero-allocation static enum dispatcher selecting the active Cargo-feature backend at runtime.
pub enum KafkaTransportDispatcher {
    #[cfg(feature = "backend-rdkafka")]
    Rdkafka(RdkafkaBackend),
    #[cfg(feature = "backend-pure-rust")]
    PureRust(RskafkaBackend),
}

impl KafkaTransportBackend for KafkaTransportDispatcher {
    fn capabilities(&self) -> KafkaBackendCapabilities {
        match self {
            #[cfg(feature = "backend-rdkafka")]
            Self::Rdkafka(inner) => inner.capabilities(),
            #[cfg(feature = "backend-pure-rust")]
            Self::PureRust(inner) => inner.capabilities(),
        }
    }

    async fn check_connectivity(&self) -> NorthwardResult<()> {
        match self {
            #[cfg(feature = "backend-rdkafka")]
            Self::Rdkafka(inner) => inner.check_connectivity().await,
            #[cfg(feature = "backend-pure-rust")]
            Self::PureRust(inner) => inner.check_connectivity().await,
        }
    }

    async fn produce(&self, record: EncodedKafkaRecord) -> NorthwardResult<KafkaPublishAck> {
        match self {
            #[cfg(feature = "backend-rdkafka")]
            Self::Rdkafka(inner) => inner.produce(record).await,
            #[cfg(feature = "backend-pure-rust")]
            Self::PureRust(inner) => inner.produce(record).await,
        }
    }

    async fn close(&self) -> NorthwardResult<()> {
        match self {
            #[cfg(feature = "backend-rdkafka")]
            Self::Rdkafka(inner) => inner.close().await,
            #[cfg(feature = "backend-pure-rust")]
            Self::PureRust(inner) => inner.close().await,
        }
    }
}
```

#### 模块 C 渐进演进三阶段里程碑

| 阶段 | 里程碑名称 | 核心工作项 | 退出验收标准 |
| :--- | :--- | :--- | :--- |
| **Phase 2.A** | **Kafka 插件内核与传输解耦** | 将现网 `ng-plugin-kafka` 的路由模板、编解码（含新增 Protobuf）、UI Schema 与 `rdkafka` 类型解耦，沉淀 `trait KafkaTransportBackend` 及统一 `KafkaConnectionConfig`；顺带为 `ng-plugin-kafka` 接入模块 A 产出的 `ng_gateway.uplink.v1` Protobuf 格式。 | 现有 `backend-rdkafka` 全部单元/集成测试零回归。 |
| **Phase 2.B** | **落地 `backend-pure-rust` (`rskafka 0.6.0`)** | 实现 `RskafkaBackend`（`ClientBuilder` + `rustls/aws-lc-rs` + `SaslConfig` PLAIN/SCRAM + `TopicPartitionRouter` Murmur2 路由 + Per-Partition `BatchProducer` 池 + 可选 Direct-Partition 下行消费者）；CI 新增 `aarch64-unknown-linux-musl --no-default-features --features "...,kafka-pure-rust"` 全静态交叉编译构建验证。 | - 零 C 依赖成功编译出全静态 ARM64 musl 网关单二进制；<br>- 针对 Redpanda / Apache Kafka 3.8+ 完成 TLS + SCRAM-SHA-256 + LZ4/Zstd 10 万条/秒上行压测，确认 P99 延迟低于原 `rdkafka` 1ms 轮询基线。 |
| **Phase 2.C** | **生态追踪与长远收敛评估** | 持续追踪 `rskafka` 后续大版本（及 Rust 社区基于 `kafka-protocol` 的纯 Rust Consumer Group 实现成熟度）；若纯 Rust 生态补齐稳定的 Consumer Group 协调器与幂等生产者，再评估将 `backend-pure-rust` 升级为全平台默认后端。 | 形成年度技术雷达复审报告，决定是否废弃 `backend-rdkafka` 默认项。 |

---

## 第四章：总里程碑排期与本轮（Stage 0–6）架构预留点强制检查表

### 4.1 下一阶段（P2）总里程碑排期与依赖拓扑

三大模块虽各自边界清晰，但存在 3 条高价值工程协同链路，需按如下拓扑编排顺序落地，最大化代码复用并避免返工：

```mermaid
flowchart LR
    subgraph S06["本轮重构基线 (Stage 0–6, 已锁定)"]
        BASE1["静态内置插件 + gRPC-UDS SPI"]
        BASE2["SQLite WAL + data/state/northward/ 自治目录"]
        BASE3["jaq-core 3.1.2 替换 JMESPath + Codec 抽象"]
        BASE4["ThingsBoard 拆出单文件二进制 Checkpoint"]
    end

    subgraph P21["Phase 2.1 (W1–W4): MQTT v5 + Protobuf 底座"]
        M_A1["ng_gateway.uplink.v1 .proto + Codec 统一升级"]
        M_A2["ng-plugin-mqtt (rumqttc-v5-next 0.35.0)<br/>CustomV5 + Topic Alias + jaq 映射"]
    end

    subgraph P22["Phase 2.2 (W5–W8): 断网续传 + 下行控制闭环"]
        M_B1["RingWalBuffer 分段 WAL + 双轨零写盘状态机<br/>(Live-First / Strict-FIFO / 令牌桶限速)"]
        M_A3["MQTT v5 Response Topic + Correlation Data<br/>+ Message Expiry 控制闭环"]
    end

    subgraph P23["Phase 2.3 (W9–W13): Sparkplug B 3.0 + 纯 Rust Kafka"]
        M_A4["Sparkplug B 3.0 (ISO/IEC 20237) 状态机<br/>复用 M_B1 is_historical 补传 + TCK 认证"]
        M_C1["KafkaTransportBackend 解耦 +<br/>backend-pure-rust (rskafka 0.6.0) + musl CI"]
    end

    subgraph P24["Phase 2.4 (W14–W16): 工业现网长稳与双后端收口"]
        M_ALL["掉电模拟混沌测试 / 8GB eMMC 7天耐力压测 /<br/>Ignition+EMQX+Kafka 全链路联调认证"]
    end

    BASE1 --> M_A1
    BASE2 --> M_B1
    BASE3 --> M_A1
    BASE4 --> M_A2
    M_A1 --> M_A2
    M_A1 --> M_C1
    M_A2 --> M_A3
    M_B1 --> M_A4
    M_A3 --> M_A4
    M_A4 --> M_ALL
    M_B1 --> M_ALL
    M_C1 --> M_ALL

    style S06 fill:#f1f5f9,stroke:#475569
    style P21 fill:#e0f2fe,stroke:#0284c7
    style P22 fill:#ecfdf5,stroke:#059669
    style P23 fill:#fef3c7,stroke:#d97706
    style P24 fill:#f3e8ff,stroke:#7c3aed
```

---

### 4.2 本轮（Stage 0–6）架构预留点强制检查表

> [!CAUTION]
> **执行铁律**：本检查表直接作为本轮重构（Stage 0–6）各对应原子会话（`S2.1`–`S5.3`）的 **Definition of Done（完成门禁）**。本轮不编写 MQTT v5 插件、WAL 缓冲引擎或 `rskafka` 后端实现，但以下 **16 项架构挂点必须在本轮精准预留到位**，否则 P2 将被迫再次破坏 SPI、数据库 Schema 或 OpenAPI 契约！
>
> **红队精修闭环复核结论（2026-12-31）**：经跨文档逐项核对与精修，下表 **全部 16 项架构预留挂点（R-01 ~ R-16）现已在 `redesign/05`、`redesign/06`、`redesign/07`、`redesign/10`、`redesign/11`、`redesign/12` 中 100% 闭环对齐落地**（零断链、零命名漂移）。

| 编号 | 归属 Stage / 会话 | 负责 Crate / 模块 | 必须预留的精确接口、字段或架构挂点 | 服务于 P2 哪项能力 | 跨文档闭环对齐状态（100% 已闭环） | 验收检查方式 |
| :---: | :---: | :--- | :--- | :--- | :--- | :--- |
| **R-01** | `Stage 2 (S2.7)`<br/>*(gRPC 随 `S5.1`)* | `ng-gateway-spi`（新收敛的插件 SPI） | 在 `NorthwardInitContext`（对齐现网 [sdk/src/northward/mod.rs](../../../ng-gateway-sdk/src/northward/mod.rs#L84-L110)）新增宿主授予的只读路径字段 **`pub state_dir: PathBuf`**，精确指向 `data/state/northward/<plugin_type>/app_<app_id>/`，宿主启动前自动创建目录并管理清理生命周期。 | 模块 A（MQTT v5 Checkpoint / Sparkplug `bdSeq`）、模块 B（WAL `buffer/`）、模块 C（`rskafka` 可选偏移量） | **已 100% 闭环**：`05`（自治运行态目录规范）+ `06`（内置 `NorthwardInitContext.state_dir` 结构体及外部 gRPC `ConfigureAppRequest.state_dir`） | 代码审阅确认无任何插件自行拼接全局数据目录 |
| **R-02** | `Stage 2 (S2.7)`<br/>*(透传随 `S4.2`)* | `ng-gateway-spi` | 在投递请求上下文中新增轻量元数据字段 **`pub delivery_meta: DeliveryMeta`**，包含 `is_replay: bool`（默认 `false`）、`trace_id: Option<Arc<str>>`、`enqueued_at_ms: i64`、`expire_at_ms: Option<i64>`，透传至 `NorthwardPlugin::deliver_batch(...)`。 | 模块 A（MQTT v5 `User Properties` / `Message Expiry`、Sparkplug B `is_historical`）、模块 B（补传包标识） | **已 100% 闭环**：`06`（`ng-gateway-spi` 固化 `DeliveryMeta` 结构体与 `deliver_batch` 参数签名）+ `07`（`AppActor` 投递环透传） | SPI 编译通过，默认构造零分配 |
| **R-03** | `Stage 2 (S2.7)` | `ng-gateway-spi` | 在 `NorthwardError` 中显式提供分类判定 `is_retryable_for_outbox(&self) -> bool`，严格区分 **`Backpressure` / `NotConnected` / `Timeout`（可触发模块 B 溢写重传）** 与 **`PayloadRejected` / `ConfigurationError`（不可重试死信）** 两类终态错误码。 | 模块 B（双轨状态机溢写触发判定与防毒丸死循环） | **已 100% 闭环**：`06`（`ng-gateway-spi::error::NorthwardError` 完整枚举与分类方法） | 单元测试覆盖错误分类穷举匹配 |
| **R-04** | `Stage 2 (S2.6–S2.7)` | `ng-gateway-spi` / `ng-gateway-types` | 为下行控制抽象 `ControlRequest` / `ControlOutcome`（覆盖 `WritePoint` / `Command`）预留可选路由回执信封字段 **`pub reply_envelope: Option<ReplyEnvelope>`**（携带不透明的 `reply_topic: Option<String>` + `correlation_data: Option<Bytes>`），在请求 → 执行 → 应答全链路原样透传。 | 模块 A（MQTT v5 `Response Topic` + `Correlation Data` 零状态表回传） | **已 100% 闭环**：`02` / `04` / `06`（`ReplyEnvelope` 结构体与 `ControlRequest`/`ControlOutcome` 全链路透传字段） | 下行控制回环测试透传验证 |
| **R-05** | `Stage 2 (S2.7)` | `ng-gateway-spi` | 抽提并固化 **`#[async_trait] pub trait OutboxBuffer`**（确保 `Option<Box<dyn OutboxBuffer>>` dyn-compatible 零 `E0038`）与 `DeliveryPolicyMode` 枚举（见[第 2.5 节](#25-与本轮-latestdelivery--northwardpluginhandle-的-trait-预留接口)）；本轮运行时仅接受 `DeliveryPolicyMode::LatestOnly`，若配置传入 `DiskStoreAndForward` 返回明确的 `FEATURE_NOT_IMPLEMENTED`（`501`/`422`）而非反序列化报错，保持向前 Schema 稳定。 | 模块 B（P2 无侵入接入 `AppActor`） | **已 100% 闭环**：`06`（`ng-gateway-spi` 固化 `#[async_trait] OutboxBuffer` 与 `DeliveryPolicyMode`）+ `13` §2.5 | 反序列化单测 + API 校验测试 + `Box<dyn OutboxBuffer>` 编译门禁 |
| **R-06** | `Stage 2 (S2.1 / S2.7)` | `ng-gateway-northward-codec`（并入 `ng-gateway-spi`） | 在以 **`jaq-core 3.1.2` + `jaq-std 3.0.4` + `jaq-json 2.0.3`** 替换 `third-party/jmespath` 时，同步引入统一的 `trait UplinkEncoder: Send + Sync` 抽象，将“输出格式”与“路由模板渲染”解耦，支持输出 `EncodedPayload { bytes: Bytes, format_indicator: PayloadFormatKind, content_type: &'static str }`（区分 UTF-8 JSON 与 Binary Protobuf）。 | 模块 A（JSON / `jaq` / Protobuf / Sparkplug B 共用编解码接口）、模块 C（Kafka Protobuf 升级） | **已 100% 闭环**：`06`（统一 `UplinkEncoder` Trait + `EncodedPayload` 与 `PayloadFormatKind`） | 编解码单元测试验证 JSON 与模拟 Binary 编码器并存 |
| **R-07** | `Stage 2 (S2.1 / S2.7)` | `ng-gateway-northward-codec`（并入 `ng-gateway-spi`） | 封装 `jaq-core 3.1.2` 为可复用的 `CompiledJaqFilter` 组件（编译期裁剪 `while`/`until`/`repeat`/`recurse` 与递归 `def` 安全子集，并内置 `max_output_bytes` + `max_eval_steps` 防 DoS 护栏），避免将其硬编码在 Kafka/Pulsar 内部，使 `ng-plugin-mqtt` 零重复代码直接复用。 | 模块 A（自定义 JSON 重塑映射） | **已 100% 闭环**：`06`（`jaq-core 3.1.2` 真实 3.x API + `CompiledJaqFilter` 安全子集与步数/体积硬熔断） | 恶意死循环/大输出 `jq` 表达式防 DoS 单测 |
| **R-08** | `Stage 2 (S2.7)`<br/>*(TB 清理随 `S3.5`)* | `ng-gateway-northward-codec`（并入 `ng-gateway-spi`） | 扩充 `UplinkPayloadConfig`（[payload/mod.rs](../../../ng-gateway-northward-codec/src/payload/mod.rs#L114-L143)）并采用 serde `#[serde(tag = "mode")]` 开放式变体设计，确保 P2 新增 `ProtobufV1` 与 `SparkplugB` 变体不破坏旧配置 JSON 兼容；同步彻底清理 `thingsboard` 中误导性的伪 `protobuf` 选项。 | 模块 A & 模块 C 统一载荷格式枚举 | **已 100% 闭环**：`06`（`UplinkPayloadConfig` 开放式标签枚举 + 清理 `thingsboard` 伪 `protobuf`） | 历史配置 JSON 兼容回归测试 |
| **R-09** | `Stage 4 (S4.2)` | `ng-gateway-core`（`AppActor`） | 精简重构 [latest_delivery.rs](../../../ng-gateway-core/src/northward/latest_delivery.rs#L1-L120) 与 [actor/mod.rs](../../../ng-gateway-core/src/northward/actor/mod.rs#L1-L150) 剥离配额代码后，将 `AppActor` 对 `LatestDelivery` 的直接持有抽象为内部 `enum DeliveryEngine { Latest(ExclusiveLatestLedger) /* P2: StoreAndForward(Box<dyn OutboxBuffer>) */ }`（及 `Option<Box<dyn OutboxBuffer>>` 挂点与 `is_replay` 透传），隔离调度与存储。 | 模块 B（P2 零重写接入 `AppActor` 主循环） | **已 100% 闭环**：`07`（`AppActor` 引入 `DeliveryEngine` 抽象封装与 `OutboxBuffer` 可选挂点） | 架构审阅确认 `AppActor` 不泄漏 `ExclusiveLatestLedger` 内部槽位细节 |
| **R-10** | `Stage 3 (S3.1)` +<br/>`Stage 5 (S5.3)`<br/>*(清理随 `S4.3`)* | `ng-gateway-storage` + `ng-gateway-core`（含 Support Bundle `PathGuard`） | 落实 `data/state/northward/` 物理隔离目录规范（`S3.1`）：App 删除事务提交后自动异步清理 `data/state/northward/<plugin>/app_<id>/`（`S4.3`）；Support Bundle **`PathGuard` 硬排除 `data/state/**`**（`S5.3`，仅采集缓冲统计 JSON，绝不打包数百 MiB WAL/Checkpoint 文件），并为未来独立离线备份预留物理隔离边界（本轮不纳入 `VACUUM INTO` 热备）。 | 模块 A（Checkpoint）& 模块 B（WAL 目录治理与防诊断包膨胀） | **已 100% 闭环**：`05`（`data/state/northward/` 物理隔离目录与删除清理契约）+ `12`（`PathGuard` 绝对禁采红线已纳入 `data/state/**` + `SEC-14` 红队门禁） | 集成测试验证删除 App 同步清理状态目录、Support Bundle 0 字节含 `data/state/` |
| **R-11** | `Stage 3 (S3.2)` | `ng-gateway-common`（Metrics） | 在精简 `prometheus-client 0.26.0` 指标集时，预留模块 B 与 MQTT v5 的标准指标命名空间前缀（低基数，仅 `app_id` 标签）：`ng_gateway_northward_disk_buffer_bytes`、`ng_gateway_northward_disk_buffer_records`、`ng_gateway_northward_disk_buffer_dropped_total`。 | 模块 B（可观测性统一规范） | **已 100% 闭环**：`10` / `11`（低基数 Prometheus 命名空间约定对齐） | 指标规范文档锁定，防基数爆炸门禁检查 |
| **R-12** | `Stage 3 (S3.1)` | `ng-gateway-storage` / `sea-orm-migration` | 在北向 `app` 表的 `queue_policy` JSON 列中预留 `mode` 字段扩展空间；**禁止**在 SQLite 表级 CHECK 约束中硬死锁仅允许旧字段名（仅保留 `CHECK (json_valid(queue_policy))`），确保 P2 新增 `disk_store_and_forward` 策略无需再次破坏表结构。 | 模块 B（零 Schema 破坏平滑启用） | **已 100% 闭环**：`05`（`app.queue_policy` 仅校验 `json_valid`）+ `08`（DTO 命名统一对齐 `queue_policy`） | Migration 脚本审阅 |
| **R-13** | `Stage 3 (S3.2 / S3.5)` | `ng-gateway-northward/thingsboard` | 将 ThingsBoard 中久经考验的 **双泳道信号量/优先级调度（`Data`/`Reply`）** 与 **单文件二进制原子 Checkpoint（`LocalCheckpointStore` / `mqtt_checkpoint.bin`）** 在剥离主库 SQLite 时编写为插件无关的独立模块（`DualLaneMqttEngine` + `LocalCheckpointStore`），便于 P2 直接复用于 `ng-plugin-mqtt`。 | 模块 A（零重复造轮子，加速 Phase 2.1 交付） | **已 100% 闭环**：`05`（剥离主库单文件原子 Checkpoint）+ `06`（抽取插件无关 `DualLaneMqttEngine` + `LocalCheckpointStore`） | 模块边界审阅，无 ThingsBoard 特定 Topic/Payload 耦合 |
| **R-14** | `Stage 3 (S3.5)`<br/>*(Feature 装配随 `S4.4`)* | `ng-gateway-northward/kafka` | 在本轮静态化内置插件改造时，将 `ng-plugin-kafka` 设为 `ng-gateway-bin` 的独立可选 Cargo Feature（`northward-kafka`），统一内部抽象名为 **`KafkaTransportBackend`**（显式 RPITIT `+ Send` + `KafkaTransportDispatcher` 静态枚举分派，兼容 `rustc 1.99.1` 无 RTN），并保持 `config.rs` 纯 Serde 定义**零引用 `rdkafka::*` 类型**。 | 模块 C（P2 零阻力切换 `backend-pure-rust` 与 `backend-rdkafka` 双后端） | **已 100% 闭环**：`06`（统一命名 `KafkaTransportBackend` 与 Cargo Feature 边界）+ `13` §3.3（RPITIT `+ Send` 与静态分派落地） | `cargo tree` 与模块 import 审计 |
| **R-15** | `Stage 2 (S2.6)`<br/>*(DDL 约束随 `S3.1`)* | `ng-gateway-types` | 在 `DataType` 保持当前 15 个整型判别值 `0..=14` 永久冻结不变（append-only），为未来 `Array` 扩展预留高位编号，确保 `ng_gateway.uplink.v1` `.proto` 与 Sparkplug B 映射表长期二进制兼容。 | 模块 A（Protobuf v1 长期线缆兼容性） | **已 100% 闭环**：`04`（`DataType` 判别值冻结）+ `05`（`CHECK (data_type BETWEEN 0 AND 14)`） | 契约单测断言全部 `DataType as i16` 枚举值稳定 |
| **R-16** | `Stage 4 (S4.5–S4.6)` | `ng-gateway-ui` + `utoipa` OpenAPI | 在重构北向 App 编辑页投递策略 Tab 时，将表单结构组织为独立的 `DeliveryPolicySection`（支持按 `mode` 条件渲染扩展字段，本轮仅开放 `latest_only` 选项），并在 `utoipa` 生成的 OpenAPI Schema 中保留 `DeliveryPolicyMode` 判别联合类型。 | 模块 A & 模块 B 前端零重写平滑扩展 | **已 100% 闭环**：`06`（后端 `DeliveryPolicyMode` 枚举）+ `11`（移除本轮越界 `disk_store_and_forward` 表单写死逻辑，保留 `DeliveryPolicyMode` 扩展位） | OpenAPI 生成产物 `openapi.d.ts` 含 `DeliveryPolicyMode` 联合类型 |

---

## 附：变更影响边界声明

- 本文件为 **纯只读架构蓝图设计文档**，未对 `ng-gateway` 仓库根目录 仓库进行任何源码、配置或构建目录修改。
- 全部三大专项（通用 MQTT v5 + Protobuf / Sparkplug B 3.0、边缘断网续传 Store-and-Forward、纯 Rust `rskafka` 双后端演进）均锁定为 **下一阶段（P2）专项研发任务**；本轮（Stage 0–6）仅落地第 4.2 节列出的 16 项低成本、零风险架构预留挂点。
