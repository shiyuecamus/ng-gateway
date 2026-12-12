# Phase-01 执行与验收

[完成条件](exit-criteria.md)规定必须同时满足的六项要求。[阶段技术计划](../../docs/architecture-refactor/phases/phase-01-engineering-foundation.md)和[平台与发行范围](release/platform-and-release-scope.md)继续适用。改动、回归和修复直接在主仓及其 UI 子模块进行。构建目录和证据留存见 [构建目录与证据](build-artifacts.md)，编译复用仓库根 `target/`。

[ledger.json](ledger.json)登记工作包、来源定义和调用方、规则、不变量及当前未决项。最终检查只要求批准的 P01 工作包及已签收的产品版本设计。记录性的工作行供追踪。四平台整机矩阵和专项 CI 按发行手册移交，四个公开 crate、双 Linux 参考宿主和匿名安装仍在本阶段。

## 正常入口

P01 的全特性 Release 包含嵌入式 UI 测试。先从本次 UI 源码构建并验证制品，再将同一棵制品树传给正式入口。

```bash
pnpm --dir ng-gateway-ui run build:antd
cargo xtask stage-ui --dist-dir ng-gateway-ui/apps/web-antd/dist --out-dir target/e2e-ui
cargo xtask verify-ui --dir target/e2e-ui
export NG_UI_ARTIFACT_STORE="$PWD/target/e2e-ui"
export NG_UI_ARTIFACT_TREE="$(cat "$NG_UI_ARTIFACT_STORE/CURRENT")"
```

```bash
cargo xtask architecture check --format json
cargo xtask architecture audit-functions --format json --require-reviewed
cargo xtask contracts check
cargo xtask config check
cargo xtask schema verify
cargo xtask system verify --phase P01
cargo xtask performance run --phase P01
```

```bash
python3.13 -B ng-gateway-xtask/verification/check.py --verify-bindings --verify-evidence
python3.13 -B ng-gateway-xtask/verification/check.py --require-complete
```

`--verify-bindings` 核对主仓的来源定义、唯一调用锚点和退役路径。`--verify-evidence` 复核当前结果。`--run` 执行七个正常入口并更新标准 Cargo 目标目录中的当前摘要。`--require-complete` 检查完整退出条件。要求实际正常入口的外层退出码、覆盖和当前输入一致。单个 worker 或已登记的局部用例通过后，完整覆盖仍可保持开放。

P01 从共享 Release 的 SDK 特性和构建身份选择十四个原生模块。Cargo 中间文件复用主仓缓存，宿主可执行文件、xtask 和已选动态库保存在本轮收据目录。Libtest 从当前运行的 `CARGO_BIN_EXE_*` 读取程序位置。独立重放从同一 Cargo 制品事件还原该绑定。

最终检查逐项核对 20 个来源、32 条规则和 15 条不变量的已验证结果。公开验收核对四包 checksum、不可变 OCI 索引与两个 Linux 清单摘要，以及同一参考宿主上仓外南北向工程的匿名构建、安装、业务、同库重启和回退。

P01 的公开 0.2.0 南、北向示例在冻结提交中直接依赖 `serde = "=1.0.229"`。该版本被 crates.io 撤回后，两份冻结清单从空缓存运行 `cargo generate-lockfile` 均退出 101。经批准的[仓外消费者清单](release/p01-consumers)使用 `serde = "1.0.229"`。验收器逐项比对两份 TOML，只允许这一项依赖范围变化。示例 Rust 源码和四个公开包继续使用冻结版本。每个平台和角色分别记录冻结输入、实际构建输入、新锁文件、解析到的 serde 版本与 checksum。

## 可重跑的输入

- [独立规则用例](fixture-cases.json)保留原生文件名。[语义查询](architecture/semantic-queries.json)使用仓库相对文件名和字节范围。语义采集使用[独立锁定的分析器](../semantic)和[采集命令](architecture/capture_semantic.py)。
- [Native 审查](architecture/native-boundary-reviews.json)登记当前源码、ABI 和精确 Cargo 用例。接受项需要相同工具链及当前制品上的实际测试，宏展开使用当前编译上下文。[C/Rust 布局验证](../tests/sdk_abi_layout.py)读取本次 Cargo 制品事件，编译并比较公开结构的布局。
- 正常入口会为测试代码中的原生宏采集测试配置下的编译展开，并复用同一份 Release 已执行的具名用例。函数所有权复核按调用位置核对编译器实际选中的 crate 和定义。当前结果摘要分别列出 FD001、FD004、FD005、RS007 的审查计数与用例资格。[测试宏采集](architecture/capture_native_test_macros.py) · [实际调用校验](architecture/capture_semantic.py)
- [配置](contracts/config_check.py)、[Schema](contracts/schema-cases.json)、[Contracts](contracts/contract-cases.json)、[工程基础 System](system/system-current-cases.json)和[生命周期 System](system/lifecycle-cases.json)从正常入口校验。Schema 到 TypeScript 的方向性生成使用[仓库内锁定的工具](contracts/page_contract_codegen.py)。
- [性能合同](performance/workloads.json)登记可从 Git 重建的基线、观察器和 10 类原有负载。每个适用组合至少五对真实结果。吞吐保留 95% 为硬要求，零规则 Modbus ingress p99 比值 1.10 为优化目标。主仓测量 Release 使用[原位观测](../../ng-gateway-core/src/performance_observer.rs)，[基线脚本](performance/stage_observer.py)在登记的临时 Git 基线接入对应代码。[工作簿驱动](performance/admit-workbooks.mjs)可执行准入或单次窗口。
  Linux 配对采集在线 CPU 的内核 `thermal_throttle` 次数和累计时间。运行器须可读取这些计数，每对仍要求两侧各有完整且一致的起止热观测。
