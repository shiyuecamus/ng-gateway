# 深潜专题 3：进程外 gRPC over UDS 外部插件极致详细架构设计 + 准入/配额/计费/生命周期“是否整块退役”终极原子级裁决

> **角色定位**：`ng-gateway` 架构重构深潜专题 3 首席架构师  
> **工作基线**：`ng-gateway` 仓库根目录（只读全量源码核验 + 2026 年上游云原生/边缘生态最佳实践调研）  
> **核心目标**：
> 1. **上半篇**：为“14 个内置驱动静态编译 + 外部第三方插件采用**进程外 gRPC over UDS**”交付可直接指导落地的工业级生产蓝图，全面打通**统一抽象层、零 RCE 安全握手与权限最小化、硬件/串口/RawSocket/C SDK 支持、10 万+ pts/s 微批数据面、真热升级（区分 TCP 与独占串口）/真热卸载/崩溃自愈状态机、以及完整 `ng_gateway.plugin.v1` `.proto` 契约**。
> 2. **下半篇**：对现网**准入（Admission）、配额（Quota）、计费（Accounting/Metering）、生命周期（Lifecycle）**四大体系执行**零和稀泥的原子级三档裁决**，精确给出每一块文件/表/配置/API/前端的生死去留，并用多层攻防推演直白回答“整块退役后会不会 OOM、会不会被打垮、会不会优雅停机失败”。

---

## 执行总览（一页速览）

| 专题板块 | 终极架构结论 | 关键量化指标 / 收益 |
|---|---|---|
| **上半篇：内置静态 + 外部 gRPC-UDS 插件** | **内外彻底解耦**：14 个内置驱动/插件静态编入主二进制共享单套 Tokio Runtime；外部第三方插件统一走**独立 OS 子进程 + gRPC over Unix Domain Socket（HTTP/2 双向微批流 + `u32` 槽位索引）**，Phase 2 预留 `memfd + SCM_RIGHTS` 无锁共享内存扩展。 | 彻底消灭 ~35k 行 C ABI v5 胶水、15 套单线程 Runtime 与 CRIT-01 原地 RCE；1,000 点微批仅 ~20 KB / <150 µs，轻松承载 **100k–500k+ pts/s**；支持真热卸载（OS 100% 回收内存/串口锁）与分场景零/极短中断热升级。 |
| **下半篇：四大体系退役终极裁决** | **业务定位定性：准入、配额、计费作为独立业务模块 100% 整块退役；生命周期剥离微字节记账外壳后，仅保留 ~1,800–2,200 行极简工业保命内核。** | 四大专职代码由 **~74,147 LOC（含 15.2k 前端 + 42.6k 后端 + 10.6k 专职单测 + 5.7k 配置定义）** 暴瘦至 **~2,200 LOC（↓ 97%）**；卸载 **10+ 个反向依赖底层 Fork**、删除 **~35+ 字节账本触发器与 8 张配额/告警表**、清除 **160+ 配额 HTTP 路由** 与 **3,153 万次/年闪存刷盘杀手**，反倒通过 **systemd cgroups v2 + jemalloc + SQLite PRAGMA** 建立起现网缺失的物理级硬防线！ |

---

# 上半篇：进程外 gRPC over UDS 外部插件极致详细架构设计

## 1. 架构总览与统一抽象层设计

### 1.1 现网病灶复盘：为什么必须“14 个内置静态化 + 外部进程外 gRPC-UDS”？

