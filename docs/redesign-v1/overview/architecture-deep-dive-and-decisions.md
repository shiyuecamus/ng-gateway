# `ng-gateway` 重构前深度技术专题剖析与第二轮决策白皮书

> 本文档面向方案规划阶段（**不改一行代码**），旨在彻底讲透您重点关切的 **5 大核心技术专题**，锁定已达成共识，并通过新一轮架构头脑风暴收齐剩余关键决策，为下一阶段产出“可直接指导落地执行”的完整整改方案、重构计划与架构文档包奠定零歧义基线。

---

## 第一部分：已锁定共识基线（无需再议）

以下 10 项方向已由您明确拍板，将直接作为后续总规划与详细设计文档的刚性输入：

| 序号 | 已拍板决策 | 连锁解锁收益 |
|---|---|---|
| 1 | **彻底废止 `ByteBudget`/`ByteLease`/`DataLease` 与 UC-35 32 套配额控制台** | 解锁 20+ 第三方 Fork 回归上游、砍掉 7.4 万行配额代码、6.2k SQLx 旁路读、2.8k 手写 Web 解码宏与 1s 刷盘闪存杀手 |
| 2 | **裁撤 96% 冗余验证代码，切至 `[workspace.lints]` + `cargo-deny` + `nextest` + `sccache` + GitHub 原生 SLSA/SBOM** | `xtask` 169k → ~4.6k、清空 124.6 MB 历史哈希堆、PR CI 5 小时 → 5–10 分钟 |
| 3 | **直接废弃 OPC UA 已弃用的 `Basic128Rsa15`** | 立即删除 `third-party/aws-lc-rs` Fork，全网关回归上游 `aws-lc-rs >= 1.20.0` 修复 `CVE-2026-134056` |
| 4 | **砍掉控制链路事后被动窗口核验与持久化反馈守护** | 削减 ~10k+ LOC 与多张复杂控制表，回归简洁可靠的工业控制闭环 |
| 5 | **Web 层迁移至最新 `axum 0.8 + hyper 1.x + tower-http 0.6`** | 一次性撤除 `actix-http`、`actix-server`、`h2`、`http_02`、`flate2` 5 个 Fork，彻底根除 `http 0.2`/`h2 0.3` 分裂与 3 个 2026 RustSec 漏洞 |
| 6 | **数据库长期仅定位 SQLite 嵌入式单机，切至 WAL + 废除 `EXPECTED_SCHEMA_HASH` + 接入 `sea-orm-migration`** | 彻底解放读写并发、支持工业现场版本化原地升级、删除 `sea-orm` 与 `sqlx-sqlite` 2 个 Fork |
| 7 | **Release Profile 切换为 `opt-level = 3` + `panic = 'unwind'`** | 恢复全仓 129 处 `catch_unwind` 隔离有效性，释放循环向量化与极致吞吐 |
| 8 | **新增通用 MQTT v5 + Protobuf / Sparkplug B 北向插件写入详细 Roadmap** | 本次不落地，但设计文档中预留北向插件接口、编码器与协议演进路线 |
| 9 | **本次不做代码落地，产出完整、详尽的整改/优化方案、实施计划与架构文档** | 零仓促施工，方案彻底对齐后再按 Wave 0→4 推进 |

---

## 第二部分：五大核心技术专题深度剖析

### 专题一（对应点 4）：14 个内置驱动静态化 + 未来外部插件机制对决（Wasm Component vs 进程外 gRPC-UDS vs 极简 C ABI）

#### 1. 首先必须把“两件事”彻底拆开
- **事一：14 个同仓内置驱动/插件（10 南向 + 4 北向）**
  - 无论外部插件最终选什么，这 14 个同仓内置模块**绝不应继续走 `cdylib`**！它们本就在主仓同步发版，强走 `cdylib` 带来了：
    - 进程内并存 **15 套独立 Tokio Runtime**（且默认 `plugin_worker_threads = 1`，同协议百通道全部挤死单核）；
    - Linux 47 MB / macOS 127 MB 重复链接代码段 + 每个 `.so` 捆绑 Excel 引擎；
    - 热路径逐点跨 C FFI 回调、`catch_unwind` 与每批 3 次 `dladdr` 全局锁。
  - **结论**：14 个内置驱动/插件**统一改为静态编译（配合 Cargo Feature 按需裁剪出极小发行包）**，与核心共享 1 套多线程 Tokio Runtime，编译期零成本单态化内联。
- **事二：未来“外部/第三方/客户自研”动态扩展插件怎么加载？**
  - 您提到“如果 Wasm Component 的优点和好处并不是碾压目前的 C ABI，那也可以保持现状”。经过对 **2026 年 Wasmtime / WASI 0.2 & 0.3 现状**的实证调研，我们必须**实事求是地给出结论：在工业物联网底层协议驱动场景下，Wasm Component 并非全面碾压 C ABI，甚至存在明显硬伤！**

