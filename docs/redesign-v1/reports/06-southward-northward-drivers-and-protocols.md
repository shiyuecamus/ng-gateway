# 维度 6：南北向驱动与工业协议栈 深度架构审计报告

> **审计范围**：`ng-gateway-sdk`、`ng-gateway-southward-transport`、`ng-gateway-northward-codec`、`ng-gateway-native`、`ng-gateway-engineering/*`、全部 10 个南向驱动、6 个自研工业协议栈、4 个北向插件，以及 `third-party/` 协议栈相关分支依赖。  
> **审计原则**：只读审计、零妥协设计观、实事求是（肯定扎实实现，直击根本病灶）、结合国际工业协议标准与 Rust 生态最新实践。

---

## 1. 执行摘要（Executive Summary）

`ng-gateway` 在**工业协议语义严谨度**和**内存/控制安全边界**方面展现了极高的工程水准——其在自研协议栈（IEC 61850、IEC 60870-5-104、S7、MC、DL/T 645、CJ/T 188）中对有界解码（`DecodeBudget`）、控制操作物理坐标防重入（`ControlBinding`）、防过期报文下发（`Guarded<T>`）、精确数值转换（`ValueCodec` / `IntegerTransform`）、质量位与源时间戳保真（`SourceQuality` / `TimeQuality`）等方面的设计，远超一般开源物联网网关水平。

然而，站在**架构演进性、现场互操作性、开发效率与系统总体复杂度**的零妥协视角审视，当前南北向驱动与协议栈体系存在 **6 项结构性架构失衡与核心缺口**：

1. **为 `cdylib` 动态库 ABI 与手动堆记账付出灾难性工程税**：
   - `ng-gateway-sdk`（45.7k LOC src）中仅 `ffi/` 就独占 **19,160 LOC（42.0%）**，叠加上 `ng-gateway-native`（10,740 LOC），系统背负了 **~30,000+ LOC 纯 C ABI v5 胶水**；全部 14 个内置驱动/插件以 `cdylib` 方式构建，各自携带独立 Tokio 运行时（`LIBRARY_RUNTIME`）与重复静态依赖（甚至连 `ng-gateway-sdk` 都无条件绑入了 Excel 引擎 `calamine` + `rust_xlsxwriter`）。
   - 更深层的副作用是：为了跨动态库边界追踪内存，网关在仓库内 fork/vendor 了 **29 个上游 crate**（仅 `async-opcua-*`、`dnp3`、`rust-ethernet-ip*`、`pulsar` 协议相关分支就超过 **104.7 万行 Rust 代码**），且把底层 `std::alloc::Layout::array::<T>` / `try_reserve_exact` 逐字节手工记账下推到了每一个业务驱动中。
2. **南向传输层严重缺位导致跨驱动大量复制粘贴**：
   - `ng-gateway-southward-transport` 仅有 **657 LOC src**（只做了 DNS+TCP 建连与调试隔离绑定），**完全缺失**串口总线引擎、半双工帧收发、TCP_NODELAY/Keepalive、请求-响应串行/多路复用调度与写边界守卫。
   - 结果导致 **5 个驱动各自复制了一份 `write_guard.rs` (`Guarded<T>`)**，2 个仪表驱动各自重写 `MeterBus`，新建一个最小南向驱动平均需要 **3,000–5,000 LOC** 样板代码。
3. **关键工业现场互操作缺陷与单点故障放大器（P0 级生产隐患）**：
   - **Modbus RTU 硬拒绝 `8N1`**（强制无校验必须配 2 停止位），会导致现场 90%+ 出厂默认 `9600-8N1` 的工业仪表直接配不通；**Modbus String 解码套用通道 `word_order`** 导致 `CDAB` 模式下字符串全字倒序；**Modbus TCP 声明 `concurrent(8)` 却被单 `Mutex` 锁死为伪并发**，且遗漏 `TCP_NODELAY`；任意批读异常直接中断整组采集无降级。
   - **OPC UA 订阅初始化遇到任意 1 个坏点即拖垮整条通道**（其余正常点位全部中断并陷入重连循环）。
   - **DL/T 645 & CJ/T 188 在 RS-485 多表总线上，任意 1 块表超时或出现 1 字节噪声即销毁整条总线连接**，引发其余几十块电/水表全线断连重建。
   - **EtherNet/IP 硬编码 `max_packet_size: 504`**（未协商 ControlLogix 4002 字节 Large Forward Open，吞吐损失 ~7×）且 `continue_on_error: false` 单 tag 错拆毁连接池。
4. **IEC 61850 体量极度膨胀与离线/在线职责耦合**：
   - 仅 IEC 61850 一个协议族就高达 **105,566 LOC**（协议 64.5k + 驱动 38.0k + 工程 3.1k），占全仓南向与协议栈总代码的 **~47%**；其中近 **20k LOC** 是离线 IEC 61850-7-7 NSD 命名空间与工程编译器，却直接内嵌在运行时协议栈 crate 中；且驱动单文件 `session/mod.rs` 长达 **2,996 LOC**。
5. **北向协议栈严重偏离“MQTT v5 + Protobuf/JSON”战略目标**：
   - 全仓**没有任何通用 MQTT v5 或 Sparkplug B 北向插件**；唯一的 MQTT 插件 `thingsboard` 绑定的是 **MQTT 3.1.1（`rumqttc-v4-next`）** 且仅支持 ThingsBoard 私有 Gateway API Topic。
   - `ng-gateway-northward-codec` **完全不支持 Protobuf**（仅支持 JSON），`thingsboard` UI Schema 暴露了 `message_format = protobuf` 但在代码里直接报错拒绝（且 ThingsBoard 官方 Gateway API 本身仅原生支持 JSON）。
6. **边缘采集共性能力缺口**：
   - 全仓**完全缺失数值死区（Absolute / Percent Deadband）与最小/最大上报间隔抑制**；`ReportType::Change` 仅做精确相等比对，模拟量微弱波动将造成云端带宽与 TSDB 写入风暴。

---

## 2. 全量协议与驱动评估矩阵

### 2.1 自研协议栈评估矩阵（6 个）

| 协议栈 Crate | 代码规模 (src / test LOC) | 规范覆盖与核心亮点 | 核心缺陷与局限 | 综合评级 |
| :--- | :---: | :--- | :--- | :---: |
| **`ng-proto-iec61850`** | 37,359 / 27,119 | `#![forbid(unsafe_code)]`；BER 共享 `DecodeBudget`（防 ASN.1 炸弹）；RFC 1006 TPKT/COTP Class-0；OSI Session/Pres/ACSE；MMS Read/Write/Report(URCB/BRCB)/CO(SBO/SBOw/Direct)；GOOSE 解码；SCL/NSD 解析 | 离线 NSD 编译器（9.7k）与工程验证（7.1k）混入在线协议栈，导致体积失控；未实现 GOOSE Publish、SV (9-2)、SGCB、文件传输；Crate 自身声明尚未达到 IEC 61850-8-1 完整一致性 | **B+**（内核扎实，体量与边界失控） |
| **`ng-proto-iec104`** | 4,558 / 3,133 | APCI/ASDU 全标准 TypeId（含监控、控制、系统、参数、文件、IEC 62351-5 安全）；严格 `k/w/t1/t2/t3` 窗口与链路状态机；15-bit 序列号回绕；CP56Time2a/CP24Time2a/CP16 完整保留 IV/SU/SUB 标志 | `CP56Time2a::fields_valid` 严格校验所有保留位为 0 且周几必须吻合日历，面对部分老旧现场 RTU 非标准时间戳时缺少可选宽松模式 | **A**（教科书级实现） |
| **`ng-proto-s7`** | 3,266 / 654 | ISO-on-TCP/COTP/PDU 协商；`ReadPlan` 多变量按地址排序、去重、gap 合并与分包；**跨批拆分的 String 自动标记 `Segmented` 防数据撕裂**；完整地址语法解析（DB/M/I/Q/T/C/L/V/PI） | 仅支持经典 S7comm（绝对地址 PUT/GET），不支持 S7-1200/1500 **S7commPlus（符号寻址/优化块/TLS）** | **A-**（经典 S7 极佳，缺 S7commPlus） |
| **`ng-proto-mc`** | 2,789 / 1,216 | 完整覆盖 **1E / 3E / 4E** 二进制帧；支持批量规划（`planner.rs`）与 **ReadRandom / WriteRandom** 离散点读写（含厂商权重预算 12/WORD, 14/DWORD）；4E 序列号精确匹配 | 不支持 ASCII 帧模式；未覆盖 SLMP 扩展帧（如远程密码解锁/CPU 型号读取） | **A-**（二进制帧完备严谨） |
| **`ng-proto-dlt645`** | 1,056 / 418 | 严谨支持 1997 / 2007 双版本；0x33 加减偏置；`Scan::inspect` 抗噪声帧重同步；支持多帧后续数据读取（`has_more`）与安全写操作（操作者代码/密码） | 仅支持传统 645 帧结构，未覆盖国内新国网 **DL/T 698.45（面向对象电表协议）** | **A-**（精炼准确） |
| **`ng-proto-cjt188`** | 1,388 / 509 | 准确区分 2004 / 2018 版本（D3 加密标志、拒绝将 D5 误判为续传、无 0x33 偏置）；7 字节 BCD 地址与仪表类型码校验；线空闲窗口建模 | **协议与驱动均未实现写/控制服务**（如水/气/热表核心的阀门开关 `0x04`、校时、写地址） | **B**（只读扎实，缺控制闭环） |

### 2.2 南向驱动评估矩阵（10 个）