现网将 10 个同仓南向驱动与 4 个同仓北向插件全部强行编译为 C ABI v5 `cdylib`（[`ng-gateway-sdk/src/southward/mod.rs#L401-L465`](../../../ng-gateway-sdk/src/southward/mod.rs#L401-L465)、[`ng-gateway-sdk/src/northward/mod.rs#L401-L460`](../../../ng-gateway-sdk/src/northward/mod.rs#L401-L460)），导致四重系统性硬伤：
1. **15 套独立 Tokio Runtime**：每个 `.so/.dylib` 维护独立的 `LIBRARY_RUNTIME`（默认 `plugin_worker_threads = 1`，见 [`gateway.toml#L19-L22`](../../../gateway.toml#L19-L22)），同协议百通道全部挤死单核；
2. **CRIT-01 只读 `/probe` 原地 RCE**：[`driver/mod.rs#L152-L158`](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L152-L158) 与 [`plugin/mod.rs#L163-L169`](../../../ng-gateway-web/src/api/boot/plugin/mod.rs#L163-L169) 允许 `driver:read` 权限上传任意 `.so/.dylib` 并直接在宿主进程 `dlopen`，触发 ELF `.init_array` / Mach-O 构造器代码执行；
3. **无法真热卸载**：为了规避 Rust `cdylib` `dlclose` 导致的 TLS/vtable/后台线程 UAF，[`ng-gateway-native/src/plugin_identity/resident.rs`](../../../ng-gateway-native/src/plugin_identity/resident.rs#L155-L240) 被迫用 `ManuallyDrop<Library>` 将每个已加载或曾探测过的插件**永久驻留宿主内存直至重启**，且 [`loader.rs#L103-L110`](../../../ng-gateway-core/src/southward/loader.rs#L103-L110) 卸载仅移除索引、不释放内存与线程；
4. **跨分配器地雷与 35k 行 FFI 胶水**：为防 macOS/Linux 跨动态库 `malloc/free` SEGFAULT（见 [`ng-gateway-bin/src/main.rs#L35-L49`](../../../ng-gateway-bin/src/main.rs#L35-L49)）及传递 `ByteBudget` 回调，催生了 35,000+ 行极难维护的 `unsafe` FFI 胶水与每次采集跨边界 `dladdr` 锁。

### 1.2 统一抽象层架构图（内置静态与外部 gRPC-UDS 对核心完全透明）

```mermaid
flowchart TB
    subgraph Core["ng-gateway-core（单一主 Tokio Runtime，全核并行）"]
        Collector["NGCollector / 调度器"]
        StateStore["ChannelStateStore\n(SoA + Seqlock，按 local_slot: u32 索引)"]
        Control["ControlCoordinator\n(ControlSendPhase + 物理互斥)"]
        Forwarder["分片 Forwarder 扇出"]

        subgraph Unified["纯净统一抽象层（零 ByteBudget / 零 FFI / 零热路径 async_trait 税）"]
            SouthTrait["enum SouthwardDriverHandle\n- Builtin(BuiltinDriver) 静态直连\n- External(GrpcDriverAdapter) UDS 代理"]
            NorthTrait["enum NorthwardPluginHandle\n- Builtin(BuiltinPlugin) 静态直连\n- External(GrpcNorthwardAdapter) UDS 代理"]
        end
    end

    subgraph Builtin["同仓 14 个内置模块（Cargo Feature 静态编译，0 IPC / 0 序列化）"]
        S1["10 南向内置：Modbus / S7 / IEC104 / IEC61850 / OPC UA / EtherNet-IP / MC / DLT645 / CJT188 / ..."]
        N1["4 北向内置：ThingsBoard / Kafka / Pulsar / OPC UA Server (+ 未来 MQTT v5)"]
    end

    subgraph External["外部第三方插件集群（独立 OS 进程 + 独立 cgroup v2 Scope）"]
        Sup["PluginSupervisor（看门狗 / 蓝绿热升 / 退避重启 / 签名检验）"]
        P1["外部南向驱动进程 A\n(C++/Go/Rust 私有协议 / 串口 RS-485)\nUser=ng-plugin, Group=dialout, MemoryMax=256M"]
        P2["外部南向驱动进程 B\n(二层 RawSocket / 专有 C SDK)\nAmbientCapabilities=CAP_NET_RAW, MemoryMax=256M"]
        P3["外部北向插件进程 C\n(定制云平台 / 客户私有中间件)\n无硬件权限, MemoryMax=256M"]
    end

    Collector --> SouthTrait
    Control --> SouthTrait
    SouthTrait -->|"直写 slot_idx"| StateStore
    StateStore --> Forwarder
    Forwarder --> NorthTrait

    SouthTrait -->|"Rust 静态函数调用 (ns 级)"| S1
    NorthTrait -->|"Rust 静态函数调用 (ns 级)"| N1

    SouthTrait -.->|"gRPC over UDS (微批双向流, <150µs)"| P1
    SouthTrait -.->|"gRPC over UDS (微批双向流)"| P2
    NorthTrait -.->|"gRPC over UDS (双向投递+指令流)"| P3
    Sup -.->|"systemd D-Bus / fork+exec / Ping / SIGTERM"| P1
    Sup -.->|"systemd D-Bus / fork+exec / Ping / SIGTERM"| P2
    Sup -.->|"systemd D-Bus / fork+exec / Ping / SIGTERM"| P3
```

### 1.3 面向 `ng-gateway-core` 的纯净异步 Trait 与零开销静态分派

为了同时满足**（1）内置 14 驱动零虚表、零 `Box<Pin<dyn Future>>` 堆分配** 与 **（2）外部插件无侵入透明接入**，采用**「核心业务 Trait + 静态枚举外壳（Static Enum Dispatch）」**双层设计，彻底消除现网 [`ng-gateway-sdk/src/southward/mod.rs#L533-L685`](../../../ng-gateway-sdk/src/southward/mod.rs#L533-L685) 中 `#[async_trait]`、`ByteBudget`、`Shared<dyn Driver>`、`RetainedBacking` 等全套沉重依赖：

```rust
/// Pure southward driver trait shared conceptually by built-in and external adapters.
/// Uses native Rust 2024 RPITIT/AFIT (zero `async_trait` heap boxing on hot paths).
pub trait SouthwardDriver: Send + Sync + 'static {
    /// Start background IO / connection supervision for this channel.
    fn start(&self) -> impl Future<Output = DriverResult<()>> + Send;

    /// Gracefully drain in-flight operations and release hardware/network resources.
    fn stop(&self, deadline: Instant) -> impl Future<Output = DriverResult<()>> + Send;

    /// Execute one scheduled collection batch; publishes directly into `SlotSink`.
    fn collect_group(
        &self,
        group: GroupId,
        deadline: Instant,
        sink: &mut dyn SlotBatchSink,
    ) -> impl Future<Output = DriverResult<CollectionStats>> + Send;

    /// Resolve physical mutual-exclusion coordinates without IO (for ControlCoordinator).
    fn resolve_control_binding(
        &self,
        request: &ControlRequest,
    ) -> DriverResult<ControlBinding>;

    /// Execute write_point / execute_action / invoke_method with durable phase callbacks.
    fn execute_control(
        &self,
        request: ControlRequest,
        ctx: ControlExecutionContext,
    ) -> impl Future<Output = DriverResult<ControlOutcome>> + Send;

    /// Watch structured connection state transitions.
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>>;
}

/// Core-facing zero-overhead dispatch enum: `NGCollector`, `ControlCoordinator`, and
/// `SouthwardManager` hold `Arc<SouthwardDriverHandle>` without knowing whether the
/// implementation runs in-process or in an isolated gRPC-UDS subprocess.
pub enum SouthwardDriverHandle {
    #[cfg(feature = "driver-modbus")]
    Modbus(ModbusDriver),
    #[cfg(feature = "driver-s7")]
    S7(S7Driver),
    #[cfg(feature = "driver-iec104")]
    Iec104(Iec104Driver),
    #[cfg(feature = "driver-iec61850")]
    Iec61850(Iec61850Driver),
    #[cfg(feature = "driver-opcua")]
    OpcUa(OpcUaDriver),
    // ... remaining built-in drivers compiled conditionally by Cargo features ...
    /// Out-of-process third-party driver over gRPC + UDS.
    ExternalGrpc(GrpcDriverAdapter),
}
```

**关键设计收益**：
- **内置路径完全内联**：`Modbus`、`S7`、`IEC104` 等高频采集直接走 `enum` 分派 + 原生 `Future`，免去 `Box<dyn Future>` 与跨 `cdylib` 边界转换，直接把标量写入 `ChannelStateStore` 的 `hot_slots[local_slot]`；
- **外部插件绝对透明**：`GrpcDriverAdapter` 维护到子进程 UDS 的复用 HTTP/2 `tonic::transport::Channel` 与微批接收任务，将子进程推送的 `SampleBatch` 按预协商好的 `point_slot: u32` 直接灌入同一个 `SlotBatchSink`；北向侧 `GrpcNorthwardAdapter` 同理实现 `NorthwardPluginHandle`，将 `NorthwardData` 批量下发并把来自外部平台的 `Command`/`WritePoint` 转为标准 `NorthwardEvent` 注入核心控制链路。
- **内置静态驱动注册表**：替代现网 [`SouthwardLoader`](../../../ng-gateway-core/src/southward/loader.rs#L80-L240) 的 `NativeImageRegistry`，启动时直接注册编译期启用的内置驱动 `DriverDescriptor`；仅对数据库 `source = Custom` 的外部插件才由 `ExternalPluginRegistry` 拉起对应子进程。

---

## 2. 进程拉起、安全握手、权限最小化与签名校验（根治 CRIT-01）

### 2.1 插件包规范（`.ngpkg`）与零 `dlopen` 静态安全探测（彻底根治 CRIT-01）

现网 [`POST /api/driver/probe`](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L483-L498) 与 [`POST /api/plugin/probe`](../../../ng-gateway-web/src/api/boot/plugin/mod.rs#L163-L169) 存在两重致命缺陷：① `driver:read` / `northward-plugin:read` 只读权限即可调用；② 探测直接对未验签的上传二进制执行宿主 `dlopen`，构成原地 RCE。

**新外部插件包（`.ngpkg`，标准 `tar.zst` 归档，上限默认 64 MiB）目录结构**：
```text
acme-vendor-plc-1.2.0-linux-arm64.ngpkg
├── manifest.toml        # 严格声明式元信息、能力请求、文件 SHA-256 与 UI Schema 引用（<= 256 KiB）
├── ui-schema.json       # 静态驱动/插件配置表单 Schema（DriverSchemas / PluginConfigSchemas，<= 1 MiB）
├── bin/
│   └── ng-driver-acme   # 独立可执行文件（Rust/Go/C/C++/Python 打包二进制）
└── manifest.sig         # Ed25519 分离签名（对 manifest.toml 原字节签名；生产默认强制，开发态可配置允许自签名）
```

**`manifest.toml` 规范示例**：
```toml
schema_version = 1
kind = "southward"                         # "southward" | "northward"
plugin_type = "acme-vendor-plc"            # 全局唯一小写类型标识
name = "ACME Vendor PLC Driver"
version = "1.2.0"
api_version = "ng_gateway.plugin.v1"
os = "linux"
arch = "aarch64"

[entrypoint]
binary = "bin/ng-driver-acme"
sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
ui_schema = "ui-schema.json"
ui_schema_sha256 = "a1b2c3..."

[hardware]
# 声明硬件独占模式，直接决定热升级策略！
exclusive_hardware = true                  # true -> 串口/独占口走 Break-Before-Make；false -> 蓝绿 Make-Before-Break
serial_devices = true                      # 请求加入 dialout / 设备访问权限
net_raw = false                            # 请求 CAP_NET_RAW（必须管理员二次确认且仅限已签名插件）

[resources]
recommended_memory_max_mb = 128            # 宿主按策略取 min(recommended, host_cap)
recommended_cpu_quota_percent = 50
```

**彻底根治 CRIT-01 的双保险 `/probe` 流程**：
1. **权限收紧**：`POST /api/driver/probe` 与 `POST /api/plugin/probe` 立刻升格为 **`SYSTEM_ADMIN`（或显式 `driver:create` / `northward-plugin:create`）**，剥夺 `read` 权限调用资格；
2. **零代码执行静态探测（默认主路径）**：
   - 使用受限于 `Read::take(MAX_PKG_BYTES)` 的 `zstd` + `tar` 解压，拒绝路径穿越（`..`/绝对路径/符号链接）；
   - 校验 `manifest.sig`（针对宿主 `/etc/ng-gateway/trust/plugins/*.pub` 信任的 Ed25519 公钥环；生产默认 `signature_policy = "strict"`，现场开发/测试可显式在 `gateway.toml` 开启 `signature_policy = "allow_unsigned"` 并打醒目安全审计日志）；
   - 校验 `bin/<plugin>` 与 `ui-schema.json` 的 SHA-256 与 `manifest.toml` 一致，并用纯 Rust ELF/Mach-O 头部解析校验目标 OS/Arch 匹配；
   - **直接返回 `manifest.toml` + `ui-schema.json` 内容——整个 `/probe` 过程执行 0 行第三方代码！**
3. **可选动态 `--describe` 沙箱探测（仅当插件声明动态生成 Schema 且已通过验签）**：
   - 若插件需要自报能力，宿主在**严苛临时隔离沙箱**中执行 `<binary> --describe`：
     - Linux 下通过 `systemd-run --scope` 或 `unshare`/seccomp 施加：`PrivateNetwork=yes`、`ProtectSystem=strict`、`ProtectHome=yes`、`NoNewPrivileges=yes`、`CapabilityBoundingSet=`（零能力）、`MemoryMax=64M`、`TasksMax=16`、硬超时 **2 秒**、stdout 字节上限 **1 MiB**；
     - 宿主进程**永远不再调用 `dlopen`**。

### 2.2 启动握手协议（融合 HashiCorp `go-plugin` + K8s CSI + Linux `SO_PEERCRED`）

相比 `go-plugin` 通过环境变量传递认证信息（在 Linux 上可能被同 UID 进程经 `/proc/<pid>/environ` 窥探），本方案采用 **独占 `0700` 目录 + 匿名 Pipe 传递一次性 256-bit 握手 Token + `stdout` 单行 JSON 就绪帧 + Linux `SO_PEERCRED` 双向鉴权**：

```mermaid
sequenceDiagram
    autonumber
    participant Host as ng-gateway 宿主 (User=ng-gateway)
    participant OS as Linux Kernel / systemd (cgroup v2 Scope)
    participant Plug as 外部插件子进程 (User=ng-plugin)

    Note over Host: 1. 校验可执行文件 SHA-256 与 Ed25519 签名；创建独占路径 /run/ng-gateway/plugins/{type}-{uuid}.sock；生成 256-bit 随机 handshake_token
    Host->>OS: 2. 经 systemd D-Bus StartTransientUnit 或 fork+exec 注入 MemoryMax/CPUQuota/Capabilities/umask 0177，经匿名 Pipe FD 3 写入握手 JSON
    OS->>Plug: 3. 拉起插件二进制 (ENV: NG_PLUGIN_MAGIC_COOKIE, NG_PLUGIN_SOCK, NG_PLUGIN_HANDSHAKE_FD=3)
    Plug->>Plug: 4. 校验 Magic Cookie 防误运行，从 FD 3 读入并擦除 handshake_token 后立即关闭 FD 3
    Plug->>Plug: 5. unlink 残留并 bind(UDS) + chmod 0600，启动 tonic HTTP/2 gRPC Server
    Plug-->>Host: 6. 向 stdout 输出唯一单行 JSON 就绪帧 (之后全部日志输出至 stderr 结构化 JSON)
    Host->>Plug: 7. 连接 UDS (Endpoint + TokioIo UnixStream)，Linux 侧 peer_cred() 校验 peer.pid == child.pid
    Host->>Plug: 8. gRPC Unary: PluginControl.Handshake(token, host_version, supported_features)
    Plug-->>Host: 9. HandshakeReply(plugin_id, version, protocol_capabilities, exclusive_hardware)
    Note over Host,Plug: 10. 握手通过，进入 Ready 态；启动 Ping/Health 心跳与数据流
```

**2026 Rust `tonic` + `hyper-util` over UDS 生产连接骨架**（与上游 `hyper 1.x` / `tonic 0.12+` 完全对齐）：
```rust
use hyper_util::rt::TokioIo;
use std::path::PathBuf;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

/// Connect to an out-of-process plugin over a Unix Domain Socket with HTTP/2 tuning
/// and Linux `SO_PEERCRED` PID verification to prevent socket-swap hijacking.
pub async fn connect_plugin_uds(
    socket_path: PathBuf,
    expected_pid: u32,
) -> Result<Channel, PluginConnectError> {
    // Placeholder URI required by hyper/tonic routing; actual transport is UDS.
    let channel = Endpoint::try_from("http://ng-plugin.local")?
        .initial_stream_window_size(Some(4 * 1024 * 1024))      // 4 MiB per stream
        .initial_connection_window_size(Some(16 * 1024 * 1024)) // 16 MiB per conn
        .http2_keep_alive_interval(Duration::from_secs(10))
        .keep_alive_timeout(Duration::from_secs(5))
        .connect_timeout(Duration::from_secs(3))
        .connect_with_connector(service_fn(move |_: Uri| {
            let path = socket_path.clone();
            async move {
                let stream = UnixStream::connect(&path).await?;
                #[cfg(target_os = "linux")]
                {
                    let cred = stream.peer_cred()?;
                    if cred.pid().map(|p| p as u32) != Some(expected_pid) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            format!("UDS peer pid mismatch: expected {expected_pid}, got {:?}", cred.pid()),
                        ));
                    }
                }
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        }))
        .await?;
    Ok(channel)
}
```
> **安全细节**：若插件在 5 秒内未输出合法 JSON 就绪帧，或向 `stdout` 混入非协议垃圾输出，宿主立刻向该进程发送 `SIGKILL` 并记录 `stderr` 尾部供排查；子进程设置 Linux `PR_SET_PDEATHSIG(SIGTERM)`（通过 `pre_exec`），确保即使宿主遭 `SIGKILL` 极端崩溃，孤儿插件也能被内核立即通知自清理，绝不残留僵尸进程死锁串口！

### 2.3 硬件 / 串口 / RawSocket / C SDK 原生支持与 cgroup v2 精准赋权方案

这正是**进程外 gRPC-UDS 相比 Wasm Component 形成代差级碾压的核心优势**。结合 `ng-gateway` 现有现场需求（[`modbus/src/connection.rs`](../../../ng-gateway-southward/modbus/src/connection.rs#L28)、[`dlt645/src/types/mod.rs`](../../../ng-gateway-southward/dlt645/src/types/mod.rs#L24)、[`cjt188/src/types.rs`](../../../ng-gateway-southward/cjt188/src/types.rs#L18) 的 `tokio-serial`，以及 [`iec61850/src/goose/capture.rs`](../../../ng-gateway-southward/iec61850/src/goose/capture.rs#L208-L315) 的 `AF_PACKET` 抓包），四类工业现场能力全部原生支持：

| 工业能力场景 | 进程外 gRPC-UDS 实现与权限最小化方案 | 宿主安全边界收益 |
|---|---|---|
| **1. 工业串口 / RS-485 / RS-232** (`/dev/ttyS*`, `/dev/ttyUSB*`, `/dev/ttyACM*`) | 插件进程运行在非特权 `ng-plugin` 用户下，配置 `SupplementaryGroups=dialout`（或 systemd `DevicePolicy=closed` + `DeviceAllow=char-ttyUSB rw` + `DeviceAllow=char-ttyS rw` 精准白名单）；插件内部直接调用原生 `tokio-serial` / `termios` / C 串口库并施加 `TIOCEXCL` 独占锁。 | 串口驱动崩溃或驱动库卡死在阻塞 `ioctl` 时，宿主直接 `SIGKILL` 杀子进程，内核自动关闭 FD 释放串口锁；无需重启整个网关！ |
| **2. 二层 RawSocket / GOOSE / PROFINET** (`AF_PACKET`, `SOCK_RAW`) | 仅当 `manifest.toml` 声明 `net_raw = true` 且通过管理员审批与签名验证时，宿主通过 systemd D-Bus `StartTransientUnit` 为该**单个插件 Scope** 赋予 `AmbientCapabilities=CAP_NET_RAW` + `CapabilityBoundingSet=CAP_NET_RAW`（无 systemd 的容器/嵌入式环境则由安装阶段执行 `setcap cap_net_raw=ep`）。 | **网关主进程（`ng-gateway`）和其他全部插件保持零 `CAP_NET_RAW`、非 `root` 运行**！攻破 HTTP API 或普通插件绝无二层嗅探/伪造权限。 |
| **3. 闭源 C / C++ / Go / Python 厂商 SDK** | 厂商直接以独立标准 OS 进程形式封装其 `.so`/`.a` SDK（如 PLC 厂商闭源动态库、特种传感器 C SDK、AI 视觉 Python 推理脚本），按 `ng_gateway.plugin.v1` 实现 gRPC UDS Server 即可。 | **零 ABI / 编译器 / 分配器冲突**！C SDK 发生段错误 (`SIGSEGV`)、双释放、或内存泄漏仅杀该插件进程，主网关与其余通道零受影响。 |
| **4. 独立 cgroup v2 资源隔离（防恶意/泄漏插件 OOM 拖垮宿主）** | Linux 生产部署由宿主为每个外部插件创建独立 transient unit（`ng-plugin-<type>-<short_uuid>.scope`）：<br/>• `MemoryAccounting=true`<br/>• `MemoryHigh=<75% cap>` / `MemoryMax=<cap>`（默认 128–256 MiB）<br/>• `MemorySwapMax=0`<br/>• `CPUQuota=<cap>%`（如 50%–100%）<br/>• `TasksMax=64`<br/>• `ProtectSystem=strict` / `ProtectHome=yes` / `ReadWritePaths=/run/ng-gateway/plugins /var/lib/ng-gateway/plugin-data/<id>` | 单个插件内存泄漏触达 `MemoryMax` 时，Linux 内核 **仅对该插件 Scope 触发 OOM Kill**，彻底杜绝现网单驱动泄漏拉崩整个网关及整台工控机的事故！非 systemd 环境（如轻量容器/macOS 开发机）平滑降级为 `setrlimit(RLIMIT_AS/RLIMIT_NOFILE)` + 子进程监控。 |

> **工程落地提示（关于无 `root` 主进程如何创建 systemd transient scope）**：  
> `ng-gateway.service` 降权为 `User=ng-gateway` 后，在 systemd 单元中配置 **`Delegate=yes`**（开启 cgroup v2 子树委派！）。Linux 内核与 systemd 会自动把 `/sys/fs/cgroup/system.slice/ng-gateway.service/` 的目录所有权交给 `ng-gateway` 用户——**网关主进程无需任何 root 权限，也无需走特权 D-Bus，即可直接通过普通文件操作在自己名下创建 `/sys/fs/cgroup/system.slice/ng-gateway.service/plugin-<id>/` 子 cgroup 并写入 `memory.max`、`memory.high`、`cpu.max`、`pids.max`**！仅需要 `CAP_NET_RAW` 的特种插件才走预授权的 `polkit` + systemd 模板单元（`ng-gateway-netraw-plugin@.service`）。这是一套在 2026 年 Linux 生产界最干净、零特权膨胀的 cgroup v2 委派最佳实践。

---

## 3. 高性能数据面设计（如何消除 IPC 瓶颈，支撑 10 万+ pts/s？）

### 3.1 为什么朴素 gRPC 会慢？如何做到 100k–500k+ pts/s 毫无压力？

根据 Linux UDS 实测基准，若采用**单点 Unary RPC**，每次传输触发 2 次内核态切换 + HTTP/2 帧头 + Protobuf 分配，吞吐天花板仅 **~20k–50k msg/s**、延迟 ~20–50 µs/次，根本无法承载 10 万点/秒采集。

本方案通过 **四大零冗余组合拳** 彻底击穿 IPC 瓶颈：

1. **热路径整数槽位索引（`point_slot: u32`）消灭 100% 字符串传输**：
   - 在配置生效阶段（`ConfigureChannel` RPC，低频），宿主一次性把该通道下所有点位映射表下发给插件：`[(point_id: i32, device_id: i32, point_key: string, address_cfg: json) -> point_slot: u32]`。
   - 该 `point_slot: u32` **与 `ng-gateway-core/src/southward/state/` 的 `local_slot` 严格 1:1 对齐**！
   - 数据采集热路径中，不再传 `device_name`、`point_key`、`channel_id` 等任何字符串，每点仅携带 `fixed32 point_slot`（5B）+ 紧凑标量 `oneof`（9B）+ 相对微秒偏移 `sint64 ts_delta_us`（1–3B）+ 位打包质量字 `uint32 quality_bits`（2B）→ **单点 Wire 体积仅 16–24 字节**！
   - 宿主侧 `GrpcDriverAdapter` 收到 `SampleBatch` 后，无需任何 `HashMap<String, _>` 查表，直接以 `sample.point_slot as usize` O(1) 索引直写 `ChannelStateStore::hot_slots[slot]`！

2. **自适应微批双向流（Bidirectional Streaming + Micro-batching）**：
   - 每个活跃通道维护一条长连接 HTTP/2 双向流 `StreamData(stream HostToPluginFrame) returns (stream PluginToHostFrame)`；
   - 插件内部维护一个可复用的 `BatchAccumulator`（复用 `Vec<SlotSample>` 与 `BytesMut` 编码缓冲，零重复堆分配），满足以下任一条件立即 flush 成一个 `SampleBatch`：
     - **容量触发**：`samples.len() >= batch_max_points`（默认 `1024`，范围 `64..=4096`）；
     - **低延迟兜底**：自首点入批起经过 `batch_max_wait_ms`（默认 `5ms`–`10ms`，对 IEC 104/GOOSE 突发事件可设 `1ms` 或 `immediate = true` 立即刷出！）；
     - **整轮采集完成**：一次周期性 Poll 结束时立刻 flush，不空等定时器。
   - **吞吐与延迟硬核量化算账**：
     - 1,000 点整批大小：`1,000 × 20 B ≈ 20 KB`（刚好落在单次 UDS `SO_SNDBUF`/`SO_RCVBUF` 256 KB 缓冲内，仅 1 次 `writev` + 1 次 `read` 系统调用）；
     - **100,000 pts/s** = 仅 **100 batches/s** = **2.0 MB/s** 本地 UDS 拷贝带宽！单批 UDS 往返 + `prost` 编解码耗时 **< 80–150 µs**，主进程 CPU 占用 **< 1.5% 单核**；
     - **500,000 pts/s** = 仅 **500 batches/s** = **10.0 MB/s**，仍远低于 Linux UDS 单核 >3–5 GB/s 的内存拷贝极限！

3. **双层协同背压（HTTP/2 窗口 + 显式 `Credit` 令牌流控，借鉴 Envoy `ext_proc`）**：
   - **L1 传输层流控**：HTTP/2 `initial_stream_window_size = 4 MiB`，当宿主处理变慢时自动停发 `WINDOW_UPDATE`，反压到插件的 `tonic` 发送端；
   - **L2 业务层显式信用窗口（Credit-Based Flow Control）**：
     - 流建立时宿主授予初始信用（如 `initial_credits = 32` 批）；
     - 插件每发出 1 批消耗 1 信用；宿主将批次写入 `ChannelStateStore` 后在反向流回传 `BatchCredit { ack_seq, grant_credits }`；
     - 当信用耗尽（`credits == 0`）时，插件按通道配置的策略决策：**纯周期遥测直接覆盖内部最新值缓存（Coalescing，永不 OOM！）**，变化上送事件/SOE 在有界环形缓冲内等待或计数上报 `dropped_samples` 供观测；
     - 物理控制 RPC（`ExecuteControl`）走**独立 HTTP/2 Stream**，与高吞吐遥测流物理隔离，绝不被遥测背压阻塞（消除队头阻塞 HOL Blocking）！

4. **预留 Phase 2 极致零拷贝扩展路径：`memfd` + `SCM_RIGHTS` + SPSC RingBuffer + `eventfd`**

针对未来超高频场景（如电力故障录波、振动频谱、>100 万点/秒亚微秒延迟），在当前 `ng_gateway.plugin.v1` 协议中**无需破坏性改版**，仅通过 `PluginControl.NegotiateDataPlane` 即可平滑升级数据面：

```mermaid
flowchart LR
    subgraph ControlPlane["控制面：gRPC over UDS（常驻，低频强契约）"]
        G1["Handshake / ConfigureChannel / ExecuteControl / Drain / NegotiateDataPlane"]
    end

    subgraph FastPath["Phase 2 可选超高速数据面（>1M pts/s, <1µs, 0 Syscall 稳态）"]
        Aux["辅助 UDS SOCK_SEQPACKET\n仅初始化时 sendmsg(SCM_RIGHTS) 传递:\n1) memfd_create 匿名共享内存 FD\n2) eventfd 通知 FD"]
        subgraph Ring["mmap 共享内存区域（固定大小如 8 MiB，64B Cache-Line 对齐）"]
            H["CacheLine 0: producer_head (AtomicU64)\n+ dropped_count"]
            T["CacheLine 1: consumer_tail (AtomicU64)\n+ consumer_sleeping (AtomicU32)"]
            Slots["Data Ring: 定长 32B PackedSlotSample[N]\n(slot:u32, flags:u32, ts_ns:i64, val_lo:u64, val_hi:u64)"]
        end
    end

    ControlPlane -. "1. 协商启用 SHM_SPSC_V1" .-> Aux
    Aux -. "2. 双方 mmap 同一物理页" .-> Ring
    H -->|"Release 写入，无锁零拷贝"| Slots
    Slots -->|"Acquire 批量读取"| T
```
- **核心工程纪律**：`head` 与 `tail` 强制 `#[repr(align(64))]` 独占不同 CPU 缓存行消除 False Sharing；采用混合唤醒（先自旋/批量轮询，空时置 `consumer_sleeping = 1` 并阻塞 `eventfd`，写者仅在发现 `consumer_sleeping == 1` 时 `write(eventfd, 1)`，稳态满载 **0 系统调用**）；且仅传递固定 32B 标量样本，变长字符串/大字节块仍回落走 gRPC-UDS 流，**完全规避共享内存变长碎片与越界指针安全隐患**！
- **分期落地建议**：**Phase 1 仅实现“微批双向流 gRPC-UDS + `point_slot: u32`”**，即可稳稳跑出 100k–500k+ pts/s 且跨语言（Go/Python/C++/Rust）零成本接入；仅当真正出现百万点/秒刚需插件时再开启 Phase 2 `SHM_SPSC_V1` 协商能力。

---

## 4. 真热升级 / 真热卸载与崩溃自愈完整状态机

### 4.1 外部插件进程全生命周期状态机

```mermaid
stateDiagram-v2
    [*] --> Installed: 验签+静态Probe+落盘
    Installed --> Starting: 按需激活(首条通道引用)
    Starting --> Handshaking: stdout 输出就绪帧 + SO_PEERCRED 通过
    Starting --> Crashed: 进程早退 / 启动超时(5s)
    Handshaking --> Ready: Handshake RPC 成功
    Handshaking --> Stopping: 协议/Token不匹配
    Ready --> Active: ConfigureChannel + ActivateChannel 成功
    Ready --> Stopping: 预检失败 / 热升回滚销毁

    Active --> Draining: 热卸载 / 蓝绿切出 / 网关停机
    Active --> HardwareReleased: 串口热升 ReleaseHardware (仅释放硬件, 进程热待命)
    HardwareReleased --> Active: v2 失败触发快速回切 ActivateChannel
    HardwareReleased --> Draining: v2 接管稳定, 确认下线 v1
    Active --> Crashed: waitpid 退出 / 连续3次心跳超时 / cgroup OOM

    Draining --> Stopping: 在途控制完成或达 Deadline
    Stopping --> Stopped: Shutdown RPC -> 宽限退出 / SIGTERM -> SIGKILL + unlink(.sock)
    Stopped --> [*]

    Crashed --> BackoffWait: 窗口内崩溃数 < 5 (退避 1s/2s/5s/10s/30s)
    Crashed --> CircuitOpen: 5分钟内连崩 >= 5次 (熔断告警 + 点位标 Stale)
    BackoffWait --> Starting: 退避到期自动拉起并重放拓扑
    CircuitOpen --> Starting: 运维手动重置 / 升级新版本触发恢复
```

### 4.2 真热卸载流程（彻底终结 `ManuallyDrop<Library>` 内存永驻）

卸载外部插件或下线其最后一条关联通道时，宿主按严格顺序执行：
1. **同步撤回入站代次**：递增通道 `config_epoch`，令 [`ChannelStateStore`](../../../ng-gateway-core/src/southward/state/mod.rs) 立刻拒绝来自旧插件实例的任何延迟数据帧；
2. **`DrainChannel` 优雅排空**：调用 `SouthwardService.StopChannel(channel_id, drain_deadline)`（北向为 `NorthwardService.StopApp`），等待所有在途物理控制操作结束（或达到控制绝对 deadline，未决控制由宿主标记 `Indeterminate`）并刷出最后一批遥测缓冲；
3. **`Shutdown` RPC 通知进程自退**：当该插件进程不再承载任何活跃通道时，调用 `PluginControl.Shutdown(grace_ms = 3000)`；
4. **三级强制收尾兜底**：
   - 等待 `child.wait()` 最多 `3s`；
   - 超时发送 `SIGTERM`，再等 `2s`；
   - 仍不退出则发送 `SIGKILL` 并向该插件 cgroup v2 的 `cgroup.kill` 写 `1`（确保连带清理插件自行 fork 出的全部孙进程！）；
5. **物理清理**：删除 `/run/ng-gateway/plugins/<plugin>-<uuid>.sock` 与临时 cgroup 目录 → **OS 100% 回收所有虚拟内存、物理页、C SDK 线程、Socket 与串口句柄**！

### 4.3 真热升级：按硬件属性严格分流两种切换策略

工业现场升级驱动绝不能“一刀切”！网络协议插件（支持多并发连接或无状态北向）与独占硬件端口插件（RS-485 串口 `/dev/ttyUSB0`、独占网卡）物理特性截然不同，宿主依据 `manifest.toml` 中的 `exclusive_hardware` 字段自动选择对应状态机：

#### 策略 1：无状态 / TCP / 北向插件 — **Make-Before-Break 蓝绿无缝切换（零中断）**

```mermaid
sequenceDiagram
    autonumber
    participant Ops as 运维升级指令 (v1 -> v2)
    participant Sup as PluginSupervisor
    participant V1 as 插件进程 v1 (Active, epoch=10)
    participant V2 as 插件进程 v2 (新拉起)
    participant Core as ChannelStateStore / Forwarder

    Ops->>Sup: 上传新包 v2.ngpkg（验签 + SHA-256 校验通过）
    Note over V1,Core: v1 持续正常采集/转发，业务零感知
    Sup->>V2: 拉起 v2 独立子进程 + UDS Handshake
    Sup->>V2: ValidateConfig(当前全部关联通道配置)
    alt v2 启动或配置预检失败
        Sup->>V2: SIGTERM/SIGKILL 销毁 v2
        Sup-->>Ops: 返回 422/500 升级失败（v1 原封不动继续运行！）
    else v2 预检通过
        Sup->>V2: ConfigureChannel(slot_map, epoch=11) + ActivateChannel
        V2-->>Sup: ConnectionState = Connected (首轮连通就绪, 超时可配如 10s)
        Sup->>Core: 原子切换通道路由句柄 v1 -> v2 (递增 epoch=11, 撤回 epoch=10 写入权)
        Note over V2,Core: v2 正式接管采集与控制，无缝衔接！
        Sup->>V1: DrainChannel(deadline) -> Shutdown RPC -> 等待退出 -> unlink(v1.sock)
        Sup-->>Ops: 返回 200 升级成功（零业务中断）
    end
```

#### 策略 2：独占串口 / RS-485 / 独占硬件插件 — **Break-Before-Make 最小中断切换（含自动秒级回滚）**

对于 Modbus RTU / DLT645 / CJ/T188 等独占 `/dev/ttyUSB0` 的驱动，v1 和 v2 绝对无法同时打开同一串口。本方案通过**“v2 预热冷启动 → 瞬时交接硬件 → 失败秒级回切热待命的 v1”**，将业务中断压至 **~30–100 ms** 级别并保证回滚零风险：

```mermaid
sequenceDiagram
    autonumber
    participant Ops as 运维升级指令 (v1 -> v2)
    participant Sup as PluginSupervisor
    participant V1 as 串口驱动 v1 (持有 /dev/ttyUSB0)
    participant V2 as 串口驱动 v2 (Standby)

    Ops->>Sup: 上传新包 v2.ngpkg (manifest: exclusive_hardware = true)
    Sup->>V2: 1. 预热阶段：拉起 v2 + Handshake + ValidateConfig + ConfigureChannel (此时绝不打开串口，仅完成 SDK 预热)
    Note over V1: 整个预热期(可能数秒) v1 仍在正常轮询 RS-485，零中断！
    Sup->>V1: 2. 交接窗口开始：ReleaseHardware(channel_id, drain_deadline) 结束当前帧并 close(/dev/ttyUSB0)，进程保持热待命
    V1-->>Sup: HardwareReleased (串口 FD 已确认关闭, 耗时 ~20-50ms)
    Sup->>V2: 3. 立即接管：ActivateChannel(channel_id, epoch=11)
    alt v2 成功打开串口并进入 Connected
        V2-->>Sup: Connected (总中断窗仅 ~50-150ms)
        Sup->>V1: 4. 确认交接成功，Shutdown(v1) 优雅退出并回收内存
        Sup-->>Ops: 200 升级成功
    else v2 打开串口失败 / 首检崩溃 / 超时
        Sup->>V2: 立即 SIGKILL 清理 v2，确保串口释放
        Sup->>V1: 4b. 秒级回滚：ActivateChannel(channel_id, epoch=12) 重新接管串口！
        V1-->>Sup: Connected (v1 热进程毫秒级恢复采集)
        Sup-->>Ops: 返回升级失败并已自动回滚至 v1
    end
```

### 4.4 崩溃自愈、假活检测与物理控制安全栅栏

1. **双通道故障探测**：
   - **OS 进程死亡秒级感知**：看门狗 task 持续 `await child.wait()`，插件一旦 `SIGSEGV`/`SIGABRT`/cgroup OOM 退出，宿主在 **< 1 ms** 内获知退出码与信号（如 `SIGKILL` + cgroup `memory.events` `oom_kill > 0` 可精确标注为“插件触达内存上限被内核 OOM 终止”）；
   - **假活/死锁探测**：每 `5s` 发起一次轻量 `PluginControl.Ping`（超时 `2s`），连续 **3 次失败** 判定插件死锁，主动采集最后 64 行 `stderr` 诊断日志后强制 `SIGKILL` 并进入恢复流程。
2. **指数退避与熔断**：
   - 重启间隔序列：`1s → 2s → 5s → 10s → 30s`（叠加 ±20% 随机抖动）；
   - 若插件在 `5 分钟` 滑动窗口内连续崩溃 **≥ 5 次**，进入 `CircuitOpen` 熔断态，停止无限重启风暴，将关联通道所有点位标记 `Freshness::Stale`，并输出 Prometheus 指标 `ng_plugin_circuit_open{plugin_type="..."} = 1` 与结构化错误事件。
3. **重启后的拓扑重放与控制安全红线**：
   - 重启并握手成功后，宿主自动递增 `session_epoch` 并重放所有关联通道的 `ConfigureChannel` + `ActivateChannel`；
   - **绝对红线（与 `ControlSendPhase` 闭环联动）**：若插件崩溃瞬间正有一笔物理控制指令已落盘授权（`ControlSendPhase::OperateSent`）但尚未返回终态，宿主**绝对禁止自动向重启后的插件重放该控制指令**，必须将其标记为 `Indeterminate`，交由操作员现场核实后手工消除！

---

## 5. 完整 `.proto` 契约蓝图（`ng_gateway.plugin.v1`）

以下为结构清晰、字段编号预留合理、可直接通过 `tonic-build` 编译并演进的工业级契约蓝图（覆盖控制面、南向微批数据面、北向双向投递面及全部核心标量/质量/控制语义）：

```protobuf
syntax = "proto3";

package ng_gateway.plugin.v1;

option go_package = "github.com/ng-gateway/plugin-sdk-go/proto/v1;pluginv1";

// ============================================================================
// 1. 插件控制面与生命周期服务（所有南向/北向外部插件必须实现）
// ============================================================================
service PluginControl {
  // 连接 UDS 后的首条 RPC：验证一次性 Token、协议版本与能力集
  rpc Handshake(HandshakeRequest) returns (HandshakeResponse);

  // 可选：返回插件元信息与 UI Schema JSON（静态 manifest 优先，动态插件可补充）
  rpc Describe(DescribeRequest) returns (DescribeResponse);

  // 轻量活性心跳（看门狗每 5s 调用一次，连续 3 次超时判定假活）
  rpc Ping(PingRequest) returns (PingResponse);

  // 动态调整插件日志级别（联动网关 ScopedLogging）
  rpc SetLogLevel(SetLogLevelRequest) returns (SetLogLevelResponse);

  // 优雅退出整进程（所有通道/应用排空完毕后调用）
  rpc Shutdown(ShutdownRequest) returns (ShutdownResponse);

  // [Phase 2 预留] 协商启用 memfd + SCM_RIGHTS 无锁共享内存数据面
  rpc NegotiateDataPlane(NegotiateDataPlaneRequest) returns (NegotiateDataPlaneResponse);
}

message HandshakeRequest {
  uint32 host_protocol_version = 1;       // 当前固定为 1
  string host_version = 2;                // e.g. "0.5.0"
  bytes handshake_token = 3;              // 宿主通过 FD 3 注入的 32 字节一次性随机数
  repeated string supported_features = 4; // e.g. ["microbatch_v1", "shm_spsc_v1"]
}

message HandshakeResponse {
  uint32 plugin_protocol_version = 1;
  PluginKind kind = 2;
  string plugin_type = 3;                 // e.g. "acme-vendor-plc"
  string plugin_version = 4;              // e.g. "1.2.0"
  bool exclusive_hardware = 5;            // true => 串口/独占硬件，热升走 Break-Before-Make
  repeated string enabled_features = 6;   // 协商生效的特性列表
  uint32 max_batch_points = 7;            // 插件建议最大微批点数（如 1024）
}

enum PluginKind {
  PLUGIN_KIND_UNSPECIFIED = 0;
  PLUGIN_KIND_SOUTHWARD = 1;
  PLUGIN_KIND_NORTHWARD = 2;
}

message DescribeRequest {}
message DescribeResponse {
  string name = 1;
  string description = 2;
  bytes ui_schema_json = 3;               // UTF-8 DriverSchemas 或 PluginConfigSchemas JSON
}

message PingRequest {
  int64 host_monotonic_ms = 1;
}
message PingResponse {
  int64 plugin_monotonic_ms = 1;
  uint64 rss_bytes = 2;                   // 插件自报当前内存（辅助观测，权威以 cgroup 为准）
  uint32 active_channels = 3;
}

message SetLogLevelRequest {
  uint32 level = 1;                       // 0=OFF, 1=ERROR, 2=WARN, 3=INFO, 4=DEBUG, 5=TRACE
}
message SetLogLevelResponse {}

message ShutdownRequest {
  uint32 grace_timeout_ms = 1;            // 宿主等待退出的宽限时间（默认 3000ms）
}
message ShutdownResponse {}

message NegotiateDataPlaneRequest {
  string desired_mode = 1;                // "grpc_stream_v1" | "shm_spsc_v1"
  string aux_uds_path = 2;                // 用于传递 SCM_RIGHTS FD 的辅助 socket 路径
  uint32 ring_capacity_slots = 3;         // 必须为 2 的幂（如 65536）
}
message NegotiateDataPlaneResponse {
  string active_mode = 1;
  bool ready = 2;
}

// ============================================================================
// 2. 南向驱动服务（SouthwardService）
// ============================================================================
service SouthwardService {
  // 纯校验配置，不打开任何串口/Socket（蓝绿与串口热升预检阶段调用）
  rpc ValidateConfig(ValidateChannelConfigRequest) returns (ValidateConfigResponse);

  // 下发通道/设备/点位配置及 (point_id -> point_slot: u32) 紧凑映射表
  // 注意：ConfigureChannel 只编译采集计划与槽位索引，不主动打开独占硬件！
  rpc ConfigureChannel(ConfigureChannelRequest) returns (ConfigureChannelResponse);

  // 正式激活通道：建立 TCP 连接或打开串口，开始采集与状态上报
  rpc ActivateChannel(ActivateChannelRequest) returns (ActivateChannelResponse);

  // 仅释放独占硬件句柄（如关闭 /dev/ttyUSB0），保留进程与配置热待命以备秒级回滚
  rpc ReleaseHardware(ReleaseHardwareRequest) returns (ReleaseHardwareResponse);

  // 排空并彻底停止指定通道（移除通道配置与状态）
  rpc StopChannel(StopChannelRequest) returns (StopChannelResponse);

  // 核心高吞吐数据面：单通道双向微批流（含采集触发、微批样本、连接态变更与显式 Credit 流控）
  rpc StreamData(stream HostDataFrame) returns (stream PluginDataFrame);

  // 核心物理控制面：独立双向流，支持 SBO (Select -> Operate -> Terminate) 阶段性落盘授权！
  // 宿主在发出实际写指令前通过此流完成 ControlSendPhase 持久化，彻底防重放
  rpc ExecuteControl(stream ControlHostFrame) returns (stream ControlPluginFrame);

  // 低频投运浏览能力（如浏览设备节点树）
  rpc BrowseNodes(BrowseNodesRequest) returns (BrowseNodesResponse);
}

message ValidateChannelConfigRequest {
  int32 channel_id = 1;
  bytes channel_config_json = 2;          // 驱动特有连接配置 JSON
  repeated DeviceDefinition devices = 3;
}

message ValidateConfigResponse {
  bool valid = 1;
  repeated ValidationIssue issues = 2;
}

message ValidationIssue {
  string field_path = 1;
  string message = 2;
}

message DeviceDefinition {
  int32 device_id = 1;
  string device_name = 2;
  string device_type = 3;
  bytes driver_config_json = 4;
  repeated PointBinding points = 5;
  repeated ActionDefinition actions = 6;
}

message PointBinding {
  int32 point_id = 1;
  uint32 point_slot = 2;                  // 宿主分配的紧凑整数槽位，对齐 ChannelStateStore.local_slot！
  string point_key = 3;
  DataType wire_data_type = 4;
  AccessMode access_mode = 5;
  bytes driver_config_json = 6;           // 协议地址参数（如寄存器地址、NodeId、ObjectRef）
  DeadbandConfig deadband = 7;            // 可选边缘侧死区过滤（在插件内直接过滤无效抖动！）
}

message DeadbandConfig {
  enum Kind {
    DEADBAND_NONE = 0;
    DEADBAND_ABSOLUTE = 1;
    DEADBAND_PERCENT = 2;
  }
  Kind kind = 1;
  double threshold = 2;
  uint32 max_report_interval_ms = 3;      // 超过此间隔即使未越死区也强制上报一次心跳值
}

message ActionDefinition {
  int32 action_id = 1;
  string command = 2;
  bytes driver_config_json = 3;
}

message ConfigureChannelRequest {
  int32 channel_id = 1;
  uint64 config_epoch = 2;                // 宿主代次围栏，拒绝旧代次脏数据
  uint32 collection_period_ms = 3;        // 0 表示纯上报/订阅型通道
  uint32 batch_max_points = 4;            // 默认 1024
  uint32 batch_max_wait_ms = 5;           // 默认 10ms
  bytes channel_config_json = 6;
  repeated DeviceDefinition devices = 7;
}
message ConfigureChannelResponse {
  uint32 max_concurrent_collections = 1;  // 驱动声明自身并发能力（如串口=1，TCP=16）
}

message ActivateChannelRequest {
  int32 channel_id = 1;
  uint64 session_epoch = 2;
}
message ActivateChannelResponse {}

message ReleaseHardwareRequest {
  int32 channel_id = 1;
  uint32 drain_timeout_ms = 2;
}
message ReleaseHardwareResponse {
  bool hardware_closed = 1;
}

message StopChannelRequest {
  int32 channel_id = 1;
  uint32 drain_timeout_ms = 2;
}
message StopChannelResponse {}

// --- 南向高吞吐微批双向流帧 ---
message HostDataFrame {
  int32 channel_id = 1;
  oneof payload {
    StreamInit init = 2;                  // 首帧绑定 channel_id、epoch 与初始信用
    BatchCredit credit = 3;               // 宿主发放下一批流控信用
    CollectTrigger trigger = 4;           // 可选：由宿主调度器显式触发一次轮询
  }
}

message StreamInit {
  uint64 config_epoch = 1;
  uint64 session_epoch = 2;
  uint32 initial_credits = 3;             // 例如 32 批
}

message BatchCredit {
  uint64 ack_batch_seq = 1;
  uint32 grant_credits = 2;
}

message CollectTrigger {
  uint64 trigger_id = 1;
  uint32 deadline_ms = 2;
  repeated int32 device_ids = 3;          // 空表示全通道
}

message PluginDataFrame {
  int32 channel_id = 1;
  uint64 config_epoch = 2;
  uint64 session_epoch = 3;
  oneof payload {
    SampleBatch batch = 4;                // 高频微批样本（16-24B/点）
    ConnectionStateUpdate conn_state = 5; // 连接状态跃迁
    CollectResult collect_result = 6;     // 对应 CollectTrigger 的统计回执
  }
}

message SampleBatch {
  uint64 batch_seq = 1;
  int64 base_received_time_us = 2;        // 整批基准接收时间戳（Unix 微秒），各点只存增量！
  repeated SlotSample samples = 3;
  uint64 dropped_since_last_batch = 4;    // 插件侧因背压/死区丢弃计数（只读观测）
}

message SlotSample {
  fixed32 point_slot = 1;                 // 紧凑 4 字节槽位号，O(1) 直写 ChannelStateStore
  sint64 received_delta_us = 2;           // 相对 batch.base_received_time_us 的微秒差
  sint64 source_time_us = 3;              // 0 表示协议未提供源时间戳
  uint32 quality_flags = 4;               // bit0..1: Validity(0=Unknown,1=Good,2=Quest,3=Invalid)
                                          // bit2..3: UpdateKind(0=Obs,1=Freshness,2=SourceGap)
                                          // bit4: SourceTimeProvided; bit5: TestBit
  ScalarValue value = 5;                  // 对齐现网 NGValue 全部 15 种强类型
}

message ScalarValue {
  oneof kind {
    bool bool_val = 1;
    sint32 i32_val = 2;                   // 覆盖 i8 / i16 / i32（结合点位声明 DataType 精确还原）
    uint32 u32_val = 3;                   // 覆盖 u8 / u16 / u32
    sint64 i64_val = 4;
    uint64 u64_val = 5;
    bytes i128_be = 6;                    // 16 字节大端精确 i128
    float f32_val = 7;
    double f64_val = 8;
    string string_val = 9;
    bytes binary_val = 10;
    int64 timestamp_ms = 11;              // Unix ms，对应 NGValue::Timestamp
  }
}

enum DataType {
  DATA_TYPE_UNSPECIFIED = 0;
  DATA_TYPE_BOOLEAN = 1;
  DATA_TYPE_INT8 = 2;
  DATA_TYPE_UINT8 = 3;
  DATA_TYPE_INT16 = 4;
  DATA_TYPE_UINT16 = 5;
  DATA_TYPE_INT32 = 6;
  DATA_TYPE_UINT32 = 7;
  DATA_TYPE_INT64 = 8;
  DATA_TYPE_UINT64 = 9;
  DATA_TYPE_INT128 = 10;
  DATA_TYPE_FLOAT32 = 11;
  DATA_TYPE_FLOAT64 = 12;
  DATA_TYPE_STRING = 13;
  DATA_TYPE_BINARY = 14;
  DATA_TYPE_TIMESTAMP = 15;
}

enum AccessMode {
  ACCESS_MODE_UNSPECIFIED = 0;
  ACCESS_MODE_READ = 1;
  ACCESS_MODE_WRITE = 2;
  ACCESS_MODE_READ_WRITE = 3;
}

message ConnectionStateUpdate {
  enum Phase {
    PHASE_DISCONNECTED = 0;
    PHASE_CONNECTING = 1;
    PHASE_CONNECTED = 2;
    PHASE_RECONNECTING = 3;
    PHASE_FAILED = 4;
  }
  Phase phase = 1;
  string summary = 2;
  int64 changed_at_ms = 3;
}

message CollectResult {
  uint64 trigger_id = 1;
  uint32 sampled_points = 2;
  uint32 failed_points = 3;
  string error_summary = 4;
}

// --- 物理控制防重放双向流（保留 ng-gateway 工业级 ControlSendPhase 精华！） ---
message ControlHostFrame {
  oneof payload {
    ControlStartRequest start = 1;        // 首帧：发起写点或执行动作
    ControlPhaseGrant phase_grant = 2;    // 宿主落盘 SQLite phase_mask 后的发送许可
    ControlCancel cancel = 3;             // 宿主超时或取消信号
  }
}

message ControlStartRequest {
  string operation_id = 1;                // UUID
  int32 channel_id = 2;
  int32 device_id = 3;
  uint64 session_epoch = 4;
  uint32 deadline_ms = 5;
  oneof target {
    WritePointTarget write_point = 6;
    ExecuteActionTarget execute_action = 7;
  }
}

message WritePointTarget {
  int32 point_id = 1;
  uint32 point_slot = 2;
  ScalarValue value = 3;
}

message ExecuteActionTarget {
  int32 action_id = 1;
  string command = 2;
  bytes parameters_json = 3;
}

enum ControlSendPhase {
  CONTROL_SEND_PHASE_UNSPECIFIED = 0;
  CONTROL_SEND_PHASE_SELECT = 1;          // SBO 选择阶段发前授权
  CONTROL_SEND_PHASE_OPERATE = 2;         // 直接写或 SBO 执行阶段发前授权
  CONTROL_SEND_PHASE_CANCEL = 3;          // SBO 取消选择发前授权
}

message ControlPhaseGrant {
  ControlSendPhase phase = 1;
  bool granted = 2;                       // false 表示宿主拒绝或已过期，插件严禁写物理总线！
  string deny_reason = 3;
}

message ControlCancel {
  string reason = 1;
}

message ControlPluginFrame {
  oneof payload {
    ControlPhaseRequest request_phase = 1; // 插件向宿主请求发前持久授权（宿主写库后回 Grant）
    ControlTerminalOutcome outcome = 2;    // 终态回执
  }
}

message ControlPhaseRequest {
  ControlSendPhase phase = 1;
}

message ControlTerminalOutcome {
  enum Kind {
    OUTCOME_UNSPECIFIED = 0;
    OUTCOME_PROTOCOL_SUCCEEDED = 1;
    OUTCOME_SERVICE_ACCEPTED = 2;
    OUTCOME_PROTOCOL_REJECTED = 3;
    OUTCOME_NOT_SENT = 4;                  // 证明未到达总线写入边界
    OUTCOME_INDETERMINATE = 5;             // 已发未确认：宿主强制人工核销，严禁重放！
  }
  Kind kind = 1;
  string diagnostic = 2;                   // 截断 <= 160 字节
  bytes evidence_json = 3;
}

message BrowseNodesRequest {
  int32 channel_id = 1;
  string parent_node_id = 2;
  uint32 max_results = 3;
}
message BrowseNodesResponse {
  repeated BrowsedNode nodes = 1;
}
message BrowsedNode {
  string node_id = 1;
  string display_name = 2;
  bool is_folder = 3;
  DataType data_type = 4;
  bytes suggested_config_json = 5;
}

// ============================================================================
// 3. 北向插件服务（NorthwardService）
// ============================================================================
service NorthwardService {
  rpc ValidateConfig(ValidateAppConfigRequest) returns (ValidateConfigResponse);
  rpc ConfigureApp(ConfigureAppRequest) returns (ConfigureAppResponse);
  rpc ActivateApp(ActivateAppRequest) returns (ActivateAppResponse);
  rpc StopApp(StopAppRequest) returns (StopAppResponse);

  // 北向核心双向流：
  // - Host -> Plugin: 遥测/属性/设备上下线微批下发 + 控制响应回执 + ExtensionStore 响应
  // - Plugin -> Host: 投递确认回执 + 平台下发命令/写点事件 + 连接态更新 + ExtensionStore 读写请求
  rpc StreamDelivery(stream HostNorthwardFrame) returns (stream PluginNorthwardFrame);
}

message ValidateAppConfigRequest {
  int32 app_id = 1;
  bytes plugin_config_json = 2;
}
message ConfigureAppRequest {
  int32 app_id = 1;
  string app_name = 2;
  uint64 route_epoch = 3;
  bytes plugin_config_json = 4;
}
message ConfigureAppResponse {}
message ActivateAppRequest {
  int32 app_id = 1;
  uint64 instance_epoch = 2;
}
message ActivateAppResponse {}
message StopAppRequest {
  int32 app_id = 1;
  uint32 drain_timeout_ms = 2;
}
message StopAppResponse {}

message HostNorthwardFrame {
  int32 app_id = 1;
  oneof payload {
    DeliveryBatch delivery = 2;
    ExtensionStoreReply kv_reply = 3;
  }
}

message DeliveryBatch {
  uint64 delivery_seq = 1;
  uint64 instance_epoch = 2;
  uint32 deadline_ms = 3;
  repeated DeviceTelemetryPayload items = 4;
}

message DeviceTelemetryPayload {
  int32 device_id = 1;
  string device_name = 2;
  int64 timestamp_ms = 3;
  repeated NamedPointValue values = 4;
}

message NamedPointValue {
  string point_key = 1;
  uint32 quality_flags = 2;
  ScalarValue value = 3;
}

message PluginNorthwardFrame {
  int32 app_id = 1;
  oneof payload {
    DeliveryAck ack = 2;
    PlatformCommandEvent command = 3;
    ConnectionStateUpdate conn_state = 4;
    ExtensionStoreRequest kv_req = 5;
  }
}

message DeliveryAck {
  uint64 delivery_seq = 1;
  enum Status {
    ACK_OK_BROKER = 0;
    ACK_OK_FLUSHED = 1;
    ACK_RETRYABLE_ERR = 2;
    ACK_REJECTED_ERR = 3;
  }
  Status status = 2;
  string reason = 3;
}

message PlatformCommandEvent {
  string request_id = 1;
  int32 device_id = 2;
  string device_name = 3;
  string command_or_point_key = 4;
  bool is_write_point = 5;
  ScalarValue write_value = 6;
  bytes params_json = 7;
}

message ExtensionStoreRequest {
  uint64 req_id = 1;
  enum Op { GET = 0; SET = 1; DELETE = 2; }
  Op op = 2;
  string key = 3;
  bytes value_json = 4;
}
message ExtensionStoreReply {
  uint64 req_id = 1;
  bool found = 2;
  bytes value_json = 3;
  string error = 4;
}
```

### 5.1 错误语义映射表（gRPC `tonic::Status` → 网关内部错误）

| gRPC `Code` | 含义与宿主处理动作 |
|---|---|
| `OK` | 业务执行完成（控制拒绝/部分成功以 payload 内 `ControlTerminalOutcome.kind` 表达，不滥用传输错误） |
| `INVALID_ARGUMENT` / `FAILED_PRECONDITION` | 配置非法或状态不合法 → 立即透传给管理 API `400/422`，**不触发重试或重启** |
| `DEADLINE_EXCEEDED` | 超时 → 采集记录单次超时指标；物理控制若已发 `Operate` 授权则标记 `Indeterminate` |
| `RESOURCE_EXHAUSTED` | 插件内部限流/队列满 → 采集侧退避降速，北向侧计入背压丢弃/重试 |
| `UNAVAILABLE` / 流异常断开 (`EOF`/`RST`) | 传输断开或子进程崩溃 → 看门狗立即检查 `waitpid`，进入指数退避自愈流程 |
| `UNIMPLEMENTED` | 插件未实现某可选能力（如 `BrowseNodes`）→ 返回 `CapabilityNotSupported`，不影响主业务 |

---

# 下半篇：准入、配额、计费、生命周期“是否整块直接退役”终极原子级裁决

> **裁决总论（绝不和稀泥）**：
> - **准入（Admission）作为独立子系统**：**整块退役**（0 独立模块/0 `ByteBudget` 准入树/0 手写 `Decode`；保留极简 HTTP 并发信号量、防爆破限流、控制 `max_pending` 与入口字节截断，全数交由标准框架/OS 边界）。
> - **配额（Quota / UC-35 控制台 & 告警）作为独立产品功能**：**100% 整块彻底退役**（概念从产品、代码、SQLite 表、TOML 配置与前端 UI 中永久消失！）。
> - **计费（Accounting / ByteLease / Budget 逐字节微记账）**：**100% 整块彻底退役**（不仅毫无真实防 OOM 能力，更是导致 10+ 核心基础库 Fork、6.2k 行 SQLx 旁路读与热路径性能崩塌的第一总病灶！）。
> - **生命周期（Lifecycle）**：**不可整块退役，必须精准外科剥离**——切除其身上寄生的 `Shared<T>`/`AdmittedFuture`/`TaskSet`/`ByteBudget` 预留错误壳/AP 二进制日记/调试草稿计费触发器（削减 ~75% 冗余代码），**坚定保留 ~1,800–2,200 行真正关乎工业设备与人身安全的极简保命骨架**（`ProcessDeadline`、`ShutdownProgress`、`sd_notify` 真活性、`InstalledRun`、`ControlSendPhase` 防重放互斥、`StartPolicy` 代次隔离）。

---

## 6. 现网四大体系全量资产清点（源码级逐项核验，零遗漏）

在给出原子级裁决之前，先把现网散落在 **11 个 Rust Crate、10+ 个第三方 Fork、8 张专用 SQLite 表 + 35+ 计费触发器、154 个 TOML 键、160+ 条 HTTP 路由、以及 23 个前端文件** 中的全部构成模块彻底拉清单、摆到台面上：

### 6.1 后端代码与第三方 Fork 全量清点

| 体系归属 | 精确目录 / 文件路径 | 规模（LOC） | 核心内容与真实耦合 |
|---|---|---:|---|
| **计费 / 准入内核** | [`ng-gateway-runtime/src/{admission,allocation,execution.rs}`](../../../ng-gateway-runtime/src/admission/mod.rs) | ~4,800 | `ByteBudget`, `ByteLease`, `DataLease`, `Shared<T>`, `Buffer<T>`, `AdmittedFuture`, `BlockingWork`, `TaskSet`, `Output::Buffer`, `ProcessMemory` |
| **计费 / 准入 SDK & FFI** | [`ng-gateway-sdk/src/{admission,allocation,ffi/budget.rs,ffi/transport_meter.rs}`](../../../ng-gateway-sdk/src/ffi/budget.rs)、[`ng-gateway-native/src/{budget,transport_meter.rs}`](../../../ng-gateway-native/src/budget/mod.rs)、[`ng-gateway-plugin-runtime/`](../../../ng-gateway-plugin-runtime/src/budget.rs)、[`ng-gateway-compression/`](../../../ng-gateway-compression/src) | ~4,171 | SDK 重复拷贝的 `ByteBudget`/`TaskSet`、`NgHostBudget` 5 个跨 C ABI 回调、计费解压包装器 |
| **Web 入口准入 & 手写 JSON 计费解码** | [`ng-gateway-web/src/ingress/`](../../../ng-gateway-web/src/ingress/owner.rs)（含 `owner.rs` 2,032 行 + `decode/` 2,807 行）、[`static_ui/{quota,response_quota}.rs`](../../../ng-gateway-web/src/static_ui/response_quota.rs)、[`tls/quota.rs`](../../../ng-gateway-web/src/tls/quota.rs) | **6,369** | `RequestArrival`、`task_local! RENDER_OUTPUT`、废弃 `serde` 手写 120 个 DTO `Decode` 宏、16 个静态 UI 配额键 |
| **UC-35 配额控制台 & 2PC 持久化 & 资源告警** | [`ng-gateway-domain/src/domain/resource_quota/`](../../../ng-gateway-domain/src/domain/resource_quota/mod.rs)（32 文件 7,551 行）、[`common/src/settings/resource_quotas/mod.rs`](../../../ng-gateway-common/src/settings/resource_quotas/mod.rs)（604 行）、[`common/src/metrics/resource_quotas.rs`](../../../ng-gateway-common/src/metrics/resource_quotas.rs)（1,003 行）、[`repository/src/persistence/resource_quota.rs`](../../../ng-gateway-repository/src/persistence/resource_quota.rs)（922 行）、[`repository/src/app/queue_quota.rs`](../../../ng-gateway-repository/src/app/queue_quota.rs)（518 行）、[`repository/src/resource_alarm/`](../../../ng-gateway-repository/src/resource_alarm/mod.rs)（1,688 行）、[`core/src/quota_recovery.rs`](../../../ng-gateway-core/src/quota_recovery.rs)（230 行）、[`core/src/northward/alarm_monitor.rs`](../../../ng-gateway-core/src/northward/alarm_monitor.rs)（479 行）、[`web/src/api/boot/system/resource_quotas/`](../../../ng-gateway-web/src/api/boot/system/resource_quotas/mod.rs)（2,897 行）、[`domain/src/ports/{quota_alarm,quota_journal,runtime_quotas}.rs`](../../../ng-gateway-domain/src/ports/runtime_quotas.rs) | **17,814** | 32 个 `POLICY_SCOPES`、112 个 `QuotaKey`、160+ 条 HTTP 路由、TOML `flock`+SQLite 2PC 事务日志、每 1 秒读盘+全 `fsync` 写库闪存杀手 |
| **领域局部配额 & SQLite 字节账本** | [`core/src/{auth/{quota,session_quota},capability/quota,control/admission,engineering/quota_meter,southward/material_quota,southward/ingress/capacity,northward/bus/capacity}.rs`](../../../ng-gateway-core/src/control/admission.rs)、[`repository/src/commissioning/{storage,retirement}/`](../../../ng-gateway-repository/src/commissioning/retirement/mod.rs)、[`repository/src/writer/`](../../../ng-gateway-repository/src/writer/mod.rs) | **4,290** | `ControlAdmissionOwner`、`RetainedStateQuotaOwner`、`EventCapacity`、`commissioning_storage` 9 列账本、`SqliteWriter` 4 级队列 7 限额 |
| **生命周期与进程监督** | [`ng-gateway-app/src/{build.rs,run.rs,application/{deadline,notify,process,shutdown}}`](../../../ng-gateway-app/src/build.rs)、[`ng-gateway-bin/src/main.rs`](../../../ng-gateway-bin/src/main.rs)、[`ng-gateway-domain/src/lifecycle/`](../../../ng-gateway-domain/src/lifecycle/mod.rs)、[`ng-gateway-models/src/lifecycle.rs`](../../../ng-gateway-models/src/lifecycle.rs)、[`ng-gateway-core/src/{lifecycle.rs,southward/lifecycle.rs,network/ap_manager/journal.rs}`](../../../ng-gateway-core/src/southward/lifecycle.rs)、[`ng-gateway-web/src/middleware/lifecycle.rs`](../../../ng-gateway-web/src/middleware/lifecycle.rs) | **5,146** | **精华与毒瘤混居**：包含 `ProcessDeadline`/`ShutdownProgress`/`sd_notify`/`InstalledRun`/`require_ready`/`StartPolicy`，但也混入了 `bind_*_quota`、`Shared<AppProcess>`、AP 256B 二进制日记 |
| **专职配置膨胀与单测** | [`ng-gateway-domain/src/settings.rs`](../../../ng-gateway-domain/src/settings.rs)（4,350 行）+ `common/src/settings/control.rs`（1,372 行）+ 42 个专职 Rust 单测（10,633 行） | **16,355** | [`gateway.toml`](../../../gateway.toml#L1-L362) 195 个配置键中 **154 键（79.0%）**为配额/限额旋钮 |
| **前端配额与告警控制台** | [`ng-gateway-ui/apps/web-antd/src/views/maintenance/resource-quotas/`](../../../ng-gateway-ui/apps/web-antd/src/views/maintenance/resource-quotas/index.vue)（18 文件）+ [`api/core/resource-{quota,alarms}.ts`](../../../ng-gateway-ui/apps/web-antd/src/api/core/resource-quota.ts) + 前端单测 | **15,202** | 单 `quota-overview.vue` 2,137 行、`index.vue` 1,369 行、`quota-alarms.vue` 996 行、`quota-app-queue-editor.vue` 838 行、`recovery.vue` 281 行 |
| **受感染第三方 Fork（间接成本）** | `third-party/{tokio,triomphe,actix-http,h2,http_02,flate2,sqlx-sqlite,futures-intrusive,sea-orm}` + 7 个 `async-opcua-*` | **~573,000+** | 纯因 `ByteBudget`/`ByteLease`/`PreparedBlockingTask`/`AdmittedChannel` 锁死底层上游版本并引入 2026 RustSec CVE！ |

### 6.2 SQLite 表与触发器全量清点

| 来源文件 | 涉及表名 | 涉及触发器 / 约束 | 归属性质 |
|---|---|---|---|
| [`persistence/installation/resource_quota.rs`](../../../ng-gateway-repository/src/persistence/installation/resource_quota.rs#L8-L138) | `resource_quota_change`、`app_queue_quota_change`、`quota_alarm_rule`、`quota_alarm_rule_event`、`quota_alarm`、`quota_alarm_event`、`quota_alarm_app_sample`、`quota_alarm_app_history_budget`（**8 张表**） | `quota_alarm_seed_app_rules`、`quota_alarm_charge_app_history`、`quota_alarm_charge_app_rule_history`（**3 触发器**）+ 10 条默认规则种子 | **纯 UC-35 配额控制台 & 1s 写盘告警表** |
| [`persistence/installation/commissioning.sql#L364-L547`](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql#L364-L547) | `commissioning_storage`（9 列字节账本单例表） | **26 个 SQLite 触发器**（在草稿/源码/预览增删改时用硬编码魔数 `+256/+192/+160` 算逻辑字节） | **纯应用层磁盘字节微记账** |
| [`persistence/installation/control.rs#L52-L200`](../../../ng-gateway-repository/src/persistence/installation/control.rs#L52-L200) | `control_operation`（含 9 个行内配额列）+ `control_operation_capacity`（字节账本表）+ `control_operation_occupancy`（互斥表） | 34 个触发器中的**容量/字节计费触发器** vs **防重放/占用互斥约束** | **安全核与字节账本混在一起，必须手术分离** |
| [`persistence/installation/lifecycle.rs#L8-L24`](../../../ng-gateway-repository/src/persistence/installation/lifecycle.rs#L8-L24) | `gateway_run`（仅 2 槽，记录 `run_id`/`started_at_ms`/停机转发水位） | 无触发器，27 行干净代码 | **极简生命周期精华（可保留或更简）** |

### 6.3 HTTP API 路由全量清点

- **160+ 条配额变更路由**（[`resource_quotas/mod.rs#L169-L238`](../../../ng-gateway-web/src/api/boot/system/resource_quotas/mod.rs#L169-L238)）：`POLICY_SCOPES` 32 个域 × 5 条路由（`/catalog`、`/previews`、`/changes`、`/changes/{id}`、`/changes/by-request/{id}`）+ `/api/system/resource-quotas` + `/channels/{id}/retained-state` + `/apps/{id}/delivery-queue/{catalog,previews,changes,...}`；
- **6 条资源告警路由**（[`resource_quotas/alarms.rs#L27-L38`](../../../ng-gateway-web/src/api/boot/system/resource_quotas/alarms.rs#L27-L38)）：`/alarms`、`/alarms/archived-apps`、`/alarm-rules`、`/alarms/{id}/acknowledgements`、`/alarms/{id}/events`、`/alarm-rules/{id}/events`；
- **1 条进程生命周期观测路由**（[`system/mod.rs#L229-L231`](../../../ng-gateway-web/src/api/boot/system/mod.rs#L229-L231)）：`GET /api/system/lifecycle` + 公开探针 `health::configure`（[`ng-gateway-web/src/lib.rs#L675`](../../../ng-gateway-web/src/lib.rs#L675)）。

---

## 7. 终极原子级三档裁决总表（零和稀泥，逐项定生死）

```mermaid
flowchart LR
    subgraph Now["现网四大体系 (~74,147 LOC + 573k 受污染Fork)"]
        A1["计费 Accounting (~13k)"]
        A2["UC-35 配额控制台 & 告警 (~33k)"]
        A3["应用层准入与解码 (~12k)"]
        A4["生命周期与配置 (~16k)"]
    end

    subgraph T1["第一档：彻底退役 (100% 永久删除)"]
        D1["删 ByteBudget / ByteLease / NgHostBudget"]
        D2["删 32 Scope / 160+ 路由 / 15.2k 前端页"]
        D3["删 1s 刷盘告警 & 8张表 & 35+ 触发器"]
        D4["删 2,807行手写 JSON Decode & 2PC 日志"]
    end

    subgraph T2["第二档：交还 OS / 标准框架 (0 自研负担)"]
        O1["HTTP 限体/流控 -> axum + tower-http + hyper 1"]
        O2["内存/CPU/进程限额 -> systemd cgroups v2 + jemalloc"]
        O3["磁盘/缓存硬顶 -> SQLite PRAGMA max_page_count"]
        O4["并发/取消/跟踪 -> tokio_util TaskTracker + Semaphore"]
        O5["外部插件隔离 -> 独立进程 + 独立 cgroup Scope"]
    end

    subgraph T3["第三档：保留极简工业内核 (~1,800-2,200 LOC)"]
        K1["ProcessDeadline OS 线程死线 + sd_notify 真活性"]
        K2["ShutdownProgress 单向逆序关闭 + InstalledRun"]
        K3["ControlSendPhase 防重放 + Indeterminate + 互斥"]
        K4["有界通道背压 + 单页只读真实水位监控 + 软熔断"]
    end

    A1 --> T1
    A2 --> T1
    A3 --> T1
    A3 --> T2
    A4 --> T2
    A4 --> T3
```

---

### 第一档：【彻底退役 — 100% 删除，概念从产品、代码、DB、配置、UI 中永久消失】

> 本档条目属于“Profile A 微内核幻觉”及其次生肿瘤，**无任何替代保留必要**。彻底删除后不仅**零业务能力倒退**，反而消除假阳性拒绝服务、闪存写放大、性能损耗与 10+ 底层 Fork 锁死。

| # | 原子能力项 | 精确删除清单（文件 / 目录 / 表 / 路由 / 配置键） | 为何 100% 删除零业务倒退？ |
|---|---|---|---|
| **R-01** | **全链路逐字节租赁内核 (`ByteBudget` / `ByteLease` / `DataLease` / `Shared<T>` / `Buffer<T>` / `Output::Buffer`)** | • `ng-gateway-runtime/src/{admission/,allocation/,execution.rs}`<br/>• `ng-gateway-sdk/src/{admission/,allocation/,ffi/budget.rs,ffi/transport_meter.rs}`<br/>• `ng-gateway-native/src/{budget/,transport_meter.rs}`<br/>• `ng-gateway-plugin-runtime/`（整个 crate 删除！）<br/>• `ng-gateway-models/src/sample/mod.rs` 的 `RetainedBacking` 与 `retained_heap_bytes()`<br/>• `gateway.toml`: `managed_bytes`, `storage_bytes` | `ByteBudget` 根本看不到 jemalloc 碎片/tcache、SQLite C 堆页缓存、TLS/C SDK 堆和 mmap 内存，与真实 RSS 严重脱节；反而引入 `Arc` 32B 精确退额心智税、全局 CAS 乒乓与 `try_reserve_exact` 抖动。 |
| **R-02** | **UC-35「32 域 / 112 键」资源配额控制台与 160+ 条 HTTP 路由** | • `ng-gateway-domain/src/domain/resource_quota/`（全部 32 文件 7,551 LOC）<br/>• `ng-gateway-domain/src/ports/{runtime_quotas.rs,quota_journal.rs}`<br/>• `ng-gateway-web/src/api/boot/system/resource_quotas/`（全部 4 文件 2,897 LOC）<br/>• `ng-gateway-common/src/metrics/resource_quotas.rs`（1,003 LOC）<br/>• `ng-gateway-app/src/build.rs#L172-L188` 全部 5 次 `bind_*_quota` 与 `confirm_quota_startup`<br/>• 160+ HTTP 路由全数移除 | 现场 OT 工程师从不需要、也不应在线调节 `WebUiResponseQuotaKey::max_conditional_header_bytes` 或 `EngineeringComparisonQuotaKey::max_comparison_work` 等 112 个内部实现常量；调错反而自锁管理面。 |
| **R-03** | **TOML 2PC 分布式事务变更日志与重启恢复对账机** | • `ng-gateway-common/src/settings/resource_quotas/mod.rs`（604 LOC）<br/>• `ng-gateway-repository/src/persistence/resource_quota.rs`（922 LOC）<br/>• `ng-gateway-repository/src/app/queue_quota.rs`（518 LOC）<br/>• `ng-gateway-core/src/quota_recovery.rs`（230 LOC）<br/>• SQLite 表：`resource_quota_change`、`app_queue_quota_change` | 修改一个配置整数不需要跨 `gateway.toml` + SQLite 跑两阶段提交 + 崩溃对账机；极少数运维上限（≤10 个）改由标准单文件原子写入或随实体（如 App）配置直接落 SQLite。 |
| **R-04** | **每秒读盘 + 全 `fsync` 刷盘的 SQLite 内置资源告警引擎（闪存杀手）** | • `ng-gateway-core/src/northward/alarm_monitor.rs`（479 LOC）<br/>• `ng-gateway-repository/src/resource_alarm/`（全部 1,688 LOC）<br/>• `ng-gateway-domain/src/domain/resource_alarm.rs`、`ports/quota_alarm.rs`<br/>• SQLite 表：`quota_alarm_rule`、`quota_alarm_rule_event`、`quota_alarm`、`quota_alarm_event`、`quota_alarm_app_sample`、`quota_alarm_app_history_budget` + 3 个触发器 | 现网空闲每秒扣 16 MiB 读 `gateway.toml` 算 SHA-256 + 每秒全 `fsync` 写 SQLite（3,153 万次/年毁 eMMC！），且在网关里重造了半套简陋版 Alertmanager；退役后直接延长工控机硬件寿命并解放单写锁。 |
| **R-05** | **15,202 行前端配额/告警/恢复控制台页面** | • `ng-gateway-ui/apps/web-antd/src/views/maintenance/resource-quotas/`（全部 18 文件，含 `quota-overview.vue`、`index.vue`、`recovery.vue`、`quota-alarms.vue`、`quota-app-queue-editor.vue` 等）<br/>• `ng-gateway-ui/apps/web-antd/src/api/core/resource-quota.ts`、`resource-alarms.ts`<br/>• 对应前端单测与菜单项 | 以 1 张简洁清晰的只读「系统健康与资源水位」监控页（~600–1,000 LOC）彻底取代，运维可读性提升一个量级。 |
| **R-06** | **Web 2,807 行手写 JSON 字节计费 `Decode` 层与 `task_local! RENDER_OUTPUT`** | • `ng-gateway-web/src/ingress/decode/`（全部 2,807 LOC，120 个手写 DTO 宏）<br/>• `ng-gateway-web/src/ingress/owner.rs`（2,032 LOC）<br/>• `ng-gateway-web/src/static_ui/{quota.rs,response_quota.rs}`、`tls/quota.rs` | 入口已有物理 Body 字节硬截断（如 1 MiB），直接回归标准 `serde::Deserialize` 派生宏，新增接口字段工作量直降 80%。 |
| **R-07** | **SQLite 逻辑字节账本表与 35+ 字节计费触发器** | • `commissioning.sql` 中 `commissioning_storage` 表与 **26 个计费触发器**、`commissioning/storage/` 的 `min(max/8, 1 MiB)` 公式、`commissioning/retirement/history_cost.rs`<br/>• `installation/control.rs` 中 `control_operation_capacity` 表、相关字节账本触发器与 `control_operation` 表上 9 个冗余行内配额列（`max_footprints`..`remaining_bytes`） | 逻辑字节触发器用硬编码魔数估算行大小，不反映真实 SQLite B-Tree 页占用与空闲页，且每次写入严重拖慢吞吐；数据库体积上限由 `PRAGMA max_page_count` 物理兜底。 |
| **R-08** | **子系统独立字节配额账本与北向队列在线双代次热切换** | • `core/src/southward/ingress/capacity.rs`（`RetainedStateQuotaOwner` / `ChannelRetainedBudget`）<br/>• `core/src/southward/material_quota.rs`、`capability/quota.rs`、`engineering/quota_meter.rs`<br/>• `core/src/auth/{quota.rs,session_quota.rs}`（配额快照发布壳）<br/>• `core/src/northward/bus/capacity.rs`（`EventCapacity` 与在线热换队列双代次排空状态机） | 点位槽位按配置天然有界；修改单个北向 App 的队列容量直接重启该单个 App（耗时毫秒级）生效，无需为极低频变更维护复杂双代次队列热换状态机。 |
| **R-09** | **140+ 个过度细化的 `gateway.toml` 微观限额旋钮** | • [`gateway.toml`](../../../gateway.toml#L1-L362) 中 `general.{runtime,capabilities,commissioning,engineering,native_libraries,control,control.broker,revocation,southward,northward}`、`web.authentication`、`db.sqlite.writer` 下约 140 个内部常数旋钮（如 `max_comparison_work`, `max_source_work`, `completion_work`, `max_ws_tickets_per_session`, `max_footprints`, `max_binding_bytes` 等） | 全部收敛为经过压测验证的**代码内部安全常量**；`gateway.toml` 仅保留 ≤12–15 个现场运维真正需要理解的直觉参数（见第 8 节）。 |
| **R-10** | **AP 热点 256B 手写二进制崩溃日记** | • `ng-gateway-core/src/network/ap_manager/journal.rs`（魔数 `NGAPSJ01` + `FileId(dev,ino)` + `PathBuf` 字节租赁） | 本机 `hostapd`/`dnsmasq` 启停由 `systemd` 作为声明式权威，查 `systemctl is-active` 即可幂等收敛（且随 `ng-netd` 伴生工具独立瘦身）。 |

---

### 第二档：【退役自研实现 — 直接交还 OS / 标准框架原生能力】

> 本档解决的**确实是真实存在的工程问题**（防大包、防 OOM、防磁盘打爆、防协程泄漏、防压缩炸弹），但现网**重造了侵入极深的自研轮子并污染了 10+ 第三方 Fork**。正确做法是**彻底删除自研实现，100% 交还给 Linux 内核、systemd、jemalloc、SQLite、Tokio 与 Tower/Axum 原生能力**！

| # | 真实工程问题 | 退役的现网自研实现（删除） | 交还的 OS / 标准框架原生能力（目标态） |
|---|---|---|---|
| **O-01** | **HTTP 请求体 / JSON 大小限制与连接慢速攻击防护** | 删 `third-party/{actix-http,h2,http_02}` 3 个 Fork + 2,032 行 `ingress/owner.rs` + 2,807 行 `decode/` | 迁至上游 **`axum 0.8 + hyper 1.x + tower-http 0.6`**：<br/>• `DefaultBodyLimit::max(2 * 1024 * 1024)`（上传专用路由覆写为 64 MiB）<br/>• `tower::limit::ConcurrencyLimitLayer::new(64)`（重型导入路由单独限流 4）<br/>• `tower_http::timeout::TimeoutLayer` + `hyper` 原生 HTTP/2 `max_concurrent_streams` / `initial_window_size` / header 读取超时 |
| **O-02** | **进程级内存硬顶、防 RSS 碎片膨胀与外部插件防 OOM 波及** | 删 `ProcessMemory`、`ByteBudget`、`NativeImageLimits`、`ManuallyDrop<Library>` 内存永驻妥协 | **Linux `systemd` cgroups v2 + `tikv-jemallocator` 生产调优**：<br/>• `ng-gateway.service` 补齐：`MemoryAccounting=true`、`MemoryHigh=768M`、`MemoryMax=1G`、`MemorySwapMax=0`、`TasksMax=256`、`LimitNOFILE=65535`、`Delegate=yes`<br/>• 外部插件独立子 cgroup：`MemoryMax=128M..256M`（OOM 仅杀插件进程）<br/>• `jemalloc` 编译参数：`_rjem_malloc_conf = b"background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0\0"`（1 秒主动归还脏页，杜绝容器/边缘机虚高 RSS！） |
| **O-03** | **SQLite 磁盘体积硬顶、页缓存上限与连接池简化** | 删 `third-party/{sqlx-sqlite,futures-intrusive,sea-orm}` 3 个 Fork + `SqliteWriter` 4 级队列 7 限额 + `commissioning_storage` 26 触发器 + 连接池 5 秒强杀 | **回归上游官方 `sea-orm` + `sqlx-sqlite` + SQLite 原生 PRAGMA**：<br/>• `PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;`（或按需 `NORMAL`）<br/>• `PRAGMA max_page_count = <max_db_mb * 256>;`（如 512 MiB 硬顶，物理防打爆磁盘！）<br/>• `PRAGMA cache_size = -4000;`（严格封顶每连接 4 MiB 页缓存）<br/>• `PRAGMA mmap_size = 0;`（禁止隐式虚拟内存失控）<br/>• `PRAGMA auto_vacuum = INCREMENTAL;` + 低频（每小时）`DELETE ... WHERE expires_ms < ? LIMIT 500` + `PRAGMA incremental_vacuum(100)`<br/>• 单写连接池 `max_connections(1)` + 高/低优两条标准有界 `mpsc`（~120 行） |
| **O-04** | **结构化并发任务跟踪、层级取消与阻塞线程池隔离** | 删 `third-party/{tokio,triomphe}` 2 个 Fork + `TaskSet` 线性扫描数组 + `AdmittedFuture` + `BlockingWork` + `PreparedBlockingTask` | **回归上游官方 `tokio` + `std::sync::Arc` + `tokio-util`**：<br/>• 层级取消：`tokio_util::sync::CancellationToken`（`root.child_token()`）<br/>• 任务跟踪：`tokio_util::task::TaskTracker`（`spawn` / `close` / `wait`）<br/>• 阻塞限流：1 个 `Arc<tokio::sync::Semaphore>` + 标准 `tokio::task::spawn_blocking`（~30 行） |
| **O-05** | **压缩导入/导出防 Zip Bomb** | 删 `ng-gateway-compression` 整 crate + `third-party/flate2` Fork | 官方上游 `flate2` / `zstd` + 标准库 `std::io::Read::take(max_decompressed_bytes + 1)`，超 1 字节立即报错中止，0 Fork！ |
| **O-06** | **协议解码防恶意畸形超大包** | 删 7 个 `third-party/async-opcua-*` 中对 `ng-gateway-runtime` 的 `ByteBudget`/`AdmittedClone` 入侵 | 全部使用各协议原生硬限：OPC UA 官方 `DecodingOptions { max_message_size, max_array_length, max_string_length, max_byte_string_length, max_chunk_count }`；Modbus/S7/IEC104/IEC61850 在读帧头长度处直接硬截断 `len <= PROTOCOL_MAX_FRAME`。 |
| **O-07** | **资源告警规则编排、静默与历史审计** | 删 `resource_alarm/` 1,688 行 + 6 张告警表 + 996 行前端 `quota-alarms.vue` | 标准 `/metrics`（Prometheus）暴露真实 OS/jemalloc/cgroup/SQLite/队列/插件指标，对接外部 Prometheus + Alertmanager；网关本机仅在内存保留最近 100 条状态跃迁健康事件供 Web UI 快速诊断。 |

---

### 第三档：【不可退役、必须保留极简工业内核（剥离一切配额/计费外壳）】

> 这些是**真正保命的工业控制与边缘系统工程精华**，绝不能“连孩子带洗澡水一起倒掉”。但全部需要做**外科去污**——剔除寄生在其中的 `ByteBudget`、`Shared<T>`、`AdmittedFuture`、`bind_*_quota` 后，总代码量收敛至 **~1,800–2,200 LOC**！

| # | 必须保留的极简工业内核 | 现网核心源码位置 | 去污手术要点（删什么 / 留什么） | 目标规模 |
|---|---|---|---|---:|
| **K-01** | **独立 OS 线程启停死线兜底 (`ProcessDeadline`)** | [`ng-gateway-app/src/application/deadline/mod.rs#L1-L188`](../../../ng-gateway-app/src/application/deadline/mod.rs#L1-L188)、[`ng-gateway-bin/src/main.rs#L131-L152`](../../../ng-gateway-bin/src/main.rs#L131-L152) | 纯 `std::thread` + `Condvar`，几乎零污染；原样保留（启动超期 exit 70、停机超期 exit 71，防 Tokio/驱动死锁导致网关僵死）。 | ~180 LOC |
| **K-02** | **单向逆序排空关闭链 (`ShutdownProgress`) + `sd_notify` 真业务活性探针** | [`ng-gateway-app/src/application/shutdown/mod.rs#L75-L215`](../../../ng-gateway-app/src/application/shutdown/mod.rs#L75-L215)、[`process/mod.rs#L569-L598`](../../../ng-gateway-app/src/application/process/mod.rs#L569-L598)、[`notify.rs`](../../../ng-gateway-app/src/application/notify.rs) | 删除 `ByteBudget` 预留的 `ApplicationShutdownFailure`、`Shared<AppProcess>`、`AdmittedFuture`；用 `CancellationToken` + `TaskTracker` 驱动严格逆序：`停Web入站 → 停南向采集&外部插件 → 排空北向 → 关SQLite → 刷盘关日志`；保留 `sd_notify(READY/STOPPING/WATCHDOG)` + 三链路真响应检查。 | ~450 LOC |
| **K-03** | **上次运行崩溃感知 (`InstalledRun`) & `InstallationLock` 文件锁** | [`ng-gateway-app/src/run.rs#L1-L156`](../../../ng-gateway-app/src/run.rs#L1-L156)、[`installation/lifecycle.rs`](../../../ng-gateway-repository/src/persistence/installation/lifecycle.rs) | 保留启动即感知上次是否异常断电/OOM 崩溃的能力及数据目录防双开文件锁；移除其中无关的字节租赁字段。 | ~180 LOC |
| **K-04** | **Web 就绪门控中间件 (`require_ready`)** | [`ng-gateway-web/src/middleware/lifecycle.rs#L1-L30`](../../../ng-gateway-web/src/middleware/lifecycle.rs#L1-L30) | 剥离 `Shared<dyn ApplicationReadiness>` 与 `ByteBudget`，替换为 1 个 `Arc<AtomicBool>`，启动未就绪或开始停机时对业务接口秒返 `503 Service Unavailable`（放行 `/health/live`）。 | ~25 LOC |
| **K-05** | **两阶段启动 (`StartPolicy`) 与南向通道代次隔离 (`config_epoch` / `session_epoch`)** | [`ng-gateway-core/src/lifecycle.rs#L1-L32`](../../../ng-gateway-core/src/lifecycle.rs#L1-L32)、[`ng-gateway-core/src/southward/lifecycle.rs#L107-L150`](../../../ng-gateway-core/src/southward/lifecycle.rs#L107-L150) | 保留先同步撤回旧代次写入权再按总 deadline 排空停驱的设计，防止旧驱动或热升旧进程延迟回报污染新配置态；移除配额壳。 | ~150 LOC |
| **K-06** | **物理控制不可重放授权位 (`ControlSendPhase`) + `Indeterminate` 栅栏 + 目标互斥 + 并发信号量** | [`ng-gateway-models/src/control/phase.rs`](../../../ng-gateway-models/src/control/phase.rs)、[`ng-gateway-sdk/src/control.rs#L139-L170`](../../../ng-gateway-sdk/src/control.rs#L139-L170)、[`ng-gateway-core/src/control/mod.rs`](../../../ng-gateway-core/src/control/mod.rs) | **工业安全绝对红线！** 100% 保留发前落盘不可逆 `phase_mask`、崩溃/超时标 `Indeterminate` 禁重放须人工确认、同目标并发互斥锁、`RequestId` 幂等，以及 1 个极简 `Semaphore(control_max_pending)`；**剥离** `ControlAdmissionOwner` 里的字节配额热更、9 个行内配额列与 `control_operation_capacity` 触发器。 | ~400 LOC（仅统计安全控制骨架） |
| **K-07** | **数据面有界通道自然背压与采集并发限制** | `NGCollector` 信号量 + 每北向 App 固定容量 `mpsc::channel(cap)` | 保留固定容量有界通道 + `DropOldest`/最新值覆写 + 慢 App 隔离与只读 `queue_depth` / `dropped_total` 指标；彻底删除三重重叠内存账本。 | ~150 LOC |
| **K-08** | **认证防爆破限流与基本连接/会话上限** | [`ng-gateway-core/src/auth/rate.rs`](../../../ng-gateway-core/src/auth/rate.rs) | 保留并修复为 `(client_ip, username)` 双键令牌桶（根治现网单包/30s 全局锁死管理员缺陷），配合合理的单值常量上限（如最大活跃会话 4096、单点值上限 64 KiB），不再暴露 32 套配额编辑接口。 | ~150 LOC |
| **K-09** | **只读真实运行水位监控 API + 两级真实内存/磁盘软熔断** | 替代 `GET /api/system/lifecycle` + `resource-quotas`（新增简洁 `GET /api/system/runtime-status` + `/health/live` + `/health/ready`） | **极简 200 行真实水位守卫（借鉴 Envoy Overload Manager）**：每 5 秒纯内存采样 `tikv-jemalloc-ctl` (`allocated`/`resident`) + `/sys/fs/cgroup/memory.current` + `statvfs` 磁盘剩余 + SQLite 文件大小 + 通道/队列/外部插件状态（**0 SQLite 周期写入！**）；达 75% Warning 拒重型导入，达 90% Critical 触发 `jemalloc arena.purge` + 非关键遥测积极丢旧，绝不误杀控制查询与健康探针。 | ~250 LOC |

### 7.1 四大体系“彻底退役 vs 交还 OS/框架 vs 保留内核”精准统计

| 维度 | 现网规模 | 彻底退役 + 交还原生（削减） | 保留极简工业内核（目标） | 瘦身幅度 |
|---|---:|---:|---:|---:|
| **专职一阶后端 Rust 代码** | 42,590 LOC | **-40,590 LOC** | **~2,000 LOC** | **↓ 95.3%** |
| **专职前端控制台代码 (`ng-gateway-ui`)** | 15,202 LOC | **-14,400 LOC** | **~800 LOC**（1 页只读真实水位面板） | **↓ 94.7%** |
| **专职 Rust 单测（脆弱逐字节退额测试）** | 10,633 LOC | **-9,800 LOC** | **~800 LOC**（聚焦停机/控制安全/真实水位压测） | **↓ 92.5%** |
| **`gateway.toml` 限额/配额旋钮** | 154 键 | **-142 键** | **≤ 12 键** | **↓ 92.2%** |
| **SQLite 专用配额/告警/账本表与触发器** | 10 张表 / 35+ 触发器 | **-9 张表 / -35+ 触发器** | **1 张极简 `gateway_run`**（+ 保留干净的 `control_operation` 核心安全表） | **↓ 90% / ↓ 100%** |
| **HTTP 配额与告警管理路由** | 166+ 条 | **-164 条** | **2–3 条**（`/health/*`, `/api/system/runtime-status`） | **↓ 98.5%** |
| **受感染第三方基础库 Fork** | 10+ Crate (~573k LOC) | **-10+ Crate（100% 回归上游）** | **0 个** | **↓ 100%** |

---

## 8. 直白回答核心疑问：整块退役后，网关会不会 OOM、被打垮或停机失败？

这是做出“整块退役准入/配额/计费”拍板前最关键的工程拷问。我们用**最严苛的工业现场故障注入场景**，逐一对比“现网复杂记账帝国”与“退役后的五层正交防护”，给出 100% 令人安心的工程证明：

### 拷问 1：“把准入、配额、计费整块退役后，网关会不会 OOM 甚至把工控机整机拖死？”

**直白结论：不仅不会，反而比现网安全一个数量级！**
- **戳破现网幻觉**：现网虽然写了 7.4 万行 `ByteBudget`，但 [`ng-gateway.service`](../../../deploy/linux/systemd/ng-gateway.service#L1-L48) **没有设 `MemoryMax`**、[`sqlite.rs`](../../../ng-gateway-storage/src/sql/sqlite.rs#L112-L163) **没有设 `PRAGMA cache_size` 和 `max_page_count`**、`jemalloc` **没有开 `background_thread`/`dirty_decay_ms`**、且 14 个 `cdylib` 共享同进程——只要 C 协议库/SQLite 页缓存/jemalloc 脏页暴涨，现网照样直接触发全局 OOM 把工控机拖垮！
- **退役后的 4 道真实物理+应用防线（逐层封死 OOM 路径）**：
  1. **源头常量有界**：南向点位状态槽位由配置点数静态决定（`SoA + Seqlock` 下 **10 万点常驻仅 ~5–6 MB**！单点字符串/二进制值在解码入口硬截断 ≤64 KiB）；每个北向 App 只有 1 条固定容量有界 `mpsc`（如默认 4,096 条，满则 `DropOldest` 覆盖旧遥测，绝不无限堆积）；
  2. **分配器主动归还**：Linux `tikv-jemallocator` 开启 `background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0`，突发大请求（如导入 50MB SCD 文件）释放后 **1 秒内**将物理内存归还 OS，杜绝虚高 RSS；
  3. **应用层两级真实水位自保护（Envoy Overload Manager 模式）**：每 5 秒读取真实的 `jemalloc resident` + `cgroup memory.current`——超过 `MemoryHigh` 的 **75%** 拒绝重型导入/导出等非核心大内存操作；超过 **90%** 主动调用 `jemalloc arena.purge` + 遥测积极丢旧，把内存压回安全区；
  4. **Linux 内核 cgroups v2 物理硬兜底**：
     - **外部第三方插件**：运行在各自独立子 cgroup（如 `MemoryMax=256M`），即使闭源 C SDK 死循环 `malloc`，内核 **只杀该单个插件进程**，主网关与所有其他协议采集 0 毫秒中断！
     - **主网关进程**：`ng-gateway.service` 配 `MemoryHigh=768M`（内核主动节流回收）、`MemoryMax=1G`、`MemorySwapMax=0`、`Restart=on-failure`、`RestartSec=2`——万一遭遇极端未知泄漏触顶，内核精准杀掉网关并在 2 秒内干净拉起，**绝对不可能拖垮工控机 OS 及相邻关键进程**，且重启后凭 `InstalledRun` 识别异常退出、凭 `Indeterminate` 栅栏保证物理控制绝不误重放！

### 拷问 2：“没有了 2,032 行 `ingress/owner.rs` 和 2,807 行手写 JSON `Decode`，会不会被恶意超大请求、Slowloris、Zip Bomb 或畸形报文打垮？”

**直白结论：100% 不会，且防护边界更靠前、更省 CPU！**

| 恶意攻击向量 | 退役后的防线与内存消耗证明 | 相比现网的改进 |
|---|---|---|
| **10 GiB 超大 HTTP JSON / 文件上传** | `axum` / `tower-http` 的 `RequestBodyLimitLayer`（普通 API 默认 2 MiB，插件/导入接口 64 MiB）在读取 `Content-Length` 或流式读到 `limit + 1` 字节瞬间直接返回 `413 Payload Too Large` 并断开。**内存上限严格 O(单包上限 × 并发 Semaphore)**，如 `2 MiB × 64` 理论峰值且受真实水位限制。 | 彻底告别现网 `input.len() * 10 + 4096`（1 MiB 包虚扣 10 MiB 引发假阳性 429）与 2,807 行手写解码维护地狱！ |
| **HTTP Slowloris / 1 GiB Brotli / 请求走私** | 卸载本地冻结的 `actix-http 3.20.1` Fork（含 3 个 2026 RustSec 高危 CVE！），全面使用持续获得安全补丁的上游 `hyper 1.x + axum 0.8 + tower-http` + 连接级超时 + 并发连接上限 `max_connections(256)`。 | **反而直接堵住了现网 3 个真实的 2026 远程 DoS/OOM CVE！** |
| **Zip Bomb / 恶意超大 `.ngpkg` / Excel 炸弹** | 解压器使用标准 `flate2`/`zstd` + `std::io::Read::take(MAX_DECOMPRESSED + 1)`；重型导入接口单独套 `Semaphore(4)` 限制并发数；单文件流式落临时盘校验。 | 零 `flate2` Fork，内存恒定在几十 KB 流式缓冲，绝不爆堆。 |
| **SQLite 磁盘塞爆攻击（狂刷日志/草稿/控制记录）** | `PRAGMA max_page_count = <max_db_mb * 256>`（如 512 MiB）由 SQLite 引擎在磁盘物理页分配层硬拦截，触顶立刻返回 `SQLITE_FULL`；叠加低频 `LIMIT 500` TTL 归档清理（永不删活跃与 `Indeterminate` 控制记录）+ 彻底删除每 1 秒刷盘的告警循环。 | 现网根本没配 `max_page_count`，反而自己每秒疯狂写盘；新方案既物理封顶磁盘、又保护 eMMC 寿命！ |
| **南向畸形工业协议帧（如声明长度 4 GiB 的伪造包）** | 所有协议解码器在读完固定长度帧头后、分配 `Vec` 前，直接硬校验 `frame_len <= PROTOCOL_MAX_FRAME`（OPC UA 用官方 `DecodingOptions`），超限即关闭该连接重试。 | 无需侵入 7 个 `async-opcua-*` crate 给每个 `Variant` 挂 `ByteLease`。 |
| **登录暴力破解 / 账号锁死 DoS** | 保留并修复登录限流为 `(client_ip, username)` 双键令牌桶 + 固定容量 LRU 桶（如 4,096 槽位，满则驱逐最久未用）。 | 根治现网仅按 `username` 限流导致外部 1 包/30s 永久锁死管理员的漏洞。 |

### 拷问 3：“精简生命周期后，会不会出现优雅停机失败、任务泄漏或数据库/物理控制损坏？”

**直白结论：确定性与数据完整性高于现网，且代码量减少 70%！**

```mermaid
sequenceDiagram
    autonumber
    participant Sys as systemd (SIGTERM)
    participant DL as ProcessDeadline (独立 OS 线程, 60s)
    participant App as AppLifecycle (CancellationToken + TaskTracker)
    participant Web as Axum Web Server
    participant Core as Gateway Core & 外部插件
    participant DB as SQLite (WAL + FULL)
    participant Log as 异步日志刷盘线程

    Sys->>App: 发送 SIGTERM
    App->>DL: 激活不可续期 Shutdown 死线 (60s -> 超时直接 exit 71)
    App->>App: 置 ready=false (require_ready 立即 503) + sd_notify(STOPPING=1)
    App->>Web: 1. 停止 Accept，等待在途 HTTP/WS 排空 (子预算如 10s)
    Web-->>App: Web TaskTracker 归零
    App->>Core: 2. 同步递增全通道 config_epoch 撤回入站权，通知内置驱动 stop() 与外部插件 Drain/Shutdown (子预算 20s)
    Core->>Core: 排空北向在途投递队列，在途控制未决则落盘标 Indeterminate
    Core-->>App: Gateway TaskTracker 归零 (外部插件超时 SIGTERM->SIGKILL)
    App->>DB: 3. 确认无任何活跃读写者后关闭 SQLite 连接池 (WAL checkpoint)
    DB-->>App: DB 干净关闭
    App->>Log: 4. 关闭日志通道并等待最后一批日志 flush 到盘 + 写 .last-exit.json
    Log-->>App: 日志线程退出
    App->>DL: 5. 解除死线，返回 exit 0
```

- **为什么绝对不会卡死？** 即使某个外部插件 C SDK 死锁在内核态或某个内部 future 忘记检查取消，① 外部插件超时 5 秒即被 `SIGKILL + cgroup.kill` 秒杀；② 最外层依然保留**完全独立于 Tokio 运行时的 OS 线程 `ProcessDeadline`**，到期确定性 `process::exit(71)` 交回 systemd！
- **为什么绝对不会损库或误控？** ① 保留 `ShutdownProgress` 严格单向逆序关闭（所有读者/写者 `TaskTracker` 归零后才关闭 SQLite）；② SQLite `WAL + synchronous = FULL` 保证即使在停机中途突发掉电，已提交的控制授权位与配置事务 **0 丢失、库文件 0 损坏**；③ 日志永远最后一个退，确保停机期间的诊断日志完整落盘。

### 8.1 退役后 `gateway.toml` 极简运维护栏清单（154 键 → 12 键）

退役全部 140+ 内部微字节旋钮后，`gateway.toml` 的资源保护与生命周期段收敛为以下一目了然的 **12 个直觉参数**（运维工程师看一眼即懂含义）：

```toml
[general]
runtime_dir = "."
startup_timeout_ms = 60000
shutdown_timeout_ms = 60000
worker_threads = 0                  # 0 = 自动等于 CPU 核心数

[general.limits]
memory_soft_limit_mb = 512          # 软水位基线（若运行在 cgroup 下自动取 min(此值, cgroup MemoryHigh)）
max_db_size_mb = 512                # 直接映射 SQLite PRAGMA max_page_count
max_http_connections = 256
max_http_body_mb = 2                # 普通管理 JSON 上限（导入/插件上传接口单独为 64 MiB）
control_max_pending = 64            # 全网关并发物理控制信号量上限
external_plugin_default_mem_mb = 256 # 外部 gRPC-UDS 插件默认 cgroup MemoryMax
external_plugin_signature = "strict" # "strict" (强制 Ed25519 验签) | "allow_unsigned" (仅开发测试)

[general.collector]
collection_timeout_ms = 30000
max_concurrent_collections = 200
```

---

## 9. 本专题需您最终拍板的 4 个精准设计细节

在将本专题并入全仓重构总蓝图与实施计划前，以下 **4 个具体设计选项** 请您确认定调：

1. **外部 gRPC-UDS 插件的 Ed25519 签名策略默认档位**：
   - **选项 A（推荐）**：生产发行版默认 `external_plugin_signature = "strict"`（要求外部 `.ngpkg` 经宿主信任公钥环 Ed25519 验签，彻底封死未授权代码执行），同时允许管理员在 `gateway.toml` 显式配置 `"allow_unsigned"` 方便现场调试或内网自研插件；
   - **选项 B**：默认仅校验 SHA-256 完整性，Ed25519 签名作为可选加固项。
2. **外部插件高速数据面分期节奏**：
   - **选项 A（推荐）**：**Phase 1 聚焦把“微批双向流 gRPC-UDS + `point_slot: u32` + 显式 Credit 流控”打磨到极致**（轻松承载 100k–500k pts/s，Rust/Go/C++/Python 零门槛接入）；仅在 `.proto` 中预留 `NegotiateDataPlane` 钩子，待未来真正出现百万点/秒亚微秒插件需求时再落地 **Phase 2 `memfd + SCM_RIGHTS` 无锁环形缓冲**；
   - **选项 B**：Phase 1 即同步实现 `memfd` 共享内存数据面。
3. **外部插件是否允许同类型多实例复用单进程（1 进程承载 N 条同协议通道）**：
   - **选项 A（推荐）**：**按插件类型单进程多路复用（Per-Plugin-Type Process，支持通过通道配置开关按需切为独占进程）**——常规场景 10 条同类型外部 TCP 通道共享 1 个子进程 + 1 条 UDS HTTP/2 连接（内存极省），对关键串口或高隔离通道可勾选“独立进程隔离”；
   - **选项 B**：严格 Per-Channel 1 通道 1 子进程（隔离最极致，但百通道内存开销较大）。
4. **四大体系退役后的前端替代形态**：
   - 确认**彻底删除 15,202 行 `views/maintenance/resource-quotas/` 配额控制台与 160+ 配额 API**，替换为单一的只读 **「系统健康与资源水位」** 面板（展示真实 `RSS`/`jemalloc`/`cgroup` 内存水位、CPU、磁盘剩余、SQLite 体积 vs `max_db_size_mb`、各通道延迟与外部插件进程状态/RSS、各北向 App 队列水位与丢弃数，以及最近 100 条内存态健康状态跃迁事件）？
