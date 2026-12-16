# IEC 61850 MMS 轮询、工程化报告与控制驱动

驱动支持显式 IP/TCP 关联、MMS 目录／类型查询、轮询、经在线验证的 URCB/BRCB 报告、精确 SP／SV／CF 参数 Write，以及四种即时 `CO` 控制模型。报告来源使用明确的 RCB、数据集顺序和点位字段绑定；所有必需来源完成 GI 并取得宿主接收回执后才发布 Connected。两种写入都先取得宿主持久阶段授权，在同一 MMS 关联上发送；报告模式等待控制响应时继续接收 RCB 报告。宿主已接入有界 SCL 导入、原件保存、声明／MMS 观测模型浏览与只读对照、事务发布及重启恢复；完整工程准入、GOOSE 和 TLS 仍有后续验收项。`CO` 对象不进入轮询根，因为读取 SBO 对象可能产生选择副作用。

## 多版本设备

同一网关可以给不同 IED 分别建立 MMS 关联。轮询、报告、参数 Write 和即时 CO 控制已对独立 libIEC61850 的 Ed1、Ed2、Ed2.1 服务端逐版测试，并验证三个 Edition 的 BRCB 报告流同时运行。三版均通过真实 URCB/BRCB 分段 GI、分段变化报告的最终段到齐前不提交补丁、缺首段／中段／末段后的基线拒绝；BRCB 分段还核对同一 `EntryID`、`TimeOfEntry` 与 `BufOvfl`。独立对端真实缓冲覆盖产生 `BufOvfl=true` 后，Core 将当前值置 Stale 并发布北向快照；新的关联完成 GI 后，点位才在新会话世代恢复 Current。正值 `ResvTms` 不作为使用权证明：客户端仍须发起保留写入并回读，IED 拒绝另一活动关联时不会启用该 RCB。每条关联按在线服务能力、RCB 字段与类型、数据集成员顺序及工程保留策略验证，不使用网关级统一 Edition 开关，也不因某个版本失败而自动切换行为。

IEC 61850 的版次属于具体分册。SCL 文件版本独立于 7-2 ACSI 与 8-1 MMS 映射；SCL Ed2.2 不能直接证明设备 MMS 为 Ed2.2。当前实验室测试仅证明上述对端与已实现的服务，不能替代客户 IED 的 PICS／PIXIT／TICS、SCL／CID、在线验证和现场互操作。GOOSE、TLS 与工程导入不能借用轮询／报告／控制的跨版测试结果。

