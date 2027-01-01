# 文档 08：安全加固、18 项高危 Bug 根治、AES-256-GCM 凭证信封加密与 Argon2id 详细设计

> **文档角色**：`ng-gateway` 终极重构蓝图 · 安全架构与缺陷根治规范（只读设计，零向前兼容妥协、零 `re-export` 胶水）  
> **适用基线**：`ng-gateway` 仓库根目录（从 `0.4.0-rc.1` 迈向全新重构架构，Rust 2024 Edition）  
> **上游审计取证**：基于 [维度 8：潜在风险与隐藏 Bug 深度审计报告](../reports/08-potential-risks-and-bugs.md) 与 [维度 12：拓展维度深度审计报告](../reports/12-architecture-extensions-ops-ui-observability.md)，结合 [维度 4 强类型审计](../reports/04-strong-typing-and-magic-values.md)、[维度 9 第三方 Fork 审计](../reports/09-third-party-forks.md) 与 [维度 11 权威库替换审计](../reports/11-build-vs-buy-third-party-crates.md)。

---

## 0. 安全架构总纲与锁定政策边界

### 0.1 工业边缘网关威胁模型

`ng-gateway` 部署于无人值守的工厂车间、变电站与偏远新能源场站，横跨 OT 控制网（PLC / IED / 串口仪表）与 IT 运维网（Web 控制台 / Prometheus / 北向云平台）。本设计以**红队攻击视角**覆盖 6 类核心威胁面：

```mermaid
flowchart TB
    subgraph Threats["六大红队攻击面"]
        T1["① 未认证网络攻击者\n(畸形 Origin / Slowloris / Brotli OOM / 登录洪泛)"]
        T2["② 低权限已认证操作员\n(/probe 提权 RCE / hostapd 注入 / net-debug SSRF)"]
        T3["③ 恶意或故障第三方插件\n(无签名 .so / 进程内 panic / 内存破坏)"]
        T4["④ 供应链滞后依赖\n(vendored actix-http / aws-lc-rs CVE)"]
        T5["⑤ 离线 DB / 内存介质窃取\n(SQLite 明文凭证 / 弱 bcrypt / 堆残留密钥)"]
        T6["⑥ 配置与并发故障放大\n(热更新静默断流 / Collector 锁死 / DELETE 锁抖动)"]
    end

    subgraph Controls["重构后纵深防御防线"]
        C1["Axum 0.8 + Hyper 1.x\ntower-http CORS/BodyLimit/Timeout\ngovernor 0.10 + tower_governor 0.8"]
        C2["SYSTEM_ADMIN 强收口 + .ngpkg Ed25519 静态验签\nng-netd 独立特权进程 + SO_PEERCRED\nSafeDnsResolver 三重 SSRF 封堵"]
        C3["内置驱动静态编译 + 外部插件 gRPC-UDS 进程隔离\n[profile.release] panic = 'unwind'"]
        C4["卸载 third-party/actix-http 与 aws-lc-rs\n回归上游 aws-lc-rs >= 1.20.0 + cargo-deny/audit"]
        C5["AES-256-GCM 字段信封加密 (0600 master.key + AAD)\nArgon2id (15位最小口令) + Zeroizing 内存清零"]
        C6["双缓冲预校验热更新 + SQLite WAL/FULL\nauth_session 一致性热缓存 + 通道级细粒度锁"]
    end

    T1 --> C1
    T2 --> C2
    T3 --> C3
    T4 --> C4
    T5 --> C5
    T6 --> C6
```

### 0.2 已拍板安全政策边界（零偏差红线）

以下 9 项安全边界已由架构决策层最终锁定，实施阶段**严格执行、不得擅自突破或逆向加码**：

| # | 决策项 | 锁定策略（必须执行） | 明确边界（禁止越界） |
| :-: | :--- | :--- | :--- |
| 1 | **端口与明文 HTTP 策略** | 全平台（开发 / Linux 包 / Docker / Helm）默认端口统一为 **`8978` (HTTP) / `8979` (HTTPS)**；**启用 TLS 后默认关闭明文 HTTP `8978`** | 不得在 TLS 模式下无条件强制绑定明文端口；仅在显式配置 `http_enabled = true` 时放开 |
| 2 | **`/metrics` 端点暴露** | 保留在业务主监听端口且**无鉴权**，仅叠加只读（`GET`/`HEAD`）、并发上限与慢客户端写超时保护 | **严禁将 `/metrics` 移至独立内网端口，严禁对其增加 Bearer/mTLS 鉴权** |
| 3 | **OPC UA Server 无安全端点** | 修复 `authenticator.rs` `panic!` 并移除废弃 `Basic128Rsa15`，支持可选用户鉴权 | 开启 `allow_no_security_endpoint = true` 时**严禁强制限制为只读**（尊重客户现场老旧 SCADA 写点兼容需求） |
| 4 | **`third-party/dnp3`** | **暂维持现状**（客户现场刚性需求，商业授权由业务方单独沟通），通过 `panic = 'unwind'` 与通道级隔离兜底 | 不在本轮强行卸载或重写 DNP3，在 `deny.toml` 中显式标注受控豁免 |
| 5 | **OPC UA 弱算法与 `aws-lc-rs`** | **正式废弃 OPC UA `Basic128Rsa15`**；立刻卸载 `third-party/aws-lc-rs`，回归上游 **`aws-lc-rs >= 1.20.0`** | 严禁保留任何本地加密库 Fork；不再暴露 `*_FOR_LEGACY_USE_ONLY` 弱 RSA 接口 |
| 6 | **SQLite 敏感凭证静态加密** | 复用上游 `aws-lc-rs` 实现 **AES-256-GCM 字段级信封加密**（唯一 KEK `/var/lib/ng-gateway/secrets/master.key` `0600` + `installed_run.kek_fingerprint` 防呆 + 稳定 `uid` AAD + 唯一密文 `$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`），前端以 `"********"` 或省略键保原 | 彻底淘汰 `retained_driver_fields` 与旧 `credentials` 表；严禁向浏览器返回任何明文或密文 |
| 7 | **密码哈希与口令策略** | 升级至 **`argon2 0.6.0` (Argon2id)**（`password-hash` feature 单参自动生盐，`constrained` 档夹紧 `Semaphore(2)` + 2s 快速失败），存量 `$2b$`/`$2a$` 登录验证通过后同事务惰性重哈希写回 `user.password_hash`；**默认最小密码长度严格保持 15 位** | 严禁降低 15 位最小口令基线；严禁强制存量用户一次性重置密码 |
| 8 | **通用操作审计表 `audit_log`** | 延续收敛后的 `control_audit` 物理控制审计落库与结构化 `tracing` 审计日志 | **本轮暂不引入通用操作审计表 `audit_log`、也不引入 `VACUUM INTO` 热备 / `.ngbak` 备份恢复** |
| 9 | **运行时隔离与权限最小化** | Release 切回 **`panic = 'unwind'`**；Web 迁 **`axum 0.8 + hyper 1.x`**；登录限流切 **`governor 0.10.4 + tower_governor 0.8.0`**；网络管理拆出 **`ng-netd`**，`ng-gateway` 降权为 **`User=ng-gateway`** | 严禁主网关以 `User=root` 运行；严禁继续维护 `third-party/actix-http` |

### 0.3 最小权限进程拓扑（拆分 `ng-netd` 与外部插件进程化）

```mermaid
flowchart LR
    subgraph Unprivileged["非特权业务域 (User=ng-gateway, Group=ng-gateway, SupplementaryGroups=dialout)"]
        GW["ng-gateway-bin\n(Axum 0.8 HTTPS :8979\n内置静态南/北向驱动\nSQLite WAL + AES-256-GCM)"]
    end

    subgraph PluginSandbox["外部扩展子进程域 (User=ng-gateway + cgroup v2 兄弟叶节点 + Landlock LSM + close_range)"]
        EXT["外部驱动/插件进程\n(.ngpkg tar.zst 已 Ed25519 验签\nLandlock 内核级封死 secrets/data/netd)"]
    end

    subgraph NetPrivilege["最小特权网络域 (独立守护进程 ng-netd, User=ng-netd, Group=ng-gateway)"]
        NETD["ng-netd\n(仅持 CAP_NET_ADMIN / Polkit D-Bus 权限\n严格校验 hostapd/dnsmasq 输入)"]
    end

    GW <-->|"gRPC over UDS\n/run/ng-gateway/plugins/*.sock (0600)\n+ 匿名 socketpair FD 4"| EXT
    GW <-->|"HTTP/JSON over UDS\n/run/ng-netd/api.sock (0660, ng-netd:ng-gateway)\nSO_PEERCRED 校验 UID + PID/exe 双验"| NETD
```

---

## 1. 18 项已确认风险/Bug 全量逐项根治蓝图

### 1.1 全量根治总览索引