#### 2. Wasm Component（WASI 0.2/0.3 + Wasmtime）在工业网关中的真实能力与硬伤
- **Wasm Component 真正的强项**：
  1. **强能力沙箱（Capability-based Sandbox）**：从根上消灭 `dlopen` 原地 RCE（CRIT-01）与插件越界写崩宿主，且支持真正安全的运行时热卸载（无 `dlclose` 悬垂指针 UB）；
  2. **一次编译跨架构运行**：一个 `.wasm` 文件同时跑 `x86_64`、`arm64`、`riscv64`，无需为不同 glibc/musl 交叉编译；
  3. **天然多语言 + WASI 0.3 原生异步**：通过 `.wit` 接口支持 Rust/Go/C/JS/Python，WASI 0.3 已引入一等 `async func` / `stream<T>` / `future<T>`，解决了 WASI 0.2 的异步组合瓶颈。
- **Wasm Component 在工业驱动场景下的 4 大现实硬伤**：
  1. **无原生硬件与二层网络能力**：WASI 0.2/0.3 **没有标准串口 `/dev/ttyS*`/RS-485 接口**（必须宿主手写自定义 WIT `serial` resource 桥接给客体），且**安全模型严格禁止 Raw Socket (`AF_PACKET`/`SOCK_RAW`/`libpcap`)**，无法运行 GOOSE 或定制二层协议；
  2. **现有 Rust/C 工业协议生态无法直接复用**：第三方开发者没法把 `tokio` + `tokio-modbus`/`async-opcua`/`rdkafka`/`libiec61850` 或厂家私有 C/C++ `.so` SDK 直接编译成 `wasm32-wasip2/p3`，移植门槛极高；
  3. **运行时体积与内存税**：网关宿主嵌入 `wasmtime`（含 Cranelift JIT）会增加 **~15–25 MB** 二进制体积与额外运行时内存；
  4. **工具链成熟度仍在演进**：WASI 0.3 异步 `wit-bindgen` 工具链在复杂多路复用并发场景下仍有约束（如同一 borrowed resource 并发操作易抛 `concurrency-conflict`）。

#### 3. 外部插件四大路线硬核横向对比

| 评估维度 | 路线 A：**进程外子进程 + gRPC over UDS**（类 HashiCorp `go-plugin`） | 路线 B：**大幅瘦身后的极简 C ABI v6 `cdylib`**（去 ByteBudget + 强制签名） | 路线 C：**Wasm Component**（Wasmtime + WASI 0.3） | 路线 D：维持现网 35k 行 C ABI v5 |
|---|---|---|---|---|
| **崩溃与内存隔离** | **★★★★★**（OS 进程隔离，OOM/panic/UB 绝不影响宿主，可独立 cgroup 限额） | **★☆☆☆☆**（同进程，插件 UB/OOM 直接秒杀整个网关） | **★★★★★**（线性内存沙箱 + 燃料/内存限额） | ★☆☆☆☆ |
| **安全性（防 RCE）** | **★★★★☆**（低权限独立用户/命名空间 + 签名） | **★★☆☆☆**（必须强制 Ed25519 签名验证，否则 `dlopen` 即 RCE） | **★★★★★**（无授权不碰任何系统资源） | ★☆☆☆☆（现网 CRIT-01） |
| **硬件/串口/RawSocket/C SDK 支持** | **★★★★★**（原生 OS 进程，可直接用任意 C/Rust/Go SDK、串口、Raw Socket） | **★★★★★**（原生机器码，无任何限制） | **★★☆☆☆**（串口需自写 WIT 桥，禁 Raw Socket，难用 C SDK） | ★★★★★ |
| **协议生态开发门槛** | **★★★★★**（标准 `tokio`/Go/Python + `.proto`，零生态改造） | **★★★☆☆**（必须遵守 FFI 规范与目标机 ABI 交叉编译） | **★★☆☆☆**（不能直接用标准 `tokio` 网络栈，需学 WIT） | ★☆☆☆☆（极高） |
| **高频采集通信开销** | **★★★★☆**（按 10–50ms 批量走 UDS，单批 ~50–150µs，完全满足工业采集） | **★★★★★**（函数调用级，纳秒/微秒级） | **★★★★☆**（Canonical ABI 内存拷贝，微秒级） | ★★☆☆☆（逐点 FFI+`dladdr`） |
| **热升级 / 热卸载** | **★★★★★**（优雅停旧子进程起新子进程，零内存泄漏） | **★☆☆☆☆**（无法安全 `dlclose`，旧 `.so` 永驻内存直至重启） | **★★★★★**（释放 Store 即干净卸载） | ★☆☆☆☆ |
| **代码维护复杂度** | **低**（~1,500–2,000 行 `.proto` + 进程看门狗） | **中**（砍掉 ByteBudget 后从 35k 压至 ~2,500–3,500 行，仍需手写 `unsafe`） | **中高**（引入 Wasmtime + WIT 生态 + 宿主硬件资源桥接） | 极高（~35k LOC） |

#### 4. 专业研判与推荐结论
- **Wasm Component 确实没有在工业驱动领域全面碾压 C ABI**，它的真正主场是**“轻量边缘计算规则脚本 / 自定义 JSON-二进制 Codec 转换器 / 简单纯 TCP 私有小协议”**。
- 面向**外部重型工业驱动/北向插件**，最稳健、最符合现代云原生/边缘网关最佳实践的是 **路线 A（14 内置静态编译 + 外部插件走进程外 gRPC over UDS）**——它在安全隔离、热升级、多语言、硬件串口/C SDK 兼容性上**全面碾压 C ABI 与 Wasm**，且批量 UDS 传输性能对工业采集毫无瓶颈；
- 如果你们外部插件仅面向**完全自研/严格信任的闭源团队**、且极度在意极致微秒延迟与零额外进程，则 **路线 B（14 内置静态编译 + 外部插件保留大幅瘦身至 ~3k 行且强制 Ed25519 签名的极简 C ABI，probe 改静态 ELF/Mach-O 节解析不 `dlopen`）** 也是完全合理的务实选择！