| 南向驱动 | 代码规模 (src / test LOC) | 底层传输 / 依赖 | 采集与控制机制 | 核心问题（详见第 4 节） | 综合评级 |
| :--- | :---: | :--- | :--- | :--- | :---: |
| **`iec61850`** | 22,198 / 15,813 (+工程 3,077) | 自研协议 + `rustls` + `pcap`(Unix) | 轮询 + URCB/BRCB(EntryID 续传) + L2 GOOSE 订阅 + CO(Direct/SBO/SBOw) | `session/mod.rs` 单文件 2,996 LOC；强制链接 `libpcap`（不支持 Windows GOOSE，需 `CAP_NET_RAW`）；控制 UTC TimeQuality 硬编码 `0x3f`（未同步） | **B+** |
| **`iec104`** | 9,433 / 4,416 | 自研协议 + TCP | 报告驱动 + 启动/周期总召(GI)/电度召唤 + 遥控(SBO/Direct) + 调试观测 | `handle/mod.rs` 单文件 1,851 LOC 偏臃肿；缺少对部分老旧 RTU 非规范 CP56Time2a 的兼容开关；无多主站冗余连接（IEC 104 冗余组） | **A-** |
| **`opcua`** | 10,425 / 3,414 (+codegen 2,108) | fork `async-opcua-*` (0.19) | 订阅(多 Subscription 分片) + 轮询 + Method/Write + 隔离 Browse | **单一坏点导致 `CreateMonitoredItems` 整条通道初始化失败死循环**；仅支持标量 (`ValueRank == -1`) 不支持数组/结构体；强依赖 10 个 fork crate | **B-** |
| **`modbus`** | 4,875 / 2,534 | `tokio-modbus` (0.17) + `tokio-serial` | 连续地址合并批读 + 预编译计划 + 单/多写（带回显校验） | **RTU 硬拒绝 `8N1`（现场灾难）**；**String 编解码套用 `word_order` 导致倒序**；**TCP 宣称 `concurrent(8)` 实为单 `Mutex` 串行且缺 `TCP_NODELAY`**；缺失 RTU-over-TCP 与 ASCII；批读单异常无二分降级 | **C+** |
| **`s7`** | 4,323 / 1,896 | 自研协议 + TCP | 预编译 ReadVar 合并计划 + AmQ 窗口 + 写边界守卫 | 仅支持经典 S7comm，UI Schema 未对 S7-1200/1500 提示关闭优化块与启用 PUT/GET；未复用公共 `Guarded<T>` | **A-** |
| **`ethernet-ip`** | 4,871 / 5,638 | fork `rust-ethernet-ip` + `-protocol` | CIP 会话池并发批读 + 别名去重 + 单 Tag 写 | **硬编码 `max_packet_size: 504`**（不支持 4002B Large Forward Open）；**`continue_on_error: false` 单 Tag 错拆毁连接池**；写未用 MSP(0x0A) 批写；深度 fork 维护重 | **B-** |
| **`dnp3`** | 5,567 / 2,594 | fork `dnp3` (Step Function I/O) | SOE 回调 + 周期完整性/事件扫描 + CROB/AO(SBO/Direct) + 重启 | **TCP 模式遗漏 `connect_timeout_ms`**；`NoopStateListener` 吞掉链路断开事件；内外双层重连循环嵌套；单通道仅支持 1 个 `remote_addr`（RS-485 无法多从站） | **B** |
| **`mc`** | 3,163 / 1,390 | 自研协议 + TCP | 预编译 Batch/Random 读计划 + 写边界守卫 | **4E 帧虽带 serial 却被 `ConnectionTask` 强制单飞串行**，未发挥并发；仅支持 Binary 不支持 ASCII；重复拷贝 `write_guard.rs` | **B+** |
| **`dlt645`** | 3,735 / 2,732 | 自研协议 + Serial/TCP | 预编译按 DI 合并读 + 续传帧 + 写数据/清零 | **RS-485 任意 1 块表超时/1 字节噪声即销毁整条总线重连**；唤醒前导强制 0 或 4 个 `0xFE`（拒 2/3 个）；重复拷贝 `write_guard.rs` & `MeterBus` | **C+** |
| **`cjt188`** | 2,955 / 1,549 | 自研协议 + Serial/TCP | 预编译按 DI 合并读 + 线空闲窗口 | **完全无写/控制实现（不支持水/气/热表开关阀）**；与 DL/T 645 相同的 RS-485 单表故障拆毁整条总线缺陷；重复拷贝 `write_guard.rs` & `MeterBus` | **C+** |

### 2.3 北向插件评估矩阵（4 个）

| 北向插件 | 代码规模 (src / test LOC) | 底层传输 / 依赖 | 上下行与确认语义 | 核心问题（详见第 5 节） | 综合评级 |
| :--- | :---: | :--- | :--- | :--- | :---: |
| **`thingsboard`** | 12,657 / 2,317 | `rumqttc-v4-next` (=0.34, **MQTT 3.1.1**) | 双泳道（Data/Reply 防饿死）+ 分包 Chunking + 手动 Ack + 持久化 Checkpoint + 全认证/Provision + RPC/共享属性下行 | **不是 MQTT v5**；UI Schema 含**伪 `protobuf` 选项**（运行时直接报错）；`session/mod.rs` 单文件 **3,026 LOC**；无法对接通用 MQTT Broker / UNS / Sparkplug B | **B+**（TB 专用很稳，但缺通用 MQTT v5） |
| **`opcua-server`** | 8,964 / 1,513 | fork `async-opcua-server` (0.19) | 动态地址空间 + 精准质量位/断连映射 (`BadNoCommunication`) + `SampleMetadata` 伴生属性 + 同步 Write 反控闭环 + 外部广告端点解耦 | **仅支持 `ANONYMOUS` 用户令牌**（无 Username/Password 或 X.509 UserToken 认证）；高度依赖 fork 的 `async-opcua-*` | **A-** |
| **`pulsar`** | 5,736 / 5,901 | fork `pulsar` | 精确分区单 Topic 路由（防分区生产者爆炸）+ 强 Receipt 确认 + 持久化注册边界下行消费闭环 + 四种压缩 | 依赖 fork `pulsar`；仅 JSON 编码（无 Protobuf / Schema Registry）；禁用原生 batching 后小包高频吞吐依赖 Core 批大小 | **B+** |
| **`kafka`** | 4,735 / 1,555 | `rdkafka` (=0.39, **C `librdkafka`** + vendored OpenSSL) | 独立 OS 线程驱动 `BaseProducer`/`BaseConsumer` + Delivery Token 精确回调 + 手动 Offset 提交 + 强持久化注册闭环 | 引入 C/C++ `librdkafka` + `cmake` + `libsasl2` 重构建链（且打包进 `cdylib`）；仅 JSON 编码（无 Protobuf / Avro / Schema Registry）；`BaseProducer` 轮询需 1ms `DELIVERY_POLL` 唤醒延迟 | **B+** |

---

## 3. 公共抽象层深度剖析

### 3.1 `ng-gateway-sdk` 与 `ng-gateway-native`：30,000+ LOC 的 `cdylib` 税与依赖污染

通过统计 `ng-gateway-sdk/src`（45,677 LOC）与 `ng-gateway-native/src`（10,740 LOC）的模块分布，暴露出一个触目惊心的结构现实：

| 模块 | 文件数 | src LOC | 占比 | 职责评估 |
| :--- | :---: | :---: | :---: | :--- |
| `ng-gateway-sdk/src/ffi/` | 51 | **19,160** | **42.0%** | 全部为 C ABI v5 跨动态库桥接代码 |
| `ng-gateway-native/src/` | 40 | **10,740** | — | 宿主机侧 `libloading` / ABI v5 解析与封送 |
| `ng-gateway-sdk/src/ui_schema/` | 3 | **4,797** | **10.5%** | 动态表单 Schema **外加 Excel 导入/导出模板引擎** |
| `ng-gateway-sdk/src/southward/` | 19 | 5,458 | 11.9% | 南向 Trait / Model / Commissioning / ValueCodec |
| `ng-gateway-sdk/src/northward/` | 11 | 3,728 | 8.2% | 北向 Trait / Envelope / SupervisedPlugin |
| `ng-gateway-sdk/src/supervision/` | 7 | 1,383 | 3.0% | `SupervisorLoop` / `HandleCell` / `Connector` / `Session` |

