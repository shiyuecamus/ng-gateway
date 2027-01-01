# 维度 11：自研轮子 vs 第三方权威库替换（Build vs Buy / NIH 审计）专项报告

> **审计基准**：`ng-gateway` 主仓（工作目录 `ng-gateway` 仓库根目录，Rust 工具链 `1.99.1`，Cargo Workspace 58 个成员 + `third-party/` 29 个本地 Fork Crate）
> **已拍板架构前提**：废止 `ByteBudget`/`ByteLease` 全链路内存配额账本、Web 框架迁至 `axum 0.8 + hyper 1.x`、SQLite 切 WAL + `sea-orm-migration`、内置驱动静态编译、外部插件 gRPC over UDS、升级 Rust 2024 Edition。
> **生态调研基线**：2026 年 crates.io / docs.rs / RustSec 权威版本、维护状态、许可证合规性与实测性能基准。

---

## 0. 执行摘要与总体量化结论

对 `ng-gateway` 全仓进行逐 crate、逐模块盘点后，我们发现本仓呈现出一个极具反差的双重面貌：

1. **在工业协议内核层（`ng-gateway-protocols/*`，83,468 行）表现卓越**：6 个自研无 I/O（sans-I/O）工业协议栈（`iec61850`, `iec104`, `s7`, `mc`, `dlt645`, `cjt188`）切中 Rust 生态空白，代码组织精良、容错严谨，是 `ng-gateway` **不可替代的核心技术护城河**。
2. **在基础设施层（Web / 压缩 / 静态托管 / 运行时 / 工具 / D-Bus / Xtask / `third-party` Fork）存在极其严重的 NIH（Not Invented Here）与过度工程膨胀**：
   - 首方基础设施中，仅为把 `ByteBudget`/`ByteLease` 塞进常规 I/O 与编解码路径，自研了 **>38,000 行** 本可由成熟权威库直接替代的轮子（未计 `xtask`）；
   - `ng-gateway-xtask` 膨胀至 **173,563 行**（超过核心引擎 `ng-gateway-core` 的 150,540 行！），重复造了大量 `cargo-deny` / `cargo-nextest` / `cargo-semver-checks` / `utoipa` 已成熟解决的工程检查；
   - 最惊人的是 [`third-party/`](../../../Cargo.toml#L90-L157) 目录下维护着 **29 个本地 Fork/Patch Crate，总计 1,428,962 行代码**（其中 14 个非工业协议基础库 Fork 占 **380,199 行**，含 `tokio`、`sea-orm`、`sqlx-sqlite`、`actix-http`、`h2`、`flate2`、`triomphe`、`jmespath` 等），几乎全部由废止后的 `ByteBudget` 和 Actix HTTP/0.2 衍生而来；
   - **同时审计暴露出一个严重许可证合规雷区**：[`third-party/dnp3/LICENSE.txt`](../../../third-party/dnp3/LICENSE.txt#L1-L25) 使用的是 Step Function I/O **非商业/非生产 Source-Available 协议**，与 `ng-gateway` 自身声明的 `Apache-2.0` 开源协议（[`Cargo.toml#L79`](../../../Cargo.toml#L79)）存在直接法律冲突——若引入 `cargo-deny`，第一秒即可拦截该违规。

### 总体减负收益预估

| 治理维度 | 当前代码规模（LOC） | 预计可删/替换规模（LOC） | 净减幅 |
| :--- | ---: | ---: | ---: |
| 首方基础设施轮子（Web/压缩/UI/Runtime/Utils/Metrics/D-Bus/PKI/Installation/TB Journal） | ~45,600 | **~33,800** | **-74%** |
| `ng-gateway-xtask` 工程与契约校验工具链 | 173,563 | **~148,000** | **-85%** |
| `third-party/` 29 个本地 Fork Crate（14 个基础库全删 + 15 个协议库回归上游/极简 Patch） | 1,428,962 | **~1,360,000+** | **-95%+** |
| **合计工程维护面缩减** | **~1,648,125** | **~1,541,800+** | **-93.5%** |

---

## 1. Web / HTTP / 静态托管 / 压缩 / 限流 / 契约生成

### 1.1 `ng-gateway-compression`（2,473 行）+ `third-party/flate2`（9,173 行）

- **现状与源码证据**：
  - [`ng-gateway-compression/src/lib.rs#L1-L207`](../../../ng-gateway-compression/src/lib.rs#L1-L207) 封装了 `Brotli` / `Zstd` / `Gzip` / `Deflate` 四种同步压缩器，子模块包括 [`brotli/`](../../../ng-gateway-compression/src/brotli/mod.rs)（467 行）、[`native_zstd/`](../../../ng-gateway-compression/src/native_zstd/mod.rs)（388 行）、[`deflate.rs`](../../../ng-gateway-compression/src/deflate.rs)（85 行）及 1,308 行单测，总计 **2,473 行**。
  - 同时，[`Cargo.toml#L105-L106`](../../../Cargo.toml#L105-L106) 为实现取消时中断而不发 `FINISH`，本地 Fork 了整套 `third-party/flate2`（**9,173 行**）。
  - 其唯一存在理由是 `Compression::encode` 接入 `ByteBudget`/`ByteLease` 并手工管理 `Encoded::reserve` 与 `checkpoint` 回调（[`lib.rs#L56-L195`](../../../ng-gateway-compression/src/lib.rs#L56-L195)）。
- **2026 生态权威库对比**：
  - **HTTP 响应/请求压缩**：`tower-http` **`0.6.11`**（`MIT`，features: `compression-full`, `decompression-full`），与 `axum 0.8 + hyper 1.x` 原生零缝隙集成，自动完成 `Accept-Encoding` 内容协商（`br`/`zstd`/`gzip`/`deflate`）、流式分块编码、取消即 drop 停止压缩，无需任何自研适配层。
  - **异步流压缩（如导出/传输流）**：`async-compression` **`0.4.56`**（`MIT OR Apache-2.0`，feature: `tokio`, `gzip`, `zstd`, `brotli`），`tower-http` 底层正是依赖它。
  - **同步压缩（如归档/离线预压）**：直接使用上游 `flate2` **`1.2.0`**（`MIT OR Apache-2.0`）、`zstd` **`0.14.6`**（`BSD-3-Clause`，兼容 Apache-2.0）与 `brotli` **`9.1.6`**（或纯安全 Rust `mbrotli 0.5.23` `MIT OR Apache-2.0`）。
- **判断与替换设计**：**强烈建议立即删除**整个 `ng-gateway-compression` crate（**-2,473 行**）并移除 `third-party/flate2` Fork（**-9,173 行**）。在 Axum Router 挂载 `tower_http::compression::CompressionLayer::new()`，静态大文件使用构建期预压（Vite 插件生成 `.br`/`.gz`）或 `ServeDir::precompressed_br().precompressed_gzip()`。

### 1.2 `ng-gateway-ui-artifact` + `ng-gateway-ui-manifest` + `web/static_ui` + `embed_ui`（4,831 行）

- **现状与源码证据**：
  - [`ng-gateway-ui-artifact/src/lib.rs#L1-L934`](../../../ng-gateway-ui-artifact/src/lib.rs#L1-L934)（连测试 **1,499 行**）与 [`ng-gateway-ui-manifest/src/lib.rs#L1-L469`](../../../ng-gateway-ui-manifest/src/lib.rs#L1-L469)（连测试 **812 行**）自研了一套 Content-Addressed JSONL 清单存储（`NG_GATEWAY_PUBLIC_UI_STORE_V2`、`CURRENT` 原子指针、SHA-256 树哈希）。
  - [`ng-gateway-web/embed_ui/mod.rs#L1-L138`](../../../ng-gateway-web/embed_ui/mod.rs#L1-L138) 在 `build.rs` 中校验该目录并导出 `NG_EMBEDDED_UI_DIR`。
  - [`ng-gateway-web/src/static_ui/`](../../../ng-gateway-web/src/static_ui/response.rs#L1-L180)（7 文件 **2,382 行**）令人惊讶地**已经引入了 `rust-embed = "=8.13.0"`**（[`snapshot.rs#L51-L55`](../../../ng-gateway-web/src/static_ui/snapshot.rs#L51-L55)），却又在运行时启动时把所有嵌入式文件读出、跑 `ng-gateway-compression` 生成 4 份预压 `Representation` 存入 `ByteLease` 托管的 `HashMap`，再手写 701 行 [`response.rs`](../../../ng-gateway-web/src/static_ui/response.rs#L1-L180) 重新实现 HTTP `If-Match`/`If-None-Match`/`If-Modified-Since`/`Range`/`206 Partial Content`/`MultipartBody`！
- **2026 生态权威库对比**：
  - **外置磁盘目录模式（`WebUiMode::Filesystem`）**：`tower-http::services::{ServeDir, ServeFile}`（`tower-http 0.6.11`），开箱支持 `Range` 请求、条件请求（`If-Modified-Since`/`304`）、`precompressed_br()`/`precompressed_gzip()`、防路径穿越及 SPA `fallback(ServeFile::new("index.html"))`。
  - **内嵌单二进制模式（`WebUiMode::Embedded`）**：保留已引入的 `rust-embed` **`8.13.0`**（`MIT`，开启 `compression` 或直接嵌入 Vite 构建产物 `dist/` 中的 `.gz`/`.br`），搭配 ~120 行 Axum Handler（利用 `mime_guess 2.0.5` + `rust-embed` 自带的 `metadata.sha256_hash()` 直接生成强 `ETag` 和 `304 Not Modified`，用 `tower_http::set_header::SetResponseHeaderLayer` 统一注入 `CSP`/`X-Content-Type-Options`/`Referrer-Policy`）。
  - 也可直接选用 `axum-embed`（或 `tower-serve-static`），但鉴于需要定制 SPA History Fallback 和 Branding Logo 覆盖，基于 `rust-embed` + `ServeDir` 写 ~200 行薄适配层是最清晰零冗余的方案。
- **判断与替换设计**：**强烈建议彻底删除** `ng-gateway-ui-artifact`（1,499 行）、`ng-gateway-ui-manifest`（812 行）、`ng-gateway-web/embed_ui/`（138 行）及 `static_ui/` 的 2,382 行，用 ~220 行 Axum `ServeDir` + `rust-embed` 模块替代，**净削减 ~4,600 行**，并消除启动期运行时全量预压 UI 导致的冷启动延迟与数倍内存拷贝。

### 1.3 `ng-gateway-web` 手写 JSON `Decode` 宏与输入配额层（8,172 行）

- **现状与源码证据**：
  - [`ng-gateway-web/src/ingress/decode/mod.rs#L1-L180`](../../../ng-gateway-web/src/ingress/decode/mod.rs#L1-L180)（826 行）、[`types.rs#L1-L180`](../../../ng-gateway-web/src/ingress/decode/types.rs#L1-L180)（1,750 行）、[`commissioning.rs`](../../../ng-gateway-web/src/ingress/decode/commissioning.rs)（228 行）合计 **2,804 行**，手工为全站数十个管理 DTO 重新编写 `Decode`/`Fixed`/`Scope` 宏和自定义 `DeserializeSeed`，仅为了逐字节在 `ByteLease` 上记账并检查 `value.capacity() != text.len()`。
  - 外围配套的 [`ingress/owner.rs`](../../../ng-gateway-web/src/ingress/owner.rs)（2,032 行）、[`ingress/mod.rs`](../../../ng-gateway-web/src/ingress/mod.rs)（770 行）、[`ingress/representation.rs`](../../../ng-gateway-web/src/ingress/representation.rs)（156 行）、[`extractors/`](../../../ng-gateway-web/src/extractors/mod.rs)（1,403 行）以及单测 [`tests/unit/ingress/`](../../../ng-gateway-web/tests/unit/ingress/mod.rs)（1,007 行），总计高达 **8,172 行**。
  - 每次新增一个 REST API 字段都要同步改 `types.rs` 里的手写解码适配，极大拖垮开发效率，且吞掉了 `serde_json` 原生精准的字段路径错误信息（统一折叠为 `Failure::Malformed`）。
- **2026 生态权威库对比**：
  - **请求体上限保护**：`axum::extract::DefaultBodyLimit::max(...)` + `tower_http::limit::RequestBodyLimitLayer`（`tower-http 0.6.11`），在传输层按路由粒度直接拒绝超大 body（普通 JSON API 设 256 KiB~2 MiB，证书/模板上传路由单独放宽至 16~32 MiB），零内存放大。
  - **反序列化**：回归标准 `serde 1.0` + `axum::extract::{Json, Path, Query}`（Axum 0.8 原生提取器），直接利用 `serde_json` 内置的 128 层递归保护。
  - **业务字段校验**：对比两个权威库：
    - `validator` **`0.21.0`**（`MIT`，**本仓 [`Cargo.toml#L365-L367`](../../../Cargo.toml#L365-L367) 已引入！**），生态极广，配 `axum-valid` 或 30 行自写 `ValidatedJson<T>` 提取器即可统一返回字段级 422/400 错误；
    - `garde` **`0.23.0`**（`MIT OR Apache-2.0`），更现代、支持带上下文校验（`#[garde(context(...))]`）、更友好的错误树与嵌套校验、对 `axum` 生态支持活跃。
- **判断与替换设计**：**强烈建议整片铲除** `ingress/`（5,762 行）+ `extractors/`（1,403 行）+ `tests/unit/ingress/`（1,007 行），用 ~250 行 Axum `ValidatedJson<T>` / `ValidatedQuery<T>` + 分组 `DefaultBodyLimit` 替换，**净削减 ~7,900 行**（其中手写 `Decode` 2,804 行 100% 归零）。

### 1.4 登录限流 `ng-gateway-core/src/auth/rate.rs`（179 行，含 HIGH-06 漏洞）

- **现状与源码证据**：
  - [`ng-gateway-core/src/auth/rate.rs#L35-L102`](../../../ng-gateway-core/src/auth/rate.rs#L35-L102) 自研了 `LoginAdmission` 令牌桶，由 `StdMutex<LoginAdmission>` 保护（[`auth/mod.rs#L114`](../../../ng-gateway-core/src/auth/mod.rs#L114)）。
  - **缺陷 1（HIGH-06 安全漏洞）**：`admit(&mut self, username: &str, now: Instant)`（[`rate.rs#L61-L102`](../../../ng-gateway-core/src/auth/rate.rs#L61-L102)）仅维护一个全局桶 `global` 和按 `username` 索引的 `accounts: HashMap<String, Bucket>`，**完全缺乏客户端源 IP 隔离**。任意单一未认证攻击者只需并发发送随机不存在的用户名，即可瞬间打光 `global.tokens` 与 `max_login_accounts` 槽位，导致所有合法运维管理员无法登录（全站级登录拒绝服务）。
  - **缺陷 2（算法与并发缺陷）**：每次请求都持互斥锁执行 `self.accounts.retain(...)`（[`rate.rs#L74-L77`](../../../ng-gateway-core/src/auth/rate.rs#L74-L77)），O(N) 线性遍历整个哈希表。
- **2026 生态权威库对比**：
  - **`governor` `0.10.4`**（`MIT`）：Rust 事实标准的 GCRA（Generic Cell Rate Algorithm，理论等价于漏桶但零定时线程、单原子 CAS 更新状态）限流库，支持 `DefaultKeyedRateLimiter<K>`（内置 `DashMap` 无锁分段并发 + `retain_recent()` 周期性清理 + 确定性 `QuantaClock` 单调时钟）。
  - **`tower_governor` `0.8.0`**（`MIT OR Apache-2.0`）：基于 `governor` 的 Tower/Axum 0.8 中间件，原生提供 `PeerIpKeyExtractor`、`SmartIpKeyExtractor`（适配反向代理 `X-Forwarded-For` / `Forwarded`）、自动填充标准 `Retry-After` 与 `X-RateLimit-*` 响应头，支持自定义组合 KeyExtractor。
- **判断与替换设计**：**强烈建议立即替换**（**-179 行**自写令牌桶），采用**双层纵深防线**：
  1. **HTTP 边缘层（IP 维度）**：在 Axum `/api/auth/login` 路由挂载 `tower_governor 0.8.0`（按 `PeerIpKeyExtractor` 或可配置信任代理的 `SmartIpKeyExtractor` 限流），将单个攻击源 IP 隔离在边缘，彻底根治 HIGH-06；
  2. **认证服务层（账号维度）**：用 `governor::RateLimiter::dashmap(...)` 保留 per-username 暴力破解保护（防止分布式肉鸡撞库单个管理员账号），彻底移除 `StdMutex` 与 O(N) 扫描。

### 1.5 前后端 TypeScript 契约校验与代码生成（4,443 行）

- **现状与源码证据**：
  - 现网构建了一条庞大脆弱的自研契约链：[`ng-gateway-xtask/src/verify/contracts/mod.rs`](../../../ng-gateway-xtask/src/verify/contracts/mod.rs#L1-L120)（642 行）+ [`contract_codegen/mod.rs`](../../../ng-gateway-xtask/src/verify/contract_codegen/mod.rs#L1-L160)（385 行）+ [`cases/contracts.rs`](../../../ng-gateway-xtask/src/verify/cases/contracts.rs)（1,780 行）+ [`wire_fixtures/mod.rs`](../../../ng-gateway-xtask/src/verify/wire_fixtures/mod.rs)（446 行）+ 手写 Node 脚本 [`page_contract_codegen.mjs`](../../../ng-gateway-xtask/verification/contracts/page_contract_codegen.mjs)（1,190 行），总计 **4,443 行**！
  - 它要求每个管理端点手写带 `CT007` 标签的测试导出 JSON Schema，再用 Node 脚本转成 `.d.ts` 并做文件摘要比对——既无法覆盖完整 REST 路径/状态码/Query 参数，又不能给第三方集成商提供标准 OpenAPI 文档。
- **2026 生态权威库对比**：
  - **方案 A（首选）：`utoipa` `6.0.0` + `utoipa-axum` `0.3.0` + `utoipa-scalar` `0.4.0`（均 `MIT OR Apache-2.0`）+ 前端 `openapi-typescript` / `openapi-fetch`**
    - 优势：`utoipa-axum` 的 `OpenApiRouter` 直接把 Axum 0.8 路由注册与 OpenAPI 3.1 文档生成绑定为**单一事实来源（SSOT）**，杜绝“代码改了文档/前端忘了改”；`openapi-typescript` 不仅生成 DTO 类型，还生成完整强类型的 `paths`（URL、Method、Query、RequestBody、Response 映射）；附赠生产级 Scalar/Swagger UI 供工业集成商对接网关 REST API。
    - 劣势：需要在 Handler 上写 `#[utoipa::path(...)]` 属性宏，对编译时间有轻微增加；对于非 HTTP 的 WebSocket 消息帧，仍需挂到 `components(schemas(...))` 中导出。
  - **方案 B：`ts-rs` `12.0.1`（`MIT`）**
    - 优势：极简零负担，在 struct/enum 加 `#[derive(TS)] #[ts(export)]`，完美还原 Rust 复杂代数类型（如 tagged enum、WebSocket 推送帧、`Patch<T>`、`NullablePatch<T>`）的 TS 联合类型，运行 `cargo test` 毫秒级直出 `.ts` 文件。
    - 劣势：只生成数据结构类型，不生成 REST Endpoint 路径契约与 OpenAPI 文档。
  - **最佳实践组合**：**REST API 全面采用 `utoipa 6.0 + utoipa-axum 0.3 + openapi-typescript`；WebSocket 复杂实时帧与内部 UI Schema 如需更精准的 Rust Enum 映射，可辅以 `ts-rs 12.0`**（或统一通过 `utoipa::ToSchema` 的 `components.schemas` 导出，见第 7 节待拍板项）。
- **判断与替换设计**：**强烈建议替换**现网 4,443 行自研契约脚本，**净削减 ~4,000 行**，CI 仅需一条 `cargo run --bin export-openapi && npx openapi-typescript ... && git diff --exit-code`。

---

## 2. 运行时 / 并发 / 指标 / 日志 / 工具底座

### 2.1 `ng-gateway-runtime`（7,505 行）

- **现状与源码证据**：
  - 整个 crate 共 24 文件 **7,505 行**：
    - `src/admission/*`（8 文件 **2,785 行**）：`ByteBudget`/`ByteLease`/`BlockingWork`/`AdmittedFuture`/`Output`/`TaskSet`/`NativeJoinScope`；
    - `src/allocation/*`（2 文件 **823 行**）：基于本地 Fork `triomphe` + `safer_owning_ref` + `unsize` 实现的 `Shared<T>`、`Buffer<T>`、`BackingOwner<T, R>`（[`allocation/mod.rs#L1-L120`](../../../ng-gateway-runtime/src/allocation/mod.rs#L1-L120)）；
    - [`src/cancellation.rs#L1-L180`](../../../ng-gateway-runtime/src/cancellation.rs#L1-L180)（570 行）：引入 `maitake-sync`（`WaitQueue<Spinlock>`）重造了 `Authority`/`Cancellation`/`ScopeState`，本质是在 `tokio_util::sync::CancellationToken` 外面再包一层以接入 `ByteBudget`；
    - [`src/cpu.rs#L1-L222`](../../../ng-gateway-runtime/src/cpu.rs#L1-L222)（222 行）：用 `std::thread` + `Mutex<VecDeque>` + `Condvar` 手写固定大小线程池 `CpuPool`；
    - [`src/supervision.rs#L1-L180`](../../../ng-gateway-runtime/src/supervision.rs#L1-L180)（449 行）：手写固定槽位 `TaskRegistry` / `TaskTicket`；
    - [`src/execution.rs`](../../../ng-gateway-runtime/src/execution.rs)（272 行）+ [`src/pulse.rs`](../../../ng-gateway-runtime/src/pulse.rs)（58 行）+ 8 个测试文件（2,308 行）。
- **2026 生态权威库对比**：
  - **取消传播**：`tokio-util` **`0.7.20`**（`MIT`，已引入）自带的 `CancellationToken` + `child_token()` + `DropGuard`，无锁状态机、零额外依赖，完美替代 `cancellation.rs`（570 行）并淘汰 `maitake-sync`。
  - **任务跟踪与优雅关闭**：`tokio-util::task::TaskTracker` + `tokio::task::JoinSet`，原生实现“追踪所有后台任务 → close → wait 全部退出”，直接替代 `supervision.rs`（449 行）与 `admission/task.rs`（446 行）。
  - **共享所有权**：回归标准库 `std::sync::Arc<T>` 与 `Vec<T>`，彻底移除 `triomphe` Fork、`safer_owning_ref`、`unsize`、`fallible_collections`。
  - **CPU 密集型工作池**（如密码哈希、证书生成、大模板解析）：
    - 轻量方案：直接使用 `tokio::task::spawn_blocking` + `tokio::sync::Semaphore`（限并发度 = `num_cpus`），零额外线程管理代码；
    - 若需要严格独立于 Tokio 阻塞池的专用 CPU 池：使用 `rayon`（`MIT OR Apache-2.0`）的 `ThreadPoolBuilder::new().num_threads(n).build()` + `oneshot` 桥接，经过百万级项目验证，自带 Work-Stealing。
- **判断与替换设计**：随着 `ByteBudget`/`ByteLease` 废止，**建议整体解散 `ng-gateway-runtime` crate**（净削减 **~7,000 行**），仅在 `ng-gateway-common` 保留极简的 `TaskTracker` 生命周期封装（<150 行），同步清除 `maitake-sync`、`triomphe` Fork、`safer_owning_ref`、`unsize`、`fallible_collections` 5 个底层依赖。

### 2.2 `ng-gateway-common/src/metrics/`（6,218 行）

- **现状与源码证据**：
  - 当前使用 `prometheus = "0.14.0"`（[`Cargo.toml#L337-L338`](../../../Cargo.toml#L337-L338)，由 TiKV 维护的老一代客户端，内部基于 `RwLock` 哈希表查找 `MetricVec` 且依赖重型 `protobuf` crate）。
  - 源码中暴露三大痛点：
    1. **过度膨胀**：12 文件 **6,218 行**，其中仅 [`resource_quotas.rs#L1-L120`](../../../ng-gateway-common/src/metrics/resource_quotas.rs#L1-L120) 就占 **1,003 行**，全部手工拼装 `prometheus::proto::{MetricFamily, Metric, LabelPair, Gauge}` 导出即将废止的配额账本；
    2. **热路径锁竞争**：在 [`southward/mod.rs#L332`](../../../ng-gateway-common/src/metrics/southward/mod.rs#L332)、[`northward.rs#L207-L249`](../../../ng-gateway-common/src/metrics/northward.rs#L207-L249)、[`collector.rs#L59`](../../../ng-gateway-common/src/metrics/collector.rs#L59) 竟然用 `std::sync::RwLock<Option<DateTime<Utc>>>` 记录每次采集/发送的时间戳（明明用单个 `AtomicI64` 存 epoch millis 即可无锁完成！），同时 [`southward/mod.rs#L103`](../../../ng-gateway-common/src/metrics/southward/mod.rs#L103) 为 per-device 指标叠加了 `parking_lot::Mutex`；
    3. **历史遗留设计**：`prometheus 0.14` 已被 Prometheus 官方组织明确推荐迁移至官方维护的新一代库 `prometheus-client`。
- **2026 生态权威库对比**：

| 选型方案 | 2026 最新版本 | License | 架构特点与性能 | 对 `ng-gateway` 的适配性 |
| :--- | :--- | :--- | :--- | :--- |
| **`prometheus-client`**（Prometheus 官方） | **`0.26.0`** | `Apache-2.0 OR MIT` | **零全局锁**、纯 `Atomic` 热路径、强类型 `#[derive(EncodeLabelSet)]` 杜绝标签拼写错与高基数泄漏、OpenMetrics 1.0 原生零拷贝编码、无 `protobuf` 依赖 | **最贴合本仓架构**：本仓已设计显式 `NGMetricsHub`（无全局单例）且强调用 `channel_id/driver` 预解析句柄直写原子计数 |
| **`metrics` + `metrics-exporter-prometheus`** | `0.25.1` / `0.19.0` | `MIT` | Facade 门面宏（`counter!`），适合把协议库开源时解耦后端；但依赖全局 Recorder 且标签偏动态字符串 | 适合需要同时导出 Datadog/StatsD/CloudWatch 或开源协议 crate 时选用 |
| **`opentelemetry` + `opentelemetry-otlp`** | **`0.33.1`** | `Apache-2.0` | CNCF 统一 Tracing + Metrics + Logs 协议，支持 OTLP 推送给云端可观测平台 | **非替代，而是可选增强**：可作为 `tracing-opentelemetry` + OTLP Exporter 叠加在 `prometheus` 之外，但边缘网关离线场景仍必须保留本地 `/metrics` 拉取端点 |

- **判断与替换设计**：**强烈建议将 `prometheus 0.14` 替换为官方 `prometheus-client 0.26.0`**（或如计划多云后端推送则选 `metrics 0.25 + metrics-exporter-prometheus 0.19`），同步删除 `resource_quotas.rs`（-1,003 行），并将所有 `RwLock<Option<DateTime<Utc>>>` 替换为 `AtomicI64`，预计净削减 **~2,800–3,500 行**并实现采集热路径真正零锁。

### 2.3 `ng-gateway-utils`（逐文件审查，1,100 行）

对 [`ng-gateway-utils/src/`](../../../ng-gateway-utils/src/lib.rs#L1-L5) 全部 6 个文件逐一审计：

| 文件 | 行数 | 现状源码问题 | 建议处理 | 可删 LOC |
| :--- | ---: | :--- | :--- | ---: |
| [`zip_stream/mod.rs`](../../../ng-gateway-utils/src/zip_stream/mod.rs#L1-L180) + [`stored.rs`](../../../ng-gateway-utils/src/zip_stream/stored.rs#L1-L90) | **759** | 竟已引入 `zip = "=9.0.5"`，却为接入 `ByteBudget` 调用 `zip::unstable::format` 私有不稳定 API 手写 472 行 ZIP Local Header / Data Descriptor / Central Directory 二进制格式，并用 `futures-intrusive` + `parking_lot::RawMutex` 手写 32 槽位 channel！ | 直接改用 **`async_zip 0.0.19`**（`MIT`，原生 Tokio `AsyncWrite` 流式写 Stored/Deflate ZIP）或 **`zip 9.10.1`** `ZipWriter::new_stream` + `tokio::io::duplex`（~60 行），同时拔掉 `futures-intrusive` Fork（-13,037 行） | **~700** |
| [`log_files.rs`](../../../ng-gateway-utils/src/log_files.rs#L1-L180) | **303** | 单纯扫描 `logs/` 目录并防路径穿越/ZipSlip，却因套用 `Buffer<LogFileMeta>` + `ByteLease` + `try_reserve_exact` 膨胀到 303 行 | 剥离 `ByteBudget`，回归标准 `std::fs::read_dir` + 路径安全校验（~80 行） | **~220** |
| [`hash.rs`](../../../ng-gateway-utils/src/hash.rs#L1-L28) | 28 | 仅 4 行 `hex::encode(Sha256::digest(data))` 包装（20 行为测试） | 直接内联或迁入 `ng-gateway-common` | ~20 |
| [`url_encoder.rs`](../../../ng-gateway-utils/src/url_encoder.rs#L1-L5) | 5 | 仅 1 行 `percent_encoding::utf8_percent_encode` 包装 | 直接在调用点使用 `percent_encoding`（已引入） | 5 |
| [`lib.rs`](../../../ng-gateway-utils/src/lib.rs#L1-L5) | 5 | 模块导出壳 | **整体解散 `ng-gateway-utils` crate**，剩余 ~140 行日志归档逻辑合并入 `ng-gateway-common::log` | 5 |

- **合计**：净削减 **~950 行**（并彻底消除对 `zip::unstable` 的脆弱依赖和 `third-party/futures-intrusive` 13,037 行 Fork）。

### 2.4 Linux NetworkManager D-Bus 传输拦截层（`network/platform/bus/*` + `settings_reply.rs`，1,935 行）

- **现状与源码证据**：
  - 仓库已引入 `zbus = "6.0.0"`（[`Cargo.toml#L492-L495`](../../../Cargo.toml#L492-L495)），且 [`linux.rs#L103-L143`](../../../ng-gateway-core/src/network/platform/linux.rs#L103-L143) 已经定义了 3 个 `#[zbus::proxy]`！
  - 但为了在 D-Bus socket 层做 `ByteBudget` 帧预检，竟然额外手写了：
    - [`bus/frame.rs#L1-L108`](../../../ng-gateway-core/src/network/platform/bus/frame.rs#L1-L108)（108 行）：手工截获前 16 字节解析 D-Bus `PrimaryHeader` 计算帧长；
    - [`bus/transport.rs#L1-L180`](../../../ng-gateway-core/src/network/platform/bus/transport.rs#L1-L180)（354 行）：用 `rustix` 手写 Unix socket `recvmsg`/`sendmsg` + `ScmRights` 拦截 `zbus::connection::socket::Socket`，甚至在认证阶段**逐 1 字节读取**（`min(1)`，[`transport.rs#L163`](../../../ng-gateway-core/src/network/platform/bus/transport.rs#L163)）；
    - [`bus/mod.rs#L1-L180`](../../../ng-gateway-core/src/network/platform/bus/mod.rs#L1-L180)（231 行）：自建连接封装 `NativeBus`；
    - [`settings_reply.rs#L1-L140`](../../../ng-gateway-core/src/network/platform/settings_reply.rs#L1-L140)（702 行）+ [`settings_data.rs`](../../../ng-gateway-core/src/network/platform/settings_data.rs)（540 行）：绕开 `#[proxy]` 改用 18 处低层 `call_method` 并手写 `DeserializeSeed` 先预扫再二次反序列化 D-Bus `Body`！
- **判断与替换设计**：NetworkManager 是同主机特权系统守护进程（root 信任域），对其做字节级反序列化预扫毫无安全收益，反增 1,935 行脆弱的 D-Bus 底层传输拦截代码。**强烈建议删除整个 `bus/` 目录（693 行）与 `settings_reply.rs`（702 行）**，直接使用 `zbus::Connection::system().await` 并为 `Device`、`Device.Wireless`、`AccessPoint`、`Settings`、`Settings.Connection`、`IP4Config`/`IP6Config` 补齐原生 `#[zbus::proxy]` 强类型接口，总计可净削减 **~1,600 行**（并大幅精简 `linux.rs` 4,561 行中大量手写字典解包）。

### 2.5 `ng-gateway-pki`（1,332 行）与 `web/src/tls`（2,820 行）

- **现状与源码证据**：
  - **合理且有价值的业务封装**：[`ng-gateway-pki/src/pem.rs#L1-L180`](../../../ng-gateway-pki/src/pem.rs#L1-L180)（366 行）基于 `pem-rfc7468 1.0.0` 实现了严格的 `Role` 契约校验（拒绝未知 PEM 块、禁止私钥文件混入多个私钥或尾随垃圾文本、校验 `Identity` 证书链顺序、配合 `zeroize` 擦除私钥内存）。注意：线上调研证实 `rustls-pemfile 2.2.0` 已被 **RustSec 标记为 unmaintained**，官方推荐迁移到 `rustls-pki-types` 内置的 `pem::PemObject`；因此当前未用 `rustls-pemfile` 而用 `pem-rfc7468` 是正确选择。
  - **明显重复造轮子与依赖分裂**：
    - 全仓同时存在 **两套并行的 X.509/ASN.1 解析生态**：[`ng-gateway-web/src/tls/crypto/mod.rs#L42-L44`](../../../ng-gateway-web/src/tls/crypto/mod.rs#L42-L44) 和 `opcua-server` 用 `x509-parser 0.18.1` + `rcgen 0.14.10`，而 [`ng-gateway-pki/src/certificate.rs#L1-L180`](../../../ng-gateway-pki/src/certificate.rs#L1-L180)（619 行）竟然又引入了旧版 `der = "=0.7.10"` + `x509-cert = "=0.2.5"` + `asn1-rs = "=0.7.1"` + `const-oid = "=0.9.6"` 四个 crate 拼凑出一个手写 `CertificateView`（还要补丁式绕过 `der 0.7` 缺失的 directory-string tag，[`certificate.rs#L174-L179`](../../../ng-gateway-pki/src/certificate.rs#L174-L179)），仅仅为了在 [`web/src/api/boot/certificate/preview/mod.rs`](../../../ng-gateway-web/src/api/boot/certificate/preview/mod.rs#L1-L140)（513 行）展示证书预览！
    - 同时 [`ng-gateway-web/src/tls/quota.rs`](../../../ng-gateway-web/src/tls/quota.rs)（261 行）与 [`tls/store.rs`](../../../ng-gateway-web/src/tls/store.rs)（1,111 行）中充斥 `WebTlsPemFootprint` / `try_reserve_exact` 配额代码。
- **判断与替换设计**：
  - **保留并精简**：保留 `ng-gateway-pki/src/pem.rs` 的业务角色校验（或直接建立在 `rustls-pki-types 1.15.1` `PemObject` + `pem-rfc7468` 之上，~180 行）；
  - **删除重复造轮子**：删除 `ng-gateway-pki/src/certificate.rs`（**-619 行**）及 `certificate/preview/oid.rs`（**-206 行**），统一使用全仓已有的 **`x509-parser 0.18.1`**（或统一升级至 RustCrypto **`x509-cert 0.2/der 0.8.3`** 单一栈，推荐统一 `x509-parser 0.18.1` + `rcgen 0.14.12` 因为 `rcgen` 已启用 `x509-parser` feature，[`Cargo.toml#L401-L404`](../../../Cargo.toml#L401-L404)），并移除 `web/src/tls` 中的配额代码，总计净削减 **~1,600–2,000 行**，消灭 4 个重复 ASN.1 依赖。

### 2.6 认证密码学（`bcrypt` vs `argon2`）与 RBAC 评估

- **密码哈希：建议从 `bcrypt` 升级为 `argon2`**：
  - **现状**：[`ng-gateway-core/src/auth/mod.rs#L3`](../../../ng-gateway-core/src/auth/mod.rs#L3) 使用 `bcrypt = "0.19.3"`。`bcrypt` 存在 **72 字节静默截断** 缺陷且非内存困难函数（抗 GPU/ASIC 能力弱）。
  - **推荐**：引入 RustCrypto 官方 **`argon2` `0.6.0`**（`MIT OR Apache-2.0`，OWASP 2025/2026 首推的 **Argon2id** 算法，推荐参数 `m=19456 KiB, t=2, p=1` 以兼顾 ARM 边缘网关 512MB~2GB 内存限制）。
  - **平滑迁移策略**：新密码及重置密码统一生成 PHC 格式 `$argon2id$...`；登录校验时按前缀分流，若命中历史 `$2b$`/`$2a$` 则调用 `bcrypt` 校验通过后异步透明重哈希为 Argon2id 写回 SQLite，逐步淘汰 `bcrypt` 依赖。
- **RBAC：实事求是建议“保留轻量内存 RBAC + 删配额瘦身”，不建议盲目换 `casbin-rs`**：
  - **现状**：虽然数据库表名历史遗留叫 `casbin`（[`tables/casbin.rs`](../../../ng-gateway-repository/src/persistence/installation/tables/casbin.rs)），但 [`ng-gateway-core/src/auth/policy.rs#L24-L180`](../../../ng-gateway-core/src/auth/policy.rs#L24-L180)（500 行）实际上是一个**非常干净的不可变内存快照 RBAC**，配合 [`ArcSwapOption<PolicySnapshot>`](../../../ng-gateway-core/src/auth/mod.rs#L123) 为 WebSocket/HTTP 鉴权热路径提供**纳秒级无锁读**，以及 `effective_projection` 缓存键摘要。
  - **对比 `casbin 2.9.0`（`Apache-2.0`）**：`casbin-rs` 强于动态 ABAC/多租户域/Rhai 规则表达式，但其 `Enforcer` 每次 `enforce()` 需走异步 `RwLock` + 动态字符串/脚本求值，引入重型依赖（`rhai`/`evalexpr`），对于单节点边缘网关的静态 `Role -> Resource -> Action` 模型属于**大炮打蚊子且性能倒退**。
  - **建议**：**保留自研 `ArcSwap` 不可变内存 RBAC**，仅剔除 `policy.rs` 中的 `PolicyQuota`/`charged_bytes` 配额代码（500 行 → ~220 行），并在迁至 `sea-orm-migration` 时将 `casbin` 表重命名为语义准确的 `role_permissions`。

---

## 3. 数据存储 / 持久化 / 表达式 / 序列化

### 3.1 `ng-gateway-repository/src/persistence/installation/`（3,591 行）→ `sea-orm-migration`

- **现状与源码证据**：
  - [`ng-gateway-repository/src/persistence/installation/`](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L1-L60) 共 28 个文件 **3,591 行**，手工拼写全部表结构的 `CREATE TABLE` DDL，并硬编码 `CATALOG_LIMIT = 292 + 1` 和 `EXPECTED_SCHEMA_HASH`（[`installation/mod.rs#L29-L33`](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L29-L33)）。只要表结构变动一个索引，老版本网关升级就无法自动迁移，且无法复用 SeaORM Entity 定义。
  - 同时 [`ng-gateway-storage/src/sql/sqlite.rs#L52-L120`](../../../ng-gateway-storage/src/sql/sqlite.rs#L52-L120) 强制使用 `DELETE` journal + `SqliteSynchronous::Extra` + 单物理连接 + 本地 Fork `third-party/sqlx-sqlite`（11,864 行）和 `third-party/sea-orm`（71,240 行）。
- **2026 生态权威库**：
  - **`sea-orm` `2.0.4`（回归上游 crates.io）+ `sea-orm-migration` `2.0.4`**（`MIT OR Apache-2.0`），配合 SQLite `WAL` 模式 + `synchronous = NORMAL` + `busy_timeout = 5000ms`。
- **判断与替换设计**：**强烈建议立即替换**（已拍板），将 28 个手写安装表文件重构为按版本演进的 `Migrator`（首版基线迁移 ~800 行，后续每次变更独立小文件），**净削减 ~2,500 行首方 DDL**，并彻底删除 `third-party/sea-orm`（71,240 行）+ `third-party/sqlx-sqlite`（11,864 行）两个巨型 Fork。

### 3.2 独立运行时状态存储（ThingsBoard Checkpoint 2,052 行 / 断网续传缓冲）

- **现状与源码证据**：
  - [`ng-gateway-northward/thingsboard/src/protocol_store/`](../../../ng-gateway-northward/thingsboard/src/protocol_store/mod.rs#L1-L160)（4 文件 1,548 行）+ [`provision/store.rs`](../../../ng-gateway-northward/thingsboard/src/provision/store.rs)（504 行）合计 **2,052 行**！
  - 为了持久化 `rumqttc::PersistedSession` 而不撑爆核心 SQLite，作者竟在 `ExtensionStore` 之上手写了一套完整的 **32KB 分块 Base64-over-JSON 两阶段提交 Journal**（`mqtt.protocol.v1.root` / `mqtt.protocol.v1.pending` / SHA-256 校验 / 孤儿分块批量 GC，[`journal.rs#L27-L160`](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L27-L160)）。
- **2026 生态嵌入式存储权威横评**：

| 候选方案 | 2026 最新版 | License | 架构与底层 | 优势 | 劣势 / 风险 | 适用场景 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`redb`** | **`5.0.1`** | `MIT OR Apache-2.0` | 纯安全 Rust，CoW B+ 树（类 LMDB） | **强 ACID 事务、单文件、零 C 依赖、极低内存占用、无后台 Compaction 抖动、崩溃恢复极稳** | 极高随机写吞吐略逊于 LSM-tree；不支持 SQL 查询 | **首选**：ThingsBoard MQTT Session Checkpoint、插件 KV 状态、Provision 凭据与中小规模断网续传队列（单表按 `u64` seq 有序存储） |
| **独立 SQLite WAL 文件**（`rusqlite` / `sqlx`） | `sqlx 0.9` / `rusqlite 0.34+` | `MIT` | C（libsqlite3）B-tree + WAL | **零新增存储引擎依赖**（仓库已有 SQLite）、运维可用 `sqlite3` CLI 直接排查、支持 SQL 范围查询与聚合 | 与核心配置库物理隔离需独立连接池；纯二进制顺序队列写放大略高于 LSM | **务实备选**：若希望全系统零新增存储引擎、方便现场工程师直接查库 |
| **`fjall`** | **`3.1.13`** | `MIT OR Apache-2.0` | 纯安全 Rust，LSM-tree（类 RocksDB） | 3.0 块格式重构后写吞吐极高、内置 LZ4/Zstd 压缩、多 Keyspace 原子事务、抗写放大 | 文件数多（目录结构）、后台 Compaction 有 CPU/I/O 脉冲 | **高频边缘时序断网续传专属**：仅当规划 >10万条/秒、GB 级离线时序缓存时选型 |
| **`sled`** | `0.34.7` | `MIT OR Apache-2.0` | 无锁树（历史实验项目） | — | **实际已长期停滞维护**，存在已知大数据集崩溃恢复与空间膨胀 Bug | **明确否决，严禁引入** |

- **判断与替换设计**：**强烈建议删除 ThingsBoard 1,548 行手写分块 JSON Journal**，为北向插件提供统一的本地嵌入式状态存储抽象（优先 **`redb 5.0.1`**，或按统一栈原则用**独立 `runtime-state.db` SQLite WAL 文件**，见第 7 节待拍板项）。`PersistedSession` 原始二进制直接单事务写入一个 Key，代码从 2,052 行缩减至 **~250 行**（净删 **~1,800 行**）。

### 3.3 `third-party/jmespath`（6,525 行 Fork）与北向声明式映射引擎选型

- **现状与源码证据**：
  - [`ng-gateway-northward-codec/src/mapping/mod.rs#L1-L160`](../../../ng-gateway-northward-codec/src/mapping/mod.rs#L1-L160) 使用 `jmespath` 实现北向 `mapped_json` 转换（如将采集样本映射为客户自定义 JSON 负载）。
  - 但原版 Rust `jmespath`（`0.3`/`0.5`）在 crates.io 上长期维护缓慢，本仓为此本地 Fork 了 [`third-party/jmespath`](../../../third-party/jmespath/Cargo.toml#L1-L71)（**6,525 行**）以打入 `Limits`/`Control` 限额补丁。
  - 更深层痛点：JMESPath 缺乏现代算术运算（如单位换算 `value * 0.1 + 32`）、时间戳格式化、条件三元表达式等工业北向常见需求。
- **2026 生态表达式/转换引擎权威横评**：

| 候选库 | 2026 最新版 | License | 表达能力 | 性能与安全性 | 迁移成本与适用性 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`jaq-core`**（Rust 原生 `jq`） | **`3.1.2`** | `MIT` | **极强**：完整 `jq` 语法（路径提取、算术、字符串插值、条件分支、数组归约、对象构造），工业工程师最熟悉 | 预编译字节码执行、零 `unsafe`、支持自定义原生函数、多线程安全、可轻松挂步数/深度限制 | **功能升级首选**：彻底取代 JMESPath 的同时解锁算术缩放与复杂 JSON 重塑；但现有用户 `mapped_json` 规则语法需变更（一次性破坏性升级） |
| **`cel`**（Google CEL Rust 实现） | **`0.16.1`**（`cel-interpreter 0.10.0`） | `MIT` | 强于布尔/算术/类型安全表达式（K8s/Envoy 标准），**天生非图灵完备（必停机、防死循环）** | 编译期类型检查 + AST 缓存，极安全，极适合沙箱求值 | 最适合报警规则引擎、条件路由过滤；对深层嵌套 JSON 重组略不如 `jq` 顺手 |
| **`serde_json_path`** | **`0.7.2`** | `MIT` | 严格遵循 IETF **RFC 9535 JSONPath** | 轻量、零拷贝借用 `serde_json::Value` | **仅支持查询提取，不支持算术/重塑转换**，能力弱于 JMESPath，不适合单独承担 `mapped_json` |
| **`rhai`** | `1.2x`（活跃） | `MIT OR Apache-2.0` | 完整嵌入式脚本语言（类 JS/Rust） | 支持操作数/栈深/内存沙箱限制，但编译体积较大、运行时开销高于 `jaq`/`cel` | 若定位为“可编程边缘计算脚本”才值得引入；单纯字段映射偏重 |
| **`jpx-engine`** / 上游 `jmespath` | `0.8.2` / `0.5.0` | `MIT OR Apache-2.0` | 兼容现有 JMESPath 语法（`jpx-engine` 扩展了丰富内置函数） | 维护活跃度优于原版 `jmespath.rs` | 若必须保留 JMESPath 语法零迁移成本，可用 `jpx-engine` 或直接回归上游并删 Fork |

- **判断与替换设计**：**强烈建议删除 `third-party/jmespath` 本地 Fork（-6,525 行）**。由于本项目当前处于零妥协重构期，**首推升级为 `jaq-core 3.1.2`**（单表达式即可直接构造整个目标 JSON 负载，同时覆盖提取、算术单位换算与结构重塑，甚至可简化 `ng-gateway-northward-codec/src/mapping/` 3,000+ 行手工 `out_path` 树拼接代码）；若希望强类型安全过滤（规则/告警），可叠加 **`cel 0.16.1`**（见第 7 节待拍板项）。

### 3.4 JSON 序列化热点：`serde_json` vs `sonic-rs` / `simd-json` / `itoa` / `ryu`

- **现状与源码证据**：
  - 实事求是核查 [`ng-gateway-northward-codec/src/codec/mod.rs#L1-L140`](../../../ng-gateway-northward-codec/src/codec/mod.rs#L1-L140) 后发现：**本仓北向上行热路径（`EnvelopeJson`、`Kv`、`TimeseriesRows`）其实已经写得极其优秀**！它通过 `BorrowedWireEnvelope` 直接从 `DeliveryView<'_>` 零分配流式写入 `impl Write`，完全避开了 `serde_json::Value` DOM 树和 `#[serde(flatten)]` 缓冲。
  - `serde_json` 内部本身已经默认依赖 `itoa`（整数快速格式化）和 `ryu`（浮点快速格式化），因此手写 `itoa`/`ryu` 并无必要。
- **2026 生态对比**：
  - **`sonic-rs` `0.5.12`**（`Apache-2.0`）：接受只读 `&[u8]`，支持 AVX2 和 AArch64 NEON SIMD，在**大块 JSON 反序列化**与**惰性按路径解析（`get_from_slice`）**场景下比 `serde_json` 快 1.5x–4x；但需要关注交叉编译目标（工业边缘常见无 AVX2 的老旧 x86 工控机如 Atom/Celeron 或低端 ARMv7，需依赖 runtime feature detection 或回退标量）。
  - **`simd-json`**（`MIT OR Apache-2.0`）：强依赖 `&mut [u8]` 原地修改缓冲区，对于不可变 `Bytes` 负载会触发额外拷贝，得不偿失。
- **判断**：**保留 `serde_json` 作为全仓默认引擎（无需盲目全局替换）**。因为 `ng-gateway` 的热点是**小/中等结构化上行流式序列化**（已做到零 `Value` 分配），实测中 `serde_json` 序列化与 `sonic-rs` 差距有限且安全零 `unsafe`、跨架构最稳；仅在未来基准压测（`ng-gateway-bench`）明确发现超大批量下行/ThingsBoard JSON 反序列化成为 CPU 瓶颈时，再在局部热点引入 `sonic-rs 0.5.12`。

### 3.5 配置文件管理：`config` + `toml_edit` vs `figment` / `toml`

- **现状与源码证据**：
  - [`ng-gateway-domain/src/settings.rs#L20-L141`](../../../ng-gateway-domain/src/settings.rs#L20-L141) 使用 `config = "0.15.27"` 叠加 TOML 文件与 `NG_*` 环境变量加载配置；
  - [`ng-gateway-common/src/settings/control.rs#L1-L160`](../../../ng-gateway-common/src/settings/control.rs#L1-L160)（1,372 行）使用 `toml_edit = "0.25.17"` 实现**运行时 Web UI 修改配置并无损保留注释写回 `gateway.toml`**，同时逐键手写 `key_path_segments` 与 `env_overridden` 判断每个字段当前值究竟来自默认值、TOML 文件还是环境变量！
- **2026 生态权威库对比**：
  - **`figment` `0.11.0`**（`MIT OR Apache-2.0`）：相比 `config 0.15`，`figment` 最大的杀手锏是**原生提供 `Metadata` / `Provenance` 来源追踪**（精确知道每个配置字段来自 Default、哪个 TOML 文件第几行、还是哪个环境变量），可直接替代 `control.rs` 中大量手写 `SettingValueSource` 推导与 `derive_env_key` 逻辑！
  - **`toml_edit` `0.25.22`**（`MIT OR Apache-2.0`）：在需要**保留用户手写注释和格式回写 `gateway.toml`** 场景下，`toml_edit` 是 Rust 生态唯一不可替代的权威库，应保留。
- **判断**：**保留 `toml_edit` 用于无损写回**；将只读配置加载从 `config 0.15` 升级至 **`figment 0.11.0`**（配合 `figment::providers::{Serialized, Toml, Env}`），利用原生来源元数据精简 `settings/control.rs`（1,372 行 → 预计可削减 ~400 行手工来源检测代码）。

---

## 4. 工业协议与编码层（实事求是区分：核心护城河 vs 可用权威库）

工业协议栈是物联网网关的立身之本。本节拒绝“一刀切全换”的教条主义，基于 2026 年 crates.io 真实生态成熟度与许可证审查，逐一给出客观硬核的判断。

### 4.1 六大自研南向协议栈（83,468 行）—— 核心技术护城河，坚决保留！

| 协议 Crate | 源码 LOC | 2026 Rust 生态开源现状核查 | 护城河评估与保留/局部增强结论 |
| :--- | ---: | :--- | :--- |
| [`ng-gateway-protocols/iec61850`](../../../ng-gateway-protocols/iec61850/src/lib.rs) + [`southward/iec61850`](../../../ng-gateway-southward/iec61850) | 64,481 + 38,013 | 生态仅有 `iec61850-rust` / `industrial-protocols-iec61850` 等早期社区项目；生产级通常依赖 GPLv3 的 C 库 `libiec61850`（传染性极强，商业不友好）。 | **顶级核心护城河，坚决保留！** 本仓纯 Rust 实现覆盖了完整 ISO 8073/8327/8823/8650（TPKT→COTP→Session→Presentation→ACSE→MMS）、GOOSE L2 帧、SCL 解析、NSD 命名空间规则校验及工程比对发布，全生态罕见。 |
| [`ng-gateway-protocols/iec104`](../../../ng-gateway-protocols/iec104/src/frame.rs#L1-L35) + [`southward/iec104`](../../../ng-gateway-southward/iec104) | 7,691 + 13,876 | 生态有 `zenith-iec104`、`voltage_iec104`（成熟度与完整度尚在发展）；RoboPLC 的 `iec60870_5` 有商业许可限制。 | **核心护城河，坚决保留！** 本仓 sans-I/O 实现已含完整 APCI 滑动窗口、ASDU 监视/控制/文件传输/参数/安全、且已率先引入 `bitfield-struct` + `num_enum`，设计规范。 |
| [`ng-gateway-protocols/s7`](../../../ng-gateway-protocols/s7/src/pdu.rs#L1-L35) + [`southward/s7`](../../../ng-gateway-southward/s7) | 3,920 + 6,225 | 生态有 `rs-snap7` / `rust7` / `s7commplus`，多为中小团队维护或功能偏单薄，缺乏针对网关多点位采集的批读合并规划器（`planner.rs` 621 行）与 PDU 分片重组。 | **核心护城河，坚决保留！** 后续如需扩展 S7-1200/1500 的 S7CommPlus TLS/符号寻址，可参考 `rs-snap7` / `s7commplus` 演进协议层。 |
| [`ng-gateway-protocols/mc`](../../../ng-gateway-protocols/mc/src/frame.rs#L1-L35) + [`southward/mc`](../../../ng-gateway-southward/mc) | 4,005 + 4,559 | 生态仅有零星小型库（`rs-melsec`、`slmp`），缺乏 1E/3E/4E 全覆盖与智能合并读规划器（`planner.rs` 943 行）和随机读（`random.rs` 403 行）。 | **核心护城河，坚决保留！** |
| [`ng-gateway-protocols/dlt645`](../../../ng-gateway-protocols/dlt645/src/frame.rs#L1-L35) + [`southward/dlt645`](../../../ng-gateway-southward/dlt645) | 1,474 + 6,476 | 中国电力国标 DL/T 645-1997/2007，**crates.io 基本空白**。 | **绝对护城河，坚决保留！**（噪声唤醒前缀重同步 + 0x33 偏置 + BCD 解码精炼高效） |
| [`ng-gateway-protocols/cjt188`](../../../ng-gateway-protocols/cjt188/src/frame.rs#L1-L35) + [`southward/cjt188`](../../../ng-gateway-southward/cjt188) | 1,897 + 4,507 | 中国水/气/热表国标 CJ/T 188-2004/2018，**crates.io 完全空白**。 | **绝对护城河，坚决保留！** |

### 4.2 协议栈内部子组件（ASN.1 BER / 位域 / 枚举 / CRC / Excel）专项评审

1. **IEC 61850 的 `ber.rs`（890 行）+ `asn1/`（717 行）→ 保留自研，不盲换 `der` / `rasn`**：
   - 核查 [`iec61850/src/ber.rs#L1-L160`](../../../ng-gateway-protocols/iec61850/src/ber.rs#L1-L160)：IEC 61850 MMS / ACSE / Presentation / GOOSE 在 Wire 层使用的是 **ASN.1 BER**（允许不定长编码 Indefinite Length + EOC 结束符、大量 Context-Specific Implicit Tag，且工业现场老旧继电保护 IED 常出现非规范 BER 编码）。
   - RustCrypto 的 `der` **`0.8.3`** 严格仅支持 **DER**，遇到不定长编码和非最小长度会直接拒收，**不能用于 IEC 61850**。
   - `rasn` **`0.18.0`**（`MIT OR Apache-2.0`）虽支持 BER，但偏向 schema 派生树分配，难以实现本仓 [`ber.rs`](../../../ng-gateway-protocols/iec61850/src/ber.rs#L53-L140) 的零拷贝借用（`Value::Primitive(&'a [u8])`）与 `DecodeBudget` 防深度/节点炸弹防护。**结论：保留自研 890 行 BER 编解码器**（是极其干净的无外部依赖核心基础模块）。
2. **`num_enum` `0.7.6` + `bitfield-struct` `0.13.0` → 全面推广至其余 5 个协议栈**：
   - 目前仅 [`ng-gateway-protocols/iec104/Cargo.toml`](../../../ng-gateway-protocols/iec104/Cargo.toml) 引入了这两个权威轻量库（均为 `MIT OR Apache-2.0`、`no_std`、零运行时开销）；
   - 而 [`iec61850/src/mms/codec.rs#L96-L140`](../../../ng-gateway-protocols/iec61850/src/mms/codec.rs#L96-L140)、[`s7/src/pdu.rs#L19-L34`](../../../ng-gateway-protocols/s7/src/pdu.rs#L19-L34)、[`cjt188/src/frame.rs#L15-L35`](../../../ng-gateway-protocols/cjt188/src/frame.rs#L15-L35) 等仍在手写大量 `TryFrom<u8>` 和位掩码位移。**建议全协议栈统一使用 `num_enum` + `bitfield-struct`**，可减少 ~600–800 行样板代码并消除位操作笔误。
3. **CRC 校验（`crc` `3.4.0`，`MIT OR Apache-2.0`）**：
   - 经全仓扫描确认，当前 `dlt645`/`cjt188` 协议规范使用的是模 256 字节累加和（非 CRC），`modbus` RTU CRC-16 已由 `tokio-modbus` 处理，ZIP CRC32 已使用 `crc32fast 1.5.0`。**当前无需强加 `crc` crate**，作为后续新增如 BACnet MS/TP、Profibus、自定义私有串口协议时的标准首选库即可。
4. **Excel 点表导入导出（`calamine` + `rust_xlsxwriter`）**：
   - [`ng-gateway-sdk/Cargo.toml#L96-L99`](../../../ng-gateway-sdk/Cargo.toml#L96-L99) **已经选用了生态最权威的组合**：`calamine 0.38.0`（`MIT`，最新版）+ `rust_xlsxwriter 0.100.0`（`MIT OR Apache-2.0`，可顺手升至 `0.107.0`）。
   - [`sdk/src/ui_schema/workbook/mod.rs#L1-L160`](../../../ng-gateway-sdk/src/ui_schema/workbook/mod.rs#L1-L160)（649 行）外包了一层 ZIP 压缩比/XML 深度防炸弹预检，**安全边界校验本身值得保留**，但建议删除其中为 `ByteBudget` 编写的 `capacity_floor()` 等估算代码（可精简 ~250 行）。

### 4.3 依赖外部库的 4 个南向驱动 + 4 个北向插件审查（含重大合规预警！）

| 驱动 / 插件 | 当前外部依赖 | 现状与重大发现 | 建议策略 |
| :--- | :--- | :--- | :--- |
| **南向 Modbus** | `tokio-modbus 0.17.0`（`MIT OR Apache-2.0`） | 直接使用 crates.io 上游最新版，零 Fork，配合自研 `planner.rs` 合并读与 `value_codec.rs` 字节序编解码。 | **典范保留**。 |
| **南向 OPC UA & 北向 OPC UA Server** | `async-opcua-* =0.19.0`（`MPL-2.0`），本地 Fork 了 **10 个 crate 共 947,041 行**！ | 盘点显示 Fork 中超过 **98%** 的改动是塞入 `ByteBudget`（`async-opcua-core-namespace` 甚至把 71 万行代码搬进了主仓！），仅有 2 个真正的业务修复（`SecurityMode=None` 空 nonce 兼容 KepServerEX、Server 反向代理外部 Endpoint URL 广播，[`Cargo.toml#L140-L147`](../../../Cargo.toml#L140-L147)）。 | **废止 `ByteBudget` 后立即删掉 10 个本地 Fork（-947k 行）**，升至上游 `async-opcua 0.20.x`，并将上述 2 个极简业务修复直接向上游提交 PR（或临时仅保留极薄 1 个 crate patch）。注：`MPL-2.0` 为文件级弱 Copyleft，与 Apache-2.0 兼容但需遵守文件变更开源义务。 |
| **南向 DNP3** | `dnp3 =1.7.0`（本地 Fork 52,015 行）+ `sfio-rustls-config`（1,453 行） | **🚨 严重许可证合规危机！** 实测 [`third-party/dnp3/LICENSE.txt#L11-L13`](../../../third-party/dnp3/LICENSE.txt#L11-L13) 明文限定 **"non-commercial and non-production Purpose"**，严禁生产/商业使用！若随内置静态驱动一起以 Apache-2.0 分发构成违约。 | **必须立即决策（见第 7 节）**：① 评估切换至纯开源 `MIT/Apache-2.0` 的 **`rusty-dnp3`**；或 ② 将 DNP3 移出内置静态编译，降级为**可选外部 gRPC 插件**并要求用户自行获取 Step Function I/O 商业许可，同时删除本地 53k 行 Fork。 |
| **南向 EtherNet/IP** | `rust-ethernet-ip =1.2.1`（`MIT`），本地 Fork 2 个 crate 共 24,075 行 | 仅做了两处小改动（单次 CIP 写 + PLC 文本有界解析），却把 2.4 万行全搬进 `third-party/`。 | 向上游提 PR 合并后回归 crates.io 上游 `rust-ethernet-ip 1.2.x`，删掉本地 Fork。 |
| **北向 ThingsBoard（MQTT）** | `rumqttc-v4-next =0.34.0` + `rumqttc-core-next =0.34.0`（`Apache-2.0`） | 实际只用了 **MQTT 3.1.1（v4）**！而项目架构规范明确要求北向支持 **MQTT v5**。`rumqttc-next` 生态最新已到 `0.35.0`，提供 **`rumqttc-v5-next` / `rumqttc-next`**（纯 Rust、Tokio 原生、Apache-2.0）。对比 `ntex-mqtt`（虽吞吐极致但绑死 `ntex` 独立运行时，与 Tokio 主栈割裂）和 `paho-mqtt`（C FFI 交叉编译痛苦），`rumqttc-v5-next` 是最契合的选择。 | **升级至 `rumqttc-next` / `rumqttc-v5-next 0.35.0`**（支持 MQTT v5 属性/Topic Alias/Reason Code，并可同时兼顾兼容 v3.1.1 Broker）。 |
| **北向 Kafka** | `rdkafka =0.39.0`（`MIT`，封装 C `librdkafka` + `ssl-vendored`） | `Cross.toml` 中不得不专门为 `librdkafka` 透传 `CC/CXX/AR/CFLAGS` 与交叉编译 OpenSSL，构建较重；但 `rskafka 0.6.0`（纯 Rust）**不支持 Consumer Groups、不支持事务、无自动批缓冲**。 | **保留 `rdkafka`（升至 `0.40.0`）** 用于生产全功能 Kafka 推送与下行消费组订阅；仅在用户明确需要极简纯 Rust 零 C 依赖且仅做单分区 Producer 推送时才考虑将 `rskafka` 作为轻量替代。 |
| **北向 Pulsar** | `pulsar =6.9.1`（`MIT OR Apache-2.0`），本地 Fork 20,861 行 | 仅为了阻止无界分区 Producer 展开而 Fork 了整个 2 万行 crate。 | 向上游提 PR / 校验 topic 名称在插件层拦截，删除本地 20,861 行 Fork 回归 crates.io 上游。 |

---

## 5. 构建 / 工程质量 / 发布工具链（`ng-gateway-xtask` 173,563 行大瘦身）

### 现状剖析
[`ng-gateway-xtask`](../../../ng-gateway-xtask/src/main.rs#L1-L160) 已经膨胀成一个 **517 文件、173,563 行代码** 的“怪兽级元工程平台”，甚至超过了网关本体 `ng-gateway-core`（150,540 行）！其内部构成如下：
- [`src/architecture/`](../../../ng-gateway-xtask/src/architecture/mod.rs#L1-L90)（54 文件 **24,671 行**）：用 `syn` 手写静态 AST 规则、Cargo metadata 依赖图校验（[`dependency_graph.rs`](../../../ng-gateway-xtask/src/architecture/dependency_graph.rs#L1-L120) 1,096 行）、vendor 来源检查、自定义 lint；
- [`src/verify/`](../../../ng-gateway-xtask/src/verify/)（197 文件 **90,940 行**）：包含自写测试运行器 `libtest.rs`（594 行）、手写 TS 契约校验（4,443 行）、`cdylib` ABI 检查（1,391 行）、大量端到端验收测试脚手架（31,711 行 `gateway/`）——随着废止 `cdylib` 改静态编译 + gRPC 插件、废止 `ByteBudget`、改用标准工具链，绝大多数都将作废；
- [`src/sdk/`](../../../ng-gateway-xtask/src/sdk/)（23 文件 **8,973 行**）：围绕 `cdylib` C ABI 契约和发布清单的自写验证；
- [`src/package/`](../../../ng-gateway-xtask/src/package/)（5 文件 **1,481 行**）：已选用 `nfpm 2.49.2`（[`nfpm/mod.rs#L22`](../../../ng-gateway-xtask/src/package/nfpm/mod.rs#L22)），但手写了 155 行 `curl` 下载解压验 ELF 逻辑；
- **缺失标准配置文件**：经检查仓库根目录下 `deny.toml` = **不存在**，`.config/nextest.toml` = **不存在**，`.cargo/config.toml` 未启用 `mold`/`lld` 与 `sccache`。

### 行业权威工具链替换映射

| 现网 `xtask` 自研模块 / 缺失环节 | 2026 权威行业标准工具 | 版本 & License | 替代方式与核心收益 |
| :--- | :--- | :--- | :--- |
| `architecture/dependency_graph.rs` + `vendor_provenance.rs` + 许可证漏洞检查缺失 | **`cargo-deny`** + **`cargo-audit`** | `0.22.3` (`MIT OR Apache-2.0`) / `0.23.0` (`MIT OR Apache-2.0`) | 用 1 份声明式 `deny.toml` 替代数千行依赖治理代码：强制拦截非 Apache-2.0/MIT 许可证（**立刻暴露 `dnp3` 商业许可违规**）、拦截 `rustls-pemfile` 等 unmaintained crate、拦截重复版本 crate 与 RustSec CVE。 |
| `verify/libtest.rs` + `execution/` + `isolation/`（测试隔离调度，~7,500 行） | **`cargo-nextest`** | `0.9.154` (`MIT OR Apache-2.0`) | 行业标准**每测试独立进程隔离** + 高并发调度 + 超时/重试/慢测试报告 + JUnit XML 输出，测试提速 2x–4x，零自维护代码。 |
| 依赖清理检查（现网人工/脚本） | **`cargo-machete`** | `0.10.1` (`MIT`) | 秒级静态扫描 58 个 Cargo.toml 中的未使用依赖，CI 零耗时门禁。 |
| `sdk/` + `verify/abi/`（手写公共 API/ABI 兼容性检查，~10,364 行） | **`cargo-semver-checks`**（面向 `ng-gateway-sdk`）+ **`buf breaking`**（面向新 gRPC `.proto` 插件契约） | `0.52.0` (`MIT OR Apache-2.0`) / `buf` (`Apache-2.0`) | Rustdoc JSON 级精确 SemVer 破坏检测 + Protobuf 线缆兼容检测，彻底终结手写 ABI 校验器。 |
| 多 crate 工作区编译慢、feature 不统一导致重复编译 | **`cargo-hakari`** + **`sccache`** + **`mold` / `lld`** | `0.9.39` / `0.16.0` (`Apache-2.0`) / `mold` (`MIT`) | 58+ crate 大 Workspace 的编译加速铁三角：`cargo-hakari` 统一依赖 feature 消除重复构建；`sccache` 跨分支共享编译缓存；Linux CI 用 `mold`（macOS 用原生 ld64）把链接耗时从数十秒压至 1–3 秒。 |
| `package/nfpm/mod.rs`（自写下载器） | **保留 `nFPM` `2.49.2`**（或按需选用 `cargo-deb 3.8.0` / `cargo-generate-rpm 0.21.1`） | `nfpm` (`MIT`) | **推荐保留 `nFPM`**（一份 `nfpm.yaml` 同时出 `.deb`/`.rpm`/`.apk` 且完美支持 systemd unit、postinstall 脚本与 ARM64 交叉打包，远胜分别维护 `cargo-deb` + `cargo-generate-rpm`），只需删掉 `xtask` 里手写的 `curl` 下载逻辑，改由 CI Action（如 `goreleaser/nfpm`）直接安装。 |
| `architecture/authored/` 等 Rust 代码规范检查（24k 行） | **Rustc + Clippy workspace lints**（`Cargo.toml` `[workspace.lints]` + `clippy.toml`） | 内置 | `unwrap_used = "deny"`, `expect_used = "deny"`, `undocumented_unsafe_blocks = "deny"`, `disallowed_types/methods` 均可原生通过 `clippy.toml` 配置，彻底抛弃基于 `syn` 手写的 2.4 万行 AST 规则引擎。 |

- **结论**：`ng-gateway-xtask` 可从 **173,563 行压缩至 ~15,000–25,000 行**（仅保留真正业务专属的“一键开发构建/打包编排”和精简后的端到端集成测试入口，削减 **>85%**）。

---

## 6. 三张核心全景决策表

### 表 1：强烈建议立即替换为第三方权威库清单（高 ROI 删减）

| # | 现网自研模块 / 本地 Fork | 源码定位 | 可删 LOC | 推荐替换权威库 | 2026 版本 | License | 核心收益 |
| :---: | :--- | :--- | ---: | :--- | :--- | :--- | :--- |
| 1 | **`third-party/` 14 个基础库 Fork**（`tokio`/`sea-orm`/`sqlx-sqlite`/`actix-*`/`h2`/`http_02`/`flate2`/`triomphe`/`futures-intrusive`/`jmespath`/`pkcs5`/`scrypt`/`aws-lc-rs`） | [`Cargo.toml#L90-L157`](../../../Cargo.toml#L90-L157) | **~380,199** *(加协议 Fork 总计可清 >136万)* | 回归 crates.io 官方上游（Web 迁 `axum 0.8 + hyper 1.x`） | 各 crate 上游最新 | `MIT / Apache-2.0` | 彻底摘除升级地狱与安全补丁断层，恢复 MSRV/Rust 2024 平滑演进 |
| 2 | **`ng-gateway-xtask` 工程与校验轮子**（AST lint / 依赖图 / ABI / 测试调度 / TS 契约） | [`ng-gateway-xtask/src/`](../../../ng-gateway-xtask/src/main.rs#L1-L160) | **~148,000** *(含 TS 契约 4,443)* | `cargo-deny` + `cargo-nextest` + `cargo-semver-checks` + `cargo-machete` + `clippy.toml` + `utoipa` | `0.22.3` / `0.9.154` / `0.52.0` / `0.10.1` | `MIT OR Apache-2.0` | 维护成本断崖下降 -85%，CI 速度提升 2x–4x，自动拦截许可证/CVE |
| 3 | **`ng-gateway-web` 手写 `Decode` 宏与输入配额层**（`ingress/` + `extractors/`） | [`ingress/decode/mod.rs`](../../../ng-gateway-web/src/ingress/decode/mod.rs#L1-L180), [`types.rs`](../../../ng-gateway-web/src/ingress/decode/types.rs#L1-L180) | **~7,900** *(含 Decode 2,804)* | `axum 0.8` (`Json`/`Path`/`Query`/`DefaultBodyLimit`) + `serde` + `validator` / `garde` | `axum 0.8` / `validator 0.21` / `garde 0.23` | `MIT / Apache-2.0` | API 开发效率提升 3x，恢复字段级精准校验报错，消除重复 DTO 适配 |
| 4 | **`ng-gateway-runtime` 运行时包装库**（`admission`/`allocation`/`cancellation`/`cpu`/`supervision`） | [`ng-gateway-runtime/src/`](../../../ng-gateway-runtime/src/cancellation.rs#L1-L180) | **~7,000** | `tokio-util` (`CancellationToken`, `TaskTracker`) + `std::sync::Arc` + `spawn_blocking`/`rayon` | `tokio-util 0.7.20` | `MIT` | 解散整 crate，拔掉 `maitake-sync`/`triomphe`/`safer_owning_ref`/`unsize`/`fallible_collections` |
| 5 | **静态 UI 构建存储与服务层**（`ui-artifact` + `ui-manifest` + `web/static_ui` + `embed_ui`） | [`ui-artifact`](../../../ng-gateway-ui-artifact/src/lib.rs#L1-L180), [`static_ui/response.rs`](../../../ng-gateway-web/src/static_ui/response.rs#L1-L180) | **~4,600** | `rust-embed` + `tower-http::services::{ServeDir, ServeFile}` + `SetResponseHeaderLayer` | `8.13.0` / `0.6.11` | `MIT` | 消除 2 个无用 crate 及启动全量预压开销，原生标准 HTTP Range/304 |
| 6 | **前后端 TS 契约手写校验/生成链**（独立计入以便聚焦） | [`contract_codegen/mod.rs`](../../../ng-gateway-xtask/src/verify/contract_codegen/mod.rs#L1-L160), [`page_contract_codegen.mjs`](../../../ng-gateway-xtask/verification/contracts/page_contract_codegen.mjs) | **~4,000** *(已含在 #2)* | `utoipa` + `utoipa-axum` + `utoipa-scalar` + `openapi-typescript`（可选辅以 `ts-rs`） | `6.0.0` / `0.3.0` / `0.4.0` / `12.0.1` | `MIT OR Apache-2.0` | 路由与契约单一事实来源，自动产出 OpenAPI 3.1 交互文档与强类型前端 Client |
| 7 | **`ng-gateway-common/src/metrics/`**（老旧 `prometheus 0.14` + `RwLock` + 手写 proto） | [`metrics/mod.rs`](../../../ng-gateway-common/src/metrics/mod.rs#L1-L180), [`resource_quotas.rs`](../../../ng-gateway-common/src/metrics/resource_quotas.rs#L1-L120) | **~3,200** | **`prometheus-client`**（官方零全局锁）或 `metrics` + `metrics-exporter-prometheus` | `0.26.0` *(或 `0.25.1`/`0.19.0`)* | `Apache-2.0 OR MIT` | 消除热路径 `RwLock` 和 `protobuf` 依赖，强类型防高基数爆炸 |
| 8 | **`ng-gateway-repository/src/persistence/installation/`**（手写 DDL & Hash 校验） | [`installation/mod.rs`](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L1-L60) | **~2,500** | `sea-orm-migration` + SQLite WAL | `2.0.4` | `MIT OR Apache-2.0` | 打通老版本平滑增量升级，释放 71k `sea-orm` + 11k `sqlx-sqlite` Fork |
| 9 | **`ng-gateway-compression`**（自研 4 编码器配额包装） | [`ng-gateway-compression/src/lib.rs`](../../../ng-gateway-compression/src/lib.rs#L1-L207) | **2,473** *(+9,173 `flate2` Fork)* | `tower-http` (`compression-full`) + `async-compression` + 上游 `flate2`/`zstd` | `0.6.11` / `0.4.56` / `1.2.0` / `0.14.6` | `MIT / Apache-2.0 / BSD-3` | 整 crate 删除，零维护标准流式 HTTP 压缩与内容协商 |
| 10 | **ThingsBoard 手写分块 JSON Checkpoint Journal** | [`protocol_store/journal.rs`](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L1-L160) | **~1,800** | **`redb`**（或独立轻量 SQLite WAL 文件） | `5.0.1` | `MIT OR Apache-2.0` | ACID 单事务存取二进制状态，杜绝 32KB 分块 Base64 写放大与碎片 |
| 11 | **`ng-gateway-pki/src/certificate.rs` + `web/src/tls` 重复 X.509/配额层** | [`pki/src/certificate.rs`](../../../ng-gateway-pki/src/certificate.rs#L1-L180), [`web/src/tls/`](../../../ng-gateway-web/src/tls/crypto/mod.rs#L1-L160) | **~1,800** | 统一使用仓内已有 `x509-parser` + `rcgen` + `pem-rfc7468` / `rustls-pki-types` | `0.18.1` / `0.14.12` / `1.0.0` / `1.15.1` | `MIT OR Apache-2.0` | 消灭两套并行 ASN.1/X.509 依赖分裂，移除 4 个冗余密码学解析 crate |
| 12 | **Linux D-Bus 手写帧拦截与 `call_method` 反序列化**（`bus/*` + `settings_reply.rs`） | [`bus/frame.rs`](../../../ng-gateway-core/src/network/platform/bus/frame.rs#L1-L108), [`settings_reply.rs`](../../../ng-gateway-core/src/network/platform/settings_reply.rs#L1-L140) | **~1,600** | 仓内已有 `zbus` 原生 `Connection::system()` + `#[zbus::proxy]` | `6.0.0` | `MIT` | 删除 `rustix` socket 拦截和逐 1 字节握手读取，全强类型 D-Bus 代理 |
| 13 | **`ng-gateway-utils`**（`zip_stream` 759 + `log_files` 303 + 薄封装） | [`zip_stream/stored.rs`](../../../ng-gateway-utils/src/zip_stream/stored.rs#L1-L90), [`log_files.rs`](../../../ng-gateway-utils/src/log_files.rs#L1-L180) | **~950** | `async_zip`（或 `zip 9.10` `new_stream`）+ 标准 `std::fs` | `0.0.19` / `9.10.1` | `MIT` | 拔掉 `zip::unstable` 内部 API 依赖与 `futures-intrusive` Fork |
| 14 | **北向 `mapped_json` 引擎（`third-party/jmespath`）** | [`mapping/mod.rs`](../../../ng-gateway-northward-codec/src/mapping/mod.rs#L1-L160) | **6,525 Fork** *(+~1,500 首方)* | **`jaq-core`**（jq 引擎，推荐）或 `jpx-engine` | `3.1.2` *(或 `0.8.2`)* | `MIT` | 解锁算术单位换算与复杂对象构造，告别过时 JMESPath Fork |
| 15 | **配置加载来源追踪（`config` + 手工 `SettingValueSource`）** | [`settings/control.rs`](../../../ng-gateway-common/src/settings/control.rs#L1-L160) | **~400** | `figment`（保留 `toml_edit` 无损写回） | `0.11.0` | `MIT OR Apache-2.0` | 原生字段级 Provenance 来源追踪（Default/TOML/Env） |
| 16 | **登录限流（`auth/rate.rs`，HIGH-06 漏洞）** | [`auth/rate.rs`](../../../ng-gateway-core/src/auth/rate.rs#L1-L179) | **179** | `governor` + `tower_governor` | `0.10.4` / `0.8.0` | `MIT` / `MIT OR Apache-2.0` | 根治无 IP 隔离登录 DoS 漏洞，O(1) 无锁 GCRA 限流 + 标准 429 响应头 |
| 17 | **密码哈希（`bcrypt 0.19.3`）** | [`auth/mod.rs#L3`](../../../ng-gateway-core/src/auth/mod.rs#L3) | 替换升级 | **`argon2`**（Argon2id） | `0.6.0` | `MIT OR Apache-2.0` | 符合 OWASP 标准，抗 GPU/ASIC 破解，消除 72 字节密码截断隐患 |
| 18 | **北向 MQTT 客户端（`rumqttc-v4-next 0.34`）** | [`thingsboard/Cargo.toml#L26`](../../../ng-gateway-northward/thingsboard/Cargo.toml#L26) | 替换升级 | **`rumqttc-next` / `rumqttc-v5-next`** | `0.35.0` | `Apache-2.0` | 真正实现架构要求的 MQTT v5（属性/Topic Alias/Reason Code） |
| 19 | **南向 DNP3 非开源依赖（法务雷区）** | [`third-party/dnp3/LICENSE.txt`](../../../third-party/dnp3/LICENSE.txt#L1-L25) | **53,468 Fork** | `rusty-dnp3`（纯开源替换）或移出内置改外部可选商业插件 | 评估版 | `MIT OR Apache-2.0` | 消除 Apache-2.0 仓库捆绑“非商业/非生产”代码导致的严重法律风险 |

---

### 表 2：建议新增引入以大幅减负 / 增效的权威库与工具清单

| 类别 | 推荐库 / 工具 | 2026 版本 | License | 拟解决的核心工程痛点 |
| :--- | :--- | :--- | :--- | :--- |
| **Web 中间件全家桶** | `tower-http` (`compression-full`, `fs`, `limit`, `cors`, `trace`, `set-header`, `timeout`, `request-id`) | `0.6.11` | `MIT` | 一站式取代自研压缩、静态托管、Body 限流、安全响应头与 CORS |
| **限流安全** | `governor` + `tower_governor` | `0.10.4` / `0.8.0` | `MIT` / `MIT OR Apache-2.0` | 无锁 GCRA IP + 账号双维度防爆破与 API 限流 |
| **API 契约与文档** | `utoipa` + `utoipa-axum` + `utoipa-scalar` | `6.0.0` / `0.3.0` / `0.4.0` | `MIT OR Apache-2.0` | Axum 路由即 OpenAPI 3.1 契约，配合 `openapi-typescript` 自动生成 TS 客户端 |
| **现代密码学** | `argon2` | `0.6.0` | `MIT OR Apache-2.0` | OWASP 首推 Argon2id 密码存储 |
| **嵌入式状态库** | `redb` *(或 `fjall` 用于高频离线缓冲)* | `5.0.1` *(fjall `3.1.13`)* | `MIT OR Apache-2.0` | 替代插件手写分块 JSON Journal，提供纯 Rust ACID 本地状态与断网续传 |
| **表达式引擎** | `jaq-core` *(及可选 `cel` 用于报警规则)* | `3.1.2` / `0.16.1` | `MIT` | 替代过时 JMESPath Fork，支持算术/函数/复杂 JSON 变换与安全沙箱求值 |
| **协议编码提效** | 全协议栈推广 `num_enum` + `bitfield-struct`（仓库已在 `iec104` 引入） | `0.7.6` / `0.13.0` | `MIT OR Apache-2.0` | 消灭其余 5 个自研协议栈中手写 `TryFrom` 与位掩码样板代码 |
| **工程治理铁三角** | `cargo-deny` + `cargo-audit` + `cargo-machete` | `0.22.3` / `0.23.0` / `0.10.1` | `MIT OR Apache-2.0` | 许可证/安全漏洞/死依赖自动化 CI 门禁（彻底取代 `xtask` 依赖检查） |
| **测试与 SemVer** | `cargo-nextest` + `cargo-semver-checks` | `0.9.154` / `0.52.0` | `MIT OR Apache-2.0` | 进程隔离加速单测 + 自动检测 SDK 破坏性变更 |
| **编译加速三件套** | `cargo-hakari` + `sccache` + `mold` (Linux) | `0.9.39` / `0.16.0` / system | `Apache-2.0` / `MIT` | 58+ crate 大工作区构建/链接时间压缩 50%–70% |
| **云原生可观测（可选）** | `opentelemetry` + `opentelemetry-otlp` | `0.33.1` | `Apache-2.0` | 为企业级集群部署提供 OTLP 分布式链路与指标推送（与 `prometheus-client` 互补） |

---

### 表 3：生态无更好替代、自研属于核心护城河必须保留清单

| # | 模块 / 组件 | 源码定位 | LOC | 必须保留自研的硬核理由 |
| :---: | :--- | :--- | ---: | :--- |
| 1 | **IEC 61850 全栈协议引擎**（含自研有界 BER、MMS、GOOSE、SCL、NSD 校验、工程比对） | [`ng-gateway-protocols/iec61850`](../../../ng-gateway-protocols/iec61850/src/ber.rs#L1-L160) + [`southward/iec61850`](../../../ng-gateway-southward/iec61850) | 102,494 | Rust 生态无同等完整度 Apache-2.0 替代（C 库 `libiec61850` 为 GPLv3）；BER 不定长与现场 IED 容错无法被 `der` 替代；网关面向电力变电站的核心壁垒 |
| 2 | **IEC 60870-5-104 协议栈** | [`ng-gateway-protocols/iec104`](../../../ng-gateway-protocols/iec104/src/frame.rs#L1-L35) + [`southward/iec104`](../../../ng-gateway-southward/iec104) | 21,567 | 成熟 sans-I/O 实现，已涵盖完整监视/控制/文件传输与滑动窗口，远比社区零星 crate 完备且无商业许可风险 |
| 3 | **Siemens S7 协议栈 + 批读合并规划器** | [`ng-gateway-protocols/s7`](../../../ng-gateway-protocols/s7/src/pdu.rs#L1-L35) + [`southward/s7`](../../../ng-gateway-southward/s7) | 10,145 | 针对网关多点位优化的 `planner.rs` 合并读与 PDU 切分是工业采集吞吐核心，生态现有 crate 缺乏该能力 |
| 4 | **Mitsubishi MELSEC MC（1E/3E/4E）协议栈** | [`ng-gateway-protocols/mc`](../../../ng-gateway-protocols/mc/src/frame.rs#L1-L35) + [`southward/mc`](../../../ng-gateway-southward/mc) | 8,564 | 完整 1E/3E/4E 帧、批读规划与随机读，远超 crates.io 零星小型包装 |
| 5 | **DL/T 645（97/07）与 CJ/T 188（04/18）国标表计协议栈** | [`protocols/dlt645`](../../../ng-gateway-protocols/dlt645/src/frame.rs#L1-L35), [`protocols/cjt188`](../../../ng-gateway-protocols/cjt188/src/frame.rs#L1-L35) | 14,354 | crates.io 几乎空白，中国能源/水务/电力物联网网关刚需护城河 |
| 6 | **北向零分配流式 Uplink 编码器**（`BorrowedWireEnvelope`） | [`northward-codec/src/codec/mod.rs`](../../../ng-gateway-northward-codec/src/codec/mod.rs#L1-L140) | ~617 | 直接借用 `DeliveryView` 流式直写 `serde_json` 字节流，性能已达理论最优且零额外依赖 |
| 7 | **基于 `ArcSwapOption` 的轻量无锁内存 RBAC**（删配额代码后） | [`core/src/auth/policy.rs`](../../../ng-gateway-core/src/auth/policy.rs#L24-L180) | ~220 *(精简后)* | 纳秒级无锁热路径鉴权 + 权限投影哈希，显著优于重型 `casbin-rs`（带异步锁与脚本引擎） |
| 8 | **严格 PEM 业务角色校验器**（`ng-gateway-pki/src/pem.rs`） | [`pki/src/pem.rs`](../../../ng-gateway-pki/src/pem.rs#L1-L180) | ~200 *(精简后)* | 底层复用 `pem-rfc7468`，上层强化私钥唯一性与证书链顺序安全策略，无冗余造轮子 |
| 9 | **Excel 点表安全防炸弹预检**（`calamine` + `rust_xlsxwriter` 外壳） | [`sdk/src/ui_schema/workbook/mod.rs`](../../../ng-gateway-sdk/src/ui_schema/workbook/mod.rs#L1-L160) | ~400 *(删配额后)* | 底层已用生态权威库，上层防 ZIP 压缩比炸弹与 XML 深度炸弹对管理端上传至关重要 |

---

## 7. 需要用户拍板的 6 个关键选型分歧点

以下 6 项在行业内均有各自强有力的权威方案，涉及架构偏好、许可证合规或前端生态协同，建议由用户明确拍板后再落地实施：

1. **【合规紧急】南向 DNP3 驱动的法律风险处置（`third-party/dnp3` 为非商业/非生产协议）**：
   - **选项 A（彻底开源合规）**：调研并用 MIT/Apache-2.0 的 `rusty-dnp3` 重写驱动适配层（风险：社区成熟度低于 Step Function I/O，需实机测试）；
   - **选项 B（架构解耦，推荐）**：将 DNP3 移出 Apache-2.0 主仓的内置静态驱动列表，转为**独立外部 gRPC 插件仓库**（明确声明需用户自购 Step Function I/O 商业许可），主仓 `cargo-deny` 严格封禁非开源许可证。
2. **前后端 TypeScript 契约同步方案**：
   - **选项 A（推荐）**：`utoipa 6.0` + `utoipa-axum 0.3` + `utoipa-scalar 0.4` 生成 OpenAPI 3.1 → 前端 `openapi-typescript`（兼顾对外 REST 文档与前端强类型 fetch）；
   - **选项 B**：仅用 `ts-rs 12.0` 直出 `.ts`（最轻量、对复杂 Rust Enum 支持最完美，但无 OpenAPI 交互文档）；
   - **选项 C**：混合方案——REST 用 `utoipa + openapi-typescript`，WebSocket 实时推送消息体用 `ts-rs`。
3. **指标库选型（替换 `prometheus 0.14`）**：
   - **选项 A（推荐）**：Prometheus 官方 **`prometheus-client 0.26.0`**（零全局锁、编译期强类型标签、完美契合现有显式 `NGMetricsHub`）；
   - **选项 B**：**`metrics 0.25.1` + `metrics-exporter-prometheus 0.19.0`**（门面解耦，方便未来向 StatsD/Datadog/OTLP 切换，但标签校验偏运行时）。
4. **北向 `mapped_json` 表达式引擎（废止 `third-party/jmespath` Fork 后）**：
   - **选项 A（推荐）**：升级为 **`jaq-core 3.1.2`**（jq 语法，功能全面超越 JMESPath，原生支持单位换算与对象重塑，但现有 JMESPath 规则需破坏性迁移）；
   - **选项 B**：使用 **`jpx-engine 0.8.2` / 上游 `jmespath`** 保持 100% 现有 JMESPath 语法不变；
   - **选项 C**：`jaq-core` 负责 JSON 负载映射 + 引入 **`cel 0.16.1`** 负责未来边缘侧报警/过滤条件判断。
5. **插件本地运行时状态存储（取代 ThingsBoard 2,052 行分块 JSON Journal，兼顾未来断网续传）**：
   - **选项 A（推荐）**：引入 **`redb 5.0.1`**（纯 Rust ACID CoW B+ 树，零 C 依赖、极省内存、单文件强一致）；
   - **选项 B**：复用 SQLite（独立 `runtime-state.db` WAL 文件，零新增存储引擎，便于现场 `sqlite3` 排查）；
   - **选项 C**：若规划支持 >10 万条/秒、GB 级高吞吐离线时序断网续传，直接引入 **`fjall 3.1.13`**（纯 Rust LSM-tree）。
6. **输入 DTO 校验库（伴随废止手写 `Decode` 2,804 行）**：
   - **选项 A**：沿用仓内已引入的 **`validator 0.21.0`**（零新增依赖、迁移最快）；
   - **选项 B**：切换至更现代的 **`garde 0.23.0`**（支持带 Context 校验与更清晰的错误结构）。
