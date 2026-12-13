# 应用运行与恢复

[应用组合根](../../ng-gateway-app/src/build.rs) 装配运行时与业务依赖。[进程状态](../../ng-gateway-app/src/application/process/mod.rs) 与 [统一截止时间](../../ng-gateway-app/src/application/deadline/mod.rs) 共同约束启动、就绪、停机和资源回收。启动中断须撤回已发布能力并逆序释放持有者。

运行配置使用 SQLite 的已提交事实。部署配置按启动解析器校验。已接纳操作的等待者取消不代表写者、设备操作或持久化已经取消。逐次动作发送前获得持久授权，历史授权位不可重复发放。协议控制阶段定义见 [ControlSendPhase](../../ng-gateway-models/src/control/phase.rs)。

运行 `cargo xtask verify system --suite lifecycle` 时检查实际安装、拒绝、存储恢复和资源限制。独立故障程序在就绪、读取 SQLite 后才触发中断，使用普通宿主重启并验证原库 inode、运行身份与退出事实。Linux 用户服务管理器另外验证启动通知、心跳、启动到期和停机到期。缺少真实管理器时不能签收完整生命周期。
