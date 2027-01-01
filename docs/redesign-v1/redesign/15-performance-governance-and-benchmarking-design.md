# 文档 15：端到端性能保障体系、四层压测工程重构与硬件额定认证设计

> **文档定位**：`ng-gateway` 终极架构重构蓝图 —— 全生命周期性能治理、四层压测金字塔、`ng-gateway-bench` 全链路黑盒重构、连续基准监控与边缘硬件额定认证总设计  
> **基准仓库**：`ng-gateway` 仓库根目录（审计基线 `0.4.0-rc.1`，Rust 2024 Edition 演进目标）  
> **协同文档**：[文档 00（总体施工总纲）](00-master-redesign-plan.md) · [文档 02（系统瘦身）](02-architecture-simplification-and-netd-design.md) · [文档 03（测试与 CI）](03-testing-verification-and-ci-redesign.md) · [文档 06（驱动与 gRPC-UDS+memfd）](06-drivers-protocols-and-grpc-uds-plugin-design.md) · [文档 07（极致性能与 SoA Seqlock）](07-extreme-performance-and-soa-seqlock-design.md) · [文档 12（Wire Tap 与支持包）](12-support-bundle-and-wire-tap-design.md) · [文档 14（打包与产线部署）](14-packaging-deployment-and-factory-imaging-design.md)  
> **工程约束**：严格遵守 [构建产物规范](../../../docs/architecture/build-artifacts.md)（仓库根唯一 `target/`、不留存临时构建目录、不建 `roadmap/evidence`）、全仓零 `#[cfg(ng_measurement)]` 生产代码污染、所有 Rust 基准/采集代码零 `unwrap`/`expect` 且零 `unsafe`（除非显式标明的底层基准夹具）。

---

## 执行摘要：终结“两套极端”，建立四层工程化性能保障体系

经过对现网压测资产的逐行代码审计，`ng-gateway` 的性能验证现状呈现出罕见的**“双极端撕裂症”**：一端是 `ng-gateway-xtask/src/verify/gateway/` 中高达 **31,711 LOC** 的司法取证式热锁压测巨兽（每次完整触发独占自托管宿主机长达 **24 小时**，并以 `#[cfg(ng_measurement)]` 穿透 **53+ 个仓内源码与测试文件**）；另一端是主仓名义上的基准工具 `ng-gateway-bench`，实测竟只是静态链接单一驱动、调用 `collect_once()` 后立即丢弃全部点值的**“空壳假压测”**，完全绕过了核心数据面。