核心问题剖析：
1. **每驱动独立 Tokio Runtime 与全量静态复制**：
   - 如 [ng-gateway-sdk/src/southward/mod.rs](../../../ng-gateway-sdk/src/southward/mod.rs#L420-L445) 与 [ng-gateway-sdk/src/southward/transport/mod.rs](../../../ng-gateway-sdk/src/southward/transport/mod.rs#L55-L64) 所示，因为全部 14 个内置驱动/插件被编译为 `cdylib`（见各 `Cargo.toml` 的 `crate-type = ["cdylib", "rlib"]`），为了避免跨 dylib 边界的 Tokio TLS 崩溃，每个动态库都必须静态初始化独立的 `LIBRARY_RUNTIME`（独立线程池！）、独立链接一份 `tokio` + `serde` + `tracing` + `rustls` + `ng-gateway-sdk`。若同时加载 10 个驱动 + 4 个北向插件，单进程内将存在 **15 套独立 Tokio 运行时**，不仅浪费大量线程上下文切换与常驻内存，还迫使团队维护 ~30k LOC 的 C ABI v5 封送层。
2. **SDK 依赖严重失控（拖入 Excel 引擎）**：
   - [ng-gateway-sdk/Cargo.toml](../../../ng-gateway-sdk/Cargo.toml#L93-L97) 无条件依赖 `rust_xlsxwriter`、`calamine`、`zip`、`quick-xml`、`regex`、`tokio-serial`、`tracing-subscriber`。Excel 模板生成与解析（[ng-gateway-sdk/src/ui_schema/mod.rs](../../../ng-gateway-sdk/src/ui_schema/mod.rs#L12-L16)）纯粹是宿主机 Web/CLI 层的功能，却被塞进 SDK 中导致**每一个南向/北向 cdylib 都编译并携带了一整套 Excel 读写引擎**！
3. **手动堆内存记账污染业务驱动**：
   - 为了满足宿主跨 FFI 的 `ByteBudget` 内存上限契约，驱动被迫在业务代码中大量手写 `Layout::array::<T>(count)`、`try_reserve_exact`、`if vec.capacity() != cap` 甚至估算 `Arc` 两个 usize 引用计数头的字节数（如 [dnp3/src/handler.rs](../../../ng-gateway-southward/dnp3/src/handler.rs#L54-L66)、[ethernet-ip/src/collect/plan.rs](../../../ng-gateway-southward/ethernet-ip/src/collect/plan.rs#L84-L168)、[kafka/src/handle/mod.rs](../../../ng-gateway-northward/kafka/src/handle/mod.rs#L55-L85)）。这不仅让驱动开发门槛高到难以想象，且维护成本极高（工具链或标准库内存布局微调即可破坏手工估算公式），更是导致仓库被迫 fork **29 个 `third-party/` crate（含 `tokio` 141k LOC、`async-opcua-*` 950k LOC、`dnp3` 51k LOC、`pulsar` 20k LOC、`rust-ethernet-ip` 24k LOC）** 的根本原因。

### 3.2 为什么 `ng-gateway-southward-transport` 只有 657 LOC？跨驱动重复造轮子实证

[ng-gateway-southward-transport/src/lib.rs](../../../ng-gateway-southward-transport/src/lib.rs#L1-L6) 仅包含 `tcp`（552 LOC，带 `ByteBudget` + `Semaphore(4)` 限流的 DNS 解析与 TCP 建连）和 `isolated`（99 LOC，绑定网卡的调试隔离连接）。

以下本应由传输公共层统一提供的能力，**全部在各南向驱动中被复制粘贴了 3–5 份**：

| 缺失的公共传输能力 | 当前在各驱动中的重复实现（实锤路径） | 重复后果 |
| :--- | :--- | :--- |
| **`Guarded<T>`（带 deadline/cancel 围栏的 AsyncRead/AsyncWrite）** | 1. [s7/src/connection/write_guard.rs](../../../ng-gateway-southward/s7/src/connection/write_guard.rs#L1-L89)<br>2. [mc/src/connection/write_guard.rs](../../../ng-gateway-southward/mc/src/connection/write_guard.rs#L1-L99)<br>3. [modbus/src/connection.rs](../../../ng-gateway-southward/modbus/src/connection.rs#L30-L132)<br>4. [dlt645/src/bus/write_guard.rs](../../../ng-gateway-southward/dlt645/src/bus/write_guard.rs#L1-L97)<br>5. [cjt188/src/bus/write_guard.rs](../../../ng-gateway-southward/cjt188/src/bus/write_guard.rs#L1-L97) | 几乎逐行一致复制 5 份（~500 LOC）；任一驱动修复边界问题无法惠及其他驱动 |
| **半双工串口/透传请求-响应总线引擎 (`HalfDuplexBus`)** | [dlt645/src/bus/mod.rs](../../../ng-gateway-southward/dlt645/src/bus/mod.rs#L103-L260) 与 [cjt188/src/bus/mod.rs](../../../ng-gateway-southward/cjt188/src/bus/mod.rs#L80-L179) 及 [modbus/src/connection.rs](../../../ng-gateway-southward/modbus/src/connection.rs#L135-L260) | 重复实现独占锁、前导唤醒、静默窗口、退避与超时；且 `dlt645`/`cjt188` 一同复制了“单表超时销毁整条总线”的缺陷 |
| **TCP 套接字调优 (`TCP_NODELAY` + `SO_KEEPALIVE`)** | [ng-gateway-southward-transport/src/tcp/mod.rs](../../../ng-gateway-southward-transport/src/tcp/mod.rs#L482-L527) 与 [ng-gateway-sdk/src/southward/transport/mod.rs](../../../ng-gateway-sdk/src/southward/transport/mod.rs#L65-L71) **均未设置** | `s7`/`iec104`/`iec61850`/`mc`/`ethernet-ip` 各自手动调用 `set_nodelay(true)`，而 **`modbus`/`dlt645`/`cjt188` 遗漏 `TCP_NODELAY`**（触发 40ms Nagle+DelayedACK 延迟）；且全仓南向 TCP 均未设 `SO_KEEPALIVE` |
| **无状态轮询型驱动 `Session` + `CompiledPlan` 骨架** | 几乎所有轮询驱动重复编写 60–120 行薄 `Session`（attach/detach/wait cancel）及 150–250 行设备/点位 downcast 与 `expected.points()` 对齐校验 | 新写一个最简协议驱动需写 **2,955–4,875 LOC**（详见下表量化统计） |

#### 各驱动样板代码量化统计（src LOC）

| 驱动/插件 | 总计 | `metadata` (UI Schema) | `converter` | `types/config` | `connector` | `session` | `handle` | `control` | `codec` |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `cjt188` | 2,955 | 558 | 210 | 392 | 152 | 64 | 366 | 76 | 577 |
| `mc` | 3,163 | 335 | 145 | 570 | 139 | 135 | 505 | 215 | 285 |
| `dlt645` | 3,735 | 591 | 401 | 623 | 147 | 61 | 590 | 306 | 345 |
| `s7` | 4,323 | 418 | 196 | 363 | 140 | 120 | 479 | 345 | 510 |
| `modbus` | 4,875 | 728 | 270 | 718 | 198 | 57 | 764 | 464 | 380 |
| `ethernet-ip` | 4,871 | 409 | 290 | 726 | 245 | 54 | 411 | 682 | 1,046 |
| `dnp3` | 5,567 | 891 | 502 | 1,126 | 374 | 143 | 317 | 661 | 70 |
| `iec104` | 9,433 | 967 | 490 | 808 | 160 | 502 | 2,136 | 265 | 0 |
| `opcua` | 10,425 | 434 | 362 | 2,551 | 1,051 | 623 | 1,823 | 0 | 301 |
| `iec61850` | 22,198 | 574 | 246 | 1,603 | 241 | 3,215 | 1,147 | 1,019 | 566 |
| `kafka` (北向) | 4,735 | **1,393** | 44 | 567 | 261 | 229 | 402 | 0 | 0 |
| `pulsar` (北向) | 5,736 | **1,516** | 44 | 825 | 275 | 298 | 225 | 0 | 0 |
| `opcua-server` (北向) | 8,964 | 285 | 97 | 288 | 650 | 508 | 104 | 594 | 230 |
| `thingsboard` (北向) | 12,657 | 774 | 46 | 817 | 799 | **3,026** | 690 | 0 | 914 |

> **关键量化洞察**：仅手写 `metadata.rs`（动态 UI 表单树）一项，在 14 个驱动/插件中就消耗了 **9,873 LOC**（Kafka 1,393 行、Pulsar 1,516 行、IEC 104 967 行、DNP3 891 行），且与 `types.rs` 中的 `serde` 配置结构体**完全双重维护**，没有任何 derive 宏自动生成机制！

### 3.3 `ng-gateway-northward-codec` 与北向协议/格式缺口

`ng-gateway-northward-codec`（5,902 LOC src）设计了零分配流式 JSON 编码器（`EnvelopeJson`、`Kv`、`TimeseriesRows`、[codec/mod.rs](../../../ng-gateway-northward-codec/src/codec/mod.rs#L114-L169)）以及基于 JMESPath 的 `MappedJson`（[payload/mod.rs](../../../ng-gateway-northward-codec/src/payload/mod.rs#L114-L143)），其无 `BTreeMap`/无 `#[serde(flatten)]` 流式输出性能优秀。

**但存在两项重大战略缺口**：
1. **Protobuf 编解码完全为零**：尽管项目规范明确要求“网关与北向平台之间通过 MQTT v5 通讯，消息结构支持 Proto 和 JSON”，且 CI/Docker 镜像均安装了 `protobuf-compiler`、`Cargo.toml` 声明了 `prost = "0.14.4"`，但全仓除 `pulsar` 内部协议与测试外，**没有任何一个北向插件或 `ng-gateway-northward-codec` 模块实现 Protobuf 载荷编解码**。连产品文档也坦承“当前网关暂未提供生产可用的 Protobuf/Avro 北向插件实现”。
2. **通用 MQTT v5 与 Sparkplug B 插件完全缺失**：虽然 SDK 中存在 [ng-gateway-sdk/src/mqtt/router.rs](../../../ng-gateway-sdk/src/mqtt/router.rs#L1)，但北向仅有 `thingsboard`（MQTT 3.1.1 私有 API）、`kafka`、`pulsar`、`opcua-server`。工业领域最通用的 **MQTT v5（对接 EMQX / HiveMQ / AWS IoT / Azure IoT / 阿里云 / 统一命名空间 UNS）** 及 **Eclipse Sparkplug B（Protobuf + Birth/Death 生命周期语义，SCADA 事实标准）** 均为零实现。

---

## 4. 南向驱动与协议栈深度剖析与缺陷清单

### 4.1 IEC 61850（105.5k LOC）：高严谨度下的过度聚合与单文件巨石

- **代码分布事实**：
  - `ng-proto-iec61850`（37,359 src + 27,119 test）：其中 `nsd/` 占 **9,738 LOC**、`mms/` 占 **8,309 LOC**、`engineering/` 占 **7,068 LOC**、`scl/` 占 **2,894 LOC**、OSI 7 层（`session`+`presentation`+`acse`+`ber`+`asn1`+`transport`+`xml`）占 **7,503 LOC**、`goose/` 占 **1,725 LOC**。
  - `ng-driver-iec61850`（22,198 src + 15,813 test）：`goose/` 占 **5,343 LOC**、`session/mod.rs` 单文件 **2,996 LOC**、`tls/` 占 **1,738 LOC**、`report_*` 占 **2,869 LOC**、`co_owner.rs` 占 **1,019 LOC**。
  - `ng-engineering-iec61850`（3,077 src）：离线 MMS replay、SCL/NSD 输入适配。
- **核心问题清单**：
  1. **[P1] 离线标准编译器耦合进在线协议栈**：IEC 61850-7-7 NSD 命名空间编译器（继承、presence conditions、facets）和工程映射验证器合计 ~16.8k LOC，应属于独立离线工程工具 crate，而非运行时驱动的必选协议依赖。将其剥离后，在线运行时 `ng-proto-iec61850` 可瘦身 **45%** 以上。
  2. **[P1] 巨型单文件状态机**：[ng-gateway-southward/iec61850/src/session/mod.rs](../../../ng-gateway-southward/iec61850/src/session/mod.rs#L1-L200) 单文件高达 **2,996 LOC**，将 MMS 关联生命周期、在线模型校验、轮询调度、报告流激活、总召与控制派发揉在一起，可读性与维护性极差。
  3. **[P2] 控制时间戳质量位硬编码未同步**：[ng-gateway-southward/iec61850/src/co_owner.rs](../../../ng-gateway-southward/iec61850/src/co_owner.rs#L246-L248) 硬编码 `bytes[7] = 0x3f`（IEC 61850 `ClockNotSynchronized=1` + `TimeAccuracy=unspecified`）。在严格遵守 IEC 61850-8-1 的保护测控装置（IED）上，此标志会导致某些安全敏感遥控被拒或记录时钟失步告警；应接入宿主 PTP/NTP 同步状态（如 `adjtimex` / `chrony` 指标）动态填充 TimeQuality。
  4. **[P2] GOOSE 的 `libpcap` 强依赖与功能边界**：[ng-gateway-southward/iec61850/src/goose/capture.rs](../../../ng-gateway-southward/iec61850/src/goose/capture.rs#L1-L35) 通过 `pcap` 绑定系统 `libpcap`（迫使全部 CI/Docker 镜像携带 `libpcap-dev`），仅支持 Linux/macOS 订阅接收，缺少 Linux 纯 Rust `AF_PACKET`（零 `libpcap` C 依赖）选项，且不支持 GOOSE 发布（Publish）、Sampled Values（IEC 61850-9-2）与定值组（SGCB）切换。

### 4.2 Modbus（4.9k src）：4 项直接影响工业现场落地的 P0/P1 硬伤

1. **[P0 - 现场互操作灾难] RTU 硬编码拒绝 `8N1`**：
   - 位置：[ng-gateway-southward/modbus/src/types.rs](../../../ng-gateway-southward/modbus/src/types.rs#L104-L115)
   - 代码证据：`(*parity == Parity::None && *stop_bits != StopBits::Two) || (*parity != Parity::None && *stop_bits != StopBits::One)` 直接返回 `ConfigurationError`。
   - 根因与影响：虽然 Modbus over Serial Line V1.02 纸面标准建议无校验配 2 停止位（11 位字符帧），但**全球工业现场 90% 以上的 Modbus RTU 设备（电表、温湿度传感器、变频器、国产 PLC）默认串口参数为 `9600, 8N1`（无校验 + 1 停止位）**。硬拒绝 `8N1` 将导致绝大多数串口 Modbus 设备在网关中直接无法配置！应改为允许 `8N1`（且在 T3.5 计算 [connector.rs](../../../ng-gateway-southward/modbus/src/connector.rs#L105-L111) 中使用实际字符位数 `10 bits`），仅在 UI 上提供合规提示而非硬阻断。
2. **[P0 - 数据错乱 Bug] String/Binary 编解码错误套用 `word_order`**：
   - 位置：[ng-gateway-southward/modbus/src/value_codec.rs](../../../ng-gateway-southward/modbus/src/value_codec.rs#L118-L127) 与 [ng-gateway-southward/modbus/src/layout.rs](../../../ng-gateway-southward/modbus/src/layout.rs#L65-L88)
   - 影响：当通道为兼容 32 位浮点数（CDAB）配置 `word_order = Little` 时，读取多寄存器 ASCII 字符串 `"ABCD1234"` 会调用 `layout.bytes(words)` 对所有 16-bit 寄存器做**整体倒序**，产出完全损坏的 `"3412CDAB"`；写入同理调用 `words.reverse()` 写反整个字符串！`word_order` 仅适用于多字数值标量（32/64-bit Int/Float），字符串/字节流必须保持寄存器递增顺序（仅提供独立的字符字节交换 `byte_order` 选项）。
3. **[P0 - 性能与超时陷阱] TCP 假并发 + 缺失 `TCP_NODELAY`**：
   - 位置：[ng-gateway-southward/modbus/src/connector.rs](../../../ng-gateway-southward/modbus/src/connector.rs#L170-L175) 声明 `CollectorConcurrencyProfile::concurrent(8)`，但 [ng-gateway-southward/modbus/src/connection.rs](../../../ng-gateway-southward/modbus/src/connection.rs#L195-L250) 将底层 `tokio_modbus::client::Context` 包在单一 `slot: Mutex<Slot>` 中强制串行化！8 个采集并发任务冲入后全部阻塞在 `Mutex` 排队消耗 deadline，完全未利用 Modbus TCP MBAP Transaction ID 多路复用（pipelining）。
   - 同时 [modbus/src/connector.rs](../../../ng-gateway-southward/modbus/src/connector.rs#L48-L65) 复用 `TcpConnector` 未设置 `TCP_NODELAY`，小包高频读写在 Linux 下易触发 40ms Nagle + Delayed ACK 延迟。
4. **[P1 - 容错与协议变体缺失]**：
   - **批读异常无降级**：[modbus/src/handle/mod.rs](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L482-L499) 在 `for batch in plan.batches()` 中任意一个合并批次收到从站 `0x02 Illegal Data Address`（例如 `max_gap_registers = 8` 跨越了设备未映射的空洞寄存器）即用 `?` 终止整个设备的全部采集，缺少自动二分拆包（adaptive batch splitting）与单点隔离能力。
   - **Coils 未使用填充位过于严格**：[modbus/src/handle/mod.rs](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L139-L143) 若从站未将末字节多余高位清零直接报 `CodecError` 拒收。
   - **缺少 Modbus RTU-over-TCP 与 Modbus ASCII**：工业现场大量串口服务器/DTU 采用 TCP 透传 RTU 帧（无 MBAP 头、带 CRC16），当前仅支持 `Tcp` 和 `Rtu`（[types.rs](../../../ng-gateway-southward/modbus/src/types.rs#L100-L135)）。

### 4.3 OPC UA 南向驱动（10.4k src + 2.1k codegen）：单点坏点炸毁整通道

- **亮点**：Namespace URI 动态解析防索引漂移、Server `OperationLimits` 自动探测与多 Subscription 分片、[trust.rs](../../../ng-gateway-southward/opcua/src/trust.rs#L27-L60) 禁绝 `Basic128Rsa15`/`Basic256` 并使用原子目录切换与 `open_dir_nofollow` 防符号链接攻击、[notification.rs](../../../ng-gateway-southward/opcua/src/subscribe/notification.rs#L228-L234) 精准检测 OPC UA Part 4 `Overflow` 位（`0x0c80 == 0x0480`）、`commissioning/browse.rs` 识别 OPC UA DI 设备类型与 Method 签名。
- **核心问题清单**：
  1. **[P0 - 生产可用性致命缺陷] 单一坏点拖垮整条通道**：
     - 位置：[ng-gateway-southward/opcua/src/subscribe/mod.rs](../../../ng-gateway-southward/opcua/src/subscribe/mod.rs#L455-L466)
     - 代码证据：`CreateMonitoredItems` 返回结果中只要有**任意 1 个点位** `!status.is_good()`，即直接 `return Err(DriverError::SessionError(...))`，令整个 `Session::init()` 失败断开并无限重试！现场 1,000 个变量中只要 PLC 工程师改动了 1 个 NodeId，整个产线 999 个正常点位全部中断！
     - **正确行为**：对部分失败项逐点标记 `BadNodeIdUnknown` / `BadUserAccessDenied` 并推送给点位质量状态与告警中心，其余 `Good` 项正常建立订阅；支持后台周期性低频重探失败项（或由配置热更新触发）。
  2. **[P1] 仅支持标量 (`ValueRank == -1`)**：[commissioning/browse.rs](../../../ng-gateway-southward/opcua/src/commissioning/browse.rs#L137-L143) 明确拒绝数组与复杂结构体（`ExtensionObject`），无法覆盖工业视觉、振动频谱、批次数组等常见 OPC UA 变量。
  3. **[P1] 深度 fork 10 个 `async-opcua-*` crate（~950k LOC）**：维护成本极高，应评估将最小必要补丁（如 `SecurityMode=None` 空 nonce、外部广告 URL、deadline 透传）向上游 [FreeOpcUa/async-opcua](https://github.com/FreeOpcUa/async-opcua) 贡献 PR 并逐步摆脱全量 vendoring。

### 4.4 IEC 60870-5-104（21.5k LOC）：协议实现典范，但需增强现场容错与模块化

- **亮点**：协议层 `ng-proto-iec104` 对 `k/w/t1/t2/t3`、STARTDT/STOPDT/TESTFR、15-bit 序列号、全量 ASDU TypeId、CP56Time2a 标志位、物理坐标 `(CA, IOA)` 排他锁（[control.rs](../../../ng-gateway-southward/iec104/src/control.rs#L16-L78)）、SIQ/DIQ/QDS 质量位传播（[handle/mod.rs](../../../ng-gateway-southward/iec104/src/handle/mod.rs#L276-L315)）均实现得极为规范严谨。
- **核心问题清单**：
  1. **[P2] 严格 CP56Time2a 校验缺少老旧 RTU 宽容模式**：[ng-gateway-protocols/iec104/src/time.rs](../../../ng-gateway-protocols/iec104/src/time.rs#L135-L146) 与 [ng-gateway-southward/iec104/src/time.rs](../../../ng-gateway-southward/iec104/src/time.rs#L84-L86) 对保留位（`octets[3] & 0x60 == 0` 等）及 `weekday` 一致性做严格拒绝，实网中不少老款 RTU 固件存在 `weekday` 计算偏差或保留位非零，建议通道级提供 `strict_time_validation` 开关（默认严格，允许现场兼容降级并记告警）。
  2. **[P2] 缺少 IEC 104 冗余组（多 IP 主备连接）**：电力调度现场常见双网双 IP（一主一备，`STARTDT` 仅在主链激活、备链维持 `TESTFR` 热备切换），目前仅支持单 TCP 端点。
  3. **[P2] 单文件偏大**：[iec104/src/handle/mod.rs](../../../ng-gateway-southward/iec104/src/handle/mod.rs#L1-L160) 达 1,851 LOC，建议将监控方向 ASDU 解码分派与控制方向构建拆为独立子模块。

### 4.5 Siemens S7（10.1k LOC）：经典 S7comm 标杆，需补齐 S7-1200/1500 工程指引与 S7commPlus 路线

- **亮点**：预编译 `CompiledS7Plan` 缓存二进制请求帧（[s7/src/handle.rs](../../../ng-gateway-southward/s7/src/handle.rs#L53-L68)）、按协商 `pdu_len` 自动合并与拆分、`ReadStatus::Segmented` 防止跨帧字符串撕裂（[protocols/s7/src/planner.rs](../../../ng-gateway-protocols/s7/src/planner.rs#L80-L92)）、AmQ 并发窗口、[handshake.rs](../../../ng-gateway-southward/s7/src/connection/handshake.rs#L65-L70) 规范 PDU/AmQ 协商与 `TCP_NODELAY`。
- **问题与缺口**：
  1. **[P1] 不支持 S7commPlus（S7-1200/1500 优化数据块与符号访问）**：根据西门子 TIA Portal 规范，S7-1200/1500 默认开启优化块访问且默认禁用远程 PUT/GET（且开启 PUT/GET 会暴露无认证的 102 端口写风险）。对于不允许关闭优化块的产线，需在产品文档和 UI Schema（[s7/src/metadata.rs](../../../ng-gateway-southward/s7/src/metadata.rs#L48-L60)）中明确提示“经典 S7 需关闭 DB 优化访问并启用 PUT/GET；若 PLC 不可修改请使用 S7 内置 OPC UA Server 驱动”，并评估中长期引入 S7commPlus 符号访问能力。
  2. **[P2] 重复实现 `write_guard.rs`**：应统一迁移至公共传输层。

### 4.6 EtherNet/IP（10.5k LOC + fork 24k LOC）：吞吐瓶颈与容错脆弱

1. **[P0 - 吞吐损失 ~7×] 硬编码 `max_packet_size: 504`**：
   - 位置：[ng-gateway-southward/ethernet-ip/src/collect/mod.rs](../../../ng-gateway-southward/ethernet-ip/src/collect/mod.rs#L130-L137)
   - 事实：Logix 系列（ControlLogix / CompactLogix）均支持 **CIP Large Forward Open（服务码 `0x5B`，连接缓冲区 4002 字节）**，相比标准 Forward Open（`0x54`，504 字节）单次 Multiple Service Packet（`0x0A`）可打包的 Tag 数量提升 6–8 倍。当前硬编码 504 字节且关闭了 `optimize_packet_packing: false`，严重制约高点位采集吞吐。应实现“优先协商 4002B Large Forward Open，PLC 拒绝则自动降级 504B”的自适应机制。
2. **[P0 - 单点故障拆连接池] `continue_on_error: false` + 任意错误 `pool.retire()`**：
   - 位置：[ethernet-ip/src/collect/mod.rs](../../../ng-gateway-southward/ethernet-ip/src/collect/mod.rs#L134-L169)
   - 影响：批读中若某 1 个 Tag 不存在或类型变更，整批失败并触发 `pool.retire()` 销毁整个 CIP 会话池强制重连，拖垮同通道所有正常 Tag！应启用 `continue_on_error: true` 并针对单项 CIP 状态码隔离为该点位的 `QualityValidity::Invalid`。
3. **[P2] 写操作未利用 MSP (0x0A) 批量下发**：[ethernet-ip/src/handle/mod.rs](../../../ng-gateway-southward/ethernet-ip/src/handle/mod.rs#L105-L216) 多参数 Action 逐个 Tag 串行往返，延迟线性放大。

### 4.7 DNP3（8.1k LOC + fork 51.8k LOC）：双层重连与多从站受限

- **亮点**：[dnp3/src/handler.rs](../../../ng-gateway-southward/dnp3/src/handler.rs#L70-L135) 的 DNP3 全组 Flags 与 48-bit 同步时间戳质量映射堪称工业典范；覆盖 TCP/TLS/UDP/Serial 全传输层与 CROB/AO（Direct/SBO）及冷热重启控制。
- **核心问题清单**：
  1. **[P1] TCP 分支遗漏 `connect_timeout_ms`**：[dnp3/src/connector.rs](../../../ng-gateway-southward/dnp3/src/connector.rs#L183-L202) 仅在 TLS 分支设置了 `ConnectOptions::set_connect_timeout`，普通 TCP 分支漏传 `options`。
  2. **[P1] 内外双层重连 + 吞掉链路断开事件**：[dnp3/src/connector.rs](../../../ng-gateway-southward/dnp3/src/connector.rs#L61-L72) 用 `NoopStateListener` 和 `NoopPortListener` 丢弃了 `dnp3` 原生的 `ClientState::Disconnected` 通知；底层自带 `ConnectStrategy` 重连与外层 `SupervisorLoop` 嵌套冲突，上层必须等到下一次完整性/事件扫描超时（[session.rs](../../../ng-gateway-southward/dnp3/src/session.rs#L105-L125)）才能感知断线，导致链路状态监控延迟可达数十秒至数分钟。
  3. **[P1] 单通道单 Outstation 限制**：[dnp3/src/connector.rs](../../../ng-gateway-southward/dnp3/src/connector.rs#L99-L104) 仅绑定单个 `remote_addr`（从 Channel 配置读取而非 Device 配置），导致 RS-485 串口多点组网下**无法在一个串口通道挂接多台 DNP3 Outstation**！应将 `remote_addr` 下沉到 `Dnp3Device`，在一个 `MasterBuilder` 上调用多次 `add_association()` 共享同一物理串口/通道。

### 4.8 Mitsubishi MC（7.2k LOC）：4E 协议并发能力被单飞循环浪费

- **亮点**：[ng-gateway-protocols/mc/src/frame.rs](../../../ng-gateway-protocols/mc/src/frame.rs#L1-L250) 与 [planner.rs](../../../ng-gateway-protocols/mc/src/planner.rs#L1-L180) 完整实现了 1E/3E/4E 二进制帧及 ReadRandom/WriteRandom 离散点高效规划。
- **核心问题清单**：
  1. **[P1] 4E 帧序列号未用于并发流水线**：[ng-gateway-southward/mc/src/connection/io.rs](../../../ng-gateway-southward/mc/src/connection/io.rs#L42-L160) 的主循环每次只处理 1 个请求并同步等完整个响应才取下一个请求，导致 4E 帧的 `serial` 序列号形同虚设，高并发多设备/大批次场景下未能发挥 4E 并发优势。
  2. **[P2] 仅支持 Binary 不支持 ASCII**，且重复维护 `write_guard.rs`。

### 4.9 DL/T 645 & CJ/T 188（14.4k LOC）：RS-485 多表总线的“一表故障拖垮全总线”致命缺陷

- **亮点**：协议解码帧校验、0x33 偏置、噪声重同步（`Scan::inspect`）、DL/T 645 续传帧与 CJ/T 188 2004/2018 区分均十分干净准确。
- **核心问题清单**：
  1. **[P0 - RS-485 现场可用性致命缺陷] 单表超时或 1 字节尾噪销毁整条串口总线**：
     - 位置：[dlt645/src/bus/mod.rs](../../../ng-gateway-southward/dlt645/src/bus/mod.rs#L168-L195)、[dlt645/src/handle/mod.rs](../../../ng-gateway-southward/dlt645/src/handle/mod.rs#L118-L125) 以及 [cjt188/src/bus/mod.rs](../../../ng-gateway-southward/cjt188/src/bus/mod.rs#L140-L170)、[cjt188/src/handle.rs](../../../ng-gateway-southward/cjt188/src/handle.rs#L80-L92)。
     - 根因：一次读表操作如果超时（该表断电或离线）或者总线上因 RS-485 收发切换毛刺残留了 1 字节未消费数据（`!stream.read_buffer().is_empty()`），代码不会归还 `stream` 给 `Mutex`，直接将其 Drop 并调用 `try_request_reconnect` 拆毁并重建整条串口/TCP 通道！在典型配电房/水务现场（1 条 RS-485 挂 16–32 块表），只要有 **1 块电/水表检修断电**，整条总线就会陷入永无止境的断连-退避-重开串口死循环，其余 31 块正常表采集全部瘫痪！
     - **正确行为**：对串口超时的正确恢复是清空接收缓冲（`read_buffer.clear()` + `ClearBuffer::Input`）并等待一个帧间静默时间（如 50–100ms），标记**该单块表**采集失败（并对其做单设备退避隔离），**绝对不能销毁共享串口句柄**！仅当底层 `SerialStream` 发生真实 OS 断连（`ENXIO`/`EIO`/USB 拔出）或 TCP EOF/Reset 时才触发通道重连。
  2. **[P1] CJ/T 188 完全缺失写/控制闭环**：[cjt188/src/control.rs](../../../ng-gateway-southward/cjt188/src/control.rs#L1-L18) 直接返回未实现错误，缺失水/气/热表最核心的阀门开关控制（`C=0x04, DI=0xA017`）、写标准时间等控制指令。
  3. **[P2] DL/T 645 唤醒前导过严**：[dlt645/src/bus/mod.rs](../../../ng-gateway-southward/dlt645/src/bus/mod.rs#L59-L64) 仅允许 0 或 4 个 `0xFE`，拒绝现场常见的 2 或 3 个 `0xFE` 配置；且两驱动完全重复实现 `MeterBus` 和 `write_guard.rs`，TCP 透传模式均漏设 `TCP_NODELAY`。

---

## 5. 北向插件深度剖析与缺陷清单

### 5.1 `thingsboard`（15.0k LOC）

- **亮点**：双泳道隔离（`DeliveryLane::Data` 与 `DeliveryLane::Reply` 独立信号量与 inflight 窗口，Reply 严格优先调度，彻底杜绝遥测洪峰饿死 RPC 控制响应）、按 `max_payload_bytes` 实时 JSON 分包（`TelemetryChunker`/`AttributesChunker`）、`AckMode::Manual` + `protocol_store` 持久化检查点验证 `ConnAck.session_present`、完整支持 Token/Basic/X.509/Dynamic Provision。
- **核心问题**：
  1. **[P0 - 架构契约漂移] 依赖 MQTT 3.1.1（`rumqttc-v4-next`）而非 MQTT v5**，无法使用 Topic Alias（高频遥测可减少 30%–50% 报文头带宽）、User Properties（透传 trace_id / schema_version）、Message Expiry Interval、Receive Maximum 与 Reason Code。
  2. **[P1 - 伪功能配置] 暴露未实现的 `protobuf` 格式**：[thingsboard/src/metadata.rs](../../../ng-gateway-northward/thingsboard/src/metadata.rs#L584) 暴露了 `"protobuf"` 下拉项，但 [thingsboard/src/handle.rs](../../../ng-gateway-northward/thingsboard/src/handle.rs#L318-L325) 直接返回 `ConfigurationError`。且经查 ThingsBoard 官方文档，**ThingsBoard Gateway API (`v1/gateway/*`) 原生仅支持 JSON**（Protobuf 仅适用于 Direct Device Profile），因此该选项属于误导性伪配置，应从 ThingsBoard Gateway 模式中移除，或将真正支持 Protobuf 的能力落地到通用 MQTT v5 / Sparkplug B 插件中。
  3. **[P1] 单文件巨石**：[thingsboard/src/session/mod.rs](../../../ng-gateway-northward/thingsboard/src/session/mod.rs#L1-L280) 达 **3,026 LOC**，需按连接初始化、上行双泳道泵、下行收件箱、协议检查点拆分为清晰子模块。
  4. **[P2] 不支持 `Shared`/`Server` 属性上行与 `Alarm` 事件**：[handle.rs](../../../ng-gateway-northward/thingsboard/src/handle.rs#L331-L348) 直接静默 `NotApplicable` 丢弃 `Alarm`，若上层触发网关告警无法透传至 ThingsBoard。

### 5.2 `opcua-server`（10.5k LOC）

- **亮点**：状态码映射极其规范（[opcua-server/src/codec.rs](../../../ng-gateway-northward/opcua-server/src/codec.rs#L78-L90)：`Unknown/Recovering -> BadWaitingForInitialData`、`Stale -> BadNoCommunication` 并保留末值、`Current + Good/Invalid/Questionable -> Good/Bad/Uncertain`）；每个变量伴生只读 `SampleMetadata` 属性节点保留原始质量与时间证据（[sample_metadata.rs](../../../ng-gateway-northward/opcua-server/src/sample_metadata.rs#L27-L44)）；同步 Write 反控闭环精准映射 OPC UA `StatusCode`（[write_dispatch/mod.rs](../../../ng-gateway-northward/opcua-server/src/write_dispatch/mod.rs#L117-L176)）；解耦 `bind_addr` 与 `advertised_endpoints` 修复 KepServerEX `0.0.0.0` 发现失败问题；更新队列内置 `DeliveryFencing` 自动淘汰过期路由批次。
- **核心问题**：
  1. **[P1 - 认证能力缺口] 仅支持匿名用户令牌（`ANONYMOUS_USER_TOKEN_ID`）**：[opcua-server/src/server.rs](../../../ng-gateway-northward/opcua-server/src/server.rs#L80-L111) 与 [config.rs](../../../ng-gateway-northward/opcua-server/src/config.rs#L1-L160) 虽支持安全通道加密（`Basic256Sha256 + SignAndEncrypt` + 客户端证书 Pin），但**不支持 Username/Password 或 X.509 用户身份认证及角色读写分离**（例如只读监控员 vs 可写操作员）。在合规工业现场（IEC 62443 / 等保），任何拿到信任应用证书的 SCADA 客户端都能匿名发起写反控存在权限颗粒度不足风险。
  2. **[P2] 不支持 OPC UA Methods 暴露**：南向驱动已支持 `Action` / `Method`（如 PLC 动作/复位），但北向 OPC UA Server 仅暴露 Variable Read/Write，未能将南向 Action 映射为 OPC UA Object 下的 `Method` 节点。

### 5.3 `kafka`（6.3k LOC）与 `pulsar`（11.6k LOC）

- **亮点**：
  - 两者均实现了极其严谨的**确认语义与持久化下行边界**：Kafka 使用独立 OS 线程运行 `BaseProducer`/`BaseConsumer`（[kafka/src/producer/mod.rs](../../../ng-gateway-northward/kafka/src/producer/mod.rs#L48-L130)），通过整数 `token` 关联 `DeliveryCompletion` 避免 C 回调指针泄露；Consumer 禁用自动提交（`enable.auto.commit=false`），仅在 Core 返回持久化注册回执（`IngressReceipt`）后才推进手动 Commit！
  - Pulsar 同样遵循 Core 持久化边界（[pulsar/src/ingress/mod.rs](../../../ng-gateway-northward/pulsar/src/ingress/mod.rs#L48-L74)），且在 [pulsar/src/producer/mod.rs](../../../ng-gateway-northward/pulsar/src/producer/mod.rs#L115-L150) 显式按分区键计算物理分区名（`{topic}-partition-{i}`）并严格限制 `max_cached_topics` / `max_physical_producers`，防止默认分区生产者扇出 OOM！
- **核心问题**：
  1. **[P1 - 编码格式单一] 仅支持 JSON，无 Protobuf / Avro / Schema Registry**：大数据流式场景（高频采集百万点位入湖/入 TSDB）采用纯 JSON 在 Kafka/Pulsar 上会带来 3–5× 的网络/磁盘膨胀与反序列化 CPU 开销。
  2. **[P1 - C 工具链与跨平台负担] Kafka 依赖 `rdkafka`（C `librdkafka` + vendored OpenSSL + libsasl2）**：如 [kafka/Cargo.toml](../../../ng-gateway-northward/kafka/Cargo.toml#L26-L36) 所示，打包为 `cdylib` 迫使构建环境强依赖 `cmake` / `libsasl2-dev` / `libclang` 且显著拖慢编译与增大产物。且 [kafka/src/producer/mod.rs](../../../ng-gateway-northward/kafka/src/producer/mod.rs#L40) 使用 1ms `DELIVERY_POLL` 轮询 C 队列，存在空闲 CPU 唤醒和 1ms 尾延迟。若客户不需要复杂 Kerberos/EOS 事务，评估引入纯 Rust `rskafka` 作为轻量选项（或将 `rdkafka` 设为可选特性）。
  3. **[P2] UI Schema 极度臃肿**：Kafka `metadata.rs`（1,393 LOC）与 Pulsar `metadata.rs`（1,516 LOC）存在大量重复的事件路由/JMESPath 配置表单描述，本应提取为 `ng-gateway-northward-codec` 共享的公共 Schema 构建函数！

---

## 6. 跨驱动共性问题

1. **数据点类型系统 (`DataType`/`NGValue`) 映射基本一致，但边缘类型支持不均衡**：
   - `DataType`（[ng-gateway-models/src/value/data_type.rs](../../../ng-gateway-models/src/value/data_type.rs#L6-L24)）支持 15 种标量（含 `Int128` 与 `Timestamp`），但**无数组（Array）与结构体（Struct/Json）一等类型**，导致 OPC UA 数组/结构体、EtherNet/IP UDT/数组、IEC 61850 复合数据对象无法原生无损表达（只能拆碎成扁平标量点位或序列化塞进 `String`/`Binary`）。
2. **完全缺失数值死区（Deadband）与上报节流（Report Suppression）**：
   - 全仓搜索 `deadband` 零命中。当前 [ng-gateway-core/src/southward/state/snapshot.rs](../../../ng-gateway-core/src/southward/state/snapshot.rs#L63-L125) 仅支持 `ReportType::Always` 与精确相等的 `ReportType::Change`。模拟量点位（`Float32`/`Float64`/`Int*`）缺少**绝对死区 (`abs_deadband`)、百分比死区 (`pct_deadband`) 及最长静默心跳 (`max_report_interval_ms`)**。
3. **质量位与源时间戳传播不均衡**：
   - `iec61850`、`iec104`、`dnp3`、`opcua`、`opcua-server` 对 `SourceQuality`、`TimeQuality`、`Freshness` 的传播极其完整优秀；
   - 而轮询类驱动（`modbus`、`s7`、`mc`、`ethernet-ip`、`dlt645`、`cjt188`）在部分批次/单点失败时往往整组报错而非按点输出 `QualityValidity::Invalid` + 原异常码 `RawQuality` 样本，导致北向（尤其是 `opcua-server`）难以及时对单个故障点位精确标红（`Bad`）同时保持同设备其余点位 `Good`。
4. **UI Schema 与配置结构双重维护（近 10,000 LOC 手写 JSON 树）**：
   - 全部 14 个驱动/插件的 `metadata.rs` 合计 9,873 LOC，与 `types.rs`/`config.rs` 中的 Rust struct 字段名、校验规则（min/max/pattern/enum）完全手写同步，极易产生前后端字段/校验漂移（例如 ThingsBoard 的 `protobuf` 枚举漂移、`s7` 的字段 pattern 重复手写）。

---

## 7. 零妥协优化与重构设计方案

### 7.1 总体目标架构（破除 `cdylib` 税与公共传输/编解码统一）

```mermaid
flowchart TB
    subgraph Core["ng-gateway-core (单一主 Tokio Runtime + 统一内存配额 + 边缘死区/COV引擎)"]
        Engine["Collection / Control / Deadband / Latest-Value Coalescing"]
        Registry["Static Built-in Registry (零 FFI 零开销) + 可选 Out-of-Process IPC Plugin Bridge"]
    end

    subgraph SouthSDK["精简 ng-gateway-sdk (剥离 Excel & 19k FFI 胶水)"]
        Traits["Driver / PollingDriver / PushDriver / ControlDriver 细粒度 Trait"]
        SchemaMacro["#[derive(UiSchema)] 自动生成表单与校验规则"]
        Codec["ValueCodec + Transform (保留现有一流实现)"]
    end

    subgraph Transport["重构 ng-gateway-southward-transport (公共工业传输底座)"]
        TCP["TcpTransport (内置 TCP_NODELAY + SO_KEEPALIVE + Guarded<T> + 连接池)"]
        Mux["PipelinedClient<Req, Resp, TxId> (Modbus TCP / MC 4E / S7 统一多路复用)"]
        Serial["HalfDuplexBus (RS-485 帧间静默 + 故障单表隔离 + tcflush 恢复 + RTU-over-TCP)"]
    end

    subgraph NorthCodec["升级 ng-gateway-northward-codec (多格式统一编解码)"]
        Json["流式 JSON (Envelope/KV/Rows/JMESPath)"]
        Proto["Protobuf (NG Telemetry/Control .proto + Sparkplug B .proto)"]
        MqttV5["通用 MQTT v5 传输引擎 (rumqttc-v5-next + 双泳道 + Chunking)"]
    end

    Core --> SouthSDK
    SouthSDK --> Transport
    Core --> NorthCodec
```

### 7.2 破坏式重构方案 1：内置驱动静态链接 + 外部插件进程隔离（彻底消灭 30k LOC FFI 与 15 套 Tokio Runtime）

- **架构决策**：
  1. **全部 10 个内置南向驱动 + 4 个（及未来新增）内置北向插件全部改为普通 Rust crate 静态编入 `ng-gateway-bin`（可通过 Cargo features 按场景裁剪，如 `--features "modbus,s7,opcua,mqtt5"` 裁剪出极小边缘固件）**。彻底免除内置驱动的跨 `cdylib` 序列化、15 套重复 Tokio 运行时和重复链接体积！
  2. **彻底删除 `ng-gateway-sdk/src/ffi/`（19,160 LOC）与 `ng-gateway-native/`（10,740 LOC）**。如果确实需要支持第三方闭源扩展驱动，改用 **独立子进程 + Unix Domain Socket / gRPC / Protobuf IPC**（或 WASM Component Model），天然实现内存硬隔离（cgroups/OS 内存限制，**彻底废除各业务驱动内令人发指的手写 `Layout::array` 字节记账与 29 个 `third-party/` fork**！）、崩溃隔离（插件 panic 不拖死主网关）和跨语言生态（第三方可用 Go/C++/Python 写驱动）。
  3. **将 `ui_schema` 中的 Excel 读写引擎（`calamine`、`rust_xlsxwriter`、`zip`）剥离出 `ng-gateway-sdk`**，迁入独立 crate `ng-gateway-workbook` 仅由 `ng-gateway-web` / `ng-gateway-xtask` 依赖。

### 7.3 破坏式重构方案 2：重塑 `ng-gateway-southward-transport` 与声明式驱动 SDK

将驱动开发样板从 **3,000–5,000 LOC 压缩至 400–800 LOC**（降低 80% 二次开发门槛）：

1. **统一 `GuardedIo<T>` 与 `TcpTransport`**：
   - 将 5 个驱动的 `write_guard.rs` 合并为唯一实现 `ng_gateway_southward_transport::GuardedIo<T>`。
   - `TcpTransport` 默认开启 `TCP_NODELAY`（可配置）及 OS 级 `SO_KEEPALIVE`（`time=30s, interval=10s, retries=3`），根治半开僵死连接与 Modbus TCP 40ms 延迟。
2. **新增 `HalfDuplexBus<F>`（RS-485 & TCP 透传统一总线引擎）**：
   - 统一支撑 `modbus-rtu`、`modbus-rtu-over-tcp`、`dlt645`、`cjt188`、`dnp3-serial`。
   - 内置**单设备故障隔离状态机（Per-Slave Circuit Breaker）**与**超时串口缓冲清理恢复（`ClearBuffer::Input` + 静默等待）**：单块电表/水表/从站超时或线路噪声**绝不销毁共享串口/TCP 句柄**，而是自动将该从站置为临时退避（如 5s/15s/30s 指数探测）并将该表点位标为 `BadNoCommunication`，保障同总线其余 31 块表零中断采集！
3. **新增 `PipelinedMux<TxId>`（通用多路复用客户端引擎）**：
   - 统一支撑 **Modbus TCP**（16-bit MBAP Transaction ID 真正并发，替换当前 `tokio-modbus` 单 `Mutex` 伪并发）、**Mitsubishi MC 4E**（16-bit Serial 真正并发流水线）、**Siemens S7**（PDU Reference + AmQ 窗口）。
4. **拆分 `SouthwardDriver` 为组合式细粒度 Trait + `#[derive(UiSchema)]` 宏**：
   - 轮询型驱动只需实现 `PollingProtocol`（规划 + 执行批次），无需手写 60 行 `Session` 包装、无需手写 `CompiledProtocolPlan` 设备对齐校验骨架；
   - 通过 `#[derive(UiSchema)]` 从 `ChannelConfig`/`DeviceConfig`/`PointConfig` 结构体及属性宏（`#[ui(label_en = "...", label_zh = "...", min = 1, max = 65535)]`）自动生成 UI Schema 与运行时校验代码，**一次性消除近 10,000 LOC 手写 `metadata.rs` 并彻底杜绝 Schema 与结构体漂移**！

### 7.4 重构方案 3：核心协议缺陷定向根治

| 目标 | 零妥协重构方案 |
| :--- | :--- |
| **IEC 61850 瘦身与拆分** | 将 `ng-proto-iec61850` 拆为：`ng-proto-iec61850-wire`（仅在线 BER/TPKT/COTP/OSI/MMS/GOOSE 编解码，~18k LOC）与 `ng-iec61850-model`（离线 SCL/NSD 编译器，仅工程工具依赖）；拆分 `session/mod.rs`（2,996 LOC）为 `verify.rs` / `poll.rs` / `report.rs` / `control.rs`；Linux GOOSE 默认采用纯 Rust `AF_PACKET`（零 `libpcap` 依赖），保留 `pcap` 为 macOS 特性；接入宿主时钟同步状态动态设置控制 UTC `TimeQuality`。 |
| **Modbus 全面修复** | ① 取消 `8N1` 硬拒绝（支持全部常见 `8N1`/`8E1`/`8O1`/`8N2`，按实际帧位数计算 T3.5）；② 修复 `String`/`Binary` 编解码与 `word_order` 脱钩；③ 引入自研轻量化 MBAP 多路复用器替换 `tokio-modbus` 单 `Mutex`，让 Modbus TCP 真正并发；④ 增加 **Modbus RTU-over-TCP** 与 **Modbus ASCII**；⑤ 实现**自适应批读二分降级（Adaptive Batch Splitting）**：当合并批读返回 `0x02 Illegal Data Address` 时自动二分拆分定位并隔离坏地址，永不拖垮整设备采集；⑥ 放宽 Coils 末字节未用填充位检查（仅记 debug 日志）。 |
| **OPC UA 容错与扩展** | ① `CreateMonitoredItems` 改为**部分成功容错模型**：仅单点失败标记为 `Bad` 并进入后台低频重探队列，绝不因 1 个坏点断开整条通道；② 扩展 `NGValue` 支持一维数组（`Array`）与结构化 `Json`/`Struct`；③ 精简并上游化 `async-opcua-*` 补丁，逐步告别 950k LOC 的仓库内 fork。 |
| **EtherNet/IP 性能飞跃** | ① 实现 **CIP Large Forward Open (`0x5B`, 4002 字节)** 优先协商 + 自动回退 504 字节；② 开启 `continue_on_error: true` 与 `optimize_packet_packing: true`，单 Tag 异常仅隔离该点质量而非 `pool.retire()`；③ Action 多参数写入合并为 **Multiple Service Packet (`0x0A`)** 单次往返。 |
| **DNP3 架构理顺** | ① 将 `remote_addr` 下沉到 `Dnp3Device`，支持单串口/单通道挂接多台 Outstation；② 统一禁用底层重复重连循环，将 `ClientState`/`PortState` 监听器接入 `SupervisorLoop` 实时感知断线；③ 补齐 TCP 分支 `connect_timeout_ms`。 |
| **CJ/T 188 补齐控制** | 在 `ng-proto-cjt188` 与驱动中实现阀门开关控制（`0x04`）、写标准时间等核心下行控制，与现有 `ControlBinding` 安全闭环无缝衔接。 |

### 7.5 重构方案 4：北向协议栈补齐“通用 MQTT v5 + Sparkplug B + Protobuf”与边缘死区

1. **升级 `ng-gateway-northward-codec` 支持 Protobuf**：
   - 定义标准版 `ng_gateway_v1.proto`（覆盖 TelemetryBatch / Attributes / DeviceLifecycle / ControlCommand / ControlAck，完整携带 `source_time`、`quality`、`freshness`），使用 `prost` 实现零拷贝编码与下行解码；与现有流式 JSON 共享同一 `Encoder` trait。
2. **新建通用 `ng-plugin-mqtt`（原生 MQTT v5 + Sparkplug B）**：
   - 底层切换为 **`rumqttc-v5-next`**，完整启用 MQTT v5 的 **Topic Alias**、**User Properties**、**Message Expiry Interval**、**Reason Code**、**Shared Subscriptions**。
   - 支持两种工作模式：
     - **Custom MQTT v5 模式**：复用 `ng-gateway-northward-codec` 模板路由（Topic 模板 + JSON/JMESPath/Protobuf 载荷）+ 复用 `thingsboard` 中久经考验的**双泳道隔离（Data/Reply）**与分包器，无缝对接 EMQX / HiveMQ / AWS IoT / 阿里云 / UNS。
     - **Sparkplug B 3.0 模式**：原生实现 `spBv1.0/{group_id}/{NBIRTH|NDEATH|DBIRTH|DDEATH|NDATA|DDATA|NCMD|DCMD}/{edge_node_id}[/{device_id}]` 完整状态机（自动维护 `bdSeq`/`seq` 序列号、Metric Alias 压缩带宽、LWT `NDEATH` 遗嘱、收到 `REBIRTH` NCMD 自动重发 Birth 证书、DCMD 反控映射南向 `write_point`/`execute_action`）。
3. **清理 `thingsboard` 并拆分巨型文件**：
   - 移除 ThingsBoard Gateway 模式下虚假的 `protobuf` 配置项；支持 `Alarm` 事件与自定义遥测映射；拆分 3,026 LOC 的 `session/mod.rs`；评估将 ThingsBoard 与通用 MQTT 插件共享底层 `MqttSessionEngine`。
4. **增强 `opcua-server` 认证与方法映射**：
   - 增加 Username/Password（bcrypt/argon2 哈希存储）与 X.509 UserIdentityToken 认证及基于角色的读/写权限控制；将南向 `Action` 映射为 OPC UA `Method` 节点。
5. **在 Core/Point 层引入一等死区与滤波引擎**：
   - 在 `PointModel` 新增 `deadband: Option<DeadbandPolicy>`（支持 `Absolute(f64)`、`Percent { range: f64, percent: f64 }`）与 `max_silent_interval_ms`，在南向数据进入状态快照前统一过滤，全 10 个南向驱动零代码即可直接受益！

---

## 8. 做得非常到位的模块清单（建议保留，无需重写）

审计必须实事求是，以下模块达到了极高的工业级工程水准，重构中应**完整保留并作为全仓标杆**：

1. **`ValueCodec` 与精确数值/逆变换安全机制**（[ng-gateway-sdk/src/southward/codec.rs](../../../ng-gateway-sdk/src/southward/codec.rs#L14-L162)、[transform.rs](../../../ng-gateway-sdk/src/transform.rs#L40-L110)）：
   - 精确有理数整数变换（`IntegerTransform`）、下发控制时对物理整数做 `integral ± 1` 邻域唯一性检验防止浮点击穿导致错误写值、拒绝 NaN/Inf、诊断日志脱敏防 payload 反射。**无需改动**。
2. **`SupervisorLoop` + `HandleCell` + `SessionGeneration`/`ControlBinding` 安全闭环**（[ng-gateway-sdk/src/supervision/loop/mod.rs](../../../ng-gateway-sdk/src/supervision/loop/mod.rs#L112-L350)）：
   - 无锁 `ArcSwap` 热路径句柄发布、`IngressGeneration` / `SessionGeneration` 跨会话隔离防陈旧控制指令误触发、结构化停机与 `ShutdownIncomplete` 隔离。**核心机制无需改动**（仅剥离外层 FFI 包装）。
3. **`ng-proto-iec104` 纯协议栈**（[ng-gateway-protocols/iec104/src/](../../../ng-gateway-protocols/iec104/src/link.rs#L1-L167)）：
   - 链路状态机、发送/接收滑动窗口、15-bit 序列号、全标准 ASDU 与 CP56Time2a 编解码极其严谨规范。**内核无需重写**（仅增补可选宽松时间解析）。
4. **`ng-proto-iec61850` 在线 BER/OSI/MMS/CO 核心**（[ber.rs](../../../ng-gateway-protocols/iec61850/src/ber.rs#L1-L250)、[transport.rs](../../../ng-gateway-protocols/iec61850/src/transport.rs#L1-L250)、[co_owner.rs](../../../ng-gateway-southward/iec61850/src/co_owner.rs#L1-L230)）：
   - 共享 `DecodeBudget` 彻底防 ASN.1 恶意报文 OOM、RFC 1006 规范边界校验精准、在线模型核验后再执行 SBO/SBOw 控制与 BRCB EntryID 断点续传设计非常扎实。**核心算法保留，仅做 crate 职责拆分**。
5. **`ng-proto-s7` ReadVar 合并计划器与字符串撕裂检测**（[protocols/s7/src/planner.rs](../../../ng-gateway-protocols/s7/src/planner.rs#L1-L250)）与 **`ng-proto-mc` 1E/3E/4E + ReadRandom 计划器**（[protocols/mc/src/planner.rs](../../../ng-gateway-protocols/mc/src/planner.rs#L1-L180)）：
   - 协议合并规划算法均非常优秀。**无需重写**。
6. **`Dnp3SoeHandler` 质量位/源时间戳映射**（[dnp3/src/handler.rs](../../../ng-gateway-southward/dnp3/src/handler.rs#L70-L135)）与 **`opcua-server` 质量位/失联状态码映射及 `SampleMetadata`**（[opcua-server/src/codec.rs](../../../ng-gateway-northward/opcua-server/src/codec.rs#L78-L115)）：
   - 完整打通了工业采集质量（Good/Uncertain/Bad/BadNoCommunication/BadWaitingForInitialData）与源时间戳端到端无损传递。**无需改动**。
7. **`thingsboard` 双泳道优先级调度与分包引擎**（[thingsboard/src/handle.rs](../../../ng-gateway-northward/thingsboard/src/handle.rs#L140-L275)）与 **`ng-gateway-northward-codec` 零分配流式 JSON 编码器**（[codec/mod.rs](../../../ng-gateway-northward-codec/src/codec/mod.rs#L114-L169)）：
   - 高吞吐低延迟设计极其出色，应直接抽提为通用 MQTT v5 插件的公共核心引擎。
8. **OPC UA 客户端证书安全模型**（[opcua/src/trust.rs](../../../ng-gateway-southward/opcua/src/trust.rs#L27-L200)）与 **Pulsar/Kafka 持久化下行注册确认边界**（[pulsar/src/ingress/mod.rs](../../../ng-gateway-northward/pulsar/src/ingress/mod.rs#L48-L74)、[kafka/src/consumer/mod.rs](../../../ng-gateway-northward/kafka/src/consumer/mod.rs#L205-L245)）：
   - 安全防线与控制指令“不丢不重”语义严谨可靠。**无需重写**。

---

## 9. 分优先级重构路线图（P0 / P1 / P2）

### P0（立即修复——阻断工业现场可用性与严重数据正确性 Bug）
1. **Modbus 现场救火四件套**：放开 RTU `8N1` 配置校验；修复 `String`/`Binary` 在 `word_order=Little` 下倒序 Bug；在 `TcpConnector` 全局启用 `TCP_NODELAY` + `SO_KEEPALIVE`；实现批读 `0x02` 异常自适应二分降级。
2. **OPC UA 坏点隔离**：改造 `CreateMonitoredItems` 为部分成功容错 + 失败点后台周期重探，彻底消除单点故障拖垮整条通道。
3. **DL/T 645 & CJ/T 188 RS-485 总线韧性**：单表超时/尾噪改用缓冲清理 + 单设备退避隔离，禁止销毁共享串口句柄。
4. **EtherNet/IP 批读容错与吞吐**：开启 `continue_on_error: true` 防止单 Tag 故障拆连接池，升级协商 **4002B Large Forward Open**。
5. **移除 ThingsBoard 虚假 `protobuf` UI 选项**，消除用户配置必报错陷阱。

### P1（核心架构升级——消除结构性技术债、补齐战略能力）
1. **内置驱动静态化 + 清理 `cdylib` FFI 胶水与 SDK 瘦身**：内置驱动改为 Cargo feature 静态链接；将 Excel 引擎移出 `ng-gateway-sdk`；移除 30k LOC FFI 胶水（外部扩展改用独立进程 IPC），同步推动 29 个 `third-party/` fork 精简归零或上游化。
2. **重构 `ng-gateway-southward-transport` 公共底座**：合并 5 份 `write_guard.rs`、抽象 `HalfDuplexBus`（顺带支持 **Modbus RTU-over-TCP**）与 `PipelinedMux`（彻底解决 **Modbus TCP 伪并发**与 **MC 4E 串行瓶颈**）。
3. **新建通用 MQTT v5 + Sparkplug B 北向插件 & Protobuf 编解码**：基于 `rumqttc-v5-next` + `prost` 落地标准 Protobuf 编解码与 Sparkplug B 3.0 完整状态机，复用双泳道隔离引擎。
4. **Core 统一实现数值死区（Deadband）与最小/最大上报间隔抑制**。
5. **补齐关键驱动能力短板**：DNP3 支持单通道多 Outstation + 统一连接状态监控 + 修复 TCP 超时漏传；CJ/T 188 补齐阀门开关控制闭环；OPC UA Server 补齐 Username/Password & X.509 用户认证；IEC 61850 拆分离线 NSD/Engineering crate 与 3,000 行巨型 `session/mod.rs`。

### P2（体验极致化与中长期演进）
1. **推出 `#[derive(UiSchema)]` 派生宏**：自动由配置 struct 生成表单 Schema 与校验规则，消灭近 10,000 LOC 手写 `metadata.rs`（并抽提 Kafka/Pulsar 公共路由 Schema）。
2. **`NGValue` 扩展一等 Array / Struct 类型**：打通 OPC UA 数组/结构体、EtherNet/IP UDT、IEC 61850 复合对象原生采集；OPC UA Server 支持南向 Action 暴露为 OPC UA Methods。
3. **电力与国标生态深化**：IEC 104 增加双网冗余组与可选宽松 CP56Time2a 模式；IEC 61850 Linux GOOSE 迁移至零 C 依赖 `AF_PACKET` 并接入宿主机 PTP/NTP 时钟同步质量位；评估新增 **DL/T 698.45** 与 **S7commPlus** 支持；评估纯 Rust `rskafka` 作为无 C 依赖轻量 Kafka 选项。

---

## 10. 需要用户拍板的战略决策问题

为确保架构重构方向完全贴合您的商业与产品定位，以下 **6 项关键决策**需要您明确拍板：

1. **核心商业场景与协议优先级**：当前 10 个南向驱动横跨三大行业——**电力/变电站**（IEC 61850 / IEC 104 / DNP3）、**离散制造/产线 PLC**（OPC UA / S7 / EtherNet/IP / MC / Modbus）、**能源计量抄表**（DL/T 645 / CJ/T 188）。其中哪 1–2 个领域是核心商业变现场景？（例如：若电力不是近期核心，是否应将 105k LOC 的 IEC 61850 独立拆分到独立仓库/可选 Workspace，避免拖慢主仓迭代与 CI？）
2. **是否废除内置驱动的 `cdylib` 动态库模式？**
   - 方案 A（推荐）：所有内置驱动/插件**静态编译进主二进制（配合 Cargo features 裁剪）**，直接削减 ~30k LOC FFI 胶水、消灭 15 套重复 Tokio 运行时与大量构建/内存税；未来如确有第三方闭源驱动需求，采用独立子进程 IPC（gRPC/UDS）实现强崩溃与内存隔离。
   - 方案 B：必须保留单二进制+热插拔 `.so/.dylib` 动态加载机制（请说明具体的商业分发场景，如是否需要向第三方出售闭源单独授权的 `.so` 驱动包）。
3. **如何收敛 29 个 `third-party/` Fork 依赖（104 万+ LOC）？**
   - 当前绝大多数 fork（含 `tokio`、`async-opcua-*`、`dnp3`、`pulsar`、`rust-ethernet-ip`）是为了向第三方库强行植入逐字节 `ByteBudget` 内存记账。若改为 OS/容器级内存限额 + 连接/队列条目数有界控制，是否同意**全面放弃逐字节手工堆记账契约**，回归上游标准 crates.io 依赖（仅保留极少数已提交上游 PR 的协议合规修复）？
4. **北向通用 MQTT v5 / Sparkplug B 与 Protobuf 的目标形态**：
   - 是否确认新增独立的通用 **`ng-plugin-mqtt`（MQTT v5 + 自定义 JSON/Protobuf 模板 + Sparkplug B 3.0 模式）**？
   - 自研 NG 平台北向通讯的 `.proto` 契约是否已有既定 Schema（与 `ng` AIoT 平台对齐），还是由网关侧主导定义 `ng_gateway_v1.proto`？
5. **Modbus / S7 / OPC UA 现场兼容性取舍**：
   - Modbus RTU 放开 `8N1`、Coils 宽松填充、批读异常二分降级，以及 IEC 104 可选宽松时间校验——是否同意遵循**“严格发送、宽容接收（Postel's Law）+ 告警可观测”**原则，而非当前“略有瑕疵即硬拒/拆连接”的实验室严苛策略？
6. **Kafka / GOOSE 的零 C 依赖取舍**：
   - 是否希望实现网关**100% 纯 Rust 无 C 工具链静态交叉编译**（便于 ARM64/RISC-V 边缘盒子一键分发）？若是，建议将 Linux GOOSE 从 `libpcap` 切为纯 Rust `AF_PACKET`，并将 Kafka 评估切换或并行提供纯 Rust `rskafka`。
