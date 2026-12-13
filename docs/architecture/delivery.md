# 投递、编码和实时监控

[投递调度](../../ng-gateway-core/src/northward/latest_delivery.rs) 分别保存各目的端的接纳、代际、重试与完成事实。单个慢目的端不能阻塞正常目的端。旧会话的迟到确认不得推进新代际。共享不可变样本，分别计算每个目标的载荷上限和在途责任。

[编译编码器](../../ng-gateway-northward-codec/src/payload/compiled.rs) 在配置激活时编译映射。借用的 Native 帧只在约定持有期内有效。发送前超限与已经向外部提交的失败必须区分。映射恢复测试核对真实 Kafka 分区记录、物理采集轮次及同点替换关系。

[监控订阅](../../ng-gateway-web/src/api/boot/ws/monitor.rs) 按权限投影共享序列化内容。客户端完整应用一批更新后才确认，服务端仅接受当前订阅的有效 ACK。缺失历史版本时恢复完整快照。权限撤回和拓扑切换均需要重新核验。

运行 `cargo xtask verify system --suite delivery` 时，必须取得浏览器游标、Kafka、Pulsar、OPC UA Server、ThingsBoard/MQTT 和映射停顿恢复的独立结果。
