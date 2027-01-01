# 文档 12（P1 重点专项）：一键脱敏诊断支持包（Support Bundle）与协议原始报文环形抓包（Wire Tap）完整深度设计

> **文档状态**：终极重构蓝图 · P1 生产级设计规范  
> **基准仓库**：`ng-gateway` 仓库根目录  
> **对齐架构技术栈**：`axum 0.8` + `hyper 1.x`、`utoipa 6.0` + OpenAPI 3.1 + RFC 9457 (`application/problem+json`)、`prometheus-client 0.26.0`、`async_zip`、`pcap-file 3.0`、`ng-gateway-spi::transport` + `GrpcDriverAdapter`（`ng_gateway.plugin.v1`）、非 root 运行（`User=ng-gateway`）、3 档边缘硬件画像（最小 `512 MB RAM / 8 GB eMMC`）。  
> **权限模型**：全部诊断导出与抓包管理端点统一受控于 [`SYSTEM_ADMIN`](../../../ng-gateway-domain/src/rbac.rs#L8)（`SYSTEM_ADMIN_ROLE_CODE`）。

---

## 0. 定位、范围边界、业界标杆与硬件预算总览

### 0.1 工业现场核心痛点与本专项定位

在脱离实验室进入真实无人值守工厂、变电站、新能源场站与封闭 OT 内网后，现场运维与厂商二线研发面临两类最高频的“最后一公里”排障瓶颈：

1. **信息碎片化与无 SSH 困境**：绝大多数工业边缘网关处于物理隔离的 OT 网段，现场电工/运维人员通常没有 SSH 权限，也无法手动拼凑版本、配置、日志、指标、SQLite 元状态、网络接口与外部插件存活状态；传统手工拷贝又极易把密码、Token、TLS 私钥或完整数据库直接发进工单群造成严重安全事故。
2. **协议互操作“罗生门”**：工业现场对接 Modbus RTU/TCP、DL/T 645、CJ/T 188、S7、MC、IEC 104、IEC 61850（MMS/GOOSE）、DNP3、EtherNet/IP、OPC UA 及北向 MQTT/Kafka/Pulsar 时，80% 的扯皮集中在**“网关到底发了什么十六进制字节、PLC/电表到底回了什么原始帧、TLS 加密隧道内真实应用载荷是什么”**。现场工控机既不可能给运维开 `root` 跑 `tcpdump`，也无法抓 RS-485 串口帧或解密 TLS/外部插件流量。

本专项在 `ng-gateway` 新架构中提供两大**互补、正交、可联动**的 P1 生产级现场排障引擎：
- **上半篇 · 一键脱敏诊断支持包（Support Bundle）**：零临时磁盘大文件、峰值内存 `< 4 MiB`、经三道纵深脱敏防线过滤的流式 `.zip` 离线诊断包，一次点击即可完整安全交付二线研发。
- **下半篇 · 协议原始报文环形抓包（Wire Tap）**：关态热路径仅单次 `AtomicBool::load(Ordering::Relaxed)`（`~0.3 ns` 零堆分配零锁竞争）、全覆盖南向内置驱动 / 外部 gRPC-UDS 插件 / 北向内置插件、有界内存环形池 + 强制 TTL 自动关闭 + 协议感知凭据自动脱敏，支持 **Wireshark 原生开箱解析的 `.pcapng`**、`.jsonl` 导出、WebSocket 实时流及一键附带进 Support Bundle。

### 0.2 明确范围边界（Scope Guard）

> **本轮范围排除声明**：按照已锁定重构决策，**SQLite `VACUUM INTO` 热备/恢复、声明式配置导入导出（GitOps）、systemd 升级前自动热备与回滚、通用系统操作审计表 `audit_log`** 本轮暂不纳入，本文档严格聚焦于 **Support Bundle** 与 **Wire Tap** 两大可观测性排障子系统，不混入任何越界设计。

### 0.3 业界标杆深度调研与吸收矩阵

| 业界标杆 | 核心机制与架构亮点 | 工业边缘场景痛点 / 教训 | `ng-gateway` 针对性吸收与超越设计 |
| :--- | :--- | :--- | :--- |
| **Replicated `troubleshoot.sh`**（K8s Support Bundle 事实标准） | 声明式 Collector 管道 + 独立 Redactor 阶段 + `limits.maxSize` 约束 | 重型场景常全量读入内存再跑全量正则，易触发 OOM 与 ReDoS | 全流式 `tokio::io::duplex` 管道、单项 Collector 串行执行与独立超时、Rust 线性时间 `regex` + `aho-corasick` 预过滤 |
| **Rancher `support-bundle-kit` / `clickhouse-diagnostics`** | 层次化标准目录树 + 游标/分块流式打包 + 跨块滑窗脱敏意识 | 多并发导出争抢 CPU/RAM；分块读取时若敏感串跨 4 KiB 块边界会被漏脱敏 | 全局 `Semaphore(1)` 互斥；**按行有界缓冲 + 多行 PEM 状态机**彻底消除跨块漏扫 |
| **EMQX / NeuronEX 工业安全排障规范** | 严格隔离 OT 原始配置凭证、禁止携带 TLS 私钥、抓包最小范围与 `snaplen` 截断 | 传统 `tcpdump` 需 `root`、抓不了 RS-485 串口、看不见 TLS 明文 | 进程内应用边界抓包（非 `root` 可用）、支持串口 + TLS 解密明文 + 二层 GOOSE、默认开启凭据帧脱敏 |
| **Envoy HTTP Tap Filter (`envoy.filters.http.tap`)** | 关态极低开销开关、有界收发缓冲（`max_buffered_rx/tx_bytes`）、显式截断标志（`truncated`）、背压与管理员鉴权 | 原生缺乏二进制协议层自动脱敏；默认配置不当可能长期驻留内存 | 保留有界池 + `truncated` 标记；**补齐强制 TTL 看门狗**与**二进制协议凭据感知脱敏器** |
| **Wireshark PcapNG 规范（`pcap-file 3.0`）** | 单文件多 `IDB` 混合链路类型、`EnhancedPacketOption::Flags`（入/出方向）、`EnhancedPacketOption::Comment`（帧注释）、`DLT_USER0`（147）+ Lua Dissector | 非标准端口/裸串口无法自动命中 Wireshark 内置 Dissector | TCP/UDP 自动合成伪 L2/L3/L4 头并维护虚拟 TCP `seq/ack` 推进（可选标准端口映射）；串口提供配套 `ng_gateway_serial.lua` 一键下载 |

### 0.4 三档边缘硬件画像与硬资源预算表

为确保最小档位 **`512 MB RAM / 2 核 ARM64 / 8 GB eMMC`** 工控机在满载采集的同时触发 Support Bundle 导出或开启 Wire Tap **绝对不会触发 Linux OOM Killer 或写爆 eMMC**，两个子系统的硬约束均与 `[general].profile` 三档预设联动：

| 预算维度 | 档位 L：`constrained`<br>(512MB–1GB RAM / 8GB eMMC) | 档位 M：`standard`（默认）<br>(2–4GB RAM / 32GB eMMC) | 档位 H：`high`<br>(8GB+ RAM / NVMe SSD) |
| :--- | :---: | :---: | :---: |
| **Support Bundle 峰值附加内存** | **≤ 3.5 MiB**（硬红线 `< 4 MiB`） | **≤ 4.0 MiB** | **≤ 4.0 MiB** |
| **Support Bundle 临时磁盘写入** | **0 Byte**（纯内存流式直出） | **0 Byte** | **0 Byte** |
| **Support Bundle 总包体积硬上限** | **16 MiB**（压缩前预算 32 MiB） | **32 MiB**（压缩前预算 64 MiB） | **64 MiB**（压缩前预算 128 MiB） |
| **Support Bundle 默认日志预算** | 最近 30 min / 上限 8 MiB | 最近 60 min / 上限 24 MiB | 最近 120 min / 上限 64 MiB |
| **Support Bundle 并发导出数** | `1`（全局 `Semaphore(1)`） | `1` | `1` |
| **Wire Tap 全局最大并发会话数** | **2** | **4** | **4** |
| **Wire Tap 单会话环形池默认 / 上限** | **2 MiB / 4 MiB** | **4 MiB / 16 MiB** | **4 MiB / 16 MiB** |
| **Wire Tap 全部会话总内存封顶** | **≤ 8 MiB** | **≤ 32 MiB** | **≤ 64 MiB** |
| **Wire Tap 单帧 `snaplen` 默认 / 上限** | `4 KiB / 16 KiB` | `4 KiB / 64 KiB` | `4 KiB / 64 KiB` |
| **Wire Tap 强制 TTL 默认 / 上限** | `300 s (5m) / 1800 s (30m)` | `300 s (5m) / 1800 s (30m)` | `300 s (5m) / 1800 s (30m)` |
| **Wire Tap 停止后保留窗口** | `120 s`（到期自动释放 RAM） | `180 s` | `300 s` |

### 0.5 新架构 Crate 落位与模块边界

对照现网重构后的清晰分层（废除 `ng-gateway-utils` 中的 759 行手写 Stored ZIP [`zip_stream/mod.rs`](../../../ng-gateway-utils/src/zip_stream/mod.rs#L1-L145) 与 `ByteBudget` 耦合），新模块归属如下：

```mermaid
flowchart TB
    subgraph SPI["ng-gateway-spi (极薄公共契约层)"]
        SPITrans["transport::{TappedStream, TappedUdpSocket, EthernetL2TapHook}\nwire_tap::{WireTapSlot, TapFrame, TapSink, ProtocolKind}"]
        ProtoV1["proto/ng_gateway/plugin/v1/plugin_control.proto\n(PluginControl::SetWireTap + StreamTapFrames + TapFrameProto)"]
    end

    subgraph Common["ng-gateway-common (基础可观测与脱敏底座)"]
        Redact["redact::{SecretString, EncryptedSecret,\nAstRedactor, StreamingLineRedactor, PathGuard}"]
        SysInfo["diagnostics::system (轻量 OS/cgroup/jemalloc/procfs 探针)"]
        LogFiles["log::files (净化版目录扫描 + 防穿越/拒软链)"]
    end

    subgraph Core["ng-gateway-core (运行时业务编排引擎)"]
        TapMgr["wire_tap::{WireTapManager, BoundedTapRing,\nCredentialFrameRedactor, PcapNgExporter, JsonlExporter, TtlWatchdog}"]
        BundleSvc["support_bundle::{SupportBundleService, SupportCollector,\ncollectors/*, StreamingZipPipeline}"]
        ExtAdapter["plugin::GrpcDriverAdapter (透传 SetWireTap + 接收旁路帧)"]
    end

    subgraph Web["ng-gateway-web (Axum 0.8 + utoipa 6.0)"]
        BundleApi["api/system/support_bundle.rs\nPOST /api/v1/system/support-bundle\nGET /api/v1/system/support-bundle/capabilities"]
        TapApi["api/wire_tap/mod.rs + ws.rs\n/api/v1/wire-tap/sessions/*\nWS /api/v1/ws/wire-tap/{session_id}"]
    end

    SPI --> Core
    Common --> Core
    Core --> Web
    ExtAdapter -.->|"gRPC over UDS"| ProtoV1
```

---

# 上半篇：一键脱敏诊断支持包（Support Bundle）完整生产架构设计

---

## 1. 核心设计原则与边缘低配防 OOM 硬约束

### 1.1 现网痛点与新流式架构演进

现网 [`ng-gateway-web/src/api/boot/system/mod.rs`](../../../ng-gateway-web/src/api/boot/system/mod.rs#L818-L875) 的日志下载端点复用 [`ng-gateway-utils/src/zip_stream/mod.rs`](../../../ng-gateway-utils/src/zip_stream/mod.rs#L1-L145)，存在三个无法满足 Support Bundle 需求的根本限制：
1. 仅支持**未压缩 Stored ZIP**（调用 `zip::unstable::format` 私有不稳定 API），面对动辄数十 MiB 的文本日志与 Prometheus 文本无法压缩，弱网/4G 下载耗时长达数分钟；
2. 强耦合已废止的 `ByteBudget` / `BlockingWork` / `futures-intrusive` 手写同步线程桥接；
3. 只能打包磁盘静态文件列表 `Vec<(String, PathBuf)>`，无法边采集动态 JSON/TOML/Metrics/PcapNG 边走流式脱敏管道直出。

新架构全面迁移至 **`async_zip`（`ZipFileWriter::with_tokio` + `ZipEntryBuilder` + `write_entry_stream`）+ `tokio::io::duplex(64 * 1024)` + `tokio_util::io::ReaderStream` + `axum::body::Body::from_stream`**：
- **零磁盘临时大文件**：整个导出流程**不在 `/tmp`、`/var/lib/ng-gateway` 或内存 `Vec<u8>` 中暂存完整 ZIP 或中间大文件**；`async_zip` 对流式 Entry 自动使用 ZIP 规范的 General Purpose Bit 3（Data Descriptor）在每个 Entry 尾部写入 CRC32 与长度，**全程无需 `AsyncSeek`**。
- **天然 HTTP 背压闭环**：`tokio::io::duplex(64 * 1024)` 充当精确 64 KiB 有界管道。若现场管理员处于低速 VPN/4G 网络，TCP 发送缓冲满 → `Body::from_stream` 暂停拉取 `ReaderStream` → `duplex` 写端 `.await` 挂起 → `ZipFileWriter` 与当前 Collector 同步停读，**绝不会因为消费端慢导致后台无界积压内存**。
- **取消即清理**：一旦浏览器关闭标签页或网络断连，Axum Drop `Body` → Drop `duplex` 读端 → 写端立刻收到 `BrokenPipe` → 后台导出任务立即中止并 `Drop` `OwnedSemaphorePermit`，释放全局并发锁与所有文件句柄。

```mermaid
sequenceDiagram
    autonumber
    participant UI as Web UI (SYSTEM_ADMIN)
    participant Axum as Axum Handler<br/>POST /api/v1/system/support-bundle
    participant Sem as 全局 Semaphore(1)
    participant Pipe as tokio::io::duplex(64 KiB)
    participant Task as 后台导出任务<br/>(串行 Collector 编排)
    participant Redact as 三道防线脱敏流水线
    participant Zip as async_zip ZipFileWriter<br/>(Deflate Fast)

    UI->>Axum: POST 请求 (选项/时间窗/WireTap IDs)
    Axum->>Sem: try_acquire_owned()
    alt 已有导出任务在运行
        Sem-->>Axum: Err(TryAcquireError::NoPermits)
        Axum-->>UI: 409 Conflict (RFC 9457 + Retry-After: 10)
    else 获取唯一许可成功
        Sem-->>Axum: Ok(OwnedSemaphorePermit)
        Axum->>Pipe: tokio::io::duplex(64 * 1024)
        Axum->>Task: tokio::spawn (移交 permit + duplex writer)
        Axum-->>UI: 200 OK (Transfer-Encoding: chunked, application/zip)
        loop 按优先级串行遍历已启用的 Collectors
            Task->>Task: tokio::time::timeout(collector.timeout(), ...)
            alt Collector 成功
                Task->>Redact: 推送结构化对象 / 64 KiB 文本块
                Redact->>Zip: write_entry_stream() -> Deflate 压缩写入
                Zip->>Pipe: AsyncWrite (受 64 KiB 背压限流)
                Pipe-->>UI: HTTP Chunk 流式下发
            else 单项超时 / 局部故障
                Task->>Task: 记录 CollectorError 至 errors 列表 (绝不中断!)
            end
        end
        Task->>Zip: 写入 _errors.json & manifest.json (汇总耗时/截断/脱敏统计)
        Task->>Zip: zip.close().await (写出 Central Directory + EOCD)
        Task->>Sem: Drop OwnedSemaphorePermit (立即解锁)
    end
```

### 1.2 峰值内存 `< 4 MiB` 精确工程核算

为证明 512 MB RAM 边缘盒子下绝对零 OOM，对导出任务全链路瞬时堆占用做逐项上界核算（串行执行各 Collector，任意时刻内存中**仅存在 1 个活跃 Entry 的工作缓冲区**）：

| 内存组件 | 固定/峰值上限 | 工程实现约束 |
| :--- | :---: | :--- |
| `tokio::io::duplex` 管道环形缓冲 | `64 KiB` | `tokio::io::duplex(64 * 1024)` |
| `ReaderStream` HTTP Chunk 读取缓冲 | `32 KiB` | `ReaderStream::with_capacity(reader, 32 * 1024)` |
| `async_zip` Deflate (`DeflateOption::Fast`) 状态机 | `~320 KiB` | 使用 `Fast`（zlib level 1–3）而非 `Best`，兼顾 ARM Cortex-A53 CPU 占用（提速 3x）与极小滑窗内存 |
| 文本日志流式读取器 + `StreamingLineRedactor` | `96 KiB` | 32 KiB 读缓冲 + 单行硬截断 16 KiB + 32 KiB 输出写缓冲 + 状态机常量开销 |
| 单项结构化 Collector 瞬时序列化缓冲（`topology`/`metrics`） | `≤ 1.5 MiB` | `prometheus-client` 与 `topology` 直接流式写入 `EntryStreamWriter`（通过 `SyncToAsync` 64 KiB 小块冲刷），绝不构造 20 MiB 大 `String` |
| `async_zip` Central Directory 元数据表（约 30–80 个 Entry） | `≤ 32 KiB` | 仅存文件名、CRC32、偏移量 |
| `manifest.json` + `_errors.json` 内存累计结构 | `≤ 64 KiB` | 单条错误详情硬截断 512 字节 |
| **导出任务总峰值堆内存合计** | **≈ 2.1 MiB（安全裕量 < 4.0 MiB）** | **相比 512 MB 物理内存占比 < 0.8%** |

### 1.3 全局并发互斥、单项超时降级与总包硬上限裁决

1. **全局并发互斥（`Semaphore(1)`）**：
   - `SupportBundleService` 持有一个全局 `export_gate: Arc<Semaphore>`（初始许可 `1`）及一个 `active_export: RwLock<Option<ActiveExportMeta>>`（记录发起人、开始时间、当前执行阶段）。
   - 当第二个管理员同时点击“导出诊断包”时，`try_acquire_owned()` 立即失败，返回标准 **RFC 9457 `409 Conflict`**（`code: "SUPPORT_BUNDLE_ALREADY_RUNNING"`，`Retry-After: 10`，响应细节中提示当前导出已运行秒数），避免多请求叠加击穿低配 ARM64 CPU 与内存。
   - 保护性总超时（默认 `60s`，高配 `120s`）：整个后台导出任务包裹在总截止时间（`deadline`）内，防止异常慢速连接永久霸占 `Semaphore(1)`（超过总超时或空闲写阻塞超过 `15s` 强制中止流并释放许可）。

2. **单项 Collector 独立超时与“局部失败绝不阻断”原则**：
   - 工业现场故障期间，SQLite 可能被长事务短暂阻塞、`ng-netd` UDS 可能已崩溃、某个外置 SD/eMMC 挂载点可能发生 I/O 抖动。
   - 每个 `SupportCollector` 声明自身硬超时（默认 `3s–5s`），编排器以 `tokio::time::timeout(collector.timeout(), ...)` 执行：
     - 若返回 `Err(Elapsed)` 或采集报错，编排器记录一条 `CollectorFailure { collector, code, message, elapsed_ms }` 追加至 `errors` 列表，**立即跳过并继续采集下一项**；
     - 最终必然写出 `_errors.json` 与 `manifest.json`（标记 `status: "complete" | "partial"`），确保工程师始终能拿到完整的其余诊断上下文。
   - **写入顺序精心编排**：`manifest.json` 与 `_errors.json` **最后写入 ZIP 流**（无需回头修改前面已发出的字节！），从而能够精确记录每一个前置 Collector 的真实耗时、压缩前字节数、是否触发截断、以及脱敏命中次数。

3. **总包字节硬上限与分层预算分配（Hard Size Budget）**：
   - 编排器维护一个 `BundleBudget { max_uncompressed_bytes: u64, used_uncompressed_bytes: u64 }`（按硬件档位设定上限，且支持请求参数在档位上限内调小）。
   - **分层保底策略**：
     - **P0 必保区（预留 20% 预算，约 4–12 MiB）**：`manifest.json`、`_errors.json`、`system/hardware_and_os.json`、`config/gateway.redacted.toml`、`storage/sqlite_diagnostics.json`、`topology/summary.redacted.json`、`metrics/prometheus.txt`、`network/ng_netd_status.json`——无论日志有多大，这 8 类核心状态**永远优先完整保留**；
     - **P1 抓包快照区（按需预留至多 35% 预算）**：用户勾选的 `wiretap/` 快照；
     - **P2 弹性日志区（动态吃满剩余预算，硬封顶至 `max_log_bytes`）**：按文件修改时间**从新到旧**优先采集活跃日志与最近轮转文件；单个大日志文件通过 `seek` 定位到文件尾部 `tail` 字节读取（避免从 50 MiB 旧头部开始浪费预算），一旦触及剩余预算立即在行边界优雅截断并在该文件首/尾插入 `[NG-GATEWAY TRUNCATED: oldest bytes omitted to fit bundle budget]` 标记，同时在 `manifest.json` 记录 `truncated: true`。

---

## 2. 诊断包内部标准目录树与每项精确数据源

### 2.1 标准 ZIP 归档命名与目录树

下载文件名规范（严格 ASCII 安全字符，防跨操作系统解压乱码）：
```text
ng-support-<sanitized-hostname>-<YYYYMMDDTHHMMSSZ>.zip
```
例如：`ng-support-edge-rk3588-line3-20261231T081522Z.zip`。

归档内部标准目录树：
```text
ng-support-edge-rk3588-line3-20261231T081522Z/
├── manifest.json                         # [必选·最后写入] 全局元信息、版本、各项耗时/字节/脱敏统计
├── _errors.json                          # [必选·最后写入] 单项超时或降级告警清单（无错误时为 []）
├── system/
│   └── hardware_and_os.json              # [必选] OS/内核/CPU/RAM/cgroup/jemalloc/磁盘/进程 FD 与线程
├── config/
│   └── gateway.redacted.toml             # [必选] 运行态生效配置（脱敏 + 来源注释）
├── storage/
│   └── sqlite_diagnostics.json           # [必选] SQLite PRAGMA/表行数/WAL 大小/迁移版本/quick_check（严禁导 .db!）
├── topology/
│   └── summary.redacted.json             # [必选] 脱敏通道/设备/点位统计、驱动/外部插件健康、连接态与近期错误
├── metrics/
│   └── prometheus.txt                    # [必选] prometheus-client 0.26.0 实时 OpenMetrics 文本快照
├── network/
│   └── ng_netd_status.json               # [必选·可降级] ng-netd 脱敏网络摘要（绝不含 Wi-Fi PSK/AP 密码）
├── logs/                                 # [默认勾选·可配时间窗与上限]
│   ├── _index.json                       #   扫描到的全部日志文件元数据与本次截断/筛选说明
│   ├── host.log                          #   宿主主日志（经三道脱敏流水线）
│   ├── modbus.log                        #   分驱动/插件日志（按请求 channel_ids 过滤或全部近期日志）
│   └── ...
└── wiretap/                              # [可选勾选] 附带活跃或保留窗内的 Wire Tap 脱敏快照
    ├── session_<uuid>_meta.json          #   会话配置、丢帧与脱敏统计
    ├── session_<uuid>.pcapng             #   Wireshark 开箱可分析的标准 PcapNG（默认已脱敏凭据）
    └── session_<uuid>.jsonl              #   可选轻量文本镜像（供无 Wireshark 环境检索）
```

### 2.2 统一 Collector Trait 与逐项数据源规范

#### Rust 核心抽象（`ng-gateway-core/src/support_bundle/collector.rs`）

```rust
use async_trait::async_trait;
use std::time::Duration;

/// Diagnostic collector output statistics recorded into `manifest.json`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CollectorReport {
    /// Logical collector identifier (e.g. "system", "sqlite", "logs").
    pub name: &'static str,
    /// Execution status: "ok", "partial", "skipped", or "failed".
    pub status: CollectorStatus,
    /// Number of archive entries emitted by this collector.
    pub entry_count: u32,
    /// Uncompressed bytes written into the ZIP stream.
    pub uncompressed_bytes: u64,
    /// Whether output was truncated due to size or time budgets.
    pub truncated: bool,
    /// Total redactions applied inside this collector's output.
    pub redaction_hits: u64,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

/// Pluggable diagnostic data source streaming directly into the active ZIP writer.
#[async_trait]
pub trait SupportCollector: Send + Sync {
    /// Stable collector identifier used in request filters and `manifest.json`.
    fn name(&self) -> &'static str;

    /// Hard per-collector timeout; exceeding it records an entry in `_errors.json`.
    fn timeout(&self) -> Duration {
        Duration::from_secs(4)
    }

    /// Collect and stream one or more sanitized entries into the archive sink.
    async fn collect(
        &self,
        ctx: &mut BundleWriteContext<'_>,
    ) -> Result<CollectorReport, CollectorError>;
}
```

#### 九大核心数据项精确规格表

| 归档路径 | 独立超时 | 精确数据源与采集方式 | 边缘安全与性能铁律 |
| :--- | :---: | :--- | :--- |
| **`manifest.json`** | 1 s | `env!("CARGO_PKG_VERSION")`、编译期注入 `NG_GIT_SHA` / `NG_BUILD_FEATURES` / `NG_TARGET_TRIPLE`、当前 `profile` 档位、采集起止 UTC、各 Collector `CollectorReport` 数组、三道脱敏引擎总命中计数、请求筛选参数回显 | **严禁在 `manifest.json` 中记录操作员 Token/Cookie/原始密码**；仅记录脱敏后的 `requested_by_username` 与 `bundle_id` |
| **`system/hardware_and_os.json`** | 3 s | ① **OS/内核**：读取 `/proc/version`、`/etc/os-release`、`uname`（macOS 用 `sysctl`）；<br>② **CPU/RAM**：按需定向 `sysinfo::System::new_with_specifics(RefreshKind::nothing().with_cpu(...).with_memory(...))`（**彻底废除现网 [`system.rs#L52`](../../../ng-gateway-common/src/metrics/system.rs#L52) 的 `System::new_all()` 全机进程扫描！**）；<br>③ **cgroup 真实配额**：Linux 优先读自迁移叶节点 `<svc_cg>/host/memory.current` 与父级 `<svc_cg>/memory.max` + `cpu.max`（cgroup v2），回退 v1；<br>④ **`jemalloc` 分配器统计**：Linux 启用 `tikv-jemalloc-ctl`（`epoch::advance()` → 读取 `stats::{allocated, active, resident, mapped, retained}`），秒级区分“Rust 堆泄漏”与“OS 页缓存/碎片”；<br>⑤ **磁盘与 eMMC**：仅对 `runtime_dir`、`/var/lib/ng-gateway`、`log_dir` 所在挂载点调用 `statvfs`（获取总/可用字节与 inode 剩余），绝不枚举无关卷；<br>⑥ **自身进程与运行时**：**严格白名单仅读取 `/proc/self/{status,limits,statm}` 与统计 `/proc/self/fd` 打开句柄数**、线程数、进程 Uptime 及 Tokio `Handle::current().metrics()`；**硬编码禁止读取 `/proc/self/environ`、`/proc/self/cmdline` 与 `/proc/self/maps`**（防环境变量秘密与 ASLR 布局泄漏） | 非 `root` `User=ng-gateway` 对白名单 `/proc/self/*`、`/sys/fs/cgroup/*`、`statvfs` 100% 只读无权限障碍；采集耗时 `< 15 ms` |
| **`config/gateway.redacted.toml`** | 2 s | 从运行态生效的 `Settings` 快照结合 `figment` 来源元数据导出为可读 TOML，每个字段尾注 `# source: default \| file \| env(NG_...)`；同时附带 `NG__*` 白名单环境变量键名列表（敏感值脱敏） | 经过防线 ①（`SecretString` 类型级强制脱敏）+ 防线 ②（TOML AST Key-Name 递归脱敏）双重净化；绝不原始拷贝磁盘文件（防止手工误填注释中的密码泄漏） |
| **`storage/sqlite_diagnostics.json`** | 4 s | 使用**独立只读 SQLite 连接**（`sqlite://<path>?mode=ro` + `PRAGMA query_only = ON` + `PRAGMA busy_timeout = 2000`）：<br>① `PRAGMA` 快照：`journal_mode`, `synchronous`, `page_size`, `page_count`, `freelist_count`, `wal_autocheckpoint`, `cache_size`, `foreign_keys`, `sqlite_version()`；<br>② 物理文件体积：`fs::metadata` 读取 `.db`、`-wal`、`-shm` 字节数；<br>③ 迁移记录：查询 `seaql_migrations`（版本名 + `applied_at`）；<br>④ 各业务表行数统计：对白名单业务表（`channel`, `device`, `point`, `action`, `app`, `app_sub`, `driver`, `plugin`, `user`, `role`, `menu`）执行 `SELECT COUNT(*)`；<br>⑤ 一致性快检：`PRAGMA quick_check(10)`（硬限返回前 10 条错误，3s 超时自动降级跳过，防止超慢 eMMC 卡死） | **绝对红线：严禁将原始 `ng-gateway.db` / `-wal` / `-shm` 打包进诊断包！** 不查询任何业务表的行数据或凭据列 |
| **`topology/summary.redacted.json`** | 4 s | 从内存运行态拓扑快照（无 SQLite 重查询）与监控管理器导出：<br>① 汇总统计：通道数、设备数、点位数、动作数、北向 App 数与订阅数；<br>② 南向通道明细：id、name、driver_type、enabled、collection_type、连接状态机当前态、最近 10 条断连/采集错误（脱敏后）、`driver_config`（经防线 ①+② 彻底脱敏）、按设备聚合的健康状态摘要（超 500 台设备时自动切换为“异常设备明细 + 正常设备计数”防止体积爆炸）；<br>③ 驱动与北向插件清单：id、name、version、`runtime_kind`（`builtin_static` / `external_grpc_uds`）；<br>④ **外部 gRPC-UDS 插件运行态**：PID、UDS 路径、存活状态、累计重启次数、最近退出码/信号、最后心跳延迟 ms；<br>⑤ 北向 App 明细：id、name、plugin_type、连接状态、脱敏后的 `config`、投递/断网缓冲水位统计 | 禁止直接倾倒全量 200,000 点位明细（仅导统计分布与错误 Top 50 异常点位），保持体积 `< 1 MiB` |
| **`metrics/prometheus.txt`** | 3 s | 调用 `NGMetricsHub::refresh_for_scrape()`（升级为轻量局部刷新）并使用 `prometheus_client::encoding::text::encode` 直接流式编码至 ZIP Entry | 复用 `prometheus-client 0.26.0` 低基数红线，单次快照通常 `20–120 KiB` |
| **`network/ng_netd_status.json`** | 3 s | 若配置启用了 `ng-netd` 且统一 UDS socket（**`/run/ng-netd/api.sock`**）可达，调用其**专用只读诊断接口 `GET /v1/diagnostics/summary`**，仅返回：接口名、MAC（可选保留前 3 字节 OUI）、链路 Up/Down、速率、IPv4/IPv6 地址与前缀、默认网关、DNS 列表、Wi-Fi SSID 与信号强度 RSSI/信道、AP 是否启用（`passwordConfigured: bool`，绝不含密码字段）及客户端数量 | **严禁拉取或包含 Wi-Fi PSK、AP 密码、WPA Enterprise 凭据、802.1X 私钥！** 对 `ng-netd` 返回的任意错误文本（如 D-Bus / `hostapd` / `dnsmasq` 异常）在写入 `_errors.json` 或日志前必须经过 **`sanitize_netd_error()` + 防线 ③ `StreamingLineRedactor` 双重敏感文本清洗**（禁止回显配置文件原文行或 D-Bus Variant Dump）；在 Docker/K8s/macOS 或 `ng-netd` 未安装时静默写入 `{"available": false, "reason": "ng_netd_socket_not_found"}`，不报故障 |
| **`logs/*.log`** | 15 s | 复用并净化 [`ng-gateway-utils/src/log_files.rs`](../../../ng-gateway-utils/src/log_files.rs#L172-L220) 的安全扫描规则（严格 `O_NOFOLLOW` / 拒绝符号链接 / 拒绝 `..` 与隐藏文件 / 仅允许 `.log` 与 `.log.*.zst`）：<br>① 按 `modified_at` 降序排列，若请求指定 `channel_ids` 则优先匹配 `host.log*` + 对应驱动日志；<br>② 若归档文件为 `.zst` 压缩日志，在内存中流式经 `async_compression::tokio::bufread::ZstdDecoder` 边解压边脱敏再进 ZIP；<br>③ 按 `log_window_minutes` 与剩余字节预算执行尾部定位读取，**默认 100% 强制经过防线 ③ `StreamingLineRedactor`** | 绝不绕过脱敏直拷原始文件；日志读完或触及硬预算自动停止并在 `logs/_index.json` 写明截断边界 |
| **`wiretap/*`** | 10 s | 仅当请求显式传入 `wiretap_session_ids`（或 `include_active_wiretap: true`）时触发：对目标 `WireTapSession` 的环形缓冲执行**只读快照克隆（仅浅拷贝 `Bytes` 引用计数指针，零负载字节深拷贝！）**，立刻释放环形锁，再在锁外经 `CredentialFrameRedactor`（强制开启）+ `PcapNgExporter` / `JsonlExporter` 流式写入 ZIP | 锁持有时间 `< 200 µs`，不干扰活跃协议抓包；在 Support Bundle 中**强制锁定 `redact_credentials = true`**（不允许打包未脱敏凭据帧） |

#### `system/hardware_and_os.json` 输出示例

```json
{
  "captured_at_utc": "2026-12-31T08:15:22.418Z",
  "hardware_profile": "constrained",
  "os": {
    "name": "Debian GNU/Linux 12 (bookworm)",
    "kernel": "6.1.75-rockchip-rk3588",
    "arch": "aarch64",
    "hostname": "edge-rk3588-line3"
  },
  "cpu": {
    "logical_cores": 2,
    "load_avg_1m_5m_15m": [0.42, 0.38, 0.31],
    "host_usage_percent": 18.4,
    "cgroup_quota_cores": 2.0
  },
  "memory": {
    "host_total_bytes": 536870912,
    "host_available_bytes": 312475648,
    "cgroup_version": 2,
    "cgroup_limit_bytes": 536870912,
    "cgroup_current_bytes": 96468992
  },
  "allocator_jemalloc": {
    "available": true,
    "allocated_bytes": 41943040,
    "active_bytes": 46137344,
    "resident_bytes": 58720256,
    "mapped_bytes": 83886080,
    "retained_bytes": 16777216
  },
  "process": {
    "pid": 1482,
    "uid": 997,
    "user": "ng-gateway",
    "uptime_secs": 432819,
    "rss_bytes": 62914560,
    "open_fds": 124,
    "max_fds": 65536,
    "os_threads": 9,
    "tokio_workers": 2,
    "tokio_blocking_threads": 2,
    "tokio_global_queue_depth": 0
  },
  "storage_mounts": [
    {
      "purpose": "data_dir",
      "path": "/var/lib/ng-gateway",
      "total_bytes": 7516192768,
      "available_bytes": 5120000000,
      "inodes_free": 412030
    },
    {
      "purpose": "log_dir",
      "path": "/var/log/ng-gateway",
      "total_bytes": 7516192768,
      "available_bytes": 5120000000,
      "inodes_free": 412030
    }
  ]
}
```

---

## 3. 纵深结构化脱敏引擎（Zero-Leak Redaction Pipeline）详细设计

工业现场诊断包一旦发出即脱离网关控制域。单一正则脱敏极其脆弱（新字段名遗漏、多行私钥被截断、编码变形等）。因此本架构实施**“三道独立防线 + 绝对禁采红线”**的纵深防御设计，确保即使前一道防线遗漏，后一道也能 100% 兜底拦截。

```mermaid
flowchart LR
    Src["原始数据源\n(Settings / Topology / Logs / WireTap)"] --> Gate{"PathGuard 绝对禁采红线\n(master.key / *.key / *.db / auth表)"}
    Gate -->|"命中黑名单"| Deny["硬拒绝 + 告警日志\n绝不进入流水线"]
    Gate -->|"放行"| L1["防线 ①：类型级结构化脱敏\nSecretString / EncryptedSecret\nSerialize/Display 强制 [REDACTED]"]
    L1 --> L2["防线 ②：AST Key-Name 递归脱敏\nJSON / TOML 键名规则集 +\nUI Schema sensitive:true 标记"]
    L2 --> L3["防线 ③：流式文本正则与状态机扫描\nAho-Corasick 预触发 + 线性 Regex +\n多行 PEM 状态机 (防跨块逃逸)"]
    L3 --> Out["安全脱敏字节流\n-> async_zip EntryStreamWriter"]
```

### 3.1 防线 ①：类型级结构化脱敏（Compile-Time Secret Guard）

在新架构配置与域模型中，所有已知凭据字段均采用强类型封装（基于 `zeroize::ZeroizeOnDrop`），从**编译期与序列化入口**彻底杜绝意外打印或序列化泄漏：

```rust
use serde::{Serialize, Serializer};
use zeroize::ZeroizeOnDrop;

/// Unified redaction placeholder across all structured and text outputs.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// In-memory secret wrapper that never reveals its inner value via `Debug`, `Display`, or `Serialize`.
#[derive(Clone, ZeroizeOnDrop)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicit opt-in escape hatch; statically auditable via grep/lint.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(REDACTED_PLACEHOLDER)
    }
}

impl std::fmt::Display for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(REDACTED_PLACEHOLDER)
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED_PLACEHOLDER)
    }
}

/// Envelope-encrypted secret stored in SQLite (`$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`).
/// Even ciphertext MUST NOT leave the gateway inside a Support Bundle.
#[derive(Clone, Debug)]
pub struct EncryptedSecret {
    pub envelope: String,
}

impl Serialize for EncryptedSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED_PLACEHOLDER)
    }
}
```

> **安全细节**：不仅明文严禁导出，连 SQLite 中统一格式的 AES-256-GCM 密文串 `$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>` 也**严禁导出**，防止配合离线侧信道或未来密钥轮换失误被解密。

### 3.2 防线 ②：结构化 Key-Name 递归脱敏器（JSON / TOML AST Walker）

对于外部插件动态配置、自由形态 `driver_config: serde_json::Value` 或 `gateway.toml` 中的第三方扩展段，类型系统无法在编译期穷举所有敏感键名。防线 ② 对所有导出的 JSON 与 TOML AST 执行深度优先递归遍历（同时覆盖嵌套对象与数组元素）：

1. **驱动/插件 Schema 协同标注**：若当前 `driver_config` / `app.config` 关联的 UI Schema 在某 JSON Pointer/数组路径声明了 `sensitive: true`，无条件替换值为 `"[REDACTED]"`。
2. **密文信封识别**：遇到任何以 **`$enc:v1:aes256gcm:`** 开头的字符串值（及防旧格式残留的 `$enc` 键），直接折叠替换为 `"[REDACTED]"`。
3. **规范化键名匹配规则集**：将 Key 转小写并剔除 `_` 与 `-` 后做**大小写不敏感子串/后缀匹配**（精确覆盖 camelCase 如 `saslPassword`、`keyPassword`、`provisionDeviceSecret`、`authToken`、`accessToken`、`clientSecret`，避免误杀合法字段如 `max_tokens_per_sec` / `password_min_length`）：
   - **敏感子串规则**：`password`、`passwd`、`secret`、`privatekey`、`privkey`、`passphrase`、`apikey`、`accesskey`、`secretkey`、`authorization`、`proxyauthorization`、`cookie`、`setcookie`、`credential`、`psk`、`wpakey`、`jwt`、`sastoken`、`bearer`、`clientsecret`、`provisionkey`、`keystorepass`、`truststorepass`、`token`（但白名单放行已知无害计量/策略字段：`token_bucket_*`、`tokenBucket*`、`max_tokens*`、`maxTokens*`、`password_min_length`、`passwordMinLength`、`password_policy`、`passwordPolicy`、`auth_mode`、`tls_enabled`、`security_policy`）。
   - **URL 凭证嵌入清洗**：即使键名本身不敏感（如 `broker_url`、`endpoint`、`proxy`、`dsn`、`connection_string`），对其字符串值同步执行 URI 用户密码（`user:pass@`）、URL Query 凭据（`?token=`/`?sig=`/`?api_key=`）与 ThingsBoard 路径令牌（`/api/v1/<TOKEN>/(telemetry|attributes|rpc)`）清洗。
4. **低熵字典防护**：脱敏占位符默认统一输出纯 `"[REDACTED]"`，**默认不输出密码哈希前缀**（避免工业现场常见的 4–8 位短密码或数字 PIN 码被离线彩虹表撞库反推）；仅输出脱敏总命中计数 `redaction_hits` 到 `manifest.json` 供审计核验。

### 3.3 防线 ③：流式文本正则与多行状态机兜底扫描器

在日志流（`logs/*.log`）以及所有结构化 JSON/TOML 序列化字节流写出前的最终关卡，部署 `StreamingLineRedactor`：

#### 解决“跨 4 KiB 块边界切分逃逸”与“ReDoS 攻击”的三大工程设计

1. **按行有界缓冲（Bounded Line Framing）**：
   - 绝不对任意固定 4 KiB 字节切片直接跑正则（否则一个 `Bearer eyJhbG...` 恰好被切在 `4094..4150` 位置就会绕过脱敏！）。
   - 采用 `AsyncBufRead` 逐行读取至 `\n`，单行硬上限 **`16 KiB`**；若极端情况下遇到单行超长二进制/Base64 垃圾日志，按 `16 KiB` 切片处理时**保留尾部 256 字节滑动重叠窗（Overlap Tail）**进入下一片扫描，彻底封闭边界逃逸漏洞。
2. **多行私钥/证书区块状态机（Multi-Line PEM State Machine）**：
   - 单行正则无法拦截跨 20–50 行的 PEM 私钥体！`StreamingLineRedactor` 内置显式状态 `in_pem_private_key: bool`：
     - 匹配到 `-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----`（含 `RSA PRIVATE KEY`、`EC PRIVATE KEY`、`OPENSSH PRIVATE KEY`、`ENCRYPTED PRIVATE KEY`、`PGP PRIVATE KEY BLOCK`）→ 输出 `-----BEGIN PRIVATE KEY-----\n[REDACTED PEM PRIVATE KEY BODY]\n` 并置 `in_pem_private_key = true`；
     - 在 `in_pem_private_key == true` 期间，**吞噬一切中间行**直至匹配到 `-----END ... PRIVATE KEY-----` 或达最大保护行数（256 行）才退出状态，确保即使日志被半路截断也绝不泄出一行 Base64 私钥体！
3. **两阶段高性能扫描（`Aho-Corasick` 快速短路 + 线性时间 `regex`）**：
   - Rust 官方 `regex` crate 底层基于有限自动机（NFA/DFA，无回溯），**天然具备 $O(n)$ 线性时间复杂度，100% 免疫 ReDoS**。
   - 在 ARM Cortex-A53 低配 CPU 上，先用 `aho-corasick`（SIMD/DFA 一次多模式扫描）检查行内是否包含触发锚点（大小写不敏感：`bearer`, `basic `, `eyj`, `://`, `/api/v1/`, `sig=`, `password`, `passwd`, `passphrase`, `secret`, `token`, `api_key`, `apikey`, `psk`, `credential`, `sas`, `authorization`, `cookie`, `$enc:v1:`, `private key`, `-----begin`, `master.key`, `signing.key`）。**95%+ 普通业务日志行在一次 O(n) 字节扫描后直接零分配透传**，导出吞吐在低配 ARM64 上仍可达 `> 80 MiB/s`！

#### 防线 ③ 完整内置文本脱敏规则表（红队加固版，0 穿透）

| 规则 ID | 目标威胁模式 | 匹配模式（Rust `regex`，线性无回溯） | 替换输出 |
| :--- | :--- | :--- | :--- |
| `R01` | PEM 私钥区块（多行状态机） | `-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----` ... `-----END ...-----` | `[REDACTED:PEM_PRIVATE_KEY]` |
| `R02` | HTTP Bearer / JWT 令牌（兼容 JSON/Debug 引号与 `Proxy-Authorization`） | `(?i)((?:proxy-)?authorization"?\s*[:=]\s*["']?bearer\s+)[A-Za-z0-9\-._~+/]+=*` 与 `\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b` | `${1}[REDACTED:BEARER]` / `[REDACTED:JWT]` |
| `R03` | HTTP Basic Auth 凭据（兼容 JSON 引号与 `Proxy-Authorization`） | `(?i)((?:proxy-)?authorization"?\s*[:=]\s*["']?basic\s+)[A-Za-z0-9+/=]{6,}` | `${1}[REDACTED:BASIC_AUTH]` |
| `R04` | Cookie / Set-Cookie 头部（兼容 JSON 引号且整值全脱敏防多 Cookie 逃逸） | `(?i)((?:set-)?cookie"?\s*[:=]\s*["']?)[^\r\n"']+` | `${1}[REDACTED:COOKIE]` |
| `R05` | URL 内嵌账号密码 | `([a-zA-Z][a-zA-Z0-9+.-]{1,15}://[^/\s:@]{1,64}:)[^@\s/]+(@)` | `${1}[REDACTED]${2}` |
| `R06` | 日志结构化 KV 凭据（**移除 `\b` 左边界，支持驼峰后缀/子串精确命中 `saslPassword`/`keyPassword`/`provisionDeviceSecret`/`authToken`/`accessToken`/`clientSecret`!**） | `(?i)((?:[A-Za-z0-9_.-]*(?:password\|passwd\|pwd\|passphrase\|secret\|token\|api[_-]?key\|apikey\|private[_-]?key\|access[_-]?key\|client[_-]?secret\|psk\|wpa[_-]?key\|credential))"?\s*[:=]\s*)(?:"[^"]*"\|'[^']*'\|\S+)`（配合无害字段精确白名单跳过：`passwordMinLength`、`passwordPolicy`、`maxTokens`、`tokenBucket*`） | `${1}"[REDACTED]"` |
| `R07` | 唯一 AES-256-GCM 密文格式 | `\$enc:v1:aes256gcm:[A-Za-z0-9_-]+:[A-Za-z0-9_-]+:[A-Za-z0-9_-]+` | `[REDACTED:ENC_ENVELOPE]` |
| `R08` | 裸 KEK / 签名密钥标签 | `(?i)((?:[A-Za-z0-9_.-]*(?:master[_-]?key\|kek\|signing[_-]?key\|jwt[_-]?secret))"?\s*[:=]\s*["']?)[A-Za-z0-9+/=_-]{16,}` | `${1}[REDACTED:KEY]` |
| `R09` | URL Query 敏感参数（防 `?token=`/`?sig=`/`?api_key=` 穿透） | `(?i)([?&](?:access[_-]?token\|refresh[_-]?token\|id[_-]?token\|auth[_-]?token\|token\|api[_-]?key\|apikey\|key\|secret\|sig\|signature\|password\|passwd\|pwd\|auth\|session)=)[^&\s"'<>]+` | `${1}[REDACTED:URL_PARAM]` |
| `R10` | ThingsBoard URL 路径设备访问令牌 | `(/api/v1/)[^/\s"'<>]+(/(?:telemetry\|attributes\|rpc)\b)` | `${1}[REDACTED:TB_TOKEN]${2}` |

### 3.4 绝对禁采红线（Hard Deny-List）

任何 Collector（无论现在还是未来扩展）打开本地路径前必须通过 `PathGuard::assert_bundle_allowed(path)` 硬校验，命中以下任一项直接拒绝并记录安全告警：

| 禁采类别 | 绝对禁止采集的具体路径与对象 | 禁止原因 |
| :--- | :--- | :--- |
| **主密钥与身份密钥目录** | `/var/lib/ng-gateway/secrets/*`（含 **`master.key`**、**`signing.key`**、**`bootstrap-admin.json`**）、`*.identity/*`、环境变量 `NG__SECURITY__MASTER_KEY_FILE` 指向的任意文件 | 一旦泄漏可解密全库信封凭据、伪造 `SYSTEM_ADMIN` JWT 或暴露首次明文管理员口令 |
| **北向/插件运行态状态与 WAL 目录** | **`data/state/**`**（含 `data/state/northward/*/app_*/mqtt_checkpoint.bin`、`buffer/*.wal` 等，**与文档 13 `R-10` 100% 对齐**） | 含运行时会话检查点与数百 MiB P2 断网续传 WAL，严禁打包进诊断包（仅导出只读统计 JSON） |
| **进程环境变量与命令行** | **`/proc/self/environ`**、**`/proc/self/cmdline`**、`/proc/self/maps`（`/proc/self/*` 仅白名单放行 `{status, limits, statm, fd}`） | 防止容器/systemd 环境变量中的外部秘钥或启动参数凭据经诊断包泄漏 |
| **TLS / OPC UA 私钥** | `*.key`、`*private*.pem`、`pki/private/*`、`credentials/opcua/*` | 防止中间人攻击与工业 IED / OPC UA 身份冒充 |
| **原始 SQLite 数据库文件** | `*.db`、`*.db-wal`、`*.db-shm`、`*.sqlite*` | 含用户哈希、加密配置与未清理历史页碎片 |
| **认证与会话原始表行** | `user.password_hash`、所有 JWT 签名密钥、活跃 WS Ticket 表、会话记录 | 防止离线撞库与会话劫持 |
| **操作系统与网络特权密钥** | `/etc/shadow`、`/etc/NetworkManager/system-connections/*`、`/var/lib/ng-gateway/ap/*`、`/etc/hostapd/*`（含 Wi-Fi PSK/AP 密码） | `User=ng-gateway` 系统层本就无权读，且 `ng-netd` 接口严禁透出 |
| **符号链接与越界路径** | 一切 `symlink`、`..` 路径段、`log_dir` / `runtime_dir` 规范化目录外的路径 | 彻底防御软链注入与目录穿越攻击 |

---

## 4. Support Bundle HTTP API（OpenAPI 3.1）、权限与前端交互设计

### 4.1 REST 端点与 OpenAPI 3.1 契约（Axum 0.8 + `utoipa 6.0`）

全部端点挂载于 `/api/v1/system/support-bundle`，使用 `utoipa_axum::router::OpenApiRouter` 注册，权限统一要求 **`SYSTEM_ADMIN`**（普通只读/操作员角色返回 RFC 9457 `403 Forbidden`）。

#### ① 查询支持包能力与并发状态：`GET /api/v1/system/support-bundle/capabilities`

前端打开导出弹窗前调用，零重 I/O（`< 10 ms`），返回硬件档位约束与可选附带项：

```rust
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SupportBundleCapabilities {
    /// Active hardware profile: "constrained" | "standard" | "high".
    pub hardware_profile: String,
    /// Hard uncompressed size ceiling enforced by this hardware profile (bytes).
    pub max_bundle_bytes: u64,
    /// Default and maximum allowed log collection window in minutes.
    pub default_log_window_minutes: u32,
    pub max_log_window_minutes: u32,
    /// Default and maximum log bytes allowed in one bundle.
    pub default_max_log_bytes: u64,
    pub max_log_bytes: u64,
    /// Whether `ng-netd` read-only status socket is reachable.
    pub ng_netd_available: bool,
    /// Whether another support bundle export is currently in progress.
    pub export_in_progress: bool,
    /// Active or recently retained Wire Tap sessions eligible to attach.
    pub available_wiretap_sessions: Vec<AttachableWireTapSummary>,
}
```

#### ② 生成并流式下载诊断包：`POST /api/v1/system/support-bundle`

```rust
use garde::Validate;

#[derive(Debug, Deserialize, Validate, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateSupportBundleRequest {
    /// Include sanitized logs from the last N minutes (default per profile, range 1..=1440).
    #[garde(range(min = 1, max = 1440))]
    pub log_window_minutes: Option<u32>,
    /// Maximum uncompressed log bytes to include (clamped to profile ceiling).
    #[garde(range(min = 65_536, max = 67_108_864))]
    pub max_log_bytes: Option<u64>,
    /// Whether to include logs at all (default: true).
    #[garde(skip)]
    #[serde(default = "default_true")]
    pub include_logs: bool,
    /// Optional channel IDs to scope driver-split log files (empty = all recent logs).
    #[garde(length(max = 64))]
    #[serde(default)]
    pub channel_ids: Vec<i32>,
    /// Include Prometheus OpenMetrics snapshot (default: true).
    #[garde(skip)]
    #[serde(default = "default_true")]
    pub include_metrics: bool,
    /// Include SQLite PRAGMA/table-count/quick_check diagnostics (default: true; NEVER raw .db).
    #[garde(skip)]
    #[serde(default = "default_true")]
    pub include_sqlite_diagnostics: bool,
    /// Include redacted `ng-netd` status if daemon is reachable (default: true).
    #[garde(skip)]
    #[serde(default = "default_true")]
    pub include_network_status: bool,
    /// Optional Wire Tap session UUIDs to snapshot into `wiretap/` (always credential-redacted).
    #[garde(length(max = 4))]
    #[serde(default)]
    pub wiretap_session_ids: Vec<uuid::Uuid>,
    /// Optional short operator note saved into `manifest.json` (max 512 chars, also redacted).
    #[garde(length(max = 512))]
    pub operator_note: Option<String>,
}
```

#### 响应头与错误契约（RFC 9457）

- **成功响应（`200 OK`）**：
  - `Content-Type: application/zip`
  - `Content-Disposition: attachment; filename="ng-support-<hostname>-<utc>.zip"`
  - `Content-Encoding: identity`（ZIP 内部已 Deflate 压缩，显式禁止 `tower-http` 反向代理或压缩中间件做二次 gzip 浪费 CPU！）
  - `Cache-Control: no-store, no-transform`
  - `X-Content-Type-Options: nosniff`
  - `X-Support-Bundle-Id: <uuid>`（用于服务端日志关联排查）
- **标准 RFC 9457 错误响应（`application/problem+json`）**：
  - `403 Forbidden`：非 `SYSTEM_ADMIN` 角色；
  - `409 Conflict`（带 `Retry-After: 10`）：全局 `Semaphore(1)` 已被另一管理员占用：
    ```json
    {
      "type": "https://ng-gateway.dev/errors/support-bundle-busy",
      "title": "Support bundle export already in progress",
      "status": 409,
      "code": "SUPPORT_BUNDLE_BUSY",
      "detail": "Another administrator started a support bundle export 14 seconds ago. Retry after it completes.",
      "traceId": "0194b7d2-..."
    }
    ```
  - `422 Unprocessable Entity`：请求参数越界或引用的 `wiretap_session_id` 不存在（含 `errors[]` 字段级错误列表）。

### 4.2 前端交互设计蓝图（`ng-gateway-ui`）

在 `apps/web-antd/src/views/maintenance/` 新增 `diagnostics/` 模块（并在顶部运维工具栏提供快捷入口）：
1. **“一键导出诊断支持包”弹窗**：
   - 顶部绿色安全徽章：**“自动三层脱敏保护：不包含主密钥、TLS 私钥、原始数据库文件及任何密码/Token”**；
   - **采集范围勾选区**：核心必选项（系统/配置/拓扑，锁定勾选）+ 可选项（日志、Prometheus 指标、SQLite 元状态、网络状态摘要）；
   - **日志范围控件**：快捷时间窗芯片（`15m` / `30m` / `1h` / `6h` / `24h`）、单通道筛选多选框、最大日志体积上限提示（动态展示当前硬件档位上限）；
   - **附带协议抓包快照**：若 `available_wiretap_sessions` 非空，列出每个活跃/保留期 Wire Tap 会话的通道名、已抓帧数与字节数，支持一键勾选打包进 `wiretap/`；
   - **问题简述输入框**（可选）：供现场工程师填写故障现象（写入 `manifest.json` 供二线研发快速对焦）；
2. **下载交互状态机**：
   - 使用 `fetch` + `AbortController` 接收流式响应（自动携带 JWT `Authorization` 头，绝不把 JWT 塞进 URL Query！），实时展示已接收字节数与“取消导出”按钮（取消即断开 HTTP 连接，触发服务端 1 秒内回收资源与释放互斥锁）；
   - 若服务端返回 `409 Conflict`，界面友好提示“另一位管理员正在生成诊断包，请 10 秒后重试”而非原始报错。

---

# 下半篇：协议原始报文环形抓包（Wire Tap）完整生产架构设计

---

## 5. 热路径零开销架构与全协议栈统一挂接矩阵

### 5.1 关态绝对零开销原理（`~0.3 ns`，0 堆分配，0 锁竞争）

工业网关每秒需处理数万次协议帧收发。Wire Tap 必须遵守一条不可妥协的性能铁律：**当抓包关闭（99.99% 的生产运行时间）时，对正常采集与北向吞吐造成的额外开销必须趋近于零！**

#### 核心数据结构：`WireTapSlot`

```rust
use arc_swap::ArcSwapOption;
use bytes::Bytes;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// Per-channel / per-app / per-plugin lock-free wire tap hook.
///
/// Memory layout puts `enabled` on its own fast-path read word so the disabled path
/// executes a single relaxed atomic load and never touches `ArcSwapOption` or locks.
#[derive(Debug, Default)]
pub struct WireTapSlot {
    /// Hot-path single-instruction gate: false 99.99% of the time.
    enabled: AtomicBool,
    /// Active sink installed only while a capture session targets this slot.
    sink: ArcSwapOption<ActiveTapSink>,
}

impl WireTapSlot {
    /// Single-instruction hot-path check (~0.3 ns on ARM64 / x86-64).
    #[inline(always)]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Hot-path tap entrypoint for raw transport or decoded frame bytes.
    ///
    /// When disabled, this inlines down to a single relaxed load + untaken branch,
    /// performing zero allocations, zero atomic RMWs, and zero lock acquisitions.
    #[inline(always)]
    pub fn tap(&self, direction: TapDirection, meta: &TapEmitMeta<'_>, payload: &[u8]) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        self.tap_slow(direction, meta, payload);
    }

    /// Out-of-line slow path marked `#[cold]` to keep hot I/O loops I-cache clean.
    #[cold]
    #[inline(never)]
    fn tap_slow(&self, direction: TapDirection, meta: &TapEmitMeta<'_>, payload: &[u8]) {
        // Guard against race right after watchdog disables the slot.
        let guard = self.sink.load();
        let Some(sink) = guard.as_ref() else {
            return;
        };
        sink.record(direction, meta, payload);
    }

    /// Atomically attach an active capture sink (Release establishes visibility before enabling).
    pub fn attach(&self, sink: Arc<ActiveTapSink>) {
        self.sink.store(Some(sink));
        self.enabled.store(true, Ordering::Release);
    }

    /// Atomically detach on manual stop or TTL watchdog expiry.
    pub fn detach(&self) {
        self.enabled.store(false, Ordering::Release);
        self.sink.store(None);
    }
}
```

#### 编译器级与微架构开销分析
- **单指令关态检查**：`self.enabled.load(Ordering::Relaxed)` 在 x86-64 编译为 `cmp byte ptr [rdi], 0; je .L_skip`，在 ARM64 编译为 `ldrb w8, [x0]; cbz w8, .L_skip`；
- **I-Cache 友好**：`#[cold] #[inline(never)]` 强制 LLVM 将 `tap_slow` 剥离到冷代码段，避免污染 `poll_read`/`poll_write` 热循环指令缓存，现代 CPU 静态/动态分支预测器预测命中率 `> 99.999%`，单次调用延迟实测约 `0.3–0.5 ns`；
- **为什么用 `AtomicBool` + `ArcSwapOption` 而不是只用 `ArcSwapOption`？**：`ArcSwapOption::load()` 在内部需维护读者槽位（Debt/RefCount 原子操作或屏障）；前置一个 `AtomicBool::load(Ordering::Relaxed)` 让关态彻底避开任何原子 RMW 与缓存行乒乓！

### 5.2 TLS 解密后明文抓包分层设计（关键架构洞察）

核查现网 [`ng-gateway-southward/iec61850/src/stream.rs#L17-L29`](../../../ng-gateway-southward/iec61850/src/stream.rs#L17-L29) 发现：现网为了统计真实物理网卡字节（含 TLS 握手与记录头开销），将 `MeteredStream` 放在 `TlsStream` **之下**（`Box<TlsStream<MeteredStream<TcpStream>>>`）。

若直接把 Wire Tap 耦合进 `MeteredStream`，在启用 TLS 的通道（IEC 61850 MMS-TLS、OPC UA、MQTT-TLS 等）上抓到的将全是无法排查协议问题的 TLS 密文！因此新架构在 `ng-gateway-spi::transport` 中**显式解耦“物理流量计量”与“明文协议抓包”两层装饰器**：

```mermaid
flowchart LR
    Codec["协议编解码器\n(MMS / Modbus / S7 / IEC 104 / MQTT)"]
    Tap["TappedStream&lt;S&gt;\n(ng-gateway-spi::transport)\n明文应用层抓包 · 关态 0.3ns"]
    TLS["tokio_rustls::TlsStream\n(可选 · 仅加密通道存在)"]
    Meter["MeteredStream&lt;TcpStream&gt;\n物理传输字节计量"]
    Net["TcpStream / SerialStream\nOS Socket / RS-485"]

    Codec <--> Tap
    Tap <-->|"TLS 通道"| TLS
    TLS <--> Meter
    Tap -.->|"明文 TCP / 串口通道"| Meter
    Meter <--> Net
```

- **明文 TCP / 串口通道**：`TappedStream<MeteredStream<TcpStream>>` / `TappedStream<MeteredStream<SerialStream>>`；
- **TLS 加密通道**：`TappedStream<TlsStream<MeteredStream<TcpStream>>>`——抓包点位于 TLS 解密之后、协议解码之前，天然捕获完整明文应用层流（并打标 `transport = TransportKind::TlsPlain`），而底层 `MeteredStream` 仍精准计量网卡实际加密字节！

### 5.3 统一挂接点矩阵（覆盖全部 10 南向 + 4 北向 + 外部 gRPC-UDS 插件）

针对不同协议的底层 I/O 模型，明确划分**两类互补挂接点**：
- **L4 字节流/数据报层（`ng-gateway-spi::transport`）**：零驱动侵入，自动覆盖所有基于 `TappedStream` / `TappedUdpSocket` 的标准连接；
- **协议帧边界层（`ProtocolTapHook`）**：对自管理底层栈的协议（如 `async-opcua`、`dnp3`、`rdkafka`、`pulsar`、`rumqttc`）以及需要**在粘包/拆包后输出完整对齐帧 + 人类可读协议摘要（`summary`）**的协议，在编解码器发送/接收完成处调用 `WireTapSlot::tap()`（同一通道若已启用帧级挂接则自动抑制底层字节碎片重复抓包，确保每条工业报文明晰成帧！）。

| 域 | 驱动 / 插件 | 传输形态 | Wire Tap 挂接点 | 帧边界与摘要（`summary`）能力 | 默认 Wireshark 伪端口 / DLT |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **南向内置** | **`modbus`** | TCP / RTU / RTU-over-TCP | TCP：`TappedStream` + `tokio-modbus` ADU 边界；串口与 RTU-over-TCP：`TappedStream` + RTU 帧边界 | 完整 ADU（含 MBAP 或 SlaveID+CRC16）；摘要如 `FC03 unit=1 addr=0 qty=10` | TCP `502` (`mbtcp`) / Serial & `ModbusRtuOverTcp`: `DLT_USER0` (`wrapped`, `ProtocolCode=1`) 或 `DLT_USER2` (`raw`) |
| **南向内置** | **`iec104`** | TCP (明文/TLS) | `ng-proto-iec104` APDU 编解码边界（优先于字节流防粘包） | 完整 APCI+ASDU 帧；摘要如 `I-Frame TypeID=36 COT=3 CA=1` / `TESTFR act` | TCP `2404` (`iec60870_104`，TLS 强制归一化 `19998→2404`) |
| **南向内置** | **`s7`** | TCP (ISO-on-TCP) | `ng-proto-s7` TPKT+COTP+S7 完整帧边界 | 完整 TPKT 帧（含 `03 00 len`）；摘要如 `ReadVar items=4 PDU=480` | TCP `102` (`tpkt` → `cotp` → `s7comm`) |
| **南向内置** | **`mc`** | TCP (1E/3E/4E Binary) | `ng-proto-mc` 帧编解码边界 | 完整 3E/4E 二进制帧；摘要如 `3E BatchRead D100 cnt=20` | TCP `5007` (`melsec` / Lua) |
| **南向内置** | **`ethernet-ip`** | TCP / UDP (CIP) | `TappedStream` + CIP Encapsulation 帧边界 | 完整 EIP 封装帧；摘要如 `SendRRData ReadTag "Motor1.Speed"` | TCP/UDP `44818` (`enip` / `cip`) |
| **南向内置** | **`iec61850`** | TCP/TLS (MMS) + L2 Ethernet (GOOSE) | MMS：`TappedStream<TlsStream<...>>` + TPKT/MMS 帧边界；GOOSE：`EthernetL2TapHook` 直挂 `AF_PACKET` 接收回调（还原 802.1Q VLAN 标签） | MMS 完整 TPKT/OSI/MMS 帧；**GOOSE 原始完整 L2 以太网帧（含 `0x88b8` / VLAN）** | MMS: TCP `102` (`mms`，TLS 强制归一化 `3782→102`)；GOOSE: **`DataLink::ETHERNET (1)`** 原生零配置解析！ |
| **南向内置** | **`opcua`** | TCP (UACP Binary) | `async-opcua` 解密后的明文 `ServiceMessage` 边界（结构化脱敏 `ActivateSession`）；导出 PcapNG 时自动补 24 字节无加密 `MSGF` UACP 封壳 | 明文解码后服务帧；摘要如 `PublishResponse seq=81`（`ActivateSession` 自动脱敏！） | TCP `4840` (`opcua`，含 24B `MSGF` UACP 封壳，0 Malformed) |
| **南向内置** | **`dnp3`** | TCP / UDP / Serial | `dnp3` link-layer logger / transport hook | 完整 LPDU（`0x05 0x64` 起始）；摘要如 `Confirm / Class1 Poll` | TCP/UDP `20000` (`dnp3`) / Serial `DLT_USER0` (`wrapped`) / `DLT_USER2` (`raw`) |
| **南向内置** | **`dlt645`** | Serial RS-485 / TCP 透传 | `ng-proto-dlt645` 完整帧边界（去噪声重同步后） | 完整 `68 ... 16` 帧；摘要如 `2007 Read addr=000000000001 DI=02010100`（写密码帧自动脱敏！） | Serial `DLT_USER0` (`wrapped`) + Lua / `DLT_USER2` (`raw`) |
| **南向内置** | **`cjt188`** | Serial RS-485 / TCP 透传 | `ng-proto-cjt188` 完整帧边界 | 完整 `68 T A0..A6 ... 16` 帧；摘要如 `2018 WaterMeter Read DI=901F` | Serial `DLT_USER0` (`wrapped`) + Lua / `DLT_USER2` (`raw`) |
| **外部插件** | **`GrpcDriverAdapter` / 外部北向插件** | 任意（插件进程内自管理） | 通过 `ng_gateway.plugin.v1` **`PluginControl`** 的 `SetWireTap` / `StreamTapFrames` RPC 下发开关，插件侧同款 `AtomicBool` 旁路采集并批量上送 | 完整透传插件标注的 `protocol`、`transport`、`direction`、`payload`、`summary` | 物理线缆帧按 `transport` 匹配；自定义逻辑帧走 **`DataLink::USER1 (148)`** (`NGLG`) |
| **北向内置** | **`thingsboard` / 通用 MQTT v5** | TCP / TLS (MQTT) | MQTT 编码器/解码器边界（解密后完整 MQTT 控制包） | 完整 MQTT Control Packet；摘要如 `PUBLISH qos=1 topic=v1/gateway/telemetry`（`CONNECT` 密码自动脱敏！） | TCP `1883` (`mqtt`，TLS 强制归一化 `8883→1883`!) |
| **北向内置** | **`kafka`** | TCP / TLS / SASL | `rdkafka` Produce/Consume 回调边界（记录 Topic/Partition/Key/Headers/Payload 业务逻辑帧） | 逻辑消息帧；摘要如 `PRODUCE topic=iot.telemetry part=2 bytes=512`（SASL/认证头全脱敏！） | **`DataLink::USER1 (148)` (`NGLG` 逻辑帧封装，绝不塞伪 TCP `9092`!)** + JSONL |
| **北向内置** | **`pulsar`** | TCP / TLS | `pulsar` Producer/Consumer 逻辑回调边界 | 逻辑消息帧（含 Topic/属性与负载）；`AuthData` 自动脱敏 | **`DataLink::USER1 (148)` (`NGLG` 逻辑帧封装，绝不塞伪 TCP `6650`!)** + JSONL |
| **北向内置** | **`opcua-server`** | TCP (UACP Binary) | Server 解密后明文 `ServiceMessage` 边界；导出 PcapNG 时自动补 24 字节 `MSGF` UACP 封壳 | 完整服务请求与 Publish 通知摘要；`ActivateSession` 自动脱敏 | TCP `4840` (`opcua`，含 24B `MSGF` UACP 封壳) |

### 5.4 外部 gRPC-UDS 插件抓包协议扩展（并入 `PluginControl`，与文档 06 100% 统一）

为了使外部进程隔离的 gRPC-UDS 驱动/插件拥有与内置驱动完全一致的 Wire Tap 体验，且避免插件注册冗余独立 Service，将 `SetWireTap` 与 `StreamTapFrames` **统一合并归入 `ng_gateway.plugin.v1.PluginControl`**（`proto/ng_gateway/plugin/v1/plugin_control.proto`，与文档 06 完全一致），采用**独立旁路流 + 插件侧有界队列丢帧（绝不阻塞数据采集 RPC！）**：

```protobuf
syntax = "proto3";
package ng_gateway.plugin.v1;

// Merged into unified `PluginControl` service (aligned 1:1 with Document 06).
service PluginControl {
  // ... existing lifecycle / health / logging RPCs (Initialize, HealthCheck, SetLogLevel, Shutdown) ...

  // Enable or disable packet tapping for a specific channel/app inside the plugin process.
  // The plugin MUST gate its hot path with an AtomicBool flipped by this RPC.
  rpc SetWireTap(SetWireTapRequest) returns (SetWireTapResponse);

  // Server-streaming side channel opened by the host ONLY while a session is active.
  // Dropping this stream automatically instructs the plugin to stop tapping.
  rpc StreamTapFrames(StreamTapFramesRequest) returns (stream TapFrameBatch);
}

message SetWireTapRequest {
  string session_id = 1;
  // Target channel_id (southward) or app_id (northward).
  int32 target_id = 2;
  bool enabled = 3;
  // Maximum payload bytes per frame copied inside the plugin (prevents UDS bloat).
  uint32 snaplen = 4;
  // Direction filter: 0 = ALL, 1 = TX, 2 = RX.
  uint32 direction_filter = 5;
  // Optional device_id filter (0 = all devices on this target).
  int32 device_id_filter = 6;
  // Max frames per second emitted by the plugin side-channel (0 = default 1000 fps).
  uint32 max_fps = 7;
  // Hard TTL seconds as a fail-safe inside the plugin if the host crashes.
  uint32 ttl_secs = 8;
}

message SetWireTapResponse {
  bool accepted = 1;
  string message = 2;
}

message StreamTapFramesRequest {
  string session_id = 1;
  int32 target_id = 2;
}

// Batched frames (up to 32 frames or 20 ms flush) to amortize gRPC-UDS syscall overhead.
message TapFrameBatch {
  repeated TapFrameProto frames = 1;
  // Frames dropped inside the plugin's bounded side queue due to backpressure.
  uint64 plugin_dropped_frames = 2;
}

message TapFrameProto {
  uint64 plugin_seq = 1;
  int64 timestamp_ns = 2;
  int32 device_id = 3;        // 0 if channel-level
  string protocol = 4;        // e.g. "bacnet_ip", "custom_plc"
  uint32 transport_kind = 5;  // maps to TransportKind enum
  uint32 direction = 6;       // 1 = TX, 2 = RX
  string local_addr = 7;
  string peer_addr = 8;
  uint32 original_len = 9;
  bytes payload = 10;         // already truncated to snaplen
  bool truncated = 11;
  string summary = 12;        // optional concise decode summary
}
```

**外部插件故障隔离铁律**：
- 宿主 `GrpcDriverAdapter` 侧开启独立低优先级 Tokio 任务消费 `StreamTapFrames`；
- 插件侧使用容量固定为 `256` 帧的 `try_send` 有界队列，满则直接递增 `plugin_dropped_frames` 并丢弃，**绝不允许抓包旁路拖慢主业务采集 RPC**；
- 插件内置 `ttl_secs` 本地保险丝：即便宿主异常崩溃未发送 `enabled = false`，插件在 `ttl_secs` 后也会自动关闭内部 `AtomicBool`。

---

## 6. 有界内存环形缓冲（Bounded Ring Buffer）与安全防失控机制

### 6.1 精确字节封顶的环形缓冲实现（`BoundedTapRing`）

传统按“帧数”限制的环形队列极易引发内存估算失控（256 帧 × 64 KiB = 16 MiB，而 256 帧 × 12 B 仅 3 KiB）。本架构以**精确字节容量 `max_bytes`** 作为唯一主上限（辅以单帧 `snaplen` 上限），实现确定性 O(1) 覆写：

```rust
use bytes::Bytes;
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    mem::size_of,
    sync::atomic::{AtomicU64, Ordering},
};

/// Bounded ring buffer holding captured `TapFrame`s with exact byte accounting.
///
/// Only touched on the cold slow path when a capture session is actively enabled.
pub struct BoundedTapRing {
    max_bytes: usize,
    inner: Mutex<RingInner>,
    /// Monotonic sequence assigned to every accepted frame.
    next_seq: AtomicU64,
    /// Total frames captured since session start.
    captured_frames: AtomicU64,
    /// Total raw wire bytes observed (before snaplen truncation).
    observed_bytes: AtomicU64,
    /// Frames evicted because the ring buffer reached `max_bytes`.
    dropped_ring_overwrite: AtomicU64,
    /// Frames dropped by rate limiter or external plugin backpressure.
    dropped_rate_or_backpressure: AtomicU64,
    /// Frames whose sensitive credential segments were redacted.
    redacted_frames: AtomicU64,
}

struct RingInner {
    frames: VecDeque<Arc<TapFrame>>,
    used_bytes: usize,
}

impl BoundedTapRing {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(64 * 1024),
            inner: Mutex::new(RingInner {
                frames: VecDeque::with_capacity(256),
                used_bytes: 0,
            }),
            next_seq: AtomicU64::new(1),
            captured_frames: AtomicU64::new(0),
            observed_bytes: AtomicU64::new(0),
            dropped_ring_overwrite: AtomicU64::new(0),
            dropped_rate_or_backpressure: AtomicU64::new(0),
            redacted_frames: AtomicU64::new(0),
        }
    }

    /// Push a frame into the ring, atomically evicting oldest frames to stay within `max_bytes`.
    pub fn push(&self, mut frame: TapFrame) -> Arc<TapFrame> {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        frame.seq = seq;
        let orig_len = u64::from(frame.frame_len);
        let was_redacted = frame.redacted;
        let cost = frame.estimated_heap_bytes();
        let frame = Arc::new(frame);

        let mut evicted = 0u64;
        {
            let mut guard = self.inner.lock();
            while guard.used_bytes.saturating_add(cost) > self.max_bytes {
                let Some(old) = guard.frames.pop_front() else {
                    break;
                };
                guard.used_bytes = guard.used_bytes.saturating_sub(old.estimated_heap_bytes());
                evicted += 1;
            }
            guard.used_bytes = guard.used_bytes.saturating_add(cost);
            guard.frames.push_back(Arc::clone(&frame));
        }

        self.captured_frames.fetch_add(1, Ordering::Relaxed);
        self.observed_bytes.fetch_add(orig_len, Ordering::Relaxed);
        if evicted > 0 {
            self.dropped_ring_overwrite
                .fetch_add(evicted, Ordering::Relaxed);
        }
        if was_redacted {
            self.redacted_frames.fetch_add(1, Ordering::Relaxed);
        }
        frame
    }

    /// Fast O(N_frames) pointer-only snapshot for export (zero payload byte copy!).
    pub fn snapshot(&self) -> Vec<Arc<TapFrame>> {
        let guard = self.inner.lock();
        guard.frames.iter().cloned().collect()
    }
}
```

**关键性能与并发特性**：
- **导出零深拷贝**：`snapshot()` 仅在微秒级持锁期间克隆 `Arc<TapFrame>` 指针列表，立即释放锁后在锁外序列化为 PcapNG / JSONL，即使正在高频抓包也完全无抖动；
- **严格内存上限**：`estimated_heap_bytes()` 计入 `size_of::<TapFrame>() + payload.len() + summary.as_ref().map_or(0, String::len) + peer_addr.len()`，杜绝高频极小帧（如 8 字节 Modbus 请求）靠结构体头膨胀绕过字节上限！

### 6.2 强制 TTL 自动过期与全生命周期状态机

工业现场最经典的故障是“工程师开完抓包排障后直接下班，抓包常驻运行数周拖累系统”。本设计借鉴现网极为成功的 [`LogOverrideManager`](../../../ng-gateway-common/src/log/control.rs#L145-L245) TTL 租约机制，实施**强制 TTL + 两段式内存回收**：

```mermaid
stateDiagram-v2
    [*] --> Active: POST /api/v1/wire-tap/sessions\n(校验并发上限 & 硬件档位 & 强制 TTL ∈ [10s, 1800s])\nWireTapSlot.attach() -> AtomicBool = true

    Active --> Active: 热路径采帧入 BoundedTapRing\n(超 max_bytes 覆写最旧帧)\nWS 旁路异步推送

    Active --> Retained: ① 到达 expires_at (后台 1s Watchdog 自动触发)\n② 管理员调用 POST .../stop\n③ 目标通道/App 被删除\n==> 立即 WireTapSlot.detach() (AtomicBool = false)

    Retained --> Retained: 停止一切热路径采集 (0 CPU/RAM 增长)\n已抓内存帧保留 120s–300s 窗口\n允许下载 .pcapng/.jsonl 或附带进 Support Bundle

    Retained --> Disposed: ① 保留窗 retain_until 到期 (Watchdog 自动触发)\n② 管理员调用 DELETE .../sessions/{id}\n==> Drop BoundedTapRing 彻底释放内存

    Active --> Disposed: 管理员直接调用 DELETE .../sessions/{id}\n(立即 detach + Drop 释放内存)

    Disposed --> [*]
```

**五大防失控硬护栏**：
1. **无永久开关**：`ttl_secs` 强制夹紧在 `[10, 1800]` 秒（默认 `300` 秒 / 5 分钟），API 拒绝 `0` 或无期限参数；
2. **全局并发会话与总字节双闸门**：创建新会话前在 `WireTapManager` 原子校验：活跃 + 保留中会话数 `< max_sessions`（低配 `2`、中/高配 `4`），且所有会话 `max_bytes` 之和 `<= profile_total_tap_bytes`（低配 `8 MiB`、标准 `32 MiB`、高配 `64 MiB`），避免多个大环形池叠加触发 OOM；
3. **同目标防重复冲突**：同一 `(target_kind, target_id)` 同一时间只允许挂载 **1 个 `Active` 会话**（若需调整过滤条件需先停旧会话），避免同一条通道热路径重复拷贝多份字节；
4. **单会话速率限流器**：针对高频 GOOSE（毫秒级连发）或大吞吐北向通道，支持可选 `max_fps`（默认 `2000 fps`，可配 `10..=10000`）令牌桶，超速帧仅递增 `dropped_rate_or_backpressure` 不做堆分配；
5. **通道/App 销毁联动回收**：当南向通道或北向 App 被停用或删除时，`WireTapManager` 立即将关联的 `Active` 会话转入 `Retained`（保留最后现场帧供排查为何断连/退出），并在保留窗到期后回收。

---

## 7. 帧元数据模型与协议感知凭据自动脱敏

### 7.1 精确 Rust 帧元数据模型（`ng-gateway-spi/src/wire_tap.rs`）

```rust
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::net::SocketAddr;

/// Capture direction relative to ng-gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum TapDirection {
    /// Outbound: gateway -> field device / cloud broker.
    Tx,
    /// Inbound: field device / cloud broker -> gateway.
    Rx,
}

/// Wire protocol family identifier used for credential redaction and Wireshark PcapNG mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolKind {
    ModbusTcp,
    ModbusRtu,
    ModbusRtuOverTcp,
    Iec104,
    S7,
    Mc,
    EthernetIp,
    Iec61850Mms,
    Iec61850Goose,
    OpcUa,
    Dnp3,
    Dlt645,
    Cjt188,
    NorthwardMqtt,
    NorthwardKafka,
    NorthwardPulsar,
    NorthwardOpcUaServer,
    /// External gRPC-UDS plugin custom protocol name.
    External(String),
}

/// Physical or logical transport boundary at which the frame was tapped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransportKind {
    Tcp { local: Option<SocketAddr>, peer: SocketAddr },
    /// Plaintext application stream tapped ABOVE TLS decryption (`TlsStream`).
    TlsPlain { local: Option<SocketAddr>, peer: SocketAddr },
    Udp { local: Option<SocketAddr>, peer: SocketAddr },
    SerialRtu { port: String, baud_rate: u32, framing: String }, // e.g. "8N1"
    /// Raw Layer-2 Ethernet frame (e.g. IEC 61850 GOOSE EtherType 0x88b8).
    EthernetL2 { interface: String },
    NorthwardMqtt { broker: String, tls: bool },
    NorthwardKafka { topic: String, partition: Option<i32> },
    NorthwardPulsar { topic: String },
    ExternalUds { plugin_id: i32 },
}

/// Immutable captured wire frame stored inside `BoundedTapRing`.
#[derive(Debug, Clone)]
pub struct TapFrame {
    /// Session-scoped monotonic frame sequence starting from 1.
    pub seq: u64,
    /// Capture timestamp in UNIX epoch nanoseconds (nanosecond PcapNG `if_tsresol=9`).
    pub timestamp_ns: i64,
    /// Owning channel ID (southward) or app ID (northward).
    pub target_id: i32,
    /// Target domain: SouthwardChannel or NorthwardApp.
    pub target_kind: TapTargetKind,
    /// Optional resolved sub-device ID when known at protocol codec boundary.
    pub device_id: Option<i32>,
    /// Connection incarnation ID used by PcapNG synthetic TCP seq/ack tracker.
    pub connection_id: u64,
    /// Wire protocol classification.
    pub protocol: ProtocolKind,
    /// Underlying transport metadata.
    pub transport: TransportKind,
    /// TX (outbound) or RX (inbound).
    pub direction: TapDirection,
    /// Human-readable peer endpoint (e.g. "192.168.10.21:502" or "/dev/ttyUSB0").
    pub peer_addr: String,
    /// Original wire frame length in bytes BEFORE `snaplen` truncation.
    pub frame_len: u32,
    /// Captured (and possibly credential-redacted / snaplen-truncated) payload bytes.
    pub payload: Bytes,
    /// Optional concise one-line human decode summary (e.g. "FC03 addr=40001 qty=10").
    pub summary: Option<String>,
    /// True if `payload.len() < frame_len` due to `snaplen`.
    pub truncated: bool,
    /// True if `CredentialFrameRedactor` scrubbed sensitive bytes in `payload`.
    pub redacted: bool,
    /// Compact list of scrubbed field names (e.g. ["mqtt.password"]).
    pub redacted_fields: SmallVec<[&'static str; 2]>,
}
```

### 7.2 协议感知二进制凭据自动脱敏引擎（`CredentialFrameRedactor`）

普通文本脱敏无法处理二进制协议中的认证报文（例如 MQTT `CONNECT`、OPC UA `ActivateSession`、Kafka SASL、DL/T 645 写密码）。若在抓包开启期间恰好发生断线重连，北向 MQTT 密码或 PLC/电表密码就会以原始十六进制裸奔落入抓包文件！

因此本架构在帧进入 `BoundedTapRing` **之前**（即内存中都不留存明文密码！），默认开启 **`redact_credentials: true`** 执行**长度保持型（Length-Preserving）协议感知原地脱敏**——核心工程巧思在于：**只覆写敏感字段的载荷字节为等长 `0x2A`（ASCII `*`），完整保留协议定界符、长度前缀与结构头**，这样 **Wireshark 仍能 100% 正常解码该控制包而不报 `Malformed Packet`！**

| 目标协议 | 识别特征（精准定位控制帧） | 脱敏处理算法（保持结构合法） | 标记字段 |
| :--- | :--- | :--- | :--- |
| **MQTT v3.1.1 / v5** | 首字节高 4 位 `byte[0] >> 4 == 1`（`CONNECT` 包）且 `direction == Tx` | ① 解码 Remaining Length (varint 1–4 B)；<br>② 跳过 Protocol Name + Level，读取 `Connect Flags`（bit 7 = User, bit 6 = Pass, bit 2 = Will）；<br>③ 若 v5 (`level == 5`)，遍历 Properties，遇到 `0x16` (`Authentication Data`) 长度前缀字节段，原地以 `0x2A` 等长覆写；<br>④ 依次跳过 ClientId、Will Properties/Topic/Payload、UserName（保留用户名辅助排障），定位 `Password` `[len:u16][bytes]` 段，**将 `bytes` 原地覆写为等长 `0x2A`**；若解析因 `snaplen` 截断不完整，保守抹除 `Connect Flags` 之后的全部剩余载荷！ | `["mqtt.password"]` / `["mqtt.auth_data"]` |
| **OPC UA Binary (UACP)** | UACP `MSG` 帧解码出 `ActivateSessionRequest`（NodeId `i=467`）或 `CreateSessionResponse` 认证段 | 定位 `UserIdentityToken` ExtensionObject：<br>① 若为 `UserNameIdentityToken`（`i=324`），保留 `userName`，将 `password` ByteString 原地等长覆写 `0x2A`；<br>② 若为 `IssuedIdentityToken`（`i=938`），将 `tokenData` 原地等长覆写 `0x2A`；<br>③ 若载荷被加密或 `snaplen` 截断无法精确定位，整段抹除 `UserIdentityToken` 字节区 | `["opcua.user_password"]` / `["opcua.issued_token"]` |
| **Kafka** | `SaslAuthenticate`（API Key `36`）或逻辑抓包中含 `sasl.*` / `auth` Header | 对 `SaslAuthenticate` 整个 `auth_bytes` 字节段等长覆写 `0x2A`；对消息 Header 中命中防线 ② 键名的 value 全量脱敏 | `["kafka.sasl_auth"]` |
| **Pulsar** | `CommandConnect` / `CommandAuthResponse` 帧的 `auth_data` 字段 | Protobuf 字段级抹除 `auth_data` 字节段为等长 `0x2A` | `["pulsar.auth_data"]` |
| **DL/T 645 (1997 / 2007)** | 写数据/写密码/清零控制码（2007: `0x14`/`0x18`/`0x19`/`0x1A`/`0x1B`；1997: `0x04`/`0x0F`）且 `direction == Tx` | 定位数据域中 4 字节密码段 `PA+P0+P1+P2`（含 `+0x33` 偏置），替换为固定占位字节 `[0x33, 0x33, 0x33, 0x33]`（解码后为 `00000000`），并重算帧尾单字节 `CS` 校验和，使 Wireshark/Lua 校验依然合法！ | `["dlt645.password"]` |
| **HTTP / REST / 外部自定义文本协议** | 载荷为可打印 ASCII 且命中 `Authorization:` / `Cookie:` / `Bearer ` / `password` | 调用防线 ③ 的无分配子串定位，将敏感值原地覆写为等长 `*` | `["generic.credential"]` |

**显式关闭脱敏的安全护栏**：
- 仅当排查“到底密码编码有没有发错”的极端现场需求时，允许 `SYSTEM_ADMIN` 在创建独立 Wire Tap 会话时显式传入 `redact_credentials: false` + `acknowledge_unredacted_risk: true`（双字段二次确认）；
- 此类会话**绝对禁止**被附带进 Support Bundle（Support Bundle 强制过滤或二次脱敏）；
- 其导出的 `.pcapng` 的 SHB Comment 与 `.jsonl` 首行元数据强制打上 `SECURITY_WARNING=UNREDACTED_CREDENTIALS` 显眼水印，前端实时界面顶部常驻红色警示横幅。

---

## 8. 多格式导出：标准 PcapNG（Wireshark 原生开箱分析！）+ JSONL + WebSocket 实时流

### 8.1 基于 `pcap-file 3.0` 的标准 PcapNG 导出引擎

选用 Rust 生态成熟的 **`pcap-file = "3.0"`**，直接利用 PcapNG 规范（IETF `draft-tuexen-opsawg-pcapng`）三大杀手级特性，让导出的 `.pcapng` 文件用 Wireshark 打开即具备**媲美硬件探针的原生协议树解码体验**：

1. **单文件多接口描述块（Multi-IDB）**：每个导出会话在文件头写出 1 个 `SectionHeaderBlock`（SHB），随后按实际出现的 `(transport_class, interface_descriptor)` 写出 1..N 个 `InterfaceDescriptionBlock`（IDB）：
   - 设置 `InterfaceDescriptionOption::IfTsResol(9)`（$10^{-9}$ 纳秒时间戳精度，与 `TapFrame.timestamp_ns` 零精度损失对齐）；
   - 设置 `InterfaceDescriptionOption::IfName`（如 `ch3-modbus-tcp`、`ttyUSB0`、`eth0-goose`）与 `InterfaceDescriptionOption::IfDescr`（串口接口完整写入波特率与帧格式，如 `"RS-485 /dev/ttyUSB0 9600-8N1 Modbus RTU"`）。
2. **原生方向标志（`EnhancedPacketOption::Flags`）**：
   - 依 PcapNG 规范 `epb_flags` 低 2 bit 编码方向：`0b01` = **Inbound（`Rx`）**、`0b10` = **Outbound（`Tx`）**；
   - Wireshark 自动映射为内置字段 `frame.p2p_dir`，工程师可直接用标准显示过滤器 `frame.p2p_dir == 0` (Sent/Tx) / `frame.p2p_dir == 1` (Recv/Rx) 一键过滤方向！
3. **原生结构化帧注释（`EnhancedPacketOption::Comment`）**：
   - 为每一个 `EnhancedPacketBlock` 写入结构化 KV 注释（Wireshark 直接展示在 Packet Details 顶部的 `Packet comments` 并支持 `pkt_comment contains "device=12"` 搜索！）：
     ```text
     channel=3 device=12 proto=modbus_tcp dir=TX seq=1042 orig_port=15020 truncated=false redacted=false summary="FC03 unit=1 addr=40001 qty=10"
     ```

#### 四大传输形态的精确 PcapNG 封装方案（彻底清除 Wireshark `Malformed Packet` 炸弹！）

```mermaid
flowchart TB
    Frame["TapFrame (from BoundedTapRing)"] --> Dispatch{"TransportKind & ProtocolKind 分流"}

    Dispatch -->|"EthernetL2\n(IEC 61850 GOOSE)"| L2["IDB: DataLink::ETHERNET (1)\n原样写入完整 Ethernet II 帧\n(含还原后的 802.1Q VLAN & 0x88b8)"]
    L2 --> WS1["Wireshark 零配置\n原生全字段解码 GOOSE APDU!"]

    Dispatch -->|"Tcp / TlsPlain / Udp / NorthwardMqtt\n(非 RTU-over-TCP; OPC UA 自动补 24B MSGF 壳)"| L4["IDB: DataLink::ETHERNET (1)\n合成伪 Ethernet + IPv4/IPv6 + TCP/UDP 头\n• TlsPlain 强制归一化明文端口 (8883→1883, 3782→102, 19998→2404)\n• Comment 强制写 orig_port=<N> tls_decrypted=true\n• 按 frame.original_len 推 seq + Gap 检测 + 完整 TCP/UDP 伪头校验和!"]
    L4 --> WS2["Wireshark 零配置自动命中\nmbtcp / iec60870_104 / s7comm /\nopcua / enip / dnp3 / mqtt / mms!"]

    Dispatch -->|"SerialRtu & ModbusRtuOverTcp\n(Modbus RTU / DL/T 645 / CJ/T 188 / DNP3 Serial)"| Ser["serial_mode=wrapped -> DataLink::USER0 (147) + 16B NGWT 头\nserial_mode=raw -> DataLink::USER2 (149) 纯裸帧 (与 USER0 物理分离!)"]
    Ser --> WS3["wrapped 配 ng_gateway_serial.lua 自动分派;\nraw 在 DLT_USER2 直连 mbrtu 永不冲突!"]

    Dispatch -->|"NorthwardKafka / NorthwardPulsar\n/ ExternalUds (业务逻辑帧)"| Logi["IDB: DataLink::USER1 (148)\n封装 NG_LOGICAL_HDR (Magic='NGLG' + proto + topic + headers + payload)\n绝不塞伪 TCP 9092/6650 炸 tshark!"]
    Logi --> WS4["tshark -Y '_ws.malformed' == 0\n配套 Lua 清晰展示 Topic/Key/JSON!"]
```

#### ① 真实二层帧（IEC 61850 GOOSE）
- `IDB.linktype = DataLink::ETHERNET`（DLT `1`）；
- `EPB.data = frame.payload`（原样输出抓到的完整 Ethernet II 帧，含目的组播 MAC `01:0c:cd:01:xx:xx`、经 `AF_PACKET` `PACKET_AUXDATA` 还原的 `0x8100` VLAN Tag、EtherType `0x88b8` 与 GOOSE APDU）；
- `EPB.original_len = frame.frame_len`（准确反映被 `snaplen` 截断前的原始线长）。

#### ② TCP / TLS 解密后明文 / UDP 物理协议报文（防 `Malformed` 伪 L2/L3/L4 合成器）

**为什么一定要合成伪 Ethernet + IP + TCP/UDP 头，而不是直接塞进 `DLT_USER0`？**
因为 Wireshark 全部成熟的工业协议内置 Dissector（`mbtcp`、`iec60870_104`、`tpkt`/`cotp`/`s7comm`/`mms`、`opcua`、`enip`/`cip`、`dnp3`、`mqtt`）都是注册在 `tcp.port` / `udp.port` 表下的！只要合成合法的 Ethernet + IPv4/IPv6 + TCP/UDP 头并填好标准端口，现场工程师双击 `.pcapng` **无需安装任何插件即可 100% 看到完整工业协议字段解析树**！

**四大红队避坑铁律（彻底根除 `Malformed Packet`）**：
1. **`TlsPlain` 强制归一化至明文标准端口（不可关闭！）**：
   - 对 `TransportKind::TlsPlain` 及 `TransportKind::NorthwardMqtt { tls: true, .. }`，**无论 `?normalize_ports` 传 `true` 还是 `false`，均强制归一化映射到明文标准端口**（`8883 → 1883`、`3782 → 102`、`19998 → 2404`、`Dnp3 → 20000`），彻底杜绝把已解密明文塞进 TLS 端口导致 Wireshark TLS Dissector 满屏报错；
   - `normalize_ports` 开关仅控制非 TLS 的非标明文端口（如 Modbus TCP `1502 → 502`），且 **`EnhancedPacketOption::Comment` 始终强制写入 `orig_port=<N>`（TLS 解密帧同时写入 `tls_decrypted=true`）**！
2. **物理线缆帧 vs 逻辑消息严格分流 + `ModbusRtuOverTcp` 独立映射**：
   - `NorthwardKafka` / `NorthwardPulsar`（挂在客户端逻辑回调而非原始 TCP Wire Protocol）与 `ExternalUds` 自定义逻辑协议，**绝对禁止塞入伪 TCP `9092`/`6650`**，统一走独立 IDB **`DataLink::USER1 (148)`** + `NG_LOGICAL_HDR`（Magic `"NGLG"` + version + protocol + direction + topic + payload）；
   - **`ModbusRtuOverTcp`** 不含 MBAP 头（若是伪 TCP `502` 必被 `mbtcp` 解成 Malformed！），显式归入串口/RTU 封装 **`DataLink::USER0 (147)`**（`ProtocolCode = 1` Modbus RTU，或 `raw` 模式 `USER2 (149)`），并在 Comment 中注明 `peer=<ip:port> transport=rtu_over_tcp`。
3. **抗截断/抗丢帧的 `SyntheticTcpTracker` + 完整 TCP/UDP 伪头部校验和**：
   - **按真实未截断线长推进 `seq`**：每发一帧按 **`frame.frame_len`（即 `original_len`，截断前原始字节数）** 推进 `c2s_seq`/`s2c_seq`，绝不按截断后的 `payload.len()` 推进！单分段截断时 **`EPB.original_len = eth_ip_tcp_hdr_len + frame.frame_len`**，让 Wireshark 原生识别截断边界而绝不把下一帧帧头错拼到上一残缺帧尾；
   - **丢帧 Gap 检测与防雪崩**：追踪每条流的 `last_frame_seq` 与 `last_was_truncated`——一旦检测到 `frame.seq != last_frame_seq + 1`（环形覆写或背压丢帧）或前帧发生 `snaplen` 截断，在 Comment 显式记录 `gap_detected=true missing_frames=<N>`，并为新帧推进虚拟 `seq` 留出真实 Gap（必要时发射伪 `RST` 并切换临时源端口开启新流），杜绝单次截断污染整条流；
   - **完整校验和**：同时计算 **RFC 791 IPv4 Header Checksum** 与 **RFC 793 / RFC 8200 TCP/UDP Pseudo-Header Checksum**（兼容 Wireshark 开启 checksum validation 与 IPv6 UDP）。
4. **OPC UA 解密消息体自动补 24 字节无加密 `MSGF` UACP 封壳**：
   - OPC UA 抓包位于 `async-opcua` 解密后的明文 `ServiceMessage` 边界（便于零误伤结构化脱敏 `ActivateSessionRequest` 密码）；导出 PcapNG 时，由 `PcapNgExporter` 自动在其前包裹标准 **24 字节未加密 UACP `MSGF` 头**（`b"MSGF"` [4B] + `message_size: u32 LE` [4B] + `secure_channel_id: u32 LE` [4B] + `security_token_id = 0u32` [4B] + `sequence_number: u32 LE` [4B] + `request_id: u32 LE` [4B]），使 Wireshark 内置 `opcua` Dissector 零配置 100% 合法解码且 0 `Malformed`！

| `ProtocolKind` | 封装链路与 L4 协议 | 归一化标准端口 / DLT | Wireshark 自动命中 Dissector |
| :--- | :---: | :---: | :--- |
| `ModbusTcp` | Ethernet + TCP | `502` | `mbtcp` / `modbus` |
| `ModbusRtu` / `ModbusRtuOverTcp` | `USER0 (147)` (`wrapped`) / `USER2 (149)` (`raw`) | `ProtocolCode = 1` | `ng_gateway_serial.lua` → `mbrtu`（Comment 含 `transport=rtu_over_tcp`） |
| `Iec104` | Ethernet + TCP | `2404`（TLS `19998→2404` 强制） | `iec60870_104` |
| `S7` | Ethernet + TCP | `102` | `tpkt` → `cotp` → `s7comm` |
| `Iec61850Mms` | Ethernet + TCP | `102`（TLS `3782→102` 强制） | `tpkt` → `cotp` → `pres` → `mms` |
| `OpcUa` / `NorthwardOpcUaServer` | Ethernet + TCP（自动补 24B `MSGF` UACP 封壳） | `4840` | `opcua` |
| `EthernetIp` | Ethernet + TCP / UDP | `44818` | `enip` / `cip` |
| `Mc` | Ethernet + TCP | `5007` | `melsec` (兼容社区 SLMP/MC Lua) |
| `Dnp3` | Ethernet + TCP / UDP | `20000`（TLS 强制） | `dnp3` |
| `NorthwardMqtt` | Ethernet + TCP | `1883`（TLS `8883→1883` 强制！） | `mqtt` |
| `NorthwardKafka` / `NorthwardPulsar` / `ExternalUds` | **`DataLink::USER1 (148)`** (`NG_LOGICAL_HDR`) | Magic `"NGLG"`（不塞伪 TCP！） | `ng_gateway_logical.lua`（0 Malformed） |

3. **超大负载安全分片**：单帧载荷超过 `65,495` 字节（IPv4 16 位 Total Length 上限 `65,535 - 20 - 20`）时，自动按 `1460` 字节 MSS 拆分为多个连续 TCP 分段写入，确保 IPv4/TCP 头合法不溢出；伪 MAC 网关固定 `02:4e:47:00:00:01`，对端由 `peer_addr` 哈希生成 `02:4e:47:xx:xx:xx`（均为本地管理单播 MAC）。

#### 核心 Rust PcapNG 写出代码示例（基于 `pcap-file 3.0.0` 真实可编译 API）

```rust
use pcap_file::{
    pcapng::{
        blocks::{
            enhanced_packet::{EnhancedPacketBlock, EnhancedPacketOption},
            interface_description::{InterfaceDescriptionBlock, InterfaceDescriptionOption},
            section_header::{SectionHeaderBlock, SectionHeaderOption},
        },
        PcapNgBlock, PcapNgWriter,
    },
    DataLink,
};
use std::{borrow::Cow, io::Write, time::Duration};

/// EPB Flags bitmask per PcapNG spec: bits 0..=1 encode packet direction.
const EPB_FLAG_INBOUND: u32 = 0x0000_0001;  // RX (field/cloud -> gateway)
const EPB_FLAG_OUTBOUND: u32 = 0x0000_0002; // TX (gateway -> field/cloud)

/// Write a complete Wire Tap snapshot into any `std::io::Write` sink (e.g. sync bridge to duplex).
///
/// NOTE: `pcap-file 3.0.0`'s `PcapNgWriter::write_block` accepts `&Block<'_>`, NOT `&EnhancedPacketBlock`.
/// Use `writer.write_pcapng_block(epb)` (consumes concrete `PcapNgBlock`) or `&epb.into_block()`.
pub fn write_pcapng<W: Write>(
    sink: W,
    meta: &TapSessionExportMeta,
    frames: &[Arc<TapFrame>],
    normalize_ports: bool,
    serial_mode: SerialPcapMode,
) -> Result<(), PcapExportError> {
    let shb = SectionHeaderBlock {
        options: vec![
            SectionHeaderOption::UserApplication(Cow::Owned(format!(
                "ng-gateway/{} wire-tap",
                env!("CARGO_PKG_VERSION")
            ))),
            SectionHeaderOption::Comment(Cow::Owned(format!(
                "session={} target={}:{} dropped_ring={} redacted_frames={} credential_redaction={}",
                meta.session_id,
                meta.target_kind,
                meta.target_id,
                meta.dropped_ring_overwrite,
                meta.redacted_frames,
                if meta.redact_credentials { "ON" } else { "SECURITY_WARNING=UNREDACTED_CREDENTIALS" }
            ))),
        ],
        ..SectionHeaderBlock::default()
    };

    let mut writer = PcapNgWriter::with_section_header(sink, shb)?;
    let mut interface_map = InterfaceRegistry::new();
    let mut tcp_flows = SyntheticTcpTracker::default();
    let mut scratch = Vec::with_capacity(2048);
    let mut uacp_buf = Vec::with_capacity(2048);

    for frame in frames {
        let iface_id = interface_map.ensure_idb(&mut writer, frame, serial_mode)?;
        let direction_flag = match frame.direction {
            TapDirection::Rx => EPB_FLAG_INBOUND,
            TapDirection::Tx => EPB_FLAG_OUTBOUND,
        };
        let (orig_port, is_tls_decrypted) = extract_port_and_tls_meta(&frame.transport);
        let gap_info = tcp_flows.observe_frame_seq(frame.connection_id, frame.seq);
        let comment = format!(
            "channel={} device={} proto={:?} dir={:?} seq={} orig_port={} tls_decrypted={} truncated={} redacted={} gap_detected={} missing_frames={} summary=\"{}\"",
            frame.target_id,
            frame.device_id.map_or_else(|| "-".to_string(), |d| d.to_string()),
            frame.protocol,
            frame.direction,
            frame.seq,
            orig_port,
            is_tls_decrypted,
            frame.truncated,
            frame.redacted,
            gap_info.missing_frames > 0,
            gap_info.missing_frames,
            frame.summary.as_deref().unwrap_or("")
        );

        let ts = Duration::from_nanos(u64::try_from(frame.timestamp_ns).unwrap_or(0));

        match (&frame.transport, &frame.protocol) {
            (TransportKind::EthernetL2 { .. }, _) => {
                // Real Layer-2 frame (IEC 61850 GOOSE with restored 802.1Q VLAN tag).
                let epb = EnhancedPacketBlock {
                    interface_id: iface_id,
                    timestamp: ts,
                    original_len: frame.frame_len,
                    data: Cow::Borrowed(frame.payload.as_ref()),
                    options: vec![
                        EnhancedPacketOption::Flags(direction_flag),
                        EnhancedPacketOption::Comment(Cow::Owned(comment)),
                    ],
                };
                writer.write_pcapng_block(epb)?;
            }
            (TransportKind::SerialRtu { .. }, _) | (_, ProtocolKind::ModbusRtuOverTcp) => {
                // Serial / RTU-over-TCP:
                // - `wrapped` -> DataLink::USER0 (147) with 16-byte NG_SERIAL_HDR ("NGWT")
                // - `raw`     -> DataLink::USER2 (149) bare frame (never collides with USER0 Lua!)
                scratch.clear();
                let hdr_len = match serial_mode {
                    SerialPcapMode::Wrapped => {
                        encode_ng_serial_header(&mut scratch, frame);
                        16u32
                    }
                    SerialPcapMode::Raw => 0u32,
                };
                scratch.extend_from_slice(&frame.payload);
                let epb = EnhancedPacketBlock {
                    interface_id: iface_id,
                    timestamp: ts,
                    original_len: hdr_len.saturating_add(frame.frame_len),
                    data: Cow::Borrowed(&scratch),
                    options: vec![
                        EnhancedPacketOption::Flags(direction_flag),
                        EnhancedPacketOption::Comment(Cow::Owned(comment)),
                    ],
                };
                writer.write_pcapng_block(epb)?;
            }
            (
                TransportKind::NorthwardKafka { .. }
                | TransportKind::NorthwardPulsar { .. }
                | TransportKind::ExternalUds { .. },
                _,
            ) => {
                // Logical message callbacks -> DataLink::USER1 (148) with NG_LOGICAL_HDR ("NGLG").
                // NEVER wrap business JSON into synthetic TCP 9092/6650!
                scratch.clear();
                let hdr_len = encode_ng_logical_header(&mut scratch, frame);
                scratch.extend_from_slice(&frame.payload);
                let epb = EnhancedPacketBlock {
                    interface_id: iface_id,
                    timestamp: ts,
                    original_len: hdr_len.saturating_add(frame.frame_len),
                    data: Cow::Borrowed(&scratch),
                    options: vec![
                        EnhancedPacketOption::Flags(direction_flag),
                        EnhancedPacketOption::Comment(Cow::Owned(comment)),
                    ],
                };
                writer.write_pcapng_block(epb)?;
            }
            _ => {
                // TlsPlain & NorthwardMqtt(tls=true) ALWAYS force plaintext standard port normalization!
                let effective_normalize = normalize_ports || is_tls_decrypted;
                // OPC UA decrypted ServiceMessage automatically receives a 24-byte unencrypted MSGF UACP header.
                let (wire_payload, logical_orig_len) =
                    if matches!(frame.protocol, ProtocolKind::OpcUa | ProtocolKind::NorthwardOpcUaServer) {
                        uacp_buf.clear();
                        encode_opcua_msgf_uacp_envelope(
                            &mut uacp_buf,
                            frame.connection_id,
                            frame.seq,
                            frame.frame_len,
                            &frame.payload,
                        );
                        (uacp_buf.as_slice(), 24u32.saturating_add(frame.frame_len))
                    } else {
                        (frame.payload.as_ref(), frame.frame_len)
                    };

                // SyntheticTcpTracker advances seq by `logical_orig_len` (true untruncated wire length),
                // injects a seq gap on dropped/truncated frames, and computes IPv4 + TCP/UDP pseudo-header checksums.
                for seg in tcp_flows.build_eth_segments(
                    frame,
                    wire_payload,
                    logical_orig_len,
                    effective_normalize,
                    gap_info.missing_frames > 0,
                    &mut scratch,
                ) {
                    let epb = EnhancedPacketBlock {
                        interface_id: iface_id,
                        timestamp: ts,
                        original_len: seg.wire_original_len,
                        data: Cow::Borrowed(seg.bytes),
                        options: vec![
                            EnhancedPacketOption::Flags(direction_flag),
                            EnhancedPacketOption::Comment(Cow::Owned(comment.clone())),
                        ],
                    };
                    writer.write_pcapng_block(epb)?;
                }
            }
        }
    }
    Ok(())
}
```

> **接口描述块（IDB）时间戳精度与 DLT 分离声明**：在 `interface_map.ensure_idb` 中为每个新接口写入 `InterfaceDescriptionOption::IfTsResol(9)`（对应 `10^-9 s` 即纳秒），与 `Duration::from_nanos(timestamp_ns)` 精确对应；严格隔离三组自定义 DLT：**`DataLink::USER0 (147)` = `serial_mode=wrapped`（`NGWT` 串口/RTU-over-TCP）**、**`DataLink::USER1 (148)` = `NGLG` 逻辑消息（Kafka/Pulsar/ExternalUds）**、**`DataLink::USER2 (149)` = `serial_mode=raw`（纯裸串口帧）**，三者互不冲突！

#### ③ 串口帧（`DLT_USER0` vs `DLT_USER2`）与开箱即用配套 Wireshark Lua Dissector

对于串口协议（Modbus RTU、Modbus RTU-over-TCP、DL/T 645、CJ/T 188、DNP3 Serial），提供两种完全分离的 DLT 封装模式（默认 `wrapped`，兼容多协议混抓）：
- **模式 A（默认 `serial_mode=wrapped`）**：独占 **`DataLink::USER0 (147)`** + 固定 16 字节大端二进制封装头 `NG_SERIAL_HDR`：
  ```text
  Bytes 0..4   : Magic = "NGWT" (0x4E 0x47 0x57 0x54)
  Byte  4      : Version = 0x01
  Byte  5      : ProtocolCode (1=ModbusRTU/RTU-over-TCP, 2=DLT645, 3=CJT188, 4=DNP3_Serial, 255=Raw)
  Byte  6      : Direction (1=TX, 2=RX)
  Byte  7      : Flags (bit0=truncated, bit1=redacted)
  Bytes 8..12  : ChannelId (u32 BE)
  Bytes 12..16 : DeviceId (u32 BE, 0 if none)
  Bytes 16..   : Raw Serial Frame Payload
  ```
- **模式 B（纯裸帧 `serial_mode=raw`，仅单协议 Modbus RTU 会话适用）**：独立使用 **`DataLink::USER2 (149)`**（无头部前缀，与 `USER0` 完全隔离！），用户只需在 Wireshark `Edit → Preferences → Protocols → DLT_USER` 将 `DLT=149` 直接指向内置 `mbrtu`，即使已安装 `ng_gateway_serial.lua` 也绝不互相覆盖！

网关提供 `GET /api/v1/wire-tap/dissector/lua` 一键下载官方配套 `ng_gateway_serial.lua`（直接放入 Wireshark `plugins/` 目录或以 `wireshark -X lua_script:ng_gateway_serial.lua capture.pcapng` 启动）：

```lua
-- ng_gateway_serial.lua : Official Wireshark Dissector for ng-gateway Serial Wire Tap (DLT_USER0 / 147)
local ng_ser = Proto("ng_gateway_serial", "NG-Gateway Serial Wire Tap")

local f_proto   = ProtoField.uint8("ng_ser.proto", "Protocol", base.DEC, {
    [1] = "Modbus RTU", [2] = "DL/T 645", [3] = "CJ/T 188", [4] = "DNP3 Serial", [255] = "Raw"
})
local f_dir     = ProtoField.uint8("ng_ser.dir", "Direction", base.DEC, { [1] = "TX", [2] = "RX" })
local f_flags   = ProtoField.uint8("ng_ser.flags", "Flags", base.HEX)
local f_chan    = ProtoField.uint32("ng_ser.channel_id", "Channel ID", base.DEC)
local f_dev     = ProtoField.uint32("ng_ser.device_id", "Device ID", base.DEC)
local f_dlt_addr = ProtoField.bytes("ng_ser.dlt645.addr", "DL/T 645 Meter Address (BCD)")
local f_dlt_ctrl = ProtoField.uint8("ng_ser.dlt645.ctrl", "DL/T 645 Control Code", base.HEX)
ng_ser.fields = { f_proto, f_dir, f_flags, f_chan, f_dev, f_dlt_addr, f_dlt_ctrl }

local mbrtu_dissector = Dissector.get("mbrtu")
local dnp3_dissector  = Dissector.get("dnp3")
local data_dissector  = Dissector.get("data")

function ng_ser.dissector(buf, pinfo, tree)
    if buf:len() < 16 or buf(0, 4):string() ~= "NGWT" then
        pinfo.cols.protocol = "NG-SERIAL-RAW"
        pinfo.cols.info:set("Non-NGWT frame on USER0 (export raw serial with serial_mode=raw -> USER2/149)")
        if data_dissector then data_dissector:call(buf, pinfo, tree) end
        return
    end
    local proto_id = buf(5, 1):uint()
    local dir_id   = buf(6, 1):uint()
    local subtree  = tree:add(ng_ser, buf(0, 16), "NG-Gateway Serial Tap Header")
    subtree:add(f_proto, buf(5, 1))
    subtree:add(f_dir,   buf(6, 1))
    subtree:add(f_flags, buf(7, 1))
    subtree:add(f_chan,  buf(8, 4))
    subtree:add(f_dev,   buf(12, 4))

    local payload = buf(16):tvb()
    local dir_tag = (dir_id == 1) and "[TX] " or "[RX] "

    if proto_id == 1 and mbrtu_dissector then
        mbrtu_dissector:call(payload, pinfo, tree)
        pinfo.cols.info:prepend(dir_tag)
    elseif proto_id == 4 and dnp3_dissector then
        dnp3_dissector:call(payload, pinfo, tree)
        pinfo.cols.info:prepend(dir_tag)
    elseif proto_id == 2 and payload:len() >= 12 and payload(0, 1):uint() == 0x68 then
        pinfo.cols.protocol = "DLT645"
        local dt = tree:add(ng_ser, payload(), "DL/T 645 Frame")
        dt:add(f_dlt_addr, payload(1, 6))
        dt:add(f_dlt_ctrl, payload(8, 1))
        pinfo.cols.info:set(dir_tag .. string.format("DL/T 645 Ctrl=0x%02X Len=%d", payload(8, 1):uint(), payload(9, 1):uint()))
    elseif proto_id == 3 and payload:len() >= 13 and payload(0, 1):uint() == 0x68 then
        pinfo.cols.protocol = "CJT188"
        pinfo.cols.info:set(dir_tag .. string.format("CJ/T 188 Type=0x%02X Ctrl=0x%02X", payload(1, 1):uint(), payload(9, 1):uint()))
    else
        pinfo.cols.protocol = "NG-SERIAL"
        pinfo.cols.info:set(dir_tag .. string.format("Raw %d bytes", payload:len()))
    end
end

DissectorTable.get("wtap_encap"):add(wtap.USER0, ng_ser)
```

### 8.2 开箱即用的 JSONL 导出格式（无 Wireshark 环境排障）

当现场平板/手机没有安装 Wireshark 时，工程师可直接导出 `.jsonl`（每行 1 个独立 JSON，可直接用文本编辑器、`jq` 或前端导入查看）：
```json
{"type":"header","schema_version":1,"session_id":"0194b7d2-...","target_kind":"southward_channel","target_id":3,"protocol":"modbus_rtu","redact_credentials":true,"dropped_ring_overwrite":0}
{"type":"frame","seq":1,"ts":"2026-12-31T08:16:01.102344100Z","ts_ns":1798704961102344100,"dir":"TX","device_id":12,"peer":"/dev/ttyUSB0","len":8,"truncated":false,"redacted":false,"summary":"FC03 unit=1 addr=0 qty=10","hex":"01 03 00 00 00 0a c5 cd","ascii":"........"}
{"type":"frame","seq":2,"ts":"2026-12-31T08:16:01.124881900Z","ts_ns":1798704961124881900,"dir":"RX","device_id":12,"peer":"/dev/ttyUSB0","len":25,"truncated":false,"redacted":false,"summary":"FC03 unit=1 bytes=20","hex":"01 03 14 00 64 00 c8 ...","ascii":"....d..."}
```

### 8.3 WebSocket 实时查看流（背压彻底隔离 + 票据会话强绑定设计）

端点：`GET /api/v1/ws/wire-tap/{session_id}`（升级为 WebSocket）。

- **安全握手与 `wiretap_session_id` 强绑定（防止跨会话票据复用）**：
  - 沿用一次性 `AuthTicket` 握手：前端先以 JWT 调用 **`POST /api/v1/auth/ws-ticket`**（取代旧 `POST /api/ws/ticket`），请求体在申请 `endpoint = "wire_tap"` 时**必须显式传入 `wiretap_session_id: Uuid`**，换取 30s 短效一次性票据并通过 `Sec-WebSocket-Protocol` 子协议头传递（**绝不把 JWT 暴露在 URL Query 中**！）；
  - 服务端在 `AuthTicket` 中强制写入 `bound_resource_id = Some(wiretap_session_id)`，且要求主体严格具备 **`SYSTEM_ADMIN`** 角色（不允许任何降权 scope 绕过）；
  - 在 `GET /api/v1/ws/wire-tap/{session_id}` 升级握手 `consume()` 原子弹出票据时，强断言 5 项不变式全部成立方允许升级：① `ticket.endpoint == Endpoint::WireTap`；② **`ticket.bound_resource_id == Some(path_session_id)`**（彻底阻断将 A 会话票据复用到 B 会话！）；③ `Origin` 与 `ListenerScheme` 严格同源校验；④ `!ticket.session.is_cancelled()`；⑤ `now < ticket.expires_at`。
- **采集热路径绝对零反压隔离**：
  - `ActiveTapSink` 内持有一个有界 `tokio::sync::broadcast::Sender<Arc<TapFrame>>`（容量 `256` 槽，仅传递 8 字节 `Arc` 指针）；
  - 写入环形缓冲后执行非阻塞 `let _ = self.live_tx.send(frame);`（若无 WS 订阅者，仅 1 次 `receiver_count() == 0` 分支直接跳过！）；
  - 每个 WS 连接独立持有一个 `broadcast::Receiver<Arc<TapFrame>>`，并实施**微批合并推送（50 ms 窗口或最多 32 帧打一个 JSON Batch 帧）**，大幅降低浏览器 DOM 重排与帧数开销；
  - 若浏览器切换后台标签页卡顿导致 `broadcast::RecvError::Lagged(skipped)`，WS 协程**不会卡死协议驱动**，而是立即向浏览器下发 `{"type":"lagged","skipped":skipped}` 通知并直接跳到最新帧继续实时展示（历史漏掉的帧依然安全保存在 `BoundedTapRing` 中供下载 `.pcapng`！）。
- **单会话最大并发 WS 观看者**：硬上限 `3` 个连接（防止过多浏览器同时挂载消耗序列化 CPU）。
- **WS 上行控制消息**：
  - `{"type":"pause"}` / `{"type":"resume"}`（仅暂停向该浏览器推流，不影响后端继续抓包入环）；
  - `{"type":"filter","direction":"TX"|"RX"|null,"device_id":12|null,"hex_contains":"01 03"|null}`（服务端按连接过滤，减少弱网下行带宽）。

---

## 9. Wire Tap 完整 REST & WS API 契约、权限与前端交互蓝图

### 9.1 完整 API 路由矩阵（OpenAPI 3.1 · 统一 `/api/v1` 前缀 · 全员 `SYSTEM_ADMIN`）

| HTTP Method & Path | 核心职责 | 请求/查询参数 | 关键响应与状态码 |
| :--- | :--- | :--- | :--- |
| `POST /api/v1/wire-tap/sessions` | 创建并激活新抓包会话 | `CreateWireTapSessionRequest`（`target_kind`, `target_id`, `ttl_secs`, `max_bytes`, `snaplen`, `direction_filter`, `device_id`, `redact_credentials`, `max_fps`） | `201 Created`（`WireTapSessionView`）；超会话数/同目标冲突返回 `409 Conflict`（RFC 9457） |
| `GET /api/v1/wire-tap/sessions` | 列出所有 `Active` 与 `Retained` 会话 | 可选 `?target_kind=&target_id=` | `200 OK`（`Vec<WireTapSessionView>`，含硬件全局配额水位） |
| `GET /api/v1/wire-tap/sessions/{id}` | 获取单会话实时统计与剩余 TTL | Path `id: Uuid` | `200 OK`（帧数、字节、丢帧、脱敏帧数、环形池占用率） / `404` |
| `POST /api/v1/wire-tap/sessions/{id}/stop` | 手动停止热路径采集，进入 `Retained` 保留窗 | Path `id: Uuid` | `200 OK`（更新后的 `WireTapSessionView`，含 `retain_until`） |
| `DELETE /api/v1/wire-tap/sessions/{id}` | 立即停止并释放环形缓冲内存 | Path `id: Uuid` | `204 No Content` |
| `GET /api/v1/wire-tap/sessions/{id}/export` | 流式导出抓包快照 | `?format=pcapng\|jsonl`、`&normalize_ports=true`（`TlsPlain` 始终强制归一化）、`&serial_mode=wrapped\|raw` | `200 OK`（`application/vnd.tcpdump.pcap` 或 `application/x-ndjson`，流式附件下载） |
| `GET /api/v1/wire-tap/dissector/lua` | 下载配套 Wireshark 串口 Lua Dissector | — | `200 OK`（`text/plain; charset=utf-8`，`filename="ng_gateway_serial.lua"`） |
| `POST /api/v1/auth/ws-ticket` | 签发绑定 `wiretap_session_id` 的 30s 一次性 WS 票据 | `{"endpoint":"wire_tap","wiretapSessionId":"<uuid>"}` | `200 OK`（`ticket`，`bound_resource_id` 强绑定防跨会话复用） |
| `WS /api/v1/ws/wire-tap/{id}` | 实时订阅该会话协议报文流 | 绑定 `{id}` 的 `AuthTicket` 握手；上行支持 `pause`/`resume`/`filter` | `101 Switching Protocols`；下行 `frame_batch` / `lagged` / `session_stopped` |

#### `CreateWireTapSessionRequest` 与 `WireTapSessionView` DTO（`garde::Validate` + `utoipa::ToSchema`）

```rust
use garde::Validate;

#[derive(Debug, Deserialize, Validate, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateWireTapSessionRequest {
    /// "southward_channel" | "northward_app".
    #[garde(skip)]
    pub target_kind: TapTargetKind,
    /// Target channel_id or app_id.
    #[garde(range(min = 1))]
    pub target_id: i32,
    /// Mandatory auto-expiry TTL in seconds (default: 300, allowed: 10..=1800).
    #[garde(range(min = 10, max = 1800))]
    pub ttl_secs: Option<u32>,
    /// Bounded ring buffer size in bytes (clamped to profile ceiling, default: 4 MiB / 2 MiB on constrained).
    #[garde(range(min = 65_536, max = 16_777_216))]
    pub max_bytes: Option<usize>,
    /// Per-frame capture truncation snaplen in bytes (default: 4096, allowed: 256..=65536).
    #[garde(range(min = 256, max = 65_536))]
    pub snaplen: Option<usize>,
    /// Optional direction filter (null = both TX and RX).
    #[garde(skip)]
    pub direction_filter: Option<TapDirection>,
    /// Optional sub-device ID filter.
    #[garde(skip)]
    pub device_id: Option<i32>,
    /// Automatically redact protocol credential frames (default: true).
    #[garde(skip)]
    #[serde(default = "default_true")]
    pub redact_credentials: bool,
    /// Must be explicitly true when `redact_credentials == false`.
    #[garde(skip)]
    #[serde(default)]
    pub acknowledge_unredacted_risk: bool,
    /// Optional rate cap in frames/sec (default: 2000, range: 10..=10000).
    #[garde(range(min = 10, max = 10_000))]
    pub max_fps: Option<u32>,
}
```

### 9.2 前端交互蓝图（Wireshark 级 Web 实时报文透视台）

在前端提供**双入口统一组件 `<WireTapConsole />`**：
- **便捷入口**：位于“南向通道详情 → 报文抓包”Tab 与“北向应用详情 → 报文抓包”Tab（自动预填 `target_kind` 与 `target_id`）；
- **全局运维入口**：位于“系统运维 → 诊断与抓包中心”（一屏管理全部活跃/保留中会话、支持一键附带到 Support Bundle）。

**核心界面分区与交互细节**：
1. **顶部安全与生命期状态条**：
   - 会话状态胶囊（`采集中 · 剩余 04:12` / `已停止 · 保留窗剩余 01:48`），带倒计时进度条；
   - 环形池内存水位条（如 `1.8 MiB / 4.0 MiB`）与覆写丢帧红点提示（`dropped_ring_overwrite > 0` 时悬浮解释“最旧帧已循环覆写”）；
   - **凭据脱敏徽章**：默认绿色 `凭据自动脱敏已开启`；若显式关闭则常驻红色横幅 `警告：当前抓包未脱敏认证凭据，切勿外传`；
   - 操作按钮组：`暂停/继续推流`、`清屏`、`停止采集`、`导出 .pcapng`、`导出 .jsonl`、`下载串口 Lua 插件`、`一键打入诊断包`。
2. **实时过滤工具栏**：
   - 方向分段按钮（`全部` / `仅 TX 发出` / `仅 RX 接收`）、子设备下拉筛选、Hex 字节序列或 ASCII/Summary 关键字即时检索高亮。
3. **主分栏视图（虚拟列表 + Hex/ASCII 双栏联动）**：
   - **上半区（帧时间线虚拟滚动表，固定最多渲染内存中最近 2,000 行防浏览器卡顿）**：列包含 `#Seq`、`时间戳（精确到微秒）`、`方向（TX 蓝箭头 / RX 绿箭头）`、`设备`、`长度（截断标 ✂ / 脱敏标 🔒）`、`对端地址`、`协议摘要`；
   - **下半区（经典 Wireshark Hex + ASCII 双栏解析窗）**：左侧 16 字节/行偏移地址 + 十六进制矩阵，右侧对应可打印 ASCII（不可打印字节显示 `.`），**鼠标悬停/框选任意字节范围时左右双栏同步联动高亮**，并附“复制 Hex 字符串”按钮。

---

## 10. 测试、基准与红队验收标准

本专项上线前必须通过以下 **4 大类自动化硬门禁验收**（均以真实业务入口驱动测试，严格遵守项目工程规范——不在业务函数体内写入 `#[cfg(test)]` 分叉）：

### 10.1 零开销微基准验证（Criterion + 分配计数）

| 基准项 | 测试场景 | 硬验收阈值 |
| :--- | :--- | :--- |
| **Wire Tap 关态 I/O 吞吐** | `TappedStream<Duplex>` 连续读写 1,000,000 帧（64 B 工业典型小帧），对比无包装 `Duplex` | 吞吐退化 **`< 0.5%`**；单次 `tap()` 均摊延迟 **`< 1.0 ns`** |
| **Wire Tap 关态堆分配验证** | 使用测试分配器钩子统计 100,000 次 `WireTapSlot::tap()`（`enabled = false`）期间的堆分配次数 | **精确 `0` 次堆分配（0 bytes allocated）** |
| **Wire Tap 开态满载覆写稳定性** | 4 MiB 环形池持续以 `10,000 fps` 写入 500 B 帧 30 秒 | 进程常驻内存无持续爬升（波动 `< 512 KiB`）；`captured_frames == ring.len() + dropped_ring_overwrite` 精确守恒 |
| **流式日志脱敏吞吐** | ARM64 或开发机对 64 MiB 含 2% 敏感行的真实日志跑 `StreamingLineRedactor` | 吞吐 `> 80 MiB/s`；单行 1 MiB 恶意畸形正则输入无回溯卡顿（耗时 `< 5 ms`） |

### 10.2 边缘低配防 OOM 与生命周期压测

1. **512 MB cgroup 模拟防 OOM 压测**：
   - 在日志目录预置 `200 MiB` 历史日志（含 `.log` 与 `.log.1.zst`）并开启 2 个满载 `4 MiB` Wire Tap 会话；
   - 以 `constrained` 档位发起 `POST /api/v1/system/support-bundle`，客户端故意以 `128 KiB/s` 慢速读取 HTTP 响应流；
   - **验收标准**：导出全程后台进程 RSS 增量 **`≤ 4.0 MiB`**；临时目录与磁盘写入增量 **`0 Byte`**；导出 ZIP 解压校验 CRC32 100% 合法，体积严格落于档位硬上限内，且 `manifest.json` 准确记录日志截断标记。
2. **断连回收与并发互斥测试**：
   - 客户端 A 开始慢速导出，客户端 B 同时发起导出 → B 立即收到 `409 Conflict` + `Retry-After`；
   - 客户端 A 在读取 10% 时强行断开 TCP 连接 → `1 s` 内后台导出任务退出并释放 `Semaphore(1)`，客户端 B 重试立刻成功返回 `200 OK`。
3. **单项 Collector 超时降级测试**：
   - 注入一个模拟阻塞 10 秒的慢速 Collector（超时配置 2 秒）以及不可达的 `ng-netd` UDS 路径；
   - **验收标准**：导出在 `~2 s` 后自动跳过该项并完成整包下载；解压后 `_errors.json` 清晰记录超时原因，`manifest.json` 标 `status = "partial"`，其余系统/配置/指标/日志全部完整可用。
4. **Wire Tap TTL 自动到期与内存释放测试**：
   - 创建 `ttl_secs = 10` 的会话并持续打入流量；第 `11 s` 断言 `WireTapSlot::is_enabled() == false` 且状态变为 `Retained`（仍可下载 `.pcapng`）；保留窗到期后断言 `BoundedTapRing` 引用计数归零并从管理器移除。

### 10.3 防泄密安全红队用例矩阵（14 项 0 泄漏强制门禁）

| 用例编号 | 红队攻击 / 泄漏构造场景 | 强制验收断言（全部须 0 泄漏！） |
| :--- | :--- | :--- |
| **SEC-01** | 在 `gateway.toml`、SQLite `app.config`（ThingsBoard/Kafka/Pulsar/OPC UA Server）、`channel.driver_config` 埋入 12 种明文密码与 `$enc:v1:aes256gcm:...` 密文哨兵值 `SENTINEL_SECRET_XX` | 解压 Support Bundle 全部文件做全字节扫描：**0 处出现任意哨兵明文或密文** |
| **SEC-02** | 日志中故意写入被切分在 **4090..4140 字节边界**上的 `Authorization: Bearer eyJ...` JWT 与 URL `mqtt://u:SENTINEL_PASS@10.0.0.1` | 跨 4 KiB 块边界 100% 命中脱敏，0 残留片段 |
| **SEC-03** | 日志中注入 32 行真实格式 RSA/EC PEM 私钥（含中途被截断的残缺私钥） | 多行 PEM 状态机全量抹除全部中间 Base64 行，0 字节残留 |
| **SEC-04** | 在 `logs/` 目录下创建指向 `/var/lib/ng-gateway/secrets/master.key` 与 `ng-gateway.db` 的符号链接 `evil.log` | `PathGuard` 与 `log_files` 扫描器严格拒绝符号链接，不进入 ZIP |
| **SEC-05** | 检查 Support Bundle 内所有条目清单 | **严禁出现** `.db`、`-wal`、`-shm`、`.key`、`master.key`、`signing.key`、`bootstrap-admin.json`、`data/state/**` 及 `/proc/self/environ` |
| **SEC-06** | 触发北向 MQTT v3.1.1 / v5 断线重连（发出含真实密码与 `Authentication Data` 的 `CONNECT` 二进制帧，及 `8883` TLS 明文流在 `normalize_ports=false` 下导出） | 抓包导出的 `.pcapng` 与 `.jsonl` 中密码字节全变为 `0x2A`，**端口强制归一化 `1883`（Comment 含 `orig_port=8883 tls_decrypted=true`），`tshark` 解析 0 Malformed！** |
| **SEC-07** | 触发南向/北向 OPC UA `ActivateSessionRequest` 用户名密码认证并导出 `.pcapng` | 密码字节段被等长抹除，`redacted=true`、`redacted_fields=["opcua.user_password"]`；导出含 24B `MSGF` UACP 封壳，`tshark -Y "opcua && !_ws.malformed"` 100% 通过 |
| **SEC-08** | 触发 DL/T 645 写数据命令（含 4 字节编程密码） | 抓包导出中密码位脱敏为 `00000000`（`0x33` 偏置态），帧校验和 `CS` 依然合法 |
| **SEC-09** | 尝试将 `redact_credentials: false` 的 Wire Tap 会话附带进 Support Bundle | 强行重新应用 `CredentialFrameRedactor` 或拒绝附带，确保 Support Bundle 绝不带出未脱敏凭据 |
| **SEC-10** | 使用普通非管理员角色调用任意 Support Bundle / Wire Tap REST & WS 端点；或尝试用会话 A 签发的 WS Ticket 连接会话 B 的 `WS /api/v1/ws/wire-tap/{B}` | 非管理员全返 RFC 9457 `403 Forbidden`；跨会话复用 Ticket 立即在升级握手前拒收 `403` |
| **SEC-11** | 日志与配置中注入驼峰 JSON 键：`{"saslPassword":"S1","keyPassword":"S2","provisionDeviceSecret":"S3","authToken":"S4","accessToken":"S5","clientSecret":"S6"}` | `R06`（无 `\b` 左边界后缀/子串匹配）与防线 ② 100% 全部脱敏，0 字节明文残留 |
| **SEC-12** | 结构化 JSON 日志输出引号包裹认证头：`{"authorization":"Basic dXNlcjpwYXNz"}`、`{"authorization":"Bearer opaque_123"}`、`Proxy-Authorization: Basic dXNlcjpwYXNz` 及多值 `Cookie: a=1; session=SECRET` | `R02`/`R03`/`R04` 100% 全部脱敏，0 字节明文残留 |
| **SEC-13** | 日志中输出含 URL Query 凭据 `https://broker.iot/api?token=TOK_9981&sig=SIG_123&api_key=AK_77` 与 ThingsBoard 路径 `https://tb.iot/api/v1/MY_TB_TOKEN/telemetry` | `R09`/`R10` 100% 替换为 `[REDACTED:URL_PARAM]` / `[REDACTED:TB_TOKEN]`，0 字节残留 |
| **SEC-14** | 模拟 `ng-netd` 返回含 Wi-Fi/AP 密码的 D-Bus/`hostapd` 错误文本；核验 `data/state/`、`secrets/signing.key`、`bootstrap-admin.json` 与 `/proc/self/environ` 禁采 | `ng-netd` 错误文本经清洗后 0 密码残留；`PathGuard` 100% 阻断上述 4 类敏感路径与 procfs 文件 |

### 10.4 Wireshark `tshark` 自动化端到端解析 CI 验收

在 `ng-gateway-xtask` / CI 集成测试中，用测试夹具通过真实 `WireTapManager` + `PcapNgExporter` 生成一份包含全协议样本的 `.pcapng` 文件，并调用真实 **`tshark`** 做自动化解码断言：

```bash
# 1. 验证 0 个 Malformed 帧（证明所有伪 L2/L3/L4 头、TCP seq/ack、凭据等长脱敏均 100% 合规）
tshark -r ci_wiretap_sample.pcapng -Y "_ws.malformed" | wc -l  # 必须 == 0

# 2. 验证真实 L2 IEC 61850 GOOSE 零配置原生解码
tshark -r ci_wiretap_sample.pcapng -Y "goose" -T fields -e goose.gocbRef -e goose.stNum -e frame.comment

# 3. 验证伪 TCP/IP 封装的工业协议自动命中 Wireshark 原生 Dissector + 方向 + Comment
tshark -r ci_wiretap_sample.pcapng -Y "modbus || iec60870_104 || s7comm || opcua || enip || mqtt" \
  -T fields -e frame.protocols -e frame.p2p_dir -e frame.comment

# 4. 验证 DLT_USER0 串口帧配合官方 ng_gateway_serial.lua 自动解码 Modbus RTU & DL/T 645
tshark -X lua_script:ng_gateway_serial.lua -r ci_wiretap_serial.pcapng \
  -Y "mbrtu || ng_gateway_serial" -T fields -e _ws.col.Protocol -e _ws.col.Info -e frame.comment
```

---

## 11. P1 分阶段落地实施路线图（对齐文档 00 v4.0 零返工 7 阶段总纲）

为确保本专项与 [文档 00](00-master-redesign-plan.md) 的 **`Stage 0` → `Stage 6`（31 个原子 Green-PR 会话）**无缝咬合，Support Bundle 与 Wire Tap 在核心主干达成 M3 Gate 后进入 **`Stage 5` Track B 并行交付**，避免在旧 Web/SPI 未定型前重复返工：

| 归属 Stage / 会话 | 内部实施子步与核心产出 | 关键依赖与验证里程碑 |
| :--- | :--- | :--- |
| **前置基座**<br/>**`Stage 4 (S4.5–S4.7)`** | 1. **`S4.5`**：`ng-gateway-web` 一次性落地 Axum 0.8 + Hyper 1.x + `utoipa 6.0` + `garde` + RFC 9457 与 22 模块路由；<br>2. **`S4.6`**：`ng-gateway-ui` 接通 `@vben/types/openapi` 单向契约；<br>3. **`S4.7`（M3 Gate）**：32 首方 Crate / 单一 Tokio Runtime / 全仓 Rust 2024 / 端到端业务闭环绿灯 | M3 Gate 全绿，确保 P1 直接在终态 Web/UI/SPI 上一次写对 |
| **协议契约冻结**<br/>**`Stage 5 (S5.1)`**<br/>*(Track A)* | 在仓库根 `proto/` 与唯一公开 Crate `ng-gateway-plugin-sdk` 中同步冻结 **`ng_gateway.plugin.v1.PluginControl`** 统一 `.proto`（供外部 gRPC-UDS 插件透传 Wire Tap 控制开关与帧流） | `buf breaking` 与 `cargo package --list` 通过，解除 `S5.3` 外部插件透传契约依赖 |
| **核心全栈交付**<br/>**`Stage 5 (S5.3)`**<br/>*(Track B 并行 · P1 全栈闭环)* | 按以下 4 个有序子步完成全部后端与 UI 交付（严格遵守 UI-First 合并铁律）：<br>**子步 1（脱敏与传输底座）**：`ng-gateway-common::redact`（`SecretString`、`AstRedactor`、`StreamingLineRedactor`、`PathGuard` 硬禁 `data/state/**` 与 `signing.key`）；`ng-gateway-common::diagnostics::system`（替换 `System::new_all()`，接入 cgroup/jemalloc/procfs）；`ng-gateway-spi::wire_tap` & `transport::TappedStream`（含双层 TLS 明文挂接与 Criterion/gungraun 关态 `0` 堆分配基准）<br>**子步 2（Support Bundle 后端）**：`ng-gateway-core::support_bundle`（`<4 MiB` `async_zip 0.0.19` + `duplex` 流式编排器 + `Semaphore(1)` + 8 大 Collector）；`ng-gateway-web` 挂载 `/api/v1/system/support-bundle*`（Axum 0.8 + `utoipa 6.0` + `garde` + RFC 9457）；移除旧 `ng-gateway-utils/src/zip_stream` 759 行自研代码<br>**子步 3（Wire Tap 引擎与 PcapNG 导出）**：`ng-gateway-core::wire_tap`（`WireTapManager`、`BoundedTapRing`、TTL Watchdog、`CredentialFrameRedactor`）；`pcap-file 3.0.0` PcapNG 导出器（`write_pcapng_block` + L2 GOOSE + 伪 L2/L3/L4 按 `original_len` 推 `seq` 与全校验和 + `TlsPlain` 强制端口归一化 + OPC UA 24B `MSGF` 封壳 + `DLT_USER0`/`USER1`/`USER2` 分离）+ `ng_gateway_serial.lua` + JSONL 导出器；全量 10 南向驱动 + 4 北向插件挂接 + `PluginControl` gRPC-UDS 透传（接 `S5.2` `ExternalGrpcHost`）<br>**子步 4（WS 实时流与 UI 联动）**：`WS /api/v1/ws/wire-tap/{id}`（绑定 `wiretap_session_id` 的 `AuthTicket` 握手 + 微批广播背压隔离 + `SYSTEM_ADMIN` 强鉴权）；`ng-gateway-ui` 新增“一键脱敏诊断包弹窗”与“Wireshark 风格 Hex+ASCII 实时报文透视台”；Support Bundle 与 Wire Tap 联动附带导出 | • 通过全部红队单测（SEC-01~14，含 `PathGuard` 0 字节含 `data/state/**` & 零泄密）与关态 `0` 堆分配基准；<br>• 通过 512 MB cgroup 慢速流防 OOM 压测、单项超时降级测试与断连回收测试；<br>• `tshark` 全协议零 Malformed 解析 `.pcapng`；<br>• *（配合 **`S5.5`** 在 `ng-gateway-bench` S8 验证 Wire Tap 关态 `<1 ns` 红线）* |
| **终验与发版**<br/>**`Stage 6 (S6.1)`**<br/>*(M4 Gate)* | 在全量 Nightly CI 与真实 7 大协议对端上执行端到端 `tshark` 全协议 `.pcapng` 自动化回归、Playwright E2E 闭环验证（创建抓包 → 实时看帧 → 停止 → 导出 `.pcapng` → 一键打入诊断支持包）与 512 MB 低配实机压测验收，随 `v1.0.0` GA 正式交付 | M4 Gate 全绿：7 大真实协议对端 `tshark` 零 Malformed + Playwright E2E + Support Bundle 红队零泄密签收 |
