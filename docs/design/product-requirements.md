# 产品需求与待验收边界

以下清单保留旧设计中的业务要求。条目用于下一次对应能力的差距审查，不能直接标记为已实现或未实现。已存在的部分先回读源码与可重跑证据，再将新增工作限制在尚未覆盖的行为。

当前持久化已经有 [安装校验](../../ng-gateway-repository/src/persistence/installation/mod.rs)、[有界写者](../../ng-gateway-repository/src/writer/mod.rs) 和同库恢复测试。新增告警、提交窗口和留存模式仍需逐项核查。配置发布已有 [统一发布入口](../../ng-gateway-core/src/configuration/publication.rs)。跨规则、路由和工程资产的联合切换及新告警交付合同需要单独签收。软件发布、双 Linux SDK 验装及硬件容量认证各有自己的证据范围。

## 新数据库格式、事务与有界单写者

- 将正常启动 verify_existing 与明确 init_empty 分离。init 只接受空目标并取得实例锁。正常 run 不创建/清空/迁移 schema。非法 marker、旧 schema、错误完整性均拒绝。初始化凭证由安全输入/熵源生成，不写固定密码。
- marker 使用 installation identity、format_id、完整 DDL/schema hash。native SDK_BUILD_ID 只作为产物/运行 provenance，不作为同 schema 正常启动拒绝条件。全新格式不读取旧格式。同 schema 新构建可以恢复审计/告警历史。
- 设计完整的 schema 和索引，涵盖现有身份/会话/角色、拓扑/工程资产、desired/applied、control operation/event/physical occupancy，加上 submission epoch、alarm rule/occurrence/event/projection、coverage/run epoch、delivery/attempt/claim、capacity/retention。所有 Entity 与 SQL projection 私有。
- 用 FK、UNIQUE 和 CHECK 约束验证事件 ID 唯一、occurrence 内序号唯一、幂等身份唯一、每 physical authority 未决占用唯一、delivery 目的端实例与事件绑定、容量非负且受上限、状态/phase 合法。应用校验与 DB 约束同时存在。
- 固定 DELETE+EXTRA+foreign_keys。每物理连接创建/回收 replacement 都验证。单写者有专用写入连接和有界队列/bytes/work，查询使用受限 read pool。reader 不长期持事务编码/网络发送。
- Writer 只接收明确持久化用例，不接受任意 DB 闭包或连接借出。优先保护已接纳控制 completion/audit，随后新登记、告警转换、配置、保留。加权公平与紧急完成 reserve 防止饥饿，按真实执行成本设 quantum。
- 提交工作 owner 保留请求、deadline、count/byte/completion 许可至 SQL 最终结论。未开始可过期取消。开始后 caller 超时只停止等待，不能撤销 owner 或宣称没有写入。
- Commit 结果未知时保留原业务 ID，隔离/重新验证连接，以确定 ID 查询 durable facts。新 ID 重试禁止。明确未提交才能重复同一逻辑事务，已有事实必须校验 fingerprint/seq 一致。
- 将控制登记、占用与容量放在同一事务中。控制授权与审计一同提交。控制完成时同步更新证据和占用。配置变更集与目标版本一同提交。告警 transition+occurrence/event/delivery/capacity。claim/ACK/abandon。retention 复核+删除+账本。
- 预留 future completion 与必要 event 上界，计入执行中及事务占用。逻辑账本不代替真实 DB/journal/空闲磁盘。只读、磁盘满、I/O/锁等待显式拒绝/降级，已接纳工作保留未确认事实供恢复。
- 稳定 cursor/sequence 查询有限行数/bytes/time，不深 OFFSET。大的工程查询先有 CPU/响应预算，事务结束后编码。列表 enrichment 使用批量查询，避免 N+1。
- schema verify 在临时实际 SQLite 验证全部 DDL、数据约束与 manifest。更新 config/schema/contract 根及 fixture，同次接入 工程基础 门禁。
- 初始化和拒绝路径覆盖空库初始化、拒绝非空初始化、旧 schema 拒绝、schema/hash 篡改、同 schema 新 build 恢复、不同 schema 新 build 拒绝。
- 用真实 SQLite 验证 FK、UNIQUE、CHECK、并发幂等/occupancy/CAS、cursor 稳定、短读锁及 reader replacement PRAGMA。
- 故障注入覆盖提交前崩溃、提交后响应丢失、结果未知、只读、配额耗尽、I/O 失败、锁忙、排队取消和执行后取消。重启查到事实且无重复。
- 验证优先级与公平性。为完成结果预留预算，低优先级不能永久饥饿。队列数量、字节或工作量耗尽时明确拒绝。实际持有者结束后才释放预算。
- 所有逻辑账本与聚合完整性在提交/回滚/回收后一致。无跨网络长事务。
- 全 工程基础 工程门禁及 affected/full workspace 验证通过，source/schema/产物身份相符。