SCL 数据集成员的数组元素必须在 `doName` 或 `daName` 中明确定位，例如 `daName="mag(0).f"`。提供 `ix="0"` 时，该值必须与路径索引一致；零代表第一个元素。导入不再接受仅用 `ix` 猜测数组轴的旧写法 `daName="mag.f" ix="0"`，原件须由工程工具修正后重新导入；没有兼容解析路径。完整数组可作为一个原生成员，但选择其子字段前必须选择父数组元素。一条 SCL FCDA 当前只接受一个数组元素索引；MMS 捕获模型的完整 AlternateAccess 与多维数组仍按独立的原生契约保存和核验。规则依据 [TISSUE 1808](https://iec61850.tissue-db.com/tissues/1808) 的零起点和索引一致性说明交叉核对，不能据此宣称全部 Part 6／8-1 profile 符合性。

SCL 符号 `count` 只引用同类型定义的标量整数 DA／BDA，并按实际 LN 及索引实例解析。工程接口的数组维度现在返回 `count: number | null` 和 `countReference`，浏览条目的 `childCount` 同样为 `number | null`，后者明确保存引用名、长度来源或未决原因及声明值种类。`null` 表示未知；引用值0保留零元素声明，不能转成标量或元素0，也不意味着运行模型支持零长度 MMS 数组。缺值、未核验的定值组或不能建立统一类型的索引实例都可保留为只读工程证据，元素浏览和运行点映射会拒绝。完整实例覆盖时不混入未使用的模板默认值；稀疏覆盖仍保留其默认值。该声明不是设备当前值、长度稳定性、写权限或 NSD 符合性证据，运行激活继续核验实际 MMS 类型。所有当前接口调用方已迁移 nullable 长度，没有旧字段或兼容解析路径。

## 工程身份

关联级 IED 合同随完整 `PublicationRequest.contract` 发布，必须显式给出与本次点／报告一致的 LD 集合；每个分册独立保存主版次、修订号、完整引用与原件摘要。空分册集合表示未知，不能推断 Ed1。PICS、PIXIT、MICS、TICS 等资料通过 `/engineering/iec61850/documents` 原样上传，一个摘要可以具有多个明确角色；这些不透明原件不接受 SCL／MMS 模型编译，也不提供运行能力授权。导入端口只接受 `AuthenticatedPrincipal`，在持久化 writer 事务内复核会话、凭据代次与策略 revision，不再接受调用方填写的 importer 字符串。

合同与原件引用进入同一个预览摘要、desired revision 和配置发布事务。`GET /engineering/iec61850/channels/{channel_id}/contract` 仅投影当前 desired revision 的合同，普通配置修改后旧合同仍是历史证据，不能继承为当前声明。原样下载与引用均校验实际长度及 SHA-256，原件与目录、引用 FK 和发布配额保留统一 owner。合同详情独立有界，通道列表不加载完整合同或历史映射正文。所有调用方已迁移必填合同与主体参数；没有旧字段、双解析路径或兼容导出。此 boot baseline 需要当前构建身份的空数据库，不执行旧 schema 的在线迁移。

- 一个 Channel 对应一个 MMS 关联。轮询使用 `collectionType: 1`；报告使用 `collectionType: 0`。两者不能混用或自动降级。
- 一个 Device 对应一个 Logical Device，必须配置 `logicalDevice`，值为设备实际发布的完整 MMS domain。显示名称不参与地址解析，也不会自动拼接 IED 名称。
- 同一 Channel 内，一个 domain 只能绑定一个 Device，包括停用的 Device。每个点的 `objectReference` 域名必须与所属 Device 的 `logicalDevice` 完全一致。停用设备的点也参与离线校验。
- 同一 Device 内允许多个不同采集点/key 绑定同一个远端值；读请求按完整 domain/item 去重，然后分别映射各点的值、质量和时间。一个精确参数 FCDA 只能有一个可写点。
- 旧的空 Device 配置 `{}` 或缺失配置不再接受。
- 报告模式下，每个启用的采集点必须归属于一条明确的 RCB 来源；参数写入点和控制点都不进入报告投影。同一条 MMS 关联可持有多个逻辑设备和多个 RCB，但一个采集点不能同时绑定多条 RCB。

Device 配置：

```json
{"logicalDevice":"SampleIEDDevice1"}
```

点配置示例（公共参考模型，公共字段 `type: 1`、`dataType: 12`、`accessMode: 0`、`transformNegate: false`）：

```json
{
  "kind":"read",
  "configuration":{
    "objectReference":"SampleIEDDevice1/LLN0.Mod",
    "functionalConstraint":"ST",
    "valuePath":["q"],
    "qualityPath":["q"],
    "timePath":["t"]
  }
}
```

`type: 1` 表示 Telemetry；`type: 0` 表示 Attribute，会进入 client attributes。

参数写入点使用公共字段 `type: 0`、`dataType: 5`（此例为 Int32）、`accessMode: 1`（Write），驱动配置如下：

```json
{
  "kind":"parameterWrite",
  "configuration":{
    "objectReference":"SampleIEDDevice1/LLN0.Setpoint.setVal",
    "functionalConstraint":"SP"
  }
}
```

IEC 点必须显式指定 `kind`；新安装由数据库 `boot` 直接建立最终结构。参数 Write 只接受精确 `LN.DO.DA`，功能约束限 SP／SV／CF，要求逻辑类型等于线路类型且 Transform 为恒等映射；`stVal`、`ctlVal`、`SBO`、`SBOw`、`Oper`、`Cancel` 和控制元数据即使藏在属性路径中间也会拒绝。每个可写 FCDA 必须经在线 `GetVariableAccessAttributes` 核验，值必须能无损编码为实际 MMS 标量。UTF8 长度按编码后的 octet 数核验；UTC 写入需提供包含时间质量位的精确 8 octet Binary，不从毫秒时间戳捏造质量。不能用参数 Write 代发 `CO` 操作。

控制点使用公共字段 `type: 0`、与在线 `ctlVal` 一致的 `dataType`（此例布尔值为 `0`）、`accessMode: 1`、恒等 Transform。以下示例为增强安全的 SBOw／Operate；直接普通、选择普通、直接增强对应 `expectedControlModel` 1、2、3，只填写该模型需要的选择和终止期限：

```json
{
  "kind":"control",
  "configuration":{
    "objectReference":"simpleIOGenericIO/GGIO1.SPCSO4",
    "expectedControlModel":4,
    "originCategory":3,
    "originIdentifierHex":"6e672d67617465776179",
    "synchronismCheck":false,
    "interlockingCheck":false,
    "test":false,
    "sboClass":"operateOnce",
    "selectionTimeoutMs":2000,
    "terminationTimeoutMs":5000
  }
}
```

参数 Write 由统一宿主协调器先登记持久操作与物理排他身份，再授予 `parameterWrite` 发送阶段；同一关联的 WriteResponse 逐项成功只形成 `ServiceAccepted`，现场状态需独立观测。请求字节可能发出后断链或超时保留 `Indeterminate`，不自动重发；HTTP／RPC 提供相同业务幂等键时返回原操作，标准 OPC UA Write 每次调用是新意图。报告模式在写入交错期间仍由同一 owner 接收并验证报告。

四种即时 `CO` 控制模型已有独立的工程对象目录与关联初始化在线核验：逐对象读取真实 `ctlModel`，可读的 `sboClass`、`sboTimeout`、`operTimeout` 必须与工程声明一致，再按实际 `$CO$` 类型编译 Select／SBOw／Oper／Cancel 布局和 `ctlVal` 类型。旧版设备未在线公开的可选属性保留显式工程值，并记录其来源；未知值不由 Edition 标签补全。正式 `control` 点转换器现已接入唯一 MMS 关联 owner：Select／SBOw 与 Operate 各自先取得宿主持久派发授权；普通安全的正向 WriteResponse 只证明服务接受，增强安全须由相关的 CommandTermination 才能证明协议完成。明确拒绝与诊断保留原始语义；请求可能发出后的断链或期限到达不自动重发。`controlEvidenceGraceMs` 独立于 invoke-ID 的 `retiredResponseGraceMs`，前者默认在调用方期限后保留原关联的精确控制身份 5000 ms，以接收并持久化经核验的晚到终止，可在 1–300000 ms 内按目标 IED 与容量证据配置。当前产品入口立即执行 Operate；主动 Cancel 的操作员流程及超出证据窗口的现场验收仍待完成，不能把已编译的 Cancel 报文布局当成这些能力已经验收。

选择型控制在 IED 接受 Select／SBOw 后，如宿主拒绝下一步 Operate 授权且原操作及选择期限仍有效，驱动只在宿主单独授予 Cancel 阶段后才向同一关联发报；收到匹配的正向 Cancel 响应才返回独立的 `SelectionCancelled`，宿主核对 Cancel 阶段后持久结案为 `Cancelled`；不能复用 `ServiceAccepted` 冒充 Operate 接受。`sboClass=operateMany` 只有在线读取到匹配的 `sboClass=1` 才能激活；其 Operate 结果先持久落为 `releasePending` 并继续占用物理对象，然后单独持久授权 Cancel，匹配的正向 Cancel 响应才释放占用并按原 Operate 结果结案。报告模式下活跃的 operate-many 控制暂缓 RCB 健康 Read，避免唯一 MMS 调用窗口阻塞 Cancel；超出原控制期限后可恢复健康扫描，但迟到 Operate 结果只能落为 `releasePendingLate`，保留占用并要求现场核实，不能再用过期授权发送 Cancel。任何 Cancel 未获授权、未确认或超时都不能推断远端选择已经释放。固定 Ed1／Ed2／Ed2.1 参考对端已验证普通和增强安全的选择后清理，以及 Operate 后自动 Cancel 和再次选择；操作员主动取消的 API、现场 IED 与长时容量仍待完成。[控制教程](https://libiec61850.com/documentation/control-tutorial/)、[已生效的 Cancel 支持要求](https://iec61850.tissue-db.com/tissues/1735)与[缺席 `sboClass` 默认值](https://iec61850.tissue-db.com/tissues/1387)用于交叉核验。

路径字符串表示实际结构成员，整数表示从 0 开始的数组索引，均按远端返回的类型树验证。先读取指定的完整根对象，再本地遍历；本版本不会生成 MMS AlternateAccess。位串的 Binary 值为“一个末尾补零位数 octet + 原始数据”，从而保留确切位长。未知/缺失质量保持 Unknown；缺失源时间保持缺失，不使用网关时钟补齐。INT128 不经过浮点转换。

目录可能被访问权限过滤，不能仅据目录缺项断言对象不存在。精确 domain-qualified 对象的属性查询、实际类型和路径验证是绑定的决定性证据；精确对象属性服务拒绝或类型/路径不匹配时，不会发布就绪句柄。此校验目前最迟在 Connector 的离线预检/关联初始化执行；尚未声称完整 P6 工程事务预验证已经落地。

## 通道配置

通道 `driverConfig` 必须显式提交 `protocol: "mms"`；工程 `connectionConfig` 采用同一协议判别。缺失、大小写不符或未知协议均拒绝，不从 TCP 字段、采集方式或数据形状推断。现有持久通道必须经完整 `PUT /channel` 更新，或重新预览并发布工程配置；启动恢复不会自动改写旧配置。metadata 要求明确选择协议，没有默认值。当前生产工厂仅开放 MMS；GOOSE 的源合同、工厂和事务发布仍须完成独立准入。

材料准备使用同一个原生编译器贯穿工程预览、正式写入和启动恢复。准备不访问 IED、不申请采集 lease，也不发布撤销知识；已验证签名的新 CRL 在连接前由宿主单独原子准入。预览检查完整原件、密钥权限、密码学关系、有效期与持久 floor，正式发布立即重新检查原件并复用不可变 crypto state；普通配置写入和启动恢复在 SQL 事务之前完成编译。旧 CRL、同代冲突或损坏原件直接拒绝配置写入，desired revision 与拓扑不变。外部文件在检查后仍可能改变，实际连接前和活动期间继续核验原件，不能通过原文件恢复来解除已失败世代。

宿主 `[general.southward]` 的 `material_max_compiling`、`material_max_bytes`、`material_prepare_timeout_ms` 分别约束实际编译／核验并发数、整个网关的逻辑材料预算和写入前准备的绝对观察期限。编译开始时先保留 policy 最大 envelope，实际完成后归还多余暂存，并按真实原件大小及后续核验 allowance 保留不可变材料的 reservation，直到原生 owner 退役；超时或 HTTP 观察方丢失不释放仍在进行的 IO／blocking 编译预算，shutdown 必须等待实际完成。该预算计入编码输入、DER／验证器／密钥状态及编译暂存，并非进程 RSS。新 DTO／Factory／InitContext 契约要求完整同源 native cohort 重建，旧驱动不能继续加载。普通 channel 写入取消 HTTP 200 包裹业务失败的旧路径；材料错误使用 422／429／408／503，调用方应按真实 HTTP 状态处理失败。

MMS 传输必须显式选择 `transport.kind: "tcp"` 或 `"tls"`，TLS 失败不会降级为明文。TLS 仍通过同一 TPKT／COTP／ACSE／MMS 引擎驱动目录、读取、报告和控制；真实 TCP 字节计量位于加密层下面，包含握手和记录开销。证书名称 `serverName` 独立于 IP 目标；仅允许明确选择的 `tls12`／`tls13`，禁止 0-RTT 和会话恢复跨越身份核验。配置了客户端证书仍不足以证明双向认证：本次握手必须真实选择客户端身份，随后 MMS 初始化须收到有效服务响应。

`transport.security` 必须完整提交 `serverName`、`clientCertificate`、`privateKey`、`trustAnchors`、`revocationLists`、`revocationIssuers`、`versions`、`materialCheckIntervalMs` 和 `materialTimeoutMs`。每个材料引用由绝对 `path` 和完整原文件的小写 `sha256` 组成。证书／CA 文件只接受 CERTIFICATE PEM；私钥只接受单个 PKCS#8／PKCS#1／SEC1 PEM；CRL 只接受 X509 CRL PEM。未知对象、尾部内容、名称／链／用途／签名／密钥不匹配、未来或过期材料均拒绝。完整链的撤销状态须可验证，CRL 必须有有效 `nextUpdate`；系统 CA 和 OPC UA PKI 不参与该独立信任域。`revocationIssuers` 是显式固定的 CA 签发者原件，须有 cRLSign、匹配 CRL 的 AKI 和签名；它们不会自动加入 TLS trust anchors。完整 CA CRL 使用20-octet unsigned CRL number及签发者 key／name／作用域的独立摘要；未知／delta／indirect／partitioned 作用域均明确拒绝。全部证书／CRL共用强签名策略：signed／outer AlgorithmIdentifier 必须一致；仅接受 RSA PKCS#1 SHA-256／384／512、严格 RSA-PSS SHA-256／384／512、ECDSA SHA-256／384和 Ed25519。SHA-1／MD5及未知算法明确拒绝，RSA-PSS 的 MGF1 digest、salt、trailer与完整参数字段必须符合实际验证 primitive；不存在legacy开关。公钥声明限定rsaEncryption的2048..=8192-bit RSA、P-256／P-384非压缩EC point或32-byte Ed25519，签名family必须匹配真实issuer key family；未知／受限制RSA-PSS SPKI不能被转作generic RSA。私钥和原始材料缓冲区在释放时清零，私钥不进入配置 JSON、日志或公开能力响应。

`limits` 默认单文件 256 KiB、完整 encoded 材料 1 MiB、32 个证书和 16 个 CRL。这些是逻辑准入额度，不代表进程 RSS。材料检查间隔范围为 100–60000 ms，单次操作的原始绝对期限为 100–5000 ms。connector 只保留一个 bootstrap 和一个串行材料检查；取消调用方不丢失实际完成句柄，重试不延长期限。独立私钥权限检查属于这条拥有完成责任的读取链。Unix key 禁止 group／other mode 权限；macOS 还要求 key 和直接父目录均属当前有效用户，父目录私有且二者没有 extended ACL，检查的文件身份必须与实际打开的描述符一致。Windows 私钥 ACL 准入目前尚未实现，TLS 模式明确拒绝，TCP 能力保持独立；不能将 macOS／Linux 的验证宣称为 Windows TLS 验收。

运行 owner 包含空闲期间的材料与有效期检查；证书／CRL 时间边界也在每次 application IO 处核验。原文件或权限改变使原会话失效，恢复文件不会自动重新载入已失败的材料世代。轮换和恢复均通过完整 `PUT /channel` 或重新预览发布形成新修订，失败保持 desired／applied 的差异；身份回退只能重新提交仍合法且未撤销的身份材料，不回滚持久控制记录或重放物理动作。撤销恢复应更换合法服务端证书并继续使用当前 CRL，不能以恢复旧 CRL 来重新接受已撤销证书。CRL issuer／scope 单调准入现在由宿主唯一 revocation authority 持久保存，先校验完整原件签名再原子提交代际；同代不同原件、较旧代际和较旧 thisUpdate 均拒绝，历史 floor 不随拓扑替换或到期删除。活动会话周期复核当前宿主 floor，新有效 CRL 的知识提交独立于后续关联是否成功；签名无效的输入不能污染 floor。当前已通过宿主 SQLite 重启／原子批次／调用方丢失，以及驱动签名和160-bit数值回归；完整当前制品／浏览器／跨平台证据仍在补齐，本切片仍为 IN_PROGRESS。停止必须 join 实际材料操作；未确认时返回 `ShutdownIncomplete` 并保留 owner。

公开身份能力读取已编译的不可变元数据，不重载原件，也不推进撤销 floor；有效关联的准入仍由连接／会话 owner 完成。只读能力 `ng:southward:iec61850:tls-identity:boot` 受 `channel:read`、CHANNEL/READ 和精确配置修订保护，可在 MMS 就绪前查看已载入的公开 leaf、名称、共同有效期和信任／CRL 文件摘要。公开证书下载及独立信任域 UI 已接入；它们不提供私钥，也不代表 IEC 62351 全分册符合性。独立浏览器测试使用 `NG_IEC61850_ENGINEERING_PEER_BIN` 固定 libIEC61850 对端与 Node/OpenSSL TLS 桥接；`NG_IEC61850_OPENSSL` 可指定生成临时测试 PKI 的 OpenSSL 可执行文件。该测试证明独立 TLS 与真实 MMS 业务，不能冒充 libIEC61850 自身 TLS 栈或目标 IED 验收。

采集方式以 channel 的 `collectionType` 为唯一来源：`1` 为主动读取并要求正数 `period`，`0` 为 MMS 报告并要求 `period: null` 与完整 `reportSources`。`reportType` 独立控制北向 Change／Always 交付。`driverConfig.mode` 已删除，带此旧字段的配置会被拒绝；调用方须迁移到 channel 字段，不提供回退或别名。

`PUT /channel` 替换完整通道配置，`period` 必须显式提交：正数设置采集周期，`null` 清空数据库中的周期。切换到报告模式时须提交 `period: null`；省略该字段不再表示保留旧周期，也不会被接受。UI 和所有当前调用方已迁移到这一可空字段契约。

以下选择子只描述已验证的参考对端配置，不是推断的 IEC edition 默认值。生产配置应依据目标设备的工程资料。

```json
{
  "protocol":"mms",
  "transport":{"kind":"tcp","host":"127.0.0.1","port":12002},
  "association":{
    "callingTransport":"0001","calledTransport":"0001",
    "callingSession":"0001","calledSession":"0001",
    "callingPresentation":"00000001","calledPresentation":"00000001"
  }
}
```

报告通道选择 `collectionType: 0`、`reportType: 0`（Change）、`period: null`。以下仅展示固定独立对端的一条 BRCB 工程来源，不能把其地址、保留策略或 Edition 当作客户设备默认值：

```json
{
  "protocol":"mms",
  "transport":{"kind":"tcp","host":"127.0.0.1","port":12002},
  "association":{
    "callingTransport":"0001","calledTransport":"0001",
    "callingSession":"0001","calledSession":"0001",
    "callingPresentation":"00000001","calledPresentation":"00000001"
  },
  "reportSources":[{
    "rcb":{"domain":"SampleIEDDevice1","item":"LLN0$BR$LLN0_Events_BuffRep01"},
    "kind":"buffered",
    "reportId":"LLN0$RP$brcbEV1",
    "dataSet":{"domain":"SampleIEDDevice1","item":"LLN0$dataset1"},
    "confRev":1,
    "reservation":{"kind":"brTimed","seconds":60},
    "members":[
      {"variable":{"domain":"SampleIEDDevice1","item":"LLN0$ST$Mod$q"},"selection":[]},
      {"variable":{"domain":"SampleIEDDevice1","item":"MMXU1$ST$Mod$q"},"selection":[]},
      {"variable":{"domain":"SampleIEDDevice1","item":"MMXU1$CF$Mod$ctlModel"},"selection":[]}
    ],
    "points":[{"pointId":7,"valueMember":0,"qualityMember":null,"timeMember":null}]
  }]
}
```

`members` 保留实际数据集的完整顺序与重复成员。每个成员的 `variable` 是实际 base variable，`selection` 是明确的组件／索引路径：`[]` 表示完整变量，`[0,"f"]` 表示数组第 0 个元素的 f 组件。`points` 的成员索引从 0 开始。点的 `valuePath`、`qualityPath`、`timePath` 与指定成员共同编译为精确字段路径；父级 FCD 或分离的 FCDA 可分别提供值、质量和源时间，不依据字段名或 Edition 猜测绑定。在线读取数据集目录、成员类型和 RCB 当前值后，才验证顺序、ConfRev、保留方式与可用触发项。Ed1、Ed2、Ed2.1 均按实际在线字段选择保留策略；数组 FCDA 的索引与组件选择通过 AlternateAccess 和实际数组类型逐位置核验；命名聚合、多个选择分支及范围选择不降级为单值。

接收路径在启用 RCB 前建立。启用响应前到达的报告有界保留；一条来源 GI 完成后，即使另一条来源还在 GI，前者的变化仍持续处理。完整 GI 经分段、来源、逐成员顺序及宿主期限验证后，相关点进入 Current；后续报告仅把出现的字段原子补丁到宿主唯一最新状态。源时间、报告 TimeOfEntry 和网关接收时间互不替代。SqNum 缺号、缺段、BufOvfl、ConfRev／类型漂移、宿主拒收和断链会终止本次来源世代并失鲜，保留最后观测值；不保存 SOE 历史，也不自动转为轮询。

报告通道在无变化时也会按 `reportHealthIntervalMs` 周期读取同一关联上的每条 RCB，检查启用、保留、报告 ID、数据集、版本和触发项。单次 Read 受 `connectionPolicy.readTimeoutMs` 约束，整轮扫描受 `reportHealthScanTimeoutMs` 约束；`reportStartupTimeoutMs` 单独限制全部激活和 GI 的总时间。默认分别为 30000、10000、300000 ms。增强安全控制等待宿主持久接受或 CommandTermination 时，健康 Read 仍在这条关联上按期进行；扫描期间继续接收 RCB 和控制报告、推进持久进度及调用方期限。探测响应与变化报告由同一个关联 owner 分派，半开连接在期限到达后结案并由监督器退避；探测成功证明当时 RCB 可达，不保证远端未来一定产生报告。

`host` 必须是 IPv4/IPv6 地址；本切片没有不可追踪的系统 DNS 解析任务。`association` 必须显式提供，未填选择子表示在线路上省略。连接期限覆盖 TCP、关联协商和在线类型核验；报告激活与 GI 有独立的启动总期限。轮询每批读取沿用一个绝对读截止时间；取消或断链终结对应关联并由 Supervisor 重建。

`limits` 整体省略时采用代码定义的有界默认值；提供时应提交完整资源策略。主要默认值：1024 个 Device、4096 个点、1024 个根、8 MiB 工程/类型树预算、65000 字节 MMS PDU、4 个排队采集任务、4 个排队控制意图及其总计 1 MiB 字节额度、8192 个排队采集点、16 MiB 共享输出预算。完成结果通过 SDK CollectionOutcome 持有原生输出额度，直到宿主接受或明确拒绝。另由宿主 general.southward.ingress_max_pending_bytes 对所有通道返回、尚待处置的采集结果计费；该额度独立于最新状态存储与原生收包预算，不表示进程 RSS 上限。常规轮询遵循 Serial collection profile，使用宿主签发的 CollectionContext、完整点位覆盖、原始绝对 deadline 和取消令牌。

成功读取由 Collector 提交到宿主唯一最新态存储，接收确认之后才统计成功。单点访问失败返回明确的不可用覆盖；取消、入队失败、漏点和整体读取失败由宿主采集 owner 处理失鲜，保留最后值、q、t。旧试次不得覆盖新试次或新推送观测。驱动只返回观测与资源 owner，不直接提交轮询失败标记，也不维护第二份 latest-value store。

## 验证与边界

```sh
cargo test -p ng-driver-iec61850 -p ng-proto-iec61850 --all-targets
cargo clippy -p ng-driver-iec61850 -p ng-proto-iec61850 --all-targets -- -D warnings
NG_IEC61850_OPENSSL="$openssl3" cargo xtask verify fixtures --suite iec61850 --source "$reference_source"
```

`reference_source` 是仓库外干净的 libIEC61850 v1.6.1 检出，使用绝对路径并固定到 `a13961110b8238d2d8ea577c1fb7592ba3017ad8`。`openssl3` 指向本次选定的 OpenSSL 3 可执行文件。工具核对 Git 身份、源码和静态模型，在临时目录分别构建默认对端与 1、2 个并发调用槽的对端。每个窗口在 Ed1、Ed2 和 Ed2.1 分别验证轮询不越窗及最后控制槽保留，共 12 项。所有对端只监听回环地址，测试结束后回收进程和临时目录。

测试从 Cargo 实际编译事件选取可执行文件，逐一核对完整测试名，覆盖明确读写、隐藏目录、参数、报告预检、GI、分段、溢出和控制响应。Ed1 的固定发布端没有 `ResvTms` 字段，预算与启动检查使用隐式保留，双客户定时预约仅适用于 Ed2 和 Ed2.1。三个版次均执行错误预约拒绝测试。最后用同次构建的完整宿主、驱动和插件执行真实 Core 动态加载、断连失鲜及溢出后新 GI 恢复。

单独排查时可以将 `cargo xtask verify prepare-peers --peer iec61850 --output "$private_output"` 生成的 `mms-peer` 用作受控对端。只在私有实验环境运行，等到输出 `READY` 后再连接。用 SIGTERM 或 SIGINT 停止并等待原进程退出。

这些证据包括真实 Core 跨动态库的数据闭环和固定对端的控制互测，但不构成完整 ISO 9506／IEC 61850-8-1 条款符合性、客户 IED 的控制权限与保护逻辑验证、完整浏览器工程表单流程、目标硬件容量／7×24 验收或现场多厂家认证声明。客户 IED 的 PICS／PIXIT／TICS、CID／SCD 以及 ROC-RK3588 Ubuntu／10GE 实机仍需逐项验收。
