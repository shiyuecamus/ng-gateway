# 文档 02：系统瘦身、独立 Linux 伴生进程 `ng-netd`、南向 CRUD 与极简控制/UI 托管详细设计

> **文档定位**：`ng-gateway` 终极重构蓝图核心架构与详细工程设计（文档 02 / 零向前兼容、零 `re-export`、只读设计基线）  
> **参考基线**：[02-over-engineering.md](../reports/02-over-engineering.md)、[architecture-deep-dive-and-decisions.md](../overview/architecture-deep-dive-and-decisions.md)、[08-potential-risks-and-bugs.md](../reports/08-potential-risks-and-bugs.md)  
> **核心锁定约束**：
> 1. 宿主机网络/Wi-Fi/AP 管理（19,164 LOC）拆分为独立 Linux 伴生守护进程 **`ng-netd`**（~2,000–2,500 LOC，原生 `zbus 6.0` `#[proxy]` + `/run/ng-netd/api.sock` HTTP-over-UDS），主网关 **`ng-gateway` 彻底脱离 `User=root` 降权为 `User=ng-gateway`**；彻底删除 macOS 网络适配与手写三文件事务/字节记账。
> 2. 南向 `Channel` / `Device` / `Point` / `Action` 日常 CRUD 废除 `editor.propose` 两阶段审批，恢复单步 `BEGIN IMMEDIATE` 原子写事务 + **双缓冲预校验热更新（失败保持旧通道运行并返回 RFC 9457 错误，根治 `HIGH-04`）** + 轻量 `config_snapshot` 快照一键回滚；IEC 61850 报告/GOOSE 大型绑定表迁出 `channel.driver_config` 至独立表与子资源，**彻底废除 `retained_driver_fields`**；仅保留精简内存草稿态 Commissioning 批量导入工作台。
> 3. 控制链路删除事后被动窗口核验与持久化反馈恢复守护，收敛为简洁可靠的工业控制闭环（单张 `control_audit` 表）。
> 4. 静态 UI 托管彻底删除 `ng-gateway-ui-artifact` / `ng-gateway-ui-manifest` / `web/static_ui` / `ng-gateway-compression`，改用 `rust-embed 8.13.0` + `tower-http 0.6::ServeDir`（≤120 行）。
> 5. 清除全部 52+ 生产文件 `#[cfg(ng_measurement)]`、12 个 `NG_MEASURE_*` 环境变量及硬编码测试点名（`"p1-0-"` / `"RTU_0_0"` / 26 MB 预分配）。
> 6. 默认端口全平台统一为 **`8978` (HTTP) / `8979` (HTTPS)**；开启 TLS 后**默认关闭明文 `8978`**。

---

## 一、全局架构大瘦身总图

### 1.1 现网 vs 目标态模块化分层对比

现网 `ng-gateway` 将离线组态审批、XSD 1.0/1.1 沙箱子进程、宿主机 root 网络事务引擎、手写 C ABI v5 动态加载底座、全进程每字节 `ByteBudget` 会计、自建 CAS 静态 UI 仓库与白盒测量探针全数混编进网关运行主进程，导致首方代码膨胀至 **903,005 LOC（52 Crate）**、SQLite 膨胀至 **73 张生产表 / 144 个触发器**。目标态按**职责单一、最小权限、零字节会计、静态编译优先**四项原则彻底切分边界：

```mermaid
flowchart TB
    subgraph BEFORE["现网架构（过度耦合与权限失控：52首方Crate / 903k LOC / User=root）"]
        direction TB
        B_WEB["ng-gateway-web (Actix)<br/>5.8k Ingress字节准入 + 2.4k static_ui<br/>2.9k 32套配额API + 两阶段editor.propose"]
        B_UI["ui-artifact + ui-manifest<br/>+ compression (4.8k LOC CAS/自建压缩)"]
        B_CORE["ng-gateway-core (150.5k LOC)<br/>19.2k 宿主机Linux/macOS网络事务<br/>13.4k XSD/NSD(18次自fork) + 5.6k Commissioning<br/>5.7k 控制+核验+反馈守护 + 52文件ng_measurement"]
        B_ABI["ng-gateway-native + sdk/ffi (35k LOC C ABI v5)<br/>15套独立Tokio Runtime + cdylib加载"]
        B_DB["ng-gateway-repository (77k LOC)<br/>SQLite 73表 / 144触发器 (含23表66触发器审批流)"]
        B_WEB --> B_UI
        B_WEB --> B_CORE
        B_CORE --> B_ABI
        B_CORE --> B_DB
    end

    subgraph AFTER["目标态架构（极简高内聚 + 权限隔离：12核心Crate[含独立ng-gateway-macros] / 32首方Crate / 非特权运行）"]
        direction TB
        A_WEB["ng-gateway-web (Axum 0.8 + Hyper 1.x)<br/>标准Body/并发限流 + ≤120行 rust-embed/ServeDir<br/>8978 HTTP / 8979 HTTPS(开TLS关明文)<br/>~200行 UDS 网络管理代理"]
        A_CORE["ng-gateway-core (~38k LOC)<br/>采集调度 + 双缓冲热更新 + 无锁状态层<br/>极简工业控制(~500行) + 内存态Commissioning工作台"]
        A_DRV["内置10南向驱动 + 4北向插件 (静态rlib / Cargo Feature)<br/>共享单一多线程Tokio + 6纯Sans-IO协议栈"]
        A_DB["ng-gateway-storage (SQLite WAL+FULL)<br/>21张精简核心表 / 2个轻量保护触发器<br/>config_snapshot + control_audit + iec61850_channel_binding"]
        A_NETD["ng-netd 独立Linux伴生进程 (~2.2k LOC)<br/>原生 zbus 6.0 + CAP_NET_ADMIN + SO_PEERCRED主进程鉴权<br/>/run/ng-netd/api.sock (0660 ng-gateway)"]
        A_LINT["ng-iec61850-lint 离线CLI<br/>(严格XSD/NSD审计移出运行时)"]

        A_WEB --> A_CORE
        A_WEB -. "HTTP-over-UDS<br/>(无sock时降级隐藏)" .-> A_NETD
        A_CORE --> A_DRV
        A_CORE --> A_DB
    end

    BEFORE ==>|"零妥协大瘦身<br/>首方↓70%+ / 表↓71% / 触发器↓98.6%"| AFTER
```

### 1.2 废弃与重构模块精确删除清单

下表逐项核对仓库真实路径与精确代码量（基于本仓源码静态扫描），凡标记**整块删除**者不保留任何兼容壳或 `re-export`：

| 归属领域 | 目标路径（Crate / 目录 / 文件） | 文件数 | 精确 LOC | 处置方式 | 目标替代方案 |
| :--- | :--- | ---: | ---: | :--- | :--- |
| **静态 UI 与自建压缩** | [`ng-gateway-ui-artifact/`](../../../ng-gateway-ui-artifact/src/lib.rs) | 2 | 1,499 | **整块删除** | `rust-embed 8.13.0` 构建期嵌入 |
| | [`ng-gateway-ui-manifest/`](../../../ng-gateway-ui-manifest/src/lib.rs) | 2 | 812 | **整块删除** | 删除自定义 JSONL 清单与 CAS 存储 |
| | [`ng-gateway-web/src/static_ui/`](../../../ng-gateway-web/src/static_ui/mod.rs) | 7 | 2,382 | **删除重写** | ≤120 行 `rust-embed` + `tower-http::ServeDir` |
| | [`ng-gateway-compression/`](../../../ng-gateway-compression/src/lib.rs) | 12 | 2,473 | **整块删除** | `tower-http::compression::CompressionLayer` + 构建期 `.br`/`.gz` |
| **宿主机网络/AP 引擎** | [`ng-gateway-core/src/network/`](../../../ng-gateway-core/src/network/mod.rs)（含 `platform/macos/` 2,325 行、`platform/bus/`、手写事务与字节记账） | 36 | 19,164 | **彻底移除出 `core`** | 独立 Linux 伴生进程 `crates/ng-netd`（~2,200 LOC）+ `web` ~200 行 UDS 代理 |
| **离线 XSD / NSD 工程** | [`ng-gateway-xsd/`](../../../ng-gateway-xsd/src/lib.rs) | 6 | 899 | **移出运行时** | 归入离线 CLI `ng-iec61850-lint`（网关零自 fork 探针） |
| | [`ng-gateway-engineering/iec61850/`](../../../ng-gateway-engineering/iec61850/src/lib.rs) | 8 | 3,077 | **移出运行时** | 归入离线 CLI `ng-iec61850-lint` |
| | [`ng-gateway-core/src/engineering/`](../../../ng-gateway-core/src/engineering/mod.rs)（含 `validator.rs` / `worker_image.rs` / `namespace.rs`） | 24 | 13,420 | **整块删除** | 仅在南向 IEC 61850 保留容错 SCL 解析器提取 IED/RCB/GOOSE |
| | [`ng-gateway-repository/src/engineering_publication/`](../../../ng-gateway-repository/src/engineering_publication/mod.rs) | 4 | 1,507 | **整块删除** | 删除 6 张 `engineering_*` 表 |
| **两阶段审批与投运怪兽** | [`ng-gateway-core/src/commissioning/`](../../../ng-gateway-core/src/commissioning/mod.rs)（含 `verification/` 1,578 行） | 17 | 5,614 | **删除重写** | 内存态 TTL 草稿批量工作台（~900 LOC），彻底删除 `verification/` |
| | [`ng-gateway-core/src/configuration/`](../../../ng-gateway-core/src/configuration/mod.rs) | 4 | 2,572 | **删除重写** | 双缓冲预校验热更新协调器（~600 LOC） |
| | [`ng-gateway-repository/src/commissioning/`](../../../ng-gateway-repository/src/commissioning/mod.rs) + [`commissioning.sql`](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql) | 42 | 14,853 | **整块删除** | 删除 23 表 66 触发器，新增单张 `config_snapshot` 表 |
| | [`ng-gateway-repository/src/channel_configuration/`](../../../ng-gateway-repository/src/channel_configuration/mod.rs) | 7 | 2,538 | **整块删除** | 删除 `retained_driver_fields` 投影，新增 `iec61850_bindings` 独立表 |
| **重型控制与核验链路** | [`ng-gateway-core/src/control/`](../../../ng-gateway-core/src/control/mod.rs)（含 `feedback/`、`evidence.rs`、`admission.rs`） | 5 | 3,750 | **删除重写** | 极简 `ControlService`（~500 LOC） |
| | [`ng-gateway-core/src/control_runtime/`](../../../ng-gateway-core/src/control_runtime/mod.rs) | 2 | 1,931 | **删除重写** | 合并入 `ControlService` 精简参数解析（~250 LOC） |
| | [`ng-gateway-repository/src/control_operation/`](../../../ng-gateway-repository/src/control_operation/mod.rs) | 15 | 6,596 | **删除重写** | 单张 `control_audit` 表仓储（~250 LOC） |
| | [`ng-gateway-repository/src/control_authority/`](../../../ng-gateway-repository/src/control_authority/mod.rs) | 5 | 2,775 | **整块删除** | 路由/目标权限直接基于 RBAC + 点位 `AccessMode` 判定 |
| **Web 字节准入与 32 配额** | [`ng-gateway-web/src/ingress/`](../../../ng-gateway-web/src/ingress/mod.rs) | 6 | 5,762 | **整块删除** | Axum `DefaultBodyLimit` + `tower::limit::ConcurrencyLimitLayer` |
| | [`ng-gateway-web/src/api/boot/system/resource_quotas/`](../../../ng-gateway-web/src/api/boot/system/resource_quotas/mod.rs) | 4 | 2,897 | **整块删除** | 废除 UC-35 32 套在线配额控制台与 8 张配额表 |
| **手写 C ABI v5 底座** | [`ng-gateway-native/`](../../../ng-gateway-native/src/lib.rs) + [`ng-gateway-sdk/src/ffi/`](../../../ng-gateway-sdk/src/ffi/mod.rs) + [`ng_gateway_plugin_v5.h`](../../../ng-gateway-sdk/abi/ng_gateway_plugin_v5.h) + [`ng-gateway-plugin-runtime/`](../../../ng-gateway-plugin-runtime/src/lib.rs) | 112 | 34,846 | **整块删除** | 14 内置驱动/插件静态编入；外部扩展走 gRPC-over-UDS |
| **模型镜像与微壳 Crate** | [`ng-gateway-contracts/`](../../../ng-gateway-contracts/src/lib.rs) + [`ng-gateway-error/`](../../../ng-gateway-error/src/lib.rs) + [`ng-gateway-plugin-wire/`](../../../ng-gateway-plugin-wire/src/lib.rs) + [`ng-gateway-models/`](../../../ng-gateway-models/src/lib.rs)（合并收敛） | 94 | 21,998 | **合并瘦身** | 单一 `ng-gateway-types`（~6,000 LOC）+ `web` 内收轻量 DTO |
| **自证测量观测肿瘤** | 17+ 个 `*observation*.rs` / `fanout_trace.rs` + [`ng-gateway-app/src/observations/mod.rs`](../../../ng-gateway-app/src/observations/mod.rs) + 52+ 文件条件编译分支 | 18 专文件 + 53 侵入点 | ~5,700 | **彻底清零** | 标准 `tracing` + Prometheus `/metrics` + 外部黑盒测试夹具 |
| **合计（本设计文档直接覆盖范围）** | — | **~432 文件** | **~157,065 LOC** | **净削减 >148,000 LOC** | 配合 `xtask` 瘦身（-164k）与 `third-party` 去 Fork，整仓体量回归清晰精干 |

---

## 二、独立 Linux 伴生守护进程 `ng-netd` 完整工程设计

### 2.1 拆分动机与安全边界

