# 独立协议对端

在仓库根目录运行命令。按用例选择运行方式。使用固定端口的客户端可连接 Compose 服务。需要启动子进程、写入标准输入或核对动态库的测试应使用本机产物。两种方式共用 [版本清单](peers.toml)、[构建配方](recipes/) 和 [原始夹具](fixtures/)。

## 用 Compose 启动服务

启动 Docker 后检查编排文件。首次运行或修改配方后重建镜像。

```bash
export CARGO_BUILD_JOBS=2
docker compose -f tools/test-peers/compose.interop.yml --profile all config --quiet
cargo xtask peers build-image
cargo xtask peers up --profile southward
cargo xtask peers status
```

宿主机通过 `127.0.0.1` 访问下表端口。服务健康检查只确认监听状态。用实际客户端核对请求和读回值，单独记录现场设备测试。

| 协议 | 参考实现 | 宿主机 TCP 端口 |
|---|---|---|
| Modbus | libmodbus | 15020 |
| IEC 104 | lib60870 | 12404 常规、12405 总召唤 |
| IEC 61850 | libIEC61850、mbedTLS | 10102 MMS 报告、10378 双向 TLS |
| OPC UA | open62541 | 14840 订阅 |
| DNP3 | OpenDNP3 | 20000 从站 |
| S7 | Snap7 | 11102 |
| EtherNet/IP | libplctag、EthernetIPSharp | 44818 CIP、44819 Logix |
| 三菱 MC | VirtualMelsecR | 15000 3E、15001 4E |

查看 `docker compose -f tools/test-peers/compose.interop.yml --profile southward logs peers` 获取容器内临时证书目录。仅在本轮隔离测试中使用这些证书。GOOSE 实时收发另需隔离的 Linux 网络接口。

将 `--profile southward` 换成 `--profile northward` 可单独启动 Mosquitto、Kafka 和 Pulsar。使用 `--profile all` 同时启动两组。北向测试应使用独立消费者核对消息内容。完成后执行 `cargo xtask peers down`。

## 为本机测试生成可执行文件

完整构建需要 CPython 3.13.13 及其开发头文件、Git、curl、C/C++ 编译器、Make、CMake、patch、pkg-config 和 OpenSSL 3 开发库。S7 在 Linux 上需要 `bsdtar`。首次运行需要下载固定版本的上游源码和工具。

以下示例仅构建 Modbus，在同一终端加载产物路径并执行一次独立测试。

```bash
peer_dir="$(mktemp -d)/peers"
python3.13 -B tools/test-peers/build.py --output "$peer_dir" modbus
. "$peer_dir/env.sh"
cargo test --locked -j 2 -p ng-driver-modbus --test reference_peer -- --ignored native_tcp_rtu
```

检查实际执行的用例数。此用例在 Linux 上还通过伪终端核对 RTU。构建其他协议时换用新的输出目录，将 `modbus` 替换为清单中的一个或多个协议名，或单独使用 `all`。脚本拒绝覆盖已有目录。产物含绝对路径，移动后需重建。

## 更新对端

- 核对上游许可、版本和摘要。按 [Python 依赖锁](locks/) 区分 MC、OPC UA 客户端、MMS 和消息客户端。open62541 的提交记录在 `peers.toml`。
- 保留原始 C 文件。按 [事件构建配方](recipes/events.py) 的先后顺序应用补丁，核对各步结果。升级后再测报告、订阅、证书信任和拒绝路径。
- 核对 S7 实际加载的动态库。EtherNet/IP 的三个 CIP 变体须与 `cip-reference.json` 一致。Logix 单独检查 `reference-manifest.json`。
- 对端缺失或摘要不符时停止测试。保留出错步骤的输出，修正输入后重跑。回到[本地测试指南](../../docs/development/testing.md)查看工作区检查。
