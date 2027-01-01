# `ng-gateway` 十维度全景深度架构审计总览与重构蓝图

> **审计基准**：`main` 分支（`105215e9`），只读全量代码扫描 + 行业标杆与上游生态线上调研。
> **核心原则**：零妥协架构视角——不考虑最小变更、最小侵入、最小工作量、向前兼容或 `re-export` 兼容壳；以**高质量、极致性能、业务完整闭环、语义精准、业界最佳实践**为唯一准绳，实事求是区分“真精华”与“真病灶”。

---

## 一、十份独立专项审计报告导航总表

每个维度均由独立子代理完成深度代码剖析、量化统计与线上资料调研，产出的 10 份独立详细报告（合计 **5,271 行 / 1,070 处精确源码定位链接**）如下：

| # | 审计维度 | 详细审计与整改报告 | 健康评级 | 一句话核心定性 | 预期核心收益 |
|---|---|---|---|---|---|
| 1 | **代码质量与工程范式** | [01-code-quality-and-paradigms.md](../reports/01-code-quality-and-paradigms.md) | 🟠 需重构 | 90.3% 文档覆盖与零 panic 纪律佳，但 31 条教条规则催生 5,742 次方言与 `SyncMutex` 异义地雷，workspace lints 仅配 2 条，7 套锁混战，`async_trait` 白交堆税 | 升级 Rust 2024、废教条换标准 Clippy、消灭 66 个单实现 `async_trait` 与 `maitake` 用户态自旋锁 |
| 2 | **过度设计** | [02-over-engineering.md](../reports/02-over-engineering.md) | 🔴 严重 | 全仓膨胀至 233 万行 Rust，真正核心协议与驱动仅占首方 26.6%；离线工程软件、19k OS 网络引擎、35k ABI v5 胶水、4.7k 静态 UI 托管、52 文件测量宏肿瘤严重挤占主体 | 首方代码 ↓69%–76%（903k → ~220–280k）、Crate 52 → 12–16、SQLite 表 73 → 12–15 |
| 3 | **过度测试 / 验收 / CI / 摘要校验** | [03-over-testing-verification-and-ci.md](../reports/03-over-testing-verification-and-ci.md) | 🔴 极严重 | `xtask`（169.4k LOC）压过 `core` 本体，近 25 次提交 **80%** 在修验证工具；30.5k 自造准编译器、376 项路径注册、11 版浏览器清单链、360m `strace` 容器、PR 5 小时门禁 | `xtask` 暴瘦 96%（169k → ~4.6k）、清空 124.6 MB 历史哈希堆、PR CI 从 5h 压至 **5–10 分钟** |
| 4 | **强类型与魔法值** | [04-strong-typing-and-magic-values.md](../reports/04-strong-typing-and-magic-values.md) | 🟠 需治理 | `models/identity.rs` 示范极佳但成“孤岛”（Web/Contracts 0% 采用、645+ 裸 ID 残留）；PATCH 存在现网 Serde 缺陷；2,299 处 `Value`/392 处 `.get("...")` 违背本仓规范 | 全链路强类型 ID/Duration/PATCH 贯通，消灭 86 个多 bool / 93 个多 Option 非法状态与 4 份枚举拷贝 |
| 5 | **SeaORM 最佳实践** | [05-seaorm-best-practices.md](../reports/05-seaorm-best-practices.md) | 🔴 严重 | 名义 SeaORM 2.0，实质 64.3% 仓储生产行手写 SQL/SQLx 旁路、76.7% 表无 Entity；145 触发器 + `EXPECTED_SCHEMA_HASH` 锁死现场升级；连接池 5 秒强杀 + `DELETE+EXTRA` | 删除 `sea-orm`/`sqlx-sqlite` 2 个 fork、重写 6.2k 旁路读代码、接入 `sea-orm-migration` + WAL |
| 6 | **南北向驱动与工业协议栈** | [06-southward-northward-drivers-and-protocols.md](../reports/06-southward-northward-drivers-and-protocols.md) | 🟠 良莠并存 | 协议核心扎实（IEC104/S7/ValueCodec 标杆），但存在 Modbus 拒 `8N1`/`CDAB` 字符串倒序、OPC UA 单点错整通道死循环、RS-485 单表超时毁总线、缺通用 MQTT v5/Protobuf 与死区 | 修复现场 P0 互操作硬伤、统一传输层与 Macro 元数据、补齐 MQTT v5/Sparkplug B/Protobuf 与死区 |
| 7 | **极致性能** | [07-extreme-performance.md](../reports/07-extreme-performance.md) | 🔴 严重受阻 | 底层位图/槽位设计用心，但被热路径逐点 `serde_json::to_writer` 伪测长、单 `Forwarder` 串行、15 套 `plugin_worker_threads=1` 运行时、11.3KB CoW 写放大、`LatestDelivery` 大锁+8ms 退避严重卡死 | 消除伪测长/FFI 税/单核瓶颈/CAS 乒乓，目标端到端 100k–500k+ pts/s 吞吐提升 **5–10×**、延迟降级 |
| 8 | **潜在风险与隐藏 Bug** | [08-potential-risks-and-bugs.md](../reports/08-potential-risks-and-bugs.md) | 🔴 高危 | 确认 **3 Critical + 6 High + 6 Medium + 3 Low**：只读 `/probe` 原地 RCE、Release `panic='abort'` 致 129 处 `catch_unwind` 全失效、CORS 1 包 SIGABRT、`actix-http` 3 个 2026 CVE、AP 配置 CRLF 注入、SSRF 三重绕过、热更新吞错返 200 | 立刻止血 RCE/DoS/CVE/静默断采，重建可信安全边界与故障隔离 |
| 9 | **大量第三方维护分支** | [09-third-party-forks.md](../reports/09-third-party-forks.md) | 🔴 极高危 | 29 个 Fork 合计 **142.9 万行 Rust（占全仓 61.3%）**；11 个反向依赖首方 Crate；**DNP3 专有非商用许可证混入 Apache-2.0 公开仓（法务红线）**；冻结 `aws-lc-rs` 错失 `CVE-2026-134056` | Fork 从 **29 → 0–2 个**，削减 **>140 万行**体外代码，恢复安全补丁通道与合规 |
| 10 | **准入 / 配额 / 计费 / 生命周期** | [10-admission-quota-accounting-lifecycle.md](../reports/10-admission-quota-accounting-lifecycle.md) | 🔴 极严重 | 专职 7.4 万行代码 + 32 套/112 键/160+ 路由配额控制台 + 10+ 底层 Fork，却漏配 systemd `MemoryMax` 与 SQLite `max_page_count`；1s 刷盘 `DELETE+EXTRA` 年写 3,153 万次成 eMMC 闪存杀手 | 废止微字节计费帝国，落地“五层正交防护”（边界硬限+有界队列+SQLite PRAGMA+cgroup/jemalloc+结构化生命周期） |