本设计彻底废除上述两套失衡方案，在保留 [qualification.md](../../../docs/release/qualification.md#L44-L52) 中**实体工控机 72 小时 $0.70 \times L_{\max}$ 额定容量认证**这一真正工业级工程思想的前提下，引入 2026 年 Rust 社区已验证的确定性基准工具链，重构为**“防退化 × 零误报 × 研发无痛”的四层性能保障金字塔**：

| 核心维度 | 现网极端 A（`xtask/verify/gateway`） | 现网极端 B（现网 `ng-gateway-bench`） | 重构后四层性能保障体系 |
|---|---|---|---|
| **核心工具栈** | 自研 31.7k LOC 状态机 + 冻结 Git 补丁回放 | 自研单驱动壳子 + `ReadBenchmarkIngress` | **L1 `gungraun 0.20.2`** · **L2 `criterion 0.8.2` + `dhat 0.3.3`** · **L3 重写黑盒 `ng-gateway-bench`** · **L4 实机 72h Soak** |
| **生产代码侵入** | **极重**：`#[cfg(ng_measurement)]` 穿透 37 个生产 `.rs`（共 53+ 源码/测试文件）+ 硬编码 `"p1-0-"` / `"RTU_0_0"` + 26 MB `NGOUT003` | 无（因压根没走网关内核） | **严格 0 侵入**：全仓 `rg "ng_measurement"` = 0，彻底删除 `[profile.measurement]` |
| **覆盖真实链路** | 覆盖整机但锁定历史旧分支、旧补丁与特定点名 | **完全盲区**：绕过 Core / SoA / 死区 / Forwarder / LatestDelivery / 编码 / 插件 | **全链路 100% 真实**：L1/L2 锁死核心热原语指令与零分配，L3/L4 驱动真实 `ng-gateway-bin` + 物理对端 + Broker |
| **PR 反馈与噪声** | 无法在 PR 跑；全量手动串行 **360 min × 4 = 24h** | 需手工启外部模拟器且无统计回归分析 | **PR 2–3 分钟确定性门禁**（指令数抖动 `<0.1%`，零云端墙钟误报）+ **Nightly 10–15 分钟全链路趋势** |
| **发布额定认证** | 与 CI 强绑定，混杂大量历史哈希豁免特例 | 完全缺失 | 独立实验室 **L4 24h/72h Soak & $0.70 \times L_{\max}$ 认证**，覆盖 `constrained`/`standard`/`high` 三档硬件 |

---

## 1. 现状诊断：为什么现网“两套极端压测”全都需要彻底重构？

### 1.1 极端 A：过度官僚压测（`xtask/verify/gateway`）——高成本、阻塞发版、严重污染生产代码

实地扫描 [`ng-gateway-xtask/src/verify/gateway/`](../../../ng-gateway-xtask/src/verify/gateway) 与 [`.github/workflows/check-build.yml`](../../../.github/workflows/check-build.yml#L528-L625)，现网所谓“正式性能资格验证”已演变为一套维护成本远超业务本身的重型官僚引擎：

1. **代码规模与维护黑洞（31,711 LOC / 72 文件）**：仅 `verify/gateway/` 单目录即包含 `commissioning/oracle/`、`commissioning/delivery/`、`commissioning/stability.rs`、`reference/mod.rs`、`thermal.rs`、`dirty.rs` 等 72 个 Rust 文件，合计 **31,711 行代码**；另加 [`ng-gateway-xtask/verification/performance/`](../../../ng-gateway-xtask/verification/performance/workloads.json) 下的历史补丁与固定坐标清单。
2. **24 小时串行热锁排他 CI Job**：在 [`.github/workflows/check-build.yml#L528-L605`](../../../.github/workflows/check-build.yml#L528-L605) 中，`gateway` Job 配置了：
   - 4 个串行对照套件：`matrix.comparison: [foundation, lifecycle, collection, delivery]` 强制 `max-parallel: 1`；
   - 每个套件超时配额高达 **`timeout-minutes: 360`（6 小时）**，4 套件串行总配额 **24 小时**；
   - 强绑定自托管热锁 Runner（`runs-on: [self-hosted, linux, x64, ng-gateway-thermal]`）+ 全局排他并发组 `gateway-thermal-qualification` + 在 `/sys/devices/system/cpu/online` 上抢占 `flock --nonblock --exclusive 9`；
   - 每次运行还须检出并校验 4 个历史冻结提交（主仓 `4a60f565`、`f96e681e`、`51944fdf` 与 UI `e8791646`），执行 [`workloads.json#L12-L16`](../../../ng-gateway-xtask/verification/performance/workloads.json#L12-L16) 要求的**至少 5 对 AB/BA 热状态匹配窗口**，甚至在 [`reference/mod.rs#L19-L56`](../../../ng-gateway-xtask/src/verify/gateway/reference/mod.rs#L19-L56) 中为旧基线动态打入 SHA-256 锚定的 `fixed-dirty-10000-100-native-wait.patch` 补丁。任何一次正常内核重构都会因为无法再和历史冻结提交做 AB/BA 配对而彻底瘫痪！
3. **生产热路径遭到 `#[cfg(ng_measurement)]` 深度侵入（系统性代码污染）**：
   - 全仓共在 **59 个 `.rs` 文件（其中 37 个为生产源码文件，加上测试与根 [`Cargo.toml#L97`](../../../Cargo.toml#L97) `check-cfg = ["cfg(ng_measurement)"]` 及 [`Cargo.toml#L595`](../../../Cargo.toml#L595) `[profile.measurement]`，穿透 53+ 首方与测试文件）** 散布条件编译分支；
   - 最恶劣的是**将压测特定业务点名与巨型缓冲区直接写进核心生产模块**：

| 生产代码污点位置 | 精确行号与实测源码证据 | 造成的架构与运行危害 |
|---|---|---|
| [`ng-gateway-core/src/southward/ingress/collection.rs`](../../../ng-gateway-core/src/southward/ingress/collection.rs#L825-L848) | 第 838 行在南向采集提交热路径直接硬编码 `.strip_prefix("p1-0-").and_then(\|v\| v.parse::<u16>().ok())` | 通用工业网关内核认识单个测试脚本的点位命名规则，破坏领域抽象纯洁性 |
| [`ng-gateway-core/src/northward/mapped_delivery_observation.rs`](../../../ng-gateway-core/src/northward/mapped_delivery_observation.rs#L127-L133) | 第 128 行硬编码 `sample.point_key.strip_prefix("p1-0-")?.parse::<u16>()`，且分配 65,536 行全局 `Mutex<Records>` 内存竞技场 | 测量专用白盒观测逻辑与生产北向投递耦合，每次修改 `CanonicalPointEntry` 都需同步伺候测量桩 |
| [`ng-gateway-core/src/northward/commissioning_observation.rs`](../../../ng-gateway-core/src/northward/commissioning_observation.rs#L17-L208) | 第 21 行 `MAX_BYTES = 2 * 1000 * 250 * 2 * 26 = 26,000,000`（预分配 **26 MB** 缓冲区），第 162 行硬编码 `point.device_name.as_ref() != "RTU_0_0"`，第 207 行写入私有二进制头 `b"NGOUT003"`（对应解析端 [`handoff.rs#L278-L282`](../../../ng-gateway-xtask/src/verify/gateway/commissioning/delivery/handoff.rs#L278-L282)） | **严重的观察者效应（Observer Effect）**：在被测进程内部加全局 `parking_lot::Mutex` 并往 26 MB 缓冲区写每点 26B 记录，既测歪了真实延迟与 RSS，又导致 `[profile.measurement]` 与 `[profile.release]` 二进制根本不是同一个产物！ |
| [`ng-gateway-core/src/performance_observer.rs`](../../../ng-gateway-core/src/performance_observer.rs#L20-L120) | 预分配 `131,072` 批 `Mutex<Vec<Batch>>` 并挂载自定义 `HostAllocationScope` 包装层 | 迫使生产构建维护两套几乎相同但内部分支完全不同的编译产物，违背“测试你所发布（Test What You Ship）”第一定律 |

### 1.2 极端 B：空壳假压测（现网 `ng-gateway-bench`）——完全绕过核心数据面，制造致命盲区

如果说极端 A 是“沉重到跑不动”，那么仓库里另一套压测工具 [`ng-gateway-bench`](../../../ng-gateway-bench/Cargo.toml) 则是**“轻快到什么都没测”**。逐行审查其源码即可戳穿 5 个致命架构盲区：

1. **核心数据面 100% 被旁路（只测了裸驱动 `collect_once`）**：
   - 在 [`ng-gateway-bench/src/protocol/mod.rs#L122-L195`](../../../ng-gateway-bench/src/protocol/mod.rs#L122-L195) 与 [`ng-gateway-bench/src/main.rs#L406-L433`](../../../ng-gateway-bench/src/main.rs#L406-L433) 中，`ng-gateway-bench` 直接实例化单个裸 `SupervisedDriver<ModbusConnector>`（[`modbus.rs#L232-L250`](../../../ng-gateway-bench/src/protocol/modbus.rs#L232-L250)），循环调用 `ch.collect_once().await` 后仅对返回的 `CollectionOutcome` 数了一下点数 `count_point_values(list.data())` 就**直接 `Drop` 丢弃**！
   - 更具讽刺意味的是 [`ng-gateway-bench/src/ingress.rs#L118-L154`](../../../ng-gateway-bench/src/ingress.rs#L118-L154) 中的 `ReadBenchmarkIngress`：所有真实入站入口 `accept` / `accept_before` / `accept_with_work` / `accept_patches` 全部**硬返回 `Err(IngressError::Unavailable)`**！
   - 这意味着 `ng-gateway-bench` **完全没有经过**：`ng-gateway-core` 状态存储（旧 `StatePage<64>` 11.3 KB CoW / 新 `ChannelSoaStore`）、数值死区与心跳节流、`DirtyQueue`、`Forwarder`、`CanonicalBatch` 伪 JSON 测长（文档 07 中最大的性能杀手）、`LatestDelivery` 大锁、`FastSemanticJsonWriter` 15 字段编码、`jaq-core` 映射、MQTT/Kafka/OPC UA Server 北向网络发送、WebSocket 推送，以及外部 gRPC-UDS / `memfd` 插件进程边界！
2. **因旧 C-ABI 重复符号被迫单协议互斥编译**：[`ng-gateway-bench/Cargo.toml#L9-L19`](../../../ng-gateway-bench/Cargo.toml#L9-L19) 与 [`main.rs#L49-L56`](../../../ng-gateway-bench/src/main.rs#L49-L56) 明确注明因每个驱动都导出同名 `#[no_mangle] create_driver_factory`，LTO 下无法同时链接两个驱动，同一二进制永远只能测 Modbus 或 OPC UA 二选一，**无法压测多协议混合并发与扇出场景**。
3. **场景僵化且脱离真实网关负载**：[`scenarios.rs#L35-L120`](../../../ng-gateway-bench/src/scenarios.rs#L35-L120) 仅定义了 6 个纯轮询读场景 + 2 个 HTTP 写场景，没有稀疏/稠密变脏比控制、没有死区降噪对照、没有慢消费者背压、没有热更新稳定性、没有 Wire Tap 开/关态对比。
4. **遗留个人开发机硬编码与非确定性外部依赖**：[`main.rs#L114-L118`](../../../ng-gateway-bench/src/main.rs#L114-L118) 默认参数中甚至残留 `"SimulationServer@shiyuecamus-MacBook-Pro"` 与 `"urn:shiyuecamus-MacBook-Pro.local:0PCUA:SimulationServer"`；且 [`ng-gateway-bench/src/bin/gateway_workload.rs`](../../../ng-gateway-bench/src/bin/gateway_workload.rs) 等辅助二进制仅为配合旧 `xtask` 生成 `.xlsx` 表格而存在。
5. **只打印 Markdown 终端表，缺乏自动化回归判据**：仅在标准输出打印静态表格（[`main.rs#L597-L660`](../../../ng-gateway-bench/src/main.rs#L597-L660)），无结构化 JSON 报告契约、无历史基线比对、无统计噪声过滤、无分配计数统计。

### 1.3 必须继承与升华的工业真精华（来自 `docs/release/qualification.md`）

在果断斩除极端 A 的官僚枷锁与极端 B 的空壳假象的同时，[docs/release/qualification.md](../../../docs/release/qualification.md#L44-L52) 第五节《现场与额定验收》沉淀了极为宝贵的工业边缘网关可靠性工程思想，**必须在去官僚化后完整继承并升级为全新 L4 实验室额定认证规范**：

| 必须保留的工业精华（源自 `qualification.md#L44-L52`） | 现网为何难以落地 | 新架构 L4 实验室的升级方案 |
|---|---|---|
| **固定实体硬件与环境基线**：ROC-RK3588J-RT + 10GE 物理对端，固化供电、eMMC 存储、内核、网卡协商/IRQ/MTU、CPU 频率与机箱温度条件 | 被混入 CI 日常门禁与冻结历史哈希校验 | 剥离出日常 CI，升级为发版前/大重构后的**独立硬件实验室认证脚本**，覆盖 `constrained`（512MB ARM64）、`standard`（RK3588J-RT 4GB）、`high`（8GB+）三档 |
| **联合约束下的真 $L_{\max}$ 定义**：以所有正确性、资源、延迟红线**同时成立**的最高持续负载作为 $L_{\max}$，严禁拼接各分项单测峰值 | 依赖手工拼接 31.7k LOC xtask 复杂状态机 | 由新版黑盒 `ng-gateway-bench soak` 自动执行阶梯加压二分寻优（Step-Load Bisection），单一 JSON 报告同时裁决吞吐、丢包、p99、RSS、WAL、温度 |
| **连续 72 小时 $0.70 \times L_{\max}$ 额定容量长稳认证**（且禁止拼接短测替代 24h/72h 连续运行） | 缺乏标准化的 RSS 斜率与 eMMC 闪存日写量化采集 | 标准化 24h（预发布）/ 72h（GA 正式版）无人值守浸泡，自动计算 RSS 线性回归漂移斜率、`/proc/<pid>/io` eMMC 日写 MB、SQLite WAL 水位与热降频曲线 |
| **端到端分段延迟拆解与故障注入**：拆解入口/评估/提交/发送/确认各段延迟；实机检验慢端、断网重连风暴、满盘、时间跳变及授权受控掉电后的控制不重发与恢复一致性 | 依赖 53 文件 `#[cfg(ng_measurement)]` 侵入桩 | 全部改用**零侵入黑盒外部时间戳 + 标准 `/metrics` 桶 + 独立故障代理（`toxiproxy` / Linux `tc netem` / `SIGKILL` / 受控 PDU 断电）**实现 |

---

## 2. 全新“四层性能保障金字塔”（防退化 × 零误报 × 研发无痛）

性能治理的黄金法则是**“让正确的工具在正确的频率和环境做它最擅长的事”**：云端共享虚拟机（GitHub Actions Runner）永远不适合跑墙钟时间门禁（CPU 抢占、睿频漂移与邻租噪声可轻易制造 30%–200% 的假退化）；反过来，纯微基准也无法发现多通道锁争用、慢消费者背压和 72 小时内存微泄漏。

为此，我们设计 **L1 → L4 四层性能保障金字塔**：

```mermaid
flowchart TB
    subgraph L4["L4 · 发布前硬件实验室 24h / 72h Soak & 额定认证（Release Gate）"]
        L4D["环境：实体边缘硬件 3 档 (512MB ARM64 / RK3588J-RT 4GB / 8GB+) + 物理对端\n触发：发版前 / 架构大重构 / 驱动重编 · 耗时：24h (RC) / 72h (GA)\n指标：0.70 × L_max 连续稳态、RSS 线性斜率、eMMC 日写 ≤50MB、WAL/热降频、故障注入与受控掉电\n门禁：GA 发版硬签收（独立报告存档，绝不卡日常 PR）"]
    end

    subgraph L3["L3 · Nightly 全链路黑盒吞吐压测（Trend + Alert）"]
        L3D["环境：GitHub Actions Ubuntu Runner + 真实 ng-gateway-bin + tools/test-peers + Mosquitto/Kafka\n触发：每日 Nightly (02:00 UTC) / 手动 · 耗时：10–15 min\n指标：S1–S8 全链路吞吐、端到端 p50/p95/p99/p99.9、RSS/jemalloc、FD、线程数\n门禁：非阻断趋势图 + 滑动 7 日基线连续 2 次突降 >15% 自动建 Issue 告警"]
    end

    subgraph L2["L2 · 本地 & Nightly 墙钟微基准 + 堆分配清零硬断言（Alloc Block / Time Trend）"]
        L2D["工具：criterion 0.8.2 (多线程墙钟) + dhat 0.3.3 (精确堆分配测试模式)\n触发：PR (仅 dhat 0 分配测试, <60s) + Nightly / 本地全量 (5–10 min)\n范围：SoA Seqlock 多线程争用、死区过滤、ShardedForwarder / StripedAppInbox 扇出\n门禁：dhat 热路径每点堆分配 >0 立即阻断 PR；Criterion 墙钟仅做趋势追踪与本地优化对比"]
    end

    subgraph L1["L1 · PR 级确定性指令与缓存未命中门禁（Deterministic PR Gate）"]
        L1D["工具：gungraun 0.20.2 (原 iai-callgrind，基于 Valgrind Callgrind / Cachegrind / DHAT)\n环境：标准 GitHub Actions ubuntu-24.04（云端噪声下抖动 <0.1%！）\n触发：PR 改动核心数据面路径 · 耗时：2–3 min\n范围：7 大核心热函数指令数 Ir / L1-LL Cache Miss / 堆分配数\n门禁：+3% PR 自动警告评论 / +8% 硬阻断合并（可贴 perf-approved 标签带理由放行）"]
    end

    L1 --> L2 --> L3 --> L4
```

### 2.1 四层保障体系核心参数总控矩阵

| 层级 | 核心工具（2026 实证版本） | 触发时机 | 耗时预算 | 运行环境 | 门禁性质 | 退化判定阈值 |
|---|---|---|---|---|---|---|
| **L1 确定性指令门禁** | `gungraun 0.20.2` + `gungraun-runner 0.20.2` + Valgrind | PR 改动 `types`/`spi`/`core`/`protocols`/`plugin-sdk` + `main` Push | **2–3 分钟** | GitHub Actions `ubuntu-24.04`（零专机依赖） | **PR 阻断门禁** + 自动对比评论 | 指令数 `Ir` / 估算周期：`+3%` 警告，`+8%` 阻断；DHAT 块数增加立即阻断 |
| **L2 微基准 & 零分配** | `dhat 0.3.3`（testing mode）+ `criterion 0.8.2` | `dhat` 随 PR 必跑（`<1m`）；`criterion` 本地优化 + Nightly（`5–10m`） | **1 分钟（PR） / 5–10 分钟（Nightly）** | 开发机 / GitHub Actions `ubuntu-24.04` | `dhat` **PR 硬阻断**；`criterion` **非阻断趋势** | `dhat`：`total_blocks > 0`（标量热路径）直接失败；`criterion`：趋势记录（>20% 提示复测） |
| **L3 全链路黑盒压测** | 重写版 `ng-gateway-bench` + 真实 `ng-gateway-bin` + `tools/test-peers` | 每日 Nightly（`02:00 UTC`）+ 手动 `workflow_dispatch` | **10–15 分钟** | GitHub Actions `ubuntu-24.04`（Docker Compose） | **非阻断趋势** + 自动退化 Issue 告警 | 相对 7 日中位数基线：吞吐降 `>15%` 或 p99 升 `>20%`（连续 2 日触发防抖告警） |
| **L4 实机额定认证** | `ng-gateway-bench soak` + `toxiproxy`/`tc` + PDU 掉电脚本 | 发版前（RC 24h / GA 72h）或重大引擎/协议重构 | **24 小时 / 72 小时** | 独立实验室实体硬件（512MB ARM64 / RK3588J-RT 4GB / 8GB+） | **GA 发版签收门禁**（绝不阻塞日常 PR） | 详见第 4 章：72h 零丢包/零 OOM/零崩溃、RSS 斜率 `≤0.5 MB/天`、eMMC 日写 `≤50 MB`、$0.70 \times L_{\max}$ 零持续缺口 |

---

### 2.2 L1 详设：基于 `gungraun 0.20.2` 的 PR 级确定性指令与分配门禁

#### 为什么选择 `gungraun`（原 `iai-callgrind`）？

在 2025–2026 年的 Rust 性能工程实践中，原 `iai-callgrind` 已自 `0.17.0` 起正式更名并演进为 **`gungraun`**（当前最新稳定版 **`0.20.2`**，配套执行器 `gungraun-runner 0.20.2`，环境变量前缀由 `IAI_CALLGRIND_` 统一迁移为 `GUNGRAUN_`）。它通过 Valgrind Callgrind/Cachegrind/DHAT 在虚拟 CPU 指令模拟器上**单次执行（One-Shot）**目标热函数，直接输出精确的：
- **Instructions (`Ir`)**：执行的真实 CPU 指令总数；
- **L1 Hits / LL Hits / RAM Hits**：确定性缓存层级模拟命中与未命中；
- **Estimated Cycles**：依据缓存惩罚模型计算的确定性估算周期；
- **DHAT Total Blocks / Total Bytes**：可选同步采集精准堆分配统计。

因为不依赖宿主机时钟频率与调度器抢占，同一代码在嘈杂的 GitHub Actions 共享虚拟机上连续运行 100 次，**`Ir` 波动严格 `<0.1%`**（通常为精确的 `0.00%`），彻底终结了传统 CI 墙钟压测“要么阈值放宽到 200% 形同虚设、要么天天误报人人麻木”的死结。

#### 隔离的微基准 Workspace Member：`benches/ng-gateway-microbench`

严格遵循 `gungraun` 官方最佳实践：**将所有 L1/L2 微基准放入独立的非发布 Workspace 成员 `benches/ng-gateway-microbench/`**（`publish = false`），通过路径依赖引用目标库，防止跨 crate 异常内联扭曲真实调用边界，同时避免把 `gungraun`/`criterion`/`dhat` 的编译依赖渗入生产 crate。

#### L1 锁定的 7 大核心热函数清单

| 编号 | 基准目标文件 | 锁定核心热函数 | 输入规格 | 验证核心不变量 |
|---|---|---|---|---|
| **M1** | `benches/l1_soa_seqlock.rs` | `ChannelSoaStore::write_scalar` / `read_slot` | 标量 `Float64` / `Int128` 1,000 次连续读写 | 纯安全原子 64B 缓存行原地写、零冷列触碰、0 堆分配 |
| **M2** | `benches/l1_deadband_gate.rs` | `evaluate_report_gate`（绝对/百分比死区 + 心跳） | 1,000 点混合（80% 死区抑制 + 15% 突破 + 5% 质量突变） | 质量突变零延迟旁路、抑制路径零脏队列触碰 |
| **M3** | `benches/l1_dirty_queue.rs` | `DirtyQueueShard::mark_dirty` + `dequeue_batch_into` | 100,000 点表 1% 稀疏脏点 / 256 设备整批 `steal` | 2 级摘要位图扫描指令恒定、单次持锁整批出队、0 临时 `Vec` |
| **M4** | `benches/l1_semantic_json.rs` | `FastSemanticJsonWriter::write_semantic_row` | 256 点完整 15 字段语义遥测写入复用 `BytesMut` | `Rfc3339SecCache` 命中、批共享 `origin`、0 `serde_json::Value` |
| **M5** | `benches/l1_jaq_mapping.rs` | `MappedJsonEngine::eval_direct_fast` / `eval_jaq_core` | ① 简单字段路径直投；② `jaq-core 3.1.2` 复合表达式 | 验证 Fast Path 指令数仅为完整 `jaq` 求值的 `<20%` |
| **M6** | `benches/l1_shm_ringbuf.rs` | `RawRingRegion::try_push_batch` / `try_pop_batch` | 64B `[AtomicU64; 8]` 槽位 1,024 点批入/出队 | 验证外部插件 `memfd` 共享内存环零拷贝核心指令预算 |
| **M7** | `benches/l1_protocol_decode.rs` | Modbus Holding Register 原地解码 + IEC 104 ASDU 解码 | 120 寄存器单 PDU / 64 IOA 帧 | 验证原地切片解码 0 逐点 `Vec` 分配 |

#### 工程可落地的 `benches/ng-gateway-microbench/Cargo.toml` 与 L1 基准代码

```toml
# benches/ng-gateway-microbench/Cargo.toml
[package]
name = "ng-gateway-microbench"
version.workspace = true
edition = "2024"
publish = false
rust-version.workspace = true

[dependencies]
bytes = { workspace = true }
ng-gateway-core = { path = "../../crates/ng-gateway-core" }
ng-gateway-plugin-sdk = { path = "../../crates/ng-gateway-plugin-sdk" }
ng-gateway-spi = { path = "../../crates/ng-gateway-spi" }
ng-gateway-types = { path = "../../crates/ng-gateway-types" }
ng-proto-modbus = { path = "../../crates/ng-gateway-protocols/modbus" }
ng-proto-iec104 = { path = "../../crates/ng-gateway-protocols/iec104" }

[dev-dependencies]
criterion = { version = "0.8.2", features = ["html_reports"] }
dhat = "0.3.3"
gungraun = "0.20.2"

[[bench]]
name = "l1_hot_primitives"
harness = false

[[bench]]
name = "l2_concurrent_wallclock"
harness = false

[lints]
workspace = true
```

```rust
//! Deterministic L1 instruction-count and cache-miss benchmarks powered by Gungraun 0.20.2.
//!
//! Runs under Valgrind Callgrind in CI (`ubuntu-24.04`) with <0.1% variance, guarding the
//! seven hot data-plane primitives against accidental instruction or allocation regressions.

#![forbid(unsafe_code)]

use bytes::BytesMut;
use gungraun::{
    library_benchmark, library_benchmark_group, main, LibraryBenchmarkConfig, Tool, ValgrindTool,
};
use ng_gateway_core::{
    northward::{
        codec::{FastSemanticJsonWriter, SharedOriginCache},
        columnar::ColumnarBatch,
    },
    southward::state::{
        deadband::{evaluate_report_gate, DeadbandPolicy, PointReportPolicy, WriterSlotState},
        dirty::{DirtyQueueShard, DrainedDevice, QueuedToken},
        soa::{ChannelSoaStore, ColdUpdate, ScalarWrite, ValueTag},
    },
};
use ng_gateway_plugin_sdk::ringbuf::RawRingRegion;
use ng_gateway_types::{snapshot::SlotStateFlags, value::data_type::DataType};
use std::hint::black_box;

/// Fixture for benchmarking SoA per-slot seqlock scalar writes and lock-free reads.
struct SoaBenchFixture {
    store: ChannelSoaStore,
    sample: ScalarWrite,
}

/// Build an initialized 1,024-slot SoA table outside the measured region.
fn setup_soa_fixture(slots: usize) -> SoaBenchFixture {
    let store = ChannelSoaStore::new(slots);
    let sample = ScalarWrite {
        tag: ValueTag::Float64,
        flags: SlotStateFlags::good_current_observation(),
        complete_read: true,
        logical_type: DataType::Float64,
        payload_lo: 25.625_f64.to_bits(),
        payload_hi: 0,
        source_ts_ns: 1_767_200_000_000_000_000,
        recv_ts_ns: 1_767_200_000_000_120_000,
        change_ts_ns: 1_767_200_000_000_120_000,
        semantic_rev: 1,
    };
    for idx in 0..slots {
        let _ = store.write_scalar(
            idx,
            sample,
            false,
            ColdUpdate::Unchanged {
                current_gen: 0,
                has_cold: false,
            },
        );
    }
    SoaBenchFixture { store, sample }
}

/// Measure 256 in-place scalar seqlock commits (cold columns untouched, zero allocations).
#[library_benchmark]
#[bench::batch_256(setup = setup_soa_fixture, args = (1024))]
fn bench_soa_write_scalar_256(fixture: SoaBenchFixture) -> u64 {
    let mut last_rev = 0u64;
    let mut write_req = fixture.sample;
    for idx in 0..256usize {
        write_req.payload_lo = (25.0_f64 + (idx as f64) * 0.01).to_bits();
        write_req.semantic_rev = (idx as u64).saturating_add(2);
        if let Ok(rev) = fixture.store.write_scalar(
            black_box(idx),
            black_box(write_req),
            false,
            ColdUpdate::Unchanged {
                current_gen: 0,
                has_cold: false,
            },
        ) {
            last_rev ^= rev;
        }
    }
    black_box(last_rev)
}

/// Measure 256 lock-free seqlock slot reads on pre-populated scalar slots.
#[library_benchmark]
#[bench::batch_256(setup = setup_soa_fixture, args = (1024))]
fn bench_soa_read_slot_256(fixture: SoaBenchFixture) -> u64 {
    let mut acc = 0u64;
    for idx in 0..256usize {
        if let Ok(snap) = fixture.store.read_slot(black_box(idx)) {
            acc = acc.wrapping_add(snap.payload_lo ^ snap.obs_rev);
        }
    }
    black_box(acc)
}

/// Fixture for benchmarking deadband and heartbeat gating across 1,000 points.
struct DeadbandBenchFixture {
    policy: PointReportPolicy,
    states: Vec<WriterSlotState>,
    readings: Vec<f64>,
}

/// Prepare 1,000 analog readings with 80% noise within 0.1% percent deadband.
fn setup_deadband_fixture(count: usize) -> DeadbandBenchFixture {
    let policy = PointReportPolicy {
        deadband: DeadbandPolicy::Percent {
            percent: 0.1,
            range_span: Some(100.0),
        },
        min_report_interval_ms: 0,
        max_report_interval_ms: 30_000,
    };
    let mut states = Vec::with_capacity(count);
    let mut readings = Vec::with_capacity(count);
    for idx in 0..count {
        let mut st = WriterSlotState::default();
        st.has_reported = true;
        st.last_reported_num = 50.0;
        st.last_reported_mono_ms = 10_000;
        states.push(st);
        // Every 5th point breaks deadband (+0.25 > 0.10); remaining 80% stay inside noise floor.
        let value = if idx % 5 == 0 { 50.25 } else { 50.03 };
        readings.push(value);
    }
    DeadbandBenchFixture {
        policy,
        states,
        readings,
    }
}

/// Measure 1,000 deadband evaluations under steady-state industrial analog noise.
#[library_benchmark]
#[bench::analog_1000(setup = setup_deadband_fixture, args = (1000))]
fn bench_deadband_gate_1000(mut fixture: DeadbandBenchFixture) -> usize {
    let mut passed = 0usize;
    let now_mono_ms = 11_000u64;
    let flags = SlotStateFlags::good_current_observation();
    for (state, &reading) in fixture.states.iter_mut().zip(fixture.readings.iter()) {
        if evaluate_report_gate(
            black_box(state),
            black_box(&fixture.policy),
            black_box(reading),
            black_box(flags),
            black_box(now_mono_ms),
        )
        .should_mark_dirty()
        {
            passed = passed.saturating_add(1);
        }
    }
    black_box(passed)
}

/// Fixture for streaming 15-field semantic JSON encoding into a preallocated `BytesMut`.
struct SemanticJsonFixture {
    batch: ColumnarBatch,
    origin_cache: SharedOriginCache,
    writer: FastSemanticJsonWriter,
    buf: BytesMut,
}

/// Build a 256-row scalar `ColumnarBatch` with a reusable 128 KiB output buffer.
fn setup_semantic_json_fixture(rows: usize) -> SemanticJsonFixture {
    let batch = ColumnarBatch::synthetic_scalar_fixture(rows);
    let origin_cache = SharedOriginCache::from_header(&batch.header);
    SemanticJsonFixture {
        batch,
        origin_cache,
        writer: FastSemanticJsonWriter::new(),
        buf: BytesMut::with_capacity(128 * 1024),
    }
}

/// Measure single-pass 15-field semantic JSON serialization for 256 points (zero heap allocs).
#[library_benchmark]
#[bench::rows_256(setup = setup_semantic_json_fixture, args = (256))]
fn bench_semantic_json_256(mut fixture: SemanticJsonFixture) -> usize {
    fixture.buf.clear();
    let origin_bytes = fixture.origin_cache.as_bytes();
    for row_idx in 0..fixture.batch.row_count() {
        fixture.writer.write_semantic_row(
            black_box(&fixture.batch),
            black_box(row_idx),
            black_box(origin_bytes),
            None,
            None,
            &mut fixture.buf,
        );
    }
    black_box(fixture.buf.len())
}

/// Fixture for benchmarking lock-free SPSC shared-memory ring buffer core operations.
struct ShmRingFixture {
    ring: RawRingRegion,
    frames: Vec<[u64; 8]>,
}

/// Allocate an in-memory 4,096-slot `RawRingRegion` matching the Linux `memfd` layout.
fn setup_shm_ring_fixture(batch_len: usize) -> ShmRingFixture {
    let ring = RawRingRegion::new_heap_backed(4096);
    let frames = (0..batch_len)
        .map(|i| [i as u64, 1, 2, 3, 4, 5, 6, 7])
        .collect::<Vec<_>>();
    ShmRingFixture { ring, frames }
}

/// Measure batched push + pop throughput on the 64-byte atomic SPSC ring buffer.
#[library_benchmark]
#[bench::slots_256(setup = setup_shm_ring_fixture, args = (256))]
fn bench_shm_ring_push_pop_256(fixture: ShmRingFixture) -> u64 {
    let pushed = fixture.ring.try_push_batch(black_box(&fixture.frames));
    let mut out = [[0u64; 8]; 256];
    let popped = fixture.ring.try_pop_batch(&mut out[..pushed]);
    black_box(popped as u64 ^ out[popped.saturating_sub(1)][0])
}

/// Fixture for benchmarking single-lock batched dirty-device extraction.
struct DirtyQueueFixture {
    shard: DirtyQueueShard,
    scratch: Vec<QueuedToken>,
    drained: Vec<DrainedDevice>,
}

/// Prepare a `DirtyQueueShard` with 256 queued devices and pre-sized reusable scratch buffers.
fn setup_dirty_queue_fixture(devices: usize) -> DirtyQueueFixture {
    let shard = DirtyQueueShard::synthetic_sparse_fixture(100_000, devices);
    DirtyQueueFixture {
        shard,
        scratch: Vec::with_capacity(devices),
        drained: Vec::with_capacity(devices),
    }
}

/// Measure single-lock batched `dequeue_batch_into` across 256 dirty devices (zero allocs).
#[library_benchmark]
#[bench::devices_256(setup = setup_dirty_queue_fixture, args = (256))]
fn bench_dirty_queue_steal_256(mut fixture: DirtyQueueFixture) -> usize {
    fixture.shard.dequeue_batch_into(
        black_box(256),
        &mut fixture.scratch,
        &mut fixture.drained,
    );
    black_box(fixture.drained.len())
}

library_benchmark_group!(
    name = core_hot_path_group;
    benchmarks =
        bench_soa_write_scalar_256,
        bench_soa_read_slot_256,
        bench_deadband_gate_1000,
        bench_dirty_queue_steal_256,
        bench_semantic_json_256,
        bench_shm_ring_push_pop_256
);

// Enable Valgrind DHAT alongside default Callgrind so every PR automatically inspects
// both instruction counts and heap allocation counts deterministically.
main!(
    config = LibraryBenchmarkConfig::default()
        .tool(Tool::new(ValgrindTool::DHAT));
    library_benchmark_groups = core_hot_path_group
);
```

---

### 2.3 L2 详设：基于 `criterion 0.8.2` + `dhat 0.3.3` 的多线程微基准与零分配硬断言

Valgrind Callgrind 以单线程序列化方式模拟指令，无法精确反映**多核伪共享（False Sharing）、原子 CAS 缓存行乒乓、内存屏障在真机流水线上的真实延迟**。因此 L2 使用两个互补工具：

1. **`dhat 0.3.3` 测试模式（PR 级硬阻断，耗时 `< 60s`）**：
   - 将热路径零分配校验编写在独立集成测试文件 `benches/ng-gateway-microbench/tests/zero_alloc_hot_paths.rs` 中（因为 `#[global_allocator]` 是进程级单例，单独测试目标可避免并发单测相互污染）；
   - 通过 `dhat::ProfilerBuilder::new().testing().build()` 启动，在预热建立复用容器后读取 `dhat::HeapStats::get()`，使用 **`dhat::assert_eq!(delta_blocks, 0)`** 硬断言热循环期间堆分配次数严格等于 `0`（失败时 DHAT 自动打印罪魁祸首调用栈！）。

```rust
//! Hard PR-blocking zero-allocation gate powered by `dhat 0.3.3` testing mode.
//!
//! Each test executes inside an isolated integration test binary with `dhat::Alloc`
//! installed as the global allocator, proving strictly 0 heap allocations per scalar
//! point across SoA writes/reads, deadband gating, dirty queue steals, and 15-field
//! streaming semantic JSON serialization.

#![forbid(unsafe_code)]

use bytes::BytesMut;
use ng_gateway_core::{
    northward::{
        codec::{FastSemanticJsonWriter, SharedOriginCache},
        columnar::ColumnarBatch,
    },
    southward::state::{
        deadband::{evaluate_report_gate, DeadbandPolicy, PointReportPolicy, WriterSlotState},
        soa::{ChannelSoaStore, ColdUpdate, ScalarWrite, ValueTag},
    },
};
use ng_gateway_types::{snapshot::SlotStateFlags, value::data_type::DataType};
use std::hint::black_box;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[test]
fn hot_path_scalar_soa_deadband_and_semantic_json_must_allocate_zero_bytes() {
    // 1. Pre-allocate steady-state structures BEFORE starting heap accounting.
    let store = ChannelSoaStore::new(1024);
    let mut writer_state = WriterSlotState {
        has_reported: true,
        last_reported_num: 10.0,
        last_reported_mono_ms: 1_000,
        ..WriterSlotState::default()
    };
    let policy = PointReportPolicy {
        deadband: DeadbandPolicy::Absolute { threshold: 0.05 },
        min_report_interval_ms: 0,
        max_report_interval_ms: 60_000,
    };
    let batch = ColumnarBatch::synthetic_scalar_fixture(256);
    let origin_cache = SharedOriginCache::from_header(&batch.header);
    let mut json_writer = FastSemanticJsonWriter::new();
    let mut out_buf = BytesMut::with_capacity(256 * 1024);

    // Warm up RFC3339 prefix cache so steady-state formatting hits the 19-byte prefix cache.
    json_writer.write_semantic_row(&batch, 0, origin_cache.as_bytes(), None, None, &mut out_buf);
    out_buf.clear();

    // 2. Activate DHAT testing profiler strictly over the hot steady-state loop.
    let _profiler = dhat::ProfilerBuilder::new().testing().build();
    let before = dhat::HeapStats::get();

    // 2a. 1,000 scalar SoA write + read + deadband cycles.
    let mut sample = ScalarWrite {
        tag: ValueTag::Float64,
        flags: SlotStateFlags::good_current_observation(),
        complete_read: true,
        logical_type: DataType::Float64,
        payload_lo: 0,
        payload_hi: 0,
        source_ts_ns: 1_767_200_000_000_000_000,
        recv_ts_ns: 1_767_200_000_000_500_000,
        change_ts_ns: 1_767_200_000_000_500_000,
        semantic_rev: 1,
    };
    for i in 0..1_000usize {
        let reading = 10.0 + (i as f64) * 0.1;
        let decision = evaluate_report_gate(
            &mut writer_state,
            &policy,
            reading,
            sample.flags,
            2_000 + i as u64,
        );
        sample.payload_lo = reading.to_bits();
        sample.semantic_rev = i as u64 + 2;
        if decision.should_mark_dirty() {
            let slot_idx = i % 1024;
            let write_ok = store.write_scalar(
                slot_idx,
                sample,
                false,
                ColdUpdate::Unchanged {
                    current_gen: 0,
                    has_cold: false,
                },
            );
            dhat::assert!(write_ok.is_ok());
            let read_ok = store.read_slot(slot_idx);
            dhat::assert!(read_ok.is_ok());
        }
    }

    // 2b. 256-row full 15-field semantic JSON serialization into reusable BytesMut.
    for row_idx in 0..batch.row_count() {
        json_writer.write_semantic_row(
            black_box(&batch),
            row_idx,
            origin_cache.as_bytes(),
            None,
            None,
            &mut out_buf,
        );
    }
    black_box(out_buf.len());

    // 3. Assert strictly ZERO heap allocations occurred during the hot loop.
    let after = dhat::HeapStats::get();
    let delta_blocks = after.total_blocks.saturating_sub(before.total_blocks);
    let delta_bytes = after.total_bytes.saturating_sub(before.total_bytes);

    dhat::assert_eq!(delta_blocks, 0);
    dhat::assert_eq!(delta_bytes, 0);
}
```

2. **`criterion 0.8.2` 多线程墙钟微基准（本地性能调优 + Nightly 趋势）**：
   - 专门测试单线程 Valgrind 测不出的并发伸缩性：
     - `soa_seqlock_1w_4r_contention`（1 写 4 读并发跨核吞吐与重试率）；
     - `sharded_forwarder_1_vs_4_vs_8_shards`（验证多核线性扩展）；
     - `striped_app_inbox_4_sinks_fanout`（验证 `ArrayQueue` SPSC 无锁投递零 `Mutex` 争用）；
     - `fast_semantic_json_vs_serde_json_reference`（验证完整 15 字段单遍编码相比 `serde_json` 保持 `≥8×` 加速且输出语义等价）。

---

### 2.4 L3 详设：Nightly 全链路黑盒吞吐压测（10–15 分钟，非阻断趋势 + 防抖告警）

L3 将彻底重写后的 `ng-gateway-bench` 与文档 03 构建的预构协议对端镜像 `tools/test-peers/compose.interop.yml` 结合，在每日 Nightly（`02:00 UTC`）跑通**从真实南向 TCP 协议对端 → 完整 `ng-gateway-bin` 发行二进制 → 真实北向 Broker（Mosquitto / Kafka / OPC UA Client）** 的端到端压测：
- **100% 真实发行二进制**：被测进程直接是 `cargo build --release -p ng-gateway-bin` 产出的原生二进制（与交付给用户的二进制字节级一致，绝不使用任何 `measurement` 编译宏或测试替身）；
- **全场景 10–15 分钟预算**：Nightly 执行 S1–S8 中精简窗口版（每场景 10s 预热 + 30s 采样，合计约 8–10 分钟跑完，加上容器启停总计 `<15 分钟`）；
- **非阻断 + 滑动基线防抖**：绝不因共享云端 Runner 抖动阻断次日研发合入；结果自动写入 `gh-pages` 趋势图（或自托管 Bencher），仅当连续 2 天相对 7 日滚动中位数吞吐突降 `>15%` 或 p99 突增 `>20%` 时自动发 Issue 告警。

---

### 2.5 L4 详设：实体边缘硬件 24h / 72h Soak & 额定认证（独立实验室规范）

发版前（RC 候选版跑 24h，GA 正式版跑 72h）及重大核心重构后，在独立硬件实验室对三档目标硬件预设（严格对齐文档 10 与文档 14 的 `constrained` / `standard` / `high` 枚举）执行全自动无人值守长稳认证与故障注入。

#### A. 三档硬件预设认证矩阵

| 硬件档位预设 | 代表实验室机型 | 系统与资源硬限（`systemd` + `MALLOC_CONF`） | 标定负载画像（$L_{\max}$ 寻优目标） | 72h 额定认证负载（$0.70 \times L_{\max}$） | 专属硬件底线红线 |
|---|---|---|---|---|---|
| **`constrained`** | 2–4C ARM64（Cortex-A53/A55），512 MB RAM，8–16 GB eMMC | `MemoryHigh=320M`, `MemoryMax=448M`, `TasksMax=128`, `narenas:2,dirty_decay_ms:1000` | 10k 点，100ms 稀疏（10% 变化）+ 1 路北向语义 JSON，预期 $L_{\max} \ge 80\text{k pts/s}$ | 持续 $\ge 56\text{k pts/s}$ 连续 72 小时 | 峰值 RSS **≤ 90 MB**（稳态 ≤ 65 MB）；eMMC 日写 **≤ 30 MB/天**；零 OOMKill |
| **`standard`** *(默认主认证档)* | **ROC-RK3588J-RT**（4×A76 + 4×A55），4 GB RAM，eMMC + 10GE 物理对端 | `MemoryHigh=768M`, `MemoryMax=1024M`, `TasksMax=256`, `narenas:4,dirty_decay_ms:1000` | 100k 点，100ms 稀疏/稠密 + 4 路北向扇出（TB+Kafka+OPC UA）+ 32 WS 客户端，预期 $L_{\max} \ge 200\text{k pts/s}$ | 持续 $\ge 140\text{k pts/s}$ 连续 72 小时 | 峰值 RSS **≤ 120 MB**（稳态 ≤ 95 MB）；eMMC 日写 **≤ 50 MB/天**；SoC 温度 ≤ 80℃ 且热降频恢复后吞吐不丢数据 |
| **`high`** | 16C+ x86_64 / ARM64 变电站服务器，8–16 GB RAM，NVMe | `MemoryHigh=3072M`, `MemoryMax=4096M`, `TasksMax=512`, `narenas:8,dirty_decay_ms:2000` | 100k–200k 点，100ms 稠密 + 16 路北向扇出 + 128 WS 客户端，预期 $L_{\max} \ge 500\text{k pts/s}$ | 持续 $\ge 350\text{k pts/s}$ 连续 72 小时 | 峰值 RSS **≤ 256 MB**（稳态 ≤ 160 MB）；端到端 p99 ≤ 1.0 ms；FD 零泄漏 |

#### B. 72 小时 Soak 自动观测与判据清单

实验室外置守护脚本 `ng-gateway-bench soak` 每 60 秒无侵入采集一组环境与进程遥测并追加写入 JSONL（72h 共 4,320 个采样点）：
1. **内存泄漏判据（RSS 线性回归斜率）**：忽略前 2 小时预热期，对第 2h–72h 的 `VmRSS`（`/proc/<pid>/status`）与 `jemalloc` `stats.allocated` 做最小二乘线性回归，要求斜率 **`≤ 0.5 MB / 24h`**（且 72h 总漂移 `< 3%`），同时 `jemalloc` `resident / allocated ≤ 1.35`（排查分配器碎片）；
2. **eMMC 闪存寿命保护判据**：采样 `/proc/<pid>/io` 的 `write_bytes` 与块设备 `/sys/block/mmcblk*/stat`，换算 24 小时物理写入总量必须 **`≤ 50 MB / 24h`**（空闲待机态须 `≤ 1 MB / 24h`，验证 SQLite WAL + ThingsBoard 独立快照节流生效）；
3. **SQLite WAL 水位判据**：每分钟轮询 `gateway.db-wal` 文件大小，稳态峰值必须 **`≤ 16 MiB`**（`wal_autocheckpoint = 1000` 自动回落，严禁 WAL 无限膨胀占满 eMMC）；
4. **CPU 温度与热降频观测**：读取 `/sys/class/thermal/thermal_zone*/temp` 与 `/sys/devices/system/cpu/cpufreq/policy*/scaling_cur_freq`，记录全程最高温与降频时长；若发生热降频须自动标注于报告并核实吞吐恢复与无积压雪崩；
5. **句柄与线程数稳定性**：`/proc/<pid>/fd` 数量与 `/proc/<pid>/status` `Threads` 在第 2h–72h 波动范围必须有界（`ΔFD ≤ 8`、`ΔThreads ≤ 4`，彻底拦截 TCP 套接字泄漏与孤儿 Tokio 任务）。

#### C. L4 五大故障注入验收矩阵（独立实验室实机执行）

| 故障注入编号 | 注入手法（全外部零侵入） | 验收刚性判据 |
|---|---|---|
| **FI-1 慢消费者背压** | 用 `toxiproxy` 对 4 路北向中的第 4 路注入 `500ms` 延迟 + `100 KB/s` 限速 10 分钟后恢复 | 其余 3 路健康北向吞吐波动 `< 2%`、p99 波动 `< 50 µs`；总 RSS 零暴涨；恢复后自动拉齐最新值 |
| **FI-2 Broker 暂停与断连** | `docker pause` 冻结 Mosquitto / Kafka 60 秒后 `unpause` | 网关无 panic、无线程暴增、CPU 不空转（`<+5%`）；恢复连接后 `≤ 5s` 自动重连并补发最新态 |
| **FI-3 南向断线重连风暴** | `tc netem loss 30%` + 每 15 秒用 `iptables REJECT` 同时掐断 20 条南向 TCP 连接，循环 10 轮 | 指数退避 + Jitter 生效；FD 零泄漏；无“单设备离线触发整机 `systemd` Watchdog 重启” |
| **FI-4 外部插件崩溃自愈** | 在 S4 高载运行期间，向外部 gRPC-UDS / `memfd` 插件子进程连续 5 次发送 `SIGKILL` | 主进程零 panic、其他内置通道 p99 无抖动；`≤ 3s` 自动拉起新子进程并重建 `memfd` 环（旧 FD 零泄漏） |
| **FI-5 授权受控掉电** | 仅在实验室获得明确授权后，用可编程 PDU 在写控制审计、配置修改、ThingsBoard Checkpoint 落盘窗口断电 5 次 | 重启后 `PRAGMA integrity_check` = `ok`；已提交控制审计零丢失、`outcome_unknown` 保护生效且**绝不重复下发物理控制指令**；坏 Checkpoint 经 `AutoResetCleanSession` 自动隔离自愈 |

---

## 3. 重写 `ng-gateway-bench` 全链路黑盒压测引擎详细设计

彻底删除现网 `ng-gateway-bench/src/{ingress.rs,protocol/,scenarios.rs,bin/gateway_workload.rs}` 的空壳裸驱动路径，将其重构为一个**100% 面向真实 `ng-gateway-bin` 进程的工业级全链路黑盒压测编排器**。

### 3.1 新目录结构与模块职责

```text
ng-gateway-bench/
├── Cargo.toml                  # 纯黑盒客户端依赖：clap/tokio/reqwest/hdrhistogram/rumqttc/rdkafka/serde_json/sysinfo
└── src/
    ├── main.rs                 # CLI 入口：run / soak / compare / render-md 四个子命令
    ├── cli.rs                  # 强类型参数与 Profile 解析（ci-nightly / local-fast / lab-soak / lab-lmax）
    ├── harness/
    │   ├── mod.rs              # 网关生命周期编排：临时数据目录、--init-empty 初始化、启动真实 ng-gateway-bin、健康等待、优雅停机与清理
    │   ├── provisioner.rs      # 通过真实 REST API (/api/v1/...) 下发通道/设备/点位/北向应用/规则/死区/Wire Tap 配置
    │   └── fault_injector.rs   # 外部故障注入驱动：慢端代理、网络抖动、外部插件 SIGKILL、热更新单点 Patch
    ├── peers/
    │   ├── mod.rs              # 南向真实对端生成器接口（对接 tools/test-peers 或本机高吞吐 TCP 物理协议从站）
    │   ├── modbus_source.rs    # 可控稀疏(1%)/稠密(100%)突变、模拟量噪声注入与单调序列/时间戳打标
    │   └── sink_verifier.rs    # 真实北向实收核验器（MQTT/Kafka/OPC UA Client），解析完整 15 字段语义 JSON、核算丢包与端到端延迟
    ├── observer/
    │   ├── mod.rs              # 零侵入观测聚合器（严禁任何进程内插桩！）
    │   ├── proc_sampler.rs     # 采样 /proc/<pid>/{status,stat,io,fd}（macOS 回退 sysinfo）与热区/CPU 频点
    │   ├── metrics_scraper.rs  # 定时拉取并解析真实 /metrics（Prometheus OpenMetrics 文本）与 jemalloc 指标
    │   └── latency_hdr.rs      # 基于 hdrhistogram 的无失真 p50/p95/p99/p99.9/max 延迟直方图
    ├── scenarios/
    │   ├── mod.rs              # 场景注册表与统一 ScenarioRunner Trait
    │   ├── s1_southward.rs     # S1：10k/100k 点 100ms/1s 稀疏(1%) & 稠密(100%) 南向采集
    │   ├── s2_fanout.rs        # S2：4 路 / 16 路北向并发扇出（ThingsBoard + Kafka + OPC UA Server）
    │   ├── s3_deadband.rs      # S3：数值死区 & 心跳抑制收益对照压测
    │   ├── s4_plugin_tracks.rs # S4：内置静态 vs 外部 gRPC-UDS 微批流 vs Linux memfd SHM 三轨对决
    │   ├── s5_slow_consumer.rs # S5：慢消费者 500ms 背压与最新值覆盖隔离压测
    │   ├── s6_hot_reload.rs    # S6：100k 点单点热更新（验证 migrate_for_topology 零闪烁/0 伪变化风暴）
    │   ├── s7_control_qos.rs   # S7：高频物理控制下发并发延迟与互斥隔离
    │   └── s8_wire_tap.rs      # S8：Wire Tap 关态 vs 开态热路径损耗基准（验证关态 <1 ns）
    └── report/
        ├── mod.rs              # BenchmarkReportV1 标准 JSON 输出、7 日基线对比与 Markdown/Bencher 适配导出
        └── budget_check.rs     # 对照第 4 章量化预算执行红线校验
```

### 3.2 新 CLI 契约与结构化报告 Schema

```bash
# 1. Nightly CI 全链路黑盒压测（执行 S1–S8，生成 JSON 报告 + Markdown 摘要）
ng-gateway-bench run \
  --gateway-bin ./target/release/ng-gateway-bin \
  --profile ci-nightly \
  --scenarios s1,s2,s3,s4,s5,s6,s7,s8 \
  --peers-env-file target/peers.env \
  --warmup-secs 10 \
  --duration-secs 30 \
  --output target/bench/nightly-report.json \
  --bencher-json target/bench/nightly-bencher.json

# 2. 本地开发者快速验证单项重构（例如仅跑 S3 死区对照 + S6 100k 点热更新）
ng-gateway-bench run \
  --gateway-bin ./target/release/ng-gateway-bin \
  --profile local-fast \
  --scenarios s3,s6 \
  --output target/bench/local-s3-s6.json

# 3. 硬件实验室 L4 72h 额定容量浸泡与 L_max 寻优
ng-gateway-bench soak \
  --gateway-bin /usr/bin/ng-gateway \
  --hw-profile standard \
  --mode rated-72h \
  --target-rate-pts 140000 \
  --duration-hours 72 \
  --fault-schedule lab/fi-schedule.toml \
  --output-dir /var/tmp/ng-lab-72h-run

# 4. 与历史 7 日滑动基线进行统计学防抖比对
ng-gateway-bench compare \
  --current target/bench/nightly-report.json \
  --history-dir gh-pages/bench-history/ \
  --window-days 7 \
  --throughput-drop-pct 15.0 \
  --p99-rise-pct 20.0
```

### 3.3 八大标准全链路压测场景矩阵（S1–S8）

以下 **8 大场景**完整覆盖文档 07、文档 06、文档 02 与文档 12 的全部核心架构特性，并彻底消除现网盲区：

| 场景 ID | 场景名称 | 拓扑与流量配置 | 核验核心机制与观测重点 | 通过红线（Tier 2 `standard` 参照） |
|---|---|---|---|---|
| **S1** | **南向规模化稀疏 / 稠密采集基线** | 4 个子矩阵：① 10k 点 / 1s / 1% 稀疏；② 10k 点 / 100ms / 100% 稠密；③ 100k 点 / 1s / 1% 稀疏；④ 100k 点 / 100ms / 100% 稠密；1 路北向完整 15 字段语义 JSON | 真实核验 `ChannelSoaStore` 零写放大（稀疏 1% 时 CPU 与内存零页拷贝抖动）与 `ShardedForwarder` 多核线性伸缩 | 100k 稀疏 CPU `< 12%`、p99 `≤ 0.45 ms`；100k 稠密稳态吞吐 `≥ 100k pts/s`（极限模式 `≥ 250k pts/s`），零丢点，RSS `≤ 95 MB` |
| **S2** | **4 路 / 16 路北向并发扇出** | 100k pts/s 稠密变更输入，同时挂载 **4 路**（ThingsBoard MQTT 语义 JSON + Kafka `EnvelopeJson` + Kafka `jaq-core` `mapped_json` + OPC UA Server）及 **16 路**（4× 异构订阅集群） | 核验单份 `Arc<ColumnarBatch>` 零重复读取、`StripedAppInbox` 零 `Mutex` 争用、`FastSemanticJsonWriter` 与 `jaq-core` 并发伸缩性 | 4 路总输出 `≥ 400k 点次/s`（单点吞吐相对 1 路衰减 `≤ 12%`）；16 路总输出 `≥ 1.2M 点次/s`（衰减 `≤ 25%`）；全路径零 1–8ms 锁退避尖刺 |
| **S3** | **数值死区 & 心跳抑制收益对照** | 100k 点模拟量以 100ms 周期注入 1,000k 原始读数/s（叠加 ±0.05% ADC 高斯噪声 + 10% 真实阶跃 + 1% 质量突变），对比 **A 组（无死区）** vs **B 组（`Percent(0.1%)` + `max_report_interval_ms = 30_000`）** | 同台量化死区降噪收益，并校验**质量突变 100% 零延迟穿透死区**、**30s 心跳按时保活** | B 组相对 A 组北向流量与 JSON 编码 CPU 降低 **≥ 75%**；1% 质量突变告警端到端 p99 `≤ 0.5 ms`（0 误吞）；30s 心跳漏报率 = `0` |
| **S4** | **三轨驱动同台对决（静态 vs gRPC-UDS vs `memfd` SHM）** | 同一 100k pts/s 负载同机依次运行于：① 静态编译内置驱动；② 外部子进程 gRPC-UDS（1,000 点微批流）；③ 外部子进程 gRPC-UDS + Linux `memfd` + `eventfd` 无锁 SPSC 共享内存环 | 量化三轨吞吐、端到端 p99 延迟、RSS 增量与 IPC 拷贝成本，并注入 1 次 `SIGKILL` 验证外部插件自愈 | ① 静态 `≥ 250k pts/s` / p99 `≤ 0.35 ms`；② gRPC-UDS `≥ 120k pts/s` / p99 `≤ 1.2 ms`；③ `memfd` SHM `≥ 220k pts/s` / p99 `≤ 0.55 ms`；`SIGKILL` 自愈 `≤ 3s` |
| **S5** | **慢消费者背压与最新值覆盖隔离** | 4 路北向并发 @ 100k pts/s，通过 `toxiproxy` 给第 4 路注入 `500ms` 延迟 30s → 彻底断连 30s → 恢复 | 核验 `StripedAppInbox` 有界队列溢出时仅置位慢端 `repair_device_bitset`，实现**强隔离 + 最新值覆盖**，绝不反压拖垮南向与其他 3 路 | 3 路健康北向吞吐下降 **`< 2%`**、p99 抖动 **`< 50 µs`**；网关 RSS 增长 **`≤ 8 MB`**（严格封顶）；第 4 路恢复后 `≤ 2s` 收到最新值且无陈旧积压爆发 |
| **S6** | **100k 点单点热更新零闪烁压测** | 100k 点稳态运行（开启 `Percent(0.1%)` 死区，所有点处于稳态），通过 `PUT /api/v1/points/{id}` / `POST /api/v1/points` 执行单点新增、单点改名与单点修改缩放 | 核验文档 07 `ChannelSoaStore::migrate_for_topology` 与文档 02 双缓冲热更新：99,999 个未变点必须无损继承当前值与死区锚点 | 热更新切换期间 **0 个未变点变 `None` 闪烁**；未变点伪变化上报数 **== 0**（杜绝 99,999 点风暴）；单通道 1,000 点迁移耗时 `< 80 µs`，全网关 API 响应 `< 150 ms` |
| **S7** | **高频物理控制下发并发延迟与互斥隔离** | 背景保持 100k pts/s 采集负载，32 个并发客户端以 `500 req/s` 向不同设备与同一独占串口/单连接 PLC 发送 `POST /api/v1/control/write-point`（含 `control_audit` 落盘） | 核验 SQLite `WAL + FULL` Group Commit 吞吐、单连接互斥排队不丢失指令，以及控制下发不阻塞其余通道采集 | 控制端到端写回（含物理从站读回校验）p50 `≤ 8 ms`、p99 `≤ 40 ms`；审计落盘成功率 **100%**；非目标通道采集 p99 波动 `< 10%` |
| **S8** | **Wire Tap 关态 vs 开态热路径损耗基准** | 100k pts/s 稳态 Modbus/OPC UA 采集，对比：① 对照组（无 Wire Tap 逻辑开销）；② 关态组（启用 `WireTapSlot` 门控但未建会话）；③ 开态组（开启 1 路活跃抓包会话 + 环形池 + 脱敏） | 配合 L1 `gungraun` 与 L3 吞吐对比，精确量化文档 12 [`WireTapSlot::tap()`](12-support-bundle-and-wire-tap-design.md#L641-L647) 单指令 `AtomicBool::load(Relaxed)` 关态开销与开态边界 | **关态损耗 `< 1 ns/帧`（L1 指令差 ≤ 2 条，L3 吞吐差 `< 0.5%`）**；开态单通道吞吐衰减 `≤ 5%`，且环形池内存严格封顶于配置上限 |

### 3.4 零侵入观测协议（Zero-Instrumentation Observation Protocol）

> [!CAUTION]
> **铁律**：自本重构完成后，**永久禁止**向任何生产 crate（`ng-gateway-*`、`ng-netd`）添加 `#[cfg(ng_measurement)]`、测量专用编译 Profile、测量专用环境变量、硬编码测试点名（如 `"p1-0-"` / `"RTU_0_0"`）或进程内巨型追踪数组。任何性能数据必须通过下述 **四维零侵入黑盒协议** 获取。

```mermaid
flowchart LR
    SRC["南向压测对端 (External Peer)\n注入单调递增 seq + 写源时间戳 t0\n(如 Float64 编码或协议 SourceTimestamp)"] -->|"真实 TCP / UDS"| GW["真实发行版 ng-gateway-bin\n(零测量编译宏 · 100% 生产代码)"]
    GW -->|"真实 MQTT / Kafka / OPC UA"| SINK["北向实收核验器 (Sink Verifier)\n记录真实到达时刻 t1\n核算 15 字段完整度、丢包与 t1 - t0 HDR 直方图"]
    GW -.->|"GET /metrics (标准 OpenMetrics)"| OBS["ng-gateway-bench\n零侵入观测聚合器"]
    OS["Linux /proc/<pid>/{status,stat,io,fd}\n+ jemalloc / sysfs thermal"] -.->|"500ms 外部只读采样"| OBS
    SRC -.->|"已发送真实计数"| OBS
    SINK -.->|"已核验实收计数 + HDR 延迟"| OBS
```

1. **外部时间戳与精确端到端延迟**：压测对端与实收核验器同驻 `ng-gateway-bench` 协调器（或同机共享 `CLOCK_MONOTONIC` / 跨机 PTP 同步），南向对端把 `(point_seq, t0_mono_us)` 编码为合法业务载荷（如 64 位整数点或源时间戳字段 `sourceTime`），北向核验器在 Broker 收到真实解码帧后立即取 `t1`，计算 `e2e_latency = t1 - t0`，装入 `hdrhistogram::Histogram<u64>`（精度 3 位有效数字，内存恒定仅 ~32 KiB），同时通过连续 `point_seq` 精确检测任何静默丢点或乱序。
2. **标准 `/metrics` 与 OS 外部采样**：`ng-gateway-bench` 每 500ms 通过标准生产端口拉取一次 `/metrics`（获取 `ng_southward_points_total`、`ng_northward_messages_total`、`ng_deadband_suppressed_total`、`jemalloc_allocated_bytes`、`jemalloc_resident_bytes`），并直接只读解析宿主机 `/proc/<pid>/{status,stat,io,fd}`。

以下是零侵入 OS 进程采样器核心 Rust 实现（零 `unwrap`/`expect`、符合 `ng-gateway` 树形导入与标准英文注释规范）：

```rust
//! Zero-instrumentation OS process resource sampler reading Linux `/proc/<pid>/*`.
//!
//! Collects RSS, virtual size, CPU jiffies, physical disk write bytes, open file
//! descriptors, and thread count externally without injecting any instrumentation
//! into the target `ng-gateway-bin` binary.

#![forbid(unsafe_code)]

use std::{
    fs,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::PathBuf,
    time::{Duration, Instant},
};

/// Single point-in-time external OS resource sample for a running gateway process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcSample {
    /// Elapsed milliseconds since benchmark start.
    pub elapsed_ms: u64,
    /// Resident Set Size (`VmRSS`) in bytes.
    pub rss_bytes: u64,
    /// Peak Resident Set Size (`VmHWM`) in bytes.
    pub peak_rss_bytes: u64,
    /// Active OS thread count (`Threads`).
    pub thread_count: u32,
    /// Currently open file descriptors counted under `/proc/<pid>/fd`.
    pub open_fds: u32,
    /// Cumulative bytes sent to the underlying storage layer (`write_bytes` in `/proc/<pid>/io`).
    pub storage_write_bytes: u64,
    /// Cumulative user + kernel CPU ticks from `/proc/<pid>/stat`.
    pub cpu_ticks_total: u64,
}

/// External non-intrusive sampler bound to a live gateway PID.
pub struct LinuxProcSampler {
    pid: u32,
    started_at: Instant,
    proc_dir: PathBuf,
}

impl LinuxProcSampler {
    /// Construct a sampler targeting an existing process `pid`.
    pub fn new(pid: u32) -> Self {
        Self {
            pid,
            started_at: Instant::now(),
            proc_dir: PathBuf::from(format!("/proc/{pid}")),
        }
    }

    /// Capture one consistent external resource snapshot without signaling or locking the target.
    pub fn sample(&self) -> StdResult<ProcSample> {
        let status = fs::read_to_string(self.proc_dir.join("status"))?;
        let rss_bytes = parse_status_kib(&status, "VmRSS:").unwrap_or(0).saturating_mul(1024);
        let peak_rss_bytes = parse_status_kib(&status, "VmHWM:").unwrap_or(0).saturating_mul(1024);
        let thread_count = parse_status_u64(&status, "Threads:")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);

        let open_fds = count_dir_entries(&self.proc_dir.join("fd"))?;

        // `/proc/<pid>/io` may be unreadable on restricted containers; fall back to 0 cleanly.
        let storage_write_bytes = fs::read_to_string(self.proc_dir.join("io"))
            .ok()
            .and_then(|body| parse_status_u64(&body, "write_bytes:"))
            .unwrap_or(0);

        let stat_raw = fs::read_to_string(self.proc_dir.join("stat"))?;
        let cpu_ticks_total = parse_stat_cpu_ticks(&stat_raw).ok_or_else(|| {
            IoError::new(
                StdErrorKind::InvalidData,
                format!("malformed /proc/{}/stat payload", self.pid),
            )
        })?;

        let elapsed_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(ProcSample {
            elapsed_ms,
            rss_bytes,
            peak_rss_bytes,
            thread_count,
            open_fds,
            storage_write_bytes,
            cpu_ticks_total,
        })
    }

    /// Compute least-squares linear RSS drift slope in MiB/day over a steady-state sample series.
    ///
    /// Samples earlier than `warmup` are excluded so initial arena population does not skew leak detection.
    pub fn rss_drift_mib_per_day(samples: &[ProcSample], warmup: Duration) -> Option<f64> {
        let warmup_ms = u64::try_from(warmup.as_millis()).ok()?;
        let steady = samples
            .iter()
            .filter(|s| s.elapsed_ms >= warmup_ms)
            .collect::<Vec<_>>();
        if steady.len() < 2 {
            return None;
        }

        let n = steady.len() as f64;
        let mut sum_x = 0.0_f64;
        let mut sum_y = 0.0_f64;
        for s in &steady {
            let days = (s.elapsed_ms as f64) / 86_400_000.0;
            let mib = (s.rss_bytes as f64) / (1024.0 * 1024.0);
            sum_x += days;
            sum_y += mib;
        }
        let mean_x = sum_x / n;
        let mean_y = sum_y / n;

        let mut cov_xy = 0.0_f64;
        let mut var_x = 0.0_f64;
        for s in &steady {
            let dx = (s.elapsed_ms as f64) / 86_400_000.0 - mean_x;
            let dy = (s.rss_bytes as f64) / (1024.0 * 1024.0) - mean_y;
            cov_xy += dx * dy;
            var_x += dx * dx;
        }
        if var_x <= f64::EPSILON {
            return None;
        }
        Some(cov_xy / var_x)
    }
}

/// Parse a `Key: <value> kB` field from `/proc/<pid>/status`.
fn parse_status_kib(content: &str, key: &str) -> Option<u64> {
    parse_status_u64(content, key)
}

/// Parse the first decimal `u64` token following `key` on any line.
fn parse_status_u64(content: &str, key: &str) -> Option<u64> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            if let Some(token) = rest.split_whitespace().next() {
                return token.parse::<u64>().ok();
            }
        }
    }
    None
}

/// Count directory entries without collecting filenames into a `Vec`.
fn count_dir_entries(path: &PathBuf) -> StdResult<u32> {
    let mut count = 0u32;
    for entry in fs::read_dir(path)? {
        if entry.is_ok() {
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}

/// Extract `utime + stime` (fields 14 and 15) from `/proc/<pid>/stat`, safely handling
/// process names (`comm`) containing spaces or parentheses.
fn parse_stat_cpu_ticks(stat_line: &str) -> Option<u64> {
    let close_paren = stat_line.rfind(')')?;
    let after_comm = stat_line.get(close_paren + 1..)?;
    let mut fields = after_comm.split_whitespace();
    // Field 3 (`state`) is index 0 in `after_comm`; field 14 (`utime`) is index 11, field 15 (`stime`) is index 12.
    let utime = fields.nth(11)?.parse::<u64>().ok()?;
    let stime = fields.next()?.parse::<u64>().ok()?;
    Some(utime.saturating_add(stime))
}
```

---

## 4. 量化性能预算（Performance Budgets）与退化 SLA 矩阵

性能不是口号，而是可编译期、PR 期、Nightly 期与发版期**逐级验收的硬预算**。下表将全系统性能指标精确到数字并锚定责任层：

### 4.1 微原语级硬预算（L1 `gungraun` + L2 `dhat` / `criterion`）

| 指标项 | 所属模块 | 精确预算上限 | 验证工具与频率 | 越线动作 |
|---|---|---|---|---|
| **SoA 标量原地写 `write_scalar`** | `ng-gateway-core::southward::state::soa` | **≤ 65 指令/点**（x86_64 Callgrind）；墙钟 **≤ 20 ns/点** | L1 `gungraun`（PR）+ L2 `criterion`（Nightly） | PR `+8%` 阻断合并 |
| **SoA 无锁读 `read_slot`** | `ng-gateway-core::southward::state::soa` | **≤ 45 指令/点**；墙钟 **≤ 15 ns/点** | L1 `gungraun`（PR）+ L2 `criterion`（Nightly） | PR `+8%` 阻断合并 |
| **死区+心跳门控 `evaluate_report_gate`** | `ng-gateway-core::southward::state::deadband` | **≤ 38 指令/点**（抑制态零冷列/零队列访问） | L1 `gungraun`（PR） | PR `+8%` 阻断合并 |
| **DirtyQueue 2 级位图批出队** | `ng-gateway-core::southward::state::dirty` | **≤ 120 指令/脏设备**（100k 点表 1% 稀疏）；锁获取 **1 次/批** | L1 `gungraun`（PR） | PR `+8%` 阻断合并 |
| **完整 15 字段流式 JSON 编码** | `ng-gateway-spi::codec::FastSemanticJsonWriter` | **≤ 850 指令/点**；墙钟 **≤ 220 ns/点**（`≥ 8×` 快于 `serde_json`） | L1 `gungraun`（PR）+ L2 `criterion`（Nightly） | PR `+8%` 阻断合并 |
| **`jaq-core` 简单路径直投 Fast Path** | `ng-gateway-spi::mapping` | **≤ 320 指令/点**（零 `serde_json::Value` 中间树） | L1 `gungraun`（PR） | PR `+8%` 阻断合并 |
| **Linux `memfd` SPSC 环单槽推/拉** | `ng-gateway-plugin-sdk::ringbuf` | **≤ 35 指令/槽**（64B `[AtomicU64; 8]` 原子读写） | L1 `gungraun`（PR）+ Miri（Nightly） | PR `+8%` 阻断合并 |
| **热路径每点稳态堆分配数** | SoA + 死区 + DirtyQueue + 15 字段 JSON + Modbus 原地解码 | **严格 == 0 allocs/pt**（`dhat` `total_blocks == 0`） | L2 `dhat 0.3.3` testing mode（**PR 必跑**） | **> 0 立即硬阻断 PR** |
| **Wire Tap 关态门控开销** | `ng-gateway-spi::wire_tap::WireTapSlot::tap` | **≤ 2 指令 / 帧**，墙钟 **`< 1 ns`（实测 ~0.3 ns）** | L1 `gungraun`（PR）+ L3 S8（Nightly） | PR `+1` 额外分支指令即告警 |

### 4.2 端到端数据面与边缘系统级硬预算（L3 Nightly + L4 实验室）

| 维度 | 量化预算指标 | `constrained`（512MB ARM64） | `standard`（RK3588J-RT 4GB） | `high`（8GB+ 变电站机） | 验证层级 |
|---|---|---|---|---|---|
| **稳态吞吐（1 路 15 字段语义 JSON）** | 持续无丢点吞吐（S1/S3） | **≥ 80k pts/s**（72h 额定 ≥ 56k） | **≥ 200k pts/s**（72h 额定 ≥ 140k） | **≥ 500k pts/s**（72h 额定 ≥ 350k） | L3 / L4 |
| **多路北向扇出衰减率** | 4 路异构北向相对 1 路（S2） | ≤ 15% | **≤ 12%** | ≤ 10% | L3 / L4 |
| **端到端数据面延迟（100k pts/s）** | p50 / p95 / **p99** / p99.9 | p99 **≤ 0.80 ms** | p50 ≤ 0.12 ms · **p99 ≤ 0.35 ms** · p99.9 ≤ 1.2 ms | p50 ≤ 0.08 ms · **p99 ≤ 0.20 ms** · p99.9 ≤ 0.8 ms | L3 / L4 |
| **物理控制下发端到端延迟（S7）** | 100k 采集并发下 500 req/s 写点 | p99 ≤ 60 ms | **p99 ≤ 40 ms**（p50 ≤ 8 ms） | p99 ≤ 25 ms | L3 / L4 |
| **10 万点稳态 / 峰值 RSS 上限** | 含 SoA + 死区 + 4 路北向 + UI | 稳态 ≤ 65 MB / **峰值 ≤ 90 MB** | 稳态 ≤ 95 MB / **峰值 ≤ 120 MB** | 稳态 ≤ 160 MB / **峰值 ≤ 256 MB** | L3 / L4 |
| **72h RSS 内存漂移斜率** | 扣除 2h 预热期线性回归 | **≤ 0.25 MB / 24h** | **≤ 0.50 MB / 24h** | **≤ 1.0 MB / 24h** | L4 |
| **eMMC Flash 物理日写入量** | 稳态负载下 `/proc/<pid>/io` | **≤ 30 MB / 24h** | **≤ 50 MB / 24h**（空闲 ≤ 1 MB/24h） | ≤ 100 MB / 24h | L4 |
| **SQLite WAL 文件稳态上限** | `gateway.db-wal` 尺寸 | ≤ 8 MiB | **≤ 16 MiB** | ≤ 32 MiB | L4 |
| **网关冷启动至 `/health/ready`** | 含加载 10k 点表 + 启动服务 | **≤ 2.0 s** | **≤ 1.5 s** | **≤ 1.0 s** | L3 / L4 |
| **100k 点单点热更新（S6）** | `migrate_for_topology` + 双缓冲切换 | 1k 点/通道 `< 150 µs`；0 闪烁 / 0 伪风暴 | 1k 点/通道 **`< 80 µs`**；0 闪烁 / 0 伪风暴 | 1k 点/通道 `< 50 µs`；0 闪烁 / 0 伪风暴 | L3 / L4 |
| **外部插件 `SIGKILL` 崩溃自愈（S4）** | 检测退出 → 重启 → `memfd` 重建 | ≤ 4.0 s | **≤ 3.0 s**（零 FD 泄漏） | ≤ 2.0 s | L3 / L4 |

### 4.3 性能退化分级 SLA 响应矩阵

| 退化等级 | 触发条件 | 自动化动作 | 响应 SLA 与处置流程 |
|---|---|---|---|
| **Level 1：观察提醒（Warn）** | L1 `gungraun` 指令数增 `+3% ~ +8%`；或 L3 Nightly 单日吞吐波动 `-10% ~ -15%` | PR 自动评论展示精确函数级指令 Diff；不阻断合并 | PR 作者在 Review 评论中确认是否符合预期（如新增必选安全校验），无须额外审批 |
| **Level 2：PR 硬阻断（Hard-Block）** | L1 `gungraun` 指令数增 **`> +8%`**；或 L2 **`dhat` 热路径堆分配 `> 0`** | GitHub Actions 标红阻断合并 | 必须在 PR 内优化消除退化；如因合规/安全强需求确须突破预算，须经 1 名架构师评审并更新基线 + 添加 `perf-budget-approved` 标签与书面说明 |
| **Level 3：Nightly 连续退化（Alert）** | L3 连续 2 个 Nightly 相对 7 日滚动中位数吞吐降 **`> 15%`** 或 p99 升 **`> 20%`** | 自动创建带 `perf-regression` 标签的 GitHub Issue，附 7 日趋势链接与嫌疑 Commit 范围 | 24 小时内指派负责人，48 小时内用第 6 章火焰图 / `dhat` SOP 定位根因，72 小时内合入修复 PR |
| **Level 4：发版阻断（Release-Blocker）** | L4 实机 24h/72h Soak 任一红线失守（丢包、RSS 泄漏超标、eMMC 日写 `> 50 MB`、掉电控制重发或损坏） | 冻结 GA Release Tag 签发 | 必须修复并**从头重跑完整连续窗口**（严格沿袭 `qualification.md` 禁止拼接短测的铁律） |

---

## 5. CI 连续基准追踪与自动退化告警方案

### 5.1 2026 连续基准平台选型深度对比：`bencher` vs 轻量 GitHub Actions 方案

在 2026 年的 Rust 持续基准生态中，主流落地方案分为**重型专业平台（`bencher`）**与**零运维轻量组合（`rust-bench-compare-action` + `github-action-benchmark`）**。下表从噪声抑制、运维成本、数据主权与适配器完整度四维做出客观工程选型：

| 对比维度 | 方案 A：**`bencher`**（开源自托管 Docker / Bencher Cloud） | 方案 B：**GitHub Actions 原生组合**（`wcampbell0x2a/rust-bench-compare-action` + `benchmark-action/github-action-benchmark`） |
|---|---|---|
| **原生 Rust 适配器** | 原生内置 `--adapter rust_gungraun`、`--adapter rust_criterion`、`--adapter json`（BMF 格式） | `rust-bench-compare-action@v1` 原生支持 `harness: 'gungraun'` PR 双分支直接对比；`github-action-benchmark@v1` 支持 `customBiggerIsBetter` / `customSmallerIsBetter` JSON 趋势图 |
| **统计学噪声抑制** | **极强**：内置 Student's t-test、滑动窗口边界（Percentage / Standard Deviation Boundary）、自动按 `(project, branch, testbed)` 分离基线 | **中等**：L1 `gungraun` 本身 `<0.1%` 噪声无需复杂统计；L3 Nightly 需配约 40 行 `ng-gateway-bench compare` 脚本实现 7 日中位数 + 连续 2 次防抖 |
| **PR 交互体验** | `--github-actions $GITHUB_TOKEN` 自动发富文本 PR 评论表格 + 历史曲线链接 + `--error-on-alert` 精准门禁 | `rust-bench-compare-action` 在 PR 自动更新对比评论；`github-action-benchmark` 自动推送交互式 Chart.js 历史趋势页至 `gh-pages` 分支 |
| **基础设施与密钥依赖** | 需维护 `BENCHER_API_KEY` 与独立自托管 PostgreSQL/SQLite 服务（或使用云端托管，免费版有限额） | **零外部服务、零付费、零长效 Secret**：100% 寄生于 GitHub Actions + `gh-pages` 静态分支，离线内网 GitLab/Gitea 亦可零改造平移 |
| **推荐落地策略** | **Stage 6 (`S6.1`) 及后续进阶可选升级**：当硬件实验室接入多台实机 Runner（RK3588 / 512MB ARM64 / x86_64）需按 `testbed` 统一可视化管理时一键对接自托管 `bencher`（`ng-gateway-bench` 原生输出 `--bencher-json` BMF 格式，零代码改动！） | **Stage 5 (`S5.5`) 默认首选（零运维立即上线）**：PR 跑 L1 `gungraun`（`+3%` 警告 / `+8%` 阻断）+ L2 `dhat` 零分配阻断；Nightly 跑 L3 `ng-gateway-bench` + 7 日滑动防抖 + `gh-pages` 趋势图 |

---

### 5.2 可直接落地的 `.github/workflows/ci-bench.yml` 完整配置

本工作流独立于文档 03 的 `ci-pr.yml` 与 `ci-nightly.yml`，职责严格聚焦于**性能门禁与趋势追踪**。它通过共享同一套 `sccache` + `Swatinem/rust-cache` 保持 2–3 分钟级 PR 反馈，并在 Nightly 尾部执行 7 日滑动基线防抖告警与 `gh-pages` 趋势归档：

```yaml
name: Continuous Benchmarking & Performance Governance

on:
  pull_request:
    branches: [main, refactor/v1]
    paths:
      - 'Cargo.toml'
      - 'Cargo.lock'
      - 'crates/ng-gateway-types/**'
      - 'crates/ng-gateway-spi/**'
      - 'crates/ng-gateway-core/**'
      - 'crates/ng-gateway-plugin-sdk/**'
      - 'crates/ng-gateway-protocols/**'
      - 'crates/ng-gateway-southward/**'
      - 'crates/ng-gateway-northward/**'
      - 'benches/ng-gateway-microbench/**'
      - '.github/workflows/ci-bench.yml'
  push:
    branches: [main, refactor/v1]
    paths:
      - 'crates/ng-gateway-core/**'
      - 'crates/ng-gateway-spi/**'
      - 'crates/ng-gateway-types/**'
      - 'benches/ng-gateway-microbench/**'
  schedule:
    # Daily 03:00 UTC (staggered 1h after ci-nightly.yml to avoid GHCR/cache contention)
    - cron: '0 3 * * *'
  workflow_dispatch:
    inputs:
      run_e2e_nightly:
        description: 'Force full L3 black-box E2E benchmark suite (S1-S8)'
        type: boolean
        default: true
      upload_bencher:
        description: 'Also push BMF report to Bencher (requires BENCHER_API_KEY secret)'
        type: boolean
        default: false

concurrency:
  group: ci-bench-${{ github.event_name }}-${{ github.ref }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' }}

permissions:
  contents: read
  pull-requests: write
  issues: write

env:
  CARGO_TERM_COLOR: always
  CARGO_INCREMENTAL: '0'
  GUNGRAUN_LOG: warn

jobs:
  # ───────────────────────────────────────────────────────────────────────────
  # L1 + L2-Alloc (PR Gate · 2-3 min):
  #   1. Deterministic Gungraun (Callgrind + DHAT) instruction gate (<0.1% VM noise)
  #   2. Strict dhat-rs zero-allocation assertion (allocs/point == 0)
  # ───────────────────────────────────────────────────────────────────────────
  l1-deterministic-and-zero-alloc:
    name: L1 Gungraun Instruction Gate & L2 DHAT Zero-Alloc
    if: github.event_name == 'pull_request' || github.event_name == 'push'
    runs-on: ubuntu-24.04
    timeout-minutes: 15
    env:
      RUSTC_WRAPPER: sccache
      SCCACHE_GHA_ENABLED: 'true'
      RUSTFLAGS: '-C link-arg=-fuse-ld=mold'
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0

      - name: Install Valgrind, mold, and build deps
        run: |
          sudo apt-get update
          sudo apt-get install -y --no-install-recommends \
            valgrind mold clang pkg-config protobuf-compiler

      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false

      - uses: mozilla-actions/sccache-action@v0.0.9

      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: bench-l1-linux
          cache-on-failure: true

      - name: Install gungraun-runner (0.20.2 prebuilt)
        uses: taiki-e/install-action@v2
        with:
          tool: gungraun-runner@0.20.2

      - name: Run L2 DHAT hard zero-allocation gate (blocks PR if >0 allocs)
        run: |
          cargo test --release --locked \
            -p ng-gateway-microbench \
            --test zero_alloc_hot_paths \
            -- --nocapture

      - name: Run L1 Gungraun PR vs Base deterministic instruction comparison
        if: github.event_name == 'pull_request'
        id: gungraun_pr
        env:
          PR_LABELS: ${{ join(github.event.pull_request.labels.*.name, ',') }}
          BASE_SHA: ${{ github.event.pull_request.base.sha }}
        run: |
          set -euo pipefail
          # 1. Run Gungraun on PR HEAD and save named baseline `pr-head`
          cargo bench --locked -p ng-gateway-microbench --bench l1_hot_primitives -- \
            --save-baseline=pr-head

          # 2. Checkout PR base in a clean detached worktree, run baseline `pr-base`, then clean up
          base_wt="$(mktemp -d)"
          trap 'git worktree remove --force "$base_wt" 2>/dev/null || rm -rf "$base_wt"' EXIT
          git worktree add --detach "$base_wt" "$BASE_SHA"
          (
            cd "$base_wt"
            CARGO_TARGET_DIR="${{ github.workspace }}/target" \
              cargo bench --locked -p ng-gateway-microbench --bench l1_hot_primitives -- \
                --save-baseline=pr-base
          )

          # 3. Compare `pr-head` against `pr-base` using strict instruction thresholds:
          #    +3% -> warn in PR comment; +8% -> fail PR unless `perf-budget-approved` label is set.
          mkdir -p target/bench
          cargo bench --locked -p ng-gateway-microbench --bench l1_hot_primitives -- \
            --load-baseline=pr-head --baseline=pr-base \
            | tee target/bench/gungraun-diff.txt

          python3 scripts/ci/evaluate_gungraun_gate.py \
            --input target/bench/gungraun-diff.txt \
            --warn-pct 3.0 \
            --block-pct 8.0 \
            --approved-label "${PR_LABELS}" \
            --summary-md target/bench/gungraun-comment.md

      - name: Post or update PR deterministic benchmark report
        if: github.event_name == 'pull_request' && always() && hashFiles('target/bench/gungraun-comment.md') != ''
        uses: marocchino/sticky-pull-request-comment@v2
        with:
          header: ng-gateway-l1-gungraun-gate
          path: target/bench/gungraun-comment.md

      - name: Run L1 Gungraun on main push (record trend baseline)
        if: github.event_name == 'push'
        run: |
          cargo bench --locked -p ng-gateway-microbench --bench l1_hot_primitives

  # ───────────────────────────────────────────────────────────────────────────
  # L2-Criterion + L3-BlackBox E2E (Nightly · 10-15 min · Non-blocking Trend):
  #   1. Multi-threaded Criterion microbenchmarks (SoA contention, fanout)
  #   2. Real `ng-gateway-bin` + `tools/test-peers` + Mosquitto/Kafka (S1-S8)
  #   3. 7-day rolling median debounce alerting & gh-pages trend dashboard
  # ───────────────────────────────────────────────────────────────────────────
  l3-nightly-blackbox-e2e:
    name: L3 Nightly Black-Box E2E Throughput & Latency Trend (S1-S8)
    if: github.event_name == 'schedule' || (github.event_name == 'workflow_dispatch' && inputs.run_e2e_nightly == true)
    runs-on: ubuntu-24.04
    timeout-minutes: 25
    continue-on-error: true
    permissions:
      contents: write
      issues: write
      packages: read
    env:
      RUSTC_WRAPPER: sccache
      SCCACHE_GHA_ENABLED: 'true'
      RUSTFLAGS: '-C link-arg=-fuse-ld=mold'
    steps:
      - uses: actions/checkout@v4

      - name: Install build deps & mold
        run: |
          sudo apt-get update
          sudo apt-get install -y --no-install-recommends \
            mold clang pkg-config protobuf-compiler libsasl2-dev cmake jq

      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false

      - uses: mozilla-actions/sccache-action@v0.0.9

      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: bench-l3-nightly

      - name: Build real shipping ng-gateway-bin & rewritten ng-gateway-bench
        run: |
          cargo build --release --locked -p ng-gateway-bin --features preset-standard
          cargo build --release --locked -p ng-gateway-bench

      - name: Run L2 Criterion concurrent contention microbenchmarks
        run: |
          cargo bench --locked -p ng-gateway-microbench --bench l2_concurrent_wallclock -- --noplot

      - name: Start real protocol peers & brokers (tools/test-peers)
        run: |
          docker compose -f tools/test-peers/compose.interop.yml --profile all pull --quiet
          docker compose -f tools/test-peers/compose.interop.yml --profile all up -d --wait

      - name: Execute L3 full-pipeline black-box suite (S1-S8, zero instrumentation)
        run: |
          mkdir -p target/bench
          ./target/release/ng-gateway-bench run \
            --gateway-bin ./target/release/ng-gateway-bin \
            --profile ci-nightly \
            --scenarios s1,s2,s3,s4,s5,s6,s7,s8 \
            --warmup-secs 10 \
            --duration-secs 30 \
            --output target/bench/nightly-report.json \
            --gh-benchmark-json target/bench/gh-bench-throughput.json \
            --bencher-json target/bench/nightly-bencher.json

      - name: Tear down protocol peers cleanly
        if: always()
        run: docker compose -f tools/test-peers/compose.interop.yml --profile all down -v

      - name: Fetch 7-day history from gh-pages & run debounced regression check
        id: debounce
        run: |
          set -euo pipefail
          git fetch origin gh-pages:refs/remotes/origin/gh-pages 2>/dev/null || true
          mkdir -p target/bench/history
          if git rev-parse --verify refs/remotes/origin/gh-pages >/dev/null 2>&1; then
            git archive refs/remotes/origin/gh-pages bench-history 2>/dev/null \
              | tar -xf - -C target/bench/history --strip-components=1 || true
          fi
          ./target/release/ng-gateway-bench compare \
            --current target/bench/nightly-report.json \
            --history-dir target/bench/history \
            --window-days 7 \
            --consecutive-breaches 2 \
            --throughput-drop-pct 15.0 \
            --p99-rise-pct 20.0 \
            --alert-md target/bench/regression-alert.md \
            --out-status target/bench/compare-status.json

          breached="$(jq -r '.alert_triggered' target/bench/compare-status.json)"
          echo "alert_triggered=${breached}" >> "$GITHUB_OUTPUT"

      - name: Open GitHub Issue on confirmed 2-day rolling regression
        if: steps.debounce.outputs.alert_triggered == 'true'
        uses: actions/github-script@v7
        with:
          script: |
            const fs = require('fs');
            const body = fs.readFileSync('target/bench/regression-alert.md', 'utf8');
            const date = new Date().toISOString().slice(0, 10);
            await github.rest.issues.create({
              owner: context.repo.owner,
              repo: context.repo.repo,
              title: `[Perf Alert] Nightly L3 E2E regression confirmed (${date})`,
              body,
              labels: ['perf-regression', 'triage'],
            });

      - name: Publish interactive trend charts to GitHub Pages (gh-pages)
        uses: benchmark-action/github-action-benchmark@v1
        with:
          name: ng-gateway Nightly E2E Throughput (pts/s)
          tool: customBiggerIsBetter
          output-file-path: target/bench/gh-bench-throughput.json
          gh-pages-branch: gh-pages
          benchmark-data-dir-path: dev/bench
          github-token: ${{ secrets.GITHUB_TOKEN }}
          auto-push: true
          # Debounced alerting is handled above by 7-day rolling median; disable noisy 1-day alert here
          alert-threshold: '200%'
          fail-on-alert: false

      - name: Optional push to self-hosted / Cloud Bencher
        if: (inputs.upload_bencher == true || vars.ENABLE_BENCHER == 'true') && secrets.BENCHER_API_KEY != ''
        uses: bencherdev/bencher@main
        env:
          BENCHER_API_KEY: ${{ secrets.BENCHER_API_KEY }}
        run: |
          bencher run \
            --project ng-gateway \
            --testbed ubuntu-24.04-nightly \
            --branch "${GITHUB_REF_NAME}" \
            --adapter json \
            --file target/bench/nightly-bencher.json

      - name: Upload Nightly raw report artifact (30-day retention)
        if: always()
        uses: actions/upload-artifact@v4
        with:
          name: l3-nightly-bench-${{ github.run_id }}
          path: target/bench/
          retention-days: 30
```

### 5.3 统计噪声过滤与防抖规则详解

为实现**“真退化零漏报、云端噪声零误报”**，三类信号采用截然不同的数学判据：

1. **L1 `gungraun`（确定性指令计数）**：
   - 噪声底噪 `< 0.1%`，直接与 PR Base 提交的指令数 `Ir_base` 做相对变化 $\delta = (Ir_{\text{head}} - Ir_{\text{base}}) / Ir_{\text{base}}$：
     - `δ ≤ +3.0%`：绿灯放行；
     - `+3.0% < δ ≤ +8.0%`：绿灯通过并在 PR 粘性评论高亮标黄函数级 Diff；
     - `δ > +8.0%`：红灯阻断合并（除非架构师审核贴 `perf-budget-approved` 标签）。
   - **重要工程防呆**：上述 PR 工作树对比（`git worktree add`）共享主仓 `target/`，且 `trap` 确保进程退出立刻删除临时工作树，严格遵守 [`docs/architecture/build-artifacts.md`](../../../docs/architecture/build-artifacts.md) 不遗留构建目录的约定。
2. **L2 `dhat`（确定性堆分配数）**：
   - 噪声底噪严格 `= 0`，对标量热路径采用布尔零容忍：`delta_blocks > 0` 即刻失败并打印分配调用栈。
3. **L3 Nightly E2E（共享虚拟机墙钟吞吐 & 延迟）**：
   - 取最近 **7 个有效 Nightly 样本的中位数（Median）** 作为滚动基线 $B_7$（中位数天然免疫单日异常毛刺，优于均值）；
   - 触发告警必须满足 **双条件连续防抖**：**连续 2 个 Nightly** 均出现 `throughput < 0.85 × B_7`（下降 `>15%`）或 `p99 > 1.20 × B_7`（上升 `>20%`），且排除当天 Runner 宿主 CPU 窃取时间（`/proc/stat` `steal_time > 5%` 自动标记为无效噪声窗口跳过告警）。

---

## 6. 火焰图、分配剖面与锁争用日常诊断工具链 SOP

日常性能排障不需要重跑 24 小时压测。以下 5 套标准化 SOP 覆盖从开发机到 RK3588 现场实机的全部性能瓶颈类型，并确保**零性能监控代码渗入生产二进制**。

### 6.1 统一诊断构建 Profile（`[profile.profiling]`）

在根 [`Cargo.toml`](../../../Cargo.toml) 新增专用 `[profile.profiling]`（彻底替换并删除现网侵入式的 `[profile.measurement]`）：

```toml
# Dedicated profiling profile: identical O3+LTO codegen to `release`, but retains
# line-level DWARF symbols and frame pointers for perf / flamegraph / dhat / jeprof.
# Never shipped in DEB/RPM/Docker artifacts.
[profile.profiling]
inherits = "release"
debug = "line-tables-only"
strip = "none"
```

> **AArch64（RK3588）调用栈展开提示**：在 ARM64 上使用 Linux `perf` 时，建议配合 `RUSTFLAGS="-C force-frame-pointers=yes"` 编译 `--profile profiling`，使 `perf record -g --call-graph fp` 以 `<1%` 低开销产出无断链的完整火焰图。

---

### 6.2 CPU 热点诊断 SOP：`cargo-flamegraph` / Linux `perf` / `pprof-rs`

1. **场景 A：开发机 / Linux 工控机对运行中 `ng-gateway-bin` 抓 30 秒 CPU 火焰图**
   ```bash
   # Step 1: Build with profiling symbols (identical optimization to release)
   RUSTFLAGS="-C force-frame-pointers=yes" \
     cargo build --profile profiling -p ng-gateway-bin --features preset-standard

   # Step 2 (Option 1 - quick local): cargo-flamegraph 0.6.15 (auto-uses perf on Linux / DTrace on macOS)
   cargo flamegraph --profile profiling --bin ng-gateway-bin -o target/flamegraph-cpu.svg -- \
     --config /tmp/bench/gateway.toml

   # Step 2 (Option 2 - attach to live RK3588 PID without restarting gateway)
   sudo perf record -F 999 -g --call-graph dwarf,16384 -p "$(pidof ng-gateway)" -o /tmp/ng.perf.data -- sleep 30
   # Export portable script on edge box and render SVG on dev laptop (requires inferno-collapse-perf + inferno-flamegraph)
   sudo perf script -i /tmp/ng.perf.data | inferno-collapse-perf | inferno-flamegraph > ng-rk3588-cpu.svg
   rm -f /tmp/ng.perf.data
   ```
2. **场景 B：在 `criterion 0.8.2` 微基准内嵌 `pprof-rs 0.15.0` 自动出 SVG**
   - 仅在 `benches/ng-gateway-microbench` 启用 `pprof = { version = "0.15.0", features = ["flamegraph", "criterion"] }`，在 `Criterion::default().with_profiler(PProfProfiler::new(999, Output::Flamegraph(None)))` 下运行：
   ```bash
   cargo bench -p ng-gateway-microbench --bench l2_concurrent_wallclock -- --profile-time=10
   # Flamegraphs emitted under target/criterion/<bench_name>/profile/flamegraph.svg
   ```

---

### 6.3 堆分配热点定位 SOP：`dhat-rs 0.3.3`

当 L2 `zero_alloc_hot_paths` 告警失败，或发现某协议驱动/北向插件吞吐异常偏低且伴随高频短命小对象分配时：

1. 使用独立诊断 binary 或 `dhat` feature 运行目标工作负载 10 秒，退出时自动写出 `dhat-heap.json`；
2. 打开官方浏览器离线查看器 `dh_view.html` 加载 `dhat-heap.json`，按三项关键视图排序：
   - **`Total bytes` / `Total blocks`**：定位高频热循环中产生百万次临时分配的罪魁（如隐式 `format!`、`Vec` 未复用、`String::clone`）；
   - **`At t-gmax`（全局堆峰值时刻）**：定位峰值内存尖刺来源（如一次性全表导入或未分批的编码缓冲）；
   - **`At t-end`（退出残留堆）**：定位进程生命周期内永不释放的泄漏点或无限增长的 `HashMap`；
3. 修复后将对应回归路径固化为 `tests/zero_alloc_hot_paths.rs` 中的 `dhat::assert_eq!(delta_blocks, 0)` 永久护栏。

---

### 6.4 异步任务阻塞与锁争用诊断 SOP：`tokio-console`（严禁生产开启！）+ `perf lock`

> [!WARNING]
> **生产铁律**：实测表明开启 `tokio/tracing` + `console-subscriber` 会对高吞吐异步网关造成 **5%–15% 吞吐与延迟损耗**，且 gRPC `:6669` 端口暴露完整内部任务拓扑与调用栈，属于重大性能与安全风险。因此 **`tokio-console` 严格限定为按需编译的独立 Feature，生产发布包与 CI `release` Profile 绝对禁止开启**（文档 07 §5.2 已同步从根 `Cargo.toml` 移除 `tokio/tracing` 默认特性）。

#### 按需隔离的 `tokio-console` 接入代码（`crates/ng-gateway-bin/Cargo.toml` & `src/telemetry.rs`）

```toml
# crates/ng-gateway-bin/Cargo.toml
[features]
default = ["preset-standard"]
# Strictly opt-in diagnostic feature for local/lab async task & lock debugging.
# NEVER enabled in release packaging scripts, Dockerfiles, or CI release workflows.
tokio-console = ["dep:console-subscriber", "tokio/tracing"]

[dependencies]
console-subscriber = { version = "0.4", optional = true }
```

```rust
//! Telemetry initialization isolating `tokio-console` strictly behind a compile-time feature.

#![forbid(unsafe_code)]

use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Initialize tracing layers.
///
/// When compiled with `--features tokio-console` and `RUSTFLAGS="--cfg tokio_unstable"`,
/// binds the console gRPC server strictly to loopback (`127.0.0.1:6669`) and never `0.0.0.0`.
pub fn init_tracing(default_filter: &str) {
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));

    #[cfg(feature = "tokio-console")]
    {
        let console_layer = console_subscriber::ConsoleLayer::builder()
            .server_addr(([127, 0, 0, 1], 6669))
            .with_default_env()
            .spawn();
        tracing_subscriber::registry()
            .with(console_layer)
            .with(env_filter)
            .with(fmt::layer())
            .init();
        tracing::warn!("tokio-console diagnostic layer enabled on 127.0.0.1:6669 (DO NOT USE IN PRODUCTION)");
    }

    #[cfg(not(feature = "tokio-console"))]
    {
        tracing_subscriber::registry()
            .with(env_filter)
            .with(fmt::layer())
            .init();
    }
}
```

#### 本地/实验室排查命令（定位 Tokio Worker 饥饿、任务泄漏与长 `.await` 持锁）

```bash
# 1. Build diagnostic binary ONLY in local dev / lab environment
RUSTFLAGS="--cfg tokio_unstable" \
  cargo build --profile profiling -p ng-gateway-bin --features preset-standard,tokio-console

# 2. Launch gateway & inspect live task poll durations / busy ratios / resource locks
./target/profiling/ng-gateway-bin --config /tmp/lab/gateway.toml &
tokio-console http://127.0.0.1:6669
# Focus on:
# - Tasks with `busy > 1ms` per poll -> synchronous blocking work inside async fn (move to spawn_blocking or optimize)
# - Tasks with monotonically growing count -> orphan JoinHandle / uncancelled select branch
# - Async Resources with high wait time -> mutex/semaphore contention hotspots

# 3. For OS-level parking_lot / futex lock contention under high core counts (zero recompilation!)
sudo perf lock record -p "$(pidof ng-gateway)" -- sleep 20
sudo perf lock contention -ab -E 20
```

---

### 6.5 现场内存泄漏排查 4 步法（`tikv-jemallocator` `prof:true` + `jemalloc_pprof 0.6`）

当 L4 72h Soak 或客户现场发现 RSS 持续攀升（斜率 `> 0.5 MB/24h`）时，严格按以下 **4 步法**精准区分“真实代码内存泄漏”与“分配器碎片”：

1. **第 1 步：区分“真泄漏”还是“分配器碎片”（零重启在线判定）**
   - 拉取标准 `/metrics` 中的 `jemalloc_allocated_bytes`（业务存活对象字节）与 `jemalloc_resident_bytes`（物理 RSS 占用）：
     - **若 `allocated` 保持平坦但 `resident` 持续上升**（`resident / allocated > 1.5`）→ **不是代码泄漏，而是 jemalloc Arena 碎片/衰减过慢**！按文档 07 §5.3 检查 `MALLOC_CONF` 是否已生效 `background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:2/4`；
     - **若 `allocated` 与 `resident` 同步单调线性攀升** → **确认为代码级内存泄漏**，进入第 2 步。
2. **第 2 步：启用 `jemalloc` 采样剖析（`profiling` 诊断构建 + `MALLOC_CONF`）**
   - 在诊断构建中开启 `tikv-jemallocator = { version = "0.7.0", features = ["profiling", "unprefixed_malloc_on_supported_platforms"] }`（可选配合 `jemalloc_pprof = "0.6"` 暴露受仅限 `SYSTEM_ADMIN` 保护的 `/api/v1/debug/pprof/heap`，或直接无接口侵入地用环境变量落盘）：
   ```bash
   # Sampling interval 2^19 = 512 KiB (negligible ~1% CPU overhead), dump every 2^28 = 256 MiB allocated
   export MALLOC_CONF="prof:true,prof_active:true,lg_prof_sample:19,prof_prefix:/tmp/ng_jeprof,lg_prof_interval:28"
   ./target/profiling/ng-gateway-bin --config /etc/ng-gateway/gateway.toml
   ```
3. **第 3 步：双时刻差分（`t0` 稳态基线 vs `t1` 增长后快照）**
   - 取预热 10 分钟后的基线快照 `ng_jeprof.<pid>.0001.heap`（`t0`）与运行 1–4 小时后的 `ng_jeprof.<pid>.0020.heap`（`t1`），使用 `--base` 做纯增量差分，自动过滤掉常驻 10 万点 SoA 表与正常初始化内存，**仅保留净泄漏调用栈**：
   ```bash
   # Render differential allocation flamegraph SVG highlighting ONLY leaked allocations between t0 and t1
   jeprof --show_bytes --svg --base=/tmp/ng_jeprof.1234.0001.heap \
     ./target/profiling/ng-gateway-bin /tmp/ng_jeprof.1234.0020.heap \
     > /tmp/ng-leak-diff.svg

   # Or print top 20 leaking call stacks directly in terminal
   jeprof --show_bytes --text --base=/tmp/ng_jeprof.1234.0001.heap \
     ./target/profiling/ng-gateway-bin /tmp/ng_jeprof.1234.0020.heap | head -n 30
   ```
4. **第 4 步：根因修复 + 永久回归护栏固化**
   - 根据差分火焰图顶部栈帧修复对象滞留（常见如无界 `DashMap` 未随设备删除清理、未释放的取消令牌子树、残留 `Arc` 环引用）；
   - 将复现该泄漏路径的最小用例补充进 `ng-gateway-microbench` 的 `dhat` 集成测试（校验 `t-end` 存活块数为 0），确保永不复发。

---

## 7. 与文档 03（测试与 CI）和文档 07（极致性能）的精确衔接说明

为保证全套 17 份设计文档**零重叠、零矛盾、单一事实来源（SSOT）**，本节明确三份性能与验证核心文档的精确职责分工与衔接接口：

| 衔接维度 | [文档 03（测试、极简 `xtask` 与三层 CI）](03-testing-verification-and-ci-redesign.md) | [文档 07（极致性能与 SoA Seqlock）](07-extreme-performance-and-soa-seqlock-design.md) | **本文档 15（性能保障体系与压测重构）** |
|---|---|---|---|
| **核心权责定位** | 负责删 97% `xtask`、静态质量门禁（`clippy`/`deny`/`machete`）、功能单测/集成/对端互操作测试、Playwright E2E 与 Release 打包 | 负责核心数据面实现本身：0-`unsafe` `ChannelSoaStore`、`DeadbandPolicy`、`ShardedForwarder`、`ColumnarBatch`、`FastSemanticJsonWriter`、`StripedAppInbox`、`opt-level=3`/PGO/BOLT/`jemalloc` | 负责**性能验证、防退化治理与额定认证全链路工程**：四层性能金字塔、`gungraun`/`dhat`/`criterion` 基准套件、重写黑盒 `ng-gateway-bench`（S1–S8）、`ci-bench.yml`、排障 SOP 与 L4 实机 72h 认证 |
| **CI 工作流衔接** | `ci-nightly.yml` 在 Stage 1–4 复用文档 03 提取的 `tools/test-peers/compose.interop.yml`、预构 GHCR 镜像及 `sccache`/`mold` 缓存（按阶段分批激活） | 提供 `scripts/build-release-pgo-bolt.sh` 所需的 PGO 训练负载入口（直接调用本文档 `ng-gateway-bench run --scenarios s1,s2,s3`） | 在 **`Stage 5 (S5.5)`** 正式上线独立性能流水线 **`.github/workflows/ci-bench.yml`**（移除任何临时占位 Job），实现 PR L1+L2-Alloc 确定性门禁 + Nightly L3 7 日防抖趋势，并与 `Stage 6 (S6.1)` 全量 Nightly 联验对齐 |
| **压测场景编号权威收敛** | 仅声明非阻断趋势原则，不展开场景细节 | §6.3 提出了聚焦核心数据面的初版 6 场景（原 S1–S6） | **本文件 §3.3 S1–S8 为全项目唯一权威场景目录**：完整吸收并对齐文档 07 原 S1–S6（合并稀疏/稠密至 S1、4/16 路扇出至 S2、死区对照至 S3、三轨驱动至 S4、慢端隔离至 S5），并**补齐 S6（100k 点热更新 `migrate_for_topology`）、S7（控制并发隔离）、S8（文档 12 Wire Tap 关态 `<1 ns` 验证）** |
| **文档与 Profile 清理衔接** | **`Stage 1 (S1.1)`** 物理删除 31.7k `xtask/src/verify/gateway/` 与 132.2 MB `verification/`（含 124.6 MB `results/`）；**`Stage 1 (S1.2)`** 清零 53+ 文件 `#[cfg(ng_measurement)]` | **`Stage 0 (S0.1)`** 锁定 `[profile.release]` 为 `O3 + unwind`（含 LTO），后续阶段删除 `WorkerAllocator` 与 `tokio/tracing` | 在 **`Stage 1 (S1.1–S1.2)`** 同步清理 [`Cargo.toml#L595`](../../../Cargo.toml#L595) `[profile.measurement]` 替换为 `[profile.profiling]`；随文档 16 `S1.1` 清退过时 [`docs/architecture/build-artifacts.md`](../../../docs/architecture/build-artifacts.md#L7) 与 [`docs/release/qualification.md`](../../../docs/release/qualification.md#L27-L52)（废除 `measurement` profile 与历史冻结提交 AB/BA 配对条款，保留根 `target/` 规则至新版 `AGENTS.md` §4，并将 L4 实验室额定认证规程沉淀至 `docs/development/releasing.md`） |
| **硬件预设命名一致** | 与文档 14 保持一致 | 曾以 Tier 1 / Tier 2 / Tier 3 描述硬件规格 | 统一映射至文档 10/14 权威配置枚举：**`constrained`（Tier 1 · 512MB）**、**`standard`（Tier 2 · RK3588J-RT 4GB）**、**`high`（Tier 3 · 8GB+）** |

---

## 8. Stage 0 → Stage 6 分阶段落地清单与验收标准

本体系的建设严格同步于 [文档 00](00-master-redesign-plan.md) 的 **`Stage 0` → `Stage 6`（31 个原子 Green-PR 会话）**零返工节奏，确保**绝不在前置功能尚未落地时提前引入红灯门禁**，且每个原子会话交付均可独立编译与验收：

| 施工阶段 / 会话 | 对应里程碑 | 本性能保障体系精确交付清单 | 关联路径 / 变更对象 | 刚性验收标准（Exit Gate） |
|---|---|---|---|---|
| **`Stage 0 (S0.1)`**<br/>*(Day 1：Profile 基线立宪)* | 随文档 03/16 规则立宪与过渡 CI 同步落地 | 1. 根 `Cargo.toml` 切 `resolver = "3"`，正式锁定 `[profile.release]` 为 **`opt-level = 3` + `panic = "unwind"`**；<br/>2. 随新版 `.agent/rules/ng-gateway.md` 彻底清除旧规则中冲突的 `panic = "abort"` 推荐，确保后续性能基线与 `profiling` 栈回溯统一 | `Cargo.toml`<br/>`.agent/rules/ng-gateway.md` | `[profile.release]` 确认 `opt-level = 3` 与 `panic = "unwind"`；基础 `ci-pr.yml` ≤10 分钟全绿 |
| **`Stage 1 (S1.1–S1.2)`**<br/>*(2–3 天：清污立基与 L1 骨架)* | 随文档 02/03/16 删 97% `xtask`、旧文档与 53 文件测量宏并行推进 | 1. **`S1.1`**：彻底删除 `ng-gateway-xtask/src/verify/gateway/`（31.7k LOC）、`verification/performance/`（含 124.6 MB `results/`）、旧空壳 `gateway_bench.rs` 及过时 `build-artifacts.md` / `qualification.md`；搭建 **`benches/ng-gateway-microbench` 骨架**（接入 `gungraun 0.20.2` + `dhat 0.3.3` + `criterion 0.8.2`），先为首批已存在的协议解码与基础类型建立基线；<br/>2. **`S1.2`**：彻底删除全仓 53+ 文件 `#[cfg(ng_measurement)]`（含 `"p1-0-"` / `"RTU_0_0"` / 26 MB `NGOUT003`）、旧 `.cargo/config.toml` 配置与 `[profile.measurement]`；在根 `Cargo.toml` 新增 `[profile.profiling]` 并清理 `ng-gateway-bench/Cargo.toml` 遗留单驱动互斥依赖与个人 MacBook 默认参数 | `Cargo.toml`<br/>`benches/ng-gateway-microbench/`<br/>`ng-gateway-bench/Cargo.toml` | 1. 全仓 `rg "ng_measurement\|NGOUT003\|RTU_0_0\|p1-0-"` = **0**；<br/>2. `cargo bench -p ng-gateway-microbench --no-run` 在 `ubuntu-24.04` 编过；<br/>3. `cargo build --profile profiling -p ng-gateway-bin` 正常产出带行号符号二进制 |
| **`Stage 4 (S4.1–S4.2)`**<br/>*(核心数据面微基准与零分配验证)* | 随文档 07 落地 0-`unsafe` SoA+Seqlock 与分片投递环并行推进 | 1. **`S4.1`**：随 0-`unsafe` ARM64 Sound `SoA + Per-Slot Seqlock`、`migrate_for_topology` 与死区过滤落地，将 SoA 核心热路径接入 L1 `gungraun` 微基准并跑通 **`cargo miri test` + `loom`** 并发模型检查；<br/>2. **`S4.2`**：随分片 `Forwarder`、`StripedAppInbox`（修复丢唤醒）与无锁 `LatestDelivery` 落地，完成 100k pts/s 内存压测无丢唤醒与热路径 **0 堆分配**验证；<br/>3. *（配合 **`S4.4`** 在组合根 `ng-gateway-bin` 按需隔离 `tokio-console` Feature，验证默认 `release` 不含 `console-subscriber` 与 `tokio/tracing`）* | `benches/ng-gateway-microbench/benches/*`<br/>`crates/ng-gateway-core/`<br/>`crates/ng-gateway-bin/Cargo.toml` | 1. `cargo miri test` + `loom` 0 UB / 0 撕裂读；<br/>2. 100k pts/s 内存压测无丢唤醒、热路径 0 堆分配；<br/>3. `cargo tree -p ng-gateway-bin` 默认 `release` 严格不含 `console-subscriber` |
| **`Stage 5 (S5.5)`**<br/>*(Track C 并行：L1–L3 压测体系与 `ci-bench.yml` 全量交付)* | 达成 M3 Gate 后，与 `S5.1–S5.4` 并行一次性落地完整性能自动化体系 | 1. 补齐全部 **L1 `gungraun 0.20.2` 7 大热函数（M1–M7，含 `jaq-core 3.1.2` / `prometheus-client 0.26.0` / `SoA` / `RawRingRegion`）** 与 **L2 `criterion 0.8.2` + `dhat 0.3.3` 零分配硬断言**（`SoA` + 死区 + `DirtyQueue` + 15 字段 JSON + `RawRingRegion` 全员 `delta_blocks == 0`）；<br/>2. 全量重写零侵入黑盒 **`ng-gateway-bench`**（`harness`/`observer`/`report` + **S1–S8 全部场景**：S1 10k 基线、S2 4/16 路北向扇出、S3 死区降噪对照、S4 静态 vs gRPC-UDS vs `memfd` SHM 三轨对决 + `SIGKILL` 自愈、S5 500ms 慢端隔离、S6 100k 点热更新回归、S7 控制并发、S8 Wire Tap 关态 `<1 ns`）；<br/>3. 上线 **`.github/workflows/ci-bench.yml`**（PR L1 `+3%`/`+8%` + L2 `dhat` 零分配硬阻断 + Nightly L3 7 日中位数防抖与 `gh-pages` 趋势图）；<br/>4. 对接文档 07 `scripts/build-release-pgo-bolt.sh`（PGO/BOLT/`jemalloc`）并完成基于 `profiling` + `cargo flamegraph` + `jeprof` 4 步法的实机排障演练 | `.github/workflows/ci-bench.yml`<br/>`scripts/ci/evaluate_gungraun_gate.py`<br/>`benches/ng-gateway-microbench/{benches,tests}/*`<br/>`ng-gateway-bench/src/{harness,observer,report,scenarios}/*`<br/>`scripts/build-release-pgo-bolt.sh` | 1. L1 `gungraun` 在 PR CI 实测 **≤ 3 分钟**，连续 3 次重跑 `Ir` 波动 **`< 0.1%`** 且 M1–M7 全部达标第 4.1 节指令预算；L2 `dhat` 严格 `0 allocs/pt`；<br/>2. L3 Nightly 总耗时 **≤ 15 分钟**，S1–S8 全绿（S5 慢端健康吞吐衰减 `< 2%`、S6 100k 点热更新 0 闪烁/0 伪风暴、S8 Wire Tap 关态 `<1 ns`）并成功写入 `gh-pages` 趋势页 |
| **`Stage 6 (S6.1)`**<br/>*(M4 终验：L4 实机 24h/72h Soak 与硬件额定认证)* | 随文档 03/14/16 完成终验发版与 `v1.0.0` GA 签收 | 1. 在独立硬件实验室完成三档实体硬件（**512MB ARM64 `constrained` RSS ≤ 90 MB**、**ROC-RK3588J-RT `standard`**、8GB+ `high`）的 **$L_{\max}$ 寻优 + 24h/72h $0.70 \times L_{\max}$ Soak + FI-1..FI-5 故障注入认证**，签发 GA 额定容量证书；<br/>2. 按需启用自托管 `bencher`（`--bencher-json` BMF 零改代码）汇总多机 `testbed` 实验室曲线 | 实验室额定容量证书与摘要报告 | **L4 实机 72h 额定认证全通**：512MB 低配 RSS `≤ 90 MB`；RK3588J-RT 持续 ≥ 140k pts/s 72h 零丢包、RSS 漂移 `≤ 0.5 MB/24h`、eMMC 日写 `≤ 50 MB`、SQLite WAL `≤ 16 MiB`、FI-1..FI-5 100% 恢复；构建严守唯一 `target/` 与 `-j 2` 约束，无 `roadmap/evidence` 残留 |

> [!NOTE]
> **构建产物与证据留存合规底线（严格遵循 [`AGENTS.md`](../../../AGENTS.md) 与 [`docs/architecture/build-artifacts.md`](../../../docs/architecture/build-artifacts.md)）**：
> 1. 所有本地 `cargo bench`、`dhat` 与 `ng-gateway-bench` 编译一律复用仓库根目录唯一的 `target/`（开发机并发不超过 `-j 2`），禁止设置进程结束后残留在磁盘的持久 `CARGO_TARGET_DIR`；
> 2. 实验室 72h Soak 产生的临时数据目录与 `perf.data` 采样文件在汇总后立即回收，仅保留结构化结果摘要（当前一份 + 可选上一份，含命令、退出码、Git 提交、工具链、制品 SHA-256 与硬件温度/频点基线），绝不将编译目录或原始大体积日志拷贝进仓内历史目录。
