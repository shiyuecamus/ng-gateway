# P03 — 应用生命周期、任务监督与整机资源治理

状态：实施中。依据 2026-12-02 产品裁决，本阶段修复 P01 审计反例，交付 P02 中现有业务依赖的持久化子集，验收 T10—T16、T34、T55。完整 P02 独立签收。

`target/` 与 `roadmap/` 里的历史链接不是通过条件。复现时重跑正式入口。构建目录和证据留存遵守 [构建目录与证据](../../../ng-gateway-xtask/verification/build-artifacts.md)。

## 1. 入口与 owner

[Application](../../../ng-gateway-app/src/application/mod.rs) 持有根监督器，八组 Web 依赖由 [bundles](../../../ng-gateway-app/src/bundles.rs) 显式装配。纯任务角色、业务实例键、停机事实归 models，实际运行时的 handle、lease 和 join 集合归其执行 owner。SQLite 安装和 schema 校验归 [repository](../../../ng-gateway-repository/src/persistence/installation/mod.rs)，连接耐久配置归 storage。原生镜像与执行器分别由 [resident registry](../../../ng-gateway-native/src/plugin_identity/resident.rs) 和 [SDK runtime](../../../ng-gateway-sdk/src/ffi/runtime.rs) 持有。

本阶段按当前已安装的管理、身份、控制、配置、采集、北向 latest 和既有配额告警验收。后者只验证实际启动和退役。新告警评估、告警覆盖、可靠事件 outbox 和告警中心不在本次交付范围。

## 2. 启动与失败回滚

- [ ] P03.1 同步解析 CLI、绝对路径、deployment/runtime profile/secret 来源；校验通过后创建宿主 runtime。必要依赖字段确定，避免“尚未初始化”的 Option。
- [ ] P03.2 顺序固定：日志/metrics/实例锁→DB 格式与每连接耐久验证→Repository/服务→恢复控制/已持久化配置与 applied 状态→native images/runtime 配额→运行 owner→同代际配置/采集→管理入口/readiness。
- [ ] P03.3 每阶段保存已取得的资源 owner 和逆序 cleanup。失败必须显式 await 停止/join/关闭，不依赖 Drop 异步回滚；第二次启动测试证明无 orphan listener/连接/任务。
- [ ] P03.4 管理服务就绪、采集部分离线、控制可用与持久化可用分别表达。设备离线不阻止管理可用；DB/身份/关键 owner 异常不发布对应业务 readiness。
- [ ] P03.5 控制恢复先于任何新执行；配置激活恢复先于相应写入准入。未决物理占用保持，不进行通用任务自动重发。

## 3. TaskRegistry 与监督

- [ ] P03.6 注册 TaskInstanceKey{role,owner,generation}、阶段、常驻/一次性、fault scope、允许 cancel 的阶段；拒绝重复/超预算实例，root Registry 监督组件 owner，子任务由组件集合 join。
- [ ] P03.7 持续驱动 join/completion 并回收索引；正常返回的常驻任务在未请求退出时也是异常。error/panic/cancelled/timeout/unconfirmed 都进入最终 report；不能只 log 或计数。
- [ ] P03.8 全局关键 owner 故障关闭业务准入并有序停机；单通道网络故障由 supervisor 恢复并降级质量；容量故障进入显式降级，不能靠 restart 循环释放容量。
- [ ] P03.9 确定退出原因及范围，遵守失败影响最小正确业务域而非吞掉故障。结构化日志含实例 ID，Prometheus 仅有限 role/reason 标签，不用 point/operation UUID。
- [ ] P03.10 owner pulse 用实际循环可响应检查，与 watchdog 报文发送分开。长 CPU 批次按 work/time quantum 让出机会；log sampling 不替代业务审计。

## 4. 插件 runtime 与资源

- [ ] P03.11 从整机账本授予 runtime 配额后才能 init image。metadata/build identity 探测无 runtime；重复加载同 resident image 不重复建 runtime；过 quota 明确拒绝，需重启释放时说明。
- [ ] P03.12 每 image 保留自己的 TokioContext/runtime-aware 桥接；显式 worker/blocking 上限。禁止运行中 unload，旧 image/旧 runtime 的配额在真实结束前不释放。
- [ ] P03.13 身份覆盖 source/SDK/models/contracts/宏/锁/toolchain/target/features/ABI profile；加载时先校验再构造。跨镜像对象、future、callback、error cause、buffer 的 allocator/析构归属明确，不能仅凭版本一致声称安全。
- [ ] P03.14 CPU/spawn_blocking/native/DB 工作许可随实际 owner，caller timeout 不释放；每执行入口有 count/bytes/work 预算，blocking pool 内部队列不能成为无界逃生通道。
- [ ] P03.15 按 [整机 profile](../04-verification-and-capacity.md) 校验全部子预算/执行重叠；统计 Actix runtime/SQLite/native/broker/stack/cache/RSS，而非只统计宿主 Tokio worker。

## 5. 停机协议

首次 stop 创建一个绝对 deadline，重复 stop 与不同 waiter 共享同一进度和结果。顺序：关闭新控制、配置和任务准入 → 收敛已接纳的 control/config/native → 停止采集并确认最终发布水位 → 收敛转发和已启动的 ACK → 排空 writer → 关闭 DB → flush 并 join 日志。

- [ ] P03.16 离线目的端不阻塞停机。已启动的 latest attempt 记录实际 ACK 或未知结果，进程内水位仅代表该 run 的遥测进度。可靠事件 claim 和 pending 恢复随相关业务另行签收。
- [ ] P03.17 不对物理调用/已启动 blocking 工作通用 abort/retry，不先卸载 image 或关闭仍被 owner 使用的 DB。deadline 到达输出 Failed/Unconfirmed，走非零进程终止路径；不能宣称已经 quiescent。
- [ ] P03.18 本次 run 的最后可证明业务终点、未确认工作与未完成阶段可查询；无法提交终点时保留不干净标记，同库重启恢复。systemd 90s 是最终进程边界，不能用延长 deadline 保持“优雅成功”。

release panic=abort 无 Drop/有序 report 保证。unwind 单测用于可捕获任务故障；release panic/SIGKILL 在独立宿主进程验证不干净退出与重启恢复，不能把二者混为一种能力。

## 6. 验收

- [ ] 每启动阶段失败、实例锁争用、readiness 顺序、失败后重新启动；无残留 task/FD/listener。
- [ ] 常驻 Ok、一次性 Ok、error、可捕获 panic、提前 cancel、timeout、任务完成集合不增长、旧 generation 退出不损伤新 owner。
- [ ] 执行中控制/SQL/native/CPU 的 waiter cancel、重复 stop、deadline 不续期、未确认与非零结果、DB 最后关闭。
- [ ] 身份不符、重复 init、runtime 配额满、旧 callback、跨镜像对象释放、运行期不 unload；真实 host+cdylib smoke。
- [ ] 资源计费在 queued/in-flight/retained/pool 正确，全 P01 门禁/公共测试通过。

删除单纯 fire-and-forget、Drop 即停机的假设、默认核心数叠加 runtime、日志替代退出结果等旧实现。交付 P04：可监督/可回滚的 configuration/native owner 与准备资源 lease。

## 7. 本轮工作与验收清单

主仓起点为 `51944fdf1240f6549b9e3b91f0a505e138d261b4`，UI 为 `b98b56e0a58504f47deb40e1f13230e63899612e`。下表的复选框表示当前候选已取得相应终态。启动命令、历史收据或子集通过均不足以勾选。