## 联合配置、工程发布与运行代际

- 清点每个 setting 的所有者、权威来源、单位/默认、保密属性、重启/热生效方式。部署预算/path/监听/secret 与运行拓扑/规则/路由分开。删除 common 先更新内存再写 TOML 的业务路径。
- change set 包含 base desired/applied revision、工程 asset digest/来源、目标拓扑、点位与规则调整、目的端和映射。基础类型/语义校验在 owner，Web 只做 wire→command。
- 预编译纯 threshold program/type compatibility、采集/路由/mapping 描述与 native 能力需要的准备输入。采集状态/投递编码 深化计划效率。不得提前接纳没有 ready 评估 owner 的启用规则或不支持可靠事件的目的端。
- 点位类型变化对所有受影响规则联合验证。要求同 change set 修正规则或明确 retire/disable。不静默删规则或按数值重新解释宽整数。OPC UA server 可靠告警目的端明确拒绝。
- 所有 schema/config 编译、工程解析/对比、native 新实例、双代际内存都先取得 quota。prepare 失败不改变 durable desired/applied 或运行索引。准备对象有显式 cleanup owner。
- 单 configuration owner 事务重新验证 digest/base/权限和业务配额，原子写 topology/rules/routes/desired/change evidence。引用 ID 在同事务分配/重新绑定。候选 preview 不代替最终验证。
- desired commit confirmed 后激活各准备 owner。构建不可变 RunningConfigurationSnapshot，包含 topology/point metadata/collection/routing/rules 的同 generation 引用。在 admission gate 上一次发布完整有效版本。
- 新运行版本发布后再记录 applied revision。任何异步完成必须匹配 change identity/generation。activate 失败保持历史 applied，记录 desired 差异和原因，不“回写成功”。
- crash 窗口分别处理 prepare 前、desired 后、runtime 发布前/后、applied commit unknown。启动以 SQLite desired/applied 与实际重新准备结果恢复。不能把一次内存成功当跨重启事实。
- 删除/重建点位或 channel 时立即使旧 ingress/plan/slot 失去写入资格，旧 owner 进入受管 retiring。尚存控制使用不可变原 target/binding，不重新解析新配置执行 Cancel/Operate。占用继续保留。
- 规则与 coverage 切换使用 告警评估 的有序屏障接口。告警业务 RuleRetired/route frozen delivery 需要的 durable changes 同事务拥有。旧事件不换目的端，删除有待交付目的端需显式 abandon。
- UI 展示 desired/applied/revision、prepare/activate failure、来源 digest 与联合校验错误。使用生成契约、现有 adapters/i18n。响应丢失按 publication identity 查询，不再次分配新 change。
- concurrent CAS、digest mismatch、权限撤销、prepare quota 满、desired commit crash/unknown、activate failure、applied late completion。
- point type+rule 联合修正/拒绝、退役、全代际快照一致、旧样本/plan/激活污染拒绝。
- 原工程 publication 的重复 member、array0、rollback、引用重绑定、命名类型/比较/浏览器链路完整。
- 停机与 prepare/commit/activate 竞争，失败资源 join，已登记物理控制 binding 不重解析。
- GUI desired/applied 与 durable 实际记录一致，Rust→TS 无漂移。全 工程基础 公共门禁通过。

