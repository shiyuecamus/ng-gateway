# 发行与性能资格

## 独立协议对端

南向十种驱动和北向四种插件按[独立协议对端规范](independent-protocol-peers.md)选型与签收。正常路径优先真实服务、固定镜像与成熟的独立库，语言不限。自写逻辑限有证据的能力缺口，故障注入与协议实现分开。必须核实实际加载的底层实现和真实读回。同源回归、代理生成的成功应答和仅有手册夹具的结果不能单独证明真实互操作。软件实验、平台能力与硬件认证分别报告。

## 打包输入

用 `cargo xtask build --profile release --no-deploy --cohort-path-file <新路径>` 确定本次完整构建的不可变目录，再用 `cargo xtask package stage --kind full --cohort <该目录> --target <目标三元组> --output <新目录>` 一次装配 15 件产品制品与目标 XSD 后端。SDK 参考镜像的构建加 `--sdk-reference`，暂存使用 `--kind sdk-reference --sdk-version <清单版本>`，仅装入宿主、Modbus 驱动和 ThingsBoard 插件。两类载荷分别核对包名、文件、UI、锁和编译目标。

单独准备验证环境时使用 `cargo xtask package xsd --target <目标三元组> --output <校验器目录>`。交叉构建必须显式指定 `--cmake-toolchain` 并在相同摘要的目标制品上完成实测。[四平台验收](../../deploy/sdk-release-and-platform-validation.md#四平台完整验收)记录运行环境与私有安装要求。

## SDK 和整机

`cargo xtask sdk check` 校验四包依赖、ABI 常量、三个消费者模板和发行文档。`sdk stage` 执行本地隔离 registry 排练。`sdk verify` 使用 `--local-archive` 时检查双 Linux 本机 OCI 归档，省略该参数时按公开索引重新消费。公开上传须独立取得发布授权。参考 [发行手册](../../deploy/sdk-release-and-platform-validation.md)。

已发布 SDK 0.4.0、主仓 `4f4fe189864a3f300c7c95cf885387340d4a6014` 与 UI `32d796a7b2d1f9f26a8d235fb04e4ce33a7ad755` 使用 ABI v3。OCI index 为 `sha256:8b959b92d7a5181dd4305805cf536f357d06ef076e3e92716bc276894e7eb5e4`。此版本 README 的旧入口说明已在后续源码中更正。公开制品不可覆写，0.5.0 资格单独核验。

| 0.4.0 制品 | SHA-256 或 OCI digest |
|---|---|
| ng-gateway-error | `46f3ad0c14b758e9693f26f01bfa144974ccb00b83e7db9d8cae5e293c3b90a8` |
| ng-gateway-models | `ffad9f8bf1f93316553292dfedc89fe84b6f63cf88984546730f2c3156fa9218` |
| ng-gateway-plugin-wire | `75f47edf117d0bd3254728a397f73e2b4a6454fe548a8405cbf576fee97828fc` |
| ng-gateway-sdk | `02f102a703c3ba0b1d4056ce73159d029bfa01ae751b50a7b92582e43a8607fd` |
| linux/amd64 | `sha256:4435a5fa193871d53337df670c9f53f08eb12dc4acfd0310f11aaebef0d5d27f` |
| linux/arm64 | `sha256:d4d6ff91165725911156549c908626ef2d1c1de30cc517a13a55f2f98561d5b6` |

SDK 验收要求匿名空缓存、双平台安装、实际收发、同库重启和匹配快照回退。Linux 与 macOS 的 ARM64 和 x86_64 整机矩阵、升级顺序、产品渠道和硬件容量认证独立签收。SDK 交付不授权整机发布。

## 性能

正式负载见 [测量合同](../../ng-gateway-xtask/verification/performance/workloads.json)。至少五对有效窗口，同一机器、工具链、优化配置、预热时间、对端和输入规模。原始采样计算吞吐、延迟和资源。常规吞吐下限 95%，零规则 ingress p99 比值 1.10 为优化目标。宿主接纳和 Broker 确认分别核验。

历史对照提交为主仓 `4a60f565`、UI `e8791646`、原产品 `f96e681e` 和工具 `51944fdf`。通过冻结工具树核验补丁对象及输入，缺少对象直接报告。仅基础与生命周期套件的固定变化 10,000/1、100,000/1、100,000/100 三档在历史上分别取得 3、1、0 个有效配对。当次只报告五轮候选读数，不计算跨版本比值。采集套件独立执行全量配对。10,000/100 没有候选单侧例外。只有冻结对照出现已登记的输入丢失，且进程、物理对端、两次采集计数和中继退出均有证据时，才允许按原顺序替换整对。保留每个被排除的窗口，同一批次最多替换五对。历史 0.3.0 的独立 MQTT 容差只适用于登记的 1,000/100 坐标。新版本不能继承。

`components` 验证状态、编码、投递和监控的 37 个坐标，每个执行五轮。复核基于每轮实测值、进程 CPU 和 RSS，使用 `measurement` profile。`gateway` 验证真实整机及配对结果。测量构建显式启用 `ng_measurement`，使用独立 profile，生产发行只取普通 Release 制品。任何缺少读回、错误身份、资源未退役或未匹配热状态的窗口不能记为通过。Mapped JSON 与 WebSocket 记录角色、规模、源码、制品、原始文件散列、进程起止和退出状态。复用同一条轨迹、更换轮次或角色都不能增加有效对数。WebSocket 的 0 订阅使用原始入口，1、32、128 订阅逐客户端核对实际接收、ACK、退订与传输回收。

### 固定变化 10,000/100 的取消等待

`foundation`、`lifecycle`、`collection` 三个套件只在 `fixed_dirty` 的 10,000 点、100 个变化点坐标使用 [独立的取消等待补丁](../../ng-gateway-xtask/verification/performance/archive/fixed-dirty-10000-100-native-wait.patch)。原始基线及观测位置保持冻结。该补丁的 SHA-256 为 `4d9e5a94b1ce4c6f8ac75e0e4dd7942119b862b646cdccdc463761fd1ecdf1ff`。三份文件的原像、后像和完整源码摘要见[对照选择](../../ng-gateway-xtask/src/verify/gateway/reference/mod.rs)。

冻结宿主与驱动镜像分别链接了等待队列。共享外部 Tokio 取消令牌时，跨镜像竞争可能让等待者无法被另一镜像唤醒。此时物理读取会在冻结信号之前停止。修正后仅宿主在原令牌上等待，原生采集调用等待同一已计费作用域的本地信号。同步撤销判断、绝对截止时间、输入、测量和停机门槛保留。

原来有采集进展但未收到冻结回包的失败窗口仍属失败。修正后每个套件从头运行至少五对热状态匹配的 AB/BA 窗口，宿主与独立 MQTT 确认保留率分别要求至少 95%。禁止套用采集套件的 100,000 点补丁、单边豁免或跨批补样。

## 历史依据

旧技术方案 SHA-256 为 `5896d5c8eef46b2080e80fc446854c78eae9070166530838b86076755f3a4907`。平台范围修订的 Git 对象为 `4f404a4b38db20b5efe4df5b2611c0d2f69ea726`，原始工具提交为 `51944fdf`。仅作为历史来源。当前验证从受控代码和实际制品重新计算。
