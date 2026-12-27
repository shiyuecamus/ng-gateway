# ng-gateway-bench

该工具测量 Modbus / OPC UA 的本地采集，以及经过真实宿主权限、类型校验、持久审计和协议驱动的控制链路。场景 7、8 都通过宿主 API，已删除绕过宿主的裸驱动写入路径。

## 整机验证的离线输入

`gateway_workload --request <请求文件> --out-dir <新目录>` 只生成点表。请求包含 `schema_version` 为 1 和非空的 `inputs` 数组。每个输入只能出现一次。稠密表使用 `{"kind":"dense","points":10000}`，点数限 1、100、1,000、10,000、100,000。命名单点和双设备快照分别使用 `{"kind":"named_single"}` 与 `{"kind":"snapshot"}`。程序拒绝附加字段和已存在的输出目录。

完整批次含 16 份工作簿、111,202 行点数据。10 万点分入 10 个通道。同一轮的双方使用同一批只读文件，各自独立导入和采样。xtask 从 Cargo 事件选择 Release 的 Modbus 制品，核对每个文件的摘要、六个 ZIP 成员、设备、地址与物理行序。构建、写盘、解压复核和导入确认都在预热与采样窗口之前结束。工作簿生成耗时单独测量。

Modbus 与 OPC UA 各自构建并测试全部二进制目标。正式输入和 `sdk_mapping_profile` 只使用 Modbus 图。日常模拟点表继续使用 `gen_point_tables`。

## 场景与结果

| 场景 | 本地采集负载 | 控制 |
|---|---|---|
| 1–3 | 1 / 5 / 10 个通道，每通道 10 设备，每设备 1000 点，周期 1000 ms | 无 |
| 4–6 | 1 / 5 / 10 个通道，每通道 1 设备，每设备 1000 点，周期 100 ms | 无 |
| 7 | 10 通道 × 10 设备 × 1000 点，周期 1000 ms | 真实宿主 API |
| 8 | 无本地采集连接 | 真实宿主 API |

登记耗时和持久结果耗时分别统计。Registered 不算执行成功；ServiceAccepted、PartialServiceAccepted、ProtocolSucceeded、ProtocolRejected、Indeterminate 等分别计数。观察超时不改写宿主持久状态，不自动重发命令。服务接受不代表现场值已到位。

CPU/RSS/网络统计针对本地 benchmark 进程所在机器，采样窗口由 duration-secs 决定；网络是整机网卡统计。场景 7 的采集连接会保留到控制工作负载结束，不能用本地资源摘要替代宿主或目标硬件的容量验收。

## 采集示例

端点必须明确提供；工具没有默认实机地址。以下端口仅为本地已准备的测试对端示例：

```bash
cargo run --release -p ng-gateway-bench --bin ng-gateway-bench -- \
  --protocol modbus --scenario 3 \
  --modbus-host 127.0.0.1 --modbus-port 1502 \
  --warmup-secs 5 --duration-secs 20

cargo run --release -p ng-gateway-bench --bin ng-gateway-bench \
  --no-default-features --features opcua -- \
  --protocol opcua --scenario 3 \
  --opcua-endpoint opc.tcp://127.0.0.1:4840 \
  --opcua-namespace-uri urn:local-test:process \
  --opcua-node-id-start 1002
```

OPC UA 必须提供设备实际 NamespaceArray 中的 URI。不能把 `ns=3` 当成稳定身份；本地采集生成 `nsu=<URI>;i=<numeric-id>`。两种驱动的 C ABI 导出符号相同，因此一个二进制只启用一个驱动 feature。

Modbus Float32 每点占两个 Holding Registers；默认地址依次为 0、2、4。需要时使用 `--modbus-address-base`、`--modbus-address-step`、`--modbus-slave-id`、`--modbus-slave-id-max` 和 `--modbus-tcp-pool-size` 指定实际模型。不存在的地址或设备不应被统计成成功采集。

## 宿主控制示例

宿主必须已配置目标可写点、验证物理身份和访问路径，并给测试用户对应写入及查询权限。点位 ID、值、API 地址和账号必须明确给出；不能从设备编号和点名猜测目标。

```bash
cargo run --release -p ng-gateway-bench --bin ng-gateway-bench -- \
  --scenario 8 \
  --api-base-url http://127.0.0.1:5678 \
  --api-username "$BENCH_USER" --api-password "$BENCH_PASSWORD" \
  --control-target 1/7/17@1,2/9/81@3 --control-value-json true \
  --control-iterations 100 --control-timeout-ms 3000 \
  --control-observe-timeout-ms 10000 --control-poll-ms 100
```

该示例会向指定点位发出真实写入，示例 ID 必须替换为已核实的测试点。配置多个点时，值必须对每个点都合法。INT128 使用 JSON 十进制字符串，例如 `--control-value-json '"170141183460469231731687303715884105727"'`，不能通过浮点数中转。

场景 7 使用相同控制参数，并另行提供本地采集的协议端点。每一次有意执行产生新的业务幂等键；对单次请求的确认与查询始终保留原键和操作 ID。工具不把 MQTT packet ID 或任意传输序号作为业务身份。

`--all-scenarios` 表示完整运行 1–8，因此需要同时提供采集及控制参数；缺少参数会明确失败，不静默跳过控制场景。

| 参数 | 含义 | 缺省 |
|---|---|---|
| `--control-target` | 已核对的通道 ID/设备 ID/点位 ID@生效版本，可重复指定或逗号分隔 | 必填 |
| `--control-value-json` | 本次测试的明确 JSON 值 | 必填 |
| `--control-iterations` | 顺序执行的操作次数 | 100 |
| `--control-timeout-ms` | 宿主单个操作的绝对执行预算 | 3000 |
| `--control-observe-timeout-ms` | HTTP 登记与持久结果观察预算 | 10000 |
| `--control-poll-ms` | 未终结操作的查询间隔 | 100 |

API 使用现有 `/api/auth/login` 获取 Bearer token，`POST /api/control/operations` 按目标、修订和幂等键登记写点请求，`GET /api/control/operations/{operationId}` 查询。观察失败与协议失败分别展示；不得把 HTTP 200 或登记回执统计为现场执行成功。

## 点位表生成

```bash
cargo run --release -p ng-gateway-bench --bin gen_point_tables -- \
  --all --out-dir generated --locale zh-CN

cargo run --release -p ng-gateway-bench --bin gen_point_tables \
  --no-default-features --features opcua -- \
  --all --out-dir generated --locale zh-CN \
  --opcua-namespace-uri urn:local-test:process
```

生成器不连接现场。OPC UA 表格也要求显式 URI，旧的固定 namespace index 输入不再接受。

## 本轮破坏式迁移

删除 `--downlink-*`、`--api-device-id-*`、`--api-point-key-prefix`、`--api-points-per-device` 和 `--api-downlink-*`。不保留别名或转发包装。所有控制改用明确点 ID 和宿主持久操作结果；旧版将 HTTP 成功等同控制成功的统计不能与新版混用。
