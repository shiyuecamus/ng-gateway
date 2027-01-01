# 维度 8：潜在风险与隐藏 Bug 深度架构审计报告

> **审计对象**：`ng-gateway`（`ng-gateway` 仓库根目录，版本 `0.4.0-rc.1`）  
> **审计视角**：工业现场高可靠安全 + 红队攻击面审计（零妥协设计观，不考虑最小侵入或历史包袱）  
> **审计方法**：全仓静态代码与 AST/模式扫描（严格剔除测试代码）+ 逐文件人工深度取证 + 2025/2026 RustSec / CVE 供应链核查

---

## 1. 执行摘要

`ng-gateway` 在底层内存预算（`ByteBudget` / `DataLease`）、首方工业协议解析器（`ng-gateway-protocols/*`）、原生库 `dlclose` 规避（`ManuallyDrop<Library>`）、异步锁纪律（零处 `DashMap` / `parking_lot` 跨 `.await`）以及控制面目标防漂移（`channel_gate` + `generation` + `Grant`）上展现了极高水准的工程克制。

但在**红队攻击面、生产 Release 构建语义、依赖供应链补丁维护、以及运维配置边界**四个交汇点上，依然潜伏着多个可被直接触发的**致命级（Critical）与高危级（High）隐患**：

1. **只读权限原地 RCE 提权（`CRIT-01`）**：`POST /api/driver/probe` 与 `POST /api/plugin/probe` 对仅有 `driver:read` / `northward-plugin:read` 只读权限的账号放行，并在**无代码签名校验**的情况下直接将上传的 `.so`/`.dylib` 通过 `dlopen` 映入宿主进程地址空间，在 ABI 校验前即执行 ELF `.init_array` / Mach-O 构造器完成原地 RCE，且可重复 probe 64 次永久打满进程级原生映像配额。
2. **Release `panic = 'abort'` 使全仓 129 处生产 `catch_unwind` 沦为死代码（`CRIT-02`）**：根 [Cargo.toml](../../../Cargo.toml#L640) 在 `[profile.release]` 启用了 `panic = 'abort'`，导致 FFI 边界隔离（123 处）、工业控制异常落盘（[control/mod.rs](../../../ng-gateway-core/src/control/mod.rs#L945-L964)）、安全吊销围栏（[revocation/mod.rs](../../../ng-gateway-core/src/revocation/mod.rs#L233-L244)）、SQLite 写者故障隔离（[writer/mod.rs](../../../ng-gateway-repository/src/writer/mod.rs#L212-L225)）在生产环境中全部失效；而在 `dev`/`test`（`panic = 'unwind'`）下测试全绿，造成严重的“测试通过、生产秒崩”认知错位。
3. **CORS 生产加固模式远程单包 SIGABRT DoS（`CRIT-03`）**：[cors.rs](../../../ng-gateway-web/src/middleware/cors.rs#L21) 在推荐的 `CorsMode::Whitelist` 中对 `origin.to_str()` 直接 `.unwrap()`，发送单条含非 ASCII 字节（如 `0x80`–`0xFF`）的 `Origin` 请求头无需认证即可在 Release 下 SIGABRT 秒杀整个工业网关；而默认配置 `CorsMode::AllowAll` 又开启了 `allow_any_origin() + supports_credentials()` 跨域凭证反射漏洞。
4. **Vendored `actix-http` v3.20.1 滞后暴露 3 个 2026 RustSec 漏洞（`HIGH-01`）**：源码级确认未修复 `RUSTSEC-2026-0554`（Keep-Alive Slowloris 连接永久挂死）、`RUSTSEC-2026-0455`（Brotli 大窗口 ~1 GiB 内存放大绕过 `ByteBudget`）与 `RUSTSEC-2026-0552`（Chunked Trailer 裸 LF 请求走私）。
5. **AP 热更新配置指令注入（`HIGH-02`）与 Net-Debug 三重 SSRF 绕过（`HIGH-03`）**：`PUT /api/network/ap` 未过滤 `\r`/`\n` 直接写入由 root `hostapd` 加载的 `hostapd.conf`；`POST /api/net-debug/http` 可被 3xx 重定向、`::ffff:127.0.0.1`（IPv4-mapped IPv6）与 DNS Rebinding 完全绕过。
6. **配置热更新静默吞错与失联漂移（`HIGH-04`）**：`Operation::Change` 在 DB 提交后先强杀旧通道再激活新通道，无论激活成败一律向 HTTP 返回 `200 OK`，失败时无回滚导致工业现场产线静默停采。

---

## 2. 风险分级统计表

### 2.1 全仓生产代码静态指标基线（剔除 `#[cfg(test)]`、`tests/`、`benches/`、`examples/`、`xtask`）

| 扫描项 | 首方生产代码 | `third-party/` Vendored 代码 | 关键热点分布 |
|---|---:|---:|---|
| `unsafe` 出现次数 | 1,130 | 2,150 | `ng-gateway-sdk/ffi` (704), `ng-gateway-native` (327), `core/network/macos` (59), `compression` (11), `common/log` (10) |
| `catch_unwind` 调用 | 129 | 36 | `ng-gateway-sdk/ffi` (65), `ng-gateway-native` (58), `runtime` (6), `core` (2), `repository` (1) |
| `.unwrap()`（生产） | **1** | 120+（关键协议/DB crate） | 首方唯一漏网在 [cors.rs](../../../ng-gateway-web/src/middleware/cors.rs#L21)；vendored 集中在 `sqlx-sqlite`, `dnp3`, `pulsar`, `async-opcua-*` |
| `.expect()` / `panic!()`（生产） | 0 / 1（编译期 const） | 90+（关键协议/DB crate） | 首方唯一 `panic!` 在 [discovery.rs](../../../ng-gateway-repository/src/persistence/installation/discovery.rs#L11) 为编译期 const；vendored 含 `async-opcua-server`, `sqlx-sqlite` |
| `unreachable!()`（生产） | 15 | — | `runtime/allocation` (4), `sdk/allocation` (4), `sdk/ui_schema` (3), `sdk/admission` (2), `runtime/admission` (1), `native/observer` (1) |
| `let _ =` 静默丢弃 | 203 | — | `iec104/io.rs` (35), `core/gateway` (11), `app/process` (9), `core/control` (8), `core/topology` (7) |
| `DashMap` / `parking_lot` 跨 `.await` | **0**（已核实） | — | 经逐函数核验未发现真实持同步锁跨 `.await` |

### 2.2 审计发现汇总

| 严重度 | 编号 | 风险/Bug 标题 | 所属维度 |
|---|---|---|---|
| **Critical** | `CRIT-01` | `driver/probe` 与 `plugin/probe` 允许只读权限无签名 `dlopen` 原地 RCE + 永久配额耗尽 DoS | 安全 / FFI |
| **Critical** | `CRIT-02` | `[profile.release] panic = 'abort'` 使全仓 129 处生产 `catch_unwind`（FFI/控制/吊销/写者）失效 | FFI / 可靠性 |
| **Critical** | `CRIT-03` | `CorsMode::Whitelist` 存在未认证单包 SIGABRT DoS + 默认 `AllowAll` 跨域凭证反射漏洞 | 安全 / Panic |
| **High** | `HIGH-01` | Vendored `actix-http` v3.20.1 存在 3 个未修复 2026 RustSec 漏洞（Slowloris / Brotli OOM / Smuggling） | 供应链 / 安全 |
| **High** | `HIGH-02` | `PUT /api/network/ap` 缺少字符校验导致 root 权限 `hostapd.conf` 任意配置指令注入 | 安全 / 注入 |
| **High** | `HIGH-03` | `net-debug` SSRF 防护可被 HTTP 3xx 重定向、`::ffff:127.0.0.1` 与 DNS Rebinding 三重绕过 | 安全 / SSRF |
| **High** | `HIGH-04` | 配置热更新 `activate` 失败被静默吞掉仍返 `200 OK`，旧通道已停且无回滚造成运行态漂移 | 业务一致性 |
| **High** | `HIGH-05` | 启用 TLS 后仍无条件强制监听明文 HTTP `0.0.0.0:5678`，且 `/metrics` 无认证无隔离暴露 | 安全 / 暴露面 |
| **High** | `HIGH-06` | `LoginAdmission` 无 IP 隔离且持同步锁 O(N) 扫描，可无认证永久锁死管理员及全站登录 | 安全 / DoS |
| **Medium** | `MED-01` | `NGCollector` 持全局写锁阻塞等待单通道任务退出，引发全网关采集管理面级联卡死 | 异步并发 |
| **Medium** | `MED-02` | `NativeImageRegistry` 硬编码在 `/tmp` 执行 `dlopen`，在 `noexec` 加固主机/容器下全插件启动失败 | FFI / 运维 |
| **Medium** | `MED-03` | SQLite 强制 `DELETE` 日志模式 + 每次 API 认证强制查库，高并发写期间诱发 `SQLITE_BUSY` 抖动 | 存储 / 并发 |
| **Medium** | `MED-04` | `opcua-server` 开启无安全端点后允许局域网匿名直通写控制 + `authenticator.rs` 遗留 `panic!`/弱策略 | 安全 / 工业控制 |
| **Medium** | `MED-05` | JWT 32B 签名主密钥、Bootstrap 密码及登录/改密明文未 `Zeroize` 清零 | 密码学 / 内存 |
| **Medium** | `MED-06` | macOS `networksetup` 缺少 `-` 参数注入校验且 `CommandLine` 调试日志未脱敏 | 安全 / 参数注入 |
| **Low** | `LOW-01` | 存在孤立死 RBAC 规则（`PUT /api/driver/change-status`）与注释/权限不一致 | 安全维护性 |
| **Low** | `LOW-02` | `ng-gateway-common` 的 `host_emit` FFI 回调未包裹 `catch_unwind`（切回 `unwind` 后具 UB 风险） | FFI 边界 |
| **Low** | `LOW-03` | 15 处生产 `unreachable!()` 与 vendored 协议栈数十处 `.unwrap()`/`.expect()` 残留隐性崩溃面 | 稳定性 |

---

## 3. 逐项深度 Bug 与风险报告

### Critical 级

---

#### [CRIT-01] `POST /api/driver/probe` 与 `POST /api/plugin/probe` 允许只读权限无签名 `dlopen` 原地 RCE 提权与配额耗尽 DoS

- **精确位置**：
  - [driver/mod.rs](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L127-L158)（RBAC 规则，注意 `L152-L158` 将 `POST /driver/probe` 授予 `Operation::Read` / `driver:read`，与 `L499` 注释 `Requires SYSTEM_ADMIN role` 直接矛盾）
  - [driver/mod.rs](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L507-L526)（`probe` 处理器）
  - [plugin/mod.rs](../../../ng-gateway-web/src/api/boot/plugin/mod.rs#L143-L169)（RBAC 规则，`L163-L169` 将 `POST /plugin/probe` 授予 `Operation::Read` / `northward-plugin:read`）
  - [plugin/mod.rs](../../../ng-gateway-web/src/api/boot/plugin/mod.rs#L417-L436)（`probe` 处理器）
  - [resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L842-L866) 与 [resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L935-L951)（直接 `Library::new(&mapped_path)` 且永不卸载）
- **触发路径**：
  1. 任意仅持有**只读权限**（`driver:read`、`northward-plugin:read` 或对应资源 `Operation::Read`）的普通监控/审计账号，编译一个含 `__attribute__((constructor))`（ELF `.init_array` / Mach-O `__mod_init_func`）的恶意 `.so`/`.dylib`。
  2. 向 `POST /api/driver/probe` 或 `POST /api/plugin/probe` 上传该文件。
  3. 网关经 `native_upload::receive` 落盘后调用 `probe_driver`/`probe_plugin` -> `NativeImageRegistry::with_image` -> `map_snapshot`。
  4. `map_snapshot` 仅校验文件大小与 ELF/Mach-O 平台架构头（**无任何数字签名校验**），随即在第 936 行执行 `unsafe { Library::new(&mapped_path) }`（底层调用 `dlopen`）。
  5. 操作系统动态链接器在 `dlopen` 返回句柄之前、甚至在 `validate_mapped_origin` 与 `ng_gateway_plugin_v5` 符号检查之前，就已在网关主进程地址空间内**无条件执行了恶意库的静态初始化机器码**。
  6. 附加持久性 DoS：即便不植入恶意代码，由于 `ResidentImage` 刻意用 `ManuallyDrop<Library>` 永不卸载，只读账号只需连续上传 64 个不同 SHA-256 的文件调用 `/probe`，即可永久打满 [gateway.toml](../../../gateway.toml#L78-L82) 的 `max_images = 64`（或 `max_total_bytes = 512 MiB`），导致整个网关直至进程重启前再也无法加载任何合法驱动或插件。
- **潜在后果**：
  - 最小只读角色直接提权至网关宿主 OS 进程权限（读取 `signing.key` 伪造任意管理员 JWT、接管 SQLite 数据库、操控全部工业现场 PLC/RTU、利用 `CAP_NET_RAW`/D-Bus 提权系统网络）。
  - 同理，`POST /api/driver/install` 与 `POST /api/plugin/install` 赋予非 `SYSTEM_ADMIN` 的 `driver:create` / `northward-plugin:create` 角色无签名 `dlopen` 执行任意原生代码的能力，实质等同于系统级 root/host RCE。
- **根治方案**：
  1. **彻底禁止对未验签制品在宿主进程内 `dlopen`**：引入基于离线受信公钥（Ed25519 / Sigstore）的制品签名验证机制，任何未通过密码学验签的原生二进制在触碰 `dlopen` 之前直接拒绝。
  2. **彻底重构 `probe` 机制**：探测元数据不得在宿主进程 `dlopen`；改为（方案 A）在构建阶段将插件元数据写入 ELF/Mach-O 只读自定义节（如 `.ng_plugin_meta`），宿主纯静态解析二进制节而不执行代码；或（方案 B）放入独立无特权一次性沙箱子进程（`prlimit` + `seccomp` + 空环境 + 独立隔离目录 + 无网络）中探测，且不占用宿主 `PROCESS_IMAGES` 配额。
  3. **收紧 RBAC**：`/probe` 与 `/install` 严格限定为 `SYSTEM_ADMIN` 专属且需高危二次确认，彻底移除 `Operation::Read` / `driver:read` / `northward-plugin:read` 授权。

---

#### [CRIT-02] `[profile.release] panic = 'abort'` 与全仓 129 处生产 `catch_unwind` 的根本性架构冲突

- **精确位置**：
  - [Cargo.toml](../../../Cargo.toml#L620-L645)（`[profile.release] panic = 'abort'`，且 `fault-injection`、`measurement` 均继承）
  - 控制执行器异常捕获与状态落盘：[control/mod.rs](../../../ng-gateway-core/src/control/mod.rs#L945-L964)
  - 安全吊销围栏故障保护：[revocation/mod.rs](../../../ng-gateway-core/src/revocation/mod.rs#L233-L244)
  - SQLite 单写者未知提交标记：[writer/mod.rs](../../../ng-gateway-repository/src/writer/mod.rs#L212-L225)
  - CPU 池任务隔离与 Native 清理防泄漏：[cpu.rs](../../../ng-gateway-runtime/src/cpu.rs#L78-L95)、[admission/native/mod.rs](../../../ng-gateway-runtime/src/admission/native/mod.rs#L106-L135)
  - FFI 跨 `cdylib` 边界 123 处 `catch_unwind`：[ng-gateway-sdk/src/ffi/object.rs](../../../ng-gateway-sdk/src/ffi/object.rs#L349)、[ng-gateway-native/src/operation/mod.rs](../../../ng-gateway-native/src/operation/mod.rs#L228)、[ng-gateway-native/src/artifact_abi.rs](../../../ng-gateway-native/src/artifact_abi.rs#L615) 等。
- **触发路径**：
  1. 架构在 129 处核心安全与可靠性路径上显式依赖 `std::panic::catch_unwind` / `FutureExt::catch_unwind` 实现：
     - 捕获驱动控制执行器 panic，将工业控制操作落盘为未知终态（`"Control executor panicked; dispatched effects are unknown"`）；
     - 捕获证书吊销管理 panic，拉起 `floor.fault = true` 安全准入围栏；
     - 捕获 SQLite 写事务 panic，标记 `WriterError::CommitUnknown` 并关闭写者防状态污染；
     - 阻止内置/第三方 `cdylib` 驱动与北向插件内部 panic 拖垮宿主进程。
  2. 在 `cargo test`（`dev` profile 默认 `panic = 'unwind'`）下，所有注入 panic 的单元测试全部绿灯通过。
  3. 但在生产 `--release` 构建中，`panic = 'abort'` 使 LLVM 彻底移除 unwinding table 与 landing pad，所有 `catch_unwind` 变为纯空壳（no-op）。一旦进程内任意组件——包括 `cors.rs:21`、`sqlx-sqlite`、`dnp3`、`pulsar`、`async-opcua-*` 或任一内置驱动——触发 panic，运行时直接调用 `abort()`（`SIGABRT`）瞬杀整个进程。
- **潜在后果**：
  - 所有安全围栏、控制终态落盘、写者 `CommitUnknown` 标记与 `Drop` 析构器全部跳过；
  - 单个边缘通道驱动或单次畸形 HTTP/OPC UA 请求的内部 panic 瞬间导致全网关（数十条产线采集、工业控制、北向转发、Web 控制台）雪崩式停机。
- **根治方案**：
  1. **立即将 `[profile.release]` 修改为 `panic = 'unwind'`**（为了 5% 二进制体积而摧毁全仓 129 处故障隔离机制在工业网关场景下是不可接受的本末倒置），并在 Release 集成测试中增加真实 `panic` 隔离验收用例。
  2. **长期终极架构**：将南向驱动与北向插件从同进程 `cdylib` 彻底演进为**独立隔离进程（Out-of-Process Plugin Host via IPC/Unix Socket）**，即便插件发生 segfault、OOM 或 `abort`，宿主网关及其他通道依旧零影响运行，同时天然解决 `dlclose` 内存驻留与原生堆不可控问题。

---

#### [CRIT-03] `CorsMode::Whitelist` 存在未认证远程单包 SIGABRT DoS + 默认 `CorsMode::AllowAll` 跨域凭证反射漏洞

- **精确位置**：
  - [cors.rs](../../../ng-gateway-web/src/middleware/cors.rs#L6-L39)（核心漏洞在 `L8-L14` 与 `L20-L22`）
  - [gateway.toml](../../../gateway.toml#L267-L293)（默认 `mode = "allow_all"`，whitelist 默认 `origins = ["*"]` + `credentials = true`）
- **触发路径**：
  - **路径 A（生产加固模式下单包秒杀网关）**：
    ```rust
    // ng-gateway-web/src/middleware/cors.rs:20-22
    .allowed_origin_fn(move |origin, _| {
        origins.contains(&origin.to_str().unwrap().to_string())
    })
    ```
    运维按安全基线将 `[web.cors] mode` 切换为 `"whitelist"` 后，任意**未认证**外部客户端只需向任意路径发送原始 HTTP 请求，携带含非可见 ASCII 字节（RFC 7230 `obs-text` `0x80..=0xFF`，`http` crate 合法接受进 `HeaderValue`，不拦截）的 `Origin` 头（例如 `GET /health/live HTTP/1.1\r\nHost: x\r\nOrigin: \x80\r\n\r\n`）。
    `actix-cors` 作为最外层中间件在路由与 `Authentication` 之前执行 `allowed_origin_fn`，`origin.to_str()` 返回 `Err(ToStrError)`，`.unwrap()` 当场 panic -> Release `panic = 'abort'` -> **单包 SIGABRT 秒杀整个网关进程**！
  - **路径 B（默认配置下跨域凭证反射）**：
    默认 `gateway.toml` 启用 `mode = "allow_all"`，触发 `Cors::default().allow_any_origin().allow_any_method().allow_any_header().supports_credentials()`。在 `actix-cors` 中该组合会将任意恶意网站的 `Origin: https://evil.example` 原样反射至 `Access-Control-Allow-Origin: https://evil.example` 并同时下发 `Access-Control-Allow-Credentials: true`，扩大了敏感接口的跨域数据窃取与凭证滥用风险。
- **潜在后果**：
  - 启用 Whitelist 反而引入 0 门槛未认证远程拒绝服务（持续发单包即可让工业网关反复崩溃无法启动）；
  - 默认 AllowAll 配置违反最低权限原则，允许任意域携带凭证读取跨域响应。
- **根治方案**：
  1. 将 `cors.rs:20-22` 重写为无 panic、零分配实现：
     ```rust
     .allowed_origin_fn(move |origin, _| {
         origin
             .to_str()
             .is_ok_and(|value| origins.iter().any(|allowed| allowed == value))
     })
     ```
  2. 将默认 CORS 模式收紧为安全的 `Whitelist`（默认空列表，仅同源有效）；在配置校验阶段**硬拒绝** `CorsMode::AllowAll` 开启 `supports_credentials()`，以及 `Whitelist` 中出现 `"*"` 与 `credentials = true` 共存。

---

### High 级

---

#### [HIGH-01] Vendored `third-party/actix-http` v3.20.1 源码滞后，存在 3 个已披露 2026 RustSec 未修复漏洞

- **精确位置**：
  - `Cargo.lock` 锁定 `actix-http 3.20.1 (LOCAL/PATCH)`（[Cargo.toml](../../../Cargo.toml#L116)）
  - **漏洞 1（RUSTSEC-2026-0554：Keep-Alive Slowloris 连接永久耗尽）**：[dispatcher.rs](../../../third-party/actix-http/src/h1/dispatcher.rs#L1481-L1499)
  - **漏洞 2（RUSTSEC-2026-0455：Brotli 大窗口解压 ~1 GiB 内存放大 DoS）**：[third-party/actix-http/Cargo.toml](../../../third-party/actix-http/Cargo.toml#L55)、[decoder.rs](../../../third-party/actix-http/src/encoding/decoder.rs#L396-L401)
  - **漏洞 3（RUSTSEC-2026-0552：HTTP/1.1 Chunked Trailer 裸 LF 请求走私）**：[chunked.rs](../../../third-party/actix-http/src/h1/chunked.rs#L198-L222)
- **触发路径**：
  1. **RUSTSEC-2026-0554**：`dispatcher.rs:1489` 仅在 `!inner.flags.contains(Flags::STARTED)` 时武装 `head_timer`（`client_request_timeout`），但 `Flags::STARTED` 在首请求结束后永不复位。未认证攻击者先发送一个轻量 `GET /health/live` 建立 Keep-Alive 连接，紧接着在同连接上发半个不完整请求头（如 `GET / HTTP/1.1\r\nX: `）后保持静默：`L1484` 会立即清除 `ka_timer`，而 `L1489` 因 `STARTED` 已置位不再启动 `head_timer`——该 TCP 连接将**无限期挂死永不超时**，低成本耗尽网关所有连接槽与文件描述符。（上游修复：`actix-http >= 3.21.2`）
  2. **RUSTSEC-2026-0455**：`actix-http` 默认开启 `compress-brotli`，`decoder.rs:397` 直接调用无窗口大小限制的 `brotli::DecompressorWriter::new(...)`。发送几 KB 畸形大窗口 `Content-Encoding: br` 请求体会在写入 `Writer`（触发 `ByteBudget` 检查）之前，直接在 `brotli` 解压器内部撑大环缓冲至最高 ~1 GiB，在工业边缘小内存设备（512MB–2GB RAM）上绕过全套 `ByteBudget` 保护直接触发 Linux OOM Killer 杀进程。（上游修复：`actix-http >= 3.20.3`）
  3. **RUSTSEC-2026-0552**：`chunked.rs:198-205` 的 `read_trailer` 无视裸 `\n` 只匹配 `\r`，当网关置于 Nginx/Envoy/云 ALB 等反向代理之后时，可构造含裸 LF 的 chunked trailer 触发 HTTP Request Smuggling。（上游修复：`actix-http >= 3.21.1`）
- **根治方案**：
  1. 立即将 `third-party/actix-http` 升级/重新变基到 `>= 3.21.2`，完整合入上述 3 项安全修复；
  2. 网关管理 API 无实际 Brotli 请求体解压需求，关闭请求侧 `compress-brotli` 解压（仅保留响应侧压缩或显式限制 Brotli 窗口参数）；
  3. 在 CI 中针对所有 `third-party/*` vendored crate 运行 `cargo audit` / RustSec 基线比对，杜绝魔改分支脱离上游安全补丁。

---

#### [HIGH-02] `PUT /api/network/ap` 缺少输入字符校验导致 root 权限 `hostapd.conf` 任意配置指令注入

- **精确位置**：
  - [request.rs](../../../ng-gateway-contracts/src/management/network/request.rs#L131-L148)（`ConfigureApRequest` 仅校验 `ssid`/`password`/`country_code` 长度）
  - [network/mod.rs](../../../ng-gateway-web/src/api/boot/network/mod.rs#L617-L642)（`configure_ap` 路由处理器）
  - [linux.rs](../../../ng-gateway-core/src/network/platform/linux.rs#L3807-L3869)（`configure_ap` 渲染并重启 `ng-gateway-hostapd.service`）
  - [ap_config/mod.rs](../../../ng-gateway-core/src/network/ap_config/mod.rs#L437-L473)（`render_hostapd_conf` 原样多行插值写入）
- **触发路径**：
  1. `ConfigureApRequest` 对 `ssid`（1..32）、`password`（8..63）、`country_code`（2..2）**完全未拦截 `\n`、`\r`、`\0` 等控制字符**。
  2. 攻击者调用 `PUT /api/network/ap`，传入例如：
     ```json
     {"password": "ValidPass1\nwpa=0\nap_isolate=0\nctrl_interface_group=users\n#"}
     ```
  3. `render_hostapd_conf` 直接将其拼接进 `/var/lib/ng-gateway/ap/hostapd.conf`，随后 `linux.rs:3846` 重启以 root 权限运行的 `ng-gateway-hostapd.service` 加载该配置。
- **潜在后果**：
  - 强行将设备维护 AP 降级为无密码开放网络（`wpa=0`）、破坏客户端隔离（`ap_isolate=0`）、开放 `ctrl_interface` 控制套接字给普通用户组，甚至注入 `radius_server_*` / `eap_user_file` / `accept_mac_file` 等任意 `hostapd` 指令造成特权进程配置劫持或信息探测。
- **根治方案**：
  1. 在 `ConfigureApRequest` 与 `render_hostapd_conf` 实施双层白名单校验：
     - `ssid`：严格禁止 ASCII 控制字符（`0x00..=0x1F`, `0x7F`），按 UTF-8 字节长度 `1..=32` 校验；
     - `password`：按 IEEE 802.11i 规范仅允许 8–63 位可打印 ASCII（`0x20..=0x7E`）；
     - `country_code`：严格匹配 2 位大写 ASCII 字母（`[A-Z]{2}`）。
  2. 同样在 `render_ap_env` 与 `render_dnsmasq_conf` 渲染入口增加字段值安全断言（禁止换行、引号、`$`, `` ` ``, `\`），防止未来接口字段变更波及被 root shell 脚本 `source` 的 `ap-env`。

---

#### [HIGH-03] `POST /api/net-debug/{http,tcp,ping}` SSRF 防护可被三重完全绕过

- **精确位置**：
  - [net_debug/mod.rs](../../../ng-gateway-web/src/api/boot/net_debug/mod.rs#L334-L384)
  - [net_debug/target.rs](../../../ng-gateway-web/src/api/boot/net_debug/target.rs#L11-L88)
- **触发路径**：
  1. **绕过 1 — HTTP 3xx 重定向完全无校验**：`net_debug/mod.rs:335, 356-360` 默认 `follow_redirects = true` 并设置 `Policy::limited(5)`，但仅对初始 URL 调用了一次 `resolve_and_validate_host`，从未对 301/302/307/308 重定向目标做 IP 校验。攻击者请求自控外网 URL 返回 `302 Location: http://127.0.0.1:5678/metrics` 或 `http://169.254.169.254/latest/meta-data/iam/security-credentials/`，`reqwest` 直接访问并返回响应头及最高 2 MiB 响应体。
  2. **绕过 2 — IPv4-mapped IPv6 直接穿透 `is_disallowed_ip`**：`target.rs:25-35` 对 `IpAddr::V6(v6)` 未调用 `v6.to_ipv4_mapped()` 检查。在 Rust `std::net::Ipv6Addr` 中，`"::ffff:127.0.0.1"` 与 `"::ffff:169.254.169.254"` 的 `.is_loopback()` 与 `.is_unicast_link_local()` **全部返回 `false`**！请求 `http://[::ffff:127.0.0.1]:5678/` 或 `/tcp` 传入 `::ffff:127.0.0.1` 即可一步绕过！同时未阻断阿里云 IMDS `100.100.100.200`（`100.64.0.0/10`）、AWS IPv6 IMDS `fd00:ec2::254`（`fc00::/7`）。
  3. **绕过 3 — DNS Rebinding TOCTOU**：尽管 `target.rs:42` 注释声称防 DNS rebinding，但 `net_debug/mod.rs:352` 解析得到的 `resolved` IP 列表从未绑定给 `reqwest::ClientBuilder::resolve`，`L369` 仍直接传入原始域名触发第二次独立 DNS 解析，攻击者借助 TTL=0 权威 DNS（首次返回公网 IP、第二次返回 `127.0.0.1`）即可绕过。
- **潜在后果**：借道网关探测宿主机回环服务、读取云主机 IAM 元数据凭证、或穿透隔离区扫描内网敏感接口。
- **根治方案**：
  1. `is_disallowed_ip` 对 IPv6 显式执行 `if let Some(v4) = v6.to_ipv4_mapped() { return is_disallowed_ip(IpAddr::V4(v4)); }`，并增加屏蔽 `100.64.0.0/10`、IPv6 ULA `fc00::/7`、`0.0.0.0/8` 及保留网段。
  2. 为 `reqwest::ClientBuilder` 安装自定义 `reqwest::dns::Resolve` 实现（每次解析实时校验全部返回 IP，失败直接拒绝连接）——一步同时彻底封死 DNS Rebinding 与 3xx 重定向跳转目标绕过！

---

#### [HIGH-04] 配置热更新 `activate` 阶段失败被静默吞掉并向 API 返回 `200 OK`，旧通道已被强杀且无自动回滚

- **精确位置**：
  - [configuration/mod.rs](../../../ng-gateway-core/src/configuration/mod.rs#L644-L655)（`Operation::Change` 调用 `self.activate(change).await;` 丢弃失败结果直接返回 `Ok(())`）
  - [configuration/mod.rs](../../../ng-gateway-core/src/configuration/mod.rs#L1050-L1215)（先撤回旧采集与旧驱动，新实例激活失败仅落库 `Failed`、不回滚）
  - [configuration/mod.rs](../../../ng-gateway-core/src/configuration/mod.rs#L1331-L1336)（`unconfirmed: OnceLock` 在并发未确认写时静默丢弃后续 `candidate` 及其 `_channel_guards` 隔离锁）
- **触发路径**：
  1. 运维在线修改正在采集的关键产线通道（如微调点位或连接参数），DB 事务在 `commit_change` 提交成功。
  2. 进入 `activate`：先执行 `collector.remove_channel` 与 `runtime.stop_revoked_channel` **终止原运行正常的旧通道**。
  3. 随后执行 `prepare_channel_activation` / `install_channel_activations` / `start_activated_channel`（受 `start_timeout_ms = 5000ms` 约束）。若新配置存在隐性错误或 PLC 瞬时网络抖动超过 5s，`start_activated_channel` 失败，通道进入 fenced/Failed 状态。
  4. `activate` 返回 `()`，`Operation::Change` 向 Web 调用方返回 `Ok(())`（**HTTP 200 OK**）！
  5. 若删除通道时 `revoke_errors` 失败（`L1090-L1094`），DB 记录已删，但运行时旧实例清理失败仅打一条 `error!` 日志，同样返回 `200 OK`。
- **潜在后果**：
  - 运维收到 `200 OK` 误以为热更新生效，而原产线通道已停、新通道未起，造成静默数据断流与 DB-运行态长期漂移；
  - 并发出现第二笔未确认写（`CommitUnknown`）时，`OnceLock::set` 返回 `Err` 被 `let _prior_unknown` 丢弃，该批次持有的 `_channel_guards` 提前释放，可能导致未决通道被新写操作并发覆盖。
- **根治方案**：
  1. `activate` 必须返回结构化激活结果（区分配置已持久化但激活失败的状态），通过明确错误码或状态负载告知调用方，绝不静默返回普通成功；
  2. 采用“先准备预热、失败即保留旧运行态”策略，或支持激活失败时按事务前快照自动回滚并重新拉起旧版本通道；
  3. 将 `unconfirmed` 改为 `Mutex<Vec<UnconfirmedConfiguration>>`，确保所有未确认写的通道排他锁持续保持至明确人工恢复或进程重启。

---

#### [HIGH-05] 启用 TLS 后仍无条件强制绑定明文 HTTP `0.0.0.0:5678`，且 `/metrics` 无认证无隔离暴露

- **精确位置**：
  - [ng-gateway-web/src/lib.rs](../../../ng-gateway-web/src/lib.rs#L711-L725)（第 711-717 行可选绑定 HTTPS，但第 722 行**无条件** `server.bind(&addr)` 监听明文 HTTP）
  - [gateway.toml](../../../gateway.toml#L236-L265)（默认 `host = "0.0.0.0"`, `port = 5678`）
  - [ng-gateway-web/src/lib.rs](../../../ng-gateway-web/src/lib.rs#L676)、[public/mod.rs](../../../ng-gateway-web/src/api/public/mod.rs#L17-L20)、[public/metrics.rs](../../../ng-gateway-web/src/api/public/metrics.rs#L16-L36)
- **触发路径与后果**：
  1. 即使运维配置了 `[web.tls]` 证书并启用了 HTTPS 5679 端口，网关依然在全网卡 `0.0.0.0:5678` 暴露完整明文管理 API（包含登录、改密、JWT Bearer 认证、工业控制下发），且没有自动重定向 HTTPS 或关闭明文端口的配置项，局域网旁路嗅探可直接截获凭证与控制报文。
  2. `/metrics` 挂载在业务对外端口根路径，既不经过 `Authentication`/`Authorization`，也不经过 `ApiBootGuard` 或独立限流器，外部未认证扫描者可直接采集全网关内部通道数、队列积压、错误率、配额告警等敏感运行态情报，且高频并发访问 `/metrics` 可放大 Prometheus 指标采集与文本编码开销。
- **根治方案**：
  1. 在 `[web]` 增加 `http_enabled`（当 `tls` 启用时默认关闭明文 HTTP 或仅允许 308 跳转至 HTTPS）；默认监听地址建议遵循最小暴露原则或在首次引导后提示收紧。
  2. 将 `/metrics` 解耦至独立的可选内部监听器（如默认 `127.0.0.1:9090`），或在共享端口上增加独立 Bearer/mTLS 认证与固定周期快照缓存（例如 1s TTL）防止抓取放大 DoS。

---

#### [HIGH-06] `LoginAdmission` 无 IP 隔离且持同步全局锁 O(N) 扫描，可引发未认证单账号永久锁定与全站登录瘫痪 DoS

- **精确位置**：
  - [auth/rate.rs](../../../ng-gateway-core/src/auth/rate.rs#L61-L101)
  - [auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L103)、[auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L757-L768)
  - [gateway.toml](../../../gateway.toml#L307-L311)
- **触发路径**：
  1. `LoginAdmission::admit` 仅接收 `username: &str`，完全忽略客户端来源 IP。
  2. 默认配置 `login_account_burst = 5`、`login_account_refill_ms = 30000`（每 30 秒才恢复 1 个令牌），攻击者只需每 30 秒向 `POST /api/auth/login` 提交 1 次针对已知运维用户名（如 `admin`）的错误密码，即可**无限期锁死该管理员账号**，使其在工业现场应急处置时彻底无法登录。
  3. 默认全局令牌桶 `login_refill_ms = 250`（全局仅 4 req/s），任意单一未认证 IP 以极低流量持续发包即可把全网关所有合法用户全部拒之门外；若构造 4096 个随机用户名填满 `max_login_accounts`，不仅会令新账号因 `refused_account_slots` 被拒，还迫使每次登录请求在 Tokio worker 上持有同步 `StdMutex` 执行 `self.accounts.retain(...)` O(4096) 全表遍历。
- **根治方案**：
  1. 将限流维度升级为**来源 IP 令牌桶 + `(IP, username)` 复合桶**（单 IP 耗尽仅封禁该 IP，严禁影响其他合法管理终端的管理员登录）。
  2. 用带过期队列/LRU 淘汰结构替换全表 `retain`，降低锁内复杂度至 $O(1)$；并考虑对本机回环 / 维护串口提供独立紧急管理旁路。

---

### Medium 级

---

#### [MED-01] `NGCollector::remove_channel_task` 持全局写锁阻塞等待单通道任务退出，引发全网关采集管理面级联卡死

- **精确位置**：[collector/mod.rs](../../../ng-gateway-core/src/collector/mod.rs#L708-L785)（`L775-L783`）
- **触发路径与后果**：
  `remove_channel` / `add_channel` 先获取全局 `self.task_lifecycle.lock().await`，随后在 `remove_channel_task` 中获取全局 `self.collection_tasks.write().await`，并在**持锁期间**执行 `task.abort(); let result = task.await;`。若该通道任务正处于不可立即中断的阻塞 FFI 或同步清理中，整个网关的所有其他健康通道均无法执行 `add_channel`、`remove_channel`、`pause`、`stop` 及 `refresh_active_tasks_metric`（且若被等待任务间接尝试读 `collection_tasks` 将直接死锁）。
- **根治方案**：先 `let task = tasks.remove(&channel_id); drop(tasks);` 释放集合锁后再 `abort()` + `await`；并以通道级锁替代全局 `task_lifecycle` 串行锁。

---

#### [MED-02] `NativeImageRegistry` 硬编码在 `env::temp_dir()`（`/tmp`）执行 `dlopen`，在 `noexec` 加固工业主机/容器下全插件启动失败

- **精确位置**：[resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L936)、[resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L1019-L1026)
- **触发路径与后果**：工业边缘主机（遵循 CIS/等保加固）及安全硬化容器广泛采用 `/tmp` 挂载 `noexec,nosuid,nodev`。`prepare_cache()` 将 `.so` 不可变快照硬编码写入 `env::temp_dir().join("ng-gateway-native-images-<euid>")` 后调用 `Library::new(&mapped_path)`，内核因 `noexec` 直接拒绝 `mmap(..., PROT_EXEC)`，导致所有内置南向驱动与北向插件启动全军覆没。
- **根治方案**：将快照目录迁至 `RuntimePaths` 下专属可配置可执行路径（如 `<runtime_dir>/.native-cache`，权限 `0700`），允许通过配置项独立指定且不依赖系统 `/tmp`。

---

#### [MED-03] SQLite 强制 `DELETE` 日志模式 + 每次 API 请求查库鉴权，高并发写事务下易引发全站 `SQLITE_BUSY` 抖动

- **精确位置**：
  - [sqlite.rs](../../../ng-gateway-storage/src/sql/sqlite.rs#L120-L163)（强制 `journal_mode = DELETE`、`synchronous = EXTRA`）
  - [auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L790-L797)（每次 API 认证均查库）
  - [gateway.toml](../../../gateway.toml#L334-L345)（`timeout = 5000`, `max_read_connections = 4`）
- **触发路径与后果**：SQLite 在 `DELETE` 模式下读写严格互斥。虽然 `DELETE + EXTRA` 提供了极强的单文件崩溃一致性，但在高频工业控制审计落库、大批量配置/模板写入期间，单写者的 `EXCLUSIVE` 锁会阻塞全部 4 条只读连接，导致所有并发 Web API（因每个请求都要查 `auth_session` 表）集体阻塞，长事务场景下极易撞上 `5000ms` 的 `busy_timeout` 返回 `503`/`401`。
- **根治方案**：为 `auth_session` 引入有界内存缓存（与 `logout`/改密/吊销的 `session_gate` 和 `policy_events` 强一致失效），消除热点只读请求对 SQLite 的强同步依赖；并评估在本地文件系统部署中提供受控 `WAL + synchronous = FULL` 选项（搭配可控 checkpoint 策略）实现真正读写并发。

---

#### [MED-04] 北向 OPC UA Server 开启无安全端点后允许匿名写控制 + `third-party/async-opcua-server` 遗留 `panic!` 与 `Basic128Rsa15` 宣告

- **精确位置**：
  - [opcua-server/src/server.rs](../../../ng-gateway-northward/opcua-server/src/server.rs#L79-L108) 与 [opcua-server/src/server.rs](../../../ng-gateway-northward/opcua-server/src/server.rs#L165-L250)
  - [third-party/async-opcua-server/src/authenticator.rs](../../../third-party/async-opcua-server/src/authenticator.rs#L350-L355)（X509 策略硬编码 `Basic128Rsa15`）与 [authenticator.rs](../../../third-party/async-opcua-server/src/authenticator.rs#L380-L408)（两处 `panic!("Invalid security policy for username and password")`）
- **触发路径与后果**：
  1. `opcua-server` 仅支持 `ANONYMOUS_USER_TOKEN_ID`（无用户身份鉴权）。当现场为兼容老旧客户端打开 `allow_no_security_endpoint = true` 且绑定在默认 `0.0.0.0:4840` 时，局域网内任何设备可明文匿名直连并触发 `write()` -> `WriteDispatcher` 向已授控点位下发物理写控制指令（Core 虽校验了 App 级 `Grant`，但无法区分合法 SCADA 与局域网未授权终端）。
  2. `third-party/async-opcua-server/src/authenticator.rs` 若接入用户名/密码或 X509 Token 且遇到未覆盖安全策略将触发 `panic!`（在 `panic = 'abort'` 下秒杀网关），且 X509 策略仍宣告已废弃的 `Basic128Rsa15`。
- **根治方案**：在 `allow_no_security_endpoint = true` 的明文匿名通道上默认硬禁止 `write()`（只读遥测），确需明文写点必须独立开启 `allow_insecure_anonymous_write` 并强制记录高危审计日志；补充支持 OPC UA 用户名/密码及 X509 用户鉴权，将 `authenticator.rs` 的 `panic!` 改为返回 `Err(StatusCode::BadSecurityPolicyRejected)` 并升级策略为 `Basic256Sha256` / `Aes128Sha256RsaOaep`。

---

#### [MED-05] 核心认证密钥与明文口令在堆内存中未执行 `Zeroize` 清零

- **精确位置**：
  - [auth/bootstrap.rs](../../../ng-gateway-core/src/auth/bootstrap.rs#L24)、[bootstrap.rs](../../../ng-gateway-core/src/auth/bootstrap.rs#L63-L73)、[bootstrap.rs](../../../ng-gateway-core/src/auth/bootstrap.rs#L115-L128)
  - [auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L202)、[auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L671-L685)、[auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L838-L855)
- **触发路径与后果**：与证书上传（[certificate/upload.rs](../../../ng-gateway-web/src/api/boot/certificate/upload.rs#L37)）及 OPC UA 凭证（[opcua/src/credential.rs](../../../ng-gateway-southward/opcua/src/credential.rs#L116)）严格使用 `Zeroize`/`Zeroizing` 不同，核心 32 字节 JWT 签名主密钥 `SigningMaterial.key: Vec<u8>`、Bootstrap 明文密码、登录/改密明文密码均以普通 `Vec<u8>`/`String` 存储并在释放后残留在 jemalloc 堆内存页中，一旦发生内存信息泄露或核心转储将直接暴露主签名密钥。
- **根治方案**：全部改用 `zeroize::Zeroizing<Vec<u8>>` / `Zeroizing<String>` 封装，确保在作用域结束或错误返回时自动擦除明文与密钥字节。

---

#### [MED-06] macOS `networksetup` 参数注入隐患与 CLI 调试日志无脱敏机制

- **精确位置**：
  - [interface_commands.rs](../../../ng-gateway-core/src/network/platform/interface_commands.rs#L181-L219)
  - [command_batch.rs](../../../ng-gateway-core/src/network/platform/command_batch.rs#L73-L90)、[command_batch.rs](../../../ng-gateway-core/src/network/platform/command_batch.rs#L302-L304)
- **触发路径与后果**：macOS 平台调用 `networksetup -setsearchdomains <name> <domains...>` 和 `networksetup -removepreferredwirelessnetwork <iface> <ssid>` 时，直接拼接用户传入的 `domain` 与 `ssid`，未禁止以 `-` 开头的参数或控制字符；同时 `CommandLine` 的 `Display` 实现被 `debug!(command = %line, ...)` 直接打印全部参数，无敏感参数遮罩机制（若后续新增带凭证参数命令极易明文落盘日志）。
- **根治方案**：对 `search_domains` 实施严格 RFC 1035 域名字符校验、对 `ssid` 拒绝控制字符及非法参数前缀；为 `CommandBatch` 增加 `RedactedArg` 机制隔离日志渲染。

---

### Low 级

---

#### [LOW-01] 孤立死 RBAC 规则与文档权限声明漂移

- **精确位置**：[driver/mod.rs](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L177-L186)（注册了 `PUT /driver/change-status` RBAC 但 `configure_routes` 中无此路由），且 [driver/mod.rs](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L208-L505) 多处函数文档标注 `Requires SYSTEM_ADMIN role`，与实际向普通 `driver:read`/`create`/`delete` 开放的 RBAC 规则不一致。
- **根治方案**：建立集成测试断言 `Registered HTTP Routes == Registered RBAC Rules`（双向集合完全相等），消除孤立规则与漏配风险。

---

#### [LOW-02] `ng-gateway-common` 日志 FFI 入口 `host_emit` 缺少 `catch_unwind`

- **精确位置**：[log/driver.rs](../../../ng-gateway-common/src/log/driver.rs#L103-L134)、[log/plugin.rs](../../../ng-gateway-common/src/log/plugin.rs#L104-L135)
- **触发路径与后果**：当前函数体内部无显式 panic，但一旦修复 `CRIT-02` 将生产模式切回 `panic = 'unwind'`，任何间接 panic 跨越 `unsafe extern "C" fn host_emit` 边界都将触发 Rust 强制 abort/UB。
- **根治方案**：与其他 123 处 FFI 边界保持一致，在 `host_emit` 最外层包裹 `catch_unwind(AssertUnwindSafe(...))`。

---

#### [LOW-03] 生产代码中残留 15 处 `unreachable!()` 与 Vendored 依赖数十处 `.unwrap()`/`.expect()`/`panic!()`

- **精确位置**：
  - 首方：`ng-gateway-sdk/src/ui_schema/mod.rs`（[L223](../../../ng-gateway-sdk/src/ui_schema/mod.rs#L223)、[L711](../../../ng-gateway-sdk/src/ui_schema/mod.rs#L711)、[L3379](../../../ng-gateway-sdk/src/ui_schema/mod.rs#L3379)）、`ng-gateway-runtime/src/allocation/mod.rs`（[L223](../../../ng-gateway-runtime/src/allocation/mod.rs#L223)、[L274](../../../ng-gateway-runtime/src/allocation/mod.rs#L274)、[L282](../../../ng-gateway-runtime/src/allocation/mod.rs#L282)）、`ng-gateway-native/src/observer.rs`（[L97](../../../ng-gateway-native/src/observer.rs#L97)）等共 15 处。经人工核查目前均有前置守卫保证不可达，但缺乏类型系统静态证明。
  - Vendored 依赖：[third-party/pulsar/src/producer.rs](../../../third-party/pulsar/src/producer.rs#L391)、[L600](../../../third-party/pulsar/src/producer.rs#L600)、[L655-L681](../../../third-party/pulsar/src/producer.rs#L655-L681)、[third-party/sqlx-sqlite/src/value.rs](../../../third-party/sqlx-sqlite/src/value.rs#L103)（OOM 触发 `expect`）、[third-party/sqlx-sqlite/src/connection/worker.rs](../../../third-party/sqlx-sqlite/src/connection/worker.rs#L146)、[third-party/dnp3/src/outstation/session.rs](../../../third-party/dnp3/src/outstation/session.rs#L419-L465) 等。
- **根治方案**：首方优先通过类型状态/返回 `Result` 消除 `unreachable!()`；对 vendored 依赖的关键热路径（尤其是 `sqlx-sqlite` 的 `Clone`、`pulsar` 分区路由与 `async-opcua-*` 解码路径）逐步替换为可失败 `Result` 返回，并结合 `CRIT-02` 启用 `panic = 'unwind'` 兜底。

---

## 4. 经深度核查确认防护到位的安全与可靠性面

以下高风险面经逐文件代码审计确认实现严谨，**未发现实质性漏洞**：

1. **动态库 `dlclose` 悬垂规避与跨边界内存归属**：
   - [resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L174) 使用 `ManuallyDrop<Library>` 刻意永不卸载，从根源消除 Rust `cdylib` 卸载引发的 TLS/drop-glue/代码段 UAF；
   - [artifact_abi.rs](../../../ng-gateway-native/src/artifact_abi.rs#L86-L155) 与 [resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L1107-L1143) 通过 `dladdr` 验证符号映射归属、严格校验 ABI 主/次版本、SDK 契约、指纹、保留字段及结构体尺寸；
   - [ng-gateway-sdk/src/ffi/owned.rs](../../../ng-gateway-sdk/src/ffi/owned.rs#L1-L74) 确保每个跨边界对象严格由创建侧释放；[ng-gateway-bin/src/main.rs](../../../ng-gateway-bin/src/main.rs#L34-L53) 在 Linux 使用 `unprefixed_malloc` 的 jemalloc，在 macOS 显式回退 `System` 避免双层命名空间跨分配器崩溃。
2. **`DashMap` / 同步锁跨 `.await` 纪律与协议 I/O Cancellation Safety**：
   - 全仓异步函数排查确认无 `DashMap` guard（`Ref`/`RefMut`）或 `parking_lot` 同步锁跨越 `.await` 持有；[permission.rs](../../../ng-gateway-common/src/permission.rs#L74-L78) 严格先 clone `Arc` 释放读锁再 `.await`。
   - [cjt188/src/bus/mod.rs](../../../ng-gateway-southward/cjt188/src/bus/mod.rs#L149-L174)、[mc/src/connection/io.rs](../../../ng-gateway-southward/mc/src/connection/io.rs#L115-L165)、[s7/src/connection/io.rs](../../../ng-gateway-southward/s7/src/connection/io.rs#L180-L215)、[iec104/src/connection/io.rs](../../../ng-gateway-southward/iec104/src/connection/io.rs#L70-L96) 均遵循“被取消/超时/异常时直接丢弃关闭底层连接、绝不复用半帧流、绝不自动重放未决控制命令”原则。
3. **首方工业协议解析器与压缩边界安全**：
   - [ber.rs](../../../ng-gateway-protocols/iec61850/src/ber.rs#L14-L140) 强制栈深度上限 64 及累计节点/字节/内存/工作量预算；[iec61850/src/transport.rs](../../../ng-gateway-protocols/iec61850/src/transport.rs#L120-L220)、[dlt645/src/frame.rs](../../../ng-gateway-protocols/dlt645/src/frame.rs#L48-L162)、[cjt188/src/frame.rs](../../../ng-gateway-protocols/cjt188/src/frame.rs#L68-L164)、[s7/src/variable.rs](../../../ng-gateway-protocols/s7/src/variable.rs#L175-L215)、[s7/src/value.rs](../../../ng-gateway-protocols/s7/src/value.rs#L100-L330)、[mc/src/value_codec.rs](../../../ng-gateway-southward/mc/src/value_codec.rs#L165-L240) 与 [modbus/src/value_codec.rs](../../../ng-gateway-southward/modbus/src/value_codec.rs#L52-L125) 均对截断、非法 BCD、非有限浮点、尾随字节与整数范围做了严密防护；
   - [native_zstd/stream/mod.rs](../../../ng-gateway-compression/src/native_zstd/stream/mod.rs#L41-L195) 精确锁定 `ZSTD_versionNumber() == 10507`、8 字节对齐静态上下文（零内部 malloc）、出错即置位 `failed = true` 永不重入。
4. **工业控制授权与目标防漂移**：
   - [control_runtime/mod.rs](../../../ng-gateway-core/src/control_runtime/mod.rs#L760-L1055) 在控制解析与执行全程持有 `channel_gate` 读锁阻止热更新改写地址，且完整校验 `generation`、配置修订号、已安装驱动 SHA-256、物理路由 `Verified` 状态以及北向 App 级 `permits_device_control` + `Grant`。
5. **Web 核心认证、WebSocket、SQL 注入、静态文件与 TLS 密码学边界**：
   - RBAC `NGPermChecker` 采用 Default-Deny（[permission.rs](../../../ng-gateway-common/src/permission.rs#L79-L81)）；
   - JWT 严格固定 `Algorithm::HS256`、`leeway = 0`、强制 `iss`/`aud`/`exp`/`nbf`/`sub` 与会话表 `jti`/`iat`/`nbf` 校验、恒定时间 `dummy_hash` 防用户枚举、禁止弱演示口令、`0600` 密钥权限校验（[auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L675-L805)、[auth/bootstrap.rs](../../../ng-gateway-core/src/auth/bootstrap.rs#L50-L138)）；
   - WebSocket 拒绝 query 传参、严格单 `Origin` + `Host`/`:authority` 校验、一次性 256-bit 票据且服务端仅存 SHA-256 摘要、连接内实时监听 `policy_events` 与会话撤销（[streams/mod.rs](../../../ng-gateway-web/src/streams/mod.rs#L168-L350)）；
   - 全仓 176 处 `Statement::from_string`/`from_sql_and_values` 核查确认外部不可信参数全部走 `?` 参数绑定，未发现 SQL 注入；
   - 静态 UI 服务（[static_ui/response.rs](../../../ng-gateway-web/src/static_ui/response.rs#L58-L90, #L400-L435)）与日志 ZIP 导出（[log_files.rs](../../../ng-gateway-utils/src/log_files.rs#L60-L115)）均有效防御路径遍历与 ZipSlip；
   - `third-party/aws-lc-rs` 遗留 OPC RSA API 均使用独立 `*_legacy*` / `*_FOR_LEGACY_USE_ONLY` 命名隔离，常规 TLS/JWT 构造函数依然拒绝弱密钥与旧算法；ThingsBoard 与 IEC 61850 均已移除 `insecureSkipVerify`；`third-party/h2` v0.3.27（[counts.rs](../../../third-party/h2/src/proto/streams/counts.rs#L120-L128)）已补齐 `MAX_RECV_EMPTY_DATA_FRAMES` 防御 `RUSTSEC-2026-0258`；`actix-web 4.18.2`、`rustls 0.23.46`、`aws-lc-sys 0.46.0` 已覆盖相应 2026 RustSec 公告。

---

## 5. 分优先级修复路线图

| 阶段 | 时间窗口 | 目标项 | 核心交付与验收门禁 |
|---|---|---|---|
| **P0：紧急止血（阻断上线）** | 立即（1–3 天） | `CRIT-01`（RBAC 收紧 + 禁用未验签 probe/install）、`CRIT-02`（切 `panic = 'unwind'`）、`CRIT-03`（修复 CORS `.unwrap()` 与默认策略）、`HIGH-02`（`hostapd.conf` 字符白名单）、`HIGH-03`（SSRF 三重修复） | 1) 增加回归测试：非 ASCII `Origin`、CRLF AP 配置、3xx/`::ffff:127.0.0.1` SSRF、只读账号调 `/probe` 均稳定返回 4xx 且进程不崩；<br>2) Release 构建下实测注入 panic 验证 `catch_unwind` 与 `complete_operation` 真实生效。 |
| **P1：高危清零与供应链同步** | 1–2 周 | `HIGH-01`（升级 `third-party/actix-http >= 3.21.2`）、`HIGH-04`（配置热更新返回真实激活结果 + 失败回滚/保留旧态 + 修复 `OnceLock` 隔离）、`HIGH-05`（支持禁用明文 HTTP + `/metrics` 独立监听或认证）、`HIGH-06`（按 IP + `(IP, user)` 分层限流） | 1) CI 接入 `cargo audit` 与 Keep-Alive Slowloris / 大窗口 Brotli 负例测试；<br>2) 模拟 PLC 断网热更新验证旧通道不静默失联或 API 明确返回激活失败；<br>3) 单 IP 暴力攻击测试下另一 IP 的管理员仍可正常登录。 |
| **P2：中低危加固与架构演进** | 2–6 周 | `MED-01`（Collector 释放写锁再 join）、`MED-02`（`NativeImageRegistry` 迁出 `/tmp`）、`MED-03`（会话热缓存 + SQLite 模式评估）、`MED-04`（OPC UA 无安全端点禁写 + 去 `panic!`）、`MED-05`（JWT/密码全链路 `Zeroizing`）、`MED-06`（macOS CLI 参数校验与日志脱敏）、`LOW-01/02/03` | 1) 在 `/tmp` 挂载 `noexec` 的容器环境跑通全插件加载 E2E；<br>2) 新增路由与 RBAC 规则 1:1 对账单测；<br>3) 制定插件进程化隔离 + Ed25519 制品签名方案（根治 `CRIT-01` 长期形态）。 |

---

## 6. 需要用户拍板的安全与可靠性策略问题

1. **插件安全模型与隔离路线（关联 `CRIT-01`、`CRIT-02`）**：
   - **选项 A（高安全工业级，推荐）**：强制实行**插件数字签名验签** + 改造 `probe` 为静态节解析/无特权沙箱子进程 + 中长期将第三方/自定义插件迁至**独立进程隔离（Out-of-Process）**；同时将 `[profile.release]` 切换为 `panic = 'unwind'`。
   - **选项 B（轻量过渡态）**：立刻收紧 `/probe` 和 `/install` 为 `SYSTEM_ADMIN` 专属、切换 `panic = 'unwind'`，并允许通过启动配置开关（默认关闭）控制是否允许加载未签名自定义 `.so`。
   - **需拍板**：生产发行版是否强制要求自定义驱动/插件具备数字签名，以及是否立项插件进程化隔离？

2. **Web 管理面明文 HTTP 与 `/metrics` 暴露策略（关联 `HIGH-05`、`CRIT-03`）**：
   - 当配置了 `[web.tls]` 时，是否**默认彻底关闭明文 HTTP `5678` 端口**（或仅允许 308 跳转 HTTPS）？
   - `/metrics` 端点是否迁移至独立的可配置内部端口（默认绑定 `127.0.0.1`），还是保留在业务端口但强制要求静态 Scrape Token / RBAC 认证？
   - 默认 `gateway.toml` 的 CORS 是否立刻切为**严格同源（拒绝跨站）**？

3. **配置热更新激活失败的工业现场行为（关联 `HIGH-04`）**：
   - 当 DB 提交新配置后，若新通道驱动启动超时或连接失败，系统应该：
     - **策略 A（高可用优先）**：在激活新配置前不停止旧实例（双实例预检或失败自动回滚 DB+运行态至上一稳定版本），保证产线零中断；
     - **策略 B（强一致优先）**：保持当前“立即撤回旧配置”语义防止按旧参数误采/误控，但必须向调用方返回明确失败状态码（而非 `200 OK`）并触发高优先级告警。

4. **SQLite 持久性 vs 并发吞吐取舍（关联 `MED-03`）**：
   - 当前强制 `DELETE + EXTRA` 以换取极端断电一致性，但在高频控制审计与大配置写入时会阻塞所有并发 API 认证查询。是否同意为 `auth_session` 引入带即时吊销穿透的内存缓存，并评估在本地文件系统支持 `WAL + synchronous = FULL` 模式？

5. **北向 OPC UA Server 无安全端点的写控制权限（关联 `MED-04`）**：
   - 当运维开启 `allow_no_security_endpoint = true` 兼容无证书旧客户端时，是否**一律禁止匿名明文通道执行 `Write` 控制下发**（仅开放只读遥测），还是保留单独的危险开关允许显式放开？
