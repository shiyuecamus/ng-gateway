# Native 安全与 ABI

SDK 当前声明 [ABI v3](../../ng-gateway-sdk/abi/ng_gateway_plugin_v3.h)。宿主和动态库核对版本、目标、角色、指纹与制品摘要。Rust 接口调整与 C ABI 变更独立判断。每次 SDK 更新须重新构建宿主、所有内置驱动和插件。

原生调用的安全说明靠近实现。每个借用范围必须说明有效期、长度、可变性与对齐。缓冲和句柄由原发行者回收。取消等待不能提前卸载镜像。释放、跨语言回调、错误码、旧代际拒绝和 panic 边界使用行为测试验证。

[源码与行为关联](../../ng-gateway-xtask/verification/architecture/native-cases.toml) 记录具名成员、原生调用范围、依赖输入和真实测试。验证器从当前 AST 计算位置，按源码所有者核对所有关联测试的实际制品与执行结果。成员缺失、位点变化、宏未解析和 ABI 输入漂移均不允许静默通过。不得仅修改预期计数来通过审查。

`cargo xtask verify abi` 从 Cargo 事件选择 SDK 库，分别编译 C11 与 Rust 程序，比较结构大小、对齐、字段偏移、状态值及诊断回调签名。动态行为仍需独立执行。仓外 `budget`、`southward`、`northward` 三个工程分别验证内存责任、南向采集和北向投递。