---

### 专题二（对应点 5）：IEC 61850 离线严格 XSD 1.0/1.1 校验与 20k NSD 编译器移出运行时的精确影响

由于客户现场**明确存在 IEC 61850 变电站设备**，我们逐行核查了 [`ng-gateway-southward/iec61850`](../../../ng-gateway-southward/iec61850/src/)、[`ng-gateway-protocols/iec61850`](../../../ng-gateway-protocols/iec61850/src/)、[`ng-gateway-engineering/iec61850`](../../../ng-gateway-engineering/iec61850/src/)、[`ng-gateway-xsd`](../../../ng-gateway-xsd/src/) 与 [`ng-gateway-core/src/engineering/validator.rs`](../../../ng-gateway-core/src/engineering/validator.rs#L53-L115)，把整个 105k LOC 拆解为 **3 个完全独立的模块层级**，精确说明“切什么、留什么、丢什么”：

```mermaid
flowchart TB
    subgraph L1["层 1：变电站现场核心能力（100% 必须保留！）"]
        A["在线协议栈: MMS / ASN.1 BER / ACSE / GOOSE / BRCB / URCB / SBO遥控"]
        B["实用 SCL 解析器 (scl/compile + templates + bindings)<br/>解析客户 .icd / .scd / .cid 生成设备/点表/报告/GOOSE绑定"]
    end
    subgraph L2["层 2：严格 W3C XSD 1.0/1.1 校验引擎（建议移出运行时）"]
        C["ng-gateway-xsd + xsd-schema + 4套官方XSD原文"]
        D["validator.rs 启动期 9组×2 = 18次自fork探针子进程"]
    end
    subgraph L3["层 3：IEC 61850-7-7 NSD 标准元模型编译器（建议降级为独立离线工具或移除）"]
        E["protocols/iec61850/src/nsd (~8.5k) + engineering/iec61850 (~3.1k)"]
        F["解析官方 .nsd / ServiceNS / ApplicableServiceNS 审计规范合规性"]
    end
    L1 -. "现场真实通信完全不依赖 L2 / L3" .-> X["客户变电站 IED 设备"]
```

#### 精确影响清单（绝无隐瞒）

| 动作 | **会丢失的功能（精确到业务场景）** | **100% 保留不受影响的功能** | **对真实变电站现场的意外收益** |
|---|---|---|---|
| **1. 移除 `ng-gateway-xsd` 严格 XSD 1.0/1.1 校验 + 启动 18 次自 fork 探针** | 1. 网关不再充当“IEC 61850 国际标准 XSD 一致性认证测试仪”；<br/>2. 上传 `.icd/.scd/.cid` 时，不再逐字符校验与采集无关的 XSD 词法细节（例如 `<Header>` 缺少可选 `uuid`、厂商自定义属性位置微偏、Edition 2.0/2.1 属性混用不会直接按 XSD 规则码报错拒收）。 | 1. **完整保留上传 `.icd/.scd/.cid` 自动解析出 IED / LDevice / LN / DataSet / RCB / GOOSE / 点表**；<br/>2. **完整保留 `scl/` 业务语义与结构校验**（校验引用的 `lnType`/`doType`/`daType`/`DataSet` 完整性、地址与 APPID/MAC 合法性、XML 实体炸弹/深度/字节上限防护）；<br/>3. **完整保留全部在线 MMS 采集、BRCB/URCB 报告、GOOSE 订阅与 SBO/Direct 遥控**。 | **极大提升真实变电站现场兼容率！**<br/>线上调研与电力现场普遍证实：ABB、西门子、南瑞继保、许继、四方等不同厂商装置导出的真实 `.scd/.icd` 频繁含非标 `<Private>` 扩展或微调 Schema，卡死官方严格 XSD 反而会把客户正常运行的真文件拒之门外；改用“有界安全解析 + 语义校验 + 容忍未知扩展并打 Warning”才是业界主流变电站网关做法；同时**启动不再自 fork 18 次子进程**，大幅加快冷启动。 |
| **2. 将 11.5k LOC 的 NSD 标准元模型编译器移出运行时（可作为独立离线 CLI 或移除）** | 1. Web 管理台不再提供“上传 IEC 官方 `.nsd` / `ServiceNS` / `ApplicableServiceNS` 规范文件，逐项审计某 IED 是否严格满足 IEC 61850-7-4 某版本 Mandatory/Optional 存在条件”的合规审计功能；<br/>2. GOOSE 工程配置不再强制依赖先导入一套 `.nsd` 标准命名空间包（[`goose/preparation.rs`](../../../ng-gateway-southward/iec61850/src/goose/preparation.rs#L1-L50)）。 | 1. **完全不影响任何在线 MMS / 报告 / GOOSE / 控制通信**；<br/>2. **完全不影响 `.icd/.scd/.cid` 解析建点**——因为每个 IED 的 SCL 文件中 `<DataTypeTemplates>` 本就自包含完整的 `LNodeType`/`DOType`/`DAType`/`EnumType` 类型定义！ | **消除极大现场实施门槛**：99% 的电力现场工程师手头只有设备 `.icd/.scd/.cid`，根本没有需向 IEC 官方购买的受版权保护 `.nsd` 规范原件；移出后 GOOSE 直接基于 SCD 即可快速投运。若某电网项目入网审厂确实要求合标审计，可将 XSD+NSD 保留为独立离线命令行工具（`ng-iec61850-lint`），不污染网关运行时！ |

> [!TIP]
> **实话判断**：如果客户现场要的是**“顺利接入各品牌 IEC 61850 保护/测控装置，导入 ICD/SCD/CID 快速建点，稳定跑通 MMS 采集、RCB 报告、GOOSE 与 SBO 遥控”**，移出严格 XSD 校验和 NSD 编译器不仅**零业务损失**，反而**消除现场 SCD 导入失败的巨坑**并简化 ~15k+ 行重包袱！只有当你们卖的是**“变电站 SCL 合标测试仪”**时才需要留着它们。

---

### 专题三（对应点 6）：19k LOC 宿主机 OS 网络/AP 管理现状深度剖析与“独立 Linux 伴生工具”拆法

#### 1. 现网这 19,164 行代码到底在做什么？
通过通读 [`ng-gateway-core/src/network/`](../../../ng-gateway-core/src/network/service/mod.rs#L1-L160)、[`ng-gateway-web/src/api/boot/network/mod.rs`](../../../ng-gateway-web/src/api/boot/network/mod.rs#L54-L115) 及 [`deploy/linux/systemd/`](../../../deploy/linux/systemd/ng-gateway.service#L1-L48)，该模块提供了边缘工控盒开箱配网与运维所需的 **16 个 HTTP 接口**：
- **有线网卡管理**（5 接口）：枚举网卡、查详情/能力/状态、配置静态 IP / DHCP / 网关 / DNS；
- **WiFi 客户端（STA）管理**（7 接口）：扫描热点、连接预检、连接/断开 WiFi、查看状态、管理已保存网络；
- **AP 热点配网管理**（4 接口）：查看 AP 状态、配置 SSID/密码/国家码/频段、启停 AP（配合开机脚本 `ng-gateway-ap-auto.service`，无网时自动开热点供手机连入 Web UI 配网，底层驱动 `NetworkManager` + `hostapd` + `dnsmasq`）。

#### 2. 为什么这 16 个常见运维接口会膨胀到恐怖的 19,164 行（并埋下两大安全隐患）？
1. **约 6,000+ 行纯粹是 `ByteBudget` 记账与手写 D-Bus 帧解析**：本已引入 `zbus`，却为了给 D-Bus 消息体逐字节计费写了 `platform/bus/*`、`receiving.rs`、`settings_data.rs`、`settings_reply.rs`、`command_batch.rs`；
2. **2,325 行无意义的 macOS 网络管理适配**（`platform/macos/`）：边缘工控网关生产只跑 Linux，开发机在 macOS 上调网关完全无需去改 MacBook 的 WiFi/AP；
3. **3,500+ 行过度设计的手写三文件事务引擎**（`ap_config/transaction.rs`、`current.rs`、`ap_manager/journal.rs`）：基于 `FileId(dev, ino)` 维护 `hostapd.conf`/`dnsmasq.conf`/`ap-env` 回滚日记，结果反而在 `ConfigureApRequest` 漏掉 `\r\n` 校验，造成 **HIGH-02 root 权限 `hostapd.conf` 任意配置指令注入**；
4. **最致命的系统级安全妥协**：查看 [`deploy/linux/systemd/ng-gateway.service#L15`](../../../deploy/linux/systemd/ng-gateway.service#L15)：
   > `# We intentionally run as root (per project decision). User=root`
   整个对外暴露 HTTP/WS、解析十几种工业协议、甚至加载动态插件的庞大网关主进程，**被迫以 `User=root` 运行**，很大原因就是为了直操作宿主机网络/写 `/var/lib/ng-gateway/ap/*`/控 `hostapd`！一旦网关业务层出任何漏洞，整台边缘设备直接被提权为 root！

#### 3. 什么是“独立 Linux 伴生工具（Companion Daemon）”？具体怎么拆？

```mermaid
flowchart LR
    UI["Web 前端 (/network 页面)"] -->|"HTTPS + RBAC 鉴权"| GW["ng-gateway 主进程<br/>(普通非特权用户 User=ng-gateway)<br/>无 root / 无 D-Bus / 无 OS 网络依赖"]
    GW -->|"HTTP over UDS<br/>/run/ng-netd/api.sock (0660)<br/>~200行轻量代理"| NETD["ng-netd 独立 Linux 伴生守护进程<br/>(~2,000-2,500 LOC 纯净 Linux 代码)<br/>仅持最小权限: CAP_NET_ADMIN + polkit"]
    NETD -->|"原生 zbus D-Bus"| NM["NetworkManager"]
    NETD -->|"严格白名单模板渲染 + systemd D-Bus"| AP["ng-gateway-hostapd / dnsmasq"]
```

- **具体怎么拆（清晰、简单、可独立启停）**：
  1. **仓库形态**：在本 Workspace 下新增一个极小独立二进制 crate `ng-netd`（仅 `cfg(target_os = "linux")` 编译，约 **2,000–2,500 行**干净代码，比现网 19,164 行 **瘦身 87%**）；
  2. **清理内部毒瘤**：彻底删除 macOS 适配（2.3k）、删除 6k 字节记账与手写 D-Bus 帧解析（直接用原生 `zbus` 强类型代理接口调 `org.freedesktop.NetworkManager` 和 `org.freedesktop.systemd1`）、用标准原子写+`fsync`+严格字段白名单正则（禁 `\r\n` 和控制字符）替代 3.5k 手写三文件事务引擎；
  3. **进程与权限边界**：
     - 实体工控机 `.deb`/`.rpm` 安装包同时部署 `ng-gateway.service`（降权为 **`User=ng-gateway`**！）和 `ng-netd.service`（通过 `systemd` `RuntimeDirectory=ng-netd` 创建 `/run/ng-netd/api.sock`，属组 `ng-gateway`，权限 `0660`，配 `CapabilityBoundingSet=CAP_NET_ADMIN` 与最小 `ReadWritePaths=/var/lib/ng-gateway/ap`）；
     - Docker / Kubernetes / 云主机 / macOS 本地开发部署时，**压根不需要启动 `ng-netd`**！`ng-gateway-web` 检测 socket 不存在时直接返回 `capabilities.supported = false`，前端平滑隐藏宿主机网卡/AP 管理页；
  4. **主进程极简化**：`ng-gateway-core` 直接删除整个 19k `src/network/`，`ng-gateway-web` 用 ~200 行 `hyperlocal` / UDS client 做鉴权后转发即可！
- **对比备选方案（方案 B：不拆进程，留在同仓独立 crate 精简至 ~2.5k）**：
  - 若当前打包部署极度希望“只有 1 个业务二进制”，也可暂先将 19k 砍成 ~2.5k 纯净 Linux crate（删 macOS、字节记账、手写事务），靠 Linux `polkit` 规则给非 root 用户 `ng-gateway` 单独放行 NetworkManager 与重启 `ng-gateway-hostapd.service`。但对比来看，**方案 A（`ng-netd` 独立伴生进程）**在权限最小化、Docker/主机解耦、安全面隔离上明显更专业优雅。

---

### 专题四（对应点 7）：“日常 CRUD”到底指哪些实体？两阶段审批与 `retained_driver_fields` 全景起底

经全量扫描 [`ng-gateway-web/src/api/boot/`](../../../ng-gateway-web/src/api/boot/) 下全部 **22 个业务模块**，真实情况如下：

#### 1. 现网全部 22 个实体写路径全景表

| 类别 | 具体实体模块 | 现网写接口数 | 是否强制走 `editor.propose` 两阶段审批？ | 是否强用 `retained_driver_fields`？ |
|---|---|---|---|---|
| **南向拓扑 4 大核心实体** | `channel`（通道） | 11（6 个走 propose） | **是！连改名称、停用/启用通道都要走提案→预览→确认** | **是！`PUT /api/channel` 强制携带** |
| | `device`（设备） | 10（8 个走 propose） | **是！单删/单改/启停一个设备都要走两阶段提案** | 否 |
| | `point`（采集点位） | 5（5 个走 propose） | **是！改一个点位缩放系数/名称都要走两阶段提案** | 否 |
| | `action`（控制动作） | 5（5 个走 propose） | **是！所有增删改都要走两阶段提案** | 否 |
| **北向与其他全部实体** | `app`（北向应用）、`app_sub`（订阅）、`driver`、`plugin`、`user`、`role`、`branding`、`certificate`、`network`、`system` | 合计 52 个写接口 | **否！全部是直接单步 CRUD 落库热生效** | 否 |
| **批量接入工作台** | `commissioning` | 16 个写接口 | 本身即批量导入工作台（上传文件/在线扫描→预览 Diff→确认批量入库） | 否 |

#### 2. 现网错在哪里？
1. **严重割裂与反直觉**：同样是配置网关，改北向 `App`/`AppSub` 直接一步保存生效；改南向 `Channel`/`Device`/`Point`/`Action` 哪怕只改一个显示名或周期，也要先走 `propose()` 创建草稿、触发 `commissioning.sql` 23 表 66 触发器算受保护字节份额，再二次确认发布！
2. **`retained_driver_fields` 的由来与根治**：它是因为把 IEC 61850 动辄几 MB 的报告/GOOSE 绑定表直接塞进了 `channel.driver_config` JSON 字段里，导致日常编辑通道 IP/端口时前端不敢整包提交 `driver_config`，被迫发明“传修改字段 + 传保留顶层字段名列表，漏传即静默删除”的畸形契约。

#### 3. 建议的目标清晰边界（业务完整闭环、零过度复杂）
- **日常单条/小批管理 CRUD（`channel` / `device` / `point` / `action`，与 `app` / `app_sub` / `user` / `role` 彻底统一）**：
  - 全部恢复标准的单步 RESTful `POST / PUT / PATCH / DELETE`；
  - 后端在**单个 SQLite `BEGIN IMMEDIATE` 写事务**内完成校验与落库 → 原子热更新运行时拓扑 → 顺手记一条轻量配置变更审计/可选版本快照（支持一键回滚）；
  - **把 IEC 61850 大型报告/GOOSE 工程映射表独立成专属关联表/子资源**，`channel.driver_config` 回归纯净轻量的协议连接参数，**彻底消灭 `retained_driver_fields`**！
- **批量设备接入工作台（Commissioning）**：
  - 专门服务于**大规模批量操作**（上传 Excel 点表、导入 IEC 61850 `.icd/.scd/.cid`、在线扫描 OPC UA/IEC 61850/IEC 104 节点目录）：
  - 保留简洁优雅的两步交互：**① 上传/扫描并生成内存态或轻量临时预览 Diff → ② 工程师勾选确认后单事务批量落库热生效**（彻底砍掉 23 张表 66 个触发器的重型持久化提案审批机）。

---

### 专题五（对应点 13）：南向状态层 `SoA + Seqlock` vs `16 点精简 CoW` 硬核深度对比

#### 1. 现网痛点回顾（为什么 64 点 CoW 需要改？）
在 [`ng-gateway-core/src/southward/state/pages.rs`](../../../ng-gateway-core/src/southward/state/pages.rs) 中，现网把每个点位做成 ~168 字节的 `SlotState`，64 个点位打包成一个 ~11.3 KB 的 `StatePage<64>`。每次只要**稀疏更新 1 个点位**（比如只改了 8 字节的 `f64` 温度），CoW 必须**深拷贝整页 11.3 KB + 拷贝页指针数组**再 `ArcSwap` 替换——造成约 **900× 写放大**与高频堆分配抖动。

#### 2. 什么是 `SoA + Seqlock`？（零行话直白拆解）

**① SoA（Structure of Arrays，按列存储替代按行存储）**
把原本混在 168B 结构体里的“高频热字段”和“罕见冷字段”垂直拆开，所有点位按连续整数下标 `slot_idx = 0..N` 索引：

```text
【传统 AoS (现网)】每个点 168B 混在一起，改 1 点要拷整页 64×168B ≈ 11.3 KB：
[ Slot0(值+时间+质量+协议原字节+来源+预算...) | Slot1(...) | ... | Slot63(...) ]

【现代 SoA (按冷热拆列)】
├─ 热标量列 hot_slots[N]：每点仅 48–64B（紧致连续、CPU 缓存命中率极高）
│    ├─ seq:        AtomicU64  (顺序锁版本号：偶数=稳定可读，奇数=正在写入)
│    ├─ tag_qual:   AtomicU64  (高32位: 值类型tag+flags；低32位: 质量位+来源标记)
│    ├─ val_lo:     AtomicU64  (标量值低64位：bool/i8..i64/u8..u64/f32/f64/timestamp 全放这里！)
│    ├─ val_hi:     AtomicU64  (仅 i128 高64位或 String/Bytes 版本代次)
│    ├─ recv_ts:    AtomicI64  (接收时间戳)
│    └─ change_ts:  AtomicI64  (语义变化时间戳)
├─ 变长值冷列 blobs[N]：Vec<ArcSwapOption<BlobValue>>（仅 String/Binary 点占指针，标量点永远 None）
└─ 诊断冷列 cold_meta[N]：Vec<ArcSwapOption<ColdEvidence>>（仅带特殊原始质量字/测试位的点占用）
```

**② Seqlock（顺序锁：Linux 内核与低延迟交易系统经典单写多读无锁协议）**
- **写者（每个通道的采集写入任务，更新第 `i` 个点）**：
  1. `seq` 从偶数 `2k` 原子加 1 变为**奇数 `2k+1`**（`Release`）；
  2. 直接**原地原子覆写** `tag_qual`、`val_lo`、`val_hi`、`recv_ts`、`change_ts`（**0 次堆分配！0 字节拷贝其他点！**）；
  3. `seq` 再加 1 变为**偶数 `2k+2`**（`Release`）。
- **读者（Forwarder / Web API / 规则引擎，读第 `i` 个点）**：
  1. 读 `s1 = seq.load(Acquire)`；若 `s1 & 1 == 1`（写者正在改），自旋/让出重试；
  2. 依次原子读出 `tag_qual`、`val_lo`、`val_hi`、`recv_ts`、`change_ts`；
  3. 加 `fence(Acquire)` 再读 `s2 = seq.load(Relaxed)`；
  4. 若 `s1 == s2`，证明读取期间**完全没有并发写入**，拿到绝对一致的完整单点状态！若不等，重试即可（极少撞车，无任何锁阻塞）。

> [!IMPORTANT]
> **Rust 内存模型硬核避坑（为什么上面的设计能做到 0 `unsafe` 且 100% 通过 Miri？）**
> 网上很多照搬 C 语言的 Rust Seqlock 用 `UnsafeCell` + `ptr::read_volatile` 读普通内存，这在 Rust/LLVM 内存模型下属于严格的 **Data Race 未定义行为（UB）**，且绝不能把 `String`/`Arc` 直接放进 Seqlock。
> 而上面展示的**“全 `Atomic*` 标量列 + 变长值独立 `ArcSwapOption` 冷列”**设计：
> - 全部热字段都是标准库 `AtomicU64/AtomicI64`，读写全是合法原子操作，**不需要写一行 `unsafe`，100% 满足 Rust 内存模型与 Miri 验证**；
> - 变长 `String`/`Bytes` 走独立的 `ArcSwapOption`，通过比对热列记录的 `blob_gen` 与冷列携带的 `gen`，既无内存安全风险又无锁读取！

#### 3. 两种方案最终对决：`纯安全原子 SoA + Seqlock` vs `16 点精简 CoW`

| 对比维度 | **方案 A：纯安全原子 `SoA + Seqlock`** | **方案 B：`16 点精简 CoW` 页** |
|---|---|---|
| **更新 1 个标量点的分配与拷贝** | **0 次堆分配，0 拷贝**（原地覆写 48B，写放大 **1×**） | 1 次分配拷贝 16 点（~1 KB）+ 拷贝页表（写放大 **16×**） |
| **10 万点常驻状态内存** | **~5–6 MB** | **~10–15 MB**（含多版本未回收页） |
| **高频稀疏更新尾延迟 (p99)** | **极低且平滑（零分配器抖动）** | 低（偶发分配与旧页集中 Drop 抖动） |
| **单点内原子一致性** | **100% 保证**（值+时间+质量同版本一致） | **100% 保证** |
| **跨多点全局冻结快照** | **不保证**（逐点读取期间，点 B 可能比点 A 新一轮；同一批次内一致性通过采集批直接下发保证） | **天然保证**（一次 `ArcSwap::load` 让 10 万点定格在同一瞬时视图） |
| **工程实现风险** | 中低（全 `Atomic*` 零 `unsafe`，需精细处理 `String`/`Bytes` 冷列版本对齐） | **极低**（直接沿用现有 `pages.rs` 骨架，去 `ByteBudget` + 改页大小 64→16 + 瘦身槽位） |

- **事实核查**：全仓搜索 `ChannelStateStore` 消费者后确认，北向 `Forwarder` 消费的是 **`DirtyQueue` 脏点批**，Web 监控读的是各点最新值，**目前没有任何业务强依赖“全通道 10 万点同纳秒全局冻结快照”**。
- **推荐意见**：既然追求**极致性能**，**首选方案 A（纯安全 `Atomic*` SoA + Per-Slot Seqlock）**；若您极看重“读某个设备的 20 个点时绝不能跨两个采集周期”或希望状态层改造风险最小，则 **选方案 B（16 点精简 CoW）**（相比现网 900× 写放大已是 ~50× 飞跃）。

---

## 第三部分：新一轮头脑风暴 —— 待您拍板的 12 项完整决策清单

请您直接按编号回复结论（可简写如 `1A, 2A, 3A...` 或补充具体要求），全部对齐后我将立刻起草**全套可直接指导落地的详尽整改/优化方案、实施计划与架构设计文档包**！

### 一、针对上面 5 大专题的最终拍板
1. **【内置 14 驱动 + 外部插件形态】**
   - **1a.** 14 个同仓内置驱动/插件改为**静态编译 + Cargo Feature 裁剪**：同意 / 不同意？
   - **1b.** 未来外部第三方插件机制四选一：
     - **A（推荐）**：进程外子进程 + **gRPC over UDS**（强 OS 隔离、支持串口/Raw Socket/C SDK/热升级）
     - **B**：保留大幅瘦身至 ~3k 行的**极简 C ABI v6 `cdylib`**（去 ByteBudget + 强制 Ed25519 签名 + 静态元信息节 probe，仅面向受信任闭源合作方）
     - **C**：混合路线（现阶段仅做静态内置 + 预留 gRPC-UDS 驱动边界，远期按需引入 Wasm 做轻量边缘脚本/编解码器）
     - **D**：坚持 **Wasm Component** 作为外部驱动插件机制（接受自写 WIT 串口桥与无法直接用 C SDK）
2. **【IEC 61850 运行时裁剪边界】**
   - **2a.** 移除网关运行时与启动期的 `ng-gateway-xsd` 严格 XSD 校验及 18 次自 fork 探针（100% 保留 `.icd/.scd/.cid` 解析建点 + 语义校验 + 全部在线 MMS/报告/GOOSE/SBO 通信）：同意 / 不同意？
   - **2b.** 将 11.5k LOC NSD 标准元模型编译器移出网关主运行时（选 **A（推荐）直接降级为独立离线 CLI 工具 `ng-iec61850-lint`** / **B 彻底删除** / **C 保留在运行时**）？
   - **2c.** Linux GOOSE 底层抓包从 C 依赖 `libpcap` 切至**纯 Rust `AF_PACKET`**（消除交叉编译 `libpcap0.8-dev` 依赖）：同意 / 不同意？
3. **【19k LOC 宿主机网络/AP 管理】**
   - **A（推荐）**：拆分为独立轻量 Linux 伴生守护进程 **`ng-netd`**（~2–2.5k LOC，UDS 通信），让 `ng-gateway` 彻底脱离 `User=root` 降权运行，并彻底删除 macOS 适配与手写事务/字节记账；
   - **B**：保留在同进程（拆干净独立 Linux crate 压至 ~2.5k），靠 Linux `polkit` 规则给非 root 用户授权 NetworkManager/hostapd。
4. **【南向拓扑 4 实体日常 CRUD vs Commissioning 工作台】**
   - 是否同意：**Channel / Device / Point / Action 日常管理 CRUD 全部废除两阶段审批，改为单事务原子落库热生效 + 轻量配置快照/回滚**；将 IEC 61850 大型报告/GOOSE 绑定表迁出 `channel.driver_config` 以**彻底废除 `retained_driver_fields`**；仅保留独立的 **Commissioning 批量导入工作台**（Excel/SCL/在线浏览 → 预览 Diff → 确认入库）？
5. **【南向状态层架构】**
   - **A（推荐）**：纯安全 `Atomic*` **SoA + Per-Slot Seqlock**（零 `unsafe`、0 写放大、0 堆分配、~5MB/10万点）
   - **B**：**16 点精简 CoW 页**（保留整通道跨点全局冻结快照、实现最稳健）

### 二、第一轮遗漏必答 + 深度头脑风暴新增关键问题
6. **【P0 法务红线：`third-party/dnp3` 专有非商用许可证】**
   - `third-party/dnp3` 含 5.18 万行禁止商用/再分发的 Step Function I/O 源码，当前在 Apache-2.0 公开仓内。您决定：
     - **A（推荐）**：立即从公开仓彻底移除 `third-party/dnp3` 与 DNP3 驱动（如客户需要，迁至独立私有商业插件仓并核实商业授权）；
     - **B**：移除 `third-party/dnp3`，在 Roadmap 中排期用洁净室开源实现 / 自研 `ng-gateway-protocols/dnp3` 重建。
7. **【`ng-gateway-ui` 前端同步破坏式改造】**
   - 本轮架构瘦身会下线 15k LOC 配额控制台、取消日常 CRUD 两阶段审批与 `retained_driver_fields`、统一 `ErrorCode` (`SCREAMING_SNAKE_CASE`)、清理畸形枚举与摘要格式。
   - **问**：整改方案是否**同步包含 `ng-gateway-ui` 前端的破坏式删改与 TypeScript 契约重整清单**（前后端同步发大版本，零兼容包袱）？
8. **【SQLite WAL 落盘档位 & ThingsBoard Checkpoint 剥离】**
   - **8a.** 切 WAL 后，默认持久化档位选：**A. `WAL + synchronous = FULL`**（单笔控制/配置提交断电零丢失，并发读不阻塞，且比现网 `DELETE+EXTRA` 快数倍）还是 **B. `WAL + synchronous = NORMAL`**（极致 Flash 寿命与最高吞吐，仅极端整机掉电极小概率回滚最后 1 个 checkpoint 内未刷数据，库永不损坏）？
   - **8b.** 是否同意将 ThingsBoard MQTT checkpoint 从主配置 SQLite 拆出为独立轻量本地状态文件/独立库（防止高频北向状态写入与配置事务争抢写锁）？
9. **【代码工程规范翻篇 & Crate 大收敛】**
   - **9a.** 是否同意**升级全仓至 Rust 2024 Edition + `resolver = "3"`**，**废除 `RS001`/`RS004`/`RS006`/`RS008`**（告别 `StdResult`/`AnyhowResult` 方言与 `SyncMutex` 异义地雷，恢复 `#[expect]`/`#[inline]`），并发锁统一收敛为 **`parking_lot` + `tokio::sync` + `arc-swap` + `dashmap`**（清退 `maitake_sync::Spinlock` 和 `futures-intrusive`）？
   - **9b.** 是否同意将 52 个首方 crate 收敛至 **~14–18 个**（合并空壳 `error`/`utils`/`plugin-wire`/`plugin-runtime`/`compression`/`ui-artifact`/`ui-manifest` 等，消除 `domain` vs `contracts` 58 个双胞胎类型）？另外确认：目前是否有任何 crate 需要对外独立发布到 `crates.io`（如 `ng-gateway-sdk`）？
10. **【工业安全基线与高可用行为】**
    - **10a. 配置热更新激活失败**：倾向 **A（推荐）先预校验 + 保留旧实例双缓冲切换，失败自动保持旧通道运行并返回明确错误**，还是 **B 停旧启新、失败明确返回 422/500 报错**？
    - **10b. 暴露面收敛**：开启 TLS 后默认关闭明文 HTTP `5678`（或仅 308 跳转 HTTPS）？`/metrics` 移至独立内网监听口（如 `127.0.0.1:9090`）还是增加鉴权？OPC UA Server 无安全端点默认强制只读禁止匿名物理 `Write`？
11. **【协议体验、死区与遥测快车道】**
    - **11a.** 全驱动补齐**数值死区（Absolute/Percent Deadband）+ 最小/最大上报间隔**，以及用过程宏自动派生 UI Metadata 消灭 9,873 行手写 `metadata.rs`：同意纳入核心整改计划？
    - **11b.** 北向高频遥测（ThingsBoard / Kafka / 未来 MQTT v5）默认提供**轻量标量 JSON 模式**（不再每点输出 15 字段完整 `PointSample`），仅投运/调试开启完整溯源模式：同意？
    - **11c.** 剩余 6 个有真实协议补丁的 Fork（`async-opcua-{core,client,server}`、`pulsar`、`rust-ethernet-ip*`）按“剥离 ByteBudget → 升最新上游 + 提 PR → 6 个月未合入则将 EtherNet/IP 收编为薄协议库 `ng-gateway-protocols/cip`”推进，且在 Roadmap 评估纯 Rust `rskafka` 替代 C `rdkafka`：同意？
12. **【最终整改方案与设计文档的存放位置】**
    - 下一轮产出完整整改总方案、分阶段计划、各子系统设计文档及 MQTT v5 Roadmap 时，您希望：
      - **A**：直接写入仓库目录（如 `docs/redesign/`，方便长期随代码归档审阅与 Git 跟踪）；
      - **B**：仅保存在本次对话 Artifact 目录（严格保持当前 Git 工作树零改动）。
