# Pulsar 6.9.1 本地协议补丁

基于 crates.io 发布包，源码提交为 [4a805ffd](https://github.com/streamnative/pulsar-rs/tree/4a805ffd0355bf685d8ed9e7228302eace9f5aa2)。包校验值、计数口径及六项上游 PR 计划见[补丁台账](../PATCH_MANIFEST.toml)。

1. **精确主题。** `build_single_topic` 和 `build_exact` 直接查找指定 Broker。仅当本地主题名以 `-partition-N` 结尾且 N 为规范化非负 `i32` 时跳过分区查询。带符号、前导零或溢出的后缀仍查询元数据。精确订阅禁用正则和定时扩分区。并发创建发生部分失败时，等待全部结果并逐个关闭已成功的订阅。
2. **压缩与批次。** Raw Snappy 在分配前核对块长度。Zstd 以已知输入长度压缩，解压先逐帧校验精确窗口，再向上取整配置解码器。四种解压输出均不得超过帧上限，每批最多 4096 条。
3. **断线回执。** Receiver 遇到 EOF 或传输错误先停止接收新注册，再将已解码回执交给本轮排队的等待者。
4. **连接和错误。** 初始握手可取消。已发布客户端的共享拨号由执行器持有，等待者离开不影响状态清理。显式使用 AWS-LC。CONNECT 和 AUTH_RESPONSE 均声明 V17，支持 `CommandAckResponse` 并保留 `supports_auth_refresh`。握手、发送和重建保留 Broker 错误类型。帧上限包含四字节长度前缀，覆盖重连。SUBSCRIBE 在登记前预检，拒绝时撤销登记。底层编解码器通过 `Codec::default()` 构造。
5. **确认与关闭。** `ack_with_response` 核对请求 ID、消费者 ID 和响应状态。`nack_with_id` 直接向控制通道提交整条重投请求。关闭后停止重订阅和授信，回收迟到的订阅。显式关闭成功后不重复发送关闭命令。
6. **协议生成。** 两份清单将 `prost`、`prost-derive`、`prost-build` 对齐到 `^0.14.4`。构建脚本只声明输入、可选的 `protobuf-src` 和标准编译步骤。

相对官方包新增 1 个文件（本文）、修改 15 个、删除 1 个（不保留包内 `Cargo.lock`）。Rust 源文件及构建脚本原始差异为 +971 / −228 行，生产逻辑为 +417 / −178 行，共 595 行，预算 600 行。
