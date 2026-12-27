# 工程与验证规范

从 [验证入口](../../ng-gateway-xtask/verification/README.md) 开始。编译、测试和签收使用同一份主仓源码、UI gitlink、工具链和锁文件。开发验证可以使用有改动的工作树，正式发版需要干净的冻结提交。

## 模块与依赖

每个能力由定义它的模块提供。迁移时同时修改实际调用方和负例，移除旧符号、别名、转发包装及公开路径转发。纯模型与领域层不依赖 I/O 框架。实体、数据库连接和 SQL 留在仓储私有层。Web 只负责请求提取、授权入口和响应适配。应用组合根显式提供依赖。

Rust 模块头按实际来源合并导入，使用点保留短类型名。重名时按含义区别，保留宏卫生所需路径。函数、闭包、异步块及嵌套块内不设置测试专用分支。测试通过模块级 `#[cfg(test)]` 连接行为夹具。构造、操作和转换归维护不变量的类型，使用标准转换 trait 表达无上下文转换。函数名以业务含义和可诊断性为准。

## 失败与资源边界

可失败路径传播有类型的原因。区分拒绝接纳、明确回滚、提交成功和提交结果未知。保留原始失败与清理失败的优先顺序。外部请求不能构造可信身份。鉴权、分页、游标、PATCH、空值、十进制宽整数与错误状态从请求到生成的 TypeScript 分别验证。

异步队列和可变载荷分别按数量与字节计费。阻塞任务在调度前预留并发与内存。取消、超时、关闭、排空和最后引用释放必须有具名行为测试。公共 SDK 的编译依赖和宏展开通过仓外工程核对。

## 版本、摘要与独立验收

新增版本字段、固定上游来源、调整 ABI 或修改测试预期前，按[版本与摘要规范](versions-and-digests.md)确定所有者、观测对象和独立验收依据。沿实际调用链核对受影响的消费者，提交前完成该规范的自检。

业务判断使用经过校验的类型，外部表示在输入和输出边界转换。缺失、显式空值、零和未执行按各自合同处理。出现差异时报告具体成员与来源，禁止自动把新输出登记为已批准的基准。

## 验证职责

- 首方 Cargo target 继承工作区 lint。纯生产入口禁止 unsafe。原生边界见 [Native ABI](native-abi.md)。
- [来源映射](../../ng-gateway-xtask/src/verify/bindings.rs) 约束 20 项定义、调用与退出行为。当前使用 31 条工程规则。语法树发现调用、声明和宏位置，HIR 验证实际类型、方法、来源及展开。
- [行为注册](../../ng-gateway-xtask/src/verify/cases/mod.rs) 声明精确 libtest 路径。一个方法可承担多个义务，缺失、重复、超时、被忽略或零测试均不能通过。系统基础覆盖 15 条不变量。
- 文件所有权、默认与测试编译上下文、目标平台和公开消费者必须分别检查。语义证据不全时，单独运行架构检查可以返回未完成。正式验收使用同源 Release 的完整流程。

构建与证据遵循 [留存规则](build-artifacts.md)。历史授权和产品发行范围见 [发行资格](../release/qualification.md)。


另见 [运行恢复](runtime.md)、[采集状态](collection.md)、[投递与监控](delivery.md)、[通信及运维](../design/operations.md) 与 [产品需求和待验边界](../design/product-requirements.md)。

## IEC 源文件身份

NSD 和 SCL 规范文件由上游归档提供，Rust 通过 `include_bytes!` 内嵌原文。仓库属性对这些文件禁用换行转换及自动合并。更新时应同时核对原始归档、所选版本和已有 `provenance.json` 的成员摘要。验证工具在使用前校验实际检出字节，并把规范原件和来源记录加入构建输入。不得用编辑器格式化这些原件。

两份第三方归档成员使用独立的检出换行属性，保留上游 CRLF 与既有 Git blob。第三方来源审核仍按原有供应链约定进行。

## 接入目录查询

