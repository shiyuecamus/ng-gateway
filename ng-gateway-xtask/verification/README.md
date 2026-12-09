# Phase-01 执行与验收

[完成条件](exit-criteria.md)规定必须同时满足的六项要求。[阶段技术计划](../../docs/architecture-refactor/phases/phase-01-engineering-foundation.md)和[平台与发行范围](release/platform-and-release-scope.md)继续适用。改动、回归和修复直接在主仓及其 UI 子模块进行。构建目录和证据留存见 [构建目录与证据](build-artifacts.md)，编译复用仓库根 `target/`。

[ledger.json](ledger.json)登记工作包、来源定义和调用方、规则、不变量及当前未决项。最终检查只要求批准的 P01 工作包及已签收的产品版本设计。记录性的工作行供追踪。四平台整机矩阵和专项 CI 按发行手册移交，四个公开 crate、双 Linux 参考宿主和匿名安装仍在本阶段。

## 正常入口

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

最终检查逐项核对 20 个来源、32 条规则和 15 条不变量的已验证结果。公开验收核对四包 checksum、不可变 OCI 索引与两个 Linux 清单摘要，以及同一参考宿主上仓外南北向工程的匿名构建、安装、业务、同库重启和回退。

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
