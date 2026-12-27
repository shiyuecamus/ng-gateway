# 南向驱动与北向插件的独立协议对端

2026-12-15 核定。适用于 [发行与性能资格](qualification.md)、System、Browser、Native、SDK 外部消费者与整机性能。下表给出选型和必须取得的证据。实际通过范围以同批终态为准。工具从受控源码、依赖锁和实际制品取得输入，禁止读取本文产生通过结论。

## 先确定谁在与谁通信

按每个场景的真实角色选型。驱动作为主站时需要能应答的从站或设备服务。网关向 Broker 写入时需要真实 Broker 和能独立消费的读者。网关发布 OPC UA 服务时需要独立客户端。客户端支持某协议，不能据此推断它能扮演设备。按以下顺序裁决。

1. **能用实际服务就用服务。** 优先用受控设备、厂商模拟器、官方服务或中间件。可用官方 Docker 镜像或固定二进制。软件互操作与现场硬件验证分别记录，未授权不得连接设备或外部服务。
2. **能用成熟库就交给库。** 标准组织或项目官方实现优先，也可用维护良好的独立实现。C、C++、Rust、Java、.NET、Python 和 Node.js 同等评估。按角色、独立性、可重复性、许可、证据质量和运行成本选取。对端需要支持的操作能由上游完成时，禁止在 Rust、Python、TS 或测试工具里重写报文编解码、握手、会话、应答或设备状态机。
3. **覆盖一部分就替换这一部分。** 正常路径交给现成实现。特定错误、阻断、延迟、断连和畸形报文优先使用其故障接口，其次才能加受限的透明代理。代理按方向转发原始字节，记录干预点、前后事实和连接代次。未经干预的对照必须通过。代理没有权生成计分 ACK、模拟成功回包或替代独立读回。
4. **最后才允许自写有限夹具。** 必须列明已核查的同角色候选、具体能力差距、规范条款或第三方样本、限定的命令和资源上限、正常及拒绝证据、替代触发条件。不能以开发便利、换语言、CI 镜像暂缺或脚本数量作为理由。缺同角色能力与缺运行资源分开记录。对端缺失时禁止自动切换实现、降级为模拟通过或悄悄跳过。

### 独立性的判定

- 先画清产品、外部服务、观察客户端、故障代理、验收器五方关系。追到实际协议编码、解码和状态机的实现，查清 fork、动态链接、FFI、wheel 扩展、特性、补丁和运行时加载路径。复用通用 TLS、操作系统和基础工具不自动判为同源。关键协议实现共用时只能计作同源回归，另取独立证据。
- 官方项目维护、标准文本、第三方互操作和现场硬件分别说明。项目官方并不授予厂商认证，库的认证范围也不会随链接自动传递。产品发送成功、生产者计数、同一文件内两份散列或测试自报角色均不足以判定成功。
- 只允许单元故障测试使用精确的预置帧、假时钟及断流。检查正式调用链和结果消费位置，防止它们进入真实对端集合。端口预留、PTY 搬运、TLS 终止和协议栈分别审查，不能按是否出现 `createServer` 一刀切。

## 南向十种驱动

[准备入口](../../ng-gateway-xtask/src/verify/peers/prepare/mod.rs) 只构建其中六类原生参考实现。其余角色由实际消费路径准备。协议数量、文件数量和资格场景数量分别核验。