- [零规则 Modbus 对照](performance/observe_zero_rules.py)在隔离的 Git 基线和主仓上交错采集实际入口窗口。设置 `NG_GATEWAY_P01_MODBUS_REFERENCE_PEER` 和 `NG__GENERAL__ENGINEERING__VALIDATOR_PATH` 后，正式性能入口以登记的三个点位规模和每组五对运行。原始采样包含批次标识、采集结果、同步宿主分配、覆盖遍历、C ABI 点位键复制、原生镜像和样本留存。`--help` 提供单项诊断参数。
  100,000 点使用批准 P00 Git 提交及[两文件取消路径修正](performance/baseline-zero-rules-cancellation.patch)。其余零规则规模沿用原 P00。每档记录实际基线源码与制品身份。固定变更的对照差异和未决项见 D3 台账。
- [公开发行手册](../../deploy/sdk-release-and-platform-validation.md)记录四包发行顺序、双 Linux OCI 和仓外消费者的真实构建、安装、重启与回退步骤。
- [SDK 隔离发行排练](release/sdk_staging.py)读取 `cargo package` 的四个归档。它用空 Cargo 缓存构建[独立南北向工程](../tests/fixtures/policy/AR005/sdk_installation)，通过普通探测和安装接口执行 Modbus 读写、MQTT PUBACK、同库重启及幂等回放。`--help` 列出本地 Release 宿主、独立对端、XML 校验工具和 Mosquitto digest 参数。
- [双 Linux 参考镜像排练](../tests/sdk_reference_oci.py)按本地 OCI 索引 digest 验证、启动两种宿主，安装对应平台的独立扩展，并从安装前备份恢复匹配的 SQLite 安装。`--help` 列出 OCI 归档、两组扩展制品和独立对端参数。

当前校验结果归入标准 `target`。SQLite、对端和仓外安装按用例使用各自的临时输入。保留当前结果摘要和可重跑的源码、固定输入及锁文件。收到真实失败后直接定位相关代码并重跑受影响入口。

## P03 固定变更续跑

当正式 P03 外层只因 1,000 点／每批变化 100 点的基线采集故障退红，可用 `NG_GATEWAY_P03_RESUME_FROM` 指向原正式收据目录，其中保留 `terminal.json`、`outer-command-terminal.json` 和 `workspace-inputs.json`。为续跑设置新的 `NG_GATEWAY_P01_CURRENT_WORKER_ROOT`，执行 `cargo xtask performance run --phase P03`。

入口重新核对主仓、UI、锁文件、工具链、原外层、所有原始收据和实际制品。其他已完成负载继续由原始证据重放验收。1,000/100 使用原基线、候选和独立对端，从头取得五个新的交错配对。正式口径继续要求宿主提交至少保留 95%，独立 MQTT 确认按登记的 0.3.0 容差独立判定。原外层状态和全部原始窗口留在原路径，续跑另存收据及索引。


## P05 与 P06

`cargo xtask system verify --phase P05` 校验采集、状态、代际与逐样本交接，实际加载十个驱动与四个插件的 C 工厂，并用仓外动态库校验三个属性命名空间。十驱动使用独立协议服务、厂商手册夹具或真实浏览器连接，逐项记录用例与制品摘要。P06 的同一入口运行真实网关和浏览器，检查 ACK 对服务端游标的影响，以及 Kafka、Pulsar、ThingsBoard/MQTT 和 OPC UA Server 的对端读回。运行摘要分别记录组件用例和外部链路；缺失工具、跳过用例、源或制品变化均不能签收。

SDK 0.4.0 / ABI v3 的驱动通过 `RuntimePoint::snapshot_scope()` 声明固定命名空间，构建 `CollectionPlan` 时使点类型与作用域一致。自定义驱动可将 `PlanLayout` 用于分配前计费，编译后的租约跟随真实在途句柄。二进制子视图在进入状态前经 `BinaryValue::from(&bytes[..])` 取得完整 backing。北向插件从 `DeliveryRequest.data.view()` 读取借用样本，在实际编码器处写出。监控客户端先验证并应用当前订阅的整个 batch，再发送对应 ACK。