## 逐样本阈值评估、计时顺序与覆盖缺口

- 各整数类型精确解析/比较，包括 i64/u64/i128，禁止浮点中转。有限浮点保留类型，NaN/Infinity/type mismatch 不进入判定。
- Normal→PendingRaise→Active→PendingClear→Normal。coverage 为独立 Known/Recovering/Gap/Stale。延时默认0，人工确认不改变条件成立/恢复。
- Current + Good 或未提供 source quality 的有效观测可判定，但未知 quality 与 Good 证据保持区别。Invalid/Questionable/缺值/过期/旧代际不触发或 clear。
- 不可信时取消 pending，保留 durable active，不制造恢复。停用/删除旧 rule 以 RuleRetired 结束。修改 rule 创建新 revision，不把旧 occurrence reinterpret 为新规则。
- duration 使用 admitted_at 的宿主单调时间。source time/time quality 作证据，不重排。max age 创建时固化，默认周期 max(3×period,5s)、非周期30s，checked arithmetic。
- 在类型/代际校验、预算准备之后、最新状态发布的同 owner 线性化边界取每个原始观测。重复点位/同值观测都保留。不可从合并后的最新快照反推逐样本输入。
- 对无规则点只做预编译路由检查，不分配 alarm 对象。规则点复制紧凑 value/quality/accepted_at/sequence/generation，不复制完整 NorthwardData，不逐点 task/timer/SQL/JSON/表达式解析。
- 同 channel/point 的 admission 顺序唯一。帧携带 run/activation/source/point-slot generation、sequence 与 batch/fragment 边界，分 shard 后也能证明完整前缀，不能把他 shard 的序号当丢失。
- 发布前同步预留整批必要 frame count/bytes 与构造资源。预留成功后，latest publication 与 frame ownership 转移之间没有 await/可取消空隙。队列 receipt 只承诺入队，不承诺已评估/落盘。
- 队列/池/in-flight frame 全计费。单帧1024、总512/32MiB 为候选默认。最新值接纳与 alarm disposition 独立，receipt 区分 NotConfigured/Admitted/CoverageGap。
- 把每个状态/队列/timer 的线性化点、prefix 证明、tie-break 和上界写入英文 invariant 注释，并建立受控竞争向量。
- 对 frame/规则/timer work 设置 batch quantum，避免大量到期饥饿其他 channel。动态派发/共享 HashMap 写锁不进入逐规则计算。
- 任一所需 frame count/bytes 预留失败，整相关接纳边界显式 Gap，latest 仍可成功。不能只评估半批并返回无 gap。固定 per-channel range/count 合并缺口，不逐条生成 failure event。
- 完成可证明旧 prefix，取消 pending，保留 active。后续新帧不越过 gap 继续宣称连续 Known。先由 owner 取得同 generation 一致 baseline，再以有序 Reset/Barrier 建立新连续区间。
- baseline 只建立当前条件与新 pending 起点，不证明 gap 中没有越限/恢复，不制造过去 clear。已有 active 等到真正可信恢复证据，或明确 RuleRetired。
- 每启动 run epoch。干净 stop 记录覆盖终点。异常重启从最后可证明持久边界到新 baseline 保守记录 gap。没有逐样本落盘时不宣称最后 memory sequence durable。
- gap/coverage 事实由 告警业务 durable port 保存。存储 unavailable 时暴露未持久覆盖与能力不可用，不能自称 gap 已可靠落盘。持续过载不是正常额定运行。
- High/Low strict/equal/迟滞、0/nonzero duration、宽整数极值、非有限浮点、未知/Good/Invalid/Questionable、重复观测/freshness。
- 短暂越限和同 batch raise→clear 全部形成事件。反向 admitted_at 在 deadline 前/同刻/后、owner 尚未排帧、空闲 stream、跨 shard/fragment、rule switch 的确定性竞争测试。
- count/bytes 满、shard 慢、control-marker 预留、gap 合并、baseline 原子、旧 active 保护、异常重启保守边界。
- 分别测量规则覆盖率 0%、10%、100% 以及突发、翻转和配置切换。真实宿主评估 p99 不超过 20 ms，零规则回归不超过 5%。额定负载下无覆盖缺口，过载时明确降级并保持资源有界。
- 工程基础 全工程门禁通过。删从 dirty/latest snapshot 判阈值、逐点 timer/task、静默合并/丢弃和没有前缀证明的计时路径。