| 驱动 | 采用的独立实现与理由 | 必测行为及边界 |
|---|---|---|
| Modbus TCP / RTU | 产品使用 tokio-modbus。沿用 [libmodbus 3.2.0](https://libmodbus.org/reference/) 的寄存器映射和 [modbus_reply](https://libmodbus.org/reference/modbus_reply/)。[构建程序](../../ng-gateway-xtask/src/verify/peers/modbus.rs) 分别绑定负载和驱动测试制品 | TCP 与双 PTY 真实读写、站号、物理写次数、回读、断连、关停和描述符。只允许在真实写入生效后扣住响应。禁止用内存寄存器模拟成功或用产品 tokio-modbus 自证 |
| OPC UA 客户端 | 产品用 Rust async-opcua 补丁族。指定独立 [FreeOpcUa asyncua](https://github.com/FreeOpcUa/opcua-asyncio) 服务端，按 [OPC Foundation Publish](https://reference.opcfoundation.org/Core/Part4/v105/docs/5.14.5) 检查。需要原生对照时优先查 [OPC Foundation .NET](https://github.com/OPCFoundation/UA-.NETStandard) 或 [open62541](https://www.open62541.org/) | 逐项绑定请求句柄、订阅、序号、应答结果与重传队列，覆盖空及多 ACK、读窗和重连。记录上游原生、补正和人为畸形三种模式及修改前后的事实。补正不能单独证明原生合规 |
| IEC 60870-5-104 | 独立 [MZ Automation lib60870](https://github.com/mz-automation/lib60870) CS104 服务端。沿用 [固定提交与构建入口](../../ng-gateway-xtask/src/verify/peers/native.rs) | 总召唤、传输、质量位、时间和断连恢复与应用读回逐项对照。禁止拿产品帧编解码计算唯一预期 |
| IEC 61850 | [libIEC61850](https://github.com/mz-automation/libiec61850) 提供真实 MMS、控制和适用的 GOOSE 行为。沿用 [独立构建](../../ng-gateway-xtask/src/verify/iec61850/mod.rs) 与 [pyasn1 BER](https://pyasn1.readthedocs.io/en/latest/pyasn1/codec/ber/contents.html) 命名类型代理 | 三个版次、混合版次、TLS、GI、单槽与双槽控制窗、Core 恢复分别复核。BER 编解码、黄金向量和真实 MMS 会话各有证据边界。代理只能改批准的字段。MZ 两库须复核各固定版本的 GPL 或商业许可及实际分发边界 |
| S7 | [Snap7 1.4.2 Server](https://snap7.sourceforge.net/snap7_server.html) 承担 CP 服务模拟。固定原包、源文件、许可与实际加载库 | 采集、地址及写入拒绝、连接退出。该服务不能证明真实 CPU 程序、扫描周期或安全逻辑。Python 封装若加载同一库，只算同一实现 |
| DNP3 | [OpenDNP3 3.1.2](https://github.com/dnp3/opendnp3#end-of-life) C++ outstation 仅保留为隔离的固定回归基准。上游于 2022-09-01 结束维护。产品使用 [Step Function Rust dnp3](../../ng-gateway-southward/dnp3/Cargo.toml)，其 outstation 或语言绑定不能独证 | 核对源和三个构建依赖、只监听回环、事件与时间、控制反馈及正常关闭。记录归档风险。扩大部署、遇未解决风险或能力缺口时先评估 [Triangle MicroWorks outstation](https://www.trianglemicroworks.com/products/source-code-libraries/dnp-scl-pages/outstation-library-features) 等在维护实现的授权及行为等价性。禁止自行续写 DNP3 栈 |
| EtherNet/IP | [libplctag](https://github.com/libplctag/libplctag) 的 ab_server 工具覆盖原生标量，[EthernetIPSharp](https://github.com/CristianMori/EthernetIpSharp) 的 .NET 服务端覆盖 Logix。按 [CIP 构建](../../ng-gateway-xtask/src/verify/ethernet_ip/mod.rs) 及 [Logix 入口](../../ng-gateway-xtask/src/verify/ethernet_ip/logix/mod.rs) 固定，两者为第三方实现 | 对照每个补丁、原件及生成文件、三种制品身份、RID、SDK、实际程序集和回环端点。direct 拒绝后禁止重发或换路，packed 与 direct 对调须失败。仅证明实测子集，不能宣称 ODVA 认证 |
| CJ/T 188 | 优先验证 [CJ/T188 从站模拟器](https://www.redisant.cn/cj188slave)，公开覆盖 2004/2018 及 TCP、串口。按 [标准登记](https://std.samr.gov.cn/hb/search/stdHBDetailedCNF?id=8B1827F1495BBB19E05397BE0A0AB44A) 和 [光电直读水表 V1.2](https://www.ydyb.com/filespath/files/20231207153249.pdf) 区分版次和厂商扩展 | 验证标准读表及`YiduWaterV12` 表型、序号、密文标记、BCD、尾随字节和异常回复。未证实的厂商扩展与外部工具可以稳定完成的标准行为分开裁决 |
| DL/T 645 | 优先验证 [双版从站模拟器](https://www.redisant.cn/dl645slave) 的 TCP 路径。[go-dlt645](https://github.com/600888/go-dlt645) 声明 2007 TCP/RTU 服务端，限已核实的子集 | 对照 1997/2007、真实后续读取、非零序号回显、错地址、拒绝、无应答和控制不确定性。仅能读电量的主站库不能签收从站控制语义 |
| MC / MELSEC | [VirtualMelsecR 0.1.0](https://github.com/mokouliszt/VirtualMelsecR/tree/0b0e021b95453586954c3b29f3a332366a256916) 提供独立 SLMP 服务、设备内存和 3E/4E 二进制编解码。按[专用锁](../../ng-gateway-xtask/verification/system/locks/melsec.json)和[构建与加载核验](../../ng-gateway-xtask/src/verify/peers/runtime/melsec.rs)选取源码、MIT 许可及 Cython 3.3.2。适配依据为[三菱 SH-080008-AB](https://www.mitsubishielectric.com/dl/fa/document/manual/plc/sh080008/sh080008ab.pdf) | 分别验 1E、3E、4E，路由与序列、批量和随机操作、位区字寻址、最终内存与错误码。核实 `NG_MC_REFERENCE_PYTHON` 指向该环境，逐件确认六个源码模块和两个原生扩展，缺项或换库即拒绝。软件互通不代表硬件认证 |

### 两个仪表夹具与 MC 适配的退出条件

在线验证涉及七个脚本入口和九个角色。两份仪表夹具只使用标准库，五个入口加载独立库。Broker 入口分别验证 Kafka 与 Pulsar，OPC UA 客户端分别验证时间读取和控制写入。另两份 IEC 生成器只用于离线向量。以[脚本、解释器和权限登记](../../ng-gateway-xtask/src/verify/peers/mod.rs)逐项核销。

- [CJ/T 188](../../ng-gateway-southward/cjt188/tests/fixtures/manual_peer.py) 按 2004、2018 和 Yidu V1.2 分别验证。隔离试验中，[ProtoForge](https://gitee.com/suoten/protoforge) 的 `09e3404f` 版本能处理其原生读取并拒绝未知标识，但对带 2004、2018 数据标识和序号的两份登记请求均未在窗口内返回。保留这两种请求及厂商扩展的逐帧核对，另验序号、密文标记、BCD 和异常回复。
- [DL/T 645](../../ng-gateway-southward/dlt645/tests/fixtures/manual_peer.py) 的已登记读数由一次主读取和一次真实后续读取组成。实测 ProtoForge 可以完成 2007 单帧读取，但登记的后续读取和 1997 请求均收到异常帧。[go-dlt645 固定源码](https://github.com/600888/go-dlt645/tree/60ced3ad85e7b51e50cd185f061a0a4ab86922e9) 的单帧读数也不能证明两步读取、非零序号回显和控制后的设备状态。单帧正例不抵扣后续帧或控制场景。
- [MC 入口](../../ng-gateway-southward/mc/tests/fixtures/vendor_peer.py) 将 3E/4E 的正常读写、随机访问及应答交给 VirtualMelsecR。手册适配只覆盖 A 兼容 1E、按首位地址访问字、LTN/LCN 批读和写入前的整帧检查。上游会逐项执行随机写，先检查长度和范围可避免错误帧产生部分写入。保留 D100 写入后读回、D9999 拒绝、状态位保留和断连后连接数归零的对照。上游支持相应能力且这些正反例通过时，逐项移除适配。Windows [McpMes](https://osdes.com/en/pc/tools/mcpmes.html) 仅作为 3E 候选，[pymcprotocol](https://pymcprotocol.netlify.app/) 和 [slmp](https://github.com/DigitalServo/slmp-rs) 的客户端能力不能证明从站行为。

2026-12-16 复核了厂商提供的两个 Linux x64 压缩包。下表的摘要仅标识检查过的下载件，未作为运行时输入。两个包均包含 Avalonia Desktop、X11 及 .NET 运行文件，随包文件清单和公开页面未给出可核实的无人值守启动、命令行导出或 CI 授权步骤。厂商页面说明可导出通信帧，并列出购买后激活的方式。本轮未安装、激活或运行这两款商业软件，不能据此推断协议能力缺失。

| 发行包 | Linux x64 归档 SHA-256 | 需要另行验证的能力 |
|---|---|---|
| [CJ188SlaveSimulator 1.2.1.0](https://www.redisant.cn/cj188slave) · [激活条件](https://www.redisant.cn/cj188slave/buy) | `964aa3cf88362f524668ea094488fa0cacc9248f39c2ecb14b9c0f4038a106ff` | 两版 901F 读取及序号、[光电直读水表 V1.2 第 3.1 节](https://www.ydyb.com/filespath/files/20231207153249.pdf)的保留字段和错误回包。已有[独立帧及厂商样例](../../ng-gateway-protocols/cjt188/tests/admission.rs)供对照。 |
| [DL645SlaveSimulator 1.1.5.1](https://www.redisant.cn/dl645slave) · [激活条件](https://www.redisant.cn/dl645slave/buy) | `4bba0b184883a9ffbf74ac5921b7289a0e92d6650bcc05897299a8d6a597749d` | 两版主读和后续读、实际序号、正常及无应答控制。[独立 C 请求样本](../../ng-gateway-protocols/dlt645/tests/fixtures/independent-c-requests.tsv)只覆盖所列请求。控制效果还须有单独的对端终态。 |

[McpMes2026](https://osdes.com/en/pc/tools/mcpmes.html) 的 3E 服务端需要 Windows 和 Pro 许可。对照 [pymcprotocol 请求样本](../../ng-gateway-protocols/mc/tests/fixtures/pymcprotocol-requests.tsv)时，只能使用其实际产生的 3E、4E 请求。1E 依据 [SH-080008-AB](https://www.mitsubishielectric.com/dl/fa/document/manual/plc/sh080008/sh080008ab.pdf) 第 18 章及[独立帧测试](../../ng-gateway-protocols/mc/tests/frame.rs)核对。字单位批读按该手册第 86 页起的 0401 规定核对头地址与 LTN 的四字布局，保留系统位。LCN 按长计数器字段独立核对。

[浏览器对端回读](../../ng-gateway-xtask/src/verify/peers/runtime/observed/mod.rs)在私有目录清理前核对实际子进程输出的字节数与摘要。CJ/T 188 验证版次、请求及只读终态。DL/T 645 逐次关联主读、后续读与写入顺序，分别保留设备是否执行与是否应答。MC 按当前测试的 1E、3E 或 4E 格式核对帧长、应答、写入次序与最终内存。MMS 按关联检查三个作用域的查询。OPC UA 按独立运行模式复核读窗口、订阅拒绝、ACK 结果、重建和命名空间切换。只有进程退出、输出哈希或用例标题时不能认可这些业务结果。

后续对端替换遵守以下条件。

- 在对应场景先查可合法获取的固定版本、运行许可、非交互入口和原始帧导出。有条件的候选先做一条正常读写和一条有区分力的拒绝或恢复实验，核对双方原始报文与最终设备状态。没有执行条件就记录缺口，禁止声称已验证或擅自购买、注册、对外上传。
- 对每个能覆盖的行为优先切换现成实现，复查真实调用后移除同责手写逻辑。剩余例外必须写清版次、命令、依据、有限状态与退出触发条件，每个保留行为族至少有一个有出处的外部样本。标准库脚本隔离、独立手册核对和真实 TCP 交互只能证明该范围的回归。
- 禁止导入产品内核、用待测编码器生成期望或从当次输出更新黄金数据。候选能力未核清时保持待办。确有差距才允许保留例外，不能把可补做的第三方实测永久转成例外。缺独立证据的真实能力不得签收。

### 设备接入的独立观察范围

三个原始脚本取自 UI 提交 `30d4f1ed8021445adb89fb81aa17c01bdcb2cfb0`。[对端角色登记](../../ng-gateway-xtask/src/verify/peers/mod.rs) 中的 `historical_source` 保留原始摘要，`source` 只准入当前审核过的字节。准备、装载和验收分别核对原件。只替换运行报告的摘要，或提交能通过历史检查的旧脚本，均不能取得本次角色。

| 对端 | 本次增加的观测与独立预期 | 原有边界 |
|---|---|---|
| [asyncua 服务端](../../ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/opcua_subscription_peer.py) | 以独立节点与参数顺序构造变量、零参和有参方法、结构体和数组，记录实际 Browse、Read、Call 和订阅请求。单独校验 [AttributeId](https://reference.opcfoundation.org/Core/Part6/v105/docs/A.1) 和值读取，验证参数换序、凭据变化、既有通道首设备和在役观察。操作页第一次调用正常回包，第二次独立记录执行结果并在 [asyncua 1.1.5 的发送边界](https://github.com/FreeOpcUa/opcua-asyncio/blob/v1.1.5/asyncua/server/uaprocessor.py) 扣住 `CallResponse`。只终止本次隔离宿主，重启后按原键查回，验证未决占用及无重发。[OPC UA Call](https://reference.opcfoundation.org/specs/OPC-10000-4/5.12.2.1) 的执行与客户收到结果分别计证。首设备场景将 [服务端实际修订](https://reference.opcfoundation.org/specs/OPC-10000-4/5.13.2.2)、监视项、客户端句柄、通知的序号和源时戳、质量、独立值与对应重传队列退役逐项核对。排除保活响应和无通知的确认。请求 75 ms、实际 250 ms 只证明协商与展示正确，不能签收 100 ms 采样。 | 保留正常、拒绝、轮询、ACK 异常及命名空间恢复模式的原始约束。认证模式只在隔离环境启用。 |
| [asyncua 客户端](../../ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/opcua_time_probe.py) | 以预定义的完整路径、命名空间、读写权限和反馈值检查授权、撤权、重订阅及增量测点。 | 删除订阅后和重建订阅但未授权时分别读回只写点缺失的状态码，并按原路径浏览。重新明确授权后再验证节点可见与禁止读取。只有原有写入场景发出一次真实 Write。 |
| [Kafka 与 Pulsar 客户端](../../ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/broker_time_probe.py) | 显式指定核验起点时，保留原始载荷摘要并按消息时间过滤，逐主题核对 `setpoint`。 | 未指定时仍核对 `steady-value`，不更改客户端依赖、消息数和总字节上限。 |

脚本在隔离解释器中实际加载的库、各角色及业务记录仍须由独立验证器检查。上述审查只确认输入与业务判定边界，实际结果由每次执行的记录决定。

## 北向四种插件

| 插件 | 真实服务与独立客户端 | 不能替代的事实 |
|---|---|---|
| ThingsBoard | MQTT 3.1.1 互通使用 [Eclipse Mosquitto](https://mosquitto.org/) 固定镜像与 [mosquitto_pub](https://mosquitto.org/man/mosquitto_pub-1.html)、[mosquitto_sub](https://mosquitto.org/man/mosquitto_sub-1.html)。需要持久订阅、回调或更细粒度会话时优先评估 [MQTT.js](https://github.com/mqttjs/MQTT.js) 或 Eclipse Paho | 通用 Broker 证明 MQTT 收发、TLS、订阅与 QoS。声称 ThingsBoard 的设备授权、路由、规则、入库或平台 RPC 结果时，必须用获准的真实服务或 [ThingsBoard CE 官方 Docker 部署](https://thingsboard.io/docs/installation/docker/) 读取服务端事实。不能把模拟应用消息或 MQTT PUBACK 报成平台处理成功 |
| Kafka | [Apache Kafka KRaft](https://kafka.apache.org/42/getting-started/quickstart/) 镜像和官方工具。时间语义保留社区独立实现 [kafka-python](https://pypi.org/project/kafka-python/2.3.2/)。产品 [rust-rdkafka](https://github.com/fede1024/rust-rdkafka) 与 [confluent-kafka-python](https://github.com/confluentinc/confluent-kafka-python) 同用 librdkafka，后者不能提供第二套实现 | 依 [ConsumerRecord](https://kafka.apache.org/42/javadoc/org/apache/kafka/clients/consumer/ConsumerRecord.html) 逐条复核 topic、partition、offset、key、重复 header 与顺序、时间类型和载荷。暂停恢复后按点读回最终值和来源。offset 差不能折算业务条数。高频测量仍用 Broker 工具 |
| Pulsar | Apache Pulsar 独立 Broker 与 [官方 Python 客户端](https://pulsar.apache.org/docs/4.0.x/client-libraries/)，核实实际加载的 [C++ libpulsar](https://github.com/apache/pulsar-client-python/blob/v3.8.0/CMakeLists.txt)，与产品 Rust 实现分离 | 核实 topic、key、properties、message ID、[event 和 publish 时间](https://pulsar.apache.org/api/python/3.8.x/pulsar.Message.html) 与真实确认。按原合同验证恢复后新投递的 stale 样本。已确认消息受 [retention](https://pulsar.apache.org/docs/4.0.x/cookbooks-retention-expiry/) 约束，历史重读另核配置与订阅，失败需保留，禁止临时改留存取得通过 |
| OPC UA Server | 独立 asyncua 客户端读取及写入。已有 [Rust 写探针](../../ng-gateway-bin/tests/opcua_write_probe.rs) 与 [产品](../../ng-gateway-northward/opcua-server/Cargo.toml) 共用 async-opcua 族，可作回归。[独立客户端](../../ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/opcua_time_probe.py) 在单独的控制角色中仅提交一次 Write | [Read](https://reference.opcfoundation.org/Core/Part4/v105/docs/5.11.2) 按 Namespace URI 核实节点、状态、源与服务端时间，跨样本不得拼接。[Write](https://reference.opcfoundation.org/Core/Part4/v105/docs/5.11.4) 验证节点存在、移除和写权限，独立复核状态与下游作用次数。一次控制只允许一个写入者，不能为了第二份证据重复控制 |

### MQTT 验收要点

- **分离角色。** [真实 Broker 的所有者](../../ng-gateway-xtask/src/verify/broker/mod.rs) 负责镜像、启动和回收，独立客户端负责发布与订阅。[透明中继](../../ng-gateway-xtask/peers/src/mqtt/mod.rs) 只记录和干预原有链路。时间观测与 IEC 联动的正式 UI 场景禁止自行产生 CONNACK、SUBACK、PUBACK、PINGRESP 或下行 MQTT 帧。测试只构造应用消息，写入协议交给客户端。
- **校验方向。** 先拿到真实订阅成功证据再发请求。区分 [设备 RPC](https://thingsboard.io/docs/reference/mqtt-api/rpc/)、[网关 RPC](https://thingsboard.io/docs/reference/gateway-api/rpc/) 和 [网关遥测](https://thingsboard.io/docs/reference/gateway-api/telemetry/)。网关 RPC 的请求和响应共用 `v1/gateway/rpc`。以独立客户端和连接身份、实际方向、设备、请求 ID、不同的请求与响应结构、操作记录及实际作用次数相互核对。禁止把发布者自己的回送、旧保留消息、重复 ID 或其他设备回复当作新的成功。无法确定来源就拒绝。不能改用 MQTT 5 的 No Local 改变产品 3.1.1 合同。
- **只认真实确认。** 按 [MQTT 3.1.1](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html) 分别关联 lane、连接代次、方向、未完成 Packet ID、原始 PUBLISH 与 Broker 的 PUBACK，后续合法复用 ID 须有上一次完成边界。Broker 到达与代理放行分别计时。只延迟登记慢端。拒绝跨连接借用、截断、重复消费、伪造确认、无足够客户端与少测有效窗口。不能将入队、订阅者确认或主动关停代替原始确认。
- **按缺口选工具。** [Paho manual_ack](https://eclipse.dev/paho/files/paho.mqtt.python/html/client.html) 控制订阅端接收后的确认。[Toxiproxy](https://github.com/Shopify/toxiproxy) 可做连接级故障。二者都不能直接证明选定生产者连接上的某一真实 PUBACK 被准确扣留。此处才允许按帧进行有限观察，优先验证现成解码器能否借用或有界读取数据、保持原有字节和时间语义。不得由中继建立替身会话或重编码转发。

## Rust crate 选型复核

以下记录 2026-12-15 的候选调研和后续在独立验证进程中的选择。产品依赖保持原有边界。可复核 `https://crates.io/api/v1/crates/{crate}/{version}` 中的来源、发布时间、撤回标记和校验值。运行版本依受控的 Cargo 解析结果、原件及镜像决定。

| 候选与定位 | 成熟性与取舍 |
|---|---|
| [paho-mqtt](https://docs.rs/paho-mqtt/latest/paho_mqtt/) 0.14.1，EPL-2.0 | Eclipse Paho Rust 项目绑定 Paho C。适合作为独立通用客户端，需核实 C 库构建方式、TLS 依赖、平台可用性和加载身份。已有官方命令能提供全部事实时不新增绑定。客户端 API 无法替代透明中继 |
| [mqtt-proto](https://github.com/akasamq/mqtt-proto) 0.4.0，MIT 与 [mqttrs](https://docs.rs/crate/mqttrs/0.4.1) 0.4.1，Apache-2.0 | 前者有独立 MQTT 3.1.1 解码路径，2026-04 有发行。后者支持借用输入，所查版本发行于 2021-05，须特别审查维护和缺陷响应。均为社区工具。[独立观察器](../../ng-gateway-xtask/peers/src/mqtt/frame.rs) 采用前者解析有界完整帧，转发时保留原字节。以分片、合帧、截断、重连及 ACK 时间为回归条件，另验复制、分配和延迟 |
| [ntex-mqtt](https://github.com/ntex-rs/ntex-mqtt) 10.0.2，MIT 或 Apache-2.0 与 [mqttbytes](https://github.com/bytebeamio/rumqtt) 0.6.0，Apache-2.0 | 前者是完整客户端与服务端框架，单纯观察 ACK 不需再引入一套服务框架。后者属 rumqtt 生态，与产品 [rumqttc-v4-next](https://docs.rs/crate/rumqttc-v4-next/latest) 存在同源风险，未经源码谱系核验不能用作唯一独立判断 |
| [open62541 Rust](https://docs.rs/open62541/latest/open62541/) 0.12.1，MPL-2.0 | 可评估作为独立原生参考客户端。其底层仍是 open62541 C 库。先确认 API 可提供原始服务结果、时间和故障事实，不同时引入两个同源包装计作两项独立对照 |
| [tokio-modbus](https://docs.rs/tokio-modbus/latest/tokio_modbus/server/) 0.17.0、[dnp3](https://github.com/stepfunc/dnp3/blob/1.7.0/LICENSE.txt) 1.7.0、[rdkafka](https://docs.rs/rdkafka/latest/rdkafka/) 0.39.0、[slmp](https://github.com/DigitalServo/slmp-rs) 0.1.23 | 前三者属于产品所用实现，功能成熟也不能给自己作唯一对照。dnp3 固定版带专门许可，核实适用授权。slmp 是客户端，不能替代 MC 从站。不得因 crates.io 同名检索无结果就认定别的语言没有实现 |

引入或替换前须核对维护主体与发布权限、仓库是否归档、固定版本的发布历史、测试及互操作范围、[RustSec](https://rustsec.org/advisories/) 与上游公告、许可与分发条件、MSRV、特性和传递依赖、FFI 实体与准确目标平台。记录该版本为何满足当前角色以及拒绝替代方案的原因。下载量、星数、同名包和自报版本都不能代替这些证据。外部实现与产品依赖图隔离，执行 AR001，禁止为引库放松架构规则。

## 证据与退出条件

1. 从受控任务与声明独立列出必须出现的角色、场景、操作和预期。沿用 [运行环境](../../ng-gateway-xtask/src/verify/peers/runtime/mod.rs)、[Broker](../../ng-gateway-xtask/src/verify/kafka/mod.rs) 与 [System](../../ng-gateway-xtask/src/verify/system/mod.rs) 的职责。只在边界反序列化，关键角色、来源、端点、计数与终态均用领域类型。结果只能上报事实，不能修改验收策略。
2. 逐件绑定批次、平台、源提交、包与镜像摘要、平台 manifest、工具链、受控补丁、实际加载的文件或模块、进程和容器身份、端点、请求与原始观察、终态及清理。第三方镜像内部解释器与本仓脚本分开披露。不得要求从已删原件恢复原始流量。完整原件在回收前复核，按[构建产物规则](../architecture/build-artifacts.md)保留精简结论和可复算事实。
3. 使用隔离网络、临时配置及只属于本次的测试身份。按角色限制并发、时间、字节和连接。覆盖成功、拒绝、取消、超时和异常退出，先回收进程及容器再释放临时资源。缺原件、错作用域、借用旧端点、错误模块、缺加载证据、核心回调 Python、以代理冒充服务或修改结果和外层散列均须被相应复核路径拒绝。
4. 实现与资格分开确认。先运行改变结论的最短正负例。正式批次按原测量与热状态约束核对相同角色、输入、版本及故障策略。更换对端后只复核受影响证据，禁止跨批拼接、选样、临时换库、降低阈值或原样重跑。所有例外有出处、实际能力边界和替换条件，所有必需场景有独立事实后方可签收。