现网 [`ng-gateway-core/src/network/`](../../../ng-gateway-core/src/network/service/mod.rs) 膨胀至 **19,164 LOC**，直接导致两大架构与安全顽疾：
1. **整机权限失控**：[`deploy/linux/systemd/ng-gateway.service#L15`](../../../deploy/linux/systemd/ng-gateway.service#L15) 被迫以 `User=root` 运行整个暴露 HTTP/WS/工业协议栈的网关主进程；
2. **`HIGH-02` 任意配置指令注入**：[`ng-gateway-core/src/network/ap_config/mod.rs#L440-L473`](../../../ng-gateway-core/src/network/ap_config/mod.rs#L440-L473) 在渲染 `hostapd.conf` 时未校验 `ssid`、`password`、`country_code` 中的 `\r`/`\n` 和控制字符，攻击者提交 `ssid: "foo\nctrl_interface_group=users\n..."` 即可直接向 root 权限的 `hostapd.conf` 注入任意配置行。

拆分 `ng-netd` 后的安全与部署原则：
- **仅编译于 Linux（`#[cfg(target_os = "linux")]`）**：彻底删除 [`platform/macos/`](../../../ng-gateway-core/src/network/platform/macos/mod.rs)（2,325 LOC），非 Linux 宿主机与容器环境直接走平滑降级；
- **零 `ByteBudget` / 零手写 D-Bus 帧拦截 / 零三文件 inode 事务日记**：彻底删除 `platform/bus/*`、`receiving.rs`、`settings_data.rs`、`settings_reply.rs`、`ap_config/transaction.rs`、`ap_manager/journal.rs`（合计 ~11,000+ LOC）；
- **单进程极简架构**：总代码量严格控制在 **2,000–2,500 LOC**，监听 `/run/ng-netd/api.sock`（权限 `0660`，属主 `ng-netd:ng-gateway`），仅持有最小 Linux Capabilities 与 polkit 权限，所有修改类操作在进程内通过 `tokio::sync::Mutex<()>` 串行化防止并发竞态。

### 2.2 Crate 目录结构与职责边界

```text
crates/ng-netd/                        # 独立 Linux 伴生二进制 Crate (~2,200 LOC)
├── Cargo.toml                         # 依赖: tokio, axum(uds), zbus 6.0, serde, serde_json, thiserror, tracing, nix/rustix(fsync/chmod)
└── src/
    ├── main.rs                        # (~140 LOC) CLI(--socket, --ap-dir)、systemd sd_notify、优雅退出、绑定 UDS 并设置 0660
    ├── error.rs                       # (~120 LOC) NetdError -> RFC 9457 Problem Details JSON (400/404/409/500/503)
    ├── models.rs                      # (~260 LOC) 16 接口共享强类型请求/响应模型（与 ng-gateway-web 网络代理共用或同构）
    ├── server.rs                      # (~240 LOC) Axum 0.8 UDS 路由器（16 端点 + /healthz）+ 全局写操作互斥锁
    ├── dbus/
    │   ├── mod.rs                     # (~60 LOC)  zbus::Connection::system() 连接复用与超时封装
    │   ├── nm_proxy.rs                # (~260 LOC) 原生 zbus 6.0 #[proxy] 定义 NetworkManager 全套强类型接口
    │   └── systemd_proxy.rs           # (~110 LOC) 原生 zbus 6.0 #[proxy] 定义 org.freedesktop.systemd1.Manager
    ├── nm/
    │   ├── mod.rs                     # (~80 LOC)  NmService 封装（网卡/Wi-Fi/IP 配置）
    │   ├── interface.rs               # (~280 LOC) list_interfaces / get_interface / wired_status / configure_interface
    │   └── wifi.rs                    # (~320 LOC) scan / preflight / connect / disconnect / status / saved / forget
    ├── capability.rs                  # (~180 LOC) nl80211 / `iw phy` 单次探测 STA+AP 并发模式与可用信道（启动缓存+刷新）
    └── ap/
        ├── mod.rs                     # (~180 LOC) ApService：start_ap / stop_ap / configure_ap / ap_status + Exclusive 模式协同
        ├── validator.rs               # (~140 LOC) 严格字段白名单验证器（彻底根治 HIGH-02 CRLF/控制字符/注入）
        └── store.rs                   # (~160 LOC) 模板渲染 + 原子临时文件写入 (O_NOFOLLOW + fsync + rename + dir fsync)
```

### 2.3 原生 `zbus 6.0` `#[proxy]` 核心代理设计

完全摒弃现网手写 D-Bus 字节流（[`platform/bus/frame.rs`](../../../ng-gateway-core/src/network/platform/bus/frame.rs) 与 [`settings_reply.rs`](../../../ng-gateway-core/src/network/platform/settings_reply.rs)），直接使用 `zbus 6.0` 声明式强类型 `#[proxy]` 宏驱动 `org.freedesktop.NetworkManager` 与 `org.freedesktop.systemd1`：

```rust
//! Strongly-typed D-Bus proxies for NetworkManager and systemd1 using native zbus 6.0.

use std::collections::HashMap;
use zbus::{
    proxy,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
    Result as ZbusResult,
};

/// Connection settings map accepted by NetworkManager (`a{sa{sv}}`).
pub type NmSettings<'a> = HashMap<&'a str, HashMap<&'a str, Value<'a>>>;

/// Owned connection settings map returned by NetworkManager (`a{sa{sv}}`).
pub type OwnedNmSettings = HashMap<String, HashMap<String, OwnedValue>>;

/// Proxy for `org.freedesktop.NetworkManager`.
#[proxy(
    interface = "org.freedesktop.NetworkManager",
    default_service = "org.freedesktop.NetworkManager",
    default_path = "/org/freedesktop/NetworkManager"
)]
pub trait NetworkManagerProxy {
    /// NetworkManager daemon version string.
    #[zbus(property)]
    fn version(&self) -> ZbusResult<String>;

    /// Return all managed and unmanaged network devices.
    fn get_devices(&self) -> ZbusResult<Vec<OwnedObjectPath>>;

    /// Look up a network device object path by kernel interface name (e.g. `eth0`, `wlan0`).
    fn get_device_by_ip_iface(&self, iface: &str) -> ZbusResult<OwnedObjectPath>;

    /// Create and immediately activate a new connection profile on the given device.
    fn add_and_activate_connection(
        &self,
        connection: NmSettings<'_>,
        device: &OwnedObjectPath,
        specific_object: &OwnedObjectPath,
    ) -> ZbusResult<(OwnedObjectPath, OwnedObjectPath)>;

    /// Activate an existing saved connection profile on a device.
    fn activate_connection(
        &self,
        connection: &OwnedObjectPath,
        device: &OwnedObjectPath,
        specific_object: &OwnedObjectPath,
    ) -> ZbusResult<OwnedObjectPath>;

    /// Deactivate an active connection by object path.
    fn deactivate_connection(&self, active_connection: &OwnedObjectPath) -> ZbusResult<()>;
}

/// Proxy for `org.freedesktop.NetworkManager.Device`.
#[proxy(
    interface = "org.freedesktop.NetworkManager.Device",
    default_service = "org.freedesktop.NetworkManager"
)]
pub trait NmDeviceProxy {
    #[zbus(property)]
    fn interface(&self) -> ZbusResult<String>;

    #[zbus(property)]
    fn device_type(&self) -> ZbusResult<u32>;

    #[zbus(property)]
    fn state(&self) -> ZbusResult<u32>;

    #[zbus(property)]
    fn hw_address(&self) -> ZbusResult<String>;

    #[zbus(property)]
    fn mtu(&self) -> ZbusResult<u32>;

    #[zbus(property)]
    fn driver(&self) -> ZbusResult<String>;

    #[zbus(property)]
    fn active_connection(&self) -> ZbusResult<OwnedObjectPath>;

    #[zbus(property)]
    fn ip4_config(&self) -> ZbusResult<OwnedObjectPath>;

    #[zbus(property)]
    fn ip6_config(&self) -> ZbusResult<OwnedObjectPath>;

    #[zbus(property)]
    fn managed(&self) -> ZbusResult<bool>;

    #[zbus(property)]
    fn set_managed(&self, managed: bool) -> ZbusResult<()>;

    /// Disconnect the device and prevent immediate auto-reconnect until next activation.
    fn disconnect(&self) -> ZbusResult<()>;
}

/// Proxy for `org.freedesktop.NetworkManager.Device.Wireless`.
#[proxy(
    interface = "org.freedesktop.NetworkManager.Device.Wireless",
    default_service = "org.freedesktop.NetworkManager"
)]
pub trait NmWirelessProxy {
    /// Request an asynchronous Wi-Fi scan on this wireless interface.
    fn request_scan(&self, options: HashMap<&str, Value<'_>>) -> ZbusResult<()>;

    /// Return cached access points discovered by the wireless device.
    fn get_all_access_points(&self) -> ZbusResult<Vec<OwnedObjectPath>>;

    #[zbus(property)]
    fn active_access_point(&self) -> ZbusResult<OwnedObjectPath>;

    #[zbus(property)]
    fn last_scan(&self) -> ZbusResult<i64>;
}

/// Proxy for `org.freedesktop.NetworkManager.Settings` and `Settings.Connection`.
#[proxy(
    interface = "org.freedesktop.NetworkManager.Settings",
    default_service = "org.freedesktop.NetworkManager",
    default_path = "/org/freedesktop/NetworkManager/Settings"
)]
pub trait NmSettingsProxy {
    fn list_connections(&self) -> ZbusResult<Vec<OwnedObjectPath>>;
    fn get_connection_by_uuid(&self, uuid: &str) -> ZbusResult<OwnedObjectPath>;
}

#[proxy(
    interface = "org.freedesktop.NetworkManager.Settings.Connection",
    default_service = "org.freedesktop.NetworkManager"
)]
pub trait NmSettingsConnectionProxy {
    fn get_settings(&self) -> ZbusResult<OwnedNmSettings>;
    fn update(&self, properties: NmSettings<'_>) -> ZbusResult<()>;
    fn delete(&self) -> ZbusResult<()>;
}

/// Proxy for `org.freedesktop.systemd1.Manager` to orchestrate AP services.
#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
pub trait SystemdManagerProxy {
    /// Start a systemd unit with mode `"replace"`.
    fn start_unit(&self, name: &str, mode: &str) -> ZbusResult<OwnedObjectPath>;

    /// Stop a systemd unit with mode `"replace"`.
    fn stop_unit(&self, name: &str, mode: &str) -> ZbusResult<OwnedObjectPath>;

    /// Restart a systemd unit with mode `"replace"`.
    fn restart_unit(&self, name: &str, mode: &str) -> ZbusResult<OwnedObjectPath>;

    /// Look up the object path of a loaded unit.
    fn get_unit(&self, name: &str) -> ZbusResult<OwnedObjectPath>;

    /// Subscribe to systemd job completion signals (`JobRemoved`).
    #[zbus(signal)]
    fn job_removed(&self, id: u32, job: OwnedObjectPath, unit: String, result: String)
        -> ZbusResult<()>;
}
```

**关键工程约束**：
- **单元名称硬编码白名单**：`ng-netd` 对 `SystemdManagerProxy` 只允许操作固定常量集 `["ng-gateway-ap-setup.service", "ng-gateway-hostapd.service", "ng-gateway-dnsmasq.service"]`，任何外部请求参数永不透传到 systemd 单元名。
- **异步作业完成等待**：调用 `start_unit` / `stop_unit` / `restart_unit` 前先订阅 `receive_job_removed()` 流，再按返回的 `job_path` 匹配 `JobRemoved` 信号（绑定绝对超时 15s），避免轮询延迟与信号丢失竞态。
- **DNS 更新规范**：调用 `Settings.Connection.Update` 写入静态/DHCP 覆盖 DNS 时，沿用 [`nm_dbus.rs#L121-L125`](../../../ng-gateway-core/src/network/platform/nm_dbus.rs#L121-L125) 经验，必须写入 `ipv4.dns`（`Vec<u32>` 网络字节序）并显式剔除只读的 `ipv4.dns-data`，防止 NM 拒绝更新。

### 2.4 防 CRLF/注入（根治 `HIGH-02`）与原子落盘设计

#### 2.4.1 `hostapd.conf` / `dnsmasq-ap.conf` / `ap-env` 严格白名单验证器

所有写入磁盘前必须先通过领域强类型 `ValidatedApConfig`，从类型层面杜绝未校验字符串进入模板渲染：

```rust
//! Strict whitelist validation for AP configuration files, eliminating HIGH-02 CRLF/directive injection.

use std::net::Ipv4Addr;
use thiserror::Error;

/// Validation error returned as HTTP 400 Bad Request (RFC 9457).
#[derive(Debug, Error)]
pub enum ApValidationError {
    #[error("field '{field}' contains forbidden control or shell/config characters")]
    ForbiddenChars { field: &'static str },
    #[error("field '{field}' has invalid length or format: {reason}")]
    InvalidFormat {
        field: &'static str,
        reason: &'static str,
    },
    #[error("invalid Wi-Fi channel {0}; must be 0 (auto), 1..=14 (2.4GHz), or valid 5GHz non-DFS/supported channel")]
    InvalidChannel(u32),
}

/// Validated, injection-proof AP configuration snapshot ready for template rendering.
#[derive(Debug, Clone)]
pub struct ValidatedApConfig {
    pub interface: String,
    pub sta_iface: String,
    pub uplink_iface: String,
    pub ssid: String,
    pub password: String,
    pub country_code: [u8; 2],
    pub channel: u32,
    pub ip: Ipv4Addr,
    pub prefix_length: u8,
    pub dhcp_range_start: Ipv4Addr,
    pub dhcp_range_end: Ipv4Addr,
    pub dhcp_lease_time: String,
    pub exclusive: bool,
    pub mode: &'static str,
}

/// Reject any ASCII control character (including `\0`, `\r`, `\n`, `\t`, DEL `0x7f`)
/// and enforce strict per-field whitelist rules.
pub fn validate_ssid(raw: &str) -> Result<String, ApValidationError> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return Err(ApValidationError::InvalidFormat {
            field: "ssid",
            reason: "UTF-8 byte length must be within 1..=32",
        });
    }
    // Reject leading/trailing whitespace ambiguity and ALL control characters (C0 + DEL + C1).
    if raw.trim() != raw
        || raw.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(ApValidationError::ForbiddenChars { field: "ssid" });
    }
    Ok(raw.to_owned())
}

/// Validate WPA2-PSK passphrase per IEEE 802.11i: 8..=63 printable ASCII bytes (`0x20..=0x7E`).
pub fn validate_wpa_passphrase(raw: &str) -> Result<String, ApValidationError> {
    let bytes = raw.as_bytes();
    if !(8..=63).contains(&bytes.len()) {
        return Err(ApValidationError::InvalidFormat {
            field: "password",
            reason: "WPA2 passphrase must be 8..=63 printable ASCII characters",
        });
    }
    if !bytes.iter().all(|b| (0x20..=0x7E).contains(b)) {
        return Err(ApValidationError::ForbiddenChars { field: "password" });
    }
    Ok(raw.to_owned())
}

/// Validate ISO 3166-1 alpha-2 uppercase country code (strictly `[A-Z]{2}`).
pub fn validate_country_code(raw: &str) -> Result<[u8; 2], ApValidationError> {
    let bytes = raw.as_bytes();
    if bytes.len() != 2 || !bytes.iter().all(u8::is_ascii_uppercase) {
        return Err(ApValidationError::InvalidFormat {
            field: "country_code",
            reason: "must be exactly 2 uppercase ASCII letters (ISO 3166-1 alpha-2)",
        });
    }
    Ok([bytes[0], bytes[1]])
}

/// Validate Linux network interface name (`IFNAMSIZ` < 16, strict `[A-Za-z0-9_.:-]`, no shell metachars).
pub fn validate_iface_name(field: &'static str, raw: &str) -> Result<String, ApValidationError> {
    if raw.is_empty()
        || raw.len() >= 16
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return Err(ApValidationError::ForbiddenChars { field });
    }
    Ok(raw.to_owned())
}

/// Validate Wi-Fi channel against standard 2.4GHz and 5GHz channel tables.
pub fn validate_channel(ch: u32) -> Result<u32, ApValidationError> {
    const VALID_5GHZ: &[u32] = &[
        36, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108, 112, 116, 120, 124, 128, 132, 136, 140,
        144, 149, 153, 157, 161, 165,
    ];
    if ch == 0 || (1..=14).contains(&ch) || VALID_5GHZ.contains(&ch) {
        Ok(ch)
    } else {
        Err(ApValidationError::InvalidChannel(ch))
    }
}

/// Validate dnsmasq lease duration string (strictly `<digits><s|m|h|d>`, e.g., `12h`).
pub fn validate_dhcp_lease(raw: &str) -> Result<String, ApValidationError> {
    let bytes = raw.as_bytes();
    if bytes.len() < 2
        || bytes.len() > 8
        || !matches!(bytes.last(), Some(b's' | b'm' | b'h' | b'd'))
        || !bytes[..bytes.len() - 1].iter().all(u8::is_ascii_digit)
    {
        return Err(ApValidationError::InvalidFormat {
            field: "dhcp_lease_time",
            reason: "must match ^[0-9]{1,7}[smhd]$",
        });
    }
    Ok(raw.to_owned())
}
```

**二次防御（Render-time Invariant Check）**：
- `ap-env` 中所有值全部采用强类型（`Ipv4Addr`、`u8`、严格 `[A-Za-z0-9_.:-]` 接口名），**不含用户可控自由文本（SSID 与密码绝不写入 `ap-env`）**，杜绝 `EnvironmentFile` 或 Shell `source` 注入。
- `hostapd.conf` 渲染函数对最终输出逐行断言：总行数恒等于预期模板行数，任何字段绝不可能引入额外换行或新的 `key=value` 指令行。
- `dnsmasq-ap.conf` 全部字段仅来自强类型 `Ipv4Addr`、`validate_iface_name` 与 `validate_dhcp_lease`，杜绝 `dhcp-script=` 等命令执行指令注入。

#### 2.4.2 极简原子临时文件落盘（替代 3,500 行三文件事务引擎）

```rust
//! Crash-safe atomic file replacement using O_NOFOLLOW + temp file + fsync + rename + dir fsync.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

/// Atomically write `content` to `dir/filename` with explicit `mode` (e.g. `0o600` for hostapd.conf).
///
/// Guarantees:
/// 1. Symlink attacks are blocked via `O_NOFOLLOW | O_CREAT | O_EXCL` on a unique temp file.
/// 2. Data and metadata hit disk (`sync_all`) before the directory entry is atomically swapped.
/// 3. Parent directory is synced so the rename survives sudden power loss on industrial flash.
pub fn write_file_atomic(dir: &Path, filename: &str, content: &[u8], mode: u32) -> io::Result<()> {
    let tmp_name = format!(".{filename}.tmp.{}", std::process::id());
    let tmp_path = dir.join(&tmp_name);
    let target_path = dir.join(filename);

    // Ensure no stale temp file remains from a previous abrupt crash.
    let _ = fs::remove_file(&tmp_path);

    let write_result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(mode)
            .open(&tmp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
        // Explicitly tighten permissions regardless of process umask.
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, &target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Fsync parent directory to commit rename metadata.
    let dir_fd = File::open(dir)?;
    dir_fd.sync_all()?;
    Ok(())
}
```

- **权限分级**：`hostapd.conf`（含 `wpa_passphrase`）强制 **`0600`**（仅 `ng-netd` 与 root `hostapd` 可读）；`ap-env` 与 `dnsmasq-ap.conf` 设 **`0640`**。
- **失败回滚**：`configure_ap` 在修改磁盘前将旧的 `hostapd.conf` / `dnsmasq-ap.conf` / `ap-env` 文本保留在内存结构体中（总计 <2 KB）；若 `restart_unit("ng-gateway-hostapd.service")` 失败，直接将内存旧文本 `write_file_atomic` 写回并重新 `restart_unit`，全流程仅 **~50 行**代码即可提供比现网 3,500 行更可靠的断电与重启回滚保障。

### 2.5 `/run/ng-netd/api.sock` HTTP-over-UDS 完整接口契约表（全部 16 接口 + 健康检查）

全部路径与 [`ng-gateway-web/src/api/boot/network/mod.rs#L48-L115`](../../../ng-gateway-web/src/api/boot/network/mod.rs#L48-L115) 保持 1:1 业务语义对齐；`ng-netd` 内部统一前缀 `/v1`，请求/响应体均为 `application/json`，错误统一返回 RFC 9457 `application/problem+json`：

| # | 分类 | `ng-gateway-web` 外部路径（需 `SYSTEM_ADMIN` RBAC） | `ng-netd` UDS 内部路径 | 方法 | 请求参数 / Body | 响应类型（JSON） | UDS 超时 |
|---:|---|---|---|---|---|---|---:|
| 0 | 探活 | *(内部健康检查，不对外暴露)* | `/healthz` | `GET` | 无 | `{"status":"ok","nmVersion":"..."}` | 2s |
| 1 | 发现 | `/api/v1/network/capabilities` | `/v1/capabilities` | `GET` | 无 | `NetworkCapabilities` (`supported: true`, `apMode`, `staApCapability`, `wifiInterfaces`, `wiredInterfaces`) | 5s |
| 2 | 有线 | `/api/v1/network/interfaces` | `/v1/interfaces` | `GET` | 无 | `Vec<NetworkInterfaceSummary>` | 5s |
| 3 | 有线 | `/api/v1/network/interfaces/{name}` | `/v1/interfaces/{name}` | `GET` | Path: `name`（严格网卡名校验） | `NetworkInterfaceDetail` | 5s |
| 4 | 有线 | `/api/v1/network/wired/status` | `/v1/wired/status` | `GET` | 无 | `WiredStatus`（自动选取最佳有线网卡与链路状态） | 5s |
| 5 | 有线 | `/api/v1/network/interfaces/{name}` | `/v1/interfaces/{name}` | `PUT` | Path: `name`; Body: `ConfigureInterfaceRequest` (`ipConfig`: `dhcp`/`static`/`disabled`) | `NetworkInterfaceDetail`（变更后最新态） | 15s |
| 6 | Wi-Fi | `/api/v1/network/wifi/scan` | `/v1/wifi/scan` | `GET` | Query: `?interface=<opt>` | `WifiScanResult`（触发 `RequestScan` 并聚合 AP 列表） | 15s |
| 7 | Wi-Fi | `/api/v1/network/wifi/preflight` | `/v1/wifi/preflight` | `POST` | Body: `WifiConnectRequest` | `WifiConnectPreflight`（评估是否需停 AP / 断管理连接） | 5s |
| 8 | Wi-Fi | `/api/v1/network/wifi/connect` | `/v1/wifi/connect` | `POST` | Body: `WifiConnectRequest` (`ssid`, `password?`, `bssid?`, `hidden?`, `interfaceName?`, `ipConfig?`) | `WifiStaStatus`（Exclusive 模式下自动协同停 AP → 连 STA → 失败自动拉回 AP） | 35s |
| 9 | Wi-Fi | `/api/v1/network/wifi/disconnect` | `/v1/wifi/disconnect` | `POST` | Body: `WifiDisconnectRequest` (`interfaceName?`, `disableAutoconnect`) | `WifiStaStatus`（断开后按策略恢复管理 AP） | 20s |
| 10 | Wi-Fi | `/api/v1/network/wifi/status` | `/v1/wifi/status` | `GET` | Query: `?interface=<opt>` | `WifiStaStatus` | 5s |
| 11 | Wi-Fi | `/api/v1/network/wifi/saved` | `/v1/wifi/saved` | `GET` | 无 | `Vec<SavedWifiConnection>` | 5s |
| 12 | Wi-Fi | `/api/v1/network/wifi/saved/{uuid}` | `/v1/wifi/saved/{uuid}` | `DELETE` | Path: `uuid`（严格 UUID 格式校验） | `{"deleted": true}` | 10s |
| 13 | AP | `/api/v1/network/ap` | `/v1/ap` | `GET` | 无 | `ApStatus` | 5s |
| 14 | AP | `/api/v1/network/ap` | `/v1/ap` | `PUT` | Body: `ConfigureApRequest` (`ssid?`, `password?`, `channel?`, `countryCode?`, `restart?`) | `ApStatus`（白名单校验 → 原子落盘 → 按需重启 `hostapd`） | 20s |
| 15 | AP | `/api/v1/network/ap/start` | `/v1/ap/start` | `POST` | 无 | `ApStatus`（Exclusive 模式先断 STA → 启 `ap-setup`/`hostapd`/`dnsmasq`） | 25s |
| 16 | AP | `/api/v1/network/ap/stop` | `/v1/ap/stop` | `POST` | 无 | `ApStatus`（停 `dnsmasq`/`hostapd`/`ap-setup` → 释放网卡回 NM） | 20s |
| 17 | 诊断 | *(供 Support Bundle 内部只读调用)* | `/v1/diagnostics/summary` | `GET` | 无 | `RedactedNetworkSummary`（仅脱敏接口/链路/IP 摘要，**严禁含 Wi-Fi PSK/AP 密码**） | 5s |
| 18 | 诊断 | *(可选 ICMP 代理，配合 `/api/net-debug/ping`)* | `/v1/debug/ping` | `POST` | Body: `PingRequest` (`host`, `count`, `timeoutMs`) | `PingResult`（当宿主机未开 `ping_group_range` 时的非 root ICMP 回退通道） | 15s |

> **统一契约与零泄密红线**：
> 1. 全系统唯一 UDS 路径锁定 **`/run/ng-netd/api.sock`**（严禁使用 `netd.sock` 等变体）；全系统统一发现接口锁定 **`GET /api/v1/network/capabilities`**（返回 `{"supported": bool, ...}`），用于前端网络管理页面与导航能力探测；
> 2. `ApStatus` DTO **严禁返回明文 `password` 字段**（仅返回 `passwordConfigured: bool`）；
> 3. `ng-netd` 所有 D-Bus / `hostapd` / `dnsmasq` 错误必须经 `sanitize_netd_error()` 映射为静态安全错误码与固定描述，**严禁将 `hostapd.conf` 原始配置行或 D-Bus Variant Dump 回显到 HTTP 响应或日志中**。

#### 2.5.1 `ng-netd` 服务端 `SO_PEERCRED` 主进程精准鉴权（封堵同 UID 外部插件横向接管宿主机网络）

由于降权后的 `ng-gateway-bin` 运行于 `User=ng-gateway` 且开启 `NoNewPrivileges=true`（无 `CAP_SETUID`），其派生的外部 gRPC-UDS 插件进程默认与主进程共享同一个 OS `UID=ng-gateway`。若 `ng-netd` 仅依赖 `0660` 文件权限或仅校验 `peer_uid == ng-gateway`，任何失陷或恶意的第三方插件都将绕过网关 JWT/RBAC 直连 `/run/ng-netd/api.sock` 篡改宿主机网卡与管理 AP！

因此 `ng-netd` 必须在 **UDS `accept()` 接入层**强制执行 **`SO_PEERCRED` 三重核验**（叠加插件侧 Landlock LSM + `close_range` 形成双层纵深防御）：
1. **UID 核验**：`cred.uid() == expected_ng_gateway_uid`（启动期通过 `getpwnam("ng-gateway")` 解析）；
2. **可执行镜像核验**：读取 `/proc/<peer_pid>/exe` 规范路径，**必须精确等于 `/opt/ng-gateway/bin/ng-gateway-bin`**（不允许任何位于 `/var/lib/ng-gateway/plugins/` 或 `/tmp` 下的外部插件二进制连接）；
3. **主进程 PID 核验**：`peer_pid` 必须严格等于当前活跃 `ng-gateway.service` 的主进程 PID（优先通过 systemd D-Bus `GetUnit("ng-gateway.service") -> MainPID` 校验，或比对 `/run/ng-gateway/ng-gateway.pid` 且复核 `/proc/<pid>/status` 中 `PPid == 1` 或与主进程 PID 一致），拒绝任何派生的子进程！

```rust
//! Mandatory `SO_PEERCRED` caller authentication in `ng-netd` accept loop.
//! Blocks compromised external gRPC-UDS plugins sharing `UID=ng-gateway` from hijacking host networking.

use std::{fs, io, path::Path};
use tokio::net::UnixStream;

/// Expected canonical executable path of the sole authorized gateway host binary.
const EXPECTED_GATEWAY_EXE: &str = "/opt/ng-gateway/bin/ng-gateway-bin";

/// Verify that an incoming UDS connection originates strictly from the live main
/// `/opt/ng-gateway/bin/ng-gateway-bin` process (not an external plugin child sharing the same UID).
pub fn verify_peer_is_gateway_main(
    stream: &UnixStream,
    expected_uid: u32,
    expected_main_pid: Option<i32>,
) -> io::Result<i32> {
    let cred = stream.peer_cred()?;
    if cred.uid() != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("rejected UDS peer uid {} (expected {expected_uid})", cred.uid()),
        ));
    }
    let peer_pid = cred.pid().ok_or_else(|| {
        io::Error::new(io::ErrorKind::PermissionDenied, "missing SO_PEERCRED pid")
    })?;
    if let Some(main_pid) = expected_main_pid {
        if peer_pid != main_pid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("rejected non-main peer pid {peer_pid} (expected MainPID {main_pid})"),
            ));
        }
    }
    let exe_path = fs::read_link(format!("/proc/{peer_pid}/exe"))?;
    if exe_path != Path::new(EXPECTED_GATEWAY_EXE) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "rejected unauthorized peer executable '{}' (expected '{EXPECTED_GATEWAY_EXE}')",
                exe_path.display()
            ),
        ));
    }
    Ok(peer_pid)
}
```

### 2.6 `ng-gateway-web` 轻量 UDS 代理适配器与平滑降级设计（~200 LOC）

在 Axum 0.8 + Hyper 1.x 中，`ng-gateway-web` 彻底移除对 `NetworkManagement` Trait 及 19k LOC 实现的依赖，仅需一个 ~200 行的 `NetdProxyClient`：

```rust
//! Lightweight HTTP-over-UDS reverse proxy adapter from `ng-gateway-web` to `ng-netd`.
//! Gracefully degrades when `/run/ng-netd/api.sock` is absent (Docker / Kubernetes / macOS).

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::net::UnixStream;

/// Configuration for the optional `ng-netd` companion daemon UDS bridge.
#[derive(Clone, Debug)]
pub struct NetdProxyConfig {
    /// Path to `ng-netd` Unix Domain Socket (default: `/run/ng-netd/api.sock`).
    pub socket_path: PathBuf,
    /// Upper bound for upstream UDS request latency.
    pub request_timeout: Duration,
}

/// Degraded capability payload returned when `ng-netd` is unavailable.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UnsupportedCapabilities {
    supported: bool,
    reason: &'static str,
    ap_mode: &'static str,
}

/// Forward authenticated `/api/v1/network/*` requests to `ng-netd` over Unix Domain Socket.
///
/// Behavior when `socket_path` does not exist or refuses connection:
/// - `GET /api/v1/network/capabilities` -> HTTP 200 `{ "supported": false, "reason": "netd_unavailable", ... }`
/// - All other `/api/v1/network/*` routes -> HTTP 503 RFC 9457 Problem Details (`NETD_UNAVAILABLE`)
pub async fn proxy_to_netd(
    State(cfg): State<Arc<NetdProxyConfig>>,
    req: Request,
) -> Response {
    let sub_path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let is_capabilities = req.uri().path() == "/capabilities";

    let stream = match tokio::time::timeout(
        Duration::from_secs(2),
        UnixStream::connect(&cfg.socket_path),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        _ => {
            if is_capabilities {
                return (
                    StatusCode::OK,
                    Json(UnsupportedCapabilities {
                        supported: false,
                        reason: "netd_unavailable",
                        ap_mode: "unavailable",
                    }),
                )
                    .into_response();
            }
            return problem_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "NETD_UNAVAILABLE",
                "Host network management companion daemon (ng-netd) is not running on this host.",
            );
        }
    };

    let io = TokioIo::new(stream);
    let Ok((mut sender, conn)) = hyper::client::conn::http1::handshake(io).await else {
        return problem_json(
            StatusCode::BAD_GATEWAY,
            "NETD_HANDSHAKE_FAILED",
            "Failed to establish HTTP/1.1 connection over ng-netd Unix socket.",
        );
    };
    tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::debug!(error = %err, "ng-netd UDS client connection closed");
        }
    });

    let target_uri: Uri = match format!("http://localhost/v1{sub_path}").parse() {
        Ok(uri) => uri,
        Err(_) => {
            return problem_json(
                StatusCode::BAD_REQUEST,
                "INVALID_NETWORK_PATH",
                "Malformed network management path.",
            );
        }
    };

    // Strip Hop-by-Hop and auth headers; ng-netd verifies SO_PEERCRED UID + MainPID + /proc/<pid>/exe.
    let (mut parts, body) = req.into_parts();
    parts.uri = target_uri;
    parts.headers.remove(axum::http::header::AUTHORIZATION);
    parts.headers.remove(axum::http::header::COOKIE);
    parts
        .headers
        .insert(axum::http::header::HOST, HeaderValue::from_static("localhost"));

    let upstream_req = Request::from_parts(parts, body);
    let upstream_resp = match tokio::time::timeout(
        cfg.request_timeout,
        sender.send_request(upstream_req),
    )
    .await
    {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => {
            return problem_json(
                StatusCode::BAD_GATEWAY,
                "NETD_UPSTREAM_ERROR",
                &format!("ng-netd request failed: {err}"),
            );
        }
        Err(_) => {
            return problem_json(
                StatusCode::GATEWAY_TIMEOUT,
                "NETD_TIMEOUT",
                "ng-netd operation timed out.",
            );
        }
    };

    let (resp_parts, resp_body) = upstream_resp.into_parts();
    let collected = match resp_body.collect().await {
        Ok(bytes) => bytes.to_bytes(),
        Err(_) => {
            return problem_json(
                StatusCode::BAD_GATEWAY,
                "NETD_BODY_ERROR",
                "Failed to read response payload from ng-netd.",
            );
        }
    };
    Response::from_parts(resp_parts, Body::from(collected))
}
```

**降级体验闭环**：
- **Docker / Kubernetes / macOS 开发机**：无需启动 `ng-netd`，前端进入控制台首屏调用 `GET /api/v1/network/capabilities` 获得 `200 OK` + `{"supported": false}`，自动隐藏“宿主机网卡/Wi-Fi/AP 管理”导航菜单，零报错日志刷屏；
- **Linux 工控盒子（DEB/RPM 安装）**：`ng-netd.service` 随系统启动创建 `/run/ng-netd/api.sock`，`ng-gateway-web` 校验 JWT 与 `SYSTEM_ADMIN` RBAC 角色后转发至 UDS，并在转发前剥离 `Authorization`/`Cookie` 头防止凭证外泄。

### 2.7 生产级 systemd 单元文件与最小权限加固设计

#### 2.7.1 `deploy/linux/systemd/ng-netd.service`（最小特权伴生守护进程）

配合专有系统账户 `ng-netd`（无登录 Shell）与 polkit 策略 `/usr/share/polkit-1/rules.d/50-ng-netd.rules`（仅允许用户 `ng-netd` 调用 `org.freedesktop.NetworkManager.*` 及启停 3 个固定 `ng-gateway-{ap-setup,hostapd,dnsmasq}.service` 单元）：

```ini
[Unit]
Description=NG Gateway Network Management Companion Daemon (ng-netd)
After=NetworkManager.service dbus.service
Wants=NetworkManager.service
Before=ng-gateway.service
StartLimitIntervalSec=60s
StartLimitBurst=5

[Service]
Type=notify
NotifyAccess=main
WatchdogSec=30s
TimeoutStartSec=30s

# Dedicated unprivileged service account; socket group shared with ng-gateway
User=ng-netd
Group=ng-gateway
UMask=0007

# systemd creates /run/ng-netd owned by ng-netd:ng-gateway (0750)
RuntimeDirectory=ng-netd
RuntimeDirectoryMode=0750

# Minimal Linux capability set: nl80211/link inspection & AP interface control only
CapabilityBoundingSet=CAP_NET_ADMIN
AmbientCapabilities=CAP_NET_ADMIN

ExecStart=/opt/ng-gateway/bin/ng-netd \
    --socket /run/ng-netd/api.sock \
    --socket-mode 0660 \
    --ap-dir /var/lib/ng-gateway/ap
Restart=on-failure
RestartSec=2

# Strict filesystem & kernel sandboxing
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectKernelLogs=true
ProtectControlGroups=true
RestrictNamespaces=true
LockPersonality=true
RestrictRealtime=true
SystemCallArchitectures=native
# Only AP config directory and /run/ng-netd are writable
ReadWritePaths=/var/lib/ng-gateway/ap

# Resource guardrails (OS-level cgroup replaces application ByteBudget)
MemoryHigh=48M
MemoryMax=64M
TasksMax=64

[Install]
WantedBy=multi-user.target
```

配套 polkit 规则 `/usr/share/polkit-1/rules.d/50-ng-netd.rules`（防止 `ng-netd` 需要 root 身份操作 NM 或 systemd）：

```javascript
polkit.addRule(function(action, subject) {
    if (subject.user !== "ng-netd") {
        return polkit.Result.NOT_HANDLED;
    }
    if (action.id.indexOf("org.freedesktop.NetworkManager.") === 0) {
        return polkit.Result.YES;
    }
    if (action.id === "org.freedesktop.systemd1.manage-units") {
        var allowed = [
            "ng-gateway-ap-setup.service",
            "ng-gateway-hostapd.service",
            "ng-gateway-dnsmasq.service"
        ];
        if (allowed.indexOf(action.lookup("unit")) !== -1) {
            return polkit.Result.YES;
        }
    }
    return polkit.Result.NOT_HANDLED;
});
```

#### 2.7.2 `deploy/linux/systemd/ng-gateway.service`（彻底脱离 `User=root` 的降权主网关）

对比现网 [`deploy/linux/systemd/ng-gateway.service`](../../../deploy/linux/systemd/ng-gateway.service#L1-L48)，核心跃升如下：
1. `User=root` → **`User=ng-gateway`**，`Group=ng-gateway`，通过 `SupplementaryGroups=dialout` 获得 RS-485/RS-232 串口设备 `/dev/ttyS*`、`/dev/ttyUSB*` 读写权限；
2. **`net-debug/ping` 非 root 降权后的 ICMP 实现方案（彻底解决取消 `CAP_NET_RAW` 后的 Ping 退化）**：
   - **首选零提权方案（推荐）**：在 DEB/RPM 安装包中下发 `/etc/sysctl.d/50-ng-gateway-icmp.conf`，启用内核无特权 ICMP 组 **`net.ipv4.ping_group_range = 0 2147483647`**（或精确限定为 `ng-gateway` GID 范围），同时 `ng-gateway-web` 中 `POST /api/net-debug/ping` 将 `surge_ping` 配置为**非特权 `SOCK_DGRAM` (`IPPROTO_ICMP`)** 套接字模式，无需任何 `CAP_NET_RAW` 即可完成完整 ICMP Echo 诊断；
   - **备选代理方案**：在未放开 `ping_group_range` 的强加固内核上，自动改走 `ng-netd` UDS 接口 `POST /v1/debug/ping` 代发 ICMP；当 `ng-netd` 不可用且无 `ping_group_range`（如受限容器）时，清晰降级提示并引导使用 `POST /api/net-debug/tcp`；
   - 若部署包启用了 IEC 61850 GOOSE 纯 Rust `AF_PACKET` 二层抓包，仅按需通过 systemd drop-in 授予 `CAP_NET_RAW`（默认空 `CapabilityBoundingSet=`，零特权！）；
3. **精准最小写集合与 cgroup v2 委派铁律**：
   - 显式配置 `RuntimeDirectory=ng-gateway`（`0700`，承载主进程 PID 文件与外部插件 UDS 套接字目录）；
   - `ReadWritePaths` 完整覆盖主进程所需全部可写目录（`data`、`secrets`、`pki`、`certs`、`logs`、`drivers/custom`、`plugins/custom`、`/run/ng-gateway`），**严禁把 `/var/lib/ng-gateway/ap` 与 `/var/lib/ng-gateway/config` 加入写集合**；
   - 显式配置 **`Delegate=memory cpu pids`** + `MemoryAccounting=true` + `CPUAccounting=true` + `TasksAccounting=true`；**明确严禁设置 `ProtectControlGroups=true`！**（`ProtectControlGroups=true` 会以只读挂载 `/sys/fs/cgroup`，与 `Delegate=` 直接互斥导致 `EROFS`）；
   - 为严格遵守 Linux cgroup v2 **No Internal Processes Rule** 并兼容 Debian 12（systemd 252）/ Ubuntu 22.04（systemd 249，尚无 `DelegateSubgroup=`），`ng-gateway-bin` 在 `main()` 初始化多线程 Tokio Runtime 前执行叶节点自迁移：若检测到自身位于服务根 cgroup，则创建 `<svc_cg>/host/` 并将自身 PID 迁入 `<svc_cg>/host/cgroup.procs`，再向 `<svc_cg>/cgroup.subtree_control` 写入 `"+memory +cpu +pids"`，随后外部插件按兄弟叶节点 `<svc_cg>/plugin-<id>/` 隔离；
4. **内存与任务护栏 100% 对齐文档 10 三档硬件预设**（默认 `standard`：`MemoryHigh=768M` / `MemoryMax=1024M` / `MemorySwapMax=0` / `TasksMax=256` / `KillMode=control-group`）；
5. 彻底移除现网 `ExecStartPre=/bin/bash /opt/ng-gateway/scripts/verify-builtin.sh`（内置驱动已静态编入单一二进制，不再存在半安装 `.so` 混合版本风险）。

| 硬件预设档位（对齐文档 10） | `MemoryHigh` | `MemoryMax` | `MemorySwapMax` | `TasksMax` | Drop-in 覆写位置 |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `constrained`（512MB–1GB ARM） | `320M` | `448M` | `0` | `128` | `/etc/systemd/system/ng-gateway.service.d/profile.conf` |
| `standard`（2–4GB 4核 · 默认） | **`768M`** | **`1024M`** | **`0`** | **`256`** | 单元文件内置默认值 |
| `high`（8GB+ 8核变电站节点） | `3072M` | `4096M` | `0` | `512` | `/etc/systemd/system/ng-gateway.service.d/profile.conf` |

```ini
[Unit]
Description=NG Gateway (Industrial IoT Edge Gateway)
After=network-online.target ng-gateway-installation.service
Requires=ng-gateway-installation.service
Wants=network-online.target ng-netd.service
After=ng-netd.service
StartLimitIntervalSec=120s
StartLimitBurst=5

[Service]
Type=notify
NotifyAccess=main
WatchdogSec=30s
TimeoutStartSec=90s
TimeoutStopSec=90s

# Least-privilege execution: completely dropped from User=root!
User=ng-gateway
Group=ng-gateway
# dialout grants access to RS-485/RS-232 serial ports (/dev/ttyS*, /dev/ttyUSB*)
SupplementaryGroups=dialout
UMask=0077

# Zero Linux capabilities by default (ICMP ping uses net.ipv4.ping_group_range DGRAM socket;
# enable CAP_NET_RAW via drop-in ONLY when L2 AF_PACKET GOOSE is enabled)
CapabilityBoundingSet=
AmbientCapabilities=

EnvironmentFile=-/etc/ng-gateway/env
WorkingDirectory=/var/lib/ng-gateway
RuntimeDirectory=ng-gateway
RuntimeDirectoryMode=0700

ExecStartPre=/usr/bin/test -f /var/lib/ng-gateway/config/gateway.toml
ExecStartPre=/usr/bin/test ! -L /var/lib/ng-gateway/config/gateway.toml
ExecStart=/opt/ng-gateway/bin/ng-gateway-bin --config /var/lib/ng-gateway/config/gateway.toml
Restart=on-failure
RestartSec=2s

# Terminate main process and any runaway external plugin cgroup subtree cleanly on stop timeout
KillMode=control-group

# Filesystem & kernel hardening
# CRITICAL: NEVER set ProtectControlGroups=true! It mounts /sys/fs/cgroup read-only and breaks Delegate=.
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectKernelLogs=true
RestrictRealtime=true
LockPersonality=true
SystemCallArchitectures=native
ReadWritePaths=/var/lib/ng-gateway/data /var/lib/ng-gateway/secrets /var/lib/ng-gateway/pki /var/lib/ng-gateway/certs /var/lib/ng-gateway/logs /var/lib/ng-gateway/drivers/custom /var/lib/ng-gateway/plugins/custom /run/ng-gateway
ReadOnlyPaths=/var/lib/ng-gateway/config /etc/ng-gateway/trusted-keys

# OS-level resource guardrails (aligned with Document 10 `standard` tier) + cgroup v2 delegation
Delegate=memory cpu pids
MemoryAccounting=true
CPUAccounting=true
TasksAccounting=true
MemoryHigh=768M
MemoryMax=1024M
MemorySwapMax=0
OOMPolicy=kill
TasksMax=256
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
```

> **配套说明与 `--init-empty` CLI 契约留存**：
> 1. **明确留存 `--init-empty` CLI 契约**：`ng-gateway-bin --init-empty --config <path>` 作为唯一合法的空库初始化入口**强制保留**（供 `ng-gateway-installation.service`、Helm `installation-job.yaml` 与 Homebrew Formula 调用）。其内部严格顺序为：获取 `InstallationLock` → 首次建库并执行 `sea-orm-migration` `Migrator::up()` → 若 `/var/lib/ng-gateway/secrets/master.key` 不存在则以 `O_CREAT | O_EXCL`（`0600`）原子生成初始 KEK 并写入 `installed_run.kek_fingerprint` → 安全退出。正常启动模式若检测到持久化库缺失或 `master.key` 与 `installed_run.kek_fingerprint` 失配，**严禁静默新建空库或静默重建 KEK**，防止挂载丢失或介质故障被悄无声息掩盖；
> 2. **`ng-gateway-installation.service` 同步降权**：由 `User=root` 改为 `User=ng-gateway`，删除已废弃的 `ExecStartPre=.../verify-builtin.sh`；
> 3. **目录属主与产线刷机闭环**：`/var/lib/ng-gateway/{data,secrets,pki,certs,logs,drivers/custom,plugins/custom,config}` 归属 `ng-gateway:ng-gateway`（其中 `secrets/` 强制 `0700`、`master.key` 强制 `0600`），`/var/lib/ng-gateway/ap` 归属 `ng-netd:ng-gateway`（`hostapd.conf` `0600`）；产线母盘脱敏脚本 `golden-sanitize.sh` 与验收脚本 `verify-empty-root.sh` 必须将 `secrets/` 纳入强制清空与空目录检查并保持正确非 root 属主，杜绝全产线共享同一把 `master.key`。

---

## 三、南向拓扑 4 实体日常 CRUD、双缓冲热更新与轻量配置快照设计

### 3.1 南向 4 实体日常单步 RESTful CRUD 与 `BEGIN IMMEDIATE` 原子事务

现网 [`ng-gateway-web/src/api/boot/channel/mod.rs`](../../../ng-gateway-web/src/api/boot/channel/mod.rs#L104-L140)、`device/mod.rs`、`point/mod.rs`、`action/mod.rs` 中全部 24 个写接口被强绑在 `editor.propose` 两阶段审批流上。重构后全面恢复**工业网关直觉式单步同步 RESTful CRUD**，与北向 `app` / `app_sub` / `user` / `role` 行为 100% 统一：

| 资源 | 端点 | HTTP 方法 | 核心执行流程 |
|---|---|---|---|
| **Channel** | `/api/v1/channels` | `POST` | 校验输入 → 预构建驱动实例（不启采集）→ `BEGIN IMMEDIATE` 插入 DB + 记快照 → 原子挂载新通道并启动 → 返回 `201 Created` |
| | `/api/channels/{id}` | `PUT` / `PATCH` | 校验输入 → **双缓冲预校验热更新**（详见 §3.2）→ 成功返回 `200 OK`；失败保留旧通道运行并返回 `422`/`503` RFC 9457 错误 |
| | `/api/v1/channels/{id}/status` | `PUT` | 启用/停用通道（停用立即撤销采集并关闭驱动；启用走预校验启动），原子落库 + 热切换 |
| | `/api/v1/channels/{id}` | `DELETE` | 撤销采集任务 → 停止驱动实例 → `BEGIN IMMEDIATE` 级联删除（`ON DELETE CASCADE`）+ 记快照 → 返回 `204 No Content` |
| **Device** | `/api/v1/channels/{cid}/devices` / `/api/devices/{id}` | `POST` / `PUT` / `DELETE` | 在通道写锁保护下，校验设备模型与驱动属性 → 双缓冲重编通道采集计划与槽位索引 → `BEGIN IMMEDIATE` 落库 + 记快照 → 原子切换 |
| **Point** | `/api/devices/{did}/points` / `/api/points/{id}` / `/api/points/batch` | `POST` / `PUT` / `DELETE` | 同上；小批改点（≤500 点）直接走单事务 + 通道槽位双缓冲热切换，零草稿表 |
| **Action** | `/api/devices/{did}/actions` / `/api/actions/{id}` | `POST` / `PUT` / `DELETE` | 校验动作参数签名与驱动扩展配置 → 双缓冲更新通道动作索引 → `BEGIN IMMEDIATE` 落库 + 记快照 → 原子切换 |
| **IEC 61850 绑定** | `/api/v1/channels/{cid}/iec61850-bindings` | `GET` / `PUT` / `DELETE` | 独立子资源管理大型 RCB 报告源与 GOOSE 订阅绑定表（详见 §3.4），彻底隔离 `channel.driver_config` |
| **配置快照** | `/api/v1/channels/{cid}/snapshots`（及 `/api/v1/apps/{aid}/snapshots`） | `GET` | 分页查看该通道或北向 App 最近 N 份完整拓扑快照元数据（`id`, `scope_kind`, `scope_id`, `revision`, `operation`, `summary`, `actor_user_id`, `created_at_ms`） |
| | `/api/v1/channels/{cid}/snapshots/{sid}/diff` | `GET` | 实时计算目标快照与当前运行拓扑的结构化 JSON Diff |
| | `/api/v1/channels/{cid}/snapshots/{sid}/rollback` | `POST` | 读取快照 JSON → 走标准**双缓冲预校验热更新**一键回滚至历史版本，并追加一条新回滚快照记录 |

#### 轻量通用多实体 `config_snapshot` 表结构（与文档 05 100% 统一，替代 23 表 66 触发器）

仅保留 **1 张极简通用多实体快照表**（统一服务南向 `channel` 与北向 `app` 配置回滚），零触发器，由应用层在每次拓扑写事务提交时顺带插入（每个 `(scope_kind, scope_id)` 按配置默认保留最近 20 份，超过则在同事务内 `DELETE` 裁剪最旧行；敏感字段在快照内严格保持 `$enc:v1:aes256gcm:...` 密文态，因 AAD 绑定稳定逻辑 `uid` 而确保回滚/重建 100% 可解密）：

```sql
CREATE TABLE config_snapshot (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_kind      TEXT    NOT NULL CHECK (scope_kind IN ('channel', 'app')),
    scope_id        INTEGER NOT NULL CHECK (scope_id > 0),
    revision        INTEGER NOT NULL CHECK (revision > 0), -- Per-entity monotonically increasing revision
    operation       TEXT    NOT NULL CHECK (length(operation) BETWEEN 1 AND 64), -- 'channel.update' | 'point.batch' | 'commissioning.commit' | 'app.update' | 'rollback'
    actor_user_id   INTEGER NULL     REFERENCES user(id) ON DELETE SET NULL,
    summary         TEXT    NOT NULL CHECK (length(summary) BETWEEN 1 AND 256),
    payload_zstd    BLOB    NOT NULL CHECK (length(payload_zstd) BETWEEN 2 AND 16777216), -- Zstd-compressed canonical snapshot JSON (<= 16 MiB)
    payload_sha256  TEXT    NOT NULL CHECK (length(payload_sha256) = 64 AND payload_sha256 NOT GLOB '*[^0-9a-f]*'),
    created_at_ms   INTEGER NOT NULL CHECK (created_at_ms > 0),
    UNIQUE (scope_kind, scope_id, revision)
) STRICT;

CREATE INDEX ix_config_snapshot_scope_latest
    ON config_snapshot(scope_kind, scope_id, id DESC);
```

### 3.2 双缓冲预校验热更新（Double-Buffered Pre-Validated Hot-Reload）详细设计 — 根治 `HIGH-04`

#### 3.2.1 现网 `HIGH-04` 致命缺陷复盘
在 [`ng-gateway-core/src/configuration/mod.rs#L698-L706`](../../../ng-gateway-core/src/configuration/mod.rs#L698-L706) 与 [`#L1055-L1200`](../../../ng-gateway-core/src/configuration/mod.rs#L1055-L1200) 中，现网采用“先提交 SQLite → 强杀旧通道 → 尝试启动新通道 → 吞掉错误恒返 `200 OK`”的破坏性顺序：
- 一旦新配置包含错误参数、非法驱动配置或无法构建的协议拓扑，**旧通道已经被强行销毁，新通道激活失败且被静默吞错**，前端显示“修改成功”，工业现场产线却彻底断采！

#### 3.2.2 双缓冲预校验热更新核心时序图

重构后采用**“离线校验与 DB 静态约束预检 → 全网关独占资源仲裁 →（若同独占硬件则冻结排空控制+暂挂旧传输）→ 预热验活 → 原子提交 DB + 快照 → 迁移未变点位 SoA 状态与死区锚点并原子切槽 → 优雅退旧”**双缓冲机制，确保：
- 所有纯配置与数据库唯一性/外键错误**在触碰任何现场硬件之前**即被拦截；
- 经全网关 `ExclusiveResourceRegistry` 仲裁彻底防止跨通道抢串口/抢单主站连接；
- 任何阶段失败均自动丢弃新实例、恢复旧通道运行（若旧传输恢复失败则**绝不静默吞错**，如实上报 `previousRuntimePreserved: false` 与高危告警码），并向调用方返回明确 RFC 9457 错误：

```mermaid
sequenceDiagram
    autonumber
    actor Operator as 运维工程师 / UI
    participant Web as ng-gateway-web (Axum)
    participant Coord as HotReloadCoordinator
    participant Excl as ExclusiveResourceRegistry
    participant Ctrl as ControlService
    participant Store as ng-gateway-storage (SQLite WAL)
    participant NewInst as 新通道实例 (ChannelRuntimeHandle)
    participant Slot as ActiveChannelMap (ArcSwap)
    participant OldInst as 旧通道实例 (Active)
    participant Coll as NGCollector

    Operator->>Web: PUT /api/v1/channels/{id} (新配置)
    Web->>Coord: apply_channel_mutation(id, mutation, actor, strict_connect)

    Note over Coord: Phase 1: 通道级写锁序列化 (per-channel tokio::sync::Mutex)
    Coord->>Coord: acquire channel_write_lock(id)
    Coord->>Store: 读当前持久化拓扑，在内存合成 CandidateTopology

    Note over Coord,Store: Phase 2: 离线静态校验 + DB 唯一性/外键预检 + 全网关独占资源仲裁 (零触碰现场硬件!)
    Coord->>NewInst: Factory::validate_topology(&candidate)
    Coord->>Store: preflight_validate_channel_mutation(id, &mutation)
    Coord->>Excl: check_and_reserve_staging(id, new_excl_key)
    alt 校验失败 / DB 唯一键或外键冲突 / 独占串口或单主站已被他通道占用
        Coord-->>Web: Err(422 / 409 RFC 9457 detail, previousRuntimePreserved: true)
        Web-->>Operator: 明确错误（旧通道与现场总线全程零触碰！）
    end
    Coord->>NewInst: Factory::build_runtime_handle(&candidate) -> Arc<dyn ChannelRuntimeHandle>

    Note over Coord,OldInst: Phase 3: 分级启动策略 (仅当通道启用时)
    alt 同通道占用同一独占硬件 (old_key == new_key，如同一串口/单连接PLC/单主站104/BRCB)
        Note over Coord,Ctrl: 强制冻结并排空在途物理控制写帧，避免半帧断口或抢锁!
        Coord->>Ctrl: quiesce_channel(id, drain_timeout) -> ControlFreezeGuard
        Coord->>Coll: pause_channel(id)
        Coord->>OldInst: suspend_transport(drain_deadline)
    end
    Coord->>NewInst: start(strict_connect) [timeout = start_timeout]
    alt 新驱动启动/握手失败
        NewInst-->>Coord: Err(StartupError)
        Coord->>NewInst: stop(3s) & release staging Excl reservation
        opt 若曾暂停旧传输
            Coord->>OldInst: resume_transport(resume_deadline)
            alt 恢复成功
                Coord->>Coll: resume_channel(id) & 释放 ControlFreezeGuard
                Coord-->>Web: Err(422/503, previousRuntimePreserved: true)
            else 恢复也失败 (严禁静默吞错!)
                Coord->>OldInst: 标记 Degraded/Reconnecting + 触发后台重连 + ERROR 告警
                Coord-->>Web: Err(503 CHANNEL_ROLLBACK_DEGRADED, previousRuntimePreserved: false)
            end
        end
    end

    Note over Coord,Store: Phase 4: SQLite BEGIN IMMEDIATE 原子提交 + 写入 config_snapshot
    Coord->>Store: BEGIN IMMEDIATE → 更新拓扑 + 写入 config_snapshot → COMMIT
    alt SQLite 写入失败（如磁盘满）
        Store-->>Coord: Err(DbError)
        Coord->>Coord: rollback_staged(...)（如实报告 previousRuntimePreserved）
        Coord-->>Web: Err(500 DB 提交失败)
    end

    Note over Coord,Slot: Phase 5: 继承未变点位 SoA 值与死区锚点 + 原子切槽 + 优雅退旧
    Coord->>Coord: ChannelSoaStore::migrate_for_topology(old.state -> new.state)
    Coord->>Slot: swap_active_slot(id, Arc::new(NewInst))
    Coord->>Excl: commit_ownership(id, new_excl_key)
    Coord->>Coll: rebind_channel(id, NewInst) & 释放 ControlFreezeGuard
    Coord->>OldInst: graceful_retire(stop(5s)) [异步后台回收]
    Coord-->>Web: Ok(ChannelDetailView + revision)
    Web-->>Operator: 200 OK (确认新版本已生效，未变点位零闪烁零重报风暴)
```

> **工业现场弱网细节区分（极其重要）**：
> 在真实工业现场，修改一个通道的名称或点位时，远端 PLC 可能正处于暂时断电维护状态。此时“驱动能否连上远端 TCP IP”与“配置本身是否合法且驱动能否正确启动状态机”是两件事：
> - **强失败（必须阻断更新并保留旧通道）**：配置语法/范围错误、DB 唯一键/外键冲突、目标串口/单连接对端被其他通道占用、串口/网卡参数非法、TLS 证书损坏、IEC 61850 RCB/GOOSE 绑定不一致、点位类型/地址冲突、本地监听端口绑定失败、驱动初始化崩溃。
> - **弱网后台重连（允许提交成功并在状态中显式标注 `Connecting`/`Reconnecting`）**：通道参数合法且驱动监督循环成功启动，仅远端 PLC 暂不可达。调用方可通过查询参数 `?strict_connect=true`（默认 `false`）选择是否要求在 HTTP 响应前必须完成一次远端协议握手，彻底兼顾“修改配置不因设备离线被卡死”与“配置错误绝不静默断采”。

#### 3.2.3 Rust 状态机与数据结构核心实现骨架（`ChannelRuntimeHandle` + `ExclusiveResourceRegistry` + 无损 SoA 迁移）

> **SPI 与编译 DAG 对齐**：底层内置驱动 `SouthwardDriver` 保持原生 Rust 2024 RPITIT AFIT（非 `dyn`），热路径 100k pts/s 采集循环在 `ng-gateway-spi` 提供的单态化适配器 `MonomorphizedDriverRunner<D: SouthwardDriver>` 内零 `Box::pin` 静态内联执行；`HotReloadCoordinator` 与 `ng-gateway-core` 通过极薄 `dyn`-compatible 的 **`ChannelRuntimeHandle`** 控制面边界统一调度（内置驱动与外部 gRPC-UDS 插件 100% 同构），守住 12 核心 Crate 无环并行 DAG。

```rust
//! Double-buffered pre-validated hot-reload coordinator for southward channels.
//!
//! Hardened guarantees:
//! 1. Dispatches control-plane lifecycle via dyn-compatible `ChannelRuntimeHandle` (not dyn SouthwardDriver).
//! 2. Preflights DB uniqueness/FK constraints BEFORE touching any physical hardware or field bus.
//! 3. Arbitrates cross-channel exclusive hardware via gateway-wide `ExclusiveResourceRegistry`.
//! 4. Quiesces and drains in-flight `ControlService` write frames before exclusive handover.
//! 5. Accurately classifies single-session PLCs/BRCBs as `ExclusiveHardware` and dual-openable AF_PACKET GOOSE as `SharedNetwork`.
//! 6. Never swallows rollback `resume_transport()` failures; reports `previousRuntimePreserved: false` with alert code.
//! 7. Migrates live point values & deadband anchors via `ChannelSoaStore::migrate_for_topology` on cutover.

use arc_swap::ArcSwap;
use dashmap::DashMap;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Gateway-wide canonical key for an exclusive physical or peer-level resource.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ExclusiveResourceKey {
    /// Canonicalized OS serial device path (resolved via `fs::canonicalize` so `/dev/serial/by-id/...`
    /// and `/dev/ttyUSB0` collapse to the exact same key).
    SerialPort(PathBuf),
    /// Single-session / single-master networked industrial peer that rejects or evicts a second session
    /// (e.g., Modbus RTU-over-TCP serial server in 1-conn mode, legacy S7-200/300, single-master IEC 104 RTU,
    /// or IEC 61850 BRCB holding exclusive `ResvTms` reservation).
    PeerExclusiveEndpoint {
        protocol: &'static str,
        host: String,
        port: u16,
    },
}

/// Exclusive resource class declared by a channel handle / factory to guide handover behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceExclusivity {
    /// Supports concurrent dual sessions during Make-Before-Break preflight:
    /// standard multi-session TCP/UDP/TLS clients (Modbus TCP, OPC UA, modern multi-slot S7)
    /// AND dual-openable Linux `AF_PACKET` GOOSE sockets (kernel ref-counts `PACKET_MR_MULTICAST` per fd).
    SharedNetwork,
    /// Cannot open a second concurrent session against the same hardware/peer:
    /// RS-485/RS-232 serial ports, Modbus RTU-over-TCP single-connection serial servers,
    /// legacy single-slot S7, single-master IEC 104, and IEC 61850 BRCB with `ResvTms`.
    /// Supports driver default declaration AND explicit channel-level `single_session_peer: bool`.
    ExclusiveHardware(ExclusiveResourceKey),
}

/// Thin dyn-compatible control-plane handle implemented by `MonomorphizedDriverRunner<D>`
/// (for static built-in AFIT `SouthwardDriver`s) and `GrpcDriverAdapter` (for external plugins).
#[async_trait::async_trait]
pub trait ChannelRuntimeHandle: Send + Sync + 'static {
    /// Declare whether this channel holds an exclusive serial or single-session peer resource.
    fn resource_exclusivity(&self) -> ResourceExclusivity;

    /// Start the channel supervision/protocol session (`strict_connect` enforces live handshake before return).
    async fn start(&self, strict_connect: bool) -> DriverResult<()>;

    /// Pause and release the underlying serial/single-session transport FD while keeping compiled state warm.
    async fn suspend_transport(&self, deadline: Instant) -> DriverResult<()>;

    /// Re-open the suspended transport FD during rollback after a staged candidate fails.
    async fn resume_transport(&self, deadline: Instant) -> DriverResult<()>;

    /// Gracefully drain and terminate this runtime generation within `deadline`.
    async fn stop(&self, deadline: Instant) -> DriverResult<()>;
}

/// Gateway-wide registry arbitrating exclusive hardware ownership across ALL channels.
#[derive(Default)]
pub struct ExclusiveResourceRegistry {
    owners: parking_lot::Mutex<HashMap<ExclusiveResourceKey, i32>>,
}

impl ExclusiveResourceRegistry {
    /// Verify `key` is either free or already owned by `channel_id`; reject cross-channel conflicts.
    pub fn ensure_available_for(
        &self,
        channel_id: i32,
        key: &ExclusiveResourceKey,
    ) -> Result<(), HotReloadError> {
        let guard = self.owners.lock();
        if let Some(&owner_id) = guard.get(key) {
            if owner_id != channel_id {
                return Err(HotReloadError::ExclusiveResourceInUse {
                    resource: format!("{key:?}"),
                    owner_channel_id: owner_id,
                });
            }
        }
        Ok(())
    }

    /// Atomically update ownership after successful cutover (releasing any previous key held by `channel_id`).
    pub fn commit_ownership(&self, channel_id: i32, new_key: Option<ExclusiveResourceKey>) {
        let mut guard = self.owners.lock();
        guard.retain(|_, &mut owner| owner != channel_id);
        if let Some(key) = new_key {
            guard.insert(key, channel_id);
        }
    }
}

/// Explicit outcome of rolling back a failed staged candidate; never hides a broken resume!
#[derive(Debug, Clone)]
pub struct RollbackOutcome {
    pub previous_runtime_preserved: bool,
    pub rollback_error: Option<String>,
}

/// Immutable live runtime bundle for a single southward channel.
/// Readers (collector, forwarder, control, WS monitor) access this lock-free via `ArcSwap`.
pub struct LiveChannelHandle {
    pub channel_id: i32,
    /// Monotonically increasing revision matching `config_snapshot.revision`.
    pub revision: u64,
    /// Compiled topology snapshot (devices, points, actions, slot table).
    pub topology: Arc<ChannelTopologySnapshot>,
    /// Unified dyn-compatible control-plane handle (built-in monomorphized runner or external gRPC).
    pub handle: Arc<dyn ChannelRuntimeHandle>,
    /// Lock-free SoA + Per-Slot Seqlock state store for this channel.
    pub state: Arc<ChannelSoaStore>,
    /// Cancellation token scoped strictly to this generation of the channel.
    pub cancel: CancellationToken,
}

/// Atomic state slot for one channel: holds a write serializer and the lock-free live handle.
pub struct ChannelSlot {
    /// Serializes all configuration mutations on this channel (never held by data-plane readers).
    write_lock: Mutex<()>,
    /// Current active generation (`None` if disabled or deleted).
    active: ArcSwap<Option<Arc<LiveChannelHandle>>>,
}

/// Coordinator executing double-buffered pre-validated hot-reload across all channels.
pub struct HotReloadCoordinator {
    slots: DashMap<i32, Arc<ChannelSlot>>,
    exclusive_resources: Arc<ExclusiveResourceRegistry>,
    control: Arc<ControlService>,
    storage: Arc<GatewayStorage>,
    registry: Arc<StaticDriverRegistry>,
    collector: Arc<CollectorSupervisor>,
    start_timeout: Duration,
    handover_drain_timeout: Duration,
}

impl HotReloadCoordinator {
    /// Atomically apply a topology mutation to `channel_id` using hardened double-buffered pre-validation.
    pub async fn apply_mutation(
        &self,
        channel_id: i32,
        mutation: ChannelMutation,
        actor_user_id: Option<i32>,
        strict_connect: bool,
    ) -> Result<HotReloadReceipt, HotReloadError> {
        let slot = self
            .slots
            .entry(channel_id)
            .or_insert_with(|| {
                Arc::new(ChannelSlot {
                    write_lock: Mutex::new(()),
                    active: ArcSwap::from_pointee(None),
                })
            })
            .clone();

        // Phase 1: Serialize mutations on this channel only (other channels unaffected).
        let _guard = slot.write_lock.lock().await;
        let previous = slot.active.load_full();

        // Synthesize candidate topology in memory without touching live DB or hardware yet.
        let current_persisted = self.storage.load_channel_topology(channel_id).await?;
        let candidate = current_persisted.apply_in_memory(&mutation)?;
        let next_revision = current_persisted.revision + 1;

        // Phase 2: Offline config validation + Phase 2.5 DB uniqueness/FK preflight BEFORE hardware!
        let factory = self.registry.get(&candidate.driver_type)?;
        factory.validate_topology(&candidate)?;
        self.storage
            .preflight_validate_channel_mutation(channel_id, &mutation)
            .await
            .map_err(HotReloadError::PersistencePreflight)?;

        let candidate_excl = if candidate.enabled {
            factory.resource_exclusivity(&candidate)?
        } else {
            ResourceExclusivity::SharedNetwork
        };
        let new_excl_key = match &candidate_excl {
            ResourceExclusivity::ExclusiveHardware(key) => {
                // Reject cross-channel serial port / single-session PLC collisions before touching bus.
                self.exclusive_resources.ensure_available_for(channel_id, key)?;
                Some(key.clone())
            }
            ResourceExclusivity::SharedNetwork => None,
        };

        let staged = if candidate.enabled {
            let new_cancel = CancellationToken::new();
            let staged_state = Arc::new(ChannelSoaStore::new(candidate.points.len()));
            let new_handle = factory
                .build_runtime_handle(&candidate, Arc::clone(&staged_state), new_cancel.clone())
                .await
                .map_err(HotReloadError::DriverBuild)?;
            Some(Arc::new(LiveChannelHandle {
                channel_id,
                revision: next_revision,
                topology: Arc::new(candidate.clone()),
                handle: new_handle,
                state: staged_state,
                cancel: new_cancel,
            }))
        } else {
            None
        };

        // Phase 3: Preflight startup.
        // Only perform Break-Before-Make when the SAME channel keeps the SAME exclusive key.
        // Switching to a different free serial port (`old_key != new_key`) uses zero-interruption Make-Before-Break!
        let old_excl_key = previous.as_deref().and_then(|old| match old.handle.resource_exclusivity() {
            ResourceExclusivity::ExclusiveHardware(key) => Some(key),
            ResourceExclusivity::SharedNetwork => None,
        });
        let exclusive_handover =
            staged.is_some() && old_excl_key.is_some() && old_excl_key == new_excl_key;

        // Mandatory: quiesce & drain in-flight physical control write frames BEFORE suspending hardware!
        let mut control_freeze = None;
        if exclusive_handover {
            if let Some(old) = previous.as_deref() {
                control_freeze = Some(
                    self.control
                        .quiesce_channel(channel_id, self.handover_drain_timeout)
                        .await
                        .map_err(HotReloadError::ControlDrainTimeout)?,
                );
                self.collector.pause_channel(channel_id).await;
                let drain_deadline = Instant::now() + self.handover_drain_timeout;
                if let Err(err) = old.handle.suspend_transport(drain_deadline).await {
                    self.collector.resume_channel(channel_id).await;
                    drop(control_freeze);
                    return Err(HotReloadError::SuspendFailed(err.to_string()));
                }
            }
        }

        if let Some(new_handle) = &staged {
            let start_res = tokio::time::timeout(
                self.start_timeout,
                new_handle.handle.start(strict_connect),
            )
            .await;

            match start_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    let rb = self
                        .rollback_staged(new_handle, previous.as_deref(), exclusive_handover)
                        .await;
                    drop(control_freeze);
                    return Err(HotReloadError::ActivationFailed {
                        detail: err.to_string(),
                        previous_runtime_preserved: rb.previous_runtime_preserved,
                        rollback_error: rb.rollback_error,
                    });
                }
                Err(_) => {
                    let rb = self
                        .rollback_staged(new_handle, previous.as_deref(), exclusive_handover)
                        .await;
                    drop(control_freeze);
                    return Err(HotReloadError::ActivationTimeout {
                        timeout: self.start_timeout,
                        previous_runtime_preserved: rb.previous_runtime_preserved,
                        rollback_error: rb.rollback_error,
                    });
                }
            }
        }

        // Phase 4: Commit DB mutation + config_snapshot in a single `BEGIN IMMEDIATE` transaction.
        let snapshot_id = match self
            .storage
            .commit_channel_mutation_with_snapshot(
                channel_id,
                next_revision,
                &mutation,
                &candidate,
                actor_user_id,
            )
            .await
        {
            Ok(id) => id,
            Err(db_err) => {
                if let Some(new_handle) = &staged {
                    let rb = self
                        .rollback_staged(new_handle, previous.as_deref(), exclusive_handover)
                        .await;
                    drop(control_freeze);
                    return Err(HotReloadError::PersistenceAfterStart {
                        detail: db_err.to_string(),
                        previous_runtime_preserved: rb.previous_runtime_preserved,
                        rollback_error: rb.rollback_error,
                    });
                }
                drop(control_freeze);
                return Err(HotReloadError::PersistencePreflight(db_err));
            }
        };

        // Phase 5: Carry over unchanged point values & deadband anchors via `ChannelSoaStore::migrate_for_topology`,
        // then perform lock-free ArcSwap cutover and graceful retirement of old generation.
        let final_staged = match (staged, previous.as_deref()) {
            (Some(new_handle), Some(old_handle)) => {
                let migrated = ChannelSoaStore::migrate_for_topology(
                    &old_handle.state,
                    &self.collector.snapshot_writer_states(channel_id).await,
                    &old_handle.topology.point_slot_index,
                    &new_handle.topology.point_fingerprints,
                );
                Some((new_handle, Some(migrated)))
            }
            (Some(new_handle), None) => Some((new_handle, None)),
            (None, _) => None,
        };

        self.exclusive_resources.commit_ownership(channel_id, new_excl_key);
        match final_staged {
            Some((new_handle, migrated_state)) => {
                if let Some(migrated) = migrated_state {
                    let promoted = Arc::new(LiveChannelHandle {
                        channel_id: new_handle.channel_id,
                        revision: new_handle.revision,
                        topology: Arc::clone(&new_handle.topology),
                        handle: Arc::clone(&new_handle.handle),
                        state: migrated.store,
                        cancel: new_handle.cancel.clone(),
                    });
                    slot.active.store(Arc::new(Some(Arc::clone(&promoted))));
                    self.collector
                        .rebind_channel_with_writer_state(
                            channel_id,
                            promoted,
                            migrated.writer_states,
                        )
                        .await;
                } else {
                    slot.active.store(Arc::new(Some(Arc::clone(&new_handle))));
                    self.collector.rebind_channel(channel_id, new_handle).await;
                }
            }
            None => {
                slot.active.store(Arc::new(None));
                self.collector.remove_channel(channel_id).await;
            }
        }
        drop(control_freeze);

        if let Some(old) = previous.as_deref().cloned() {
            tokio::spawn(async move {
                old.cancel.cancel();
                let _ = old.handle.stop(Instant::now() + Duration::from_secs(5)).await;
            });
        }

        Ok(HotReloadReceipt {
            channel_id,
            revision: next_revision,
            snapshot_id,
        })
    }

    /// Cleanly tear down a failed staged handle and truthfully report whether the previous
    /// exclusive transport was restored. NEVER swallows `resume_transport` errors!
    async fn rollback_staged(
        &self,
        staged: &LiveChannelHandle,
        previous: Option<&Arc<LiveChannelHandle>>,
        exclusive_handover: bool,
    ) -> RollbackOutcome {
        staged.cancel.cancel();
        let _ = staged.handle.stop(Instant::now() + Duration::from_secs(3)).await;

        if !exclusive_handover {
            return RollbackOutcome {
                previous_runtime_preserved: previous.is_some(),
                rollback_error: None,
            };
        }

        let Some(old) = previous else {
            return RollbackOutcome {
                previous_runtime_preserved: false,
                rollback_error: None,
            };
        };

        let resume_deadline = Instant::now() + self.handover_drain_timeout;
        match old.handle.resume_transport(resume_deadline).await {
            Ok(()) => {
                self.collector.resume_channel(old.channel_id).await;
                RollbackOutcome {
                    previous_runtime_preserved: true,
                    rollback_error: None,
                }
            }
            Err(resume_err) => {
                // High-severity degraded state: mark channel Reconnecting, emit ERROR alert,
                // schedule background supervision recovery, and report truthfully to caller.
                tracing::error!(
                    channel_id = old.channel_id,
                    error = %resume_err,
                    alert_code = "CHANNEL_ROLLBACK_DEGRADED",
                    "Failed to resume previous exclusive transport after staged reload failure"
                );
                self.collector.mark_degraded_reconnecting(old.channel_id).await;
                RollbackOutcome {
                    previous_runtime_preserved: false,
                    rollback_error: Some(resume_err.to_string()),
                }
            }
        }
    }
}
```

**错误响应规范（RFC 9457 `application/problem+json`）**：
- 配置校验/驱动构造失败：`422 Unprocessable Entity`，`type: "urn:ng-gateway:error:channel-validation-failed"`，携带明确字段定位与 `"previousRuntimePreserved": true`；
- 跨通道串口或单主站独占资源冲突：`409 Conflict`，`type: "urn:ng-gateway:error:resource-in-use"`，携带 `"ownerChannelId"` 与 `"previousRuntimePreserved": true`；
- 驱动启动超时或硬件打开失败（旧传输恢复成功）：`503 Service Unavailable`，`type: "urn:ng-gateway:error:channel-activation-failed"`，`"previousRuntimePreserved": true`；
- **旧独占传输恢复失败（高危降级）**：`503 Service Unavailable`，`code: "CHANNEL_ROLLBACK_DEGRADED"`，如实返回 **`"previousRuntimePreserved": false`** 与 `"rollbackError"`，绝不谎报旧通道健康。

### 3.3 IEC 61850 大型报告/GOOSE 绑定表剥离方案（彻底消灭 `retained_driver_fields`）

#### 3.3.1 根源分析
如 [`ng-gateway-southward/iec61850/src/config.rs#L539-L556`](../../../ng-gateway-southward/iec61850/src/config.rs#L539-L556) 与 [`goose/configuration.rs#L195-L212`](../../../ng-gateway-southward/iec61850/src/goose/configuration.rs#L195-L212) 所示，现网把体积可达数 MB 的 `reportSources: Vec<ReportSource>`（每个 RCB 含上百个 `ReportMember` + `ReportPoint` 映射）与 `sources: Vec<GooseSource>` 直接内嵌在 `channel.driver_config` JSON 字段内。结果导致普通表单编辑通道 IP/端口时被迫发明畸形的 `retained_driver_fields: Vec<String>` 差分协议（[`ng-gateway-domain/src/domain/channel.rs#L91-L129`](../../../ng-gateway-domain/src/domain/channel.rs#L91-L129)）。

#### 3.3.2 独立关联表与子资源重构方案

1. **`channel.driver_config` 瘦身为纯连接/传输参数（<2 KB）**：
   - MMS 模式仅保留 `protocol: "mms"`、`transport`（TCP/TLS 主机端口与证书路径）、`association`（ISO/MMS 选择器）、`limits`（PDU 长度、超时等标量上限）；
   - GOOSE 模式仅保留 `protocol: "goose"`、`capture`（Linux 物理网卡名、缓冲帧上限）、`limits`（解码深度/帧长上限）。
   - **所有南向驱动通道配置结构体、请求 DTO、数据库仓储彻底删除 `retained_driver_fields` 字段与相关合并代码！**
2. **新增独立关联表 `iec61850_channel_binding`（与文档 05 100% 统一）**：
   ```sql
   CREATE TABLE iec61850_channel_binding (
       id            INTEGER PRIMARY KEY AUTOINCREMENT,
       channel_id    INTEGER NOT NULL REFERENCES channel(id) ON DELETE CASCADE,
       binding_kind  TEXT    NOT NULL CHECK (binding_kind IN ('report_source', 'goose_source')),
       binding_key   TEXT    NOT NULL CHECK (length(binding_key) BETWEEN 1 AND 256), -- report_source: rcb_ref; goose_source: source_id 或 gocbRef
       report_id     TEXT    NULL     CHECK (report_id IS NULL OR length(report_id) <= 1024),
       conf_rev      INTEGER NOT NULL CHECK (conf_rev > 0),
       enabled       INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
       binding_json  TEXT    NOT NULL CHECK (json_valid(binding_json) AND json_type(binding_json) = 'object'
                                             AND length(CAST(binding_json AS BLOB)) <= 4194304), -- <= 4 MiB 单块绑定载荷
       created_at_ms INTEGER NOT NULL CHECK (created_at_ms > 0),
       updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
   ) STRICT;

   CREATE UNIQUE INDEX ux_iec61850_binding_key
       ON iec61850_channel_binding(channel_id, binding_kind, binding_key);
   CREATE UNIQUE INDEX ux_iec61850_report_id
       ON iec61850_channel_binding(channel_id, report_id)
       WHERE binding_kind = 'report_source' AND report_id IS NOT NULL;
   CREATE INDEX ix_iec61850_channel_enabled
       ON iec61850_channel_binding(channel_id, binding_kind, enabled, id);
   ```
3. **新增专属子资源端点 `/api/v1/channels/{id}/iec61850-bindings`**：
   - `GET /api/v1/channels/{id}/iec61850-bindings?kind=report_source|goose_source&page=1&page_size=50`：分页查询绑定列表，支持按 `binding_key` 过滤，前端日常编辑通道连接参数时**完全无需拉取或回传任何绑定数据**；
   - `PUT /api/v1/channels/{id}/iec61850-bindings`：批量替换/增量更新该通道的报告源或 GOOSE 订阅表，内部自动走 §3.2 **双缓冲预校验热更新**；
   - `DELETE /api/v1/channels/{id}/iec61850-bindings/{binding_id}`：删除单条绑定并热更新。
4. **驱动加载装配**：`HotReloadCoordinator` 在加载 `driver_type == "iec61850"` 的 `ChannelTopologySnapshot` 时，自动按 `channel_id` 查询 `iec61850_channel_binding` 拼装进驱动运行态配置对象；修改普通通道连接参数（`PUT /api/v1/channels/{id}`）时，数据库 `iec61850_channel_binding` 表自然原封不动保留！

### 3.4 精简版 Commissioning 批量导入工作台设计

彻底删除 [`commissioning.sql`](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql) 的 **23 张表、66 个触发器、25 个索引** 及 [`ng-gateway-repository/src/commissioning/`](../../../ng-gateway-repository/src/commissioning/mod.rs)（14,853 LOC）与 [`ng-gateway-core/src/commissioning/`](../../../ng-gateway-core/src/commissioning/mod.rs)（5,614 LOC）。

面向真实大规模批量接入场景（一次导入几千个 Modbus/S7 Excel 点位、一份变电站 `.scd`/`.icd`/`.cid` 文件、或在线浏览 OPC UA/IEC 104/MMS 节点树），设计一套 **~900 LOC 纯内存 TTL 临时草稿工作台**：

```mermaid
flowchart LR
    S1["1. 数据源接入<br/>• 上传 Excel (.xlsx, ≤20MB)<br/>• 上传 SCL (.icd/.scd/.cid, 容错解析)<br/>• 在线浏览 (OPC UA / IEC 104 / MMS)"]
    S2["2. 内存态 DraftSession<br/>DashMap&lt;Uuid, DraftSession&gt;<br/>• 最大并发会话: 16<br/>• 空闲 TTL: 30min 自动回收<br/>• 零 SQLite 落盘、零原件封存"]
    S3["3. 筛选与实时 Diff 预览<br/>• 工程师勾选/取消/修改点位<br/>• 对比当前 DB 拓扑生成 Add/Update/Delete Diff"]
    S4["4. 单事务确认提交<br/>POST /api/commissioning/sessions/{id}/commit<br/>• 校验基准 revision 防并发覆盖<br/>• 走双缓冲预校验热更新 + 写 1 条 config_snapshot<br/>• 成功后立即释放内存会话"]

    S1 --> S2 --> S3 --> S4
```

**核心数据模型与安全限额**：
- **无状态/内存临时会话 (`CommissioningSessionStore`)**：
  - `max_sessions = 16`（超限按 LRU 淘汰最久未活跃会话或返回 `429`）；
  - `session_ttl = Duration::from_secs(1800)`（后台每 60s 清理过期会话）；
  - `max_upload_bytes = 20 * 1024 * 1024`（20 MiB，通过 Axum `DefaultBodyLimit` 强制限流）；
  - `max_candidates_per_session = 50_000`（普通工业单通道足够，内存峰值 < 30 MB）；
- **仅保留 5 个干净 API 端点**（替代现网 20+ 个复杂草稿/候选/原件/核验路由）：
  1. `POST /api/commissioning/sessions`：创建会话（支持 `multipart/form-data` 上传 Excel/SCL，或 `application/json` 发起 OPC UA/IEC 104/MMS 在线浏览），返回 `session_id` + `base_revision` + 候选摘要与解析 Warning（如 SCL 非标 `<Private>` 扩展告警，不拒收合法设备文件）；
  2. `GET /api/commissioning/sessions/{id}/candidates?page=1&page_size=100&q=...`：内存分页检索与过滤候选设备/点位/绑定；
  3. `PATCH /api/commissioning/sessions/{id}/selection`：批量勾选/取消候选条目或局部覆写点位属性；
  4. `GET /api/commissioning/sessions/{id}/diff`：基于当前通道数据库拓扑实时计算 `Added / Modified / Removed` 预览差异及冲突提示；
  5. `POST /api/commissioning/sessions/{id}/commit`：校验 `base_revision`（若期间有人改过通道返回 `409 Conflict` 提示刷新 Diff）→ 合并为单次 `ChannelMutation::BatchReplace` → 触发 §3.2 **双缓冲预校验热更新** → 成功后销毁内存会话。
- **解析器务实化**：
  - Excel 解析器位于唯一持有 `calamine` 的 `ng-gateway-web`，支持标准计算后的单元格缓存值读取（不再粗暴拒绝所有带公式的现场点表）；
  - IEC 61850 SCL 解析器复用 `ng-proto-iec61850` 容错 XML/SCL 提取器（带 XML 深度/字节/实体扩展安全上限），**彻底不调用任何 XSD 1.0/1.1 沙箱子进程，不要求导入 `.nsd` 规范包**。

---

## 四、极简工业控制链路详细设计

### 4.1 彻底清除的冗余控制与核验模块

| 删除模块 | 原路径 | 涉及 LOC / 表 | 删除理由 |
|---|---|---|---|
| **投运被动窗口核验** | [`ng-gateway-core/src/commissioning/verification/`](../../../ng-gateway-core/src/commissioning/verification/mod.rs) + `repository/src/commissioning/verification/` | ~2,673 LOC / 4 张表 | 现场调试直接通过 WebSocket 实时监控验证点位值与质量即可，网关无需维护常驻监督窗口与证据压缩表 |
| **持久化反馈恢复守护** | [`ng-gateway-core/src/control/feedback/`](../../../ng-gateway-core/src/control/feedback/mod.rs) | 912 LOC / 2 张表 | 遥控后比对遥信变位属于 SCADA/EMS 或边缘规则引擎职责，网关无需建 `Drop` 抢救队列与后台 `recover_lost` 守护 |
| **流式 JSON 证据字节探测器** | [`ng-gateway-core/src/control/evidence.rs`](../../../ng-gateway-core/src/control/evidence.rs) | 188 LOC | 为单条审计诊断信息做流式 AST 字节/深度预算属于极端过度设计，截断至 4 KiB UTF-8 边界即可 |
| **重型控制仓储与物理授权表** | [`ng-gateway-repository/src/control_operation/`](../../../ng-gateway-repository/src/control_operation/mod.rs) + [`control_authority/`](../../../ng-gateway-repository/src/control_authority/mod.rs) | 9,371 LOC / 13 张表 | 将单次遥控拆成 `claim` / `occupancy` / `capacity` / `discovery` / `authority` / `exposure` / `broker_ingress` 13 张表违背边缘单机本质 |
| **析构顺序租约壳** | `RetainedControlInvocation` / `BackingOwner<NGResult<()>, Shared<DataLease>>` / `control/admission.rs` | ~2,500 LOC | 随 `ByteBudget` 废除一并消失 |

### 4.2 保留精华的极简工业控制闭环架构（~500 LOC 核心 + 1 张表）

砍掉冗余外壳后，**工业现场真正性命攸关的 6 项防误动控制纪律必须 100% 保留且实现得更干净透彻**：

```mermaid
flowchart LR
    REQ["控制请求<br/>(Web REST / 北向 MQTT/OPC UA)"]
    G1["1. RBAC 鉴权 + 写权限校验<br/>• JWT 角色 / 北向 App 授权<br/>• Point.access_mode ∈ {Write, ReadWrite}"]
    G2["2. RequestId 幂等查重<br/>• 内存 TTL 缓存 (10min) +<br/>  control_audit.request_id UNIQUE<br/>• 命中同 ID 直接返回原结果或 409 In-Progress"]
    G3["3. 目标物理坐标互斥锁<br/>• DashMap&lt;ControlCoordKey, InFlightGuard&gt;<br/>• 同一通道+设备+物理地址禁止并发冲突遥控<br/>• RAII Drop 自动释放"]
    G4["4. 独立于 HTTP 生命周期的绝对截止执行<br/>• tokio::spawn + Instant 绝对 deadline<br/>• 客户端断连不撕裂正在进行的 SBO"]
    G5["5. 原生 SBO + ControlSendPhase 防重放状态机<br/>• 单调阶段位图 (bitmask)<br/>• 已下发阶段永不自动重放<br/>• 超时显式返回 OutcomeUnknown"]
    G6["6. 单张 control_audit 审计落盘<br/>• 写前落 PENDING，终态 UPDATE<br/>• 崩溃重启后遗留 PENDING 自动标 CRASH_UNKNOWN"]

    REQ --> G1 --> G2 --> G3 --> G4 --> G5 --> G6
```

#### 4.2.1 `ControlSendPhase` 防重放位图状态机

沿用并精简 [`ng-gateway-models/src/control/phase.rs`](../../../ng-gateway-models/src/control/phase.rs#L14-L57) 的精华设计，确保工业遥控（尤其 IEC 104 / IEC 61850 / 未来 DNP3 的 Select-Before-Operate）在任何网络抖动或内部重试下**绝对不会对同一操作重复发送两次 `Operate` 或 `Action`**：

```mermaid
stateDiagram-v2
    [*] --> Pending: 写入 control_audit (phase_mask = 0)
    Pending --> Selected: grant(Select / SelectWithValue)<br/>phase_mask |= 0x04 / 0x08
    Pending --> Operated: 直接控: grant(ParameterWrite / Action / Operate)<br/>phase_mask |= 0x01 / 0x02 / 0x10
    Selected --> Operated: SBO 执行: grant(Operate)<br/>phase_mask |= 0x10
    Selected --> Cancelled: SBO 撤选: grant(Cancel)<br/>phase_mask |= 0x20
    Operated --> Succeeded: 协议肯定确认 (Positive Ack)
    Operated --> Failed: 协议否定确认 (Negative Ack)
    Operated --> OutcomeUnknown: 超过绝对 deadline / 链路断开<br/>(严禁自动重试!)
    Selected --> Failed: Select 拒绝或超时
    Cancelled --> CancelledDone: 撤选完成
    Succeeded --> [*]
    Failed --> [*]
    OutcomeUnknown --> [*]
    CancelledDone --> [*]
```

#### 4.2.2 精简 `ControlService` 核心 Rust 实现骨架

```rust
//! Minimalist, safety-critical industrial control coordinator (~500 LOC total in crate).
//!
//! Guarantees:
//! - RBAC & point AccessMode enforcement
//! - RequestId idempotency (in-memory hot map + SQLite UNIQUE constraint)
//! - Target physical coordinate mutual exclusion (RAII lock guard)
//! - Monotonic `ControlSendPhase` anti-replay bitmask
//! - Detached execution (`tokio::spawn`) with monotonic `Instant` absolute deadline

use dashmap::{mapref::entry::Entry, DashMap};
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

/// Canonical physical coordinate key preventing concurrent conflicting commands
/// to the same physical actuator (even if mapped via different point/action aliases).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ControlCoordKey {
    pub channel_id: i32,
    pub device_id: i32,
    /// Protocol-normalized physical target key (e.g., Modbus coil addr, IEC 104 IOA, IEC 61850 CO ref).
    pub physical_target: String,
}

/// Anti-replay monotonic phase fence passed into the driver's `execute_control` invocation.
/// Each phase bit can transition from 0 -> 1 at most once; re-granting an already set bit is rejected.
#[derive(Debug, Default)]
pub struct PhaseFence {
    mask: AtomicU8,
}

impl PhaseFence {
    /// Atomically claim permission to transmit `phase` on the wire.
    /// Returns `Err(ControlError::PhaseReplayBlocked)` if `phase` was already transmitted.
    pub fn grant_once(&self, phase: ControlSendPhase) -> Result<(), ControlError> {
        let bit = phase.bit();
        let prev = self.mask.fetch_or(bit, Ordering::AcqRel);
        if (prev & bit) != 0 {
            return Err(ControlError::PhaseReplayBlocked(phase));
        }
        Ok(())
    }

    /// Snapshot the bitmask of phases already transmitted onto the wire.
    pub fn transmitted_mask(&self) -> u8 {
        self.mask.load(Ordering::Acquire)
    }
}

/// Terminal control execution outcome stored in `control_audit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlStatus {
    Pending,
    Succeeded,
    Failed,
    Cancelled,
    /// Wire transmission started (e.g. `Operate` sent) but confirmation timed out or link dropped.
    /// Callers MUST NOT blindly retry; operators should verify field telemetry first.
    OutcomeUnknown,
    /// Gateway crashed/restarted while operation was `Pending`.
    CrashUnknown,
}

/// RAII guard that removes the physical coordinate lock when control execution finishes.
struct CoordLockGuard {
    locks: Arc<DashMap<ControlCoordKey, String>>,
    key: ControlCoordKey,
}

impl Drop for CoordLockGuard {
    fn drop(&mut self) {
        self.locks.remove(&self.key);
    }
}

/// Truncate diagnostic text to at most 4 KiB on a valid UTF-8 character boundary.
pub fn truncate_diagnostic(input: &str) -> String {
    const MAX_BYTES: usize = 4096;
    if input.len() <= MAX_BYTES {
        return input.to_owned();
    }
    let mut end = MAX_BYTES;
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...(truncated)", &input[..end])
}
```

**关键实现细节**：
- **HTTP 断连隔离**：`execute()` 通过 `tokio::spawn` 在后台任务完成 SBO/写点全流程与 `control_audit` 终态更新，并通过 `oneshot::Receiver` 将结果返给 HTTP/北向调用方；即便 HTTP 客户端中途断连，后台任务仍遵循 `deadline = Instant::now() + timeout` 完整跑完或安全撤选，绝不半途丢弃正在进行的遥控状态机。
- **崩溃恢复一行 SQL**：网关冷启动时执行一条幂等 SQL 即可完成崩溃收口（无需常驻恢复守护，与文档 05 `control_audit` 列名及 `state` `CHECK` 枚举 100% 一致）：
  ```sql
  UPDATE control_audit
     SET state = 'crash_unknown',
         error_message = 'gateway restarted before terminal confirmation',
         finished_at_ms = strftime('%s','now') * 1000
   WHERE state IN ('pending', 'dispatched');
  ```

#### 4.2.3 单张精简 `control_audit` 表结构（与文档 05 100% 统一，替代 17 张控制/核验表）

```sql
CREATE TABLE control_audit (
    id              INTEGER PRIMARY KEY AUTOINCREMENT, -- 单调递增序列，天然兼任键集游标
    operation_id    TEXT    NOT NULL UNIQUE CHECK (length(operation_id) = 36),
    principal       TEXT    NOT NULL CHECK (length(principal) BETWEEN 1 AND 128),  -- 'user:<id>' 或 'app:<id>'
    actor_user_id   INTEGER NULL     REFERENCES user(id) ON DELETE SET NULL,
    source_kind     TEXT    NOT NULL CHECK (source_kind IN ('rest', 'northward_rpc', 'northward_write')),
    idempotency_key TEXT    NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 256),
    channel_id      INTEGER NOT NULL CHECK (channel_id > 0),
    device_id       INTEGER NOT NULL CHECK (device_id > 0),
    target_kind     TEXT    NOT NULL CHECK (target_kind IN ('point', 'action')),
    target_id       INTEGER NOT NULL CHECK (target_id > 0),
    physical_target TEXT    NOT NULL CHECK (length(physical_target) BETWEEN 1 AND 256), -- Protocol coordinate (e.g. 'IOA=4001', 'HR:100')
    phase_mask      INTEGER NOT NULL DEFAULT 0 CHECK (phase_mask >= 0 AND phase_mask <= 255), -- Bitmask of ControlSendPhase transmitted on wire
    request_json    TEXT    NOT NULL CHECK (json_valid(request_json) AND length(CAST(request_json AS BLOB)) <= 32768),
    state           TEXT    NOT NULL CHECK (state IN ('pending', 'dispatched', 'succeeded', 'rejected', 'failed', 'timeout', 'cancelled', 'outcome_unknown', 'crash_unknown')),
    error_message   TEXT    NULL     CHECK (error_message IS NULL OR length(CAST(error_message AS BLOB)) <= 4096),
    result_json     TEXT    NULL     CHECK (result_json IS NULL OR (json_valid(result_json) AND length(CAST(result_json AS BLOB)) <= 32768)),
    created_at_ms   INTEGER NOT NULL CHECK (created_at_ms > 0),
    finished_at_ms  INTEGER NULL     CHECK (finished_at_ms IS NULL OR finished_at_ms >= created_at_ms),
    UNIQUE (principal, idempotency_key)
) STRICT;

CREATE INDEX ix_control_audit_unresolved ON control_audit(id DESC) WHERE state IN ('pending', 'dispatched');
CREATE INDEX ix_control_audit_created_id ON control_audit(created_at_ms DESC, id DESC);
CREATE INDEX ix_control_audit_channel_state ON control_audit(channel_id, state, id DESC);
```

- **自动滚动清理**：后台每日（或按配置保留天数，默认 30 天 / 最多 100,000 行）按 `created_at_ms` 异步清理已终结的历史审计记录（保护触发器 `trg_control_audit_no_delete_active` 阻断删除活跃 `pending`/`dispatched` 行），防止工控机 Flash 空间无限增长。

---

## 五、离线静态 UI 托管极简设计 & 全平台端口/TLS 统一规范

### 5.1 静态 UI 托管极简架构（4,693 LOC → ≤120 LOC，削减 97.4%）

彻底删除 [`ng-gateway-ui-artifact`](../../../ng-gateway-ui-artifact/src/lib.rs)（1,499 行）、[`ng-gateway-ui-manifest`](../../../ng-gateway-ui-manifest/src/lib.rs)（812 行）、[`ng-gateway-web/src/static_ui/`](../../../ng-gateway-web/src/static_ui/mod.rs)（2,382 行）以及 `cap-std`、`cap-fs-ext` 依赖。

**设计要点**：
1. **双模式统一抽象（`WebUiMode::Embedded` / `WebUiMode::Filesystem`）**：
   - **Embedded 模式（单二进制 / Homebrew / DEB 默认）**：使用仓内已锁定的 `rust-embed = "8.13.0"` 直接嵌入 Vite 构建目录 `ng-gateway-web/ui-dist`（前端 `vite-plugin-compression` 在构建期直接生成 `.br` 与 `.gz` 预压缩副本，零运行时压缩 CPU 开销）；
   - **Filesystem 模式（本地开发 / 自定义皮肤覆盖）**：直接使用 `tower-http = "0.6"` 的 `ServeDir::new(root).precompressed_br().precompressed_gzip().fallback(ServeFile::new(root.join("index.html")))`，天然内置路径穿越防护、`Range`/`206`、条件请求与预压缩协商。
2. **缓存与 ETag 精准策略**：
   - `/assets/*`（Vite 带内容哈希的 JS/CSS/字体文件）：`Cache-Control: public, max-age=31536000, immutable`；
   - `index.html` 与所有 SPA 路由回退页：`Cache-Control: no-cache, must-revalidate`，确保网关升级后浏览器立即加载新版本入口；
   - `ETag`：Embedded 模式直接使用 `rust-embed` 编译期算好的 SHA-256 摘要（`"\"<hex>\""`），命中 `If-None-Match` 直接返回 `304 Not Modified`。
3. **API / WS 前缀严格不回退**：以 `/api`、`/ws`、`/health`、`/metrics` 开头的未知路径必须返回 `404 Not Found` JSON，绝不回退渲染 `index.html`。

#### 完整 ≤120 行 Axum 0.8 实现骨架（`ng-gateway-web/src/static_ui.rs`）

```rust
//! Minimalist static UI hosting using `rust-embed 8.13` (embedded) and `tower-http 0.6` (filesystem).

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    Router,
};
use std::path::PathBuf;
use tower_http::services::{ServeDir, ServeFile};

/// Static Web UI hosting configuration.
#[derive(Debug, Clone)]
pub enum StaticUiConfig {
    /// Disable UI serving (headless API-only mode).
    Disabled,
    /// Serve UI assets compiled directly into the gateway binary.
    #[cfg(feature = "ui-embedded")]
    Embedded,
    /// Serve UI assets from a local filesystem directory (e.g., `./ui-dist`).
    Filesystem { root: PathBuf },
}

#[cfg(feature = "ui-embedded")]
#[derive(rust_embed::RustEmbed)]
#[folder = "ui-dist/"]
struct EmbeddedUiAssets;

/// Attach static UI fallback routes to the Axum router without shadowing `/api`, `/ws`, `/health`.
pub fn mount_static_ui<S: Clone + Send + Sync + 'static>(
    router: Router<S>,
    cfg: &StaticUiConfig,
) -> Router<S> {
    match cfg {
        StaticUiConfig::Disabled => router,
        #[cfg(feature = "ui-embedded")]
        StaticUiConfig::Embedded => router.fallback(serve_embedded_ui),
        StaticUiConfig::Filesystem { root } => {
            let service = ServeDir::new(root)
                .precompressed_br()
                .precompressed_gzip()
                .fallback(ServeFile::new(root.join("index.html")));
            router.fallback_service(service)
        }
    }
}

/// Embedded UI handler with SPA fallback, build-time `.br`/`.gz` negotiation, and `ETag` / `304`.
#[cfg(feature = "ui-embedded")]
async fn serve_embedded_ui(uri: Uri, req_headers: HeaderMap) -> Response {
    let raw_path = uri.path().trim_start_matches('/');
    // Never mask missing API / WS / health endpoints with SPA HTML.
    if matches!(raw_path.split('/').next(), Some("api" | "ws" | "health" | "metrics")) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let requested = if raw_path.is_empty() { "index.html" } else { raw_path };
    let (resolved, is_spa) = if EmbeddedUiAssets::get(requested).is_some() {
        (requested, requested == "index.html")
    } else {
        ("index.html", true)
    };

    // Negotiate build-time precompressed `.br` / `.gz` variants (zero runtime CPU overhead).
    let accept_enc = req_headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let candidate = if accept_enc.contains("br") {
        EmbeddedUiAssets::get(&format!("{resolved}.br"))
            .map(|f| (f, Some("br")))
            .or_else(|| EmbeddedUiAssets::get(resolved).map(|f| (f, None)))
    } else if accept_enc.contains("gzip") {
        EmbeddedUiAssets::get(&format!("{resolved}.gz"))
            .map(|f| (f, Some("gzip")))
            .or_else(|| EmbeddedUiAssets::get(resolved).map(|f| (f, None)))
    } else {
        EmbeddedUiAssets::get(resolved).map(|f| (f, None))
    };

    let Some((file, encoding)) = candidate else {
        return StatusCode::NOT_FOUND.into_response();
    };

    // Compute strong ETag from compile-time SHA-256 hash supplied by rust-embed.
    let etag = format!("\"{}\"", &hex::encode(file.metadata.sha256_hash())[..16]);
    if req_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == etag)
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }

    let mime = mime_guess::from_path(resolved).first_or_octet_stream();
    let cache_ctrl = if !is_spa && resolved.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache, must-revalidate"
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header(header::CACHE_CONTROL, cache_ctrl)
        .header(header::ETAG, etag)
        .header(header::VARY, "Accept-Encoding");
    if let Some(enc) = encoding {
        builder = builder.header(header::CONTENT_ENCODING, HeaderValue::from_static(enc));
    }

    builder
        .body(Body::from(file.data.into_owned()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
```

*(精确计 **115 行**，严格 ≤120 行；涵盖开关控制、嵌入式与目录双模式、API 前缀防误回退、预压缩 `.br`/`.gz` 协商、`ETag`/`304` 与强弱缓存分级)*

### 5.2 全平台默认端口统一与 TLS 明文关闭策略

现网端口在各分发介质中严重分裂：根目录 [`gateway.toml#L251`](../../../gateway.toml#L251)、[`deploy/docker/resources/gateway.toml#L216`](../../../deploy/docker/resources/gateway.toml#L216)（其第 6 行注释竟自相矛盾地写着 `8978/8979`）和 [`deploy/helm/ng-gateway/values.yaml#L120-L121`](../../../deploy/helm/ng-gateway/values.yaml#L120-L121) 写为 `5678/5679`，而 Linux 包 [`deploy/linux/resources/gateway.toml#L216`](../../../deploy/linux/resources/gateway.toml#L216)、Homebrew [`deploy/homebrew/resources/gateway.toml#L204`](../../../deploy/homebrew/resources/gateway.toml#L204) 及 [`postinstall.sh#L193-L198`](../../../deploy/linux/scripts/hooks/postinstall.sh#L193-L198) 为 `8978/8979`。

**锁定统一基线**：
1. **全平台默认端口唯一标准**：
   - 明文 HTTP 端口：**`8978`**（仅在 `web.tls.mode = "disabled"` 或显式开启 `web.tls.allow_plaintext_http = true` 时监听）；
   - TLS HTTPS 端口：**`8979`**；
   - 同步修正 `gateway.toml`、`deploy/docker/resources/gateway.toml`、`deploy/linux/resources/gateway.toml`、`deploy/homebrew/resources/gateway.toml`、`deploy/helm/ng-gateway/values.yaml` 及 Rust 默认结构体常量，**仓库内彻底清零 `5678`/`5679`**。
2. **开启 TLS 默认关闭明文 `8978`（根治 `HIGH-05` 凭证降级暴露面，与文档 10/11 `[web.tls]` 100% 统一）**：
   ```toml
   [web]
   host = "0.0.0.0"
   port = 8978

   [web.tls]
   mode = "managed"              # "disabled" | "provided" | "managed" (单一枚举消除双字段非法状态)
   port = 8979
   allow_plaintext_http = false  # 开启 TLS 后默认彻底关闭 8978 明文 HTTP！
   certificate = "./certs/cert.pem"
   private_key = "./certs/key.pem"
   ```
   - 当 `web.tls.mode != "disabled"` 且 `web.tls.allow_plaintext_http = false`（生产默认）：进程**仅绑定 `8979` (HTTPS)**，完全不打开 `8978` 套接字，杜绝管理员误连明文提交 JWT/登录密码；
   - 若工业隔离局域网确需兼容旧明文接入，必须由运维显式在配置文件中将 `web.tls.allow_plaintext_http = true`；
   - 配套健康检查脚本（`postinstall.sh`、Helm `livenessProbe`/`readinessProbe`、`ServiceMonitor`/`PodMonitor`、Docker `HEALTHCHECK`）统一按 `[web.tls]` 开关探测 `https://127.0.0.1:8979/health/ready` 或 `http://127.0.0.1:8978/health/ready`。

---

## 六、清除“测试自证肿瘤”全量清单

现网为迎合 `ng-gateway-xtask` 白盒自证校验，通过 `#[cfg(ng_measurement)]` 穿透 **53 个源码文件（含 52 个首方文件与测试）**，挂载 **12 个专用测量环境变量**，甚至在生产热路径中硬编码特定测试点名与 26 MB 预分配二进制追踪缓冲区。重构将**一次性连根拔除，实现生产代码零测量条件编译**。

### 6.1 根清单与 Profile 清理点

- [`Cargo.toml#L96-L97`](../../../Cargo.toml#L96-L97)：删除 `unexpected_cfgs = { level = "deny", check-cfg = ["cfg(ng_measurement)"] }` 中的 `cfg(ng_measurement)` 豁免声明；
- [`Cargo.toml#L595-L596`](../../../Cargo.toml#L595-L596)：彻底删除 `[profile.measurement]` 与 `[profile.fault-injection]`。

### 6.2 12 个 `NG_MEASURE_*` 环境变量与专用观测模块（全部整文件删除）

在 [`ng-gateway-app/src/observations/mod.rs#L29-L43`](../../../ng-gateway-app/src/observations/mod.rs#L29-L43) 中集中挂载的 **12 个专用环境变量**及分散在各 crate 的额外变量（`NG_MEASURE_COLLECTION_PREPARE_PHASE`、`NG_MEASURE_COLLECTION_IMAGE_TSV`）全部随下表专用观测文件一并删除：

| 环境变量 | 绑定专用观测文件（整文件删除） | LOC | 恶性硬编码/污染证据 |
|---|---|---:|---|
| `NG_GATEWAY_OBSERVATION_STATUS` | [`ng-gateway-app/src/observations/mod.rs`](../../../ng-gateway-app/src/observations/mod.rs) | 133 | 退出期独立起线程刷盘回执，拦截主进程生命周期 |
| `NG_MEASURE_INGRESS_SAMPLES` | [`ng-gateway-core/src/performance_observer.rs`](../../../ng-gateway-core/src/performance_observer.rs) | 358 | 侵入南向采集热路径记录逐批微秒样本 |
| `NG_MEASURE_COMMISSIONING_SAMPLES` | [`ng-gateway-core/src/southward/commissioning_observation.rs`](../../../ng-gateway-core/src/southward/commissioning_observation.rs) | 170 | 南向投运专用白盒钩子 |
| `NG_MEASURE_COMMISSIONING_HANDOFF` | [`ng-gateway-core/src/northward/commissioning_observation.rs`](../../../ng-gateway-core/src/northward/commissioning_observation.rs) | 209 | **硬编码 `device_name != "RTU_0_0"`（L162）+ 预分配 26 MB (`2*1000*250*2*26`，L21) + 自定义魔数 `b"NGOUT003"`（L207）** |
| `NG_MEASURE_COLLECTION_PREPARE_TSV` / `*_PHASE` | [`ng-gateway-core/src/collector/preparation_observer.rs`](../../../ng-gateway-core/src/collector/preparation_observer.rs) | 262 | 采集准备阶段专用 TSV 写盘记录器 |
| `NG_MEASURE_FANOUT_ACTOR_TRACE` | [`ng-gateway-core/src/northward/actor/fanout_trace.rs`](../../../ng-gateway-core/src/northward/actor/fanout_trace.rs) | 204 | 北向扇出 Actor 专用 TSV 追踪文件 |
| `NG_MEASURE_DIRTY_TRACE` | [`ng-gateway-core/src/dirty_observation.rs`](../../../ng-gateway-core/src/dirty_observation.rs) | 397 | **硬编码 `NGValue::UInt16`、`MAX_ROWS = 200_000`、`MAX_CHANGED_POINTS = 100`** |
| `NG_GATEWAY_MAPPING_DELIVERY_TRACE` | [`ng-gateway-core/src/northward/mapped_delivery_observation.rs`](../../../ng-gateway-core/src/northward/mapped_delivery_observation.rs) | 347 | **硬编码 `sample.point_key.strip_prefix("p1-0-")`（L128）+ `NGValue::UInt16` + `MAX_ROWS = 65_536`** |
| `NG_MEASURE_SNAPSHOT_PUBLICATIONS` | [`ng-gateway-core/src/southward/snapshot_observation.rs`](../../../ng-gateway-core/src/southward/snapshot_observation.rs) | 131 | 状态快照发布次数专用探针 |
| `NG_MEASURE_SNAPSHOT_READERS` | [`ng-gateway-web/src/snapshot_observation.rs`](../../../ng-gateway-web/src/snapshot_observation.rs) | 216 | Web 监控快照读路径专用探针 |
| `NG_MEASURE_MONITOR_TRACE` | [`ng-gateway-web/src/observation.rs`](../../../ng-gateway-web/src/observation.rs) | 198 | WebSocket 实时监控帧追踪写盘 |
| `NG_MEASURE_NATIVE_ABI_TRACE` | [`ng-gateway-native/src/collection_observation.rs`](../../../ng-gateway-native/src/collection_observation.rs) + [`native/src/observer.rs`](../../../ng-gateway-native/src/observer.rs) + [`sdk/src/ffi/observer.rs`](../../../ng-gateway-sdk/src/ffi/observer.rs) + [`sdk/src/ffi/preparation_measurement.rs`](../../../ng-gateway-sdk/src/ffi/preparation_measurement.rs) + [`sdk/src/measurement.rs`](../../../ng-gateway-sdk/src/measurement.rs) | 828 | 随 C ABI v5 与 `ng-gateway-native` 整块删除 |
| *(其余辅助白盒观测文件)* | [`core/src/observer.rs`](../../../ng-gateway-core/src/observer.rs)、[`core/src/southward/observations.rs`](../../../ng-gateway-core/src/southward/observations.rs)、[`core/src/engineering/observed.rs`](../../../ng-gateway-core/src/engineering/observed.rs)、[`northward-codec/src/observation.rs`](../../../ng-gateway-northward-codec/src/observation.rs)、[`sdk/src/southward/commissioning/observation.rs`](../../../ng-gateway-sdk/src/southward/commissioning/observation.rs) | 1,638 | 全部白盒测试自证专用文件，整文件删除 |

> **特别揪出的热路径硬编码污点**：除专用观测文件外，[`ng-gateway-core/src/southward/ingress/collection.rs#L838`](../../../ng-gateway-core/src/southward/ingress/collection.rs#L838) 竟在南向核心采集入站函数中直接写着 `.strip_prefix("p1-0-")`！必须连同该文件全部 23 处 `#[cfg(ng_measurement)]` 一并清除。

### 6.3 全部 53 个含 `#[cfg(ng_measurement)]` 源码文件精确清理矩阵

按 Crate 分组列出仓内每一处 `#[cfg(ng_measurement)]`（共 53 个文件、210 处出现点），确保重构收尾时 `rg "ng_measurement"` 结果为 **0**：

| Crate | 文件路径与精确 `#[cfg(ng_measurement)]` 出现次数 | 清理动作 |
|---|---|---|
| **`ng-gateway-app` (1)** | [`src/lib.rs`](../../../ng-gateway-app/src/lib.rs) (1) | Crate 合并入 `ng-gateway-bin`，删除 `observations` 挂载 |
| **`ng-gateway-bin` (1)** | [`src/main.rs`](../../../ng-gateway-bin/src/main.rs) (9) | 删除 `ObservationRun::start`/`finish_before` 及全局分配器观测钩子 |
| **`ng-gateway-core` 生产 (15)** | [`src/southward/ingress/collection.rs`](../../../ng-gateway-core/src/southward/ingress/collection.rs) (23，含硬编码 `"p1-0-"`)、[`src/southward/state/mod.rs`](../../../ng-gateway-core/src/southward/state/mod.rs) (19)、[`src/northward/latest_delivery.rs`](../../../ng-gateway-core/src/northward/latest_delivery.rs) (18)、[`src/collection/plan.rs`](../../../ng-gateway-core/src/collection/plan.rs) (11)、[`src/collector/mod.rs`](../../../ng-gateway-core/src/collector/mod.rs) (9)、[`src/southward/ingress/mod.rs`](../../../ng-gateway-core/src/southward/ingress/mod.rs) (7)、[`src/northward/actor/mod.rs`](../../../ng-gateway-core/src/northward/actor/mod.rs) (5)、[`src/performance_observer.rs`](../../../ng-gateway-core/src/performance_observer.rs) (5)、[`src/northward/canonical_batch.rs`](../../../ng-gateway-core/src/northward/canonical_batch.rs) (4)、[`src/southward/ingress/preparation/mod.rs`](../../../ng-gateway-core/src/southward/ingress/preparation/mod.rs) (3)、[`src/lib.rs`](../../../ng-gateway-core/src/lib.rs) (2)、[`src/northward/mod.rs`](../../../ng-gateway-core/src/northward/mod.rs) (2)、[`src/southward/mod.rs`](../../../ng-gateway-core/src/southward/mod.rs) (2)、[`src/southward/state/snapshot.rs`](../../../ng-gateway-core/src/southward/state/snapshot.rs) (2)、[`src/southward/ingress/preparation/patches.rs`](../../../ng-gateway-core/src/southward/ingress/preparation/patches.rs) (1) | 剥离全部条件编译探针、`*Receipt`/`*Trace` 字段与 `performance_observer.rs`；保留纯 Prometheus 指标计数 |
| **`ng-gateway-core` 测试 (5)** | [`tests/unit/southward/ingress/mod.rs`](../../../ng-gateway-core/tests/unit/southward/ingress/mod.rs) (9)、[`tests/unit/southward/state_and_dirty_profile.rs`](../../../ng-gateway-core/tests/unit/southward/state_and_dirty_profile.rs) (4)、[`tests/unit/northward/delivery_profile.rs`](../../../ng-gateway-core/tests/unit/northward/delivery_profile.rs) (2)、[`tests/unit/southward/ingress/native_driver/mod.rs`](../../../ng-gateway-core/tests/unit/southward/ingress/native_driver/mod.rs) (2)、[`tests/unit/collection_planner.rs`](../../../ng-gateway-core/tests/unit/collection_planner.rs) (1) | 改写为标准业务单元测试与 `criterion` 独立微基准，删除测量环境分支 |
| **`ng-gateway-web` (4)** | [`src/api/boot/ws/monitor.rs`](../../../ng-gateway-web/src/api/boot/ws/monitor.rs) (11)、[`src/api/boot/ws/common.rs`](../../../ng-gateway-web/src/api/boot/ws/common.rs) (8)、[`src/api/boot/ws/transfer.rs`](../../../ng-gateway-web/src/api/boot/ws/transfer.rs) (2)、[`src/lib.rs`](../../../ng-gateway-web/src/lib.rs) (2) | 迁移至 Axum WebSocket 时直接删除所有测量追踪钩子与 `observation.rs` / `snapshot_observation.rs` |
| **`ng-gateway-northward-codec` (4)** | [`src/payload/compiled.rs`](../../../ng-gateway-northward-codec/src/payload/compiled.rs) (5)、[`src/mapping/mod.rs`](../../../ng-gateway-northward-codec/src/mapping/mod.rs) (3)、[`src/payload/mod.rs`](../../../ng-gateway-northward-codec/src/payload/mod.rs) (2)、[`src/lib.rs`](../../../ng-gateway-northward-codec/src/lib.rs) (1) | 删除 `src/observation.rs` 及编解码热路径条件分支 |
| **`ng-gateway-native` (5)** | [`src/collection/mod.rs`](../../../ng-gateway-native/src/collection/mod.rs) (12)、[`src/operation/mod.rs`](../../../ng-gateway-native/src/operation/mod.rs) (7)、[`src/sample_batch/mod.rs`](../../../ng-gateway-native/src/sample_batch/mod.rs) (5)、[`src/operation/collection_plan.rs`](../../../ng-gateway-native/src/operation/collection_plan.rs) (2)、[`src/lib.rs`](../../../ng-gateway-native/src/lib.rs) (1) | 整 Crate 删除（随 C ABI v5 退役） |
| **`ng-gateway-sdk` (6)** | [`src/ffi/southward_instance/collection.rs`](../../../ng-gateway-sdk/src/ffi/southward_instance/collection.rs) (2)、[`tests/support/sdk_build_identity.rs`](../../../ng-gateway-sdk/tests/support/sdk_build_identity.rs) (2)、[`build_identity/source_roles.rs`](../../../ng-gateway-sdk/build_identity/source_roles.rs) (1)、[`src/ffi/mod.rs`](../../../ng-gateway-sdk/src/ffi/mod.rs) (1)、[`src/ffi/northward_binary.rs`](../../../ng-gateway-sdk/src/ffi/northward_binary.rs) (1)、[`src/lib.rs`](../../../ng-gateway-sdk/src/lib.rs) (1) | 随旧 `ng-gateway-sdk` 退役并重构为 `ng-gateway-spi` 彻底清除 |
| **驱动/北向/协议 (3)** | [`ng-gateway-northward/kafka/src/handle/mod.rs`](../../../ng-gateway-northward/kafka/src/handle/mod.rs) (5)、[`ng-gateway-southward/modbus/src/lib.rs`](../../../ng-gateway-southward/modbus/src/lib.rs) (3)、[`ng-gateway-protocols/cjt188/tests/admission.rs`](../../../ng-gateway-protocols/cjt188/tests/admission.rs) (1) | 清理 `#[cfg(ng_measurement)]` 探针与全局分配器测试钩子 |
| **`ng-gateway-xtask` (9)** | [`src/verify/profilers/mod.rs`](../../../ng-gateway-xtask/src/verify/profilers/mod.rs) (4)、[`src/architecture/compiler_audit/qualification.rs`](../../../ng-gateway-xtask/src/architecture/compiler_audit/qualification.rs) (2)、[`src/build_artifacts.rs`](../../../ng-gateway-xtask/src/build_artifacts.rs) (2)、[`src/architecture/compiler_audit/mod.rs`](../../../ng-gateway-xtask/src/architecture/compiler_audit/mod.rs) (1)、[`src/isolated_compiler.rs`](../../../ng-gateway-xtask/src/isolated_compiler.rs) (1)、[`src/verify/gateway/assembly/mod.rs`](../../../ng-gateway-xtask/src/verify/gateway/assembly/mod.rs) (1)、[`src/verify/gateway/commissioning/images/mod.rs`](../../../ng-gateway-xtask/src/verify/gateway/commissioning/images/mod.rs) (1)、[`src/verify/release/inputs.rs`](../../../ng-gateway-xtask/src/verify/release/inputs.rs) (1)、[`tests/unit/mms_observer.rs`](../../../ng-gateway-xtask/tests/unit/mms_observer.rs) (1) | 随 `xtask` 96% 瘦身整块删除 |

**替代可观测性基线（零侵入生产二进制）**：
- 吞吐、延迟与端到端数据一致性压测统一采用**黑盒集成测试夹具**：启动真实生产 Release 二进制 `ng-gateway-bin` ↔ 外部协议模拟器（Modbus/IEC 104/OPC UA）↔ 外部消费端（Kafka/MQTT），通过 `/metrics`（Prometheus 直方图与计数器）与下游实际落盘消息完成独立验收，彻底消灭“测量版本 ≠ 生产版本”的自证悖论。

---

## 七、分阶段实施清单与独立验收标准

为确保架构瘦身按序推进、每步均有可编译可验证的清晰里程碑，按全局 v4.0 零返工 7 阶段路线图（**`Stage 1` → `Stage 6`**，严格对齐 [00-master-redesign-plan.md](00-master-redesign-plan.md) §4.3 原子会话）分阶段实施：

| 阶段 / 会话 | 核心交付物与执行步骤 | 独立验收标准（正例 + 必测反例） |
|---|---|---|
| **Stage 1（`S1.2`）：清除生产自证肿瘤** | 1. 删除全部 17+ 个专用观测文件、53 处 `#[cfg(ng_measurement)]`、12 个 `NG_MEASURE_*` 变量、`[profile.measurement]` 及硬编码 `"p1-0-"` / `"RTU_0_0"` *(并行 `S1.1` 同步完成 `xtask` 97% 瘦身与 7 大协议对端提取)*。 | • `rg "ng_measurement\|NG_MEASURE_\|NGOUT003\|RTU_0_0\|p1-0-"` 在全部生产 `src/` 目录命中 **0**；<br/>• 全工作区 `cargo check --workspace --all-targets -j 2` 绿灯。 |
| **Stage 2（`S2.8`–`S2.9`）：独立 Linux `ng-netd` 伴生进程与离线 `ng-iec61850-lint` 落地** | 1. (`S2.8`) 直上 Rust 2024 新建 `crates/ng-netd`（仅 `cfg(target_os = "linux")`，~2.2k LOC），实现原生 `zbus 6.0` `#[proxy]`、白名单 AP 验证器、原子落盘、`SO_PEERCRED`（UID + PID + `/proc/<pid>/exe`）主进程精准鉴权、非 root ICMP ping 与 16+2 个 `/v1/*` UDS 端点；<br/>2. (`S2.9`) 迁出 `ng-gateway-xsd` 与 11.5k NSD 编译器至离线 CLI `crates/ng-iec61850-lint`，解除运行时 XSD/NSD 引用。 | • **反例（`HIGH-02` & 同 UID 横向提权根治）**：`PUT /api/v1/network/ap` 传入 `ssid: "evil\nctrl_interface_group=0"` 一律返回 `400`；以同 `UID=ng-gateway` 运行非 `ng-gateway-bin` 进程直连 `/run/ng-netd/api.sock` 被 `SO_PEERCRED` 立即拒绝；<br/>• `ng-netd` 鉴权正反例/SSRF/AP 注入拦截与协议单测全绿；`ng-iec61850-lint` 离线校验真实 `.icd/.scd/.cid` 样件正反例通过。 |
| **Stage 3（`S3.1`–`S3.2`）：统一端口 `8978/8979` 与 21 表新基线 Schema 一次性写对** | 1. (`S3.1`) 基于已就位的 `ng-gateway-types` 编写 `sea-orm-migration` 新基线 Schema：删除 23 张 `commissioning_*` 表与 66 个触发器及 16 张冗余控制/授权/核验表，一次性落地 **21 张核心 `STRICT` 表 / 2 个保护触发器**（含通用 `config_snapshot`、`iec61850_channel_binding` 与单张 `control_audit` 表）；<br/>2. (`S3.2`) 全平台配置文件与默认常量统一端口 **`8978` (HTTP) / `8979` (HTTPS)**（`[web.tls] allow_plaintext_http = false`），清零 `5678`/`5679`。 | • `rg "5678\|5679"` 在 `gateway.toml`、`deploy/` 及源码默认配置中命中 **0**；<br/>• 开启 `[web.tls]` (`mode != "disabled"`, `allow_plaintext_http = false`) 默认配置下，`ss -tlnp` 仅见 `8979` 监听，连接 `127.0.0.1:8978` 返回 `ECONNREFUSED`（反例）；<br/>• SQLite 生产表数量 **= 21 张核心表**，轻量保护触发器 **= 2 个**（`trg_control_audit_no_delete_active` + `trg_installed_run_singleton`），业务状态机/字节记账触发器 **= 0**。 |
| **Stage 4（`S4.3`–`S4.5`）：单步 CRUD、双缓冲热更新、极简控制、≤120L `static_ui.rs` 与旧模块物理清零** | 1. (`S4.3`) 废除 `Channel`/`Device`/`Point`/`Action` 写路径中的 `editor.propose` 与 `retained_driver_fields`，落地单步 RESTful CRUD + `/api/v1/channels/{id}/iec61850-bindings` 子资源、`HotReloadCoordinator` 双缓冲预校验热更新引擎（`ChannelRuntimeHandle` + DB 预检 + `ExclusiveResourceRegistry` + 在途控制冻结排空 + 失败显式告警 + `ChannelSoaStore::migrate_for_topology`）+ 配置快照 diff/一键回滚、~900 行纯内存 TTL `CommissioningSessionStore`（Excel/容错 SCL/在线浏览 → Diff → 单事务提交）；<br/>2. (`S4.3`) 删除 `commissioning/verification/`、`control/feedback/`、`control/evidence.rs`，落地 ~500 LOC `ControlService`（RBAC + `idempotency_key` 幂等 + `ControlCoordKey` 互斥 + `PhaseFence` 防重放 + 独立 `tokio::spawn` 绝对截止超时）；<br/>3. (`S4.4`–`S4.5`) 在 Axum 0.8 `ng-gateway-web` 落地 ≤120 行 `static_ui.rs`（`rust-embed 8.13` + `tower-http 0.7.1::ServeDir`）、~200 行 `NetdProxyClient` 与非 root `ping_group_range` DGRAM ICMP Ping；**物理删除** `ng-gateway-core/src/network/`（19.2k LOC）、`ng-gateway-ui-artifact`、`ng-gateway-ui-manifest` 与 `ng-gateway-compression`。 | • **正例（UI）**：Embedded/Filesystem 双模式访问 `/`、`/assets/*.js`、`/channels/1`（SPA 回退）均返回正确 `Content-Type` / `Cache-Control` / `ETag` 及二次 `304`；<br/>• **反例（UI）**：`GET /api/nonexistent` 返回 `404 JSON` 而非 `index.html`；Filesystem 模式 `GET /../../etc/passwd` 返回 `404`；<br/>• **降级与权限**：停止 `ng-netd` 或在 macOS/Docker 启动网关，`GET /api/v1/network/capabilities` 返回 `200 {"supported": false}`，其余网络写接口返回 `503`；Linux 实机验证 `ps -eo user,comm` 显示 `ng-gateway-bin` 以 `ng-gateway` 非 root 运行且非 root `POST /api/net-debug/ping` 正常；<br/>• **正例（热更新与快照）**：`PUT /api/v1/channels/{id}` 修改轮询周期，采集平滑切换到新 revision，未变点位经 `migrate_for_topology` 零闪烁零死区风暴，并自动在 `config_snapshot` 留存历史版；调用 `/snapshots/{sid}/rollback` 一键恢复；<br/>• **正例（IEC 61850）**：`PUT /api/v1/channels/{id}` 修改 MMS IP/端口无需传递报告/GOOSE 绑定，更新后 `iec61850_channel_binding` 行数与内容 100% 不变；<br/>• **反例（`HIGH-04` & 独占冲突根治）**：通道正常采集中提交非法配置、重名冲突或已被他通道占用的串口，API 在零触碰硬件前返回 `422`/`409` RFC 9457 错误，旧通道零中断；模拟独占串口恢复失败时，API 准确返回 `previousRuntimePreserved: false` 与 `CHANNEL_ROLLBACK_DEGRADED` 告警码；<br/>• **反例（Commissioning 并发）**：会话打开后外部修改该通道，会话 `commit` 校验 `base_revision` 失败返回 `409 Conflict`；<br/>• **正例（极简控制）**：正常写点/SBO 遥控返回终态并写入唯一 `control_audit` 行；相同 `(principal, idempotency_key)` 重试返回原结果且驱动仅下发一次；<br/>• **反例（极简控制）**：并发向同一物理坐标发两条冲突遥控指令，第二条立即被拒绝（`409 Conflict`）；SBO 已发 `Operate` 后人工断链超时，审计表标记 `outcome_unknown` 且禁止自动重放；强杀网关进程重启后，遗留 `pending`/`dispatched` 行自动收敛为 `crash_unknown`；超长 64 KB 驱动报错截断至 ≤4 KiB 合法 UTF-8。 |
| **Stage 4.7（`S4.7`）：32-Crate 全仓收敛与严格门禁** | 1. 清理全部废弃 Crate 目录与根 `Cargo.toml` 成员引用（稳定收敛为 **12 核心 Crate / 32 首方 Crate**），彻底解散 `runtime`/`plugin-runtime`/`ByteBudget` 并完成全仓 Rust 2024 与严格 Lints 收口。 | • `cargo metadata --no-deps --format-version 1 \| jq '.workspace_members \| length'` 输出 **`32`**；<br/>• 全仓 `cargo clippy --workspace --all-targets -- -D warnings` 与 `cargo nextest run` 全绿；单一 Tokio Runtime 且 `ByteBudget` 残留为 **0**。 |
| **Stage 5（`S5.4`）：Linux DEB/RPM 降权服务联动与产线 `golden-sanitize` 闭环** | 1. 更新并打包 Linux DEB/RPM（`nfpm`）中 `ng-gateway.service`（`User=ng-gateway`、`Delegate=memory cpu pids`、`RuntimeDirectory=ng-gateway`、完整 `ReadWritePaths`、**严禁 `ProtectControlGroups=true`**）+ `ng-netd.service` + `50-ng-netd.rules` + `ng-gateway-installation.service`（`--init-empty`）联动；<br/>2. 落地并验证产线 `golden-sanitize.sh` 强清 `secrets/master.key` 与 `verify-empty-root.sh` 闭环。 | • DEB/RPM 实机安装后 `ng-gateway-bin` 以非 root `ng-gateway` 正常启停且 `ng-netd` UDS 权限联动正常；<br/>• 产线 `golden-sanitize.sh` 执行后经 `verify-empty-root.sh` 确认 `secrets/` 零密钥残留。 |
| **Stage 6（`S6.1`）：静态发布构建与端到端黑盒压测 Soak** | 1. 配合 14 内置驱动静态编入完成整机发布构建（`opt-level = 3`, `panic = 'unwind'`）；<br/>2. 执行 7 大真实对端 Nightly 互操作、28 条 E2E 与 512MB 低配 / RK3588J-RT 24h/72h $0.70 \times L_{\max}$ 黑盒 Soak。 | • 生产 Release 二进制在外部黑盒压测下完成 10 万点持续采集 + 在线热更新 + 遥控操作无 OOM、无静默停采、无 root 提权路径。 |