## 三来源告警、持久事件、可靠交付、留存与 UI

- Threshold 输出接 告警评估 有序 candidate。native alarm adapter 保留协议/设备/session、native identity/sequence、severity/quality/source time/raw evidence。platform adapter 使用有限种类与稳定资源身份，如 owner/storage/coverage/capacity 故障。
- native correlation 只能使用协议证明的稳定身份。没有原生事件 ID 的来源明确宿主运行期关联范围，不声称跨重启 dedup。重新连接/丢失 native sequence 产生可见 gap，不能把未知 clear 匹配任意 active。
- occurrence 是一次条件发生。不可变 event 是 raise/clear/ack/retire/coverage/交付治理等事实。current projection 与每目的端 delivery 分开。事件 ID/occurrence 内 seq 在重试中不变。
- 人工 ack 只表示知晓，保留 principal/time/reason/authorization，不改条件、coverage 或 delivery。RuleRetired 使用独立结束理由，不冒充自然恢复。
- 与 配置发布 的大规模退役采用受预算、可恢复的 durable retirement work/屏障。先固定规则切换事实与 ID，再按有界批次完成旧 occurrence 的终结。新规则不能消费旧帧。未完成时 UI/能力明确显示切换中。激活失败保留历史 applied，但不得冒充旧服务仍正常连续运行。
- 单 transition commit 原子更新 occurrence/projection、唯一 event+seq、rule/source/point snapshot、冻结目的端 delivery records 与 capacity ledger。必要 ACK/retire/completion 容量在承诺新 occurrence 前预留。
- shard 每次最多一 in-flight，批最多256、聚合等待≤5ms。staging count/bytes/work 有界。normal sample 不写SQL。raise→clear/ack/retire 不因最终状态相同被 coalesce。
- 提交未确认不通知持久 UI/outbox。内存评估可在受限 staging 内推进，不能把 speculative Active 当 durable Active。容量满则停止新承诺并记录 coverage/degradation。
- commit unknown 保留同一 immutable batch/event_id，按 ID 查 occurrence/event/seq/delivery 一致性。不存在且明确未提交才能重试相同批次，部分事实/不一致进入 fail closed。
- 恢复 active occurrence、pending transitions/delivery、unclean run coverage。掉电前没有持久化的评估不虚构事件，异常 gap 可大于精确最后样本范围，保证保守而非假精确。
- 每个目的端分别维护 pending、claimed、in-flight、confirmed、blocked 和 abandoned 状态。短事务 claim 带 lease/generation。事务外 encode/send。真实 receipt 后短事务 ACK。claim crash/lease 过期重认领，不改变业务 event_id。
- event_id 固定、attempt_id 每次新。ACK 校验 event/destination-instance/attempt/session。旧 ACK 只可匹配其原尝试，不完成新 attempt。NotApplicable、client enqueue 或失败 reason 均不能完成可靠交付。
- 每 destination/occurrence 认领最早未完成 seq，后续不得越过。一个实际未确认 native send 保留 owner，不能因为 waiter 超时创建并行发送。重复/迟到 replay 由消费者按 event_id/seq 去重，不宣称端到端 exactly-once。
- Kafka 使用 occurrence partition key、可靠 producer ACK 策略/配置并保留 broker receipt。Pulsar 使用稳定 occurrence key 与真实 publish confirmation。topic/key/route 冻结，配置变化不重新定位旧事件。
- ThingsBoard 采用 Gateway telemetry device→[{ts,values:{ng_alarm_event:统一事件}}] 和 QoS1。publish入队不是确认。关联 connection generation + packet ID + attempt，校验 PUBACK reason。重连 pending 内存和额外重发同样计费。
- 同毫秒多个事件在 payload 中保留不同身份，可有序数组/批次。平台 time-series 可能不能体现完整独立事件历史，认证 transport receipt 而非原生 Alarm/远端完整存档。本机 timeline 为权威。
- OPC UA server 可靠事件 capability=false，目的端配置422/明确能力错误。其遥测 AppliedLocally 与 broker ACK 不混同。不建设 OPC UA A&C 或 ThingsBoard 原生 Alarm 对象。
- 删除/替换有 pending 目的端必须显式 abandon，保存 actor/reason/events/count。abandoned 不标 delivered。默认可没有北向目的端，本地持久化闭环独立成立。
- Active/未决/必要 pending delivery 不按年龄删。ended occurrence 在 lifecycle 与必要 delivery 终结后默认30天回收，规则/事件所需 provenance 一起保留。人工确认与 retention 独立。
- 每分钟 owner、每事务≤256可回收聚合，事务复核当前状态/claim/ACK。预选 cursor 不是删除授权。FK、序号与容量账本在同事务更新。并发 late ACK/ack/retire 不损坏历史。
- 512MiB 候选告警+交付逻辑预算。80%预警/90%优先合法清理。不能恢复容量时拒绝新 durable 接纳，已接纳转换/completion 仍保留。实际满盘/只读报真实失败。
- event/delivery attempt 审计自身也有数量/字节上界。重复失败做有限诊断聚合，不无限追加 attempt history。未完成主事实不删，达到预算则 blocked/backoff/拒绝新认领并可观察。
- 按天清理要求可信时间状态，clock 异常停止到期清理。UTC 为持久证据，评估/超时仍用单调时间。不要因时钟跳变提前回收。
- 规则 CRUD/enable/disable/revision/desired-applied，Active/ended、稳定 cursor、timeline、ack、quality/coverage/gap/baseline、每目的端 pending/confirmed/blocked/abandoned 和容量水位。
- 所有写入走 server-side RBAC/业务 ports，UI hide 不是授权。丢失响应查询原 ID，禁止乐观展示为 durable 成功。生成 TS、i18n、既有 UI adapter。
- 真宿主+三来源产生 raise/clear/ack/retire，原始 DB facts、API、UI 和实际 broker receipt 交叉一致。只有 commit 后才发布。
- crash before/after commit/claim/network/ACK、磁盘满/readonly、ACK丢失/duplicate/旧generation、NotApplicable、route删除/abandon、source gap、rule bulk retire。
- 并发 retention/late completion/ack、Active/pending保护与ledger一致。额定转换率提交p99≤100ms，持续正常无gap、超载有界。所有 工程基础/公共测试/UI gate 通过。