独立 C 对端可用 `python3.13 -B ng-gateway-xtask/tests/build_reference_peers.py --output target/reference-peers` 构建。该命令构建固定版本的 libmodbus、lib60870、OpenDNP3、Snap7、libplctag 和 libIEC61850 对端。Linux 需安装 bsdtar 或 7z 读取 Snap7 源归档。XSD 校验器使用仓库的 `scripts/build-xsd-validator.py`。浏览器的独立 Python 客户端需要 `asyncua==1.1.5` 和 UI 夹具中的 `broker-time-requirements.txt`，可安装到 `target/reference-peers/python` 或通过 `NG_TIME_BROKER_PYTHON` 指定。Docker 只需能够启动固定摘要的本机回环对端。

`cargo xtask performance run --phase P05` 和 `--phase P06` 分别验证准确的工作负载、轮次和指标。运行前将 `NG_GATEWAY_P01_MODBUS_REFERENCE_PEER` 与 `NG__GENERAL__ENGINEERING__VALIDATOR_PATH` 指向上述已构建的可执行文件。局部 Release 测量和配对宿主测量在摘要中分别列出。工作区与 UI 的实际文件内容、当前锁文件、编译器及被测制品参与身份校验。

状态与监控的计量分别记录实际位图访问数、同步读取分配器的请求与字节数、不可变版本头租约以及子进程的 CPU 和峰值 RSS。版本头的字节数仅覆盖该项租约，页和变长值的持有期由原始配额及释放用例核对。映射测量将编译事件绑定到实际使用的计划。候选宿主通过 `NG_GATEWAY_MAPPING_DELIVERY_TRACE` 在已承诺的采集版本、每个 sink 入账和 Native 投递选择三个位置记录点身份、两个修订、来源代际与时间证据。记录使用有界行缓冲，进程正常退出后写盘。每次提交的物理采集都须覆盖工作簿的全部寄存器；每个送入编码器的有序分片都须在独立 Kafka 分区逐点对应。逐点 latest 合并只在同代际、同一点有实际后继修订且最终值已读回时计入。已入账的旧值还须有该 sink 的实际替代记录。每种映射配置都须至少读回一个完整物理版本。摘要分别列出源端合并、sink 合并、经新鲜度通知确认的最后物理值以及完整版本数。吞吐只计测量窗口中真正到达 Kafka 的物理点。

采集结束时，两种被测宿主使用相同的独立 Modbus 扫读边界。夹具放行一整轮实际请求，在下一轮的首条请求到达现场对端前封住输入。仍处于有效订阅的 sink 须完成该轮的编码和 Broker 确认，然后夹具才禁用通道或切换映射配置。验收回读原始 Modbus 请求序号、寄存器范围和对应的 Kafka 分区记录。候选端还须对上采集 owner 的最后发布时间。

P06 系统门禁另在隔离 Kafka 已确认首条记录后暂停该容器，保持真实 Modbus 对端继续完成 12 次扫读，再恢复 Broker。该用例必须观测到实际修订合并、两个映射配置的完整批次，以及每个点最终值的独立读回。

P05 原始 P00 在 100,000 点、每批变更 1 点和 100 点的两次首轮均在采样后因停机超时被强制结束。经批准的[固定变更基线](performance/p05-fixed-dirty-cancellation.json)在这两档使用相同 Git 基线、既有 dirty 观测器及已固定摘要的两文件取消修正。收据按坐标标明实际比较的源码、补丁和宿主／插件制品，回放时从 Git 重新构造并核对。每档仍要求五对正常退出、热状态匹配的结果，分别判定宿主提交与独立 MQTT 确认的吞吐。

采集准备验收在断开旧 Modbus 连接时停止接收 TCP 握手，等真实对端报告旧连接退役并记录阶段后，再开放同一端口。冻结基线和候选共用该夹具。回放从独立对端的读取序号核对一次断开与一次恢复，并按实际配置和会话代际判定各阶段编译次数。

零规则 10,000 点的冻结 P00 若在有效物理采集后由于停机超时被 SIGKILL，P01、P05、P06 可各对该坐标重新测量一次完整的五对。运行器复核失败的原始制品、运行终态、独立对端及采集进度，并保留原轮次。新一轮使用原 Git 基线、相同制品与负载，按原顺序交错测量。回放复核所有原轮次、两轮的时序以及新一轮的吞吐。候选失败和其他故障直接导致对应门禁失败。

冻结 P00 的固定变更 1,000 点／每批 100 点窗口若在真实采集中发生失败或超时，P01、P05 需核验原始采集计数、网关和独立对端的正常退出，并从实际有效候选确认该对才可补测。补测重做这一对的两侧，使用原制品、负载和顺序。原窗口与完整的新轮次均保留，候选失败仍使门禁失败。
