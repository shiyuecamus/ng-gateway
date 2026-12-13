# 部署、通信与资源设计

## 量产与启动

[工厂流程](../../deploy/linux/README.md) 将基础系统镜像、设备独有身份与首次运行分开。制备黄金镜像前清除机器身份、凭据、现场证书和安装数据。交付前检查分区、文件系统、启动介质和目标设备容量。首次启动使用受保护的身份目录，不把初始化口令写入日志、镜像或 CI。对照 [启动制品测试](../../deploy/linux/scripts/factory/tests/boot-artifact.sh) 和 [工厂状态测试](../../deploy/linux/scripts/factory/tests/factory-state.sh)，另在目标设备验证中断后恢复。

## Modbus 串口

[连接层](../../ng-gateway-southward/modbus/src/connection.rs) 拥有串口和 TCP 的实际读写边界。RTU 使用总线独占、帧间静默与有界等待。TCP 保留独立事务身份，不能沿用串口静默定时器。超时、取消和迟到响应均需核对原会话、原事务及队列剩余预算。使用独立 TCP 对端、串口桥接和真实 RS-485 设备分别验收。回环结果不能证明硬件噪声、断线或现场总线负载能力。

## 映射编码

[Mapped JSON](../../ng-gateway-northward-codec/src/mapping/mod.rs) 按目标配置和表达式绑定编译计划，在激活时检查限制，稳态消息只处理需要的输入。原始视图保持借用，输出大小由编码器计量。直接值、模板、空值、宽整数、二进制与错误传播分别验证。配置换代后必须逐点核对实际 Kafka 结果、独立对端收到的最后一个完整物理版本及仍在途的租约。

## ThingsBoard RPC

[ThingsBoard 处理器](../../ng-gateway-northward/thingsboard/src/handlers.rs) 使用 MQTT 3.1.1。平台下发需要关联请求身份、有效期、授权、实际控制结果与回复。断线、晚到完成和重复消息必须保持原请求关系。保留设备上行 RPC 的事件及路由语义。收到但未转发至设备的消息不能报告为设备操作成功。真实 Broker 见证和独立设备操作计数分别验证。

## Metrics

[指标模块](../../ng-gateway-common/src/metrics/mod.rs) 分开记录采集、队列、控制、资源限额和上下行行为。区分尝试、接纳、成功、下游确认与拒绝。标签仅使用可控集合。禁止令牌、请求正文、现场凭据和高基数逐条消息标识进入标签。Grafana 通过 [目录配置](../../deploy/compose/observability/grafana/provisioning/dashboards/dashboards.yml) 装载仪表板。内部 benchmark 计数不属于运行指标。

## 资源配额与操作台

[资源目录](../../ng-gateway-domain/src/domain/resource_quota/mod.rs) 定义资源单位及范围。容量以当前有效限制、已持有、可用、待排空及拒绝原因解释。控制面展示目标值与实际值，不能以提交配置替代运行提交。能原会话生效时保持采集，确需重连时先显示影响，由操作人确认后切换。缩容须保护已经接纳的工作及其完成责任。

## 第三方维护

[供应链核验](../../ng-gateway-xtask/src/architecture/vendor_provenance.rs) 对照 Cargo 实际解析、上游来源、归档身份和本地差异。逐包记录原始约束、保留补丁的原因、上游接替版本和独立回归。检查正常、构建和测试依赖，不按扩展名移除上游 fixture。合并或退出某个 fork 前重验编译、行为和适用性能。

## IEC 61850 现场验证

[驱动](../../ng-gateway-southward/iec61850/README.md) 使用独立 MMS、NSD、SCL 和工程材料验证。记录设备型号、固件、标准版本、网络环境、证书信任、配置输入和对端身份。连接、发现、读写、报告、续传、重连与失效路径分别记录。在额定设备上复核资源峰值、延迟、稳定性和恢复。需要现场授权的操作由现场流程控制，软件验证不能自动授予现场操作权限。