## 控制提交窗口、防重放、取消与客户端闭环

- SubmissionEpoch token 包含 installation/不可重用 boot identity 与 durable monotonic counter。正常数据库 lineage 内计数递增，启动关闭所有旧 admission window，并产生新运行身份，运行中10分钟轮换。
- boot identity 从系统熵安全生成并在开准入前提交。entropy/commit failure 禁止控制 ready。窗口截止使用本进程 monotonic deadline，token 不由客户端时钟决定。counter overflow fail closed。
- 业务幂等仍为 (trusted principal,scope,epoch,key)，其中 epoch 是完整复合身份而非裸整数。key 有长度/字符预算，客户端不可注入 principal/authority。
- 认证/授权及 wire 校验后，事务先按完整身份查询登记记录。相同意图返回原操作，意图变化返回 409。已知旧 epoch 操作可在权限允许时查询/返回，不授予任何新执行。
- 未登记的请求才校验当前 epoch/window/service/quota/target expectations，并原子登记 operation+fingerprint+physical occupancy+completion reserve。未知/关闭/过期 epoch410。窗口轮换与登记通过同 owner/事务 fence 无竞态。
- intent fingerprint 按 typed canonical command 保持数值精度、null/缺失/JSON对象语义，resolved binding 单独冻结。duplicate 不重新解析新 config 的目标后执行，也不因新环境改写原结果。
- 已登记操作跨 epoch 轮换继续由原 owner 完成，不重新登记/重发。客户端 timeout/disconnect 仅停止等待，资源跟真实执行。expired 历史已清理也不允许新执行。
- 回退/restore 流程明确标记 recovery mode。匹配 format/schema 快照不意味着物理现场回退，缺失的新操作可能已执行。保持控制 disabled，先核验 binding/physical state/未决 evidence，由明确 operator recovery action 开启新准入。
- 普通重启从 durable phase/occupancy 恢复，未决保持 Indeterminate/受保护。不自动恢复 live cancel registry、不从记录重建执行 Future、不自动 Cancel/Operate。
- 控制对象的占用释放只由合法、确认提交的结束/释放/人工调解证据决定。run epoch、Drop、retention 或 client token 不能授权释放。
- 把 Web 点写/动作旧入口全部迁移并删除。UI、benchmark、SDK envelope、ThingsBoard RPC 和测试同次切换，无 forwarding route 或旧 payload parser。
- UI 在首次明确用户意图时取 epoch 并保存原 key/command。丢失响应/by-key恢复、页刷新与取消查询沿用原身份。epoch 过期后明确提示结果状态，禁止自动换 epoch 重发。
- ThingsBoard RPC 无可表达原 epoch/key 的新请求明确拒绝，公开新提交-window/查询能力与契约。不把 MQTT packet ID、RPC临时 request ID 自动当稳定业务身份。
- can_cancel 是 server projection，不是客户端 grant。执行时再次查 original live owner、phase、authoritative principal/lease、fingerprint/deadline/physical selection。取消赢得 pre-dispatch race 时禁止后续 Operate grant。
- 对已发 Select/SelectWithValue 使用原 MMS/协议 owner 确认释放。operate-many 的 protocol release 与 operator Cancel 资格分开。TooLate 明确拒绝。late completion/late release 保留实际结果与占用。
- 标准 OPC UA Write adapter 每独立 Service call 创建新 intent identity，内部排队/等待沿用它，不要求客户端 HTTP epoch/key，不自动 physical replay。
- 一次 Write 多 node 保留逐项结果/PartialServiceAccepted，不假定顺序/原子/自动回滚。相同值的两次调用仍为不同意图。源客户端 retry 不变成宿主去重保证。
- 终结且所有 native完成/占用释放/必要证据齐全后默认90天，候选512MiB并保留操作数上限。未决、Selected/release pending/Indeterminate、仍需late evidence均不可回收。
- retention与取消/late completion/reconcile竞争在事务再验证。旧epoch tombstone无需无限逐请求历史才能拒绝重放，新boot/window身份决定资格。完成预留直到真正owner结束。
- 验证已知重复、载荷冲突、跨主体范围、轮换与登记竞争、过期未知请求、历史删除后重放、计数快照回退、新启动身份、熵源失败及恢复禁用。
- 全状态/phase、取消原owner/旧guard/TooLate、late termination/release、auth撤销、deadline/停机/caller离开、same physical互斥/不同对象并发、standard Write独立/部分结果。
- 真宿主 UI 响应丢失/by-key/刷新/取消/调解全闭环。RPC/bench/SDK/OPC UA 对端交叉验证。删除所有旧控制入口/兼容parser。
- 公共 工程基础 gate、完整适用 Rust/UI/协议测试通过，零自动物理重发。rollback 演练中的现场核验流程交付 产品发行/硬件认证。