| 工作包 | 完成条件 |
| --- | --- |
| [ ] 采集最终发布 | P01 审计 1、2。默认 Release 证明排队到期和取消后两个设备均无新值，按时发布可晚回执；失败、放弃及准入拒绝原子更新 freshness，旧 attempt 不覆盖新值。独立原生驱动与真实宿主读回。 |
| [ ] 持久化前置 | 仅初始化空目标，正常打开只验证既有库，跨进程安装锁覆盖指向同库的配置。format 与宿主构建解耦；每物理连接验证 DELETE/EXTRA/FK。有界专写连接、分类调度、已接纳完成预留、原 ID 查询未知提交；真实故障与同库恢复。仅交付新装和同格式升级。 |
| [ ] 管理契约 | 审计 3、5、6、7、8。点位全读写及 device/channel/action/订阅同类入口迁移到明确契约，统一 DataType。通道创建省略 status 或传 0 均启用，必须同时具备创建和启用权限；显式 1 按禁用落库。权限拒绝先于落库、原生激活和现场 I/O。按真实授权、SQLite、重启和独立对端签收。订阅缺失、冲突、过载、不可用按来源返回 HTTP 错误。身份与票据使用 snake_case 及宽整数十进制字符串，JWT 保留 NumericDate。分页总数和行共享短事务；设备树按通道有界取 ID/name，UI 保持全选和未加载选中项。核对 HTTP、DB、重启、生成 TS 与浏览器。 |
| [ ] 启动与运行 | 逐项实测 P03.1—P03.15。退役闲置 cache provider 和配置；使用 OS 锁、绝对路径、实际 HTTP worker ready、分能力准入、持续回收任务、真实 owner pulse。运维 UI 展示原因、预算及代际。WS driver_name 使用驱动真实名称。 |
| [ ] 资源与停机 | 逐项实测 P03.16—P03.18。宿主 Tokio 4 worker/8 blocking，HTTP 2 worker/每 worker 2 blocking，CPU 池 2，每镜像 1 worker/2 blocking，最多 16 个已初始化 runtime。使用 512 MiB profile，另测 64 MiB 小配置。计入 queued、in-flight、retained、pool 和旧代际。应用默认启停各 60 秒，systemd 90 秒外限、30 秒 watchdog；分别测试 unwind、Release abort、SIGKILL、阻塞超时及重启诊断。 |
| [ ] RPC 与 ACK | 保留设备上行 RPC 的类型、wire 值及 Kafka/Pulsar 路由。平台响应可被宿主接收，目前无回送设备实现。独立测 broker offset/ACK、零次南向调用和零控制记录，随后 WritePoint 恰好一次物理写。用真实 session 换代验迟到 ACK，清理只有测试会推进的 repair_epoch。 |
| [ ] 观测迁移 | 保全 P00/P01 产品和原工具、补丁及样本。默认 Release 独立验业务，测量关闭时不求值参数。正式性能入口在同一业务源码上验证十类负载的新旧测量等价，迁移显式启用旧 feature 的仓外工程。删除 `phase01-observation` 的 Cargo 声明与转发、所有正反和组合条件（含 `cfg_attr`、`cfg!`）、构建脚本与 CI 的活动引用。任何负载未获等价证据，本项及 P03 保持未签收。 |
| [ ] P01 验收工具迁移 | 将持续使用的架构、契约、配置、Schema、性能和发布能力按职责迁移。切换 xtask、CI、发行和其他调用方，删除 `ng-gateway-xtask/policy/phase-01`。原七个正式入口的检查能力及冻结历史的复验均有实跑证据。 |
| [ ] P03 验收工具迁移 | 将生命周期故障场景、性能和公开消费验装接入稳定的工具与场景清单，迁完调用方后删除 `ng-gateway-xtask/policy/phase-03`。System、Performance 与双 Linux 消费均从迁移后的入口实际执行。 |
| [ ] 函数体测试分支退役 | 按[长期代码范式 §5.3](phase-01-engineering-foundation.md#rust-function-test-cfg)将第一方手写 Rust 的函数、方法、闭包及嵌套块内测试专用条件分支清零。覆盖 `#[cfg(test)]`、反向或组合 cfg、cfg_attr 及 `cfg!(test)` 的等价分叉。把测试驱动、故障注入和断言移入合适的测试边界，逐项证明原行为与故障仍被执行。模块级单测挂载和测试模块可以保留。 |
| [ ] Rust 使用点路径 | 将[首方 Rust 使用点规则](phase-01-engineering-foundation.md#rust-use-sites)落实到全仓调用方与正式架构入口。以具名正反例验证类型短名、调用至多一个限定者、标准错误别名、重名消歧和宏卫生，并在清理后的提交取得零违规结果。 |
| [ ] 性能 | 十负载沿用原窗口与失败对。可比 `fixed_dirty` 的宿主提交吞吐保留 ≥95%，独立 MQTT 确认按[0.3.0 放行口径](#mqtt-confirmation-retention)逐档判断。保留三档已批基线例外和零规则 p99 1.10 优化目标。记录 latest 替换、分配、复制和 dirty/ready visits；从 native 解码前测到原子发布结束。 |
| [ ] 当前候选 | 修复审计 4 的精确历史 blob 转换。完成四项退役和使用点迁移后冻结主仓提交与 UI gitlink，从其干净检出跑 P01 七入口、P03 System/Performance、fmt、严格 Clippy、workspace Release 及 UI lint/typecheck/unit/浏览器。绑定源码、锁、工具链、配置、制品及各外层终态。 |
| [ ] 公开发行 | 新 SDK 0.3.0 与 ABI v2、十南四北及外部消费者实际验装。UI 先提交推送并回读，主仓再提交推送并回读 gitlink。公开写入前向用户核对两个 SHA、四包 checksum、OCI index 与子清单 digest。两种 Linux 从空 Cargo 缓存构建独立南、北向插件，验证安装、收发、同库控制重放一次及匹配快照回退。 |

<a id="mqtt-confirmation-retention"></a>

### 独立 MQTT 确认吞吐的 0.3.0 放行口径

2026-12-04 裁决。独立对端计数衡量测量窗内提交的变化值中，有多少能与原宿主发送回执和排空边界内的 broker ACK 逐值对应。用冻结 P00 与当前产品在相同输入、预热、窗口和热状态下交错实跑。分子和分母分别为候选和基线五轮确认点数/秒的中位数。每一个未直接确认的变化值仍须证明由同点的新值取代，后者有独立确认。

| 可比负载 | 宿主提交 | 独立 MQTT 确认 |
| --- | --- | --- |
| `fixed_dirty`，1,000 点，每批变化 100 点，SDK 0.3.0 | ≥95% | 目标 ≥95%。90%（含）至 95% 之间允许具名发布容差，且五个有效配对中至少三个配对各自保留 ≥90%。报告两侧实际速率、保留率、配对票数和容差判定。 |
| 其余可比 `fixed_dirty`，包括 10,000 点、每批变化 100 点 | ≥95% | ≥95%。 |

1,000 点档的正式基线五轮为 424.20–583.90 确认点/秒。10,000 点档为 773.50–790.00，候选中位数仅 465.90，五对均低于 95%。90% 是本次发布选择的退化预算。对其他版本或坐标、可靠事件及控制没有扩展授权。持久会话仍须证明可重放状态先于首帧上网，已接纳的 ACK 收敛、断线重放及同库恢复继续按原合同执行。[逐对测量与去一对敏感性](../../../target/phase-03/mqtt-threshold-decision-pg1ac1gz/analysis.json) · [原始正式失败](../../../target/phase-03/formal-dirty-host-mqtt-quantitative-replay-dshxY9Tt/terminal.json) · [发送顺序反例](../../../target/phase-03/mqtt-checkpoint-framed-socket-order-ONhFgXP7/probe.log)

P01/P03 正式入口测同一活动 0.3.0 产品时使用同一放行口径。历史产品、旧工具、已完成或已开跑批次保留原门槛与外层终态。[发行容差登记](../../../ng-gateway-xtask/verification/performance/mqtt-confirmation-tolerance.json)单独绑定到新的验收输入，原[测量合同](../../../ng-gateway-xtask/verification/performance/workloads.json)继续用于历史复验。最终候选重新实跑并独立重放。优先用 10,000/100 验证保留持久化顺序的修复。两档达到约定后转入最终同源门禁，容差档突破 95% 的继续优化归后续交付工作。

### 万点零规则的独立对照版本

原 P00 的万点零规则多次在请求取消后未及时回收 Modbus 通道，不完整样本不计入对照。P03 的 10,000 点零规则复用历史 100,000 点已注册的两文件取消作用域补丁；P01、其他尺度和 `fixed_dirty` 不变。回执绑定工具、方法、补丁、原始证据摘要和制品。历史批次只用历史验证器复验。

`p03-zero-rules-10000-cancellation-v1` 使用历史原版最快单窗 82,100 的 95%（77,995 点/秒）。该护栏不是客户容量 SLA；它把偶然峰值当成了稳定吞吐。历史 v1 批次 74,750 点/秒，仍保留原失败和正式外层终态。

后续新跑使用 `p03-zero-rules-10000-cancellation-v2`（回执 schema 5）。取两个在 v1 正式实测之前完成的原版对照批各自的吞吐中位数，取较高者保留有利工况的约束，不混池、不选单次峰值。P01 原版取消评估为 74,650 点/秒（5/5），P03 原版预检为 79,850 点/秒（4/5，一次未退出，不计入吞吐但保留失败）；乘同一个 95%，得到 **75,857.5 点/秒**。每批原始回执的摘要和参与计算的窗口在[方法登记](../../../ng-gateway-xtask/verification/performance/p03-zero-rule-cancellation.json)中逐项保留。新门槛仍会拒绝 74,750。仍要求新跑五对同热态交替窗口、相对修复基线 ≥95%、真实采集与进程正常退出，p99 原有优化目标独立报告。新旧批次不能换口径补算，独立回读重新计算门槛；公开 SDK 0.3.0 不重发。

<a id="p03-final-freeze"></a>

### 最终源码冻结前的退役顺序

1. 先固定旧主仓和 UI、工具链、锁文件、旧验收工具及补丁，保存原始成功和失败样本、制品摘要与重放所需输入。未提交且唯一的旧输入须有可读回的副本。按冻结身份验证旧入口可复验，历史结果保持其原始身份。
2. 对照十负载取得测量等价证据，迁移消费者、工具与测试并删除旧实现。在最终活动源码和发布输入中验证四项同时消失：旧观测功能选择为零、两个旧目录各自不存在且没有活动调用方、首方 Rust 函数体内测试分叉为零。文件系统和 Cargo feature 图核实目录及功能，Rust 语法树与实际宏/编译上下文核实代码位点。正反夹具证明检查能抓到回归，具名用例的实际执行证明覆盖得以保留。
3. 完成预验后按已授权的 UI 在先、主仓在后顺序冻结。最终全量工程门禁和 SDK 发行均绑定清理后的同一主仓 SHA 及其 UI gitlink。用该提交构建四个 crate 和两种 Linux 参考宿主，按原流程核对公开摘要，再在 `linux/amd64`、`linux/arm64` 从空 Cargo 缓存执行独立南、北向验装及回退。源码或 gitlink 再变更时，最终证据重新绑定并在新提交取齐。

本地整机入口为 `cargo xtask system verify --phase P03`。公开消费按[发行手册](../../../deploy/sdk-release-and-platform-validation.md)读取已核对的主仓和 UI SHA、四个 crate checksum、OCI index 及两个平台 digest。四组仓外消费者的实装收据与本地构建收据分别记录。

### 验收对应

下表使用 P03 System 正式入口实际加载的用例组名和 [P01 审计编号](../../audit/phase-01-production-closure-audit-2026-12-02.md)。每次完整签收关联外层退出码、用例数、源码与 UI 摘要、锁文件与工具链、feature、运行配置和制品摘要。

| 工作包 | 条款 | 用例和外层入口 |
| --- | --- | --- |
| 采集最终发布 | P01 审计 1、2，P03.5、P03.14、P03.16 | `publication` 六个具名场景，加真实驱动采集、取消和最后水位 |
| 持久化前置 | P03.1—P03.5、P03.14、P03.17、P03.18 | `installation-ownership`、`writer-recovery`，独立读连接验证真实 I/O、只读、SQLITE_FULL 和同库重启 |
| 管理契约 | P01 审计 3、5、6、7、8，P03.4、P03.5、P03.14 | `management`、P01 Contracts 和 Schema，默认 Release XLSX 链路与真实浏览器 |
| 启动与运行 | P03.1—P03.15 | `startup-rollback`、`http-startup`、`supervision`、`watchdog`、`native-installation` 和 `operator-diagnostics` |
| 资源与停机 | P03.6—P03.18 | `process-deadline`、`cpu-admission`、`session-retirement`、`forwarding-watermark`、`writer-recovery`，Linux systemd 及 512/64 MiB 整机用例 |
| RPC 与 ACK | P03.8、P03.12、P03.16—P03.18 | `session-retirement`、`forwarding-watermark`，Kafka 和 Pulsar 独立确认、同会话标识及一次物理 WritePoint |
| 观测迁移 | P03.9、P03.10、P03.14、P03.15 | 默认 Release 业务用例、P01/P03 性能入口和仓外 feature 消费点的迁移收据 |
| P01、P03 工具目录退役 | 最终源码冻结前 | 两个目录分别缺席，原七入口、新两入口、CI 和公开消费工具均从稳定路径工作，固定的旧产品可复验 |
| 函数体测试分支退役 | 最终源码冻结前 | 扫描首方函数体与宏调用，关联迁移前后的具名测试、真实边界和失败用例，零残留 |
| Rust 使用点路径 | INV13、RS001、RS002、RS004 | 同一提交的架构检查、正反例及源位置诊断，无待迁移的违规调用方 |
| 性能 | P03.10、P03.14—P03.16 | 原十类负载登记、五个有效交错配对、100,000 点的键复用单独对照 |
| 当前候选 | P01 审计 4，P03.1—P03.18 | P01 七入口、P03 两入口及完整 Rust 和 UI 门禁 |
| 公开发行 | P03.11—P03.13、P03.18 | ABI v2、十南四北安装矩阵，冻结 SDK 四包和双 Linux 公共安装与回退 |

### 接任批次的局部结果

- 本机正式 Performance 执行十类负载并保留原始窗口，外层退出 1。1,000 点／每批变化 100 点的宿主提交保留 100.00%，独立 MQTT 确认保留 131.35%，五对均达标。10,000 点／100 的首个冻结基线在暖机后未再增加采集完成计数，随后无法取得保持值的物理响应；同对候选退出 0。固定变更大档仍需五对可比窗口。WebSocket 的 40 次实跑均退出 0，原校验把 UTC 起点与单调时长混用，误报两处不足 0.5 毫秒的重叠。独立物理观测的相邻窗口实际间隔约 7.9 秒。活跃验收改为记录并核对同一单调时钟的开始和退役终点，原红单、历史规则及三档基线例外保留。[正式 Performance 红单](../../../target/phase-03/p03-current-physical-timings-after-compilation-xz6haqge/terminal.json) · [冻结基线读回](../../../target/phase-03/p03-current-10000-100-baseline-original-physical-refusal-ajbewwz4/terminal.json) · [WebSocket 时钟证据](../../../target/phase-03/p03-websocket-original-clock-overlap-reproduction-oslmh9q0/terminal.json) · [单调时钟收据测试](../../../target/phase-03/phase03-ordered-monotonic-terminal-candidate-rqfey6ny/isolated-terminal.json)
- P01 全特性 Release 在工作簿重开和控制等待用例中报告 SQLite 安装锁仍被占用。使用原二进制及登记的校验器复现后，同一锁文件 inode 在父进程关闭描述符、另一线程启动 `xmllint` 时仍返回 `WouldBlock`。改为最后一个 Gateway 所有者退役时显式解锁。独立竞争进程在数据库和报告所有者存活时继续被拒绝，最后一个所有者退役后，即使原描述符的副本仍打开也能接管。相同回归在原实现退出 101、修订实现的两项锁用例退出 0，完整同源复验待取。[全特性 Release 红单](../../../target/phase-03/p01-shared-release-with-durable-mqtt-candidate-tfTbh4Ck/cargo/p01-shared-release/cargo-terminal.json) · [同 inode 的系统调用](../../../target/phase-03/p01-sqlite-darwin-lock-trace-with-registered-validator-9myj8swa/terminal.json) · [原实现与修订对照](../../../target/phase-03/sqlite-explicit-installation-unlock-candidate-68r420rp/locked-preimage-adu0CKPd/terminal.json)
- 保留原始 [工作簿 413](../../../target/phase-03/performance/harness-smoke-v2-03/stderr)、[100,000 点失败终态](../../../target/phase-03/performance/registered-100k-before-import-repair/pair-1/baseline-terminal.json)、[SQLite 红例](../../../target/phase-03/work/sqlite-full-io-writer-matrix-r2.log)和[北向 46/48](../../../target/phase-03/core-retirement-kxntle2n/results.json)。
- 本机默认 Release 安装同批宿主与 Modbus 制品，使用原 46,594 字节 XLSX 写入 1 台设备和 1,000 点。SQLite 重启前后逐行一致，独立 libmodbus 读到两轮完整寄存器范围。超限和截断分别返回 HTTP 413 和 400，两个宿主进程及外层运行均退出 0。[构建与运行身份](../../../target/phase-03/handover-workbook-host-gw9u838s/identity.json) · [外层终态](../../../target/phase-03/handover-workbook-host-gw9u838s/workbook-terminal.json) · [同库重启收据](../../../target/phase-03/handover-workbook-host-gw9u838s/observed/workbook-restart.json)
- 同批 Release 有两条具名北向回归通过，writer 5/5、应用配置 6/6、控制仓储 48/49。真实 I/O、双 SQLite 错误和只读/SQLITE_FULL 后的占用恢复已在该批执行。控制历史和三条工作簿路由的夹具随后迁移到单安装所有者与独立准备连接，当前源码须重新收据化。[批次终态](../../../target/phase-03/handover-three-paths-5_jaqf5_/results.json)
- 修正夹具和北向 writer 准入后，默认 Release 八组定向回归共 131 项通过。包括窗口内已开始 SQL 的 join、共享 writer 排队过期、旧会话 ACK、工作簿取消和释放、同库控制历史与物理占用。System 注册表已纳入这些具名回归。[源码、制品和各组外层终态](../../../target/phase-03/handover-retirement-and-writer-d04_g3rp/results.json)
- 64 MiB 小配置将工作簿解析预留设为 16 MiB，原 1,000 点工作簿通过 HTTP、SQLite、同库重启和独立 Modbus 读回。导入后读取到整机受管内存 23,369,722 字节、运行时分类 2,397,106 字节。并发峰值与驻留旧镜像仍由整机资源批次验收。[配置、外层终态和原始数据](../../../target/phase-03/handover-workbook-64mib-is_9kqs6/observed/workbook-restart.json)
- 64 MiB 和 512 MiB 整机候选各运行真实原生容量旅程。旧组件从目录删除后仍占着唯一 runtime 槽，两路上传同时有实际落盘数据。两条接口方向的原宿主均将拒绝映射成 HTTP 500。当前普通 Release 复验两个方向均返回带重启说明的 503，两个上传临时文件均退役，重启同一 SQLite 文件后按原登记启用。两个容量场景和 SIGKILL 同库安装旅程的外层均退出 0，最终冻结仍需复验。[双接口原始红例](../../../target/phase-03/native-slot-refusal-old-http500-both-roles-d8em8xk4/terminal.json) · [512 MiB 临时文件退役的夹具红例](../../../target/phase-03/native-runtime-capacity-current-release-physical-retry-xb5v2i0z/managed-512.stderr) · [同批普通 Release 三条终态](../../../target/phase-03/native-runtime-capacity-multipart-race-physical-recheck-WZaagSDP/terminal.json)
- UI 的 lint、应用及 Playwright TypeScript 检查、396 项单测和生产构建均退出 0。测试制品与 UI 工作区和 pnpm 锁文件绑定。[UI 门禁](../../../target/phase-03/handover-ui-gates-q71mpxaf/results.json)
- 交接前生成的 Linux ARM64 参考归档已在独立 Ubuntu 用户 systemd 实测 READY、后续 watchdog 心跳、SIGKILL 后一次自动重启和同库终态。systemd 读回 90 秒启动、90 秒停机及 30 秒 watchdog。当前候选的 Linux 同源验证和到期反例仍待签收。[Linux 收据](../../../target/phase-03/handover-systemd-reference-qax7eqn7/systemd.json)
- 工具迁移后的阶段 System 收据覆盖 50 个具名 Rust 场景和一条原生安装旅程，外层退出 0，执行前后输入相同。所有逐案输出均留存。最终清理候选须复跑。[System 外层终态](../../../target/phase-03/cargo/p03-system-retained-ao8l6t3y/terminal.json) · [逐案结果](../../../target/phase-03/cargo/p03-system-retained-ao8l6t3y/workers/phase-three-system/report.json)
- 独立 Linux ARM64 宿主实测 90.22 秒启动到期及 90.20 秒停机到期。停机由 systemd 强杀实际宿主，随后使用同一 SQLite inode 恢复并干净退役。同库独立 Release abort 使用一处受控 panic 调用点验证实际信号和未确认运行恢复。[systemd 外层终态](../../../target/phase-03/systemd-ninety-second-_pwa9khv/terminal.json) · [Release abort 同库记录](../../../target/phase-03/release-abort-same-database-ldyc2pge)
- 同一业务源码的零规则新旧观测在 1,000／10,000／100,000 点各取得五个配对，30 条真实运行和独立重放均退出 0。吞吐保留 100%、99.30%、100.04%，每点分配请求、覆盖访问和点键复制计数一致。入口 p99 比值为 1.188、1.021、0.966，1,000 点档超过 1.10 优化目标。观测迁移还需其他九类负载及仓外 SDK。[原始窗口与汇总](../../../target/phase-03/performance/observer-equivalence-scheduled-run-2wux411x/measurements/summary.json)
- 迁移后的语法检查在 1,732 个首方 Rust 文件中发现零个函数体内测试条件。默认和测试 Cargo 夹具实跑覆盖三个标准错误别名、重名 Builder、泛型投影、宏调用方和导出宏。全仓短路径及完整架构门禁仍在验收。[语法库存](../../../target/phase-03/handover-expanded-exit/body-test-cfg-live-zero-m8acu7js/inventory.json) · [编译夹具终态](../../../target/phase-03/rust-semantic-alias-and-macro-advice-jzekkj0x/terminal.json)
- Contracts 初跑 102/106 通过。三个契约失败和一个应用队列同库重启失败定向复验均通过，另外六个 writer 用例通过。保留完整失败运行。已修复输入的完整 Contracts 正常入口待取终态。[应用队列重启](../../../target/phase-03/p01-four-real-contract-repairs-e5pq4nsb/queue.stdout) · [契约及 writer 定向终态](../../../target/phase-03/p01-contracts-independent-release-cache-ieyzvoec/terminal.json)
- 旧切点的 workspace 普通 Release 使用 `--no-fail-fast` 完整取到 281 个测试结果，4,062 项通过、16 项断言失败，另有原生日志用例因夹具未驱动任务注册表而挂起。保留进程采样后结束该测试子进程。修正后的原生日志和工作簿配置两个具名用例已用同一冻结候选通过。[全仓终态](../../../target/phase-03/workspace-release-all-target-terminals-t5fu2x3d/terminal.json) · [两项复验](../../../target/phase-03/native-log-supervisor-and-workbook-configuration-vg11y50h/terminal.json)
- 后续同一冻结候选的完整 workspace 默认 Release 退出 0，282 个测试终态合计 4,080 项通过、217 项按原条件忽略。其源码、UI、Cargo.lock 和工具链与通过的 P01 Contracts、Config、Schema 属于同批。最终源码冻结后继续同源复验。[完整默认 Release 终态](../../../target/phase-03/workspace-ordinary-release-repaired-source-h2r_nre0/terminal.json)
- 当前语义检查覆盖默认和测试环境各 219 个 Cargo 根，诊断分别为 430 和 727 处。映射实际过程宏输入到编译展开后，仓储和 SDK 三处关联类型误报清除。过程属性和 derive 分叉各有编译反例，允许的模块级测试与仓外默认库也有具名正例。原生人工审查和全仓短路径仍在进行。[双环境扫描](../../../target/phase-03/complete-rust-use-sites-with-attributes-6exbfknp/terminal.json) · [七个宏行为及严格 Clippy](../../../target/phase-03/first-party-proc-macro-body-qualification-yynvx0v0/terminal.json)
- 在隔离普通 Release 候选上，四个 SDK 0.3.0 归档已通过校验，公开 SDK 的 Cargo 元数据已清除旧观测功能。使用同一批归档，linux/amd64 和 linux/arm64 的独立南、北向工程从空 Cargo 缓存编译出四个 ELF 制品。最终双镜像实装和公开发行仍待签收。[四份 ELF 与归档摘要](../../../target/phase-03/sdk-030-observer-independent-readback-4rmg08fa/terminal.json)
- P01 Contracts 106/106、Config 5/5 和 Schema 9/9 在同一冻结源码、UI、Cargo 锁和工具链上均通过正式入口。该批已同步生成 UI 方向契约，并复验应用配置同库恢复。最终提交仍须重跑全量门禁。[三条外层终态](../../../target/phase-03/p01-data-gates-same-source-as-system-8a6ic4j_/terminal.json) · [具名用例与构建身份](../../../target/phase-03/p01-data-gates-same-source-as-system-8a6ic4j_/named-successful-cases.json)
- 保留的 P00/P01 100,000 点零规则和固定变更原始收据均从已迁移的历史重放入口退出 0。重放先核对 Git 中的工具对象及原运行记录的摘要，再核对当时的命令、原始对端样本和外层退出。固定变更的三档已批例外继续按原始样本判定。[历史重放终态](../../../target/phase-03/frozen-performance-replay-migrated-entry-7gbetsms/bound-frozen-runner-readback/terminal.json)
- 同一业务源码的旧观测与无特性普通 Release 在六档固定变更各完成五对物理窗口，逐档独立重放相符。1,000 点、每批变更 100 点的宿主提交保留 100%，独立 MQTT 确认保留 101.81%。该批运行期间历史工具发生变化，起跑时的 29 份工具字节已按输入摘要封存。最终性能验收仍须使用同一冻结工具和源码。[固定变更配对](../../../target/phase-03/performance/ordinary-release-observer-pairs-3lieu3rr/fixed_dirty.json) · [运行起始工具身份](../../../target/phase-03/performance/measured-tool-epoch-inputs-nhnt9y9o/tool-epoch.json)
- Linux 参考镜像构建在 ARM64 暴露 Netlink 和 hostapd 的五处 Linux 专用短名绑定错误。修复后，真实 Linux 的定向构建又检出 hostapd 测试模块的九处绑定错误，原终态均保留。[原镜像红单](../../../target/phase-03/sdk-030-reference-linux-after-trust-binding-dgrub8xw/terminal.json) · [定向构建红单](../../../target/phase-03/linux-netlink-and-hostapd-bindings-jh468t8t/terminal.json)
- 十类同源观测配对合计 120 对、240 个物理窗口。零规则三档的入口 p99 比值为 1.006、0.936、0.990。固定变更、扇出和零规则原批因工具输入漂移退出 1，按每个起跑工具原始摘要独立重放退出 0。随后迁移普通 Release 调用方，活动源码的旧观测功能、两个旧验收目录及其活动路径依赖已清零。最终冻结接口及正式性能入口仍在复验。[全部具名负载](../../../target/phase-03/performance/ten-workloads-matched-observation-readback-rdfed5mk/terminal.json) · [起跑工具重放](../../../target/phase-03/performance/independent-exact-tool-epoch-replay-di27usci/terminal.json) · [活动树检查](../../../target/phase-03/active-observation-and-phase-path-retirement-wfyglkzq/terminal.json)
- Linux ARM64 的四个受影响包使用 Release `--all-targets` 实际编译退出 0。链接补齐 libpcap 开发库后，6 个独立 Unix datagram 软件对端用例全部通过，覆盖 300 个站点、原始期限、取消、额度拒绝与抽象地址退役。[Linux 编译](../../../target/phase-03/linux-software-hostapd-fixture-bindings-v9m3iahm/phase03-linux-compile-proof.json) · [Linux 实跑](../../../target/phase-03/linux-hostapd-pcap-runtime-proof-2inibw_v/terminal.json) · [Debian 构建库](https://packages.debian.org/bookworm/libpcap-dev) · [Debian 运行库](https://packages.debian.org/bookworm/libpcap0.8)
- `database_failure_releases_owners` 和 `logging_failure_releases_writer` 的普通 Release 独立进程验收均通过。故障运行返回非零且未发布 readiness，日志显示对应阶段与成功回滚。恢复进程再次就绪并干净退役，数据库安装身份和 inode 相同。[两项具名用例](../../../target/phase-03/database-installation-conflict-startup-release-0ccobcum/terminal.json) · [物理失败和恢复日志](../../../target/phase-03/logging-and-installation-recovery-after-initial-run-36bfw_g0/terminal.json)
- CRL 原用例在调用方超时或取消后仍写入 SQLite。修订后，排队中的 CRL 使用原截止时间及取消状态，已经开始的提交在原 writer 完成，并可由同库重启读回。普通 Release 的两条排队反例、两条已开始事务及九条相关具名用例全通过。四条边界用例已加入 System 的 `writer-recovery`。[同库确认的原始失败](../../../target/phase-03/sqlite-queued-revocation-normal-installation-original-_77mc21i/terminal.json) · [修复后的外层终态](../../../target/phase-03/sqlite-revocation-original-authority-release-58hmex8t/terminal.json)
- `cargo xtask system verify --phase P03` 在本机候选执行 61 个具名场景，外层退出 0，运行前后记录的输入一致。同批普通 Release 宿主、Modbus 驱动及 ThingsBoard 插件完成真实安装、断连、SIGKILL、同库恢复和未确认操作的保留。最终冻结还需用同一提交的源码、UI gitlink 和制品重跑。[正式 System 终态](../../../target/phase-03/p03-system-with-original-revocation-authority-x2bj0_pu/terminal.json)
- ABI v2 驱动模型转换和属性投影已复核 13 个条目与 27 个原生位点。C 编译及实跑确认五项回调签名与六个数据布局。旧测试二进制加载较新 Modbus 镜像时触发构建身份拒绝，原始失败已留存。同批 Rust 测试与动态镜像的正向实跑待取。[源码审查](../../../target/phase-03/abi-v2-model-conversion-and-projection-review-sf9tz7ga/terminal.json) · [C 实物终态](../../../target/phase-03/abi-v2-driver-conversion-c-contract-fixed-gyg36j6x/terminal.json) · [构建身份拒绝](../../../target/phase-03/native-driver-conversion-projection-comparative-ofu7b2b3/terminal.json)
- 正式 P03 与冻结 P00 的 1,000 点零规则对照已完成五对。吞吐保留 100%，入口 p99 为 3.145 ms 与 3.843 ms，比值 1.222。两端的点位键复制均为零。P00 在 Rust `CollectionOutcome` 已构建后取时，候选在首次会话核验和 C 结果解码前取时，终点均为原子提交结束。另有同业务 Native ABI 窗口记录候选 C visitor p99 为 0.152 ms，已排程起点对齐的独立诊断。登记口径的结果继续保留。[首档正式读回](../../../target/phase-03/performance/formal-zero-first-coordinate-readback-_0rdfzh8/terminal.json) · [两端取时位置及原样本](../../../target/phase-03/performance/formal-zero-timing-boundaries-and-native-receive-qk52puy0/terminal.json)
- 新一轮零规则三档各五对完成，30 条实际运行及独立重放均退出 0。1,000、10,000、100,000 点的宿主吞吐分别保留 100%、101.29%、106.63%，入口 p99 比值分别为 1.445、1.092、0.742。1,000 点未达 1.10 优化目标。该档每个窗口两侧均提交 200,000 点，点键复制为零。分配请求中位数分别为 1,000 和 1,800，申请字节中位数分别为 79,221,600 和 139,466,400。[三档独立重放](../../../target/phase-03/performance/formal-current-zero-rules-independent-replay-9j5vim_3/terminal.json) · [首档原始分配和延迟数据](../../../target/phase-03/performance/formal-zero-1000-raw-samples-and-costs-bu28z0g2/terminal.json)
- 正式 Performance 在 WebSocket 基线构建时遇到实际 `ENOSPC` 并退出 1。释放本任务空闲编译缓存后，同一初步候选补测了 WebSocket 的 0、1、32 和 128 订阅者，每档 5 对共 40 次物理运行。原始收据重放退出 0，各档吞吐分别保留 100%、101%、100%、100%。最终冻结需要完整正式命令的外层终态。[原命令失败](../../../target/phase-03/p03-and-p01-verified-writable-target-retry-y_sx7c14/performance.stderr) · [WebSocket 分组终态](../../../target/phase-03/p03-and-p01-verified-writable-target-retry-y_sx7c14/source/target/retained/scoped-p03-remaining-real-workloads-3judu5bu/websocket-terminal.json)
- 同一初步候选的快照与原生 ABI 分组各完成 5 个配对，合计 20 次物理运行，两个原始收据重放均退出 0，吞吐分别保留 100%。固定与稀疏变更在创建独立 MQTT broker 时遇到已停止的 Docker 服务，未产生本轮配对。已按原镜像摘要恢复服务并排定重跑。[快照终态](../../../target/phase-03/p03-and-p01-verified-writable-target-retry-y_sx7c14/source/target/retained/scoped-p03-remaining-real-workloads-3judu5bu/snapshot-terminal.json) · [原生 ABI 终态](../../../target/phase-03/p03-and-p01-verified-writable-target-retry-y_sx7c14/source/target/retained/scoped-p03-remaining-real-workloads-3judu5bu/native_abi-terminal.json) · [恢复原 broker 输入](../../../target/phase-03/fixed-workload-container-engine-recovery-i508fWTv/terminal.json)
- 恢复后的变更组完整执行 55 个物理窗口。可比档宿主提交率分别保留 100%、100% 和 101.84%。1,000/100 和 10,000/100 两档的独立 MQTT 确认率为 78.54% 和 58.97%，低于 95% 门槛，该组外层退出 1。原始三档例外各执行五个候选窗口。已另行保留过慢的原始确认窗口和隔离修复试验。[原始收据独立重算](../../../target/phase-03/formal-dirty-host-mqtt-quantitative-replay-dshxY9Tt/terminal.json) · [确认时序诊断](../../../target/phase-03/mqtt-original-submit-wire-checkpoint-timing-readback-tD5n7a92/bound-clock-intervals.json)
- 当前 RS007 的 563 个原生条目已匹配当前源码、ABI 输入及具名见证登记，覆盖 112 个 Cargo 用例和 24 个宏调用。FD001 已审 3,089 项，待审、过期和函数体测试分支均为零。该次审计外层退出 1，现行全特性 Release 见证和编译展开尚未取得。[静态读回与外层退出](../../../target/phase-03/p01-current-native-registry-and-function-assessment-oxihUrYW/terminal.json)
- 随后登记的 P01 全特性 workspace Release 外层退出 0，278 个测试终态合计 4,167 项通过、217 项沿现有条件忽略，嵌入式 UI 参与了实际测试。P01 System 的 55 个具名业务场景和历史 SDK 0.2.0 的四次匿名双 Linux 冷缓存验装均通过。原 System 外层仍为 1，其中一条路径清单使用了旧的 `ShutdownReport` 导入。按定义模块更新后，同批 Release 制品的 120 个独立编译探针全部通过。CRL 审计位置也已更新到带原请求上下文的真实调用，并核对了编译解析的 `RevocationStore::admit` 定义。两项修订均待正式入口复验。[全特性 Release](../../../target/phase-03/cargo/retained/p01-seven-entry-current-registered-product-features-X9DxGAPp/phase-one-akhhxi51/release/cargo-terminal.json) · [原 System 报告](../../../target/phase-03/cargo/retained/p01-seven-entry-current-registered-product-features-X9DxGAPp/phase-one-akhhxi51/workers/system/report.json) · [路径探针](../../../target/phase-03/p01-current-external-paths-shutdown-report-readback-QOl3I2vO/terminal.json) · [CRL 编译绑定](../../../target/phase-03/p01-semantic-site-binding-current-revocation-diagnostics-zZoTfBwd/hir/installed-revocation-wiring.json)
- 同次 P01 原生目录实跑 112 项，104 项通过。八项直接工厂夹具在原 SDK 日志生产者尚未退役时检查预算，报未排空或到期。隔离修订装配日志接收者并等候原生产者退役。该修订加载前一批镜像时，宿主实测拒绝了不同 SDK 构建身份。八项须使用同一隔离源码重建的宿主、动态镜像及 IEC 61850 签名夹具运行。[原逐案输出](../../../target/phase-03/cargo/retained/p01-seven-entry-current-registered-product-features-X9DxGAPp/phase-one-akhhxi51/native/) · [不同身份的真实拒绝](../../../target/phase-03/native-factory-original-log-deadline-retry-3F0G02Cg/actual_native_thingsboard_delivery_waits_for_original_puback/stdout) · [同身份复验输入](../../../target/phase-03/native-factory-same-sdk-image-cohort-G7jEnF0A/started.json)
- 使用同一 SDK 构建身份重建 14 个动态镜像和签名材料生成器后，八条原生工厂修订均以 Release 独立实跑退出 0。原生审查按实际 Rust 源位置重绑十个范围及七条具名函数裁决，源码发现仍为零个函数体测试分支。最终冻结需重取完整的 112 项原生见证和宏展开。[八项实跑与制品](../../../target/phase-03/native-factory-same-sdk-image-cohort-G7jEnF0A/terminal.json) · [审查和测试定位](../../../target/phase-03/rebind-native-fixture-controls-and-names-DSO6MJ7v/terminal.json)
- 仅优化 MQTT 检查点确认头的隔离候选，两档的宿主提交分别保留 100% 和 100.56%，独立 MQTT 确认分别保留 88.58% 和 76.77%。再加入有界发送批次后，1,000 点／每批变更 100 点的五对原始窗口独立读回为 100% 和 91.66%。10,000 点／100 的候选因 `GET /api/system/resource-quotas` 实际返回 500 中止，外层退出 1。保留原聚合编码配额，后续验证当前权限错误分类及两档完整配对。[两档确认头试验](../../../target/phase-03/performance/mqtt-checkpoint-confirmed-generation-physical-trial-5MZyE6oa/terminal.json) · [五对独立回读](../../../target/phase-03/performance/bounded-pump-first-shape-original-replay-vwan4jrs/terminal.json) · [原 500 与外层失败](../../../target/phase-03/performance/mqtt-checkpoint-and-bounded-frame-pump-xp8rpFTg/physical/stderr)
- 使用独立安装的 SQLite 库在权限查询中实际触发 `SQLITE_ERROR`。原宿主返回 500，当前默认 Release 返回 503，故障期间身份读取仍为 200，恢复后同一进程和 SQLite inode 的配额读取为 200。两个宿主均干净退出。控制权限顺序、短路及错误状态的 29 条普通 Release 用例均通过。实际 SQL 失败及恢复已加入 P03 System 原生安装旅程，该具名夹具使用当前宿主独立实跑退出 0，正式 System 外层待复验。[原宿主](../../../target/phase-03/rbac-installed-policy-sql-read-fault-EmvvQZDG/original/terminal.json) · [修订宿主](../../../target/phase-03/rbac-installed-policy-sql-read-fault-EmvvQZDG/candidate/terminal.json) · [控制 Release 终态](../../../target/phase-03/rbac-typed-authority-ordinary-release-oZnHIjO7/terminal.json) · [现行夹具实跑](../../../target/phase-03/p03-registered-authority-storage-fixture-actual-i0642aua/terminal.json)
- 原工作簿恢复后，100,000 点的两份候选使用相同业务修订，只有点键复用的四个实现文件及两个回归文件不同。五对全部符合登记温度条件，宿主吞吐保留 99.32%，入口 p99 比值 0.941。每个接纳点的原始点键复制由约 7.99 字节降至 0，分配请求由 1.009 降至 0.009。原实跑、原独立重放及迁移后的冻结重放入口均退出 0。普通 Release 的重放入口拒绝将历史 feature 制品当成本轮制品。[原配对外层](../../../target/phase-03/performance/registered-100k-paired-cxlb9tau/paired/terminal.json) · [源差异、归一化计数和制品](../../../target/phase-03/performance/registered-100k-paired-cxlb9tau/windows/qualification.json) · [稳定入口的实际正反例](../../../target/phase-03/performance/key-reuse-frozen-tools-independent-replay-7q96f91v/terminal.json)
- 从普通 Release 候选的 Cargo 事件选取实际 MQTT 与 Tokio 库，连接独立的 TCP 对端，阻住标识可重放发送状态的最后一次确认。单请求路径在解除阻塞前未发送首帧，两请求批次路径提前送达首帧。该批次设置保持隔离，已另行准备保留原单次写入顺序的候选。[两个真实连接的确认顺序](../../../target/phase-03/mqtt-checkpoint-framed-socket-order-ONhFgXP7/terminal.json) · [保留单次写入的候选差异](../../../target/phase-03/performance/mqtt-serial-wire-and-ready-notices-YN79t36Y/source.json)
- 加入宿主就绪确认收集的隔离轮次，1,000 点／100 的五对独立 MQTT 确认保留 83.49%，10,000 点／100 的两对有效窗口保留 71.74%。第三对冻结基线在本机测量中停止产生寄存器响应，未取得保持输入的原始证明，宿主也在 60 秒截止时带未终结的南向和日志退役退出。第三对候选进程退出 0。该档仍需五个有效配对，原失败保留。[量化结果](../../../target/phase-03/performance/mqtt-durable-checkpoints-and-ready-receipts-1W9QdtPN/physical/measured-before-independent-replay.json) · [三个基线窗口的对端与时钟读回](../../../target/phase-03/dirty-baseline-original-peer-retirement-clock-n9HBBXT3/terminal.json)
- 另一个隔离候选让已接纳且可能上网的 MQTT 报文先持久化可重放标记，并验证新报文首发、原包 ID 重放及两个确认代际。试验中通用复用策略跳过了 QoS 0 回归原计划阻塞的检查点，出现 87 通过、1 失败。收窄到已确认的同一报文标记转换后，同一组 88 条 Release 用例全部通过，包括原 QoS 0 到期断言。两档物理配对仍待取终态。[原始回归](../../../target/phase-03/performance/mqtt-confirmed-before-wire-replay-sdgDoaNg/verified-thingsboard.stdout) · [修订后的 88 条](../../../target/phase-03/performance/mqtt-replay-checkpoint-single-transition-tvtURv80/unit-terminal.json)
- 修正 CRL 登记专用位点后，现行 P01 的 58 个登记语义范围、629 项编译查询重新完整读取，外层退出 0，前后的源码和工具匹配。完整默认及测试使用点、正式原生见证与宏展开仍等最终冻结批签收。[重新编译的登记范围](../../../target/phase-03/p01-current-compiled-registered-semantic-bindings-w1awjjf0/terminal.json)

### P01 审计逐项对应

| 审计编号 | P03 当前具名核对 | 局部收据 |
| --- | --- | --- |
| 1 采集到期发布 | `queued_polling_publication_rechecks_its_deadline_and_cancellation` 覆盖排队到期及取消，`admitted_pair_can_finish_after_its_deadline_and_cancellation` 覆盖已获准发布的两设备和迟到回执。 | [普通 Release 原始用例回放](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) |
| 2 失败 freshness 原子性 | `abandoned_attempt_publishes_one_group_of_stale_points`、`exhausted_revision_retires_authority_without_publishing_a_stale_prefix` 和 `retired_session_completion_cannot_stale_new_session_snapshots` 覆盖原值、整批水位与会话换代。 | [普通 Release 原始用例回放](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) |
| 3 点位创建保存字段 | `point_create_schema_and_wire_match` 及真实浏览器 `point-management.spec.ts` 覆盖设备、点、动作的写入、SQLite 关闭与同库重启读回。 | [具名契约与构建身份](../../../target/phase-03/p01-data-gates-same-source-as-system-8a6ic4j_/named-successful-cases.json) · [浏览器外层](../../../target/phase-03/browser-workspace-build-installed-bundle-9yfo1htx/terminal.json) |
| 4 冻结源码复核 | 精确验证两版历史配置 Git blob 并重读公开 0.2.0 四包与两平台 OCI 清单。当前候选的完整 `architecture check` 和 `audit-functions --require-reviewed` 仍有未结规则。 | [配置历史重放](../../../target/phase-03/handover-frozen-p01-config-kghkq6fu/terminal.json) · [历史公开归档重读](../../../target/phase-03/historical-registry-archive-readback-zulzpihk) · [现行架构终态](../../../target/phase-03/p01-rebound-wiring-and-workspace-audit-kqcoi38a/source/target/retained-evidence/terminal.json) |
| 5 订阅业务错误 | `missing_subscription_resources_are_rejected_before_commit` 覆盖真实 Gateway 的缺失资源和持久化边界，`subscription_update_distinguishes_clear_from_omission` 覆盖更新字段语义。 | [具名契约与构建身份](../../../target/phase-03/p01-data-gates-same-source-as-system-8a6ic4j_/named-successful-cases.json) |
| 6 身份命名和宽整数 | `real_identity_routes_keep_positional_requests_and_private_responses` 与登录、改密、票据和个人资料方向用例验证管理信封。真实浏览器执行会话撤销和登出。 | [独立方向契约](../../../target/phase-03/p01-directional-current-ui-consumers-qqj_1kur) · [浏览器外层](../../../target/phase-03/browser-workspace-build-installed-bundle-9yfo1htx/terminal.json) |
| 7 普通分页同读快照 | `point_page_count_and_rows_share_snapshot_through_pending_writer` 实测并发 writer，`real_gateway_point_page_uses_typed_filters_and_wire_window` 覆盖 HTTP 过滤和窗口。 | [具名契约与构建身份](../../../target/phase-03/p01-data-gates-same-source-as-system-8a6ic4j_/named-successful-cases.json) |
| 8 设备目录上界 | `installed_directory_bounds_names_and_preserves_cursor_order` 实读受限 SQLite 投影，`subscription-directory.spec.ts` 在 1,203 台设备下验证分页、未加载的选择及全选持久化。 | [具名契约与构建身份](../../../target/phase-03/p01-data-gates-same-source-as-system-8a6ic4j_/named-successful-cases.json) · [浏览器外层](../../../target/phase-03/browser-workspace-build-installed-bundle-9yfo1htx/terminal.json) |

### P03.1—P03.18 具名收据索引

[System 注册表](../../../ng-gateway-xtask/verification/system/lifecycle-cases.json)给出每个用例的 Cargo 包、目标和源码。下表引用已取得的局部收据，最终提交仍按第 7 节重新绑定。

| 条款 | 具名用例和物理读回 |
| --- | --- |
| P03.1 | `deployed_templates_use_the_startup_loader` 与 `rejects_missing_malformed_and_unknown_configuration` 从当前配置入口处理实际模板和坏输入。[Config 具名收据](../../../target/phase-03/p01-data-gates-same-source-as-system-8a6ic4j_/named-successful-cases.json) |
| P03.2 | `real_partial_gateway_activation_retires_before_failed_ui_start_returns` 和真实宿主驱动、插件安装旅程覆盖先恢复安装与 Gateway，再进入 Web 的实际次序。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) |
| P03.3 | `database_failure_releases_owners`、`logging_failure_releases_writer` 和 `real_original_startup_deadline_never_publishes_ready` 覆盖独立进程回滚与再启。[启动故障终态](../../../target/phase-03/database-installation-conflict-startup-release-0ccobcum/terminal.json) |
| P03.4 | `each_live_service_must_report_real_readiness_before_startup` 和 `probes_and_notifications_agree_with_the_prior_run_after_clean_stop_and_kill` 覆盖 HTTP worker、业务 ready 和重启状态。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) |
| P03.5 | `failed_restart_recovery_keeps_control_execution_fenced`、`receipt_survives_restart` 和真实 native 安装用例从同一 SQLite 安装读回未决操作。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) |
| P03.6 | `old_generation_failure_and_dropped_waiter_do_not_retire_the_replacement` 核对重复注册、代际和取消许可。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) |
| P03.7 | `unexpected_resident_return_and_typed_errors_remain_inspectable`、`repeated_one_shot_jobs_reuse_the_same_single_index_slot` 核对常驻意外返回、类型化错误和索引收敛。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) |
| P03.8 | `session_repair_replays_latest_and_stop_joins_pending_receipts` 与 `retired_session_ack_and_permanent_failure_leave_the_replayed_revision_in_flight` 核对错代确认、恢复、排空和失败边界。[北向与 writer 定向运行](../../../target/phase-03/handover-retirement-and-writer-d04_g3rp/results.json) |
| P03.9 | `both_native_callbacks_retire_with_their_original_logging_run` 和真实 `/system/lifecycle` 探针读取退役、原因与代际，实测负载保留原观察粒度。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) · [十负载收据](../../../target/phase-03/performance/ten-workloads-matched-observation-readback-rdfed5mk/terminal.json) |
| P03.10 | `probes_and_notifications_agree_with_the_prior_run_after_clean_stop_and_kill` 和真实 Linux `watchdog` 验证工作保持可响应与通知套接字。[systemd 四项终态](../../../target/phase-03/systemd-stable-scenarios-gzlvy6nk/terminal.json) |
| P03.11 | `source_mutation_probe_rejection_cancellation_and_registration_preserve_one_budgeted_owner` 及真实双角色安装覆盖重复、映射、拒绝和持久注册。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) |
| P03.12 | `blocking_threads_obey_the_original_image_grant` 与 `failed_initialization_keeps_callback_and_identity_fence_until_process_exit` 核对已驻留镜像和原配额。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) |
| P03.13 | `installed_artifact_registration_reconciles_identity_and_survives_restart`、ABI v2 C/Rust 布局及 SDK 仓外冷缓存编译绑定身份和实际制品。[ABI v2 布局](../../../target/phase-03/abi-v2-ordinary-release-layouts-z3cg34v3) · [双 Linux 四份 ELF](../../../target/phase-03/sdk-030-observer-independent-readback-4rmg08fa/terminal.json) |
| P03.14 | `a_cancelled_waiter_cannot_release_an_executing_cpu_job` 和 `deadline_expires_queued_work_but_shutdown_retains_started_sql_until_join` 检查 CPU、排队 SQL 和已启动 SQL 的所有权。CRL 的排队取消、排队过期及实际开始后的提交也经过同库验证。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) · [SQLite 生命周期回归](../../../target/phase-03/sqlite-revocation-original-authority-release-58hmex8t/terminal.json) |
| P03.15 | `sibling_and_nested_allocations_cannot_escape_the_original_process_limit`、64 MiB 安装及实际 512 MiB 性能输入覆盖原预算、进程取样和驻留。[64 MiB 工作簿链路](../../../target/phase-03/handover-workbook-64mib-is_9kqs6/observed/workbook-restart.json) · [十负载收据](../../../target/phase-03/performance/ten-workloads-matched-observation-readback-rdfed5mk/terminal.json) |
| P03.16 | `a_disconnected_destination_retires_without_claiming_pending_state`、`late_old_session_ack_does_not_confirm_a_replayed_snapshot` 和 Kafka/Pulsar 实际确认链路覆盖离线与迟到 ACK。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) · [独立 broker 收据](../../../target/phase-03/process-and-rpc-8jd8krrs/receipt.json) |
| P03.17 | `an_unconfirmed_receipt_keeps_its_owner_after_the_process_cutoff`、`process_exits_while_runtime_drop_waits_for_native_work` 及真实 systemd 停机到期覆盖未确认和非零进程退出。`late_poll_fences_peers` 证明首个日志回调跨过期限后，后续镜像回调保持未派发，原回调返回后才退还配额。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) · [systemd 外限](../../../target/phase-03/systemd-stable-scenarios-gzlvy6nk/terminal.json) · [普通 Release 红单](../../../target/phase-03/late-native-log-poll-original-regression-_djpgpd3/terminal.json) · [同用例修复后实跑](../../../target/phase-03/late-native-log-poll-fixed-release-hhkhiaf2/terminal.json) |
| P03.18 | `probes_and_notifications_agree_with_the_prior_run_after_clean_stop_and_kill` 与独立 Release abort 保留同库上次运行及可证明的水位。[System 原始读回](../../../target/phase-03/exact-system-case-and-native-cohort-readback-6zj85hs4/terminal.json) · [Release abort 同库记录](../../../target/phase-03/release-abort-same-database-ldyc2pge) |
- 隔离普通 Release 对照的采集准备、稀疏变更和原生 ABI 已各取得五个物理配对并独立重放。固定变更的一次真实 MQTT 重连发生在检查点存储未确认后，原宿主票据和独立 broker 的两次包确认继续保留。另一组原始结果的排空快照早于正常停机尾段，需按排空水位核对对应的 broker 回执前缀。[固定变更原始记录](../../../target/phase-03/performance/ordinary-release-observer-pairs-wqggrp31/fixed_dirty/fixed_dirty-1000-100/fixed_dirty-1000-100-4-candidate) · [采集准备、稀疏变更和原生 ABI 窗口](../../../target/phase-03/performance/ordinary-release-observer-pairs-wqggrp31)

## 8. 运行边界的依据

- Tokio 释放 `JoinSet` 会取消其中的任务。宿主对已发起的投递保留原任务与票据，直到真实回执、目标端返回失败或原停机期限届满。换会话时用原 delivery ID 隔离迟到结果，已发起工作继续占名额。[Tokio 1.53.3 JoinSet](https://docs.rs/tokio/1.53.3/tokio/task/struct.JoinSet.html)
- SQLite 的 DELETE 日志提交在删除回滚日志时生效。EXTRA 还同步删除日志所在目录。每条物理连接验配置；收到模糊的提交结果后，用业务写入同事务中的凭据和独立读连接决定后继写入能否获准。[SQLite 原子提交](https://sqlite.org/atomiccommit.html) · [SQLite synchronous](https://sqlite.org/pragma.html#pragma_synchronous)
- `Type=notify` 以进程发出的 READY 为启动完成点，Watchdog 按各工作循环的有效进展发报。使用隔离用户单元复核实际 MainPID、后续心跳、重启次数与 SQLite 原 run ID。[systemd.service](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html) · [Linux 验收程序](../../../ng-gateway-xtask/tests/process_systemd.py)