---

## 二、全仓量化基线（跨维度口径统一核对）

| 指标维度 | 现网精确盘点（已跨报告核验统一口径） | 说明与口径备注 |
|---|---|---|
| **仓库 Rust 总代码量** | **~2,331,900 LOC**（首方 902,908–903,005 + 第三方 1,428,961） | 第三方 Fork 代码量占全仓 Rust **61.3%**，已反超首方本体 |
| **首方 Rust 结构占比** | 产品生产 **449,944 LOC (49.8%)** vs 测试+`xtask`+bench **452,964 LOC (50.2%)** | 其中 `ng-gateway-xtask` 独占 **169,406 LOC**（503 文件），超过 `ng-gateway-core`（150.5k） |
| **首方业务护城河占比** | 6 协议 + 10 南向 + 4 北向 = **~240k LOC**（仅占首方 **26.6%**） | 单 IEC 61850（协议+驱动+工程）即占 **105.5k LOC**；`collector+collection` 仅 1,541 行 |
| **Workspace Crate 数量** | 首方 **52** 个（含南/北/协议/工程/xtask）+ `third-party/` **29** 个目录 | 11 个第三方目录反向 `path` 依赖首方 `ng-gateway-{runtime,compression,pki}` |
| **SQLite Schema 规模** | **73 张表**（16 SeaQuery + 57 原始 SQL；56 张无 Entity）+ **131 静态 / 145 总触发器** | 强制 `DELETE + synchronous=EXTRA` + 5 秒销毁连接 + `EXPECTED_SCHEMA_HASH` 冻结 |
| **CI 与验证资产** | Workflow **1,621 行** + `verification/` **132.2 MB**（含 101 历史目录 / **383,494 条 SHA-256**） | 最近 25 次提交 **80% (20/25)** 在修验证/CI；PR 单机 5 小时；完整资格 >100 机时 |
| **配置与配额膨胀** | `gateway.toml` **154/195 键（79%）** 为配额参数；**32** 个 `QuotaKey` / **112** 前端键 / **160+** 路由 | 前端配额控制台独占 **15,202 LOC**；但 systemd 与 SQLite 硬内存/磁盘上限反而缺失 |

---

## 三、跨维度“四大系统级根因”因果图谱

十个独立维度并非十堆孤立问题，深度交叉印证后发现，全仓 **80%+ 的痛苦、膨胀、性能瓶颈与安全债务**，均源于**四个深层架构总病灶**的连锁引爆：