## 全系统证据、运维与统一发布集合

- 所有 architecture/functions/config/schema/contracts 检查全仓通过。完整合法 platform/target/feature 矩阵 fmt、严格 Clippy、release workspace tests。没有隐藏 SDK/Entity/旧parser/re-export。
- 全部 configuration/control/alarm/latest/native/auth 服务在真实 Application 上执行，统一临时 SQLite、显式 reference peer/broker 与 isolated test artifacts，不能只直接调用 service 函数当整机通过。
- 每个 driver/plugin build ID、文件内容摘要、SDK/models/contracts/宏/lock/toolchain/profile 等身份一致。检查被实际加载的 resident artifact，不以磁盘上未加载的新文件替代。
- 完整系统验证覆盖工厂初始化、安全首次身份、启动与恢复、工程预览/compare/publication→全部驱动观测→latest北向/WS→三来源告警→durable/query/ack/delivery→控制epoch/取消/调解→retention→shutdown/restart。
- 单 owner/global故障、停机阶段失败、quota/full disk/readonly、generation晚到、response丢失、broker ACK丢失与release abort/SIGKILL全部有受控实验和最终事实。
- schema verify 检查完整 DDL/constraints/format，不绑定 native重构build。同schema新构建保留数据的恢复测试，schema不同明确拒绝。不测试/支持旧 schema converter。
- 运行 UI 类型检查、静态检查、单元测试和真实浏览器验证，覆盖规则/告警/覆盖/交付/资源、控制恢复/取消/调解、desired/applied、权限拒绝、慢连接与完整ACK。Rust生成契约无漂移，用户文案i18n。
- 使用 Type=notify，在恢复完成且关键服务就绪后发出 READY=1。停止准入时 STOPPING=1。默认 TimeoutStartSec=90s/TimeoutStopSec=90s/WatchdogSec=30s，应用60s绝对预算不续期。
- 每5s由真实关键 owner可响应性决定喂 watchdog，遵实际 WATCHDOG_USEC/通知socket协议。不能让独立定时器不断发送掩盖 stalled owner。正常设备/目的端离线只降级相应能力。
- 明确 exit codes/Restart=on-failure或对应受控策略、重启节流、启动错误诊断。配置/schema/身份持续错误不得形成高速 restart风暴。保留现有明确决定的运行用户/权限模型，不自行新增产品安全审批流程。
- system health/UI观察启动阶段、fault scope、owner generation、预算/磁盘水位、未确认停机和恢复。有限metrics labels，完整业务审计不被日志采样替代。
- 做 opt-level=3/Thin LTO/codegen-units=1/panic=abort的release A/B，保留独立debug符号。不使用workstation target-cpu=native。依赖/toolchain不随架构工作无依据升级。
- release manifest包含全部host、10driver、4plugin、SDK/models/contracts/宏的identity、UI/assets、schema/format、config templates和签名/内容摘要（沿用项目已有验证方式，不手写crypto）。无Windows产品产物。macOS开发与Linux产物分别验证。
- 工厂初始化只空库并生成新instance/安全凭证，正常启动严格verify/recover。打包模板、flash/preflight、维护介质、Homebrew/现有Helm配置都使用canonical配置/格式。无自带临时lab密码/证书。
- 更新时先stage验证完整集合与schema，再关闭准入/按生命周期停机，整体切换并重启验证。不能运行中替换一部分不匹配的native库或用旧binary读新schema。
- 回退只切匹配软件集合+一致数据快照。backup在owner收敛且SQLite一致后取得，不复制打开的db主文件当完整备份。snapshot回退后生成新submission boot身份，controls禁用直到现场物理状态/未决事实核验，告警coverage/delivery重放限制明确。
- 断电/启动失败中途中断发布与回退，系统只能启动完整旧集合或完整新集合。半套产物不得readiness。变更失败不丢掉仍被owner引用的native环境。
- 完整host+实际动态插件跑三层认证中的宿主层，覆盖所有pipeline指标/不同负载/慢sink/config churn/控制并发，确认内核优化没有被整机线程、锁或native client放大抵消。
- 持续自动运行 24 小时，覆盖循环采集/告警翻转/交付/失联与恢复/配置切换/控制隔离对端，RSS/FD/task/timer/retired image/payload/queue保持受限，无持续增长。正常额定负载无gap。
- 所有证据最终终态与source/产物绑定。运行中、错误码缺失、旧截图/manifest漂移一律不能算通过。控制物理结果、应用可用、latest确认、durable告警、目的端ACK分别记录。
- 全公共工程/契约/系统/浏览器门禁通过，完整24h soak通过且原始证据可复查。
- 新装/重启/故障/升级/回退、same-schema preserve/不同schema reject、newepoch/物理核验流程真实演练。
- systemd READY/watchdog/timeout/nonzero fault可证明，所有候选正式产物为一个完整cohort。
- 输出“软件发布候选集合与软件验证范围”，明确尚未完成的硬件/温度/电源/存储/现场合规，不宣称生产容量认证。