接入首页先取授权安装内的连续序号，再读取本页明细。已发布来源与未完成接入使用两个互斥的[部分索引](https://www.sqlite.org/partialindex.html)，快捷编辑历史不进入任一索引。两个分支保留显式 [INDEXED BY](https://www.sqlite.org/lang_indexedby.html) 约束，索引缺失时语句不能执行。[实际 SQLite 回归](../../ng-gateway-repository/src/commissioning/read/directory.rs)在专用连接上按虚拟机指令计数，包含先分析 5 万份接入记录、以后再追加 5 万份快捷编辑历史的分布。错误地依赖旧统计信息时，即使只返回 32 项也可能沿行号扫描整个后缀。

接入预览与快捷编辑从同一写事务取得 `storage` 预计值。计入即将保留的版本实际存储字节、来源、变更回执、目标通道及逐项成员，扣除本次预览、比较页和临时命令。转为历史的点表和已封存工程提案只转移归属。候选退役或压缩的未来收益不提前计入。两类工作各保护 `min(max_source_bytes / 8, 1 MiB)`，已经由该类临时数据使用的份额不重复扣除。发布后会重新计算两类尚未使用的预留。预估有余量不代表锁定容量，确认事务仍按实际入账和当前政策复核。[存储回归](../../ng-gateway-repository/src/commissioning/storage/accounting.rs)用独立关系查询核对受保护字节、精确边界、回滚与重启。

候选分页在同一授权快照中按 `(source_id, ordinal)` 续读，限制请求行数、单项大小和累计响应字节。使用 [SeaORM 流式查询](https://www.sea-ql.org/SeaORM/docs/advanced-query/streaming/) 时，流占用物理连接。仓库锁定的 [SeaORM 2.0.4 TransactionStream](../../third-party/sea-orm/src/database/stream/transaction.rs) 持有事务连接锁，SQLite 分支通过 SQLx 的 `fetch` 读取。结束流后仍需结束事务，[SQLite 回滚日志锁规则](https://www.sqlite.org/lockingv3.html)解释了未结束的读事务为何可能拖延写提交。JSON 反序列化和 HTTP 响应都在短读事务释放后执行。

[查询试验](../../ng-gateway-repository/tests/commissioning_query.rs)用十万行、单读连接和独立写连接，检查实际查询计划、大小行交替对照、提前退出与等待写入。[接入草稿回归](../../ng-gateway-repository/tests/commissioning_drafts.rs)覆盖真实权限、快照和分块选择。目录流限制为单页。复核选中项、历史版本、比对分片时也可流式读取，查询必须同时有行数、总字节、工作量或独立截止时间等适用边界。不得持有数据库锁等待浏览器翻页、协议对端或用户确认。

工程点表使用 [serde_json RawValue](https://docs.rs/serde_json/latest/serde_json/value/struct.RawValue.html) 保存原始 JSON 词元，并用 [Serde 数组访问](https://serde.rs/stream-array.html) 逐行校验。HTTP 的项目字段是一个字符串，转义和原始文件字节是两种表示。接收层只为经过结构识别的原始字符串扣除普通对象解码估算，实际词元仍计入请求容量。CPU 作业另行预留解码、索引及每批点的容量。最后一行无效时不采纳该文件，分批落库完成后只推进一次草稿版本。

接入点、动作和反馈授权共用一份已安装版本。每次确认都重新读取候选、选择、设备归属、已安装拓扑及订阅权限。复核用事务内的实际数据验证预览，错误、超时与取消释放流和事务。事务外的授权快照不能代替写入时的校验，参见 [SQLite 隔离说明](https://www.sqlite.org/isolation.html)。[版本查询对照](../../ng-gateway-repository/src/commissioning/publication/catalog/queries.rs)检查当前设备和点到最近采纳记录的索引路径。开发机的局部试验使用 1 万个目标、每个目标 10 个历史版本，整段查询事务中位数从 88.91 ms 降到 28.54 ms。十万行目录从第 99900 项后续读时，先读长度再取正文的中位值为 1.25 ms，流式读为 188 µs。这些时间只描述该次 SQLite 局部对照。

通道快捷编辑使用表单打开时的修订。`PUT /api/channel` 必须同时提交 `driver_config` 和 `retained_driver_fields`。前者是本次明确给出的字段，后者列出从同一版本原样沿用的顶层字段。两边均未列出表示移除，空数组表示整体替换。换驱动时必须整体提供新配置。重复、同名覆盖、字段不存在或修订过期均拒绝。页面加载的默认值不会改写未编辑的原字段。预览和确认都先在有额度的原始快照上构造有效配置，写事务保留原请求摘要和完整拓扑核对。不把大规模报告成员表重新放入日常管理请求。要更换整份报告映射，请从设备接入上传工程资料并预览。

IEC 61850 映射的临时路径按一组同时存活的字段预留，结果按保留的点、成员、选择器及真实 JSON 容量复核。历史归档按安装协议逐个检查报告或 GOOSE 来源，保留顶层配置、各来源和整份原件的限制。大绑定表在通道比较行显示数量、完整字节数和有序摘要，原件与成员次序可在工程资料和版本记录核对。运行中独立核验每个成员的真实返回类型，只有同次关联中结构、顺序、名称和宽度全部相同的类型可以共享，不复用其他关联的核验结论。

写入时单独计算事务工作量和最坏字节占用，预留控制终态的额度。已为投影、增量、历史正文和转换持有的工程任务额度由编译方和写入方共持，最后一个持有者退役时才释放。断开 HTTP 或取消等待不能提前退还写入仍需使用的额度。超出单次发布限制时应调整所选设备和点位范围，服务端不自动拆分一次确认。

[工作簿读取](../../ng-gateway-core/src/commissioning/workbook.rs)先限制原件、ZIP 成员、展开量和工作表结构。锁定 calamine 0.38.0、quick-xml 0.42 和 zip 9.0.5。OOXML 的公式与缓存值可以同时存在，[Microsoft 公式说明](https://learn.microsoft.com/en-us/office/open-xml/spreadsheet/working-with-formulas)解释了两者的区别。工程表只接受约定的字面量，检测到公式即拒绝。逐个工作簿验证和封存，每个原件均有独立身份，同一草稿可以保留多份原件。多份原件导入和一次配置发布分别计量。

## 现场接入与协议依据

工程来源、运行观测、正式配置和执行授权分别留存。独立调试的临时连接有指定网卡、精确目标、时限、排他权和取消后的退役确认。空网关和停用通道本身不能证明对端安全。没有隔离授权时仍能手工建档、导入和离线预览。在役发现只消费正式连接在指定窗口已经接收的数据，不额外连接、读值、发总召、使能报告或改变订阅。关闭窗口后核对最后接受序号、交付和缺口。没有出现的地址保留，发现本身不构成控制许可。可信资料新增只读点可在预览确认后发布，仍需单列是否见过合格的真实样本。

- **IEC 104** 在隔离站点明确选择公共地址和限定词后再执行总召。逐个信息对象记录来源，分开记录请求、激活确认、终止及自发上送。零返回和未响应都不能证明站内没有点位，遥信地址与遥控参数单独配置。接收端遵循 [ABB 互操作表中的 k、w 和 t2](https://library.e.abb.com/public/a0cff4d3eebb49c1c1257b130056c8e9/COM600_3.4%20IEC%2060870-5-104%20Slave%20Protocol%20OPC%20usg_755384_ENh.pdf#page=80)。收到第 w 帧后应先确认再接收新帧，其他情况从首个未确认帧开始计时。只有 S 帧或携带 N(R) 的 I 帧实际写完才清除接收义务。独立对端固定 [lib60870 2.4.1 源码](https://github.com/mz-automation/lib60870/blob/7a388e3e133999e1ca77ba7521d55d074b7cd2bc/lib60870-C/src/iec60870/cs104/cs104_slave.c#L3822-L3847)。高优先级队列接受、发送回调、接收端提交各自提供不同证据。
- **IEC 61850** 保留 SCL、NSD、IED 依据、证书原件及引用。限于隔离测试的 MMS 会话只访问获准的目录和模型属性。禁止在目录扫描时读 CO、选择、操作、启用 RCB 或触发 GI。实际操作中，[libiec61850 控制实现](https://github.com/mz-automation/libiec61850/blob/a13961110b8238d2d8ea577c1fb7592ba3017ad8/src/iec61850/client/client_control.c#L881-L890)会通过读 SBO 发起选择。工程导入和在线观察均需核对功能约束、数据集成员、报告选项、模型版本与所选字段。使用 [MMS 客户端说明](https://libiec61850.com/documentation/iec-61850-client-tutorial/)区分模型目录、数据集和控制块。GOOSE 映射需工程依据，链路接收和网络接口能力另验。
- **OPC UA** 根据 [FindServers](https://reference.opcfoundation.org/specs/OPC-10000-4/5.5.2.1) 和 [GetEndpoints](https://reference.opcfoundation.org/specs/OPC-10000-4/5.5.4.1) 识别服务与安全配置。发现返回的其他 URL 不自动取得连接许可。通过 [Browse](https://reference.opcfoundation.org/specs/OPC-10000-4/5.9.2.2) 与 [BrowseNext](https://reference.opcfoundation.org/specs/OPC-10000-4/5.9.3.2) 按需查看目录并释放续传资源。普通对象、DI 设备、变量和方法有不同语义。持久标识使用实际服务器范围和命名空间 URI，显示名、树路径和临时命名空间下标均不足以推断业务同一性。[证书验证](https://reference.opcfoundation.org/specs/OPC-10000-4/6.1.3)和本地凭证文件另有独立边界。只允许已确认的服务身份与安全端点使用指定文件，资料中不存登录秘密。订阅同时记录请求值、[服务器修订值](https://reference.opcfoundation.org/specs/OPC-10000-4/5.13.2.2)、[队列语义](https://reference.opcfoundation.org/specs/OPC-10000-4/5.13.1.5)和可识别的缺口。队列深度为 1 时只能看到最近值。

大目录的 MMS 响应按 [ITU-T X.690](https://www.itu.int/rec/T-REC-X.690-202102-I/en) 校验 BER。表示层解出唯一的上下文数据值后，同时移交原始字节范围、已验证结构与累计解码预算。原始 MMS 调用方将独立报文交给 `DecodeBudget::standalone`，经表示层的调用方使用 `Presentation::receive_single`。两者都把受约束的输入传给 `RequestOwner::receive`。原请求、关联代次、上下文、协商上限、截止时间与服务对应关系仍要验证，恢复先前缓存的报文仍需独立受限解码。

**被动观察的资源归属。** [SDK 观察窗口](../../ng-gateway-sdk/src/southward/commissioning/observation.rs)只在已授权窗口内筛选借用视图。IEC 104 按 ASDU、IEC 61850 按已接收报告补丁和 GOOSE 设备分组、OPC UA 按当前通知中的别名投影分组。MMS 轮询用同样的顺序处理单条样本。先过滤非目标设备及网关自身的新鲜度变化，再申请队列位置与字节额度。处理容量饱和时，只有符合范围且未能保留的源端观测才计入这一类缺口。每组至多 32 个描述符。使用锁定的 Tokio 1.53.3 [非阻塞多槽预留](../../third-party/tokio/src/sync/mpsc/bounded.rs#L1434) 与[可拆分许可](../../third-party/tokio/src/sync/semaphore.rs#L1199)，主机额度由同一原始 `ByteLease` 拆分。若整组放不下，按原序逐条准入。每条记录的额度随行经过队列、待发项与本次编码，未消费的预留在返回时释放。拒绝、超时、编码失败和接收端拒收均不能签发无缺口结论。覆盖反例见[观察窗口测试](../../ng-gateway-sdk/tests/commissioning_observation.rs)。设备控制和核验仍使用独立的身份与时限。

**观测与配置分离。** SDK 0.6.0 和新库中的观测带有受检的 `sample.acquisition`。持久化的候选原件保留独立的源质量、测试位、原始字节及有效位数。受管接口以十进制字符串输出接收时间和代次。导入的点表没有观测字段。IEC 104 按本仓锁定 [lib60870 的 COT](https://github.com/mz-automation/lib60870/blob/7a388e3e133999e1ca77ba7521d55d074b7cd2bc/lib60870-C/src/inc/api/iec60870_common.h#L270-L307) 和[质量位](https://github.com/mz-automation/lib60870/blob/7a388e3e133999e1ca77ba7521d55d074b7cd2bc/lib60870-C/src/inc/api/cs101_information_objects.h#L45-L66)分别核对，保留站址、发起地址、否定标志及原始 SIQ、DIQ、QDS、VTI/QDS 或 BCR 描述字。IEC 61850 区分轮询、报告和 GOOSE。报告只变质量时不借用先前的值。

OPC UA 的[采样周期](https://reference.opcfoundation.org/specs/OPC-10000-4/5.13.1.2)、[监控项响应](https://reference.opcfoundation.org/specs/OPC-10000-4/5.13.2.2)与[发布周期](https://reference.opcfoundation.org/specs/OPC-10000-4/5.14.2.2)由驱动从同一监控项和所属订阅取得。按锁定的 async-opcua-client 0.19.0 检查修订值，和请求值逐项展示。协商参数随本次观测保存，永远不进入点位读写配置或充当实测通知量。监控项[队列只有一格](https://reference.opcfoundation.org/specs/OPC-10000-4/5.13.1.5)时只保留最新通知，不能依据没有溢出标志承诺覆盖所有变化。

业务对象和物理绑定分别编号。改址默认新增独立候选。工程师确认关联后可以保留业务 ID，原来的写目标、反馈和目标授权不得隐式转给新地址。恢复以同通道更早版本的原始正文和摘要为依据，重新校验拓扑、工程原件、设备占用与当前期望修订。生成独立来源、差异和待确认的新修订。历史已执行动作、控制授权和核验结果不作为本次执行依据。旧操作是否真正生效必须另行核实。