```mermaid
flowchart TD
    R1["病灶 1：应用层逐字节微记账帝国<br/>(ByteBudget / ByteLease / 32套配额)"]
    R2["病灶 2：区块链化防自篡改验收<br/>(169k xtask / 31教条规则 / 38万SHA-256)"]
    R3["病灶 3：14个内置驱动强上 C ABI v5 cdylib<br/>+ Release panic=abort 冲突"]
    R4["病灶 4：边缘网关产品边界失控<br/>(离线工程软件+OS网络管理塞入运行时)"]

    R1 --> E1["20+ 底层 Fork & 11 反向依赖<br/>(tokio/actix/h2/sqlx/sea-orm/opcua)<br/>锁死版本暴露 2026 CVE"]
    R1 --> E2["6,270行绕过SeaORM手写SQLx<br/>145触发器 + 1s刷盘闪存杀手"]
    R1 --> E3["热路径逐点JSON伪测长<br/>全局CAS乒乓 + 2,807行手写Web解码"]

    R2 --> E4["PR 5小时 / 资格100+机时<br/>近25次提交80%为验证打工"]
    R2 --> E5["5,742次方言 & SyncMutex地雷<br/>EXPECTED_SCHEMA_HASH锁死现场升级"]
    R2 --> E6["52个生产文件穿孔测量宏<br/>硬编码测试点名 & 26MB预分配"]

    R3 --> E7["35k FFI胶水 + 15套单线程Runtime<br/>47-127MB重复代码 + dladdr锁"]
    R3 --> E8["CRIT-01: 只读/probe原地RCE<br/>CRIT-02: 129处catch_unwind全失效"]

    R4 --> E9["105k IEC61850 + 启动18次XSD子进程<br/>19k OS网络管理(含CRLF注入高危洞)"]
    R4 --> E10["挤压核心精力导致基础硬伤:<br/>Modbus 8N1拒配 / OPC UA单点崩通道<br/>CORS 1包宕机 / 缺MQTT v5与死区"]
```

### 跨维度观点冲突的统一裁决
- **关于 `ByteBudget`/`ng-gateway-plugin-runtime`**：维度 1 从局部代码整洁度出发提出可选项“是否抽公共 `ng-gateway-admission` 统一 `sdk`/`runtime` 双份 `ByteBudget`”；但维度 2、5、7、9、10 的跨层证据压倒性地证明：**正是 `ByteBudget` 逐字节微记账本身毒化了 11+ 个第三方 Fork、6.2k 行 SQLx 旁路、7.4 万行配额代码和热路径性能**。**统一推荐方案**：直接**废止应用层逐字节微记账**（同步删除 `ng-gateway-plugin-runtime` 及全部相关 Fork），改用“五层正交防护”（见维度 10）。
- **关于 `panic = 'abort'` 与插件架构**：维度 8 指出 Release `panic = 'abort'` 令全仓 129 处 `catch_unwind` 全成死代码；维度 2、6、7 共同指出内置 14 个驱动/插件强走 `cdylib` 带来 35k FFI 胶水、15 套单线程 Runtime 与原地 RCE。**统一推荐方案**：① 14 个内置驱动/插件**改为静态编译直连主 Runtime**（一举消灭 FFI 税、15 套 Runtime 与内部 ABI 负担）；② Release `Cargo.toml` 切回 **`panic = 'unwind'` + `opt-level = 3`**（让内部任务隔离与 `catch_unwind` 真实生效，体积因去除 47–127MB 重复 `.so` 反而大幅缩小）；③ 未来外部闭源第三方插件改走**独立子进程 gRPC over UDS（或 Wasm Component）**，彻底根绝进程内 RCE 与内存破坏。

---

## 四、P0 紧急止血清单（无需等大重构，必须优先排雷的 10 颗实弹炸弹）

> [!CAUTION]
> 以下 10 项为当前 `main` 分支已实证存在的**法务红线、远程可利用安全漏洞、生产静默断采或硬件损毁缺陷**，无论后续大重构节奏如何，均建议作为 **Wave 0** 立即修复：