| 编号 | 级别 | 现网精确位置 | 根治核心手段 | 回归状态 |
| :--- | :---: | :--- | :--- | :--- |
| `CRIT-01` | **Critical** | [driver/mod.rs#L152-L158](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L152-L158), [plugin/mod.rs#L163-L169](../../../ng-gateway-web/src/api/boot/plugin/mod.rs#L163-L169), [resident.rs#L935-L951](../../../ng-gateway-native/src/plugin_identity/resident.rs#L935-L951) | `/probe` & `/install` 收口 `SYSTEM_ADMIN`；彻底淘汰宿主 `dlopen`，改 `.ngpkg` 静态 `manifest.toml` + Ed25519 验签 + 只读 ELF/Mach-O 头校验 | 架构级根除 |
| `CRIT-02` | **Critical** | [Cargo.toml#L640](../../../Cargo.toml#L640), [control/mod.rs#L945-L964](../../../ng-gateway-core/src/control/mod.rs#L945-L964), [revocation/mod.rs#L233-L244](../../../ng-gateway-core/src/revocation/mod.rs#L233-L244), [writer/mod.rs#L212-L225](../../../ng-gateway-repository/src/writer/mod.rs#L212-L225) | `[profile.release]` 切回 `panic = 'unwind'`；内置驱动受任务级 `catch_unwind` 保护，外部插件进程级隔离 | 架构级根除 |
| `CRIT-03` | **Critical** | [cors.rs#L6-L39](../../../ng-gateway-web/src/middleware/cors.rs#L6-L39), [gateway.toml#L267-L293](../../../gateway.toml#L267-L293) | 迁移 `tower_http::cors::CorsLayer` 消灭 `.unwrap()`；默认严格同源，禁止 `AllowAll`/`*` 与 `credentials` 共存 | 代码+配置根除 |
| `HIGH-01` | **High** | [Cargo.toml#L116-L133](../../../Cargo.toml#L116-L133), [dispatcher.rs#L1481-L1499](../../../third-party/actix-http/src/h1/dispatcher.rs#L1481-L1499), [decoder.rs#L396-L401](../../../third-party/actix-http/src/encoding/decoder.rs#L396-L401), [chunked.rs#L198-L222](../../../third-party/actix-http/src/h1/chunked.rs#L198-L222) | 卸载 `third-party/actix-http`（迁 Axum 0.8 + Hyper 1.x）与 `third-party/aws-lc-rs`（回归上游 `>= 1.20.0`），引入 `cargo-deny`/`cargo-audit` | 供应链根除 |
| `HIGH-02` | **High** | [request.rs#L131-L148](../../../ng-gateway-contracts/src/management/network/request.rs#L131-L148), [ap_config/mod.rs#L437-L473](../../../ng-gateway-core/src/network/ap_config/mod.rs#L437-L473), [ng-gateway.service#L16-L17](../../../deploy/linux/systemd/ng-gateway.service#L16-L17) | `ng-netd` AP 参数严格白名单校验 + 渲染断言禁控制符/注释符；主网关移除 `User=root` 降权 `User=ng-gateway` | 架构+校验根除 |
| `HIGH-03` | **High** | [net_debug/mod.rs#L334-L384](../../../ng-gateway-web/src/api/boot/net_debug/mod.rs#L334-L384), [net_debug/target.rs#L11-L88](../../../ng-gateway-web/src/api/boot/net_debug/target.rs#L11-L88) | IPv6 `to_ipv4_mapped()` + 封禁 CGNAT/ULA/Link-Local；自定义 `SafeDnsResolver` 强绑定 `SocketAddr` + 默认禁 3xx / 每跳重检 | 三重彻底封堵 |
| `HIGH-04` | **High** | [configuration/mod.rs#L695-L705](../../../ng-gateway-core/src/configuration/mod.rs#L695-L705), [L1050-L1215](../../../ng-gateway-core/src/configuration/mod.rs#L1050-L1215), [L1331-L1336](../../../ng-gateway-core/src/configuration/mod.rs#L1331-L1336) | 双缓冲预校验热更新（失败保旧通道运行并返回 RFC 9457 错误）；`OnceLock` 改 `Mutex<Vec<UnconfirmedConfiguration>>` | 状态机根除 |
| `HIGH-05` | **High** | [ng-gateway-web/src/lib.rs#L711-L725](../../../ng-gateway-web/src/lib.rs#L711-L725), [public/metrics.rs#L16-L36](../../../ng-gateway-web/src/api/public/metrics.rs#L16-L36), [gateway.toml#L245-L265](../../../gateway.toml#L245-L265) | 统一默认端口 `8978/8979`，TLS 启用默认关闭明文 `8978`；`/metrics` 保持无鉴权同端口，增加只读+慢客户端超时与防放大缓存 | 配置+中间件根除 |
| `HIGH-06` | **High** | [auth/rate.rs#L61-L101](../../../ng-gateway-core/src/auth/rate.rs#L61-L101), [auth/mod.rs#L757-L768](../../../ng-gateway-core/src/auth/mod.rs#L757-L768) | 切换 `governor 0.10.4 + tower_governor 0.8.0`：IP 边缘桶 + `(client_ip, username)` 复合无锁桶 + `trusted_proxies` CIDR 白名单 | 算法级根除 |
| `MED-01` | **Medium** | [collector/mod.rs#L708-L785](../../../ng-gateway-core/src/collector/mod.rs#L708-L785) | 通道级独立生命周期锁 + 先从 `DashMap` 移出句柄释锁后再 `abort()` + 带超时 `await` | 并发级根除 |
| `MED-02` | **Medium** | [resident.rs#L936](../../../ng-gateway-native/src/plugin_identity/resident.rs#L936), [L1019-L1026](../../../ng-gateway-native/src/plugin_identity/resident.rs#L1019-L1026) | 彻底废除 `/tmp` 下 `dlopen`；外部插件解包与执行归口 `<runtime_dir>/plugins/extracted/`（`0700`） | 架构级根除 |
| `MED-03` | **Medium** | [sqlite.rs#L120-L163](../../../ng-gateway-storage/src/sql/sqlite.rs#L120-L163), [auth/mod.rs#L790-L797](../../../ng-gateway-core/src/auth/mod.rs#L790-L797) | SQLite 切换 `WAL + FULL` + `auth_session` 强一致有界内存缓存（吊销同步驱逐 + `policy_events` 即时断开 WS） | 存储+缓存根除 |
| `MED-04` | **Medium** | [opcua-server/src/server.rs#L79-L108](../../../ng-gateway-northward/opcua-server/src/server.rs#L79-L108), [authenticator.rs#L350-L408](../../../third-party/async-opcua-server/src/authenticator.rs#L350-L408) | 保留无安全端点写兼容；根除 `authenticator.rs` 两处 `panic!` 与 `Basic128Rsa15` 宣告，补全用户名密码/X.509 可选鉴权 | 合规边界内根除 |
| `MED-05` | **Medium** | [auth/bootstrap.rs#L24-L128](../../../ng-gateway-core/src/auth/bootstrap.rs#L24-L128), [auth/mod.rs#L202-L855](../../../ng-gateway-core/src/auth/mod.rs#L202-L855) | JWT 32B 密钥、Bootstrap 口令、登录/改密明文、KEK 与解密后凭证全链路强制 `Zeroizing<T>` | 内存级根除 |
| `MED-06` | **Medium** | [interface_commands.rs#L181-L219](../../../ng-gateway-core/src/network/platform/interface_commands.rs#L181-L219), [command_batch.rs#L73-L90](../../../ng-gateway-core/src/network/platform/command_batch.rs#L73-L90) | macOS `networksetup` 严禁 `-` 参数前缀与非 RFC 1035 域名；`CommandArg::Redacted` 日志脱敏；Linux 收归 `ng-netd` | 校验+脱敏根除 |
| `MED-EX` | **Medium** | [role.rs#L49-L56](../../../ng-gateway-domain/src/domain/role.rs#L49-L56), [driver.rs#L69-L84](../../../ng-gateway-domain/src/domain/driver.rs#L69-L84), [app.rs#L139-L157](../../../ng-gateway-domain/src/domain/app.rs#L139-L157), [workbook/mod.rs#L50-L120](../../../ng-gateway-sdk/src/ui_schema/workbook/mod.rs#L50-L120) | 统一 `Patch<T>` / `NullablePatch<T>` 根除 `Option<Option<T>>` 反序列化错位；固化路径遍历、ZIP/XML 炸弹与整数溢出防线 | 契约+防线根除 |
| `LOW-01` | **Low** | [driver/mod.rs#L177-L186](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L177-L186) | 删除孤立死规则 `PUT /driver/change-status`；CI 集成测试强制 `OpenApiRouter 路由集合 == RBAC 规则集合` | 门禁级根除 |
| `LOW-02` | **Low** | [log/driver.rs#L103-L134](../../../ng-gateway-common/src/log/driver.rs#L103-L134), [log/plugin.rs#L104-L135](../../../ng-gateway-common/src/log/plugin.rs#L104-L135) | 内置驱动静态化后整体删除 `host_emit` FFI；其余全部 `extern "C"` 回调由 CI 门禁强制包裹 `catch_unwind` | 架构+门禁根除 |
| `LOW-03` | **Low** | [ui_schema/mod.rs#L223](../../../ng-gateway-sdk/src/ui_schema/mod.rs#L223), [allocation/mod.rs#L223-L282](../../../ng-gateway-runtime/src/allocation/mod.rs#L223-L282), `third-party/*` | Workspace 启用 `clippy::unwrap_used/expect_used/panic = "deny"`；类型状态消灭首方 `unreachable!()`；卸载 vendored 回归上游 | 静态+隔离根除 |

---

### 1.2 Critical 级缺陷逐项根治设计

#### 1.2.1 `CRIT-01`：`/probe` & `/install` 只读提权 RCE 与宿主 `dlopen` 彻底根治

- **现网位置与根因**：
  1. [ng-gateway-web/src/api/boot/driver/mod.rs#L152-L158](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L152-L158) 与 [plugin/mod.rs#L163-L169](../../../ng-gateway-web/src/api/boot/plugin/mod.rs#L163-L169) 将 `POST /api/driver/probe` 与 `POST /api/plugin/probe` 错误授予了 `Operation::Read` / `driver:read` / `northward-plugin:read` 只读权限；
  2. [ng-gateway-native/src/plugin_identity/resident.rs#L935-L951](../../../ng-gateway-native/src/plugin_identity/resident.rs#L935-L951) 在无密码学签名的情况下直接对上传二进制执行 `unsafe { Library::new(&mapped_path) }`（`dlopen`），在符号检查前即触发 ELF `.init_array` / Mach-O `__mod_init_func` 构造器完成原地 RCE，且 `ManuallyDrop<Library>` 永不卸载导致上传 64 次即永久打满 `max_images` 配额。
- **破坏式架构根治方案**：
  1. **内置驱动/插件全量静态编译**：所有官方南/北向驱动与插件静态链接进 `ng-gateway-bin`，彻底删除 `ng-gateway-native` 与 `libloading`/`dlopen` 宿主映射链路。
  2. **外部扩展统一采用 `.ngpkg` 插件包 + 进程隔离（gRPC-UDS）**：
     - `.ngpkg` 与文档 06 100% 统一锁定为受限 **`tar.zst`** 归档包（高压缩率 + 原生保留可执行位 + 流式防炸弹解压），顶层结构严格固定为：
       ```text
       plugin.ngpkg (tar.zst, 压缩后最大 64 MiB, 解压后总字节 <= 128 MiB, 最多 32 个常规文件条目, 严禁软链/硬链/设备节点/绝对路径/..)
       ├── manifest.toml        # 静态元数据（schema_version, plugin_id, kind, version, grpc_protocol_version, entrypoint, target_os, target_arch, ui_schema_sha256, binary_sha256）
       ├── ui-schema.json       # 独立 UI Schema 定义（经 manifest.ui_schema_sha256 绑定进签名信任链）
       ├── manifest.sig         # 对 canonical manifest.toml 字节的 Ed25519 签名（支持 64B raw 或 Base64）
       └── bin/<entrypoint>     # 外部可执行文件（通过 gRPC-UDS 独立子进程启动，宿主永不 dlopen！）
       ```
     - **`/probe` 100% 静态零执行解析**：`POST /api/v1/drivers/probe` 与 `POST /api/v1/plugins/probe` 仅做 5 步纯只读检查——① 流式 `zstd::stream::read::Decoder` + `Read::take(MAX_DECOMPRESSED_BYTES + 1)` 防解压炸弹，遍历 `tar::Archive` 拒绝任何非 `Regular` 条目（软链/硬链/FIFO/块字符设备）与越界路径；② 解析 `manifest.toml` 并校验字段 Schema；③ 复用 `aws_lc_rs::signature::ED25519` 对 `manifest.toml` 验签（校验 `manifest.sig`，遵循 `[plugins].signature_policy = "strict" | "allow_unsigned"`，**生产默认 `strict`**，信任公钥目录 `/etc/ng-gateway/trusted-keys/*.pub` 只读加载）；④ 流式校验 `ui-schema.json` SHA-256 == `manifest.ui_schema_sha256` 并合法解析 JSON；⑤ 流式计算 `bin/<entrypoint>` SHA-256 与 `manifest.binary_sha256` 比对，并**只读解析前 64 字节 ELF / Mach-O 魔数与目标架构字段**（`e_ident`/`e_machine` 或 Mach-O `cputype`），校验与当前宿主 OS/Arch 匹配且文件非空、非脚本解释器。**全程不执行外部字节、不触碰 `dlopen`、不占用常驻内存配额！**
  3. **RBAC 强制收口**：`/probe`、`/install`、`/uninstall` 全部**严格仅允许 `SYSTEM_ADMIN` 角色**（全仓红线，彻底移除所有 `Operation::Read` / `Operation::Create` / `driver:create` / `plugin:create` 越权授权）。

```rust
use std::{
    io::Read,
    path::{Component, Path},
};

use aws_lc_rs::signature::{UnparsedPublicKey, ED25519};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tar::{Archive, EntryType};
use thiserror::Error;
use zstd::stream::read::Decoder as ZstdDecoder;

/// Signature enforcement policy for external `.ngpkg` plugin packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PluginSignaturePolicy {
    /// Production default: reject any package without a valid trusted Ed25519 signature.
    #[default]
    Strict,
    /// Development / air-gapped lab override: allow unsigned packages with explicit warning.
    AllowUnsigned,
}

/// Static manifest declared inside a `.ngpkg` (`tar.zst`) archive.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NgPkgManifest {
    pub schema_version: u32,
    pub plugin_id: String,
    pub kind: String,
    pub version: String,
    pub grpc_protocol_version: u32,
    pub entrypoint: String,
    pub target_os: String,
    pub target_arch: String,
    pub ui_schema_sha256: String,
    pub binary_sha256: String,
}

/// Verified probe payload returned by `NgPkgVerifier::probe`.
#[derive(Debug, Clone)]
pub struct ProbedNgPkg {
    pub manifest: NgPkgManifest,
    pub ui_schema: serde_json::Value,
}

/// Errors emitted during static `.ngpkg` verification.
#[derive(Debug, Error)]
pub enum NgPkgVerifyError {
    #[error("invalid tar.zst archive format or decompression bomb guard triggered: {0}")]
    InvalidArchive(String),
    #[error("unsafe archive entry path or forbidden file type: {0}")]
    UnsafePath(String),
    #[error("manifest.toml or ui-schema.json is missing or malformed: {0}")]
    InvalidManifest(String),
    #[error("package signature missing or invalid under strict policy")]
    SignatureRejected,
    #[error("archive member SHA-256 digest mismatch: {0}")]
    DigestMismatch(&'static str),
    #[error("binary header does not match host platform ({expected_os}/{expected_arch})")]
    PlatformMismatch {
        expected_os: &'static str,
        expected_arch: &'static str,
    },
}

/// Maximum bounds enforced while streaming any `.ngpkg` (`tar.zst`) upload.
const MAX_PKG_ENTRIES: usize = 32;
const MAX_MANIFEST_BYTES: u64 = 512 * 1024;
const MAX_UI_SCHEMA_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SIG_BYTES: u64 = 512;
const MAX_BINARY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TOTAL_DECOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;

/// Pure static, zero-execution `.ngpkg` (`tar.zst`) inspector and Ed25519 verifier.
pub struct NgPkgVerifier {
    policy: PluginSignaturePolicy,
    trusted_public_keys: Vec<[u8; 32]>,
}

impl NgPkgVerifier {
    /// Create a verifier configured with the active signature policy and trusted Ed25519 keys.
    pub fn new(policy: PluginSignaturePolicy, trusted_public_keys: Vec<[u8; 32]>) -> Self {
        Self {
            policy,
            trusted_public_keys,
        }
    }

    /// Statically inspect and verify a `.ngpkg` (`tar.zst`) archive without executing any uploaded code.
    pub fn probe<R: Read>(&self, reader: R) -> Result<ProbedNgPkg, NgPkgVerifyError> {
        let zstd = ZstdDecoder::new(reader)
            .map_err(|err| NgPkgVerifyError::InvalidArchive(err.to_string()))?;
        // Hard decompressed stream ceiling prevents zstd decompression bombs in constant RAM.
        let bounded_stream = zstd.take(MAX_TOTAL_DECOMPRESSED_BYTES.saturating_add(1));
        let mut archive = Archive::new(bounded_stream);

        let mut manifest_bytes: Option<Vec<u8>> = None;
        let mut sig_bytes: Option<Vec<u8>> = None;
        let mut ui_schema_bytes: Option<Vec<u8>> = None;
        let mut bin_candidate: Option<(String, [u8; 64], usize, String)> = None;
        let mut entry_count = 0usize;

        let entries = archive
            .entries()
            .map_err(|err| NgPkgVerifyError::InvalidArchive(err.to_string()))?;
        for raw_entry in entries {
            entry_count += 1;
            if entry_count > MAX_PKG_ENTRIES {
                return Err(NgPkgVerifyError::InvalidArchive(
                    "archive entry count exceeds limit".into(),
                ));
            }
            let mut entry = raw_entry
                .map_err(|err| NgPkgVerifyError::InvalidArchive(err.to_string()))?;
            let path_cow = entry
                .path()
                .map_err(|err| NgPkgVerifyError::InvalidArchive(err.to_string()))?;
            let rel_path = path_cow
                .to_str()
                .ok_or_else(|| NgPkgVerifyError::UnsafePath("non-utf8 path".into()))?
                .to_owned();
            validate_archive_rel_path(&rel_path)?;

            let entry_type = entry.header().entry_type();
            if entry_type == EntryType::Directory {
                continue;
            }
            // Reject symlinks, hardlinks, FIFOs, and device nodes unconditionally.
            if entry_type != EntryType::Regular {
                return Err(NgPkgVerifyError::UnsafePath(rel_path));
            }

            match rel_path.as_str() {
                "manifest.toml" => {
                    manifest_bytes = Some(read_bounded_tar_entry(&mut entry, MAX_MANIFEST_BYTES)?);
                }
                "manifest.sig" => {
                    sig_bytes = Some(read_bounded_tar_entry(&mut entry, MAX_SIG_BYTES)?);
                }
                "ui-schema.json" => {
                    ui_schema_bytes =
                        Some(read_bounded_tar_entry(&mut entry, MAX_UI_SCHEMA_BYTES)?);
                }
                p if p.starts_with("bin/") => {
                    let (header, header_len, sha_hex) = hash_and_sniff_binary(&mut entry)?;
                    bin_candidate = Some((rel_path, header, header_len, sha_hex));
                }
                _ => {
                    return Err(NgPkgVerifyError::UnsafePath(rel_path));
                }
            }
        }

        let manifest_raw = manifest_bytes
            .ok_or_else(|| NgPkgVerifyError::InvalidManifest("missing manifest.toml".into()))?;
        self.verify_signature(&manifest_raw, sig_bytes.as_deref())?;

        let manifest: NgPkgManifest = toml::from_slice(&manifest_raw)
            .map_err(|err| NgPkgVerifyError::InvalidManifest(err.to_string()))?;

        let ui_raw = ui_schema_bytes
            .ok_or_else(|| NgPkgVerifyError::InvalidManifest("missing ui-schema.json".into()))?;
        let ui_sha = hex::encode(Sha256::digest(&ui_raw));
        if !constant_time_eq(ui_sha.as_bytes(), manifest.ui_schema_sha256.as_bytes()) {
            return Err(NgPkgVerifyError::DigestMismatch("ui-schema.json"));
        }
        let ui_schema: serde_json::Value = serde_json::from_slice(&ui_raw)
            .map_err(|err| NgPkgVerifyError::InvalidManifest(err.to_string()))?;

        let expected_bin_path = format!("bin/{}", manifest.entrypoint);
        validate_archive_rel_path(&expected_bin_path)?;
        let Some((actual_bin_path, header, header_len, actual_bin_sha)) = bin_candidate else {
            return Err(NgPkgVerifyError::InvalidArchive("missing bin/<entrypoint>".into()));
        };
        if actual_bin_path != expected_bin_path {
            return Err(NgPkgVerifyError::InvalidArchive(
                "entrypoint path does not match archive binary".into(),
            ));
        }
        if !constant_time_eq(actual_bin_sha.as_bytes(), manifest.binary_sha256.as_bytes()) {
            return Err(NgPkgVerifyError::DigestMismatch("bin/<entrypoint>"));
        }
        verify_static_binary_header(&header[..header_len])?;
        Ok(ProbedNgPkg {
            manifest,
            ui_schema,
        })
    }

    fn verify_signature(
        &self,
        manifest_bytes: &[u8],
        sig_raw: Option<&[u8]>,
    ) -> Result<(), NgPkgVerifyError> {
        let Some(sig_raw) = sig_raw else {
            return match self.policy {
                PluginSignaturePolicy::Strict => Err(NgPkgVerifyError::SignatureRejected),
                PluginSignaturePolicy::AllowUnsigned => Ok(()),
            };
        };
        // Accept canonical 64-byte raw Ed25519 signature or Base64-encoded 64-byte signature.
        let sig_decoded = if sig_raw.len() == 64 {
            sig_raw.to_vec()
        } else {
            let sig_str = std::str::from_utf8(sig_raw)
                .map_err(|_| NgPkgVerifyError::SignatureRejected)?
                .trim();
            BASE64
                .decode(sig_str)
                .map_err(|_| NgPkgVerifyError::SignatureRejected)?
        };
        let matched = self.trusted_public_keys.iter().any(|pk| {
            UnparsedPublicKey::new(&ED25519, pk)
                .verify(manifest_bytes, &sig_decoded)
                .is_ok()
        });
        if matched {
            Ok(())
        } else {
            Err(NgPkgVerifyError::SignatureRejected)
        }
    }
}

/// Reject absolute paths, Windows prefixes, `..` traversal, and control characters.
fn validate_archive_rel_path(name: &str) -> Result<(), NgPkgVerifyError> {
    if name.is_empty() || name.bytes().any(|b| b < 0x20 || b == 0x7F || b == b'\\') {
        return Err(NgPkgVerifyError::UnsafePath(name.to_owned()));
    }
    for comp in Path::new(name).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(NgPkgVerifyError::UnsafePath(name.to_owned()));
        }
    }
    Ok(())
}

/// Read-only binary header check for Linux ELF64 or macOS Mach-O 64 without executing anything.
fn verify_static_binary_header(header: &[u8]) -> Result<(), NgPkgVerifyError> {
    if header.len() < 24 {
        return Err(NgPkgVerifyError::PlatformMismatch {
            expected_os: std::env::consts::OS,
            expected_arch: std::env::consts::ARCH,
        });
    }
    #[cfg(target_os = "linux")]
    {
        // ELF magic (0x7F 'E' 'L' 'F'), 64-bit class (2), little-endian (1).
        if &header[0..6] != b"\x7fELF\x02\x01" {
            return Err(NgPkgVerifyError::PlatformMismatch {
                expected_os: "linux",
                expected_arch: std::env::consts::ARCH,
            });
        }
        let e_machine = u16::from_le_bytes([header[18], header[19]]);
        let expected_machine: u16 = match std::env::consts::ARCH {
            "x86_64" => 62,   // EM_X86_64
            "aarch64" => 183, // EM_AARCH64
            _ => 0,
        };
        if e_machine != expected_machine {
            return Err(NgPkgVerifyError::PlatformMismatch {
                expected_os: "linux",
                expected_arch: std::env::consts::ARCH,
            });
        }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        // Mach-O 64-bit little-endian (MH_MAGIC_64 = 0xFEEDFACF).
        let magic = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let cputype = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let expected_cpu: u32 = match std::env::consts::ARCH {
            "aarch64" => 0x0100_000C, // CPU_TYPE_ARM64
            "x86_64" => 0x0100_0007,  // CPU_TYPE_X86_64
            _ => 0,
        };
        if magic != 0xFEED_FACF || cputype != expected_cpu {
            return Err(NgPkgVerifyError::PlatformMismatch {
                expected_os: "macos",
                expected_arch: std::env::consts::ARCH,
            });
        }
        return Ok(());
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    Err(NgPkgVerifyError::PlatformMismatch {
        expected_os: std::env::consts::OS,
        expected_arch: std::env::consts::ARCH,
    })
}

fn read_bounded_tar_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    limit: u64,
) -> Result<Vec<u8>, NgPkgVerifyError> {
    let mut out = Vec::new();
    entry
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|err| NgPkgVerifyError::InvalidArchive(err.to_string()))?;
    if out.len() as u64 > limit {
        return Err(NgPkgVerifyError::InvalidArchive(
            "tar entry exceeds size bound".into(),
        ));
    }
    Ok(out)
}

fn hash_and_sniff_binary<R: Read>(
    entry: &mut tar::Entry<'_, R>,
) -> Result<([u8; 64], usize, String), NgPkgVerifyError> {
    let mut header = [0u8; 64];
    let mut header_len = 0usize;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = entry
            .read(&mut buf)
            .map_err(|err| NgPkgVerifyError::InvalidArchive(err.to_string()))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| NgPkgVerifyError::InvalidArchive("binary size overflow".into()))?;
        if total > MAX_BINARY_BYTES {
            return Err(NgPkgVerifyError::InvalidArchive(
                "entrypoint binary exceeds size limit".into(),
            ));
        }
        if header_len < header.len() {
            let copy = (header.len() - header_len).min(n);
            header[header_len..header_len + copy].copy_from_slice(&buf[..copy]);
            header_len += copy;
        }
        hasher.update(&buf[..n]);
    }
    Ok((header, header_len, hex::encode(hasher.finalize())))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
```

- **回归测试要求**：① 仅含 `driver:read` / `driver:create` 权限的令牌调用 `POST /api/v1/drivers/probe` 与 `/install` 必返 `403 Forbidden`；② `strict` 模式下未签名或篡改 1 字节的 `.ngpkg` 必返 `422 Unprocessable Entity`；③ 含 `__attribute__((constructor))` 的恶意二进制上传 `/probe` 绝不触发任何文件创建或代码执行；④ 连续 probe 100 次后常驻内存与文件描述符零增长。

---

#### 1.2.2 `CRIT-02`：Release 切回 `panic = 'unwind'` 与全仓异常隔离边界重梳

- **现网位置与根因**：
  - 根 [Cargo.toml#L640](../../../Cargo.toml#L640) 在 `[profile.release]` 启用了 `panic = 'abort'`（`fault-injection`、`measurement` 均继承），导致 LLVM 移除全部 unwinding table，全仓 129 处生产 `catch_unwind`（[control/mod.rs#L945-L964](../../../ng-gateway-core/src/control/mod.rs#L945-L964)、[revocation/mod.rs#L233-L244](../../../ng-gateway-core/src/revocation/mod.rs#L233-L244)、[writer/mod.rs#L212-L225](../../../ng-gateway-repository/src/writer/mod.rs#L212-L225)）在生产 Release 中全部沦为 no-op 死代码。
- **破坏式根治方案**：
  1. **立即修改根 [Cargo.toml#L620-L645](../../../Cargo.toml#L620-L645)**：
     ```toml
     [profile.release]
     opt-level = "s"
     codegen-units = 1
     lto = "thin"       # 兼顾发布链接速度与跨 crate 优化
     panic = "unwind"   # 强制启用 unwind，保障全仓故障隔离与控制终态落盘在 Release 真实生效
     strip = "symbols"
     debug = false
     incremental = false
     ```
  2. **重梳全仓四层异常隔离边界**：
     | 隔离层 | 运行形态 | 隔离手段 | 异常处置结果 |
     | :--- | :--- | :--- | :--- |
     | **HTTP 路由层** | Axum 0.8 + Hyper 1.x | 顶层挂载 `tower_http::catch_panic::CatchPanicLayer::custom(panic_to_problem_json)` | 单请求 panic 捕获并转为 RFC 9457 `500 Internal Server Error` + 结构化 `error!` 日志，其余连接与采集任务零影响 |
     | **内置静态南/北向驱动** | 独立 `tokio::spawn` 通道/应用 Actor | 任务主循环包裹 `AssertUnwindSafe(...).catch_unwind()` + 通道级 `ChannelSupervisor` 指数退避重启 | 单条 PLC 驱动（包括暂留的 `third-party/dnp3`）异常 panic 仅触发该通道熔断/重启，其他数十条产线持续运行 |
     | **关键安全/控制边界** | `control` 执行器 / `revocation` 围栏 / SQLite 写事务 | 保持显式 `AssertUnwindSafe(...).catch_unwind().await` | 控制执行器 panic 真实落盘未知终态；吊销管理 panic 真实拉起 `floor.fault = true` 围栏；写事务 panic 标记 `CommitUnknown` |
     | **外部第三方插件** | 独立 OS 子进程（gRPC-UDS） | OS 虚拟内存隔离 + cgroup/rlimit + 宿主健康监督器 | 即便第三方插件发生 SIGSEGV、OOM Killer 或 `abort()`，宿主网关零感知并按策略自动重启子进程 |
  3. **自定义 Panic Hook（结构化落盘）**：在 `ng-gateway-bin` 启动初期注册 `std::panic::set_hook`，将 panic payload、location 与线程名写入 `tracing::error!`（**严禁打印任何环境变量或堆内存片段防泄密**）。
- **回归测试要求**：在 CI 增加 `--release` 构建的专用隔离验收测试，验证真实注入 panic 时进程不退出且 `CatchPanicLayer` 返回 `500 application/problem+json`、`control` 准确落盘未知终态。

---

#### 1.2.3 `CRIT-03`：迁移 `tower_http::cors::CorsLayer` 消灭远程单包 SIGABRT DoS 与凭证反射漏洞

- **现网位置与根因**：
  - [ng-gateway-web/src/middleware/cors.rs#L20-L22](../../../ng-gateway-web/src/middleware/cors.rs#L20-L22) 对 `origin.to_str()` 直接调用 `.unwrap()`，未认证客户端在 `Whitelist` 模式下发送单包 `Origin: \x80`（合法 HTTP `obs-text` 字节）即触发未捕获 panic 瞬杀整个网关；
  - [gateway.toml#L267-L293](../../../gateway.toml#L267-L293) 默认启用 `CorsMode::AllowAll` 并同时打开 `allow_any_origin() + supports_credentials()`，导致任意恶意源被反射放行并附带凭证头。
- **破坏式根治方案**：
  1. 随 Web 迁至 Axum 0.8，全面采用 **`tower_http::cors::CorsLayer`**；
  2. 默认配置切换为 **`CorsMode::SameOrigin`**（默认不颁发任何 `Access-Control-Allow-Origin` 跨域头，严格同源）；
  3. `CorsMode::Whitelist` 显式配置精确 `Origin` 列表（校验合法 `http://` / `https://` Origin 且**严禁包含 `"*"`**），启动期硬拒绝任何 `AllowAll + credentials = true` 或 `Whitelist` 中含 `"*"` 与 `credentials = true` 共存的非法配置；
  4. Origin 匹配函数全程零 `.unwrap()`、零堆分配，遇到非 UTF-8/非 ASCII 字节直接安全返回 `false`。

```rust
use std::time::Duration;

use axum::http::{HeaderName, HeaderValue, Method};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tower_http::cors::{AllowOrigin, CorsLayer};

/// Cross-origin resource sharing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CorsMode {
    /// Default hardened posture: no cross-origin access allowed (strict same-origin).
    #[default]
    SameOrigin,
    /// Explicit origin allow-list. Wildcards (`*`) are forbidden when credentials are enabled.
    Whitelist,
    /// Public cross-origin without credentials (explicit opt-in; credentials are always rejected).
    AllowAllNoCredentials,
}

/// Validated CORS configuration bound to `[web.cors]`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CorsConfig {
    #[serde(default)]
    pub mode: CorsMode,
    #[serde(default)]
    pub origins: Vec<String>,
    #[serde(default = "default_cors_methods")]
    pub methods: Vec<String>,
    #[serde(default = "default_cors_headers")]
    pub headers: Vec<String>,
    #[serde(default)]
    pub expose_headers: Vec<String>,
    #[serde(default)]
    pub credentials: bool,
    #[serde(default = "default_max_age_secs")]
    pub max_age_secs: u64,
}

#[derive(Debug, Error)]
pub enum CorsConfigError {
    #[error("allow_all_no_credentials cannot be combined with credentials = true")]
    AllowAllWithCredentials,
    #[error("whitelist mode requires at least one explicit origin and forbids '*' when credentials = true")]
    InvalidWhitelistOrigin(String),
    #[error("invalid HTTP method in CORS config: {0}")]
    InvalidMethod(String),
    #[error("invalid HTTP header in CORS config: {0}")]
    InvalidHeader(String),
}

fn default_cors_methods() -> Vec<String> {
    vec!["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn default_cors_headers() -> Vec<String> {
    vec!["Authorization", "Content-Type", "X-Request-Id"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

const fn default_max_age_secs() -> u64 {
    3600
}

/// Build a panic-free `tower_http::cors::CorsLayer` after strict startup validation.
pub fn build_cors_layer(cfg: &CorsConfig) -> Result<CorsLayer, CorsConfigError> {
    match cfg.mode {
        CorsMode::SameOrigin => {
            // Reject all cross-origin requests; same-origin requests do not require CORS headers.
            Ok(CorsLayer::new())
        }
        CorsMode::AllowAllNoCredentials => {
            if cfg.credentials {
                return Err(CorsConfigError::AllowAllWithCredentials);
            }
            Ok(CorsLayer::new()
                .allow_origin(AllowOrigin::any())
                .allow_methods(parse_methods(&cfg.methods)?)
                .allow_headers(parse_headers(&cfg.headers)?)
                .expose_headers(parse_headers(&cfg.expose_headers)?)
                .max_age(Duration::from_secs(cfg.max_age_secs)))
        }
        CorsMode::Whitelist => {
            if cfg.origins.is_empty() {
                return Err(CorsConfigError::InvalidWhitelistOrigin(
                    "empty origins list".into(),
                ));
            }
            let mut allowed_origins = Vec::with_capacity(cfg.origins.len());
            for raw in &cfg.origins {
                let trimmed = raw.trim();
                if trimmed == "*"
                    || (!trimmed.starts_with("http://") && !trimmed.starts_with("https://"))
                {
                    return Err(CorsConfigError::InvalidWhitelistOrigin(raw.clone()));
                }
                let header_val = HeaderValue::from_str(trimmed)
                    .map_err(|_| CorsConfigError::InvalidWhitelistOrigin(raw.clone()))?;
                allowed_origins.push(header_val);
            }
            let mut layer = CorsLayer::new()
                // Byte-level HeaderValue equality never panics on non-ASCII obs-text Origin headers.
                .allow_origin(AllowOrigin::predicate(move |origin, _| {
                    origin
                        .to_str()
                        .ok()
                        .is_some_and(|val| allowed_origins.iter().any(|a| a.as_bytes() == val.as_bytes()))
                }))
                .allow_methods(parse_methods(&cfg.methods)?)
                .allow_headers(parse_headers(&cfg.headers)?)
                .expose_headers(parse_headers(&cfg.expose_headers)?)
                .max_age(Duration::from_secs(cfg.max_age_secs));
            if cfg.credentials {
                layer = layer.allow_credentials(true);
            }
            Ok(layer)
        }
    }
}

fn parse_methods(items: &[String]) -> Result<Vec<Method>, CorsConfigError> {
    items
        .iter()
        .map(|m| {
            Method::from_bytes(m.trim().as_bytes())
                .map_err(|_| CorsConfigError::InvalidMethod(m.clone()))
        })
        .collect()
}

fn parse_headers(items: &[String]) -> Result<Vec<HeaderName>, CorsConfigError> {
    items
        .iter()
        .map(|h| {
            HeaderName::from_bytes(h.trim().as_bytes())
                .map_err(|_| CorsConfigError::InvalidHeader(h.clone()))
        })
        .collect()
}
```

- **回归测试要求**：① 发送原始 TCP 请求 `GET /health/live HTTP/1.1\r\nHost: localhost\r\nOrigin: \x80\xff\r\n\r\n` 在 `Whitelist` 模式下稳定返回 `200 OK`（无 `Access-Control-Allow-Origin` 头）且进程零崩溃；② `CorsConfig { mode: AllowAllNoCredentials, credentials: true, .. }` 与 `Whitelist` 含 `"*"` 在配置校验期必返 `Err`。

---

### 1.3 High 级缺陷逐项根治设计

#### 1.3.1 `HIGH-01`：彻底卸载 `third-party/actix-http` 与 `third-party/aws-lc-rs`，引入供应链门禁

- **现网位置与根因**：
  1. [Cargo.toml#L116](../../../Cargo.toml#L116) 锁定 `third-party/actix-http` v3.20.1，源码实证暴露 3 个 2026 RustSec 高危漏洞：
     - `RUSTSEC-2026-0554`（[dispatcher.rs#L1481-L1499](../../../third-party/actix-http/src/h1/dispatcher.rs#L1481-L1499)）：Keep-Alive 复用连接第二请求不重新武装 `head_timer`，Slowloris 永久耗尽连接槽；
     - `RUSTSEC-2026-0455`（[decoder.rs#L396-L401](../../../third-party/actix-http/src/encoding/decoder.rs#L396-L401)）：无窗口限制的 Brotli 解压可借几 KB 请求体放大至 ~1 GiB 触发边缘设备 OOM；
     - `RUSTSEC-2026-0552`（[chunked.rs#L198-L222](../../../third-party/actix-http/src/h1/chunked.rs#L198-L222)）：Chunked Trailer 忽略裸 LF 导致反代后 HTTP 请求走私。
  2. [Cargo.toml#L125](../../../Cargo.toml#L125) 锁定 `third-party/aws-lc-rs`（仅为了给早已废弃的 OPC UA `Basic128Rsa15` 开后门），滞后暴露 `CVE-2026-134056`（填充块密码解密越界写）及 `CVE-2026-3336/3337/3338/4428`。
- **破坏式根治方案**：
  1. **Web 栈整体迁至 `axum 0.8 + hyper 1.x + hyper-util + tower-http 0.6.11`**：
     - 彻底删除 `third-party/actix-http`、`third-party/actix-server`、`third-party/http_02`、`third-party/h2` 与所有 `actix-*` 依赖；
     - `hyper 1.x` 原生修复全部上述 3 项 HTTP/1.1 协议解析漏洞，并显式配置：
       - `http1().header_read_timeout(Duration::from_secs(10))`（每个 Keep-Alive 复用请求均独立计时，彻底免疫 Slowloris）；
       - `http1().max_buf_size(64 * 1024)` 与 `http2().max_concurrent_streams(128)`；
       - **管理 API 仅启用响应侧压缩**（`tower_http::compression::CompressionLayer`），**禁止启用无界请求体 Brotli 解压**；所有路由强制挂载 `DefaultBodyLimit::max(...)`（普通 JSON 1 MiB，导入/上传路由按需独立放宽至 32/64 MiB）。
  2. **正式废弃 OPC UA `Basic128Rsa15` 并回归上游 `aws-lc-rs >= 1.20.0`**：
     - 删除 `third-party/aws-lc-rs` 与 `[patch.crates-io]` 中 `aws-lc-rs` 覆写条目；
     - 在 OPC UA 南向客户端与北向服务端安全策略枚举中彻底移除 `Basic128Rsa15`（保留现代合规策略 `Basic256Sha256`、`Aes128Sha256RsaOaep`、`Aes256Sha256RsaPss`，以及按锁定决策保留的 `None` 兼容端点）；
     - 根 `Cargo.toml` 声明 `aws-lc-rs = "1.20"`（允许 `cargo update` 零摩擦跟踪 1.20.x 安全补丁）。
  3. **供应链 CI 强门禁**：仓库根新增 `deny.toml` 并接入 `cargo deny check advisories bans licenses sources` + `cargo audit --deny warnings`（仅对经业务方拍板暂留的 `third-party/dnp3` 在 `deny.toml` 的 `licenses.exceptions` 中登记受控豁免并标注复审日期）。

---

#### 1.3.2 `HIGH-02`：`ng-netd` AP 字段严格白名单防注入 + 主网关去 `root` 降权

- **现网位置与根因**：
  - [ng-gateway-contracts/src/management/network/request.rs#L131-L148](../../../ng-gateway-contracts/src/management/network/request.rs#L131-L148) 仅校验 `ssid`/`password`/`country_code` 长度，未拒绝 `\r`、`\n`、`\0`、`#` 等控制或语法字符；
  - [ap_config/mod.rs#L437-L473](../../../ng-gateway-core/src/network/ap_config/mod.rs#L437-L473) 将输入直接多行插值写入 `/var/lib/ng-gateway/ap/hostapd.conf` 后由 root 权限重启 `hostapd`，可直接注入 `wpa=0\nap_isolate=0\nctrl_interface_group=users\n#`；
  - [deploy/linux/systemd/ng-gateway.service#L16-L17](../../../deploy/linux/systemd/ng-gateway.service#L16-L17) 因历史网络管理需求以 `User=root` 运行整个网关进程。
- **破坏式根治方案**：
  1. **Web 入口与 `ng-netd` 服务端双层零信任校验（Defense in Depth）**：即便 `ng-gateway` 侧已校验，`ng-netd` 在渲染任何配置文件前仍独立执行同一套白名单校验与渲染断言。
  2. **字段白名单规则**：
     - `ssid`：按 UTF-8 字节长度 `1..=32`，严格禁止 ASCII 控制字符（`0x00..=0x1F`, `0x7F`）、禁止前导/尾随空白、禁止 `#` 开头；
     - `password`（WPA2-PSK / IEEE 802.11i）：长度 `8..=63`，严格限定可打印 ASCII 字符 `0x20..=0x7E`（天然排除 `\r`/`\n`/`\0` 与非 ASCII 字节）；
     - `country_code`：严格匹配 2 位大写 ASCII 字母 `^[A-Z]{2}$`（ISO 3166-1 alpha-2）；
     - `interface`：严格匹配 Linux 网卡名白名单 `^[a-zA-Z0-9_-]{1,15}$`；
     - `channel`：严格限定合法 2.4GHz（`0` 自动 或 `1..=14`）与 5GHz（`36, 40, 44, 48, 149, 153, 157, 161, 165`）信道枚举。
  3. **配置文件渲染层防注入断言**：对 `hostapd.conf`、`dnsmasq-ap.conf` 及任何 systemd `EnvironmentFile`（`ap-env`）的每个插值变量执行 `assert_safe_conf_value` / `assert_safe_env_value`（拒绝 `\r`, `\n`, `\0`, `$`, `` ` ``, `\`, `"`, `'`），并且将渲染输出与预设固定模板逐行比对，校验渲染结果行数与预期完全一致（任何换行注入都将导致行数溢出直接失败）。

```rust
use garde::Validate;
use serde::Deserialize;
use thiserror::Error;

/// Strict validation error for Access Point configuration inputs.
#[derive(Debug, Error)]
pub enum ApValidationError {
    #[error("invalid SSID: must be 1..=32 UTF-8 bytes without ASCII control characters or leading '#'")]
    InvalidSsid,
    #[error("invalid WPA2 passphrase: must be 8..=63 printable ASCII bytes (0x20..=0x7E)")]
    InvalidPassphrase,
    #[error("invalid country code: must match ^[A-Z]{{2}}$")]
    InvalidCountryCode,
    #[error("invalid interface name: must match ^[a-zA-Z0-9_-]{{1,15}}$")]
    InvalidInterface,
    #[error("unsupported Wi-Fi channel: {0}")]
    InvalidChannel(u32),
    #[error("rendered configuration failed line-count or metacharacter invariant check")]
    RenderInvariantViolation,
}

/// Request payload accepted by both Web API and `ng-netd` RPC.
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfigureApRequest {
    #[garde(custom(validate_ssid_opt))]
    pub ssid: Option<String>,
    #[garde(custom(validate_wpa_passphrase_opt))]
    pub password: Option<String>,
    #[garde(custom(validate_channel_opt))]
    pub channel: Option<u32>,
    #[garde(custom(validate_country_code_opt))]
    pub country_code: Option<String>,
    #[garde(skip)]
    pub restart: Option<bool>,
}

/// Validate SSID per IEEE 802.11 (1..=32 UTF-8 bytes, no control bytes, no leading comment `#`).
pub fn validate_ssid(ssid: &str) -> Result<(), ApValidationError> {
    let bytes = ssid.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 32
        || bytes[0] == b'#'
        || bytes.iter().any(|&b| b <= 0x1F || b == 0x7F)
    {
        return Err(ApValidationError::InvalidSsid);
    }
    Ok(())
}

/// Validate WPA2 passphrase per IEEE 802.11i (8..=63 printable ASCII bytes).
pub fn validate_wpa_passphrase(pass: &str) -> Result<(), ApValidationError> {
    let bytes = pass.as_bytes();
    if !(8..=63).contains(&bytes.len()) || bytes.iter().any(|&b| !(0x20..=0x7E).contains(&b)) {
        return Err(ApValidationError::InvalidPassphrase);
    }
    Ok(())
}

/// Validate ISO 3166-1 alpha-2 regulatory country code.
pub fn validate_country_code(code: &str) -> Result<(), ApValidationError> {
    let bytes = code.as_bytes();
    if bytes.len() != 2 || !bytes.iter().all(u8::is_ascii_uppercase) {
        return Err(ApValidationError::InvalidCountryCode);
    }
    Ok(())
}

/// Validate Linux network interface name (`IFNAMSIZ - 1 = 15`).
pub fn validate_interface_name(iface: &str) -> Result<(), ApValidationError> {
    let bytes = iface.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 15
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
    {
        return Err(ApValidationError::InvalidInterface);
    }
    Ok(())
}

/// Enforce single-line shell/env safety before writing `ap-env` or `dnsmasq-ap.conf`.
pub fn assert_safe_shell_env_value(value: &str) -> Result<(), ApValidationError> {
    if value.bytes().any(|b| {
        b <= 0x1F
            || b == 0x7F
            || matches!(b, b'$' | b'`' | b'\\' | b'"' | b'\'' | b';' | b'|' | b'&')
    }) {
        return Err(ApValidationError::RenderInvariantViolation);
    }
    Ok(())
}

fn validate_ssid_opt(value: &Option<String>, _ctx: &()) -> garde::Result {
    if let Some(v) = value {
        validate_ssid(v).map_err(|e| garde::Error::new(e.to_string()))?;
    }
    Ok(())
}

fn validate_wpa_passphrase_opt(value: &Option<String>, _ctx: &()) -> garde::Result {
    if let Some(v) = value {
        validate_wpa_passphrase(v).map_err(|e| garde::Error::new(e.to_string()))?;
    }
    Ok(())
}

fn validate_country_code_opt(value: &Option<String>, _ctx: &()) -> garde::Result {
    if let Some(v) = value {
        validate_country_code(v).map_err(|e| garde::Error::new(e.to_string()))?;
    }
    Ok(())
}

fn validate_channel_opt(value: &Option<u32>, _ctx: &()) -> garde::Result {
    if let Some(ch) = *value {
        let valid = ch == 0
            || (1..=14).contains(&ch)
            || matches!(ch, 36 | 40 | 44 | 48 | 149 | 153 | 157 | 161 | 165);
        if !valid {
            return Err(garde::Error::new(
                ApValidationError::InvalidChannel(ch).to_string(),
            ));
        }
    }
    Ok(())
}
```

  4. **`ng-gateway.service` 降权、外部插件 `Landlock LSM + close_range` 与 `ng-netd` `SO_PEERCRED` PID/exe 双校验**：
     ```ini
     # /etc/systemd/system/ng-gateway.service (与文档 10 100% 统一的生产最小权限配置)
     [Service]
     Type=notify
     User=ng-gateway
     Group=ng-gateway
     SupplementaryGroups=dialout
     UMask=0077
     RuntimeDirectory=ng-gateway
     RuntimeDirectoryMode=0700
     KillMode=control-group
     NoNewPrivileges=true
     ProtectSystem=strict
     ProtectHome=true
     PrivateTmp=true
     ProtectKernelTunables=true
     ProtectKernelModules=true
     RestrictSUIDSGID=true
     LockPersonality=true
     # 启用受控 cgroup v2 子树委派；严禁设置 ProtectControlGroups=true！（二者互斥会导致 /sys/fs/cgroup 只读 EROFS）
     Delegate=memory cpu pids
     MemoryAccounting=true
     CPUAccounting=true
     TasksAccounting=true
     ReadOnlyPaths=/var/lib/ng-gateway/config /etc/ng-gateway/trusted-keys
     # 精确最小可写路径集（严格隔离 /var/lib/ng-gateway/ap 与只读 config/）
     ReadWritePaths=/var/lib/ng-gateway/data /var/lib/ng-gateway/logs /var/lib/ng-gateway/certs /var/lib/ng-gateway/pki /var/lib/ng-gateway/secrets /var/lib/ng-gateway/plugins /var/lib/ng-gateway/drivers/custom /run/ng-gateway
     # 仅在显式启用 IEC 61850 GOOSE L2 抓包的现场通过 drop-in 授予:
     # AmbientCapabilities=CAP_NET_RAW
     # CapabilityBoundingSet=CAP_NET_RAW
     ```
     - **cgroup v2 叶节点自迁移**：`ng-gateway-bin` 在 `main()` 构建 Tokio Runtime 之前自迁移至 `<svc_cg>/host/cgroup.procs`，再向 `<svc_cg>/cgroup.subtree_control` 写入 `+memory +cpu +pids`（遵守 Linux cgroup v2 No Internal Processes Rule，兼容 systemd 249/252/254+），外部插件入组兄弟叶节点 `<svc_cg>/plugin-<id>/`（详见文档 10 第 2.4 节）。
     - **阻断同 UID 外部插件横向窃密与提权（`pre_exec` Linux Landlock LSM + `close_range(4, ~0)`）**：由于非特权宿主（`User=ng-gateway`、`NoNewPrivileges=true`）无 `CAP_SETUID`，外部插件子进程必然与主进程共享 `UID=ng-gateway`。若不做内核级隔离，失陷插件可直接 `open("/var/lib/ng-gateway/secrets/master.key")`、`open(".../ng-gateway.db")` 或直连 `ng-netd`！因此宿主在 `Command::pre_exec` 中强制执行双硬防线：
       1. **Linux Landlock LSM 最小文件系统白名单**（Linux 5.13+，非特权进程可直接调用，`landlock` crate ABI v1–v4 自动协商）：在设置 `PR_SET_NO_NEW_PRIVS` 后立即施加规则——**仅只读放行**系统动态库与证书（`/usr/lib`、`/lib`、`/etc/ld.so.*`、`/etc/ssl/certs`、`/etc/resolv.conf`）及该插件专属解压目录 `/var/lib/ng-gateway/plugins/extracted/<plugin_id>/`；**仅读写放行**该插件专属 UDS 目录 `/run/ng-gateway/plugins/<instance_id>/`、专属状态目录 `data/state/plugins/<plugin_id>/` 及（仅当 `manifest` 声明 `serial_devices = true` 时）`/dev/ttyS*`/`/dev/ttyUSB*`/`/dev/ttyACM*`；内核层硬封死 `/var/lib/ng-gateway/secrets/`、`/var/lib/ng-gateway/data/`、`/var/lib/ng-gateway/config/` 与 `/run/ng-netd/`（访问直接返回 `EACCES`）；
       2. **`close_range(4, ~0, 0)`（回退循环 `close`）**：仅保留 `stdin/stdout/stderr`（0..=2）、握手匿名 Pipe（FD 3）与匿名 `SCM_RIGHTS` `socketpair`（FD 4），关闭其余一切可能被继承的宿主 SQLite / KEK / `ng-netd` 文件描述符。
     - **`ng-netd` `SO_PEERCRED` PID/exe 双校验**：`ng-netd` 以独立非特权用户 `User=ng-netd`、`Group=ng-gateway` 运行，监听唯一 UDS 路径 **`/run/ng-netd/api.sock`**（权限 `0660`，属主 `ng-netd:ng-gateway`）。每次接受 UDS 连接时通过内核 `SO_PEERCRED`（`tokio::net::UnixStream::peer_cred()`）执行双校验：① `peer_uid == ng_gateway_uid`（或 `root` 运维 CLI）；② 核验 `peer_pid` 对应的 **`/proc/<peer_pid>/exe`** 规范路径必须精确等于 `/opt/ng-gateway/bin/ng-gateway-bin`（从进程二进制身份维度彻底拒绝任何同 UID 外部插件子进程连接 `ng-netd`！）。

---

#### 1.3.3 `HIGH-03`：`net-debug` 三重 SSRF 根治（3xx 重定向 + IPv6 映射 + DNS Rebinding）

- **现网位置与根因**：
  - [net_debug/mod.rs#L334-L384](../../../ng-gateway-web/src/api/boot/net_debug/mod.rs#L334-L384) 与 [net_debug/target.rs#L11-L88](../../../ng-gateway-web/src/api/boot/net_debug/target.rs#L11-L88) 存在三重致命绕过：
    1. 默认 `follow_redirects = true` 且 `Policy::limited(5)` 未对 3xx `Location` 目标重新执行 IP 校验；
    2. `is_disallowed_ip` 未对 IPv6 调用 `v6.to_ipv4_mapped()`（`::ffff:127.0.0.1` 与 `::ffff:169.254.169.254` 直接穿透），且未封禁阿里云 IMDS `100.64.0.0/10`（`100.100.100.200`）与 AWS IPv6 IMDS `fc00::/7`（`fd00:ec2::254`）；
    3. 先 `lookup_host` 校验后再交给 `reqwest` 重新执行 DNS 解析，存在典型 DNS Rebinding TOCTOU 竞态。
- **破坏式根治方案**：
  1. **完善 `is_disallowed_ip` 覆盖全族保留/回环/元数据网段**：
     - IPv6 优先解包 `to_ipv4_mapped()`、`to_ipv4()`（兼容地址 `::/96`）及 6to4 (`2002::/16`) 内嵌 IPv4，递归交由 IPv4 规则校验；
     - 永久封禁（**不可配置豁免**）：IPv4 `0.0.0.0/8`、`127.0.0.0/8`、`169.254.0.0/16`（Link-Local & AWS/Azure/GCP IMDS）、`100.64.0.0/10`（CGNAT & 阿里云 IMDS `100.100.100.200`）、`224.0.0.0/4`（组播）、`240.0.0.0/4`（保留/广播）；IPv6 `::`、`::1`、`fe80::/10`（Link-Local）、`fc00::/7`（ULA & AWS IPv6 IMDS `fd00:ec2::254`）、`ff00::/8`（组播）、`2001::/32`（Teredo）。
     - 工业现场兼容边界：RFC 1918 私网段（`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`）默认受配置 `[web.net_debug].allow_private_lan = true`（因为现场工程师需要用 `net-debug` 探测车间 PLC/SCADA），但回环、本机链路本地与云元数据网段**永不放开**。
  2. **自定义 `SafeDnsResolver`（实现 `reqwest::dns::Resolve`）彻底消灭 DNS Rebinding TOCTOU**：
     - 所有 `reqwest` 连接的域名解析均强制经过 `SafeDnsResolver::resolve(name)`：实时调用 `tokio::net::lookup_host`，逐一校验全部解析出的 IP，**只要返回列表中存在任意一个禁止 IP 立刻整批拒绝**，随后将已通过校验的 `SocketAddr` 列表直接返回给 Hyper 连接器建立 TCP 连接（**一次解析、原地直连、零二次解析机会**）。
     - 对于 `/tcp` 与 `/ping` 同样只使用 `resolve_and_validate_host` 返回的已校验 `SocketAddr` 直接 `TcpStream::connect(validated_addr)`，绝不再传域名字符串。
  3. **默认禁止 3xx 自动重定向 + 允许跟随时的每跳双保险**：
     - `HttpRequest.follow_redirects` **默认值改为 `false`**；
     - 即便操作员显式开启 `follow_redirects = true`（上限 5 跳），`redirect::Policy::custom` 每一跳强制校验目标 URL 必须为 `http`/`https`（禁 `file://` 等协议降级）且禁止嵌入 `username:password@`，同时新跳连接再次强制流经 `SafeDnsResolver` 对新 Host/IP 实时验封，彻底封死 302 跳转内网/回环攻击。

```rust
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::{Attempt, Policy},
    Client,
};
use tokio::net::lookup_host;

/// Returns true if `ip` must never be targeted by net-debug (loopback, IMDS, CGNAT, ULA, link-local).
pub fn is_disallowed_ip(ip: IpAddr, allow_private_lan: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_v4(v4, allow_private_lan),
        IpAddr::V6(v6) => is_disallowed_v6(v6, allow_private_lan),
    }
}

fn is_disallowed_v4(v4: Ipv4Addr, allow_private_lan: bool) -> bool {
    let octets = v4.octets();
    let is_this_network = octets[0] == 0; // 0.0.0.0/8
    let is_cgnat = octets[0] == 100 && (octets[1] & 0xC0) == 64; // 100.64.0.0/10 (includes Alibaba IMDS 100.100.100.200)
    let is_reserved_240 = octets[0] >= 240; // 240.0.0.0/4 & 255.255.255.255

    if v4.is_loopback()
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || is_this_network
        || is_cgnat
        || is_reserved_240
    {
        return true;
    }
    if !allow_private_lan && v4.is_private() {
        return true;
    }
    false
}

fn is_disallowed_v6(v6: Ipv6Addr, allow_private_lan: bool) -> bool {
    // 1. Unwrap IPv4-mapped (::ffff:0:0/96) and deprecated IPv4-compatible (::/96) addresses.
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_disallowed_v4(v4, allow_private_lan);
    }
    let segs = v6.segments();
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && !v6.is_unspecified() && !v6.is_loopback() {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xFF) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xFF) as u8,
        );
        return is_disallowed_v4(embedded, allow_private_lan);
    }
    // 2. Unwrap 6to4 (2002::/16) embedded IPv4 address.
    if segs[0] == 0x2002 {
        let embedded = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xFF) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xFF) as u8,
        );
        return is_disallowed_v4(embedded, allow_private_lan);
    }
    // 3. Block Teredo (2001:0000::/32), ULA (fc00::/7, includes AWS IPv6 IMDS fd00:ec2::254),
    //    link-local (fe80::/10), loopback (::1), unspecified (::), and multicast (ff00::/8).
    let is_teredo = segs[0] == 0x2001 && segs[1] == 0x0000;
    let is_ula = (segs[0] & 0xFE00) == 0xFC00;
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || v6.is_unicast_link_local()
        || is_ula
        || is_teredo
}

/// Custom `reqwest` DNS resolver that validates every resolved IP right before TCP dial,
/// eliminating DNS Rebinding TOCTOU and 3xx redirect bypasses in a single choke point.
#[derive(Debug, Clone)]
pub struct SafeDnsResolver {
    allow_private_lan: bool,
}

impl Resolve for SafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let allow_private_lan = self.allow_private_lan;
        Box::pin(async move {
            // Handle IP literals explicitly as well.
            if let Ok(ip) = host.parse::<IpAddr>() {
                if is_disallowed_ip(ip, allow_private_lan) {
                    return Err(Box::new(IoError::new(
                        StdErrorKind::PermissionDenied,
                        format!("target IP is blocked by SSRF policy: {ip}"),
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
                let addrs: Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }

            let resolved = lookup_host((host.as_str(), 0)).await.map_err(|err| {
                Box::new(err) as Box<dyn std::error::Error + Send + Sync>
            })?;
            let mut safe_addrs = Vec::new();
            for addr in resolved {
                if is_disallowed_ip(addr.ip(), allow_private_lan) {
                    return Err(Box::new(IoError::new(
                        StdErrorKind::PermissionDenied,
                        format!("resolved IP is blocked by SSRF policy: {}", addr.ip()),
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
                safe_addrs.push(addr);
            }
            if safe_addrs.is_empty() {
                return Err(Box::new(IoError::new(
                    StdErrorKind::NotFound,
                    "DNS lookup returned no addresses",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: Addrs = Box::new(safe_addrs.into_iter());
            Ok(addrs)
        })
    }
}

/// Build an SSRF-hardened `reqwest::Client` for `POST /api/v1/net-debug/http`.
pub fn build_safe_debug_http_client(
    timeout: Duration,
    follow_redirects: bool,
    insecure_tls: bool,
    allow_private_lan: bool,
) -> Result<Client, reqwest::Error> {
    let redirect_policy = if follow_redirects {
        Policy::custom(|attempt: Attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects (max 5)");
            }
            let url = attempt.url();
            if !matches!(url.scheme(), "http" | "https") {
                return attempt.error("redirect scheme must be http or https");
            }
            if !url.username().is_empty() || url.password().is_some() {
                return attempt.error("redirect URL must not embed credentials");
            }
            attempt.follow()
        })
    } else {
        Policy::none()
    };

    Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(5)))
        .redirect(redirect_policy)
        .dns_resolver(Arc::new(SafeDnsResolver { allow_private_lan }))
        .no_proxy() // Prevent SSRF bypass via HTTP_PROXY/ALL_PROXY environment variables.
        .danger_accept_invalid_certs(insecure_tls)
        .user_agent("ng-gateway/net-debug")
        .build()
}
```

- **回归测试要求**：① 搭建本地恶意 HTTP 302 跳转至 `http://127.0.0.1:8978/metrics` 与 `http://169.254.169.254/`，无论 `follow_redirects` 为 `false` 还是 `true` 均被拦截；② `http://[::ffff:127.0.0.1]:8978/`、`100.100.100.200`、`[fd00:ec2::254]`、`[2002:7f00:0001::1]` 全部拒收；③ 模拟首次公网、二次 `127.0.0.1` 的 DNS 响应在 `SafeDnsResolver` 中绝不发起向 `127.0.0.1` 的连接。

---

#### 1.3.4 `HIGH-04`：双缓冲预校验热更新与 `OnceLock` 隔离锁缺陷根治

- **现网位置与根因**：
  1. [configuration/mod.rs#L695-L705](../../../ng-gateway-core/src/configuration/mod.rs#L695-L705) 中 `Operation::Change` 调用 `self.activate(change).await` 丢弃了激活结果，一律向 Web 返回 `Ok(())`（**HTTP 200 OK**）；
  2. [configuration/mod.rs#L1065-L1210](../../../ng-gateway-core/src/configuration/mod.rs#L1065-L1210) 先强杀旧采集器与旧驱动再准备/启动新通道，一旦新配置启动失败或超时，旧产线通道已被杀且无自动回滚，造成静默断流；
  3. [configuration/mod.rs#L1331-L1336](../../../ng-gateway-core/src/configuration/mod.rs#L1331-L1336) 的 `self.unconfirmed.set(candidate)` 使用 `OnceLock`，当并发出现第二笔未确认写（`CommitUnknown`）时静默丢弃后续 `candidate` 及其 `_channel_guards` 排他锁。
- **破坏式根治方案（Double-Buffered Pre-Validated Hot Reload）**：

```mermaid
sequenceDiagram
    participant API as Axum Handler
    participant Coord as ConfigurationCoordinator
    participant DB as SQLite WAL
    participant RT as SouthwardRuntime (旧通道存活)
    participant NewDrv as 影子通道实例 (新配置)

    API->>Coord: update_channel(id, patch)
    Coord->>DB: 读取事务前快照 prev_snapshot
    Coord->>Coord: 合并补丁 + AES-256-GCM 凭证合并 + Schema/连接参数校验
    Coord->>NewDrv: Phase 1 预构造 & 校验 (prepare_candidate)
    Note over RT: 旧通道持续采控，零中断!
    alt Phase 1 失败 (参数/证书/凭证/驱动初始化非法)
        NewDrv-->>Coord: Err(PrepareFailed)
        Coord-->>API: 422 Problem Details (旧通道完好运行，DB 未写)
    else Phase 1 成功
        Coord->>DB: 单事务提交新版本 + 记录 desired_revision
        Coord->>RT: Phase 2 原子切换 (停旧句柄 -> 挂载新句柄 -> 启动)
        alt Phase 2 启动成功
            Coord->>DB: 标记 applied_revision = desired_revision
            Coord-->>API: 200 OK (新通道已激活)
        else Phase 2 启动失败 / 超时
            Coord->>RT: 销毁失败的新实例
            Coord->>DB: 自动回滚恢复 prev_snapshot
            Coord->>RT: 重新拉起 prev_snapshot 旧通道
            Coord-->>API: 502/504 Problem Details (code=CHANNEL_ACTIVATION_FAILED, rolled_back=true)
        end
    end
```

  - **错误返回契约（严禁吞错返 200）**：`activate` 返回明确 `Result<ActivationSummary, ActivationError>`，`ActivationError` 映射为 RFC 9457 `application/problem+json`：
    ```json
    {
      "type": "https://ng-gateway.dev/errors/channel-activation-failed",
      "title": "Channel hot-reload activation failed",
      "status": 502,
      "code": "CHANNEL_ACTIVATION_FAILED",
      "detail": "modbus tcp connection timed out after 5000ms",
      "extensions": {
        "channelId": 12,
        "rolledBack": true,
        "previousChannelRunning": true
      }
    }
    ```
  - **修复 `unconfirmed` 隔离锁丢失**：
    ```rust
    /// Retains every unconfirmed write's channel exclusion guards until manual recovery or restart.
    unconfirmed: parking_lot::Mutex<Vec<UnconfirmedConfiguration>>,

    fn quarantine(&self, candidate: UnconfirmedConfiguration) {
        self.stopping.store(true, Ordering::Release);
        self.before_commit_stop.cancel();
        self.unconfirmed.lock().push(candidate);
    }
    ```
- **回归测试要求**：① 提交非法驱动参数热更新，验证返回 `422` 且旧通道 0 丢包持续运行；② 模拟目标 PLC 断连超时（>5s）触发热更新，验证返回 `502`/`504`、`rolledBack: true` 且旧配置通道自动恢复采集；③ 并发注入两笔 `CommitUnknown`，验证两者的通道锁均驻留在 `unconfirmed` 队列中直至进程退出。

---

#### 1.3.5 `HIGH-05`：TLS 启用默认关闭明文 HTTP `8978` 与 `/metrics` 防慢读加固

- **现网位置与根因**：
  - [ng-gateway-web/src/lib.rs#L711-L725](../../../ng-gateway-web/src/lib.rs#L711-L725) 在绑定 HTTPS 之后仍**无条件**调用 `server.bind(&addr)` 暴露明文 HTTP；
  - 根 [gateway.toml#L247](../../../gateway.toml#L247) 默认 `5678/5679` 与 Linux 包 `8978/8979` 分裂；
  - [api/public/metrics.rs#L16-L36](../../../ng-gateway-web/src/api/public/metrics.rs#L16-L36) 缺少并发抓取与慢客户端写超时保护。
- **破坏式根治方案（严守用户锁定边界）**：
  1. **全平台默认端口统一为 `8978` (HTTP) / `8979` (HTTPS)**，同步更新根 `gateway.toml`、`deploy/linux/resources/gateway.toml`、`deploy/helm/ng-gateway/values.yaml` 与 `postinstall.sh` / E2E 测试夹具。
  2. **明文 HTTP 监听受控开关设计**：
     ```toml
     [web]
     host = "0.0.0.0"
     port = 8978
     # 缺省自动推导：
     # - 当 [web.tls].enabled = true 时，http_enabled 默认 false（彻底关闭 8978 明文监听！）
     # - 当 [web.tls].enabled = false 时，http_enabled 默认 true（仅开 8978）
     # 若现场确需保留 8978 自动跳转至 HTTPS，可显式设 http_redirect_https = true
     # http_enabled = false
     http_redirect_https = false

     [web.tls]
     enabled = true
     port = 8979
     mode = "auto_self_signed" # auto_self_signed | provided
     certificate = "./certs/cert.pem"
     private_key = "./certs/key.pem"
     ```
     ```rust
     /// Effective listener binding matrix enforced by `ng-gateway-web`.
     pub enum HttpBindMode {
         /// Do not bind plaintext HTTP port at all (default whenever TLS is enabled).
         Disabled,
         /// Bind plaintext port solely to issue `308 Permanent Redirect` to HTTPS port.
         RedirectToHttps,
         /// Serve full HTTP API over plaintext (default only when TLS is disabled, or explicit opt-in).
         FullPlaintext,
     }

     impl WebSettings {
         /// Resolve effective plaintext HTTP mode from explicit overrides and TLS state.
         pub fn effective_http_mode(&self) -> HttpBindMode {
             if self.tls.enabled {
                 match (self.http_enabled, self.http_redirect_https) {
                     (Some(true), false) => HttpBindMode::FullPlaintext,
                     (_, true) => HttpBindMode::RedirectToHttps,
                     (None | Some(false), false) => HttpBindMode::Disabled,
                 }
             } else {
                 match self.http_enabled {
                     Some(false) => HttpBindMode::Disabled,
                     None | Some(true) => HttpBindMode::FullPlaintext,
                 }
             }
         }
     }
     ```
  3. **`/metrics` 合规加固（严守不移口、不加鉴权边界）**：
     - 保持挂载于业务主端口根路径 `GET /metrics`（与 `HEAD /metrics`），**不经过 JWT 认证与 RBAC，不独立拆端口**；
     - 叠加 4 重只读与抗 DoS 护栏：
       1. **严格只读**：路由仅注册 `get`/`head`，非 `GET`/`HEAD` 自动返回 `405 Method Not Allowed`，挂载 `DefaultBodyLimit::max(0)` 拒收任何请求体；
       2. **1 秒只读内存快照缓存（Single-Flight Coalescing）**：多个 Prometheus 节点并发拉取或恶意脚本高频刷 `/metrics` 时，1000ms 内共享同一份预编码 `Bytes` 快照（基于 `Arc<Mutex<Option<(Instant, Bytes)>>>`），将并发编码 CPU 放大压低至恒定 O(1)；
       3. **并发限流 + 抓取/写超时**：`tokio::sync::Semaphore::new(8)` 限制同时活跃的 `/metrics` 响应流数，叠加 `TimeoutLayer::new(Duration::from_secs(5))`（服务端生成超时）与连接层慢客户端写超时（10s 内客户端不读取即断连释放 FD）；
       4. 响应头固定 `Cache-Control: no-store`、`X-Content-Type-Options: nosniff`。

---

#### 1.3.6 `HIGH-06`：`governor 0.10.4 + tower_governor 0.8.0` 双层无锁登录限流

- **现网位置与根因**：
  - [ng-gateway-core/src/auth/rate.rs#L61-L101](../../../ng-gateway-core/src/auth/rate.rs#L61-L101) 仅按 `username` 与单一全局桶限流（完全无客户端 IP 维度），且在同步 `StdMutex` 下每次请求 O(N) 扫描 `self.accounts.retain(...)`，攻击者每 30 秒提交 1 次错误密码即可永久锁死管理员账号，或以 4 req/s 拖垮全站登录。
- **破坏式根治方案**：
  1. 彻底删除 `ng-gateway-core/src/auth/rate.rs`；
  2. **可信代理 IP 提取器（`TrustedProxyIpExtractor`）**：
     - `[web].trusted_proxies = []`（支持 `ipnet::IpNet` CIDR 列表，如 `["127.0.0.1/32", "10.0.0.0/8"]`，**默认空列表**）；
     - 仅当内核 TCP `ConnectInfo<SocketAddr>` 的对端 IP 命中 `trusted_proxies` 时，才从右向左剥离 `X-Forwarded-For` 中属于可信代理的跳，取第一个非可信 IP；否则**无条件忽略任何伪造的 `X-Forwarded-For` / `X-Real-IP` 请求头**，直接使用 `peer_addr.ip()`！
  3. **双层无锁 GCRA 限流防线**：
     - **L1（Axum 边缘路由层 — `tower_governor 0.8.0`，按 `client_ip` 限流 + 登录舱壁并发隔离）**：
       - 单 IP 突发按硬件档位收敛：**`constrained` 档位 `burst = 8`**、`standard/high` 档位 `burst = 20`，补充速率 `1 req / 3s`；同时为 `/api/v1/auth/login` 单独挂载独立 `ConcurrencyLimitLayer`（`constrained = 4`、`standard/high = 8`），严禁登录排队打满全站控制面连接池；
       - 超限直接拦截在认证业务逻辑与 Argon2id 计算之前，返回 `429 Too Many Requests` + 标准 `Retry-After` 与 RFC 9457 JSON；
       - **彻底隔离单恶意 IP，绝不影响其他合法管理终端的登录**。
     - **L2（认证服务层 — `governor 0.10.4` `DashMapStateStore`，按 `(client_ip, normalized_username)` 复合键限流）**：
       - 对每个 `(client_ip, username)` 维护独立 GCRA 桶（`burst = 5`，每 30s 恢复 1 令牌），精准遏制单源对特定账号的口令爆破，同时确保**攻击者从 IP-A 狂扫 `admin` 绝对不会锁死运维在 IP-B 上的 `admin` 登录**！
       - 为防海量随机 IP + 随机用户名打爆内存：后台轻量任务每 60s 调用 `limiter.retain_recent()` + `shrink_to_fit()`，且设置 `max_tracked_keys = 16_384` 硬上限（超出时仅拒绝新恶意 key，不阻塞既有已认证会话）。

```rust
use std::{
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

use axum::http::Request;
use governor::{
    clock::DefaultClock,
    state::keyed::DashMapStateStore,
    Quota, RateLimiter,
};
use ipnet::IpNet;
use tower_governor::{
    errors::GovernorError,
    governor::GovernorConfigBuilder,
    key_extractor::KeyExtractor,
    GovernorLayer,
};

/// Extracts the real client IP while preventing `X-Forwarded-For` spoofing.
#[derive(Debug, Clone)]
pub struct TrustedProxyIpExtractor {
    trusted_proxies: Arc<[IpNet]>,
}

impl TrustedProxyIpExtractor {
    /// Construct an extractor trusting only hops matching `trusted_proxies`.
    pub fn new(trusted_proxies: Vec<IpNet>) -> Self {
        Self {
            trusted_proxies: trusted_proxies.into(),
        }
    }

    /// Resolve effective client IP from peer address and optional `X-Forwarded-For`.
    pub fn resolve<B>(&self, req: &Request<B>) -> Result<IpAddr, GovernorError> {
        let peer_ip = req
            .extensions()
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip())
            .ok_or(GovernorError::UnableToExtractKey)?;

        if !self.is_trusted(peer_ip) {
            // Peer is not a trusted reverse proxy; ignore client-supplied forwarding headers.
            return Ok(peer_ip);
        }

        if let Some(xff) = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        {
            // Walk right-to-left skipping trusted proxy hops to find the real client edge IP.
            for raw in xff.rsplit(',') {
                if let Ok(ip) = raw.trim().parse::<IpAddr>() {
                    if !self.is_trusted(ip) {
                        return Ok(ip);
                    }
                }
            }
        }
        Ok(peer_ip)
    }

    fn is_trusted(&self, ip: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|net| net.contains(&ip))
    }
}

impl KeyExtractor for TrustedProxyIpExtractor {
    type Key = IpAddr;

    fn extract<T>(&self, req: &Request<T>) -> Result<Self::Key, GovernorError> {
        self.resolve(req)
    }
}

/// Layer 1 (HTTP edge) per-IP GCRA rate limiter layer for `/api/v1/auth/login` (`tower_governor 0.8.0`).
pub fn build_login_ip_rate_limit_layer(
    trusted_proxies: Vec<IpNet>,
    burst_size: u32,
) -> Result<
    GovernorLayer<TrustedProxyIpExtractor, governor::middleware::NoOpMiddleware, axum::body::Body>,
    String,
> {
    let config = GovernorConfigBuilder::default()
        .key_extractor(TrustedProxyIpExtractor::new(trusted_proxies))
        .per_second(3) // 1 token replenished every 3s
        .burst_size(burst_size) // constrained: 8; standard/high: 20
        .finish()
        .ok_or_else(|| "invalid login IP rate limit configuration".to_owned())?;
    Ok(GovernorLayer::new(config))
}

/// Layer 2 (AuthService) lock-free `(client_ip, username)` GCRA limiter.
pub struct LoginAccountIpLimiter {
    limiter: RateLimiter<(IpAddr, String), DashMapStateStore<(IpAddr, String)>, DefaultClock>,
    max_keys: usize,
}

impl LoginAccountIpLimiter {
    /// Create a composite `(client_ip, username)` limiter (5 burst, 1 refill per 30s).
    pub fn new(max_keys: usize) -> Self {
        let quota = Quota::with_period(Duration::from_secs(30))
            .unwrap_or_else(|| Quota::per_minute(NonZeroU32::MIN))
            .allow_burst(NonZeroU32::new(5).unwrap_or(NonZeroU32::MIN));
        Self {
            limiter: RateLimiter::dashmap(quota),
            max_keys,
        }
    }

    /// Admit a login attempt for `(client_ip, username)` in O(1) without global lock contention.
    pub fn check(&self, client_ip: IpAddr, username: &str) -> Result<(), Duration> {
        let key = (client_ip, username.to_ascii_lowercase());
        if self.limiter.len() >= self.max_keys {
            // Evict expired idle entries before rejecting to prevent hash-flooding DoS.
            self.limiter.retain_recent();
            if self.limiter.len() >= self.max_keys {
                return Err(Duration::from_secs(30));
            }
        }
        self.limiter
            .check_key(&key)
            .map_err(|not_until| not_until.wait_time_from(governor::clock::Clock::now(&DefaultClock::default())))
    }

    /// Periodic background maintenance called every 60s to reclaim expired buckets.
    pub fn gc(&self) {
        self.limiter.retain_recent();
        self.limiter.shrink_to_fit();
    }
}
```

---

### 1.4 Medium 级与契约/输入联审补强（`MED-01` ~ `MED-06` + `MED-EX`）

#### `MED-01`：`NGCollector` 持全局写锁等待任务退出引发管理面级联卡死
- **现网位置**：[ng-gateway-core/src/collector/mod.rs#L708-L785](../../../ng-gateway-core/src/collector/mod.rs#L708-L785)（持全局 `task_lifecycle.lock()` + `collection_tasks.write()` 跨 `task.await`）。
- **根治设计**：
  1. 取消全局 `task_lifecycle: Mutex<...>`，改为每通道独立锁 `channel_locks: DashMap<ChannelId, Arc<tokio::sync::Mutex<()>>>`（通道 A 启停完全不阻塞通道 B）；
  2. `remove_channel_task` 严守**绝不持容器锁跨 `.await`**：先取出并移出 `(CancellationToken, JoinHandle<()>)`，立刻 `drop` 容器锁，执行 `token.cancel()`，再在有限超时（如 3s）内 `await` 优雅退出，超时后强制 `handle.abort()` 并 `await` 回收句柄。

#### `MED-02`：`NativeImageRegistry` 硬编码 `/tmp` 执行 `dlopen` 在 `noexec` 主机全军覆没
- **现网位置**：[ng-gateway-native/src/plugin_identity/resident.rs#L936](../../../ng-gateway-native/src/plugin_identity/resident.rs#L936), [L1019-L1026](../../../ng-gateway-native/src/plugin_identity/resident.rs#L1019-L1026)。
- **根治设计**：
  - 随着内置驱动静态化，彻底删除 `NativeImageRegistry` 及 `/tmp/ng-gateway-native-images-*` 快照逻辑；
  - 外部 `.ngpkg` 插件解包后的可执行文件固定存放在可配置路径 `[plugins].extracted_dir`（默认 `<runtime_dir>/plugins/extracted/<plugin_id>/<sha256>/`，目录权限 `0700`，可执行文件 `0500`），与 `/tmp` 彻底解耦，确保 `/tmp` 挂载 `noexec,nosuid,nodev` 的等保/CIS 加固主机及容器 100% 正常运行。

#### `MED-03`：SQLite `DELETE` 锁抖动与 JWT/会话吊销一致性缓存
- **现网位置**：[ng-gateway-storage/src/sql/sqlite.rs#L120-L163](../../../ng-gateway-storage/src/sql/sqlite.rs#L120-L163) 与 [ng-gateway-core/src/auth/mod.rs#L790-L797](../../../ng-gateway-core/src/auth/mod.rs#L790-L797)。
- **根治设计**：
  1. **SQLite 切换 `WAL + synchronous = FULL` + `foreign_keys = ON` + `busy_timeout = 5000`**：写事务不再阻塞并发读连接，同时保留与断电一致性等价的 `FULL` 同步等级（配合定期 `PRAGMA wal_checkpoint(PASSIVE)` 与 `PRAGMA max_page_count` 物理体积上限；本轮不纳入 `VACUUM INTO` 热备）。
  2. **`auth_session` 强一致热缓存 + `revocation_epoch` 单调代次围栏（彻底消除 Cache-Aside 吊销回填复活竞态）**：
     - 维护有界 `DashMap<Uuid, CachedSession>`（上限 `max_sessions = 4096`，含 `user_id`、`username`、`expires_at`、`created_at`、`credential_generation`、`bootstrap_required`）与单调递增原子计数器 **`revocation_epoch: AtomicU64`**；
     - **读路径（防 Stale Refill 复活）**：`authenticate(token)` 经 `jsonwebtoken::decode`（固定 `Algorithm::HS256`、`leeway = 0`、强制 `iss`/`aud`/`exp`/`nbf`/`sub`）验证签名后，先查 `session_cache`；未命中时**先执行 `let epoch_before_db = self.revocation_epoch.load(Ordering::Acquire);`**，再回源 SQLite `auth_session` 校验；**仅当 `self.revocation_epoch.load(Ordering::Acquire) == epoch_before_db` 时才允许写入 `session_cache`**（若查库期间发生并发吊销，`epoch` 已递增，直接丢弃回填，彻底杜绝已吊销会话复活！）；
     - **强一致失效路径（零时间窗，顺序不可颠倒）**：在 `logout`、`change_password`、管理员禁用/删除用户、修改角色权限时，在 `session_gate` 内**先写库提交吊销会话 / 递增 `user.credential_generation`，随后严格按序执行四连击**：① **`self.revocation_epoch.fetch_add(1, Ordering::AcqRel)`**（先立围栏阻断一切在途读库协程回填）；② 从 `session_cache` 移除单条（`logout`）或按 `user_id` 全部驱逐（改密/禁用/权限变更）；③ 刷新 `ArcSwap<PolicySnapshot>`；④ 通过 `policy_events` watch 通道广播撤销信号，所有活跃 WebSocket 监听协程立即断开受影响会话！
     - **JWT 签名密钥独立治理**：JWT 签名密钥独立存放于 `/var/lib/ng-gateway/secrets/signing.key`（`0600`，`ng-gateway:ng-gateway`，与 `master.key` 共享 `0700` `secrets/` 目录并纳入 Support Bundle `PathGuard` 硬禁采，但生命周期与 DB KEK `master.key` 解耦——执行 `rotate-key` 轮换 DB KEK 绝不会意外踢掉活跃管理员会话）。

#### `MED-04`：北向 `opcua-server` 遗留 `panic!` 与 `Basic128Rsa15` 根治（严守无安全端点不强制只读边界）
- **现网位置**：[opcua-server/src/server.rs#L79-L108](../../../ng-gateway-northward/opcua-server/src/server.rs#L79-L108)、[third-party/async-opcua-server/src/authenticator.rs#L350-L408](../../../third-party/async-opcua-server/src/authenticator.rs#L350-L408)。
- **根治设计**：
  1. **尊重现场兼容红线**：当运维显式开启 `allow_no_security_endpoint = true` 时，**保持完整读写能力，不强制只读**；同时在启动日志发出高危 `warn!` 并在 Web UI 对应 App 卡片上展示“已开启明文匿名端点”风险徽章。
  2. **根除 `authenticator.rs` 崩溃与弱策略**：回归上游 `async-opcua >= 0.20.1`（并审计确认）：
     - 消灭 `user_pass_security_policy_id` 与 `issued_token_security_policy` 中两处 `panic!("Invalid security policy for username and password")`，改为返回 `Option<&'static str>` / `Err(StatusCode::BadSecurityPolicyRejected)`；
     - 将 X.509 `UserTokenPolicy.security_policy_uri` 硬编码的废弃 `SecurityPolicy::Basic128Rsa15` 替换为 `SecurityPolicy::Basic256Sha256`（与端点默认强策略一致）。
  3. **增量安全选项**：在 `opcua-server` 配置中补充可选 `users`（用户名 + Argon2id 哈希）与客户端 X.509 信任列表，高安全现场可关闭匿名并启用 `Basic256Sha256 SignAndEncrypt + UserName/X509`。

#### `MED-05`：核心认证密钥与明文口令全链路 `Zeroizing` 内存清零
- **现网位置**：[auth/bootstrap.rs#L24-L128](../../../ng-gateway-core/src/auth/bootstrap.rs#L24-L128)、[auth/mod.rs#L202-L855](../../../ng-gateway-core/src/auth/mod.rs#L202-L855)。
- **根治设计**：
  - 全仓强制建立**敏感内存类型红线**：
    - `SigningMaterial.key`: `Zeroizing<[u8; 32]>`（不再使用普通 `Vec<u8>`）；
    - `BootstrapCredential.password`: `Zeroizing<String>`（`Deserialize` 后序列化为 `Zeroizing<Vec<u8>>` 落盘，随后立即擦除）；
    - `LoginAttempt.password`、`ChangePasswordRequest.{old_password, new_password}`、`CreateUserRequest.password`: 全部使用 `Zeroizing<String>` 包装类型 `PlainSecret`，`Debug` 输出 `[REDACTED]`；
    - AES-256-GCM 主密钥 KEK、解密后的南北向凭证明文：一律持有于 `Zeroizing<[u8; 32]>` / `Zeroizing<String>`，作用域结束或提前返回错误时自动经编译器防优化屏障（`core::ptr::write_volatile`）清零。

#### `MED-06`：macOS `networksetup` 参数注入与 CLI 日志脱敏
- **现网位置**：[interface_commands.rs#L181-L219](../../../ng-gateway-core/src/network/platform/interface_commands.rs#L181-L219)、[command_batch.rs#L73-L90](../../../ng-gateway-core/src/network/platform/command_batch.rs#L73-L90)。
- **根治设计**：
  1. 对 `search_domains` 强制 RFC 1035/1123 域名白名单校验（仅允许 `[a-zA-Z0-9.-]`，禁止以 `-` 或 `.` 开头、禁止 `..`、总长 `<= 253`、每标签 `1..=63`）；
  2. 对 `ssid` 在调用 `networksetup -removepreferredwirelessnetwork` 前拒绝 ASCII 控制字符与前导 `-`（防止被 `networksetup` 误解析为命令行标志）；
  3. 升级 `CommandLine` 参数抽象为 `pub enum CommandArg<'a> { Plain(&'a str), Redacted(&'a str) }`，`Display`/`Debug` 对 `Redacted` 恒定输出 `"[REDACTED]"`，同时全仓所有外部命令严禁经过 `sh -c` / `bash -c`。

#### `MED-EX`：PATCH 反序列化缺陷修复 + 路径遍历 / ZIP-XML 炸弹 / 整数溢出防线固化
1. **`UpdateRole` / `UpdateDriver` / `UpdateApp` PATCH 三态反序列化根治**：
   - **现网缺陷**：[role.rs#L49-L56](../../../ng-gateway-domain/src/domain/role.rs#L49-L56)、[driver.rs#L69-L84](../../../ng-gateway-domain/src/domain/driver.rs#L69-L84)、[app.rs#L139-L157](../../../ng-gateway-domain/src/domain/app.rs#L139-L157) 使用裸 `Option<Option<T>>` 且缺失 `#[serde(default)]` 与 `double_option`，导致 `{"description": null}` 被静默反序列化为 `None`（误判为“不修改”）而省略字段直接报 400 错误；
   - **根治**：全仓废除所有裸 `Option<Option<T>>` 与私有 `nullable_patch`，统一使用 [ng-gateway-models/src/change.rs](../../../ng-gateway-models/src/change.rs#L8-L59) 中的 `Patch<T>`（`Keep | Set(T)`）与 `NullablePatch<T>`（`Keep | Set(T) | Clear`）并统一标配 `#[serde(default)]` 与 `utoipa::ToSchema`（且在 Web 层直接透传给 Domain/Service，禁止降级转换）：
     ```rust
     #[derive(Clone, Debug, PartialEq, Deserialize, Validate, utoipa::ToSchema)]
     #[serde(rename_all = "camelCase", deny_unknown_fields)]
     pub struct UpdateAppRequest {
         #[garde(length(min = 1, max = 64))]
         #[serde(default)]
         pub name: Patch<String>,
         #[garde(custom(validate_nullable_description))]
         #[serde(default)]
         pub description: NullablePatch<String>,
         #[garde(skip)]
         #[serde(default)]
         pub config: Patch<serde_json::Value>,
         #[garde(skip)]
         #[serde(default)]
         pub retry_policy: Patch<RetryPolicy>,
         #[garde(skip)]
         #[serde(default)]
         pub queue_policy: Patch<QueuePolicy>,
     }
     ```
2. **路径遍历与 ZipSlip 统一防线**：
   - 所有文件读取（日志下载、静态 UI、证书加载、主密钥加载、`.ngpkg` 解包）统一使用 `cap-std::fs::Dir` 能力句柄（`open_dir_nofollow` / `FollowSymlinks::No`）或严格逐组件检查 `Path::components()` 仅允许 `Component::Normal`，严禁跟随符号链接（`symlink_metadata().is_file()`），禁止 `..` / 绝对路径 / Windows 盘符 / 空字节。
3. **ZIP / XLSX / XML 炸弹防线保留（瘦身不减安全）**：
   - 废止 `ByteBudget` 后，**坚决保留** [ng-gateway-sdk/src/ui_schema/workbook/mod.rs#L50-L120](../../../ng-gateway-sdk/src/ui_schema/workbook/mod.rs#L50-L120) 与 IEC 61850 SCL 解析中的安全硬边界：`max_file_bytes = 16 MiB`、`max_entries = 512`、`max_expanded_bytes = 128 MiB`、`max_compression_ratio = 256`、`max_xml_depth = 64`、`max_xml_nodes = 8_000_000`、`max_xml_token_bytes = 1 MiB`、`quick-xml` 禁用外部实体扩展（免疫 XXE / Billion Laughs）；
   - `.ngpkg`（`tar.zst`）与 `.xlsx` 解包均强制实施解压上限硬控、拒绝软链/越界路径，并以 `Read::take(limit + 1)` 流式受限读取。
4. **整数溢出与安全切片规范**：
   - 协议解析（Modbus/S7/MC/IEC104/IEC61850/DLT645/CJT188）、分页计算、文件大小累计一律使用 `checked_add` / `checked_mul` / `saturating_sub` 与 `slice.get(range)` 替代裸 `+`/`*`/`buf[a..b]`，配合 Workspace Clippy `indexing_slicing = "warn"` 静态检查。

---

### 1.5 Low 级缺陷逐项根治设计（`LOW-01` ~ `LOW-03`）

- **`LOW-01`（孤立死 RBAC 规则与注释漂移）**：
  - 删除 [driver/mod.rs#L177-L186](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L177-L186) 孤立的 `PUT /driver/change-status` 规则，修正全部处理器 Rustdoc 权限声明；
  - 借助 Axum + `utoipa_axum::OpenApiRouter` 建立**强制集成测试对账门禁**：
    ```rust
    /// Every registered route in `OpenApiRouter` MUST belong to either:
    /// (a) the explicit `PUBLIC_ROUTES` allowlist (`/health/*`, `/metrics`, `/api/v1/auth/login`, `/api/v1/branding/public`), or
    /// (b) the RBAC route rule registry — exact 1:1 bijection, zero orphans, zero gaps.
    #[test]
    fn registered_routes_bijectively_match_rbac_and_public_allowlist() {
        let all_routes = collect_openapi_routes(); // HashSet<(Method, NormalizedPath)>
        let rbac_routes = collect_rbac_routes();
        let public_routes = public_route_allowlist();
        assert!(rbac_routes.is_disjoint(&public_routes), "route registered in both RBAC and public allowlist");
        let covered: HashSet<_> = rbac_routes.union(&public_routes).cloned().collect();
        assert_eq!(all_routes, covered, "route/RBAC drift detected");
    }
    ```
- **`LOW-02`（`host_emit` FFI 回调未包裹 `catch_unwind`）**：
  - [ng-gateway-common/src/log/driver.rs#L103-L134](../../../ng-gateway-common/src/log/driver.rs#L103-L134) 与 [log/plugin.rs#L104-L135](../../../ng-gateway-common/src/log/plugin.rs#L104-L135) 随内置驱动静态编译与外部插件 gRPC-UDS 化而整体退场删除（内置驱动直接使用宿主 `tracing`，外部插件走子进程 `stderr` JSON 行 / gRPC Log Stream）；
  - 对全仓仅存的任何 `extern "C"` 回调函数（如 `rdkafka` / `dnp3` 桥接），在 `panic = 'unwind'` 模式下强制用 `std::panic::catch_unwind(AssertUnwindSafe(...))` 包裹，绝不允许 unwind 跨越 C ABI 触发 UB。
- **`LOW-03`（生产 `unreachable!()` 与 Vendored `.unwrap()` 残留）**：
  - 根 `Cargo.toml` 的 `[workspace.lints.clippy]` 强制新增：
    ```toml
    [workspace.lints.clippy]
    undocumented_unsafe_blocks = "deny"
    unwrap_used = "deny"
    expect_used = "deny"
    panic = "deny"
    todo = "deny"
    unimplemented = "deny"
    ```
    （测试模块通过 `#[cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]` 隔离，首方生产代码零容忍）；
  - 通过穷尽枚举/类型状态重构消除首方 15 处 `unreachable!()`（例如 [ui_schema/mod.rs#L223](../../../ng-gateway-sdk/src/ui_schema/mod.rs#L223) 的 `FlattenEntity` 拆分 `SingleEntity` 枚举；原 `ng-gateway-runtime/allocation` 随配额废止整 crate 删除）；
  - 卸载 `third-party/{sea-orm,sqlx-sqlite,pulsar,async-opcua-*}` 回归上游最新稳定版，清除数以百计的 vendored `.unwrap()`；对按决策暂留的 `third-party/dnp3`，依靠 `CRIT-02` 的 `panic = 'unwind'` + 通道级 `catch_unwind` 隔离，防止单通道异常拖垮网关。

---

## 2. SQLite 敏感凭证 AES-256-GCM 字段级信封加密完整工程设计

### 2.1 全仓 7 处敏感凭证存储全景梳理（全仓唯一 SSOT，彻底废弃旧 `credentials` 表）

彻底解决现网“南向 OPC UA 走 0600 文件、北向 ThingsBoard/Kafka/Pulsar 与 DLT645 密码明文裸存 SQLite”的安全割裂，本设计将重构后 SQLite 21 核心表中的**全部 7 处密文存储**纳入同一套字段级信封加密引擎（旧 `credentials` 表已按文档 05 永久删除，不再存在）：

| # | SQLite 表 | 列名 | 敏感路径 / 字段（支持对象与数组业务键路径） | 来源模块与说明 |
| :-: | :--- | :--- | :--- | :--- |
| 1 | `channel` | `driver_config` (JSON) | `password`、`auth.password`、`auth.token`、`auth.privateKeyPem` 及外部插件 Schema/启发式命中键 | DL/T 645 写表密码、OPC UA Client 认证凭据、外部南向驱动敏感参数 |
| 2 | `device` | `driver_config` (JSON) | 任意驱动 Schema 标注 `sensitive: true` 或启发式命中的设备级凭据路径 | 分设备写密码 / 设备级访问密钥 |
| 3 | `point` | `driver_config` (JSON) | 任意驱动 Schema 标注 `sensitive: true` 或启发式命中的点位级凭据路径 | 扩展点位级认证/写保护密钥 |
| 4 | `app` | `config` (JSON) | `connection.password`、`connection.access_token`、`connection.provision_device_secret`、`connection.sasl.password`、`connection.tls.keyPassword`、`connection.auth.token`、**`users[username].password`**（JSON 数组按业务 `username` 绑定！） | ThingsBoard / Kafka / Pulsar / OPC UA Server 多用户密码 / 外部北向插件 |
| 5 | `app_ext` | `value_json` (`WHERE is_secret = 1`) | 整列 JSON 或其内部敏感键值 | ThingsBoard `provision_credentials` 等北向扩展持久密钥 |
| 6 | `certificate` | `private_key_enc` (TEXT) | 标量列 `/private_key_enc`（受 SQLite `CHECK (private_key_enc IS NULL OR private_key_enc LIKE '$enc:v1:%')` 强约束） | TLS / OPC UA / IEC 61850 MMS-TLS 托管私钥密文 |
| 7 | `config_snapshot` | `payload_zstd` (BLOB) | 解压后快照内的所有 `$enc:v1:aes256gcm:...` 密文字段（快照绝不落明文！） | `channel` / `app` 回滚快照；因 AAD 绑定稳定 `stable_uid`，回滚与克隆天然可解且 `rotate-key` 全量同步重加密 |

> **Schema 驱动 + 外部插件键名启发式双保险**：在 UI Schema `Field` 结构体上提供 `#[serde(default)] pub sensitive: bool`（并在前端渲染为密码输入框 + 支持留空/哨兵保原）。内置驱动与合规外部插件声明 `sensitive: true` 即自动纳管；针对可能漏标 `sensitive: true` 的第三方外部 gRPC-UDS 插件，引擎在写路径与 API 读路径叠加**大小写不敏感键名启发式安全网**（见第 2.5 节），彻底杜绝第三方插件漏标导致明文裸奔。

---

### 2.2 密钥层级架构、KEK 原子创建与 `installed_run.kek_fingerprint` 启动防呆

```mermaid
flowchart TB
    subgraph KEK["密钥加密密钥层 (KEK / Master Key, 唯一路径且与 SQLite 物理分离)"]
        F["FileKeyProvider (唯一默认路径)\n/var/lib/ng-gateway/secrets/master.key\n目录 0700 / 文件 0600 / ng-gateway:ng-gateway / O_NOFOLLOW / O_CREAT|O_EXCL"]
        E["Env / systemd Credential 覆盖\n$CREDENTIALS_DIRECTORY/master.key 或\nNG__SECURITY__MASTER_KEY_FILE"]
        T["Tpm2KeyProvider (预留扩展接口)\nTPM 2.0 Sealed Object / HSM"]
    end

    subgraph Guard["启动防呆校验 (先拿 InstallationLock 排他锁)"]
        FP["installed_run.kek_fingerprint\nHMAC-SHA256(active_kek, 'ng-gateway:kek-fingerprint:v1')\n容器漏挂 secrets/ 卷 -> 立即 exit 78 报清晰致命错!"]
    end

    subgraph Ring["内存密钥环 KeyRing (Zeroizing<[u8; 32]>)"]
        AK["active_key_id: 'k1'\nkey: Zeroizing<[u8; 32]>"]
        OK["retired keys: {'k0': Zeroizing<[u8; 32]>}\n(轮换窗口内保留解密)"]
    end

    subgraph FieldEnc["字段级 AES-256-GCM 加密 (aws-lc-rs >= 1.20.0)"]
        RNG["SystemRandom -> 96-bit 随机 Nonce\n(每字段每次写独立生成)"]
        AAD["强制 AAD = 'ng-gateway:v1|&lt;table&gt;|&lt;stable_uid&gt;|&lt;field_or_key_path&gt;'\n绑定稳定逻辑 uid (兼容快照回滚/克隆; 数组按业务键绑定!)"]
        CT["唯一 SQLite 密文格式:\n$enc:v1:aes256gcm:&lt;kid&gt;:&lt;b64_nonce_12B&gt;:&lt;b64_ct_and_tag&gt;"]
    end

    F --> Guard
    E --> Guard
    T -.-> Guard
    Guard --> Ring
    Ring --> FieldEnc
    RNG --> CT
    AAD --> CT
```

#### 1. `master.key` 唯一路径、原子防竞态与 `installed_run.kek_fingerprint` 启动防呆

- **唯一默认路径**：`/var/lib/ng-gateway/secrets/master.key`（属主 `ng-gateway:ng-gateway`，文件权限 `0600`，父目录 `0700`；彻底统一文档 05/08/12，废弃任何 `<root>/pki/secrets.key` 路径）。覆盖优先级：`$CREDENTIALS_DIRECTORY/master.key`（systemd `LoadCredentialEncrypted`） > `NG__SECURITY__MASTER_KEY_FILE` > `[security].master_key_file` > 默认路径。
- **JSON KeyRing 格式（支持多版本历史 Key 共存与零停机轮换）**：
  ```json
  {
    "version": 1,
    "active_key_id": "k20261231a",
    "keys": {
      "k20261231a": "<43-char base64url-nopad 32-byte raw AES-256 key>"
    }
  }
  ```
- **安全打开与 `O_CREAT | O_EXCL` 原子首启防并发竞态**：
  1. 严格在获取 `InstallationLock` 文件排他锁**之后**加载或创建 `master.key`；
  2. 父目录 `secrets/` 必须权限为 `0700`（`mode & 0o077 == 0`）、非符号链接、属主 UID == `geteuid()`；
  3. 已存在文件必须以 `O_NOFOLLOW` 打开，校验 `is_file()`、`nlink() == 1`、`mode & 0o077 == 0`、属主 UID == `geteuid()`、大小 `<= 64 KiB`；
  4. **首次全新初始化原子生成（严禁裸 `rename` 覆盖！）**：使用 `OpenOptions::new().write(true).create_new(true).mode(0o600)`（即内核 **`O_CREAT | O_EXCL`**）先抢占唯一创建锁，若因并发竞争返回 `EEXIST` 则立刻报错终止而非静默覆盖已有密钥；写入 `SystemRandom` 生成的 32 字节密钥 JSON 后 `sync_all()` 并对父目录 `fsync`。
- **`installed_run.kek_fingerprint` 启动防呆状态机（杜绝容器/K8s 漏挂 `secrets/` 卷惨案！）**：
  - 在文档 05 的 `installed_run` 表中落地两列：`kek_key_id TEXT NOT NULL` 与 `kek_fingerprint TEXT NOT NULL CHECK (length(kek_fingerprint) = 64)`，值为 **`HMAC-SHA256(key = active_kek, msg = b"ng-gateway:kek-fingerprint:v1")`** 的 64 位小写 hex（绝不对 KEK 做裸哈希）。
  - **启动校验规则（Fail-Fast）**：
    - 若 `installed_run` 已有历史记录（非全新空库），而 `master.key` 不存在 → **绝对禁止自动生成新密钥！** 立即以退出码 **`78` (`EX_CONFIG`)** 终止并打印明确排障指引：`FATAL: database is bound to KEK (key_id=..., fingerprint=...) but /var/lib/ng-gateway/secrets/master.key is missing. Verify your container/PVC volume mount for secrets/ and restore the original master.key.`；
    - 若 `master.key` 存在，但 KeyRing 中**没有任何 Key** 能匹配 `installed_run.kek_fingerprint` → 同样以 `exit 78` 硬拒启动（防止运维误挂了另一台网关的 `master.key` 静默写坏配置）；
    - 仅当全新初始化（`installed_run` 为空且全库 0 条密文）且 `master.key` 不存在时，才经 `O_CREAT | O_EXCL` 自动创建 KEK 并在同事务写入 `installed_run.{kek_key_id, kek_fingerprint}`。
- **离线诊断包绝对隔离红线**：Support Bundle（`POST /api/v1/system/support-bundle`）经 `PathGuard` 硬拒绝采集 `secrets/master.key`、`secrets/signing.key` 及任意密文串（见文档 12）。

---

### 2.3 唯一密文格式、稳定 `uid` AAD 绑定与核心 Rust 实现

- **全仓唯一密文线缆格式（6 段纯 String，与文档 05 SQLite `CHECK` 及文档 12 正则 `R07` 100% 一致）**：
  ```text
  $enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>
  ```
  - 魔术前缀 `$enc:v1:aes256gcm:` 天然满足 SQLite `CHECK (private_key_enc IS NULL OR private_key_enc LIKE '$enc:v1:%')`，且彻底消灭旧 3 段 `v1:<kid>:...` 与真实 SaaS Token（如 `v1:live:9f8a...`）碰撞误判的隐患；
  - `<kid>`：`^[a-zA-Z0-9_-]{1,24}$`；
  - `<b64_nonce_12B>`：12 字节随机 Nonce 的 `base64url_nopad`（固定 16 字符）；
  - `<b64_ct_and_tag>`：`ciphertext || tag_16B` 的 `base64url_nopad`。
- **强制 AAD 绑定稳定逻辑 `uid`（彻底解决快照回滚/克隆 `row_id` 变更解密失败！）**：
  - 唯一格式：**`ng-gateway:v1|<table>|<stable_uid>|<field_or_key_path>`**
    - `stable_uid`：各核心实体（`channel`、`device`、`point`、`app`、`app_ext`、`certificate`）在创建时内存预生成的不可变逻辑标识（如 UUIDv7 `uid` 列；对 `app_ext` 可采用 `<app_uid>:<ext_key>`）。
    - **四大工程红利**：
      1. **快照回滚 / 克隆零解密失败**：即使删除通道或设备后从 `config_snapshot` 恢复重建导致自增 `id` 变化，只要恢复或继承其 `stable_uid`，密文 AAD 仍 100% 合法可解（若克隆为全新独立实体分配新 `stable_uid`，克隆事务调用 `cipher.rebind_aad(old_ctx, new_ctx)` 一步完成新 Nonce 重绑）；
      2. **消除新建记录 `row_id` 鸡生蛋二步写**：因 `stable_uid` 在 `INSERT` 前即可于内存生成，单步加密即可直接 `INSERT`，不再需要“先插空占位行再 `UPDATE`”；
      3. **JSON 数组元素按业务稳定键绑定，严禁绑数组下标！**：例如 `opcua-server.users[]` 中用户 `scada_op` 的密码，`<field_or_key_path>` 固定绑定为 **`users[username=scada_op].password`**（绝不用 `users[0].password`！删掉数组第 0 个用户后，其余用户的密文 100% 保持可解，且仍严格防跨用户替换！）；
      4. **标量列与嵌套对象路径清晰统一**：`certificate.private_key_enc` 绑定 `ng-gateway:v1|certificate|<cert_uid>|private_key_enc`；`app.config` 中 `connection.access_token` 绑定 `ng-gateway:v1|app|<app_uid>|connection.access_token`。

```rust
use std::{
    collections::BTreeMap,
    fmt::{Debug, Formatter, Result as FmtResult},
    path::Path,
};

use aws_lc_rs::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN},
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

/// Sentinel string returned to Web UI for non-empty encrypted credentials.
pub const REDACTED_SECRET_SENTINEL: &str = "********";

/// Canonical 3-part envelope prefix shared across storage CHECK constraints and redactors.
pub const ENVELOPE_PREFIX: &str = "$enc:v1:aes256gcm:";
const ENVELOPE_MAGIC: &str = "$enc";
const ENVELOPE_VERSION: &str = "v1";
const ENVELOPE_ALG: &str = "aes256gcm";
const KEK_FINGERPRINT_DOMAIN: &[u8] = b"ng-gateway:kek-fingerprint:v1";

/// Cryptographic AAD context bound to stable logical `uid` (survives snapshot rollback/rebuild).
#[derive(Debug, Clone, Copy)]
pub struct SecretContext<'a> {
    pub table: &'a str,
    pub stable_uid: &'a str,
    pub field_or_key_path: &'a str,
}

impl SecretContext<'_> {
    fn to_aad_bytes(self) -> Vec<u8> {
        format!(
            "ng-gateway:v1|{}|{}|{}",
            self.table, self.stable_uid, self.field_or_key_path
        )
        .into_bytes()
    }
}

/// Strongly-typed plaintext secret that zeroizes heap memory on drop and never logs or serializes.
#[derive(Clone, PartialEq, Eq)]
pub struct PlainSecret(Zeroizing<String>);

impl PlainSecret {
    /// Wrap a plaintext string in a zeroizing guard.
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// Expose the raw secret slice strictly at cryptographic or protocol-handshake boundaries.
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    /// Return true when the secret string is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Debug for PlainSecret {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("PlainSecret([REDACTED])")
    }
}

/// Strongly-typed persisted ciphertext envelope:
/// `$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EncryptedSecret(String);

impl EncryptedSecret {
    /// Parse and validate the 6-part structural envelope without decrypting.
    pub fn parse(raw: String) -> Result<Self, SecretCryptoError> {
        let (kid, nonce_b64, ct_b64) = split_envelope(&raw)?;
        if !is_valid_key_id(kid) || nonce_b64.is_empty() || ct_b64.is_empty() {
            return Err(SecretCryptoError::MalformedEnvelope);
        }
        Ok(Self(raw))
    }

    /// Check whether a raw persisted string uses the canonical `$enc:v1:aes256gcm:` envelope format.
    pub fn looks_encrypted(raw: &str) -> bool {
        split_envelope(raw).is_ok_and(|(kid, nonce_b64, ct_b64)| {
            is_valid_key_id(kid) && !nonce_b64.is_empty() && !ct_b64.is_empty()
        })
    }

    /// Extract the `kid` tag embedded in the envelope.
    pub fn key_id(&self) -> &str {
        split_envelope(&self.0).map(|(kid, _, _)| kid).unwrap_or("")
    }

    /// Borrow the serialized envelope string for database persistence.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn split_envelope(raw: &str) -> Result<(&str, &str, &str), SecretCryptoError> {
    let mut parts = raw.split(':');
    let magic = parts.next().ok_or(SecretCryptoError::MalformedEnvelope)?;
    let ver = parts.next().ok_or(SecretCryptoError::MalformedEnvelope)?;
    let alg = parts.next().ok_or(SecretCryptoError::MalformedEnvelope)?;
    let kid = parts.next().ok_or(SecretCryptoError::MalformedEnvelope)?;
    let nonce_b64 = parts.next().ok_or(SecretCryptoError::MalformedEnvelope)?;
    let ct_b64 = parts.next().ok_or(SecretCryptoError::MalformedEnvelope)?;
    if parts.next().is_some()
        || magic != ENVELOPE_MAGIC
        || ver != ENVELOPE_VERSION
        || alg != ENVELOPE_ALG
    {
        return Err(SecretCryptoError::MalformedEnvelope);
    }
    Ok((kid, nonce_b64, ct_b64))
}

impl Debug for EncryptedSecret {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(
            f,
            "EncryptedSecret($enc:v1:aes256gcm:{}:[REDACTED])",
            self.key_id()
        )
    }
}

/// Errors returned by the field-level envelope encryption subsystem.
#[derive(Debug, Error)]
pub enum SecretCryptoError {
    #[error("master key file permission or ownership check failed: {0}")]
    UnsafeKeyFile(String),
    #[error("master key I/O or format error: {0}")]
    KeyStore(String),
    #[error("database KEK fingerprint mismatch or missing master.key (verify secrets/ volume mount)")]
    KekFingerprintMismatch,
    #[error("unknown encryption key_id: {0}")]
    UnknownKeyId(String),
    #[error("malformed ciphertext envelope")]
    MalformedEnvelope,
    #[error("CSPRNG failure while generating nonce or key")]
    RandomFailure,
    #[error("AES-256-GCM encryption failed")]
    EncryptFailed,
    #[error("AES-256-GCM decryption or AAD authentication failed")]
    DecryptFailed,
}

/// Pluggable KEK source abstraction (File default, Env/systemd credential, future TPM 2.0).
pub trait MasterKeyProvider: Send + Sync {
    /// Load all available keys and the active key ID into memory.
    fn load_keyring(&self) -> Result<KeyRing, SecretCryptoError>;
}

/// In-memory keyring holding active and retired 256-bit KEKs wrapped in `Zeroizing`.
pub struct KeyRing {
    active_key_id: String,
    keys: BTreeMap<String, Zeroizing<[u8; 32]>>,
}

impl KeyRing {
    /// Construct a validated keyring ensuring `active_key_id` exists.
    pub fn new(
        active_key_id: String,
        keys: BTreeMap<String, Zeroizing<[u8; 32]>>,
    ) -> Result<Self, SecretCryptoError> {
        if !is_valid_key_id(&active_key_id) || !keys.contains_key(&active_key_id) {
            return Err(SecretCryptoError::KeyStore(
                "active_key_id is invalid or missing from keyring".into(),
            ));
        }
        Ok(Self {
            active_key_id,
            keys,
        })
    }

    /// Return the currently active key identifier used for new encryptions.
    pub fn active_key_id(&self) -> &str {
        &self.active_key_id
    }

    /// Compute domain-separated 64-hex HMAC-SHA256 fingerprint for `installed_run.kek_fingerprint`.
    pub fn fingerprint_for(&self, key_id: &str) -> Result<String, SecretCryptoError> {
        let raw_key = self.key_bytes(key_id)?;
        let mac_key = hmac::Key::new(hmac::HMAC_SHA256, raw_key);
        let tag = hmac::sign(&mac_key, KEK_FINGERPRINT_DOMAIN);
        Ok(hex::encode(tag.as_ref()))
    }

    /// Verify that at least one key in the keyring matches the persisted `installed_run.kek_fingerprint`.
    pub fn verify_installed_fingerprint(&self, expected_hex: &str) -> Result<(), SecretCryptoError> {
        let matched = self.keys.keys().any(|kid| {
            self.fingerprint_for(kid)
                .is_ok_and(|fp| constant_time_eq(fp.as_bytes(), expected_hex.as_bytes()))
        });
        if matched {
            Ok(())
        } else {
            Err(SecretCryptoError::KekFingerprintMismatch)
        }
    }

    fn key_bytes(&self, key_id: &str) -> Result<&[u8; 32], SecretCryptoError> {
        self.keys
            .get(key_id)
            .map(|k| &**k)
            .ok_or_else(|| SecretCryptoError::UnknownKeyId(key_id.to_owned()))
    }
}

/// Stateless AES-256-GCM field envelope cipher backed by upstream `aws-lc-rs >= 1.20.0`.
pub struct SecretCipher {
    keyring: KeyRing,
    rng: SystemRandom,
}

impl SecretCipher {
    /// Build a cipher instance from a loaded `KeyRing`.
    pub fn new(keyring: KeyRing) -> Self {
        Self {
            keyring,
            rng: SystemRandom::new(),
        }
    }

    /// Encrypt `plaintext` with a fresh 96-bit CSPRNG nonce and stable-`uid` AAD.
    pub fn encrypt(
        &self,
        plaintext: &PlainSecret,
        ctx: SecretContext<'_>,
    ) -> Result<EncryptedSecret, SecretCryptoError> {
        let key_id = self.keyring.active_key_id();
        let raw_key = self.keyring.key_bytes(key_id)?;
        let unbound = UnboundKey::new(&AES_256_GCM, raw_key)
            .map_err(|_| SecretCryptoError::EncryptFailed)?;
        let key = LessSafeKey::new(unbound);

        let mut nonce_bytes = [0u8; NONCE_LEN];
        self.rng
            .fill(&mut nonce_bytes)
            .map_err(|_| SecretCryptoError::RandomFailure)?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let mut in_out = plaintext.expose().as_bytes().to_vec();
        let aad_bytes = ctx.to_aad_bytes();
        key.seal_in_place_append_tag(nonce, Aad::from(&aad_bytes), &mut in_out)
            .map_err(|_| SecretCryptoError::EncryptFailed)?;

        let nonce_b64 = URL_SAFE_NO_PAD.encode(nonce_bytes);
        let ct_and_tag_b64 = URL_SAFE_NO_PAD.encode(&in_out);
        Ok(EncryptedSecret(format!(
            "{ENVELOPE_PREFIX}{key_id}:{nonce_b64}:{ct_and_tag_b64}"
        )))
    }

    /// Decrypt and authenticate `envelope` verifying its bound `(table, stable_uid, path)` AAD.
    pub fn decrypt(
        &self,
        envelope: &EncryptedSecret,
        ctx: SecretContext<'_>,
    ) -> Result<PlainSecret, SecretCryptoError> {
        let (key_id, nonce_b64, ct_b64) = split_envelope(envelope.as_str())?;
        let raw_key = self.keyring.key_bytes(key_id)?;
        let unbound = UnboundKey::new(&AES_256_GCM, raw_key)
            .map_err(|_| SecretCryptoError::DecryptFailed)?;
        let key = LessSafeKey::new(unbound);

        let nonce_vec = URL_SAFE_NO_PAD
            .decode(nonce_b64)
            .map_err(|_| SecretCryptoError::MalformedEnvelope)?;
        let nonce_bytes: [u8; NONCE_LEN] = nonce_vec
            .try_into()
            .map_err(|_| SecretCryptoError::MalformedEnvelope)?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let mut ct_and_tag = URL_SAFE_NO_PAD
            .decode(ct_b64)
            .map_err(|_| SecretCryptoError::MalformedEnvelope)?;
        if ct_and_tag.len() < AES_256_GCM.tag_len() {
            return Err(SecretCryptoError::MalformedEnvelope);
        }

        let aad_bytes = ctx.to_aad_bytes();
        let opened = key
            .open_in_place(nonce, Aad::from(&aad_bytes), &mut ct_and_tag)
            .map_err(|_| SecretCryptoError::DecryptFailed)?;
        let plain_str = std::str::from_utf8(opened)
            .map_err(|_| SecretCryptoError::DecryptFailed)?
            .to_owned();
        ct_and_tag.zeroize();
        Ok(PlainSecret::new(plain_str))
    }

    /// Re-encrypt an existing envelope under the active key (used by `rotate-key`).
    pub fn reencrypt_if_needed(
        &self,
        envelope: &EncryptedSecret,
        ctx: SecretContext<'_>,
    ) -> Result<Option<EncryptedSecret>, SecretCryptoError> {
        if envelope.key_id() == self.keyring.active_key_id() {
            return Ok(None);
        }
        let plain = self.decrypt(envelope, ctx)?;
        let fresh = self.encrypt(&plain, ctx)?;
        Ok(Some(fresh))
    }

    /// Rebind an envelope to a new `SecretContext` (e.g., when cloning a channel/app to a new `stable_uid`).
    pub fn rebind_aad(
        &self,
        envelope: &EncryptedSecret,
        old_ctx: SecretContext<'_>,
        new_ctx: SecretContext<'_>,
    ) -> Result<EncryptedSecret, SecretCryptoError> {
        let plain = self.decrypt(envelope, old_ctx)?;
        self.encrypt(&plain, new_ctx)
    }
}

fn is_valid_key_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 24
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Strict `0600` master key file loader & `O_CREAT | O_EXCL` atomic first-boot initializer.
pub fn ensure_private_master_key_file(
    path: &Path,
    allow_first_boot_create: bool,
) -> Result<KeyRing, SecretCryptoError> {
    let _ = (path, allow_first_boot_create);
    // Implementation (executed ONLY while holding `InstallationLock`):
    // 1. Verify parent `secrets/` is `0700`, non-symlink, owned by `geteuid()`.
    // 2. If `path` exists: open with `O_NOFOLLOW`, verify `mode & 0o077 == 0`, `nlink == 1`, `uid == geteuid()`.
    // 3. If `path` is missing:
    //    - If `!allow_first_boot_create` (i.e. `installed_run` already exists): return `KekFingerprintMismatch` (exit 78)!
    //    - Otherwise atomically create via `O_CREAT | O_EXCL` (`mode 0o600`), write CSPRNG 32B KeyRing, `sync_all()`, and `fsync` parent dir.
    Err(SecretCryptoError::KeyStore(
        "implemented in ng-gateway-storage::crypto".into(),
    ))
}
```

---

### 2.4 密钥轮换 CLI（`ng-gateway-bin rotate-key`）与存量明文自动迁移

#### 1. 密钥轮换命令：`ng-gateway-bin rotate-key`（全量覆盖全部 7 处密文存储！）

```bash
# 标准轮换（停服维护窗口或通过排他锁执行；默认保留旧 key，加 --prune-old 经全库 0 残留校验后销毁旧 key）
ng-gateway-bin rotate-key --config /var/lib/ng-gateway/config/gateway.toml [--prune-old]
```

**原子两阶段轮换协议（抗断电崩溃，绝不遗漏快照/证书/扩展表！）**：
1. **获取数据库安装排他锁 `InstallationLock`**（确保无活跃 `ng-gateway-bin` 并发修改数据库；若进程正在运行则提示先 `systemctl stop ng-gateway` 后执行）；
2. **Phase 1（持久化新密钥但不删除旧密钥）**：用 `SystemRandom` 生成新 `new_key_id`（如 `k20270101_4f9a`）与 32B 随机密钥，**追加**进 `master.key` 并将 `active_key_id` 设为 `new_key_id`（仍保留全部旧密钥），经 `temp -> fsync -> atomic rename -> dir fsync` 落盘；
3. **Phase 2（单 SQLite 事务全量重加密全部 7 处存储）**：开启 `BEGIN IMMEDIATE`，按编译期穷举清单 `ALL_ENCRYPTED_TARGETS` 全量重加密：
   1. **`channel.driver_config`**（按驱动 Schema + 数组节点 + 启发式递归重加密，绑定 `channel.uid`）；
   2. **`device.driver_config`**（递归重加密，绑定 `device.uid`）；
   3. **`point.driver_config`**（递归重加密，绑定 `point.uid`）；
   4. **`app.config`**（递归重加密含 `users[username].password` 数组元素，绑定 `app.uid`）；
   5. **`app_ext.value_json`**（`WHERE is_secret = 1`，递归重加密，绑定 `<app_uid>:<ext_key>`）；
   6. **`certificate.private_key_enc`**（`WHERE private_key_enc IS NOT NULL`，重加密标量列，绑定 `certificate.uid`）；
   7. **`config_snapshot.payload_zstd`**（逐条 zstd 解压 → 遍历内部记录按原 `stable_uid` 重加密所有 `$enc:v1:aes256gcm:...` 密文 → 重算 `payload_sha256` → 重新 zstd 压缩写回，确保全部历史回滚快照 100% 继续可用！）；
   - 同步更新 `installed_run.kek_key_id = new_key_id` 与新 `kek_fingerprint`；全部成功后 `COMMIT`（任意一条记录失败即整事务 `ROLLBACK`，旧密钥仍在 `master.key` 中，系统 100% 可回退）；
4. **Phase 3（`--prune-old` 零残留引用强校验）**：`COMMIT` 确认且 `PRAGMA quick_check` 通过后，若用户指定 `--prune-old`，**强制执行全库 7 处残余扫描**，确认引用旧 `key_id` 的密文计数严格等于 **`0`**，才允许从 `master.key` 中擦除旧密钥并原子写回！

#### 2. 存量明文数据库自动加密迁移（零停机升级）

针对从旧版本升级上来的现网 SQLite 数据库，在 `sea-orm-migration` 完成后、业务子系统启动前执行幂等启动钩子 `seal_plaintext_credentials_on_startup(&db, &cipher, &schema_registry)`：
- 遍历上述 **7 处密文存储**（不含已删除的旧 `credentials` 表），依据驱动/插件 UI Schema（含数组节点）+ 外部插件启发式安全网定位全部敏感路径；
- 若字段值非空且 `!EncryptedSecret::looks_encrypted(val)`（即非 `$enc:v1:aes256gcm:` 密文），立即用对应 `ng-gateway:v1|<table>|<stable_uid>|<path>` AAD 加密并替换；
- 全部变更在同一 SQLite 写事务内原子提交，并在日志打印统计摘要（`sealed_fields_count = N`，**绝不打印任何字段明文**）；二次启动时全部字段均已含 `$enc:v1:aes256gcm:` 前缀，耗时 < 2ms 自动跳过。

---

### 2.5 嵌套 JSON 递归加解密（数组节点 + 外部插件启发式兜底 + `PUT` 缺失/`"********"` 保原）

废除旧架构中繁琐且易错的 `retained_driver_fields` 字段集合，建立全站统一、极简且防漏的四态交互语义与四条完整数据路径（Create / Update-Merge / Read-Runtime / Read-API）：

| 场景 | 客户端提交的值 | 服务端处理逻辑 | SQLite 落库结果 | GET 响应返回 |
| :--- | :--- | :--- | :--- | :--- |
| **创建（POST）** | 明文 `"my-token"` | 校验非 `"********"` -> 按 `stable_uid` 加密 | `$enc:v1:aes256gcm:k1:<nonce>:<ct>` | `"********"` |
| **创建（POST）** | `"********"` | **拒绝！返回 `422 Unprocessable Entity`**（防止前端误把哨兵当真实密码提交） | 不入库 | — |
| **更新（PUT/PATCH）** | **键缺失（省略该敏感字段）** | **保留库中原有密文不动**（自动从 `existing_doc` 回填，数组元素按业务键匹配！） | 原 `$enc:v1:aes256gcm:k1:...` | `"********"` |
| **更新（PUT/PATCH）** | `"********"`（哨兵值） | **保留库中原有密文不动**（自动继承，无需前端追踪 `retained_driver_fields`） | 原 `$enc:v1:aes256gcm:k1:...` | `"********"` |
| **更新（PUT/PATCH）** | 新明文 `"new-token"` | 生成新 Nonce 重新加密覆盖 | 新 `$enc:v1:aes256gcm:k1:...` | `"********"` |
| **更新（PUT/PATCH）** | 显式 `null` 或 `""` | 若字段可选 -> 清空为 `null`；若字段必填 -> 返回 `422` | `null` | `null` |

```rust
use std::collections::HashSet;

use serde_json::Value;
use zeroize::Zeroizing;

/// Schema-declared sensitive path specification supporting both object paths
/// (e.g. `connection.sasl.password`) and keyed array element paths
/// (e.g. `users[username].password` -> AAD binds `users[username=scada_op].password`, never index!).
#[derive(Debug, Clone)]
pub enum SensitiveSegment<'a> {
    Field(&'a str),
    /// Match every object inside an array field and bind AAD to its stable business key field.
    KeyedArray {
        array_field: &'a str,
        item_key_field: &'a str,
    },
}

/// Heuristic fallback matching sensitive JSON keys for external plugins that forget `sensitive: true`.
/// Case-insensitive suffix/substring matching handles camelCase (`saslPassword`, `provisionDeviceSecret`, `authToken`).
pub fn is_heuristically_sensitive_key(key: &str, explicit_non_sensitive: &HashSet<&str>) -> bool {
    if explicit_non_sensitive.contains(key) {
        return false;
    }
    let norm: String = key
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if matches!(
        norm.as_str(),
        "passwordminlength"
            | "passwordpolicy"
            | "maxtokens"
            | "maxtokenspersec"
            | "authmode"
            | "securitypolicy"
            | "tlsenabled"
    ) || norm.starts_with("tokenbucket")
    {
        return false;
    }
    const PATTERNS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "privatekey",
        "apikey",
        "accesskey",
        "clientsecret",
        "psk",
        "credential",
    ];
    PATTERNS.iter().any(|pat| norm.contains(pat))
}

/// Recursively merge and seal sensitive JSON fields across nested objects and keyed arrays.
///
/// Guarantees:
/// 1. Covers both schema-declared sensitive paths AND heuristic keys (for external plugins).
/// 2. Preserves existing ciphertext when a sensitive key is omitted OR set to `"********"` on update.
/// 3. Binds array elements by stable business key (e.g. `users[username=alice].password`), never array index.
pub fn merge_and_seal_sensitive_fields(
    cipher: &SecretCipher,
    table: &str,
    stable_uid: &str,
    array_key_hints: &std::collections::HashMap<&str, &str>, // e.g. { "users" => "username" }
    explicit_sensitive: &HashSet<&str>,
    explicit_non_sensitive: &HashSet<&str>,
    existing_doc: Option<&Value>,
    incoming_doc: &mut Value,
) -> Result<(), SecretCryptoError> {
    seal_node_recursive(
        cipher,
        table,
        stable_uid,
        "",
        array_key_hints,
        explicit_sensitive,
        explicit_non_sensitive,
        existing_doc,
        incoming_doc,
    )
}

#[allow(clippy::too_many_arguments)]
fn seal_node_recursive(
    cipher: &SecretCipher,
    table: &str,
    stable_uid: &str,
    prefix: &str,
    array_key_hints: &std::collections::HashMap<&str, &str>,
    explicit_sensitive: &HashSet<&str>,
    explicit_non_sensitive: &HashSet<&str>,
    existing: Option<&Value>,
    incoming: &mut Value,
) -> Result<(), SecretCryptoError> {
    match incoming {
        Value::Object(inc_map) => {
            let existing_map = existing.and_then(Value::as_object);

            // 1. Preserve omitted sensitive keys from `existing_doc` on PUT/PATCH updates.
            if let Some(ex_map) = existing_map {
                for (key, ex_val) in ex_map {
                    let field_path = join_path(prefix, key);
                    let is_sens = explicit_sensitive.contains(field_path.as_str())
                        || is_heuristically_sensitive_key(key, explicit_non_sensitive);
                    if is_sens
                        && !inc_map.contains_key(key)
                        && ex_val
                            .as_str()
                            .is_some_and(EncryptedSecret::looks_encrypted)
                    {
                        inc_map.insert(key.clone(), ex_val.clone());
                    }
                }
            }

            // 2. Process all incoming entries (leaf secrets, nested objects, and arrays).
            let keys: Vec<String> = inc_map.keys().cloned().collect();
            for key in keys {
                let field_path = join_path(prefix, &key);
                let ex_child = existing_map.and_then(|m| m.get(&key));
                let is_sens = explicit_sensitive.contains(field_path.as_str())
                    || is_heuristically_sensitive_key(&key, explicit_non_sensitive);

                let Some(slot) = inc_map.get_mut(&key) else {
                    continue;
                };
                if is_sens && !slot.is_object() && !slot.is_array() {
                    seal_leaf_value(cipher, table, stable_uid, &field_path, ex_child, slot)?;
                } else {
                    seal_node_recursive(
                        cipher,
                        table,
                        stable_uid,
                        &field_path,
                        array_key_hints,
                        explicit_sensitive,
                        explicit_non_sensitive,
                        ex_child,
                        slot,
                    )?;
                }
            }
            Ok(())
        }
        Value::Array(inc_items) => {
            let existing_items = existing.and_then(Value::as_array);
            let key_field = array_key_hints.get(prefix).copied().unwrap_or("id");
            for item in inc_items.iter_mut() {
                let biz_key = item
                    .as_object()
                    .and_then(|obj| obj.get(key_field))
                    .and_then(Value::as_str)
                    .ok_or(SecretCryptoError::MalformedEnvelope)?;
                let item_prefix = format!("{prefix}[{key_field}={biz_key}]");
                let matched_existing = existing_items.and_then(|arr| {
                    arr.iter().find(|cand| {
                        cand.as_object()
                            .and_then(|o| o.get(key_field))
                            .and_then(Value::as_str)
                            == Some(biz_key)
                    })
                });
                seal_node_recursive(
                    cipher,
                    table,
                    stable_uid,
                    &item_prefix,
                    array_key_hints,
                    explicit_sensitive,
                    explicit_non_sensitive,
                    matched_existing,
                    item,
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn seal_leaf_value(
    cipher: &SecretCipher,
    table: &str,
    stable_uid: &str,
    field_path: &str,
    existing_val: Option<&Value>,
    slot: &mut Value,
) -> Result<(), SecretCryptoError> {
    match slot {
        Value::Null => Ok(()),
        Value::String(text) if text.is_empty() => {
            *slot = Value::Null;
            Ok(())
        }
        Value::String(text) if text == REDACTED_SECRET_SENTINEL => {
            // Retain existing ciphertext on update; reject sentinel on create.
            match existing_val.and_then(Value::as_str) {
                Some(prev) if EncryptedSecret::looks_encrypted(prev) => {
                    *slot = Value::String(prev.to_owned());
                    Ok(())
                }
                _ => Err(SecretCryptoError::MalformedEnvelope),
            }
        }
        Value::String(text) if EncryptedSecret::looks_encrypted(text) => {
            // Already sealed (e.g. copied back from omitted-key preservation); keep intact.
            Ok(())
        }
        Value::String(text) => {
            let plain = PlainSecret::new(std::mem::take(text));
            let ctx = SecretContext {
                table,
                stable_uid,
                field_or_key_path: field_path,
            };
            let sealed = cipher.encrypt(&plain, ctx)?;
            *slot = Value::String(sealed.as_str().to_owned());
            Ok(())
        }
        _ => Err(SecretCryptoError::MalformedEnvelope),
    }
}

/// Runtime read path: recursively decrypt all `$enc:v1:aes256gcm:...` strings across objects and
/// keyed arrays into a `Zeroizing<Vec<u8>>` buffer before hydrating typed driver/plugin configs.
/// External plugins receiving decrypted config JSON over UDS MUST NOT log raw config to stderr,
/// and the host pipes plugin stderr through `StreamingLineRedactor`.
pub fn unseal_sensitive_fields_for_runtime(
    cipher: &SecretCipher,
    table: &str,
    stable_uid: &str,
    array_key_hints: &std::collections::HashMap<&str, &str>,
    stored_doc: &Value,
) -> Result<Zeroizing<Vec<u8>>, SecretCryptoError> {
    let mut cloned = stored_doc.clone();
    unseal_node_recursive(cipher, table, stable_uid, "", array_key_hints, &mut cloned)?;
    let bytes = serde_json::to_vec(&cloned).map_err(|_| SecretCryptoError::DecryptFailed)?;
    Ok(Zeroizing::new(bytes))
}

fn unseal_node_recursive(
    cipher: &SecretCipher,
    table: &str,
    stable_uid: &str,
    prefix: &str,
    array_key_hints: &std::collections::HashMap<&str, &str>,
    node: &mut Value,
) -> Result<(), SecretCryptoError> {
    match node {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let path = join_path(prefix, k);
                if let Value::String(s) = v {
                    if EncryptedSecret::looks_encrypted(s) {
                        let env = EncryptedSecret::parse(s.clone())?;
                        let ctx = SecretContext {
                            table,
                            stable_uid,
                            field_or_key_path: &path,
                        };
                        let plain = cipher.decrypt(&env, ctx)?;
                        *s = plain.expose().to_owned();
                        continue;
                    }
                }
                unseal_node_recursive(cipher, table, stable_uid, &path, array_key_hints, v)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            let key_field = array_key_hints.get(prefix).copied().unwrap_or("id");
            for item in items.iter_mut() {
                if let Some(biz_key) = item
                    .as_object()
                    .and_then(|o| o.get(key_field))
                    .and_then(Value::as_str)
                {
                    let item_prefix = format!("{prefix}[{key_field}={biz_key}]");
                    unseal_node_recursive(
                        cipher,
                        table,
                        stable_uid,
                        &item_prefix,
                        array_key_hints,
                        item,
                    )?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// API read path: double-shield redaction across nested objects & arrays.
/// Redacts both schema/heuristic sensitive fields AND any string starting with `$enc:v1:aes256gcm:`.
pub fn redact_sensitive_fields_for_api(
    explicit_sensitive: &HashSet<&str>,
    explicit_non_sensitive: &HashSet<&str>,
    doc: &mut Value,
) {
    redact_node_recursive("", explicit_sensitive, explicit_non_sensitive, doc);
}

fn redact_node_recursive(
    prefix: &str,
    explicit_sensitive: &HashSet<&str>,
    explicit_non_sensitive: &HashSet<&str>,
    node: &mut Value,
) {
    match node {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let path = join_path(prefix, k);
                let is_sens = explicit_sensitive.contains(path.as_str())
                    || is_heuristically_sensitive_key(k, explicit_non_sensitive);
                match v {
                    Value::String(s)
                        if !s.is_empty() && (is_sens || EncryptedSecret::looks_encrypted(s)) =>
                    {
                        *s = REDACTED_SECRET_SENTINEL.to_owned();
                    }
                    _ => redact_node_recursive(&path, explicit_sensitive, explicit_non_sensitive, v),
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_node_recursive(prefix, explicit_sensitive, explicit_non_sensitive, item);
            }
        }
        _ => {}
    }
}

fn join_path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}
```

---

## 3. Argon2id 密码哈希平滑升级完整设计

### 3.1 硬件档位自适应参数与 OOM 并发防护

现网 [ng-gateway-core/src/auth/mod.rs#L389-L455](../../../ng-gateway-core/src/auth/mod.rs#L389-L455) 使用 `bcrypt`（存在 72 字节静默截断且抗 GPU 暴力破解弱）。重构引入纯 Rust 官方 **`argon2 0.6.0`**（Cargo 依赖配置 `argon2 = { version = "0.6.0", default-features = false, features = ["password-hash", "getrandom"] }`，**无 `std` feature**），遵循 OWASP 2025/2026 指南按 `[limits].profile` 自动选择内存困难参数，并用按档位夹紧的独立 `Semaphore` 与舱壁隔离严格封顶内存峰值与登录排队延迟：

| 硬件运行档位 (`[limits].profile`) | 典型设备规格 | Argon2id 参数 (`m_cost`, `t_cost`, `p_cost`) | 并发信号量硬上限 | 最大哈希内存峰值 | 预期单次耗时 (ARM64) |
| :--- | :--- | :--- | :---: | :---: | :---: |
| **`constrained`** | 512MB–1GB RAM / 2核 A53 | **`m = 12 MiB (12288 KiB), t = 3, p = 1`** | **硬夹紧 `Semaphore(2)`** | **`24 MiB`** | ~150–260 ms |
| **`standard`** *(默认)* | 2–4GB RAM / 4–8核 RK3588 | **`m = 19 MiB (19456 KiB), t = 2, p = 1`** | **`Semaphore(4)`** | `76 MiB` | ~80–140 ms |
| **`high`** | 8GB+ RAM / 8核+ 边缘服务器 | **`m = 19 MiB (19456 KiB), t = 2, p = 1`** | **`Semaphore(4)`** | `76 MiB` | ~40–80 ms |

- **低配防 OOM 与防打满全局连接池（2s 快速失败 + 舱壁隔离）**：
  1. `HardwareProfile::Constrained` 代码层硬夹紧至 `Semaphore(2)`（最大 `24 MiB`），避免与主网关 RSS + 外部插件叠加触发 512MB 机型的 75%（`240 MiB`）软熔断；
  2. 所有 `hash` 与 `verify` 必须在 **`2s` 快速失败超时**内获取 `crypto_semaphore` 许可（超时立即返回 `429 Too Many Requests` + `Retry-After: 2`，绝不长时间挂起占用 HTTP 连接！），随后卸载至 `tokio::task::spawn_blocking`；
  3. `/api/v1/auth/login` 挂载独立 `ConcurrencyLimitLayer`（`constrained = 4`、`standard/high = 8`），与管理面业务连接池物理隔离，杜绝单 IP 并发错密登录占满全局 `ConcurrencyLimitLayer(16)` 造成控制面 DoS。

### 3.2 密码最小长度与复杂度规则（严格锁定 15 位！）

- **默认最小密码长度严格保持 15 个 Unicode 字符**（对齐现网 [auth/mod.rs#L431](../../../ng-gateway-core/src/auth/mod.rs#L431) 安全基线），同时解除 bcrypt 的 72 字节截断限制，放宽上限至 128 字符（鼓励长口令短语）：
  ```rust
  /// Minimum password length locked by security policy.
  pub const MIN_PASSWORD_CHARS: usize = 15;
  /// Upper bound preventing abusive megabyte password payloads before hashing.
  pub const MAX_PASSWORD_CHARS: usize = 128;

  /// Garde custom validator enforced on user creation, password change, and password reset.
  pub fn validate_new_password(password: &PlainSecret, _ctx: &()) -> garde::Result {
      let raw = password.expose();
      let char_len = raw.chars().count();
      if !(MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&char_len) {
          return Err(garde::Error::new(format!(
              "password length must be between {MIN_PASSWORD_CHARS} and {MAX_PASSWORD_CHARS} characters"
          )));
      }
      if raw.bytes().any(|b| b == 0) {
          return Err(garde::Error::new("password must not contain NUL bytes"));
      }
      let lower = raw.to_ascii_lowercase();
      if matches!(
          lower.as_str(),
          "system_admin" | "passwordpassword" | "adminadminadmin" | "123456789012345"
      ) {
          return Err(garde::Error::new("password is in the disallowed weak list"));
      }
      Ok(())
  }
  ```
- **Bootstrap 初始化同步升级**：[auth/bootstrap.rs](../../../ng-gateway-core/src/auth/bootstrap.rs#L104-L135) 首次生成的随机管理员密码（32 字节 Base64URL = 43 字符）直接使用 Argon2id 哈希写入，并将启动阶段防用户枚举的 `dummy_hash` 切换为当前档位的 Argon2id PHC 字符串（消除用户名存在与否的响应时间侧信道）。

### 3.3 存量 `$2b$` 惰性重哈希（Lazy Rehash）无感升级流程与代码实现

```mermaid
sequenceDiagram
    participant C as 运维浏览器
    participant Auth as AuthenticationService
    participant Sem as Semaphore(4) + spawn_blocking
    participant DB as SQLite WAL

    C->>Auth: POST /api/v1/auth/login (username, PlainSecret)
    Auth->>DB: 查询 user (id, password_hash, credential_generation)
    Note over Auth: 若用户不存在则取 dummy_argon2_hash 恒定时间校验
    Auth->>Sem: verify_password(plain, stored_hash)
    alt stored_hash 以 "$argon2id$" 开头
        Sem-->>Auth: Argon2::verify_password -> Ok / Err (标记是否需参数升级)
    else stored_hash 以 "$2b$" / "$2a$" / "$2y$" 开头 (存量 bcrypt)
        Sem-->>Auth: bcrypt::verify (强制 cost <= 15) -> Ok (needs_rehash = true)
    end

    alt 校验失败
        Auth-->>C: 401 Unauthorized (统一模糊错误，防枚举)
    else 校验成功
        opt needs_rehash == true
            Auth->>Sem: hash_password(plain) -> new_argon2id_hash
        end
        Auth->>DB: 单事务 BEGIN IMMEDIATE
        opt needs_rehash == true
            DB->>DB: UPDATE user SET password_hash = new_hash WHERE id = uid AND password_hash = old_hash (CAS防竞态!)
        end
        DB->>DB: INSERT INTO auth_session (...)
        Auth->>DB: COMMIT
        Auth-->>C: 200 OK (JWT Access Token)
    end
```

```rust
use std::{str::FromStr, sync::Arc, time::Duration};

// Cargo.toml: argon2 = { version = "0.6.0", default-features = false, features = ["password-hash", "getrandom"] }
use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier},
    Algorithm, Argon2, Params, Version,
};
use thiserror::Error;
use tokio::sync::Semaphore;

/// Hardware profile governing Argon2id memory/iteration tuning and concurrency caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareProfile {
    /// 512MB - 1GB RAM edge gateways: m = 12 MiB, t = 3, p = 1, max 2 concurrent (<= 24 MiB).
    Constrained,
    /// 2GB - 4GB RAM standard gateways: m = 19 MiB, t = 2, p = 1, max 4 concurrent (<= 76 MiB).
    Standard,
    /// 8GB+ RAM edge servers: m = 19 MiB, t = 2, p = 1, max 4 concurrent (<= 76 MiB).
    High,
}

/// Verification result indicating whether the stored hash must be transparently upgraded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub valid: bool,
    pub needs_rehash: bool,
}

#[derive(Debug, Error)]
pub enum PasswordCryptoError {
    #[error("password hashing concurrency budget exhausted")]
    Busy,
    #[error("stored password hash format is invalid or exceeds work budget")]
    InvalidHash,
    #[error("password hashing internal error")]
    Internal,
}

/// Bounded, hardware-adaptive Argon2id password hasher (`argon2 0.6.0`) with transparent legacy bcrypt verification.
pub struct PasswordHasherService {
    params: Params,
    semaphore: Arc<Semaphore>,
    acquire_timeout: Duration,
}

impl PasswordHasherService {
    /// Create a password service tuned to `profile`.
    /// Clamps concurrency to `2` on `Constrained` (max 24 MiB) and `4` on `Standard`/`High`,
    /// with a fast-fail queue timeout (default 2s) to protect HTTP pools from login-queue DoS.
    pub fn new(
        profile: HardwareProfile,
        max_concurrency: usize,
        acquire_timeout: Duration,
    ) -> Result<Self, PasswordCryptoError> {
        let (m_cost_kib, t_cost, p_cost, hard_cap) = match profile {
            HardwareProfile::Constrained => (12 * 1024, 3, 1, 2), // 12 MiB, t=3, p=1, Semaphore(2)
            HardwareProfile::Standard | HardwareProfile::High => (19 * 1024, 2, 1, 4), // 19 MiB, t=2, p=1, Semaphore(4)
        };
        let params = Params::new(m_cost_kib, t_cost, p_cost, Some(32))
            .map_err(|_| PasswordCryptoError::Internal)?;
        let permits = max_concurrency.clamp(1, hard_cap);
        let fast_fail_timeout = acquire_timeout.min(Duration::from_secs(2));
        Ok(Self {
            params,
            semaphore: Arc::new(Semaphore::new(permits)),
            acquire_timeout: fast_fail_timeout,
        })
    }

    /// Hash a newly created or changed password using `argon2 0.6.0` single-argument auto-salted API.
    pub async fn hash(&self, password: PlainSecret) -> Result<String, PasswordCryptoError> {
        let permit = tokio::time::timeout(
            self.acquire_timeout,
            Arc::clone(&self.semaphore).acquire_owned(),
        )
        .await
        .map_err(|_| PasswordCryptoError::Busy)?
        .map_err(|_| PasswordCryptoError::Internal)?;

        let params = self.params.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
            // argon2 0.6.0 (`password-hash` feature) takes a single `&[u8]` argument and generates a CSPRNG salt via `getrandom`.
            argon2
                .hash_password(password.expose().as_bytes())
                .map(|h| h.to_string())
                .map_err(|_| PasswordCryptoError::Internal)
        })
        .await
        .map_err(|_| PasswordCryptoError::Internal)?
    }

    /// Verify a password against either an `$argon2id$` or legacy `$2b$`/`$2a$`/`$2y$` hash.
    pub async fn verify(
        &self,
        password: PlainSecret,
        stored_hash: String,
    ) -> Result<VerifyOutcome, PasswordCryptoError> {
        let permit = tokio::time::timeout(
            self.acquire_timeout,
            Arc::clone(&self.semaphore).acquire_owned(),
        )
        .await
        .map_err(|_| PasswordCryptoError::Busy)?
        .map_err(|_| PasswordCryptoError::Internal)?;

        let target_params = self.params.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if stored_hash.starts_with("$argon2id$") {
                let parsed = PasswordHash::new(&stored_hash)
                    .map_err(|_| PasswordCryptoError::InvalidHash)?;
                // Reject abusive stored parameters exceeding our memory/time safety ceiling.
                let actual = Params::try_from(&parsed)
                    .map_err(|_| PasswordCryptoError::InvalidHash)?;
                if actual.m_cost() > 64 * 1024 || actual.t_cost() > 10 || actual.p_cost() > 4 {
                    return Err(PasswordCryptoError::InvalidHash);
                }
                let valid = Argon2::default()
                    .verify_password(password.expose().as_bytes(), &parsed)
                    .is_ok();
                let needs_rehash = valid && actual != target_params;
                Ok(VerifyOutcome {
                    valid,
                    needs_rehash,
                })
            } else if stored_hash.starts_with("$2b$")
                || stored_hash.starts_with("$2a$")
                || stored_hash.starts_with("$2y$")
            {
                let parts = bcrypt::HashParts::from_str(&stored_hash)
                    .map_err(|_| PasswordCryptoError::InvalidHash)?;
                if parts.get_cost() > 15 {
                    return Err(PasswordCryptoError::InvalidHash);
                }
                // bcrypt truncates at 72 bytes; legacy accounts cannot exceed 72 bytes.
                if password.expose().len() > 72 {
                    return Ok(VerifyOutcome {
                        valid: false,
                        needs_rehash: false,
                    });
                }
                let valid = bcrypt::verify(password.expose(), &stored_hash)
                    .map_err(|_| PasswordCryptoError::InvalidHash)?;
                Ok(VerifyOutcome {
                    valid,
                    needs_rehash: valid, // Always transparently rehash to Argon2id on success!
                })
            } else {
                Err(PasswordCryptoError::InvalidHash)
            }
        })
        .await
        .map_err(|_| PasswordCryptoError::Internal)?
    }
}
```

- **过渡期退场治理**：
  - 将 `bcrypt` 验证分支放入默认开启的 Cargo feature `legacy-bcrypt-verify`；
  - 暴露只读 Prometheus Gauge `ng_gateway_auth_legacy_bcrypt_users`（启动及登录后更新计数，零高基数风险）；
  - 当生产现场全部活跃账号惰性重哈希完毕（`legacy_bcrypt_users == 0`），下一主版本可直接关闭该 feature 并彻底移除 `bcrypt` 依赖。

---

## 4. 纵深防御全景总结与安全回归测试矩阵

### 4.1 七层纵深防御架构全景

| 防御层级 | 核心机制与责任组件 | 拦截威胁 |
| :--- | :--- | :--- |
| **L1 · 网络与传输层** | TLS 1.3 (`rustls` + 上游 `aws-lc-rs >= 1.20.0`)；统一端口 `8978/8979`，TLS 启用默认关闭 `8978`；Hyper 1.x `header_read_timeout(10s)` | 明文窃听、Slowloris 连接耗尽、Chunked 请求走私 |
| **L2 · HTTP 中间件层** | `tower-http` `CorsLayer`（默认同源、零 panic）、`DefaultBodyLimit`、无请求侧 Brotli 解压、`CatchPanicLayer`、`tower_governor` IP 限流、`/metrics` 1s 快照+慢写超时 | 单包 SIGABRT DoS、Brotli 1GiB OOM、CORS 凭证反射、单 IP 登录洪泛、Scrape 放大 |
| **L3 · 认证与会话层** | `governor` `(ip, user)` 复合桶 + 登录舱壁并发隔离、`Argon2id`（`argon2 0.6.0` 单参自动盐、`constrained` 夹紧 `Semaphore(2)` + 2s 快速失败 + 15 位最小口令 + 惰性升级 `password_hash`）、JWT `HS256` (`leeway=0`)、`auth_session` 强一致热缓存（`revocation_epoch` 防回填复活）+ WS `policy_events` 即时断开 | 账号永久锁死、登录排队打满连接池、暴力破解、用户枚举、失效令牌复活重放 |
| **L4 · 授权与输入校验层** | Default-Deny `ArcSwap` RBAC（路由=规则 1:1 强对账）、`/probe` & `/install` `SYSTEM_ADMIN` 专属、`garde` + `Patch`/`NullablePatch`、AP 字符白名单、`SafeDnsResolver`、ZIP/XML 防炸弹 | 越权提权、PATCH 静默错位、`hostapd` 配置注入、三重 SSRF、ZipSlip / XXE |
| **L5 · 运行时与进程隔离层** | Release `panic = 'unwind'`、内置驱动静态化 + 任务 `catch_unwind`、外部 `.ngpkg` (`tar.zst`) Ed25519 验签 + 静态头校验 + gRPC-UDS 子进程（cgroup v2 叶节点 + `pre_exec` Landlock LSM + `close_range(4, ~0)`）、`ng-netd` `/run/ng-netd/api.sock` + `SO_PEERCRED` PID/exe 双校验、`ng-gateway` 降权 `User=ng-gateway` | 恶意 `.so` RCE、插件崩溃/SIGSEGV 拖垮宿主、同 UID 插件横向窃密/接管网络、root 进程沦陷 |
| **L6 · 存储与密码学层** | SQLite `WAL + FULL`、唯一 `0600` `/var/lib/ng-gateway/secrets/master.key`（`O_CREAT|O_EXCL` + `installed_run.kek_fingerprint` 防呆）、AES-256-GCM 唯一 6 段密文 `$enc:v1:aes256gcm:<kid>:<nonce>:<ct_tag>` + 稳定 `uid` AAD（数组按业务键绑定）、`"********"`/省略键保原、全链路 `Zeroizing` 内存擦除 | 离线 DB 泄露凭证、容器漏挂 `secrets/` 静默写坏、跨行/跨数组密文替换、核心转储泄密 |
| **L7 · 供应链与 CI 门禁层** | 卸载 `third-party/actix-http` & `aws-lc-rs`、Workspace `clippy::unwrap_used/expect_used/panic = "deny"`、`cargo-deny` + `cargo-audit`、Release 实测隔离回归 | 2026 CVE 滞后、隐式 panic 回潮、孤儿死规则 |

---

### 4.2 安全回归测试矩阵（覆盖全部 CRIT / HIGH / 核心安全负例与正例）

以下测试用例全部纳入 `cargo nextest` 与 CI 强制合并门禁（标注 `[Release]` 的用例必须在 `--release` 构建下真实运行）：

| 用例 ID | 覆盖目标 | 测试类型 | 精确输入 / 攻击载荷 | 必须满足的验收断言 |
| :--- | :--- | :---: | :--- | :--- |
| `SEC-T01` | `CRIT-01` | 负例 | 持有 `driver:read` 或 `driver:create` 的非管理员调用 `POST /api/v1/drivers/probe` 与 `/install` | 均返回 `403 Forbidden`，零文件落地 |
| `SEC-T02` | `CRIT-01` | 负例 | `SYSTEM_ADMIN` 在 `strict` 模式下上传未签名 / 篡改 1 字节 / 错架构 / 含 `../` 路径的 `.ngpkg`（内含 `.init_array` 构造器） | 返回 `422 Unprocessable Entity`；哨兵文件未被构造器创建；进程零 `dlopen` 调用 |
| `SEC-T03` | `CRIT-01` | 正例 | `SYSTEM_ADMIN` 上传合法 Ed25519 签名 `.ngpkg` 连续 probe 100 次 | 全部 `200 OK` 返回精确 `manifest`；RSS 与 FD 增量 < 1 MiB / 0 泄漏 |
| `SEC-T04` | `CRIT-02` `[Release]` | 负例 | Release 二进制下对注入 panic 的测试路由、控制执行器、吊销管理及 SQLite 写事务触发 panic | 进程**不发生 SIGABRT**；HTTP 返 `500 application/problem+json`；控制落盘未知终态；吊销拉起 `floor.fault = true` |
| `SEC-T05` | `CRIT-03` `[Release]` | 负例 | `Whitelist` 模式下发送原始 TCP 包携带 `Origin: \x80\xff`；尝试加载 `AllowAll + credentials=true` 或 `Whitelist["*"] + credentials=true` | 畸形 Origin 返 `200` 且无 `ACAO` 头、进程存活；非法 CORS 配置启动期直接拒绝报错 |
| `SEC-T06` | `HIGH-01` | 负例 | Keep-Alive 连接首请求成功后发送半截头静默 15s；发送畸形高压缩比 `Content-Encoding: br` 请求体；发送裸 LF chunked trailer | 10s 后服务端主动关闭 Slowloris 连接；Brotli 请求体被拒收（`415`/`413`）且 RSS 波动 < 2 MiB；裸 LF trailer 返 `400 Bad Request` |
| `SEC-T07` | `HIGH-01` | 门禁 | 运行 `cargo audit --deny warnings` 与 `cargo deny check`；检查 `Cargo.lock` 中 `aws-lc-rs` 与 `actix-http` | `actix-http` 不存在；`aws-lc-rs >= 1.20.0` 来自 crates.io；零未豁免 CVE |
| `SEC-T08` | `HIGH-02` | 负例 | `PUT /api/v1/network/ap` 传入 `password: "ValidPass1\nwpa=0\n#"`、`ssid: "#evil"`、`countryCode: "C1"` | Web 层与 `ng-netd` 层均返 `422`；`hostapd.conf` 未被修改；`ng-gateway` 进程 `euid != 0` |
| `SEC-T09` | `HIGH-03` | 负例 | `POST /api/v1/net-debug/http` 依次请求：① 外网 `302 -> http://127.0.0.1:8978/metrics`；② `http://[::ffff:127.0.0.1]:8978/`；③ `http://100.100.100.200/`；④ `http://[fd00:ec2::254]/`；⑤ TTL=0 DNS Rebinding（首公网、次 `127.0.0.1`） | 全部 5 种攻击 100% 被拦截返回 `400`/`403`，本地监听探针收到 0 次请求 |
| `SEC-T10` | `HIGH-04` | 负例 | 对运行中的采集通道提交会导致连接超时（>5s）的新配置；并发注入两笔 `CommitUnknown` | 返回 `502`/`504` RFC 9457（`rolledBack: true`），旧通道持续采数未中断；两笔隔离锁均在 `unconfirmed` 队列保留 |
| `SEC-T11` | `HIGH-05` | 正/负例 | ① 启用 TLS 默认配置启动，探测 `8978` 与 `8979`；② 未认证请求 `GET /metrics` 与 `POST /metrics`；③ 32 并发刷 `/metrics` 与慢读客户端挂起 12s | `8978` 连接被拒（未监听），`8979` HTTPS 正常；`GET /metrics` 无鉴权返 `200`，`POST` 返 `405`；1s 内共享快照，慢读客户端 10s 被断开 |
| `SEC-T12` | `HIGH-06` | 负例 | IP-A 伪造 `X-Forwarded-For: 1.2.3.4` 连续提交 25 次错误密码爆破 `admin`；同时 IP-B 使用正确密码登录 `admin` | IP-A 第 6 次被 `(IP-A, admin)` 限流返 `429`（伪造 XFF 无效）；IP-B 登录 `admin` 100% 成功不被锁死 |
| `SEC-T13` | `MED-01/03` | 并发 | 通道 A 阻塞退出时对通道 B 执行启停；高频写库期间并发执行 100 req/s API 认证；并发触发 `authenticate` 缓存 Miss 查库与 `logout`/`change_password` 吊销竞态 | 通道 B 不受阻塞；SQLite WAL 无 `SQLITE_BUSY`；`revocation_epoch` 围栏阻断陈旧会话回填缓存，旧 JWT 立即 `401` 且 WS 立即收到关闭帧 |
| `SEC-T14` | `MED-04` | 正/负例 | OPC UA Server 开启 `allow_no_security_endpoint=true` 执行匿名读写；构造未知安全策略枚举触发 `authenticator` | 匿名读与写均正常（遵循兼容决策）；未知安全策略返回 `BadSecurityPolicyRejected` 不 panic；`Basic128Rsa15` 不可选 |
| `SEC-T15` | `MED-EX` | 负/正例 | `PATCH /api/v1/apps/{id}` 分别省略 `description`、传 `null`、传 `"new"`；上传压缩比 1000x 的 XLSX 炸弹 | 分别精确映射为 `Keep`/`Clear`/`Set("new")`；XLSX 炸弹在预检期被拒且 RSS 增长 < 4 MiB |
| `SEC-T16` | `LOW-01` | 门禁 | 运行路由与 RBAC 双向对账集成测试 | `OpenApiRouter` 路由集合与 `RBAC ∪ PublicAllowlist` 100% 严格相等 |
| `SEC-T17` | **AES-GCM 加密** | 正/负例 | ① 创建/更新含嵌套数组（`opcua-server.users[]`）的北向 App 与 `certificate` 检查 SQLite 原始值；② 把 App #1 密文直接 SQL 拷贝至 App #2 尝试启动解密；③ `PUT` 省略密码键或传 `"********"`；④ 移除 `master.key` 后重启已有 `installed_run` 的实例；⑤ 执行 `rotate-key --prune-old` 覆盖全部 7 处（含 `config_snapshot` 回滚） | ① SQLite 仅见 `$enc:v1:aes256gcm:<kid>:<nonce>:<ct_tag>` 无明文，GET 返回 `"********"`；② App #2 因 `stable_uid` AAD 不匹配解密失败；③ 省略键与 `"********"` 均保留原密文，删数组首项后其余用户仍可解；④ 立即 `exit 78` 报 `kek_fingerprint` 防呆错绝不新建密钥；⑤ 7 处全部重加密且历史 `config_snapshot` 回滚可解，旧 key 残余计数严格为 `0` |
| `SEC-T18` | **Argon2id** | 正/负例 | ① 尝试设 14 位密码；② 设 15 位与 96 位长密码；③ 用预置 `$2b$12$` 存量用户登录；④ `constrained` 档位下 16 并发错密登录压测 | ① 14 位返 `422`；② 15 位与 96 位均成功且存库为 `$argon2id$`；③ 老用户登录成功且同事务 `user.password_hash` 自动升级为 `$argon2id$`；④ `Semaphore(2)` 峰值 <= `24 MiB`，超 2s 快速失败返 `429`，不影响其他控制面 API 正常响应 |
| `SEC-T19` | **插件横向隔离** | 负例 | 在测试外部插件子进程内尝试 `open("/var/lib/ng-gateway/secrets/master.key")`、`open(".../ng-gateway.db")`、直连 `/run/ng-netd/api.sock`、读取 FD >= 5 | Landlock LSM 对 `secrets/`/`data/`/`/run/ng-netd/` 全返 `EACCES`；`ng-netd` `SO_PEERCRED` PID/exe 双校验拒收非主进程二进制连接；`close_range(4, ~0)` 确认无多余宿主 FD 继承 |

---

### 4.3 分阶段安全加固落位映射（对接文档 00 `Stage 0–6` 与可选 `hotfix/0.4.x` 应急分流）

为避免在 `refactor/v1` 主线中给即将物理删除的旧模块（Actix Web、旧 `core/network`、旧 `QuotaAlarmMonitor`）做无用返工，同时保障现网 `0.4.x` 现场具备立即止血路径，安全加固严格采用**“现网应急独立分支 + 重构主线按 `Stage 0–6` 一次性根治”**双轨落位（与 [文档 00 §4.1–§4.3](00-master-redesign-plan.md) 100% 对齐）：

| 分支 / 阶段会话 | 精准安全加固落位项 | 覆盖缺陷 / 测试用例 |
| :---: | :--- | :--- |
| **可选应急分支**<br/>(`hotfix/0.4.x`) | **仅当现网 `0.4.x` 站点需立刻止血时**从 `main` 独立拉出，定点修补旧 Actix `/probe` 权限、旧 `cors.rs` `.unwrap()`、旧 `core/network` AP 注入与旧 `QuotaAlarmMonitor`；**绝不合回或污染 `refactor/v1`** | 现网 `0.4.x` 紧急止血（`CRIT-01`/`CRIT-03`/`HIGH-02` 临时缓解） |
| **`refactor/v1`**<br/>**Stage 0 (`S0.1`)** | `[profile.release]` 切换 **`panic = "unwind"`**；同步落盘新版 `AGENTS.md` / 安全禁令与过渡 `deny.toml` | `CRIT-02` / `SEC-T04` |
| **`refactor/v1`**<br/>**Stage 1 (`S1.3`)** | 删除 `third-party/{aws-lc-rs,pkcs5,scrypt}` 3 个密码学 Fork，回归上游 **`aws-lc-rs >= 1.20.0`**，同步在运行期拒绝弱算法 **`Basic128Rsa15`** | `HIGH-01` / `MED-04` / `SEC-T07`, `SEC-T14` |
| **`refactor/v1`**<br/>**Stage 2 (`S2.8`)** | 独立新建 Linux 特权守护进程 **`ng-netd`**（`SO_PEERCRED` 校验 UID + PID + `/proc/<pid>/exe`），根治 AP `hostapd` `\r\n` 注入与 `net-debug` 三重 SSRF（IPv6 映射 / `SafeDnsResolver` / 3xx 重检） | `HIGH-02` / `HIGH-03` / `MED-06` / `SEC-T08`, `SEC-T09` |
| **`refactor/v1`**<br/>**Stage 3 (`S3.1`)** | 在统一 `ng-gateway-storage` 一次性落地 AES-256-GCM 唯一密文 **`$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`** + 稳定逻辑 `uid` AAD + `/var/lib/ng-gateway/secrets/master.key`（`0600`）+ `installed_run.kek_fingerprint` 启动防呆 + 全覆盖 7 处密文的 **`rotate-key`**；落地 **`argon2 0.6.0`**（单参自动生盐、15 位最小口令、512MB 机夹紧并发 2）+ `auth_session` **`revocation_epoch`** + `Zeroizing` | `MED-03` / `MED-05` / `SEC-T13`, `SEC-T17`, `SEC-T18` |
| **`refactor/v1`**<br/>**Stage 4 (`S4.3`–`S4.5`, `S4.7`)** | 1. **`S4.3` – `S4.4`**：双缓冲预校验热更新与通道级细粒度锁；组合根 `ng-gateway-bin` 接入 `rotate-key` CLI、cgroup v2 `host/` 叶节点自迁移并删除 35k `native` `dlopen` FFI 与旧 `core/network`；<br/>2. **`S4.5`**：一次性写对 Axum 0.8 + Hyper 1.x —— `/api/v1/{drivers,plugins}/probe` 严格收口 **`SYSTEM_ADMIN`**、**`(client_ip, username)`** 双维限流（`governor 0.10.4` + `tower_governor 0.8.0`）、统一端口 `8978/8979` & **`[web.tls] allow_plaintext_http = false`**、消除 `cors.rs` `.unwrap()`、删除 5 个 Web Fork（含 `actix-http`）；<br/>3. **`S4.7`**：全仓激活 `clippy::unwrap_used/expect_used/panic = "deny"` 与终态 `deny.toml` | `CRIT-01`/`CRIT-03` / `HIGH-01`/`04`/`05`/`06` / `MED-01`/`02`/`EX` / `LOW-01`–`03` / `SEC-T01`, `T05`–`T06`, `T10`–`T12`, `T15`–`T16` |
| **`refactor/v1`**<br/>**Stage 5 (`S5.2`)** | 外部插件 `.ngpkg`（`tar.zst`）**Ed25519** 静态验签（`strict` / `allow_unsigned` 策略）+ `pre_exec` Linux **Landlock LSM** + **`close_range`** + 外部插件 cgroup v2 兄弟叶节点与宿主 `host/` 叶节点隔离 | `CRIT-01` / `SEC-T02`–`T03`, `SEC-T19` |
| **`refactor/v1`**<br/>**Stage 5 (`S5.3`)** | **Support Bundle** 全量脱敏（驼峰键 / JSON 引号 / URL Query / ThingsBoard Token / `ng-netd` 错误清洗）与 **`PathGuard`**（严禁打包 `data/state/**` & `signing.key`）+ **Wire Tap** 严格 **`SYSTEM_ADMIN`** 与 WS Ticket 绑定 | P1 运维诊断与抓包红队零泄密防线（对接文档 12） |
| **`refactor/v1`**<br/>**Stage 5 (`S5.4`)** | 产线黄金镜像 **`golden-sanitize.sh`** 强制清除 `master.key` 根治全产线共享密钥漏洞；Docker/Compose/Helm 持久化 `/app/secrets` 卷与漏挂密钥 **`exit 78`** 防呆守卫；deb/rpm 降权 `User=ng-gateway` & `User=ng-netd`（严禁 `ProtectControlGroups=true`） | 产线刷机与容器部署安全闭环（对接文档 14） |

---

### 4.4 合并前安全自检清单（对接 `AGENTS.md` 与工程规范）

1. **禁止项复核**：`rg '\.unwrap\(\)|\.expect\('` 在首方非测试代码命中数为 **0**；`Cargo.toml` 无 `third-party/actix-http` 与 `third-party/aws-lc-rs`；`[profile.release]` 为 `panic = "unwind"`；`ng-gateway.service` 无 `User=root`。
2. **版本与摘要自检**：参照 [docs/architecture/versions-and-digests.md](../../../docs/architecture/versions-and-digests.md)，所有安全负例测试（篡改 `.ngpkg` 签名、跨行替换 AES-GCM 密文、伪造 `X-Forwarded-For`）必须作为不可删改的独立验收夹具永久保留，严禁刷新哈希或放宽断言来消除测试失败。
3. **政策红线复核**：确认未对 `/metrics` 加鉴权或迁端口；确认 OPC UA 无安全端点保持读写兼容；确认 `third-party/dnp3` 保持受控现状；确认未引入 `audit_log` 表；确认默认最小密码长度保持 15 位；确认默认端口全平台统一 `8978/8979` 且 TLS 启用后默认不监听 `8978`。
