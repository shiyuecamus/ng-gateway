# 采集、状态和快照

[采集计划](../../ng-gateway-core/src/collection/plan.rs) 绑定有效配置、会话和驱动能力。相同有效输入复用编译计划，失效后重新准入。原计划的实际持有者保留原始租约，直到最后的在途使用结束。稳定采集不需要测量专用互斥锁。

[采集入口](../../ng-gateway-core/src/southward/ingress/collection.rs) 验证批次身份、覆盖范围和截止时间。缺失、不可用、旧代际和超时分别处理。点值、质量、来源时间与接纳时间保留独立事实。命名空间由 SDK 点位声明决定。

[状态存储](../../ng-gateway-core/src/southward/state/mod.rs) 在最终授权检查前完成可能失败的分配，原子发布整批版本。读者保留旧版本时仍计入实际内存。逐样本观察队列与面向最新值的 dirty 通知有不同语义。前者需要覆盖和缺口证据，后者允许同代际同点的后续状态替代。

运行 `cargo xtask verify system --suite collection`。除编译用例外，必须核对十种驱动、实际原生安装、独立协议读回和外部驱动属性作用域。