## ROC-RK3588J-RT + 10GE 正式容量与稳定性认证

- 固定实际hardware/software/source/artifact/config manifest。记录RAM、storage、kernel、NIC/PCIe协商/queues/IRQ/RSS、governor、温度、供电、MTU/offload。
- 按 完整验证矩阵 跑1k/10k/100k、100ms/1s、0/10/100%规则、1/4/16sink、0/1/32/128WS、sparse/page/full、宽整数/string/binary/quality变化。不支持的协议/串口组合记录实际边界。
- 同时认证samples/s与alarm transitions/s、控制并发、producer/broker确认、WS和持久积压。不同测试单项最高值不得拼成一个profile。
- 五次固定预热/窗口/冷热状态测量，留raw distributions。p99 ingress/评估/eligible→commit/send/ACK分段，统计alloc/copy/scan/compile/serialize/CPU/RSS/threads/FD/disk等待/温度。
- 每协议组合与规则/payload/目的端profile找最高持续负载Lmax，全部正确性/资源/latency门禁同时达标。额定选择0.70×Lmax，在额定点复测。若正常持续gap则不达标。
- 额外固定dirty数、放大全量devices/points，验证dirty/retry的复杂度。映射/collection只按合法generation compile，无全量状态clone与逐点encoding临时对象。
- IRQ/RSS/offload/CPU affinity/allocator仅在可用能力确认、冷热A/B和协议/控制回归后采用。不搬工作站target-cpu=native，不以短时boost/10GE速率代替持续业务容量。
- 超额samples/翻转率、慢sink/网络丢包/重连风暴、config churn、控制峰值下验证有界拒绝/coverage gap，active/未决/完成证据保护，无整机饥饿/无限memory或thread增长。
- 每个拟发布profile完成至少72小时稳定性。温度/降频与内存/FD/队列/retired generations趋势可复查。正式温度、存储或软件变化影响profile时重新认证。
- 用隔离测试盒/可控电源真实掉电，在事务提交前后、control durable phase后/协议发送后、alarm commit前后、claim/send/ACK、config desired/applied、初始化和发布切换窗口重复实验。
- 重启验证已确认提交fact不丢、uncommitted评估gap保守可见、control不自动物理重发/占用保护、delivery至少一次/旧ACK隔离、schema/完整性/容量账本正确。
- 满盘/readonly/时间质量异常、存储写放大/碎片、断电恢复和快照回退场景下验证控制恢复、new submission identity、必要snapshot/schema匹配。事件pending不被自动删。
- systemd READY/watchdog/timeout/非零与真实owner挂起/设备离线分别验证，设备离线不重启整机。能力故障无假readiness。
- 全10驱动与4北向的已声明能力有相应软件/独立对端/实机证据，缺项单独列明而非以“通过”掩盖。
- 签收同时要求零规则≤5%回归、alarm评估p99≤20ms、提交p99≤100ms、预算/无增长、额定无gap、超额明确有界。
- 额定profile具备真实存储与热/电源耐久证据，离线窗口与容量拒绝策略可解释。
- 生产声明只覆盖被认证的hardware/profile/protocol能力。未取得的现场或标准/安全能力仍保持未关闭，不借本计划宣称全面IEC61850认证。