| 编号 | 类别 | 精确代码定位 | 真实危害 | 根治动作 |
|---|---|---|---|---|
| **B-01** | 法务红线 | [`third-party/dnp3/LICENSE.txt`](../../../third-party/dnp3/LICENSE.txt) | Step Function I/O 专有非商用源码（禁商用/禁再分发）直接混入 `Apache-2.0` 公开仓 | 立即移出公开仓（撤至私有商业插件或替换洁净室开源实现） |
| **B-02** | CRIT-01 RCE | [`ng-gateway-web/src/api/boot/driver/mod.rs#L152-L158`](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L152-L158)、[`plugin/mod.rs#L163-L169`](../../../ng-gateway-web/src/api/boot/plugin/mod.rs#L163-L169) | 只读权限账号调 `/probe` 上传 `.so/.dylib` 触发宿主 `dlopen` 执行构造器实现原地 RCE，且 64 次打满永久配额 | 权限立刻升格 `SYSTEM_ADMIN` + 禁止宿主 `dlopen` 探测（改静态 ELF/Mach-O 节解析或无权子进程） |
| **B-03** | CRIT-03 DoS | [`ng-gateway-web/src/middleware/cors.rs#L8-L22`](../../../ng-gateway-web/src/middleware/cors.rs#L8-L22) | `Whitelist` 模式 `origin.to_str().unwrap()` 在 `panic='abort'` 下单包非 ASCII `Origin` 直接 SIGABRT 宕机；默认 `AllowAll` 反射凭证 | 移除 `.unwrap()` 改为 `ok()` 匹配；默认 CORS 改同源/显式白名单 |
| **B-04** | CRIT-02 隔离失效 | [`Cargo.toml#L640`](../../../Cargo.toml#L640) | Release `panic = 'abort'` 使 129 处 `catch_unwind`（控制终态、吊销围栏、SQLite 提交未知、FFI）全部沦为死代码 | 切回 `panic = 'unwind'`（并配合 Wave 2 静态编译缩包） |
| **B-05** | 2026 CVE 群 | [`third-party/actix-http`](../../../third-party/actix-http/Cargo.toml)、[`third-party/aws-lc-rs`](../../../third-party/aws-lc-rs/Cargo.toml) | `actix-http 3.20.1` 确认存在 3 个 2026 RustSec（Slowloris / 1GiB Brotli OOM / Request Smuggling）；`aws-lc-rs 1.18.2` 错失 `CVE-2026-134056` | 解冻回归上游 `aws-lc-rs >= 1.20.0`（废弃/隔离弱 RSA），升级 `actix-http >= 3.21.2` 或迁 `axum` |
| **B-06** | HIGH-02/03 注入&SSRF | [`network/platform/linux.rs#L3807-L3869`](../../../ng-gateway-core/src/network/platform/linux.rs#L3807-L3869)、[`net_debug/target.rs#L11-L88`](../../../ng-gateway-web/src/api/boot/net_debug/target.rs#L11-L88) | `PUT /api/network/ap` 缺 `\r\n` 校验可向 root `hostapd.conf` 任意注指令；`net-debug` 存在 3xx/IPv4-mapped IPv6/DNS Rebinding 三重 SSRF 绕过 | AP 字段严格白名单字符集；`net-debug` 禁自动重定向、`to_ipv4_mapped()` 检查并绑定解析 IP |
| **B-07** | HIGH-04 静默断采 | [`ng-gateway-core/src/configuration/mod.rs#L644-L655`](../../../ng-gateway-core/src/configuration/mod.rs#L644-L655) | 热更新提交 DB 后先杀旧通道，新通道 `activate` 失败却静默吞错返 `200 OK` 且不回滚 | 显式传播激活错误，失败时自动恢复旧通道或返回非 2xx 明确告警 |
| **B-08** | 硬件闪存杀手 | [`ng-gateway-core/src/northward/alarm_monitor.rs`](../../../ng-gateway-core/src/northward/alarm_monitor.rs)、[`ng-gateway-storage/src/sql/sqlite.rs#L134-L144`](../../../ng-gateway-storage/src/sql/sqlite.rs#L134-L144)、[`settings.rs#L3546-L3552`](../../../ng-gateway-domain/src/settings.rs#L3546-L3552) | 空闲每 1 秒读盘验哈希 + `DELETE+EXTRA` 全 `fsync` 写库（年写 3,153 万次毁 eMMC）；连接池 5 秒强杀清空 Page Cache | 立即停掉 1s 写库告警循环改内存态；`max_lifetime` 改常驻/小时级；切 WAL 模式 + 配 `PRAGMA max_page_count`/`cache_size` |
| **B-09** | 现场协议硬伤 | [`modbus/types.rs#L104-L115`](../../../ng-gateway-southward/modbus/src/types.rs#L104-L115)、[`value_codec.rs#L118-L127`](../../../ng-gateway-southward/modbus/src/value_codec.rs#L118-L127)、[`opcua/subscribe/mod.rs#L455-L466`](../../../ng-gateway-southward/opcua/src/subscribe/mod.rs#L455-L466) | Modbus RTU 拒 `8N1`、字符串误用 `word_order` 倒序；OPC UA 任一坏点致整通道初始化死循环；RS-485 单表超时毁全总线；EtherNet/IP 锁死 504B | 放行 `8N1`、字符串免字序反转、OPC UA 按点部分成功与坏点降级、RS-485 按帧容错隔离 |
| **B-10** | 暴露面 & 锁死 | [`ng-gateway-web/src/lib.rs#L676-L725`](../../../ng-gateway-web/src/lib.rs#L676-L725)、[`auth/rate.rs#L61-L101`](../../../ng-gateway-core/src/auth/rate.rs#L61-L101)、[`UpdateRole/Driver/App`](../../../ng-gateway-domain/src/role.rs) | TLS 下强制暴露明文 `0.0.0.0:5678` + 裸奔 `/metrics`；登录限流无 IP 隔离致 1 包/30s 永久锁死管理员；PATCH `Option<Option<T>>` 缺 `double_option` 混淆 null/缺省 | TLS 开启可禁/跳转 HTTP、`/metrics` 移内网口或加认证、登录限流加 `(ip, username)` 桶、修复 PATCH 反序列化 |

---

## 五、零妥协五阶段破坏式重构总路线图（严格按解锁依赖排序）

> [!IMPORTANT]
> **执行顺序至关重要！** 绝对不能在保留 `169k xtask` 和 `ByteBudget` 帝国的情况下直接去改 SeaORM、性能或协议代码——否则每改 1 行都会被 31 条规则、376 项路径注册表、38 万条 SHA-256 与 11 个反向依赖 Fork 死死卡住。正确顺序是**先拆枷锁，再卸载体外代码，再重塑架构与极致性能**。

```mermaid
flowchart LR
    W0["Wave 0 (1周)<br/>安全与合规止血"] --> W1["Wave 1 (1-2周)<br/>拆除验收枷锁与教条"]
    W1 --> W2["Wave 2 (2-4周)<br/>废止微字节计费<br/>卸载20+ Fork"]
    W2 --> W3["Wave 3 (3-5周)<br/>架构瘦身: 静态驱动<br/>SeaORM 2.0 + 强类型"]
    W3 --> W4["Wave 4 (3-4周)<br/>极致性能重构<br/>协议闭环升级"]
```

### Wave 0：P0 安全、法务与闪存紧急止血（第 1 周）
- 完成第四节 **B-01 ~ B-10** 全部 10 项高危修复；立刻给 `systemd`/`Helm` 补齐真实 `MemoryHigh`/`MemoryMax`/`TasksMax`，给 SQLite 补齐 `PRAGMA max_page_count`/`cache_size`/`mmap_size=0`。

### Wave 1：拆除“区块链化验收枷锁”与教条规则，恢复研发生产力（第 2–3 周）
- **砍掉 `ng-gateway-xtask` 96% 冗余代码**（169.4k → ~4.6k LOC）：删除 30.5k 准编译器（`architecture/` + `semantic/` + `rustc-audit`）、376 项路径注册表（`verify/cases/`）、11 版 `browser-cases.v1..v11.json` 链、360m `strace` 隔离容器、31.7k AB/BA 热锁框架、124.6 MB 历史 `results/` 堆砌与 `docs/archive/governance/`。
- **落地现代 Rust 标准门禁（<150 行配置）**：启用 Rust 2024 Edition + `resolver = "3"`、完整 `[workspace.lints]`（`unwrap_used`/`expect_used`/`panic`/`await_holding_lock`/`unsafe_op_in_unsafe_fn`）、`clippy.toml`、`deny.toml`（`cargo-deny` 自动拦截 DNP3 类许可证红线与 RustSec CVE！）、`.config/nextest.toml`、`sccache` + `lld`。
- **废除 `RS001`/`RS004`/`RS006`/`RS008`**：逐步清理 5,742 次方言别名与 `SyncMutex` 认知地雷，恢复 `#[expect]` 与 `#[inline]`；清理 52 个生产文件的 `#[cfg(ng_measurement)]` 与测试点名硬编码。
- **重建三层 CI**：`ci-pr.yml`（5–10 分钟）、`ci-nightly.yml`（30–45 分钟，含预构 Docker 真实协议对端互操作与精选 Playwright E2E）、`release.yml`（多平台原生构建 + 原生 SLSA Provenance + CycloneDX SBOM）。

### Wave 2：废止“逐字节微记账帝国”与一次性卸载 20+ 第三方 Fork（第 4–7 周）
- **废止 `ByteBudget` / `ByteLease` / `DataLease` 全链路记账**：移除 32 套 / 112 键配额控制台与 15k LOC 前端配额页（收敛为 1 页真实 OS/jemalloc/队列水位监控 + ≤10 个运维硬上限）、移除 2,807 行手写 Web Decode 宏、移除 1,688 行写库告警引擎、移除 `ng-gateway-compression` 与 `ng-gateway-plugin-runtime`。
- **五层正交防护就位**：① 入口体量/并发 Semaphore；② 数据面固定容量有界队列+背压/最新值覆盖；③ SQLite `max_page_count` + 周期清理；④ Linux cgroups v2 `MemoryMax` + `jemalloc` 调优与实时水位软熔断；⑤ `CancellationToken` + `TaskTracker` + `ProcessDeadline`。
- **大规模撤除 `third-party/` Fork（29 → ≤6，最终 0–2）**：
  - 立即回归 crates.io 上游：`tokio`、`sea-orm`、`sqlx-sqlite`、`triomphe`、`futures-intrusive`、`flate2`、`http_02`、`actix-http`、`actix-server`、`h2`（若同步迁 `axum 0.8 + hyper 1.x` 则彻底告别 `http 0.2`/`h2 0.3` 历史分裂）、`aws-lc-rs`、`pkcs5`、`scrypt`、`sfio-rustls-config`、全部 7 个纯污染 `async-opcua-*` crate（并推进至上游 `async-opcua 0.20.1`），替换 `jmespath` 与解决 `dnp3` 合规。
  - 仅剩极少真实协议补丁（`async-opcua-{core,client,server}`、`pulsar`、`rust-ethernet-ip*`）向上游提 PR 并设 6 个月退场期。

### Wave 3：系统架构大瘦身——内置驱动静态化、SeaORM 2.0 贯通与强类型统一（第 8–12 周）
- **14 个内置驱动/插件改静态编译 + Cargo Feature 裁剪**：删除 ~35k LOC C ABI v5 胶水与 `ng-gateway-native` 内部负担；彻底消灭 15 套独立 Tokio Runtime 与 47–127 MB 重复代码段；将 Excel 读写引擎从 SDK 剥离出驱动链；外部第三方扩展改走**进程外 gRPC over UDS**（天然崩溃隔离与无 RCE 风险）。
- **Crate 与分层大收敛（52 → ~14–18 个）**：合并空壳 `ng-gateway-error`/`utils`/`plugin-wire`/`ui-artifact`/`ui-manifest`；简化 `domain` ↔ `contracts` ↔ `models` 重复镜像（消除 58 个双胞胎类型与 4 份 `OsType`/`Status` 拷贝）；把 86 个单实现 Port 收敛为领域聚合接口；静态 UI 交付用 `rust-embed` + `actix-files`/`tower-http` ≤120 行重写；将 19k LOC 宿主机网络/AP 引擎拆出为独立 Linux 伴生工具；将 IEC 61850 离线 XSD/NSD 编译校验从网关启动与运行时彻底剥离；日常 CRUD 废除强制两阶段审批与 `retained_driver_fields`，改为原子事务热生效 + 轻量配置快照一键回滚。
- **SeaORM 2.0 与数据库彻底现代化**：引入独立 `ng-gateway-migration`（`sea-orm-migration`）废除 `EXPECTED_SCHEMA_HASH`；为剩余核心业务表补齐 SeaORM 2.0 `#[sea_orm::model]` Entity，把 SQLite 从 73 表 / 145 触发器收敛至 **~15 张干净核心表 / ~0–5 触发器**；重写 6,270 行 SQLx 旁路读代码与 7 处 `INDEXED BY`；全写事务统一 `SqliteTransactionMode::Immediate`；消除 `auth_identity` 等处 N+1。
- **全链路强类型与并发原语统一**：推广 `models/identity.rs` 的 `ChannelId`/`DeviceId`/`PointId`/`AppId` + 补齐 `DriverId`/`PluginId`/`UserId`/`RoleId`/`SessionId` 直达 SeaORM (`DeriveValueType`) 与 Web 契约；统一 `Patch<T>`/`NullablePatch<T>`；替换 86 个多 bool / 93 个多 Option 结构体为 Tagged Enum；统一锁原语为 `parking_lot` + `tokio::sync` + `arc-swap` + `dashmap`（清退 `maitake_sync::Spinlock`）；数据面 `SouthwardHandle`/`NorthwardHandle`/`Connector` 脱离 `#[async_trait]` 改用原生 AFIT。

### Wave 4：极致性能重构与南北向协议闭环升级（第 13–16 周）
- **热路径彻底去瓶颈（冲刺 100k–500k+ pts/s）**：
  - 彻底删除 `canonical_batch.rs` 逐点 `serde_json::to_writer` 伪测长与逐点 `Arc<CanonicalPointEntry>` 堆分配，改为列式紧凑批次 + 预估字节上界；
  - 将全网关单 `Forwarder` 拆分为按通道/分片并行扇出；
  - 瘦身 `NGValue`（48B → ≤24B，冷大值走 `Box`/arena）、分离 `PointSample` 热/冷字段（288B → ~48B 热记录）、重构状态存储（SoA + Seqlock 或 16 点紧凑页消除 900× 写放大）；
  - 重构 `LatestDelivery` 为无锁/分片队列，彻底消灭 `JoinSet::spawn` 每批建任务、`Uuid::new_v4()` 与 1–8ms `try_lock` 睡等；
  - `[profile.release]` 切换 `opt-level = 3` + LTO + PGO/BOLT，配置 `jemalloc` 容器参数；重写 `ng-gateway-bench` 覆盖全链路真实热路径。
- **南北向协议能力闭环**：
  - 增强 `ng-gateway-southward-transport`（统一 `TCP_NODELAY`/`SO_KEEPALIVE`/帧编解码/重连退避/共用 `Guarded<T>`，消灭 5 驱动复制粘贴）；
  - 引入过程宏派生 UI Metadata，消灭 9,873 行手写 `metadata.rs`；
  - 全驱动补齐**数值死区（Absolute/Percent Deadband）**与最小/最大上报间隔；
  - 新增**通用 `ng-plugin-mqtt`（MQTT v5 + 自定义 JSON/Protobuf + Sparkplug B 3.0）**；补齐 `opcua-server` 用户名密码/X.509 认证、`dnp3` 多从站与断连监听、EtherNet/IP Large Forward Open（4002B）、Modbus 真并发与 `0x02` 二分降级。

### 重构前后量化靶标对比

| 核心指标 | 重构前（现网） | 重构后（目标态） | 变化幅度 |
|---|---|---|---|
| **总 Rust 代码量（首方+第三方）** | **2,331,900 LOC** | **~250,000–300,000 LOC** | **↓ 87%–89%** |
| **第三方 Fork 目录数** | **29 个（142.9 万行）** | **0–2 个（<1 万行）** | **↓ 93%–100%** |
| **首方 Workspace Crate 数** | **52 个** | **~14–18 个** | **↓ 65%–73%** |
| **`ng-gateway-xtask` 规模** | **169,406 LOC + 132 MB 资产** | **~4,600 LOC** | **↓ 97%** |
| **SQLite 表 / 触发器** | **73 表 / 145 触发器** | **~15 表 / 0–5 触发器** | **↓ 80% / ↓ 97%** |
| **进程内 Tokio Runtime 数** | **15 套（内置驱动单核瓶颈）** | **1 套（全核共享）** | **↓ 93%** |
| **PR CI 反馈耗时** | **~5 小时（300m 配额）** | **5–10 分钟** | **↓ 97%** |
| **100k pts/s 端到端热路径** | 伪 JSON 测长 + 单核转发 + 1–8ms 锁睡等 | 静态直连 + 零伪测长 + 分片扇出 | **吞吐 ↑ 5–10×，p99 ↓ 1–2 个数量级** |

---

## 六、实事求是：设计非常到位、必须坚定保留的精华资产（“绝不倒掉的孩子”）

十个维度一致确认，本项目具备扎实的一线工业工程底蕴，以下模块**无需重写、只需剥离外部耦合后保留放大**：

1. **核心数据面数据结构与预编译思想**：`SlotValue`（≤24B 避 16B 对齐）、`SlotStateFlags(u16)` 位图、`DirtyQueue` 2 级摘要位图与 5 状态 FSM、`CompiledChannelPlan` 预编译采集计划、`CompiledUplinkPayload` / `CompiledRoutingTemplate` 预编译北向编码与零 `BTreeMap` 流式编码（`ng-gateway-northward-codec`）、`NGCollector` 信号量与结构化取消。
2. **工业协议核心实现**：`ValueCodec` + `IntegerTransform`（精确有理数变换与下发邻域唯一性校验防误写）、`SupervisorLoop` + `HandleCell` + `ControlBinding` 物理坐标防重入、`ng-proto-iec104` 状态机、`ng-proto-iec61850` BER `DecodeBudget` 与 SBO/BRCB EntryID、`ng-proto-s7` ReadVar 合并与字符串撕裂检测、`opcua-server` 质量位与失联状态映射、`thingsboard` 双泳道防饿死。
3. **进程韧性与工业安全基础**：独立 OS 线程死线守护（`ProcessDeadline`）、单向逆序关闭链（`ShutdownProgress`）、`sd_notify` 真活性探针、`InstalledRun` 异常退出感知、物理控制不可重放 `ControlSendPhase` 授权位、`InstallationLock` 文件锁、`SqliteWriter` 单写者与 `SqliteTransactionMode::Immediate`、**0 处 SQL/Entity 泄漏到上层的仓储边界**、参数化防 SQL 注入纪律、零同步锁跨 `.await` 纪律与 **90.3% Rustdoc 覆盖率**。
4. **强类型与验证标杆**：`ng-gateway-models/src/{identity.rs, generation.rs, change.rs, query.rs, value/range.rs}`、`ng-gateway-protocols/iec104` 的 `num_enum` + `bitfield-struct` 范式；真实第三方 C 协议对端互操作测试（`libmodbus`/`lib60870`/`libiec61850`/`open62541`/`snap7` + Mosquitto/Kafka/Pulsar）与 IEC 标准原文 `provenance.json`。

---

## 七、归并后的《待您拍板的 12 项核心战略决策清单》

已将 10 份报告中分散的 50+ 个开放问题去重、归并并按因果优先级排序为以下 **12 项关键决策**，您的裁决将直接锁定后续重构方案边界：

### A. 底层哲学与供应链（决定 80% 瘦身空间）
1. **彻底废止应用层逐字节微记账（`ByteBudget`/`ByteLease`/`DataLease`）与 UC-35 32 套配额控制台？**
   - **推荐**：**完全废止**，改为“五层正交防护”（入口限额 + 固定有界队列 + SQLite `max_page_count` + cgroups v2/jemalloc 真实水位 + 1 页精简监控与 ≤10 个运维旋钮）。此项一票解锁 **20+ 第三方 Fork 回归上游**、删 6.2k SQLx 旁路读与 7.4 万行代码。
2. **外部合规与签收要求：169k `xtask`、360m `strace` 容器与 12 份终态回执是否为外部客户/审厂强制合同要求？**
   - **推荐**：若非强制审厂合同要求，**全面裁撤**自研准编译器、历史哈希链与热锁阻断门禁，切换为业界标准 **`[workspace.lints]` + `cargo-deny` + `nextest` + `sccache` + GitHub 原生 SLSA Provenance / CycloneDX SBOM**（保留真实 C 协议对端互操作与核心回归测试）。
3. **DNP3 专有许可证合规与 `aws-lc-rs` 弱加密策略？**
   - **DNP3 选项**：(a) 移出 Apache-2.0 公开仓至私有商业插件仓；(b) 洁净室替换开源实现或暂移除。
   - **OPC UA `Basic128Rsa15` 选项**：**(推荐) 直接废弃 1024-bit RSA/SHA-1**，立即解冻 `aws-lc-rs` 升至 `>= 1.20.0`；若现场必须保留兼容老设备，仅在独立可选 feature 中用纯 Rust `rsa` crate 隔离，绝不 patch 全局 TLS/JWT 密码库。
4. **Web 框架演进：升级至 `axum 0.8 + hyper 1.x` 还是留守上游原生 `actix-web`？**
   - **推荐**：直接迁至 **`axum 0.8 + tower-http + hyper 1.x + http 1.x + h2 0.4`**（一次性消除 5 个 Web/HTTP/压缩 Fork 与 `http 0.2`/`h2 0.3` 双版本分裂与 CVE 滞后）；若暂留 Actix，则必须卸载本地 Fork 并升级至 `actix-http >= 3.21.2`。

### B. 插件架构、编译与产品边界
5. **14 个内置驱动/插件是否彻底放弃 C ABI v5 `cdylib`，改为静态编译 + Cargo Feature 裁剪？**
   - **推荐**：**改为静态编译**（立减 ~35k LOC FFI 胶水、15 套 Runtime 与 47–127 MB 重复 `.so` 体积）；若未来需要支持外部闭源第三方插件，更倾向 **(推荐) 独立子进程 gRPC over UDS**（天然防 RCE 与防崩宿主）还是 **Wasm Component**？
6. **核心商业场景定位与大块边缘外围功能边界？**
   - **IEC 61850（105.5k LOC）**：电力自动化是否为当前核心商业主战场？无论是否核心，都强烈建议**将离线严格 XSD 1.0/1.1 校验（启动自 fork 18 次探针）和 20k NSD 编译器移出网关运行时**，运行时仅做实用容错 SCL 解析。
   - **宿主机网络/AP 管理（19k LOC）**：是否从 `ng-gateway-core` 拆出为独立 Linux 伴生工具（并砍掉 macOS 适配与手写文件事务引擎）？
   - **配置生效与控制核验**：日常 CRUD 是否废除强制两阶段审批与 `retained_driver_fields`，改为**直接原子提交热生效 + 轻量快照一键回滚**？控制链路是否收敛为“RBAC + `RequestId` 幂等 + 目标互斥 + 原生 SBO + 超时 + 单张审计表”，砍掉事后被动窗口核验与持久化反馈守护？

### C. 数据层、强类型与 API 演进
7. **数据库定位与持久化策略？**
   - **后端范围**：永久仅定位 **SQLite 嵌入式单机**，还是未来需支持 **PostgreSQL / MySQL**？
   - **日志与落盘**：是否从 `DELETE + EXTRA` 切换为 **`WAL + synchronous = NORMAL`**（最佳闪存寿命与性能）或 **`WAL + FULL`**（兼顾极端掉电零丢失与读写并发），并废除 `EXPECTED_SCHEMA_HASH` 接入标准 **`sea-orm-migration`** 以支持工业现场平滑原地升级？
8. **REST / UI Wire 破坏式清理范围？**
   - 是否允许直接破坏式同步更新 `ng-gateway-ui` TypeScript 契约（不留兼容字段）：① 统一 `SCREAMING_SNAKE_CASE` `ErrorCode`；② `CollectionMode`/`WifiStaStatus`/`ApStatus` 改 Tagged Enum；③ 统一 32 字节摘要小写 hex 编码；④ `ng-gateway-models` 增加可选 `sea-orm` feature 使强类型 ID 直通实体层？

### D. 协议闭环、极致性能与安全基线
9. **北向通用 MQTT v5 / Sparkplug B 与 Protobuf 规划？**
   - 是否新增通用 `ng-plugin-mqtt`（支持 MQTT v5 + 轻量标量 JSON / 自定义 Protobuf + Sparkplug B 3.0）？若支持 Protobuf，`.proto` Schema 是由网关主导定义还是对齐 `ng` 平台既有协议？高频遥测是否默认提供轻量标量负载（仅投运/调试开启完整 15 字段 `PointSample` 溯源）？
10. **极致性能权衡（体积 vs 速度、状态存储模型）？**
    - Release Profile 是否切换为 **`opt-level = 3` + `panic = 'unwind'` + LTO（+ PGO/BOLT）**？（配合内置驱动静态化，整体安装包体积不增反降）
    - 南向状态存储更倾向 **(推荐) 零拷贝 SoA + Per-Slot Seqlock**（极致性能、0 分配、内存降 5×），还是保留强跨点原子快照语义的 **16 点精简 CoW 页**？
11. **安全基线收紧策略？**
    - 开启 TLS 时是否默认禁用明文 HTTP `5678`（或仅 308 跳转）？`/metrics` 移至独立内网监听口（如 `127.0.0.1:9090`）还是增加鉴权？OPC UA Server 开启无安全端点时是否强制只读禁止匿名物理 `Write`？配置热更新激活失败时倾向**自动回滚恢复旧通道**还是**立即报错停采**？
12. **纯 Rust 零 C 依赖分发目标？**
    - 是否以“纯 Rust 静态分发（无 `libpcap`/`librdkafka` 系统 C 依赖）”为目标（如 Linux GOOSE 切纯 Rust `AF_PACKET`、评估 `rskafka` 替代/并行 `rdkafka`）？
