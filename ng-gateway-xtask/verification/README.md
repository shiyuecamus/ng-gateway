# Gateway 工程验证

[工程规范](../../docs/architecture/engineering.md) · [构建与结果留存](../../docs/architecture/build-artifacts.md) · [发行资格](../../docs/release/qualification.md) · [独立协议对端规范](../../docs/release/independent-protocol-peers.md)

## 准备

采用 `rust-toolchain.toml` 固定的编译器和 Git 记录的 UI 提交，为独立协议对端准备带开发头文件的 CPython 3.13.13，安装 Node、pnpm、Docker Compose、Helm、Ruby、CMake、Clang、jq、系统 C/C++ 工具链与 protoc。Linux 构建 IEC 61850 驱动还需要 libpcap 开发包。Debian 的隔离镜像安装 `libpcap0.8-dev`，通过 `pkg-config --exists libpcap` 确认后再进入断网执行。开发机使用仓库默认构建目录。

```bash
export CARGO_BUILD_JOBS=2
pnpm --dir ng-gateway-ui install --frozen-lockfile --ignore-scripts
pnpm --dir ng-gateway-ui run postinstall
pnpm --dir ng-gateway-ui run build:antd
cargo xtask stage-ui --dist-dir ng-gateway-ui/apps/web-antd/dist --out-dir target/e2e-ui
cargo xtask verify-ui --dir target/e2e-ui
export NG_UI_ARTIFACT_STORE="$PWD/target/e2e-ui"
export NG_UI_ARTIFACT_TREE="$(cat "$NG_UI_ARTIFACT_STORE/CURRENT")"
host="$(rustc -vV | sed -n 's/^host: //p')"
cargo xtask package xsd --target "$host" --output "target/xsd-validator/$host"
export NG__GENERAL__ENGINEERING__VALIDATOR_PATH="$PWD/target/xsd-validator/$host/xmllint"
```

`package xsd` 和 `package stage` 都会为 libxml2 设置 `-fmacro-prefix-map`。它把 XPath 诊断中的私有构建目录映射为 `.`，保留相对源文件名。请使用支持此参数的 [GCC](https://gcc.gnu.org/onlinedocs/gcc/Preprocessor-Options.html) 或 [Clang](https://clang.llvm.org/docs/ClangCommandLineReference.html)。构建清单记录映射和原生版本探测路径，工作目录含空格时仍作为一个编译参数传入。使用旧清单的环境须按上面的命令重新准备校验器。

`cargo xtask verify abi` 分别使用 Clang、C11 和所选 Rust 库验证[原生 ABI 契约](../../docs/architecture/native-abi.md)。只读核对[公开 v3 基准](architecture/native-abi-v3-lp64.json)，构建和测试不会重写批准值。当前头文件原始摘要标识构建输入。每个成员、类型、偏移、回调和状态的准入另由基准决定。

## 直接运行独立对端测试

工程和契约命令会构建并核对同一工作区的 `ng-gateway-verification-peer`，把私有副本和 SHA-256 传给 libtest。直接用 Cargo 调试配额日记、校验器故障或 Linux hostapd 时，先在仓库根目录按本次编译事件绑定该程序。以下命令使用 jq，校验器故障测试还会在各自的临时目录创建独占只读副本。

```bash
set -eo pipefail
peer="$(cargo build --locked -j 2 -p ng-gateway-verification-peer --message-format=json-render-diagnostics |
  jq -ser 'if .[-1].success then [.[] | select(.reason == "compiler-artifact" and .target.name == "ng-gateway-verification-peer" and .profile.test == false) | .executable] | if length == 1 then .[0] else error("unexpected peer count") end else error("build failed") end')"
test -x "$peer"
export NG_GATEWAY_VERIFICATION_PEER="$peer"
NG_GATEWAY_VERIFICATION_PEER_SHA256="$(shasum -a 256 "$peer" | cut -d' ' -f1)"
export NG_GATEWAY_VERIFICATION_PEER_SHA256
```

对端只读取该次测试的私有安装目录。配额检查核对数据库与启动配置的设备号和 inode。hostapd 使用 Linux 本地 Unix datagram，客户端退出后由对端向原始抽象地址再发一包，确认地址已经回收。

## 日常检查

```bash
cargo fmt --all -- --check
cargo clippy --locked -j 2 -p ng-gateway-xtask --all-targets -- -D warnings
cargo test --locked -j 2 -p ng-gateway-xtask -p ng-gateway-verification-peer
node --test ng-gateway-xtask/tests/*.mjs
cargo xtask verify contracts
cargo xtask verify schema
cargo xtask verify config
cargo xtask verify abi
cargo xtask sdk check
```

`contracts` 校验 Rust、HTTP、WebSocket 和方向性 Schema 生成的 TypeScript。`schema` 检查安装、完整性、同库恢复和查询计划。`config` 使用实际启动解析器及部署工具。它们都要求实际执行登记的测试。

## 浏览器验收

交互排查本地页面、查看布局和复现操作时优先用 Codex 内置浏览器。正式验收由 Playwright 执行并核对测试报告。Gateway 的采集、投递、完整浏览器套件和 `web-antd` 的 `test:e2e` 默认使用锁文件对应的 Chromium Headless Shell。运行时保持 `headless: true` 并省略 `channel`，指定 `chromium` 会切换到完整浏览器。

在 UI 依赖安装完成后，从主仓根目录安装一次。Linux CI 另加 `--with-deps`。缺少对应版本时安装该版本，禁止探测系统 Chrome 或自动回退。

```bash
pnpm --dir ng-gateway-ui/apps/web-antd exec playwright install --only-shell chromium
```

浏览器程序可复用 Playwright 的版本缓存。每次正式运行单独创建临时目录，隔离用户资料、下载和测试输出。每条用例使用新的非持久化 BrowserContext，不连接已有调试端口，不导入个人登录状态。通过、失败、超时或取消时只回收本次进程和临时目录。保留正式摘要，禁止按名称关闭浏览器或批量删除其他会话的文件。

局域网验收使用 `tests/e2e/offline-console.spec.ts`。夹具默认以 `filesystem` 模式启动。验证嵌入式交付时，使用同一 UI 树构建带 `ng-gateway-bin/ui-embedded` 的 Release 制品，并设置本次命令的 `NG_TEST_UI_MODE=embedded`。两个模式都核对网关实际加载的 `sourceMode` 和 `treeId`。冷启动时禁止 Service Worker 并检查外连尝试，升级用例保留真实 HTTP 缓存。

仅在明确需要系统 Chrome 兼容性验证时，使用单次命令设置 `NG_PLAYWRIGHT_CHANNEL=chrome`。下例需要已构建的 Release 制品和上文的 UI、XSD 环境。兼容性结果单独报告，不替代正式验收。不要把该变量写入 shell 配置或 CI。

```bash
NG_TEST_NATIVE_ARTIFACT_DIR="$(cargo xtask cohort-dir --profile release)" \
NG_PLAYWRIGHT_CHANNEL=chrome \
  pnpm --dir ng-gateway-ui/apps/web-antd exec playwright test tests/e2e/user-page.spec.ts
```

## 系统与性能

```bash
export NG_GATEWAY_REFERENCE_PYTHON="$(command -v python3.13)"
export NG_IEC61850_OPENSSL="$(command -v openssl)"
export NG_GATEWAY_REFERENCE_WHEELS="$PWD/target/reference-wheels"
cargo xtask verify prepare-wheels --audience browser --output "$NG_GATEWAY_REFERENCE_WHEELS"
cargo xtask verify prepare-peers --output target/reference-peers > target/reference-programs.json
export NG_GATEWAY_REFERENCE_BUILD_SHA256="$(shasum -a 256 target/reference-programs.json | cut -d ' ' -f1)"
export NG_GATEWAY_MODBUS_REFERENCE_PEER="$PWD/target/reference-peers/libmodbus-3.2.0-peer"
cargo xtask verify system --suite all
cargo xtask verify browser
cargo xtask verify performance --suite all
```

`system` 支持 `foundation`、`lifecycle`、`collection`、`delivery`。生命周期需要 Linux 用户服务管理器。在 Linux 上直接使用本机管理器。单独记录 macOS 上的资格时，执行 `cargo xtask verify job system-lifecycle -- --systemd-machine <已运行的机器名>`。在 macOS 上，干净检出可以通过 `cargo xtask verify system --suite all --systemd-machine <已运行的机器名>` 选择 OrbStack Linux 虚拟机。此路径需要 Buildx、隔离的 Linux 用户服务管理器和可执行限定命令的 Linux 用户。工具会从同一对冻结提交构建匹配架构的 Linux 宿主和校验器，再执行四条独立的服务管理用例。缺少服务、机器或制品身份会使套件失败。采集和投递使用实际网关、独立对端、浏览器及 Broker。各套件运行条件不同，不能仅按测试数量互相替代。

`prepare-peers` 为完整运行准备六类原生对端。仅跑投递时加 `--peer modbus --peer iec104`，并在准备依赖时选择 `--audience delivery`。完整清单按原件整体核对，投递只选择其中的 Modbus 与 IEC104。`prepare-wheels` 在采集与浏览器任务中还会取得 [VirtualMelsecR](https://github.com/mokouliszt/VirtualMelsecR/tree/0b0e021b95453586954c3b29f3a332366a256916) 的 MIT 许可源码及 Cython 翻译器。锁文件见 [melsec.json](system/locks/melsec.json)。工具在独立目录生成两个原生扩展，MC 子进程由 `NG_MC_REFERENCE_PYTHON` 绑定，实际加载的六个源码模块和两个扩展均需匹配。Cython 和模拟器都不随 Gateway 发布。

MC 3E、4E 的解析、读写、随机访问与响应使用 VirtualMelsecR 0.1.0。保留 SH-080008-AB 的 1E 帧、按首位地址读取字、长定时器和长计数器批读。上游按字地址解释位区首址，拒绝 LTN、LCN 批读，且随机写会逐项生效。因此对不完整写入先验证完整请求，避免部分生效。对照用 D100 写后实读、D9999 拒绝、长定时器状态位保留和关闭后连接归零。上游提供对应能力且通过同一组正负例时移除相应适配。

实际 Mosquitto 负责 MQTT 会话。独立订阅者与浏览器各自复核业务正文，两个连接的 Packet ID 分开核对。Broker 发出 PUBACK 和生产者收到 PUBACK 分别取证。该组验证 MQTT 互操作与消息内容，ThingsBoard 平台特性需要平台实例。系统投递还会暂停本次私有 Kafka，独立确认期间至少十二次完整物理扫描，恢复后逐路复核编码、分片、最后物理输入与全部寄存器的实际消费结果。

浏览器先使用同一个 Headless Shell 发现用例，再核对每个用例的文件、位置、项目、标题和 ID。发现阶段没有执行结果，执行阶段只接受一次成功。注册清单、实际目录、Playwright 结果和子进程分别核验。时间用例同时检查采样值、数据时钟、状态变化和源质量。控制回放须指向原操作，不能用一次接受请求代替最终执行证据。

时间用例的 [IEC 104 对端](../../ng-gateway-protocols/iec104/tests/fixtures/reference_peer.c) 在 `time` 模式发送带测试标志的单点报文。CP56Time2a 给出有效源时间，传送原因字节 `0x83` 的测试标志仍然有效。[驱动](../../ng-gateway-southward/iec104/src/handle/mod.rs) 保留 SIQ 原字节 `0x01`，标记 `test=true` 和 `questionable`。该用例的 Modbus 对端没有源时间或质量标志，质量为 `unknown`。[OPC UA](../../ng-gateway-northward/opcua-server/src/codec.rs) 对这两个当前值均返回 `Uncertain`，失联后返回 `BadNoCommunication`。这些预期只适用于这里选定的报文。

接收时间记录驱动何时收到观测，状态变化时间记录 [Core 提交语义变化](../../ng-gateway-core/src/southward/state/mod.rs) 的时刻。首次提交可以晚于接收。[同值重采](../../ng-gateway-core/src/southward/state/pages.rs) 保留上一次状态变化时间。当前观测的两个时钟都必须早于独立记录的失联边界。失联消息保留最后接收时间，以新状态时间作为数据时钟。

### 性能验证

`cargo xtask verify performance --suite components` 通过 Cargo 的 `measurement` 测试制品运行 Core 内两个 profiler、编码器和 Web 监控各一个 profiler。每个 profiler 每轮使用独立进程。检查 14 个采集坐标和 23 个投递坐标，每项五轮。Core 与 Modbus 动态库必须有相同的 SDK 构建身份。macOS 的 `/usr/bin/time -l` 以字节记录峰值 RSS，Linux 使用 `/usr/bin/time` 的 `%M` 并将 KiB 换算为字节。

组件回执 v3 保留每次运行的程序、命令、时钟、计时器原文和流摘要。采集额外保存有序的原生回调分配样本，回读时重建 SDK 的 TSV 字节并与原件摘要核对。旧汇总缺少这些观测，不能补入当前批次。整机回执独立核对宿主与外部确认吞吐，原始故障和批准修复各自保留坐标及适用范围。

`cargo xtask verify performance --suite gateway --comparison foundation` 仅运行指定套件。其余套件可选 `lifecycle`、`collection` 或 `delivery`。按 24、24、13、14 个坐标分别检查。每个可比坐标至少五对 AB、BA 交替的热匹配观测。采用 5 秒预热和 20 秒测量窗口，宿主和适用的外部确认吞吐保留率各不低于 95%。零规则入口 p99 比值 1.10 是优化目标，超出时记录偏差。只有基础和生命周期各三处获准的固定变化坐标按五次独立候选观测记录，不计算跨版本比值。两套件另在独立 Release 图中运行 960 次 SDK 映射迭代，复核三个阶段共 45 组分布。

真实 Broker 由锁定镜像中的 Mosquitto 提供。`ng-gateway-verification-peer` 使用 [mqtt-proto 0.4.0](https://docs.rs/crate/mqtt-proto/0.4.0) 的有界单帧解码，保留原始 PUBLISH 和 PUBACK。只在登记的慢端延迟 500 ms。每个目标分别核对连接代次、未完成标识、独立消费的正文、应用确认、队列排空和回收。排空截止之后的消息单独计数。该观测不提供 ThingsBoard 平台处理证明。

[冻结来源与统计规则](performance/workloads.json) 由验证器独立读取。历史资料可用 `cargo xtask verify replay-performance zero_rules <原始收据>` 或 `cargo xtask verify replay-performance fixed_dirty <原始目录>` 只读复盘。配对或常驻准备旧收据也可分别用 `NG_GATEWAY_MODBUS_PAIR_RECEIPT` 或 `NG_GATEWAY_COLLECTION_PREPARE_RECEIPT` 提供给明确选择了对应套件的整机诊断。任何历史回放都只输出诊断，缺少原件就拒绝。外部的旧十万点和固定变化缓存不能代替本次执行。

仅当同一持有者仍保留原始生命周期失败和全部工作目录时，才可同时指定 `NG_GATEWAY_COMPARISON_RESUME_FROM` 和 `NG_GATEWAY_CURRENT_WORKER_ROOT` 进行生命周期恢复诊断。两个目录均须在仓库 `target` 下，后者为空目录。入口会检查原始外层和工作进程、源码与工具链、实际制品、其它负载和原始失败，只允许 1,000 点中 100 点变化的原基线采集失败。恢复重测五个完整配对，保留原失败。正式作业和签收拒绝上述诊断参数。

## AP 隔离实验

在允许创建私有用户、挂载、网络和 PID 命名空间的 Linux 实验机上，用普通用户执行 `cargo xtask verify fixtures --suite ap`。需要本机 Rust、C 工具链、util-linux、Bash 和 GNU coreutils。每个场景单独运行仓库中的启动、配置、清理或自动配网脚本。命令对端只修改隔离环境中的合成无线状态。实验不会启动系统服务或操作宿主机网卡。

启动检查覆盖 41 个具名场景，分别核对 17 个正常结果和 24 个业务拒绝的原因、文件代际与服务副作用。模式检查覆盖 30 组连续状态和 44 次脚本调用。遇到超时、意外信号、调用次数或脚本摘要不符、所有者记录丢失或回收失败时，命令返回失败。该命令用于软件定向检查，正式资格由 `system-lifecycle` 汇总，不提供硬件认证。

## 独立线协议检查

运行 `cargo xtask verify fixtures --suite wire`。它在独立目录使用随夹具交付的锁，运行 Serde、JSON Schema、Ajv 和 TypeScript 正反例。两次生成的输入与输出声明必须逐字节一致，拒绝例还要逐一匹配错误文件、行、错误码和字段。此命令仅覆盖 CT007 独立夹具。管理接口声明和实际 UI 消费者由 `cargo xtask verify contracts` 检查。

## 独立架构验收

```bash
cargo xtask verify architecture --qualify
```

工程或独立架构验收首次使用空 Cargo 缓存时，在仓库根目录联网准备各自的锁和 SDK 归档依赖。采集套件同样需要最后一步。

```bash
cargo fetch --locked
cargo fetch --locked --manifest-path ng-gateway-xtask/semantic/Cargo.toml
for lock in ng-gateway-xtask/tests/fixtures/policy/*/*/Cargo.lock; do
  cargo fetch --locked --manifest-path "${lock%/*}/Cargo.toml"
done
bash scripts/fetch-sdk-archive-deps.sh
```

[Cargo 打包](https://doc.rust-lang.org/cargo/commands/cargo-package.html)会移除工作区补丁。准备脚本按规范化归档解析第三方来源，在临时目录中用同批的本地包满足 SDK 内部依赖，结束即删除。实际验收仍在新目录执行 `cargo package --locked --offline`，编译四个包并核验包内锁、校验和及 `.cargo_vcs_info.json` 的提交和路径。未提交的打包输入会阻止生成可用归档。若测试失败后又遇到装配错误，查看 `release.tests` 的用例和计数、`release.producer` 的进程终态以及 `release.assembly_failure` 的后续原因。

这条命令会重新构建并测试工作区，采集 Native 行为和 HIR 证据，检查 Clippy、UI 与契约，并执行架构和函数职责检查。它需要上述真实 UI、编译器源码、独立协议对端和容器环境。运行期间保持主仓和 UI 内容不变。结果写入 `target/architecture/current-results.json`，不能用于签收整机性能、外部系统或正式发行。

工程检查用 `cargo build --release --locked --manifest-path ng-gateway-xtask/semantic/Cargo.toml` 构建独立分析器，从 Cargo 事件核对唯一的非测试二进制、优化级别和实际程序路径。分析器在原有 750 秒内完成依赖准备和源码分析，继承调用者的单作业限制，最多使用两个 Cargo 作业。分析器的编译配置与被检查的默认、测试和宏展开上下文分别核验。缺失上下文或超时都保留失败原因。

## 完整基础验收

```bash
cargo xtask verify bindings
cargo xtask verify engineering
cargo xtask verify foundation
cargo xtask verify foundation --recheck
```

完整流程先取得同源 Release、正式 Native 测试、编译上下文和 HIR 结果，再运行 `cargo xtask verify architecture --format json` 与 `cargo xtask verify architecture --format json --require-reviewed` 等入口。独立运行架构命令时，缺少本次证明会返回非零。`bindings` 只检查源码对应关系。`engineering` 执行六项共享检查，`foundation` 包含这六项和基础整机对照。两者择一执行。`foundation --recheck` 要求当次源码、工具链和嵌入 UI 与实测一致。

Foundation 汇总 v4 只在 Performance 门禁的 `host_measurements.dirty.observations` 保存固定变化观测。复核按批准坐标区分可比配对和候选单侧窗口，重算有效轮数、吞吐与资源中位数，并核对历史失败及原始有效对。单侧坐标的两个当前比值都必须存在且为 null。原 v3 Foundation 汇总和带旧 `dirty.scales` 投影的记录不能用于当前签收。Engineering 和 Architecture 汇总仍为 v3，整机及历史回放保留各自合同。

完整基础验收、四套系统、真实整机性能及 SDK 双平台验装分别签收。公开发布需单独授权。对照缺失、未执行的测试和跳过的任务不能生成通过结论。

## 解释器隔离

先运行 `cargo xtask verify bindings` 和 `cargo xtask verify isolation`。`bindings` 的 `source_registration_only` 只证明登记、路径、声明和可静态验证的职责。工程回执 v3 还要求默认和测试两份编译上下文、独立用例与宏展开结果。普通架构与严格函数审核只共用同批观察，各自给出终态。缺少编译证据时，单独执行静态入口不会产生工程资格。

`isolation` 核对 Git 索引、实际文件、已退役入口和独立对端声明。工作流从矩阵选择客户端范围。采集使用浏览器所需的完整集合，投递只使用对应对端，生命周期不安装参考解释器。静态检查通过后，还需要同次工作流的 `isolation` 作业提供执行证据。

该作业使用[同一构建配方](isolation.Dockerfile)和相同源码、三锁、UI、XSD 原件准备两套环境。两边都从空构建目录开始，不挂载个人环境、凭据或 Docker 套接字。对照环境仅额外提供固定解释器。断网后先验证解释器探测结果，再跟踪编译和核心验证的进程树，包括启动失败的尝试。设备标签在独立的临时工位文件系统中运行。保留的协议对端按任务单独准备，不参与这两套核心环境。

两侧分别验证 `xmllint` 的源包、编译选项、许可、实际执行和校验文件。不同的私有目录可以出现在各自的构建清单中，程序 SHA-256 必须相同。配对失败时先查看报错中的任务名和两侧的结果摘要，在原件仍可读时单独核对该项。

工作流为 `plain` 和 `control` 各提供三个文件。核心观察写入 `.json`，设备标签工位写入 `.station`。宿主机从两个已退出的容器读取实际 ID、镜像、作业标签、网络与退出状态，另取核心原件、验证程序和两份输出的 SHA-256，写入 `.origin`。旧的单行镜像 ID 不能替代来源记录。两侧均齐备后执行 `verify isolation --pair <目录>`。回读按容器、环境、观察阶段与程序核对来源，允许独立过程产生相同的输出字节。

核心任务按序执行。外层耗时必须覆盖各任务实测时长之和，计算时计入 [GNU time 的百分之一秒截断](https://sources.debian.org/src/time/1.9-0.1/src/time.c/)。固定输出由实际登记项和完整结果重建。编译器事件在原件回收前与 Cargo 标准输出的相应字节区间核对，之后通过宿主机取得的原件摘要核实来源。

[设备标签场景](../../deploy/linux/scripts/factory/device-label/tests/commissioning.rs)分别报告拒绝、竞争发布、已有标签和合法端口上界。按本轮程序和 PID 关联子进程，直接从受限的测试线程记录恢复创建与等待顺序，逐项核实参数、退出和回收。两个发布者必须先后启动再等待，允许任一方获胜，但只允许一次成功。回执不记录启动器环境或标签内容。实际调用总数由场景决定。

签收作业先验证隔离回执与上游投递前的摘要一致，再复核上述事实。仅看本地文件不能证明上传来源。一个环境失败时，另一边的成功不能补足缺项。

## 分工与签收

主仓工作流把直接使用的外部动作固定到原仓提交，并在同一文件内复用 YAML 别名。更新时核实原仓 tag 或分支实际指向的提交、动作入口及输入输出。工程作业成功后由 [seal-engineering.sh](../../scripts/seal-engineering.sh) 对验证程序、清单和工程终态原件分别计算摘要。下游只接受同一 run 和 attempt 对应的上游输出。成功时，System v2 及其编译回执不带 `error` 字段，CI v3 信封必须带值为 `null` 的 `error`，工程顶层允许省略或为 `null`。失败诊断保留原进程和清理结果。

12 个顶层任务和打包矩阵中的 4 个平台分别在上传前计算原始终态文件的 SHA-256。每项工作流输出都有自己的作业或目标名和批次身份。远端签收从工作流传递的 `NG_GATEWAY_QUALIFICATION_NEEDS` 逐名核实上游状态和独立摘要，读取下载件前后均要匹配。SDK 还要结合本次命令、锁定工具链的 OCI 原始描述、六份冷消费锁和实际命令复算分项结果。只有本地摘要时，检查范围是源码、工具链、登记集合和各层观测的一致性。同时改写本地全部证据及其摘要超出单份文件的信任边界。

运行 `cargo xtask verify browser` 前先完成当前检出的 `system --suite collection`，保留同一份 Native 制品。独立 OPC UA 客户端通过 asyncua 验证浏览、读取拒绝和唯一一次写入，同源 Rust 写入回归单独验证。浏览器程序独立构建 Logix、MMS 和 TLS 对端，核对 IEC 命名空间来源。启动前用实际解释器核对 `system/requirements.txt` 和命名类型代理。在线别名代理只使用 pyasn1 0.6.5 和本地独立协议定义。历史关联向量的 0.6.1 与命名类型向量的 0.6.4 分别留在离线生成环境。在线运行必须用本次独立虚拟环境的绝对入口与 `-I -B`。Playwright 按 [受审用例清单](browser-cases.json) 逐项核对完整文件集合、ID、源码、标题与唯一执行结果。缺项、重复、跳过、意外通过或重试均失败。

在干净检出上使用 `cargo xtask verify job <名称>` 记录本次命令、退出码、耗时、源码树、UI gitlink、锁文件、工具链、验证器和分项结果。Actions 自动提供运行标识与尝试次数。本地按批运行时，通过 `NG_GATEWAY_QUALIFICATION_RUN` 为整次执行设置唯一标识。各任务的制品清单和摘要必须来自同一次执行。

| 任务 | 覆盖范围 |
|---|---|
| `engineering` | Release、四种严格 Clippy、Native、HIR、UI 及六项基础门禁，包含基础 System |
| `system-lifecycle`、`system-collection`、`system-delivery` | 真实系统业务、独立协议栈、服务管理器 |
| `browser` | 与采集系统使用同一 Native 制品树的完整浏览器验收 |
| `components` | 状态、投递和编码的 37 个组件坐标，每个五轮 |
| `gateway-foundation`、`gateway-lifecycle`、`gateway-collection`、`gateway-delivery` | 四组独立的同机交替配对，按组保留基线修正与拒绝原因 |
| `sdk` | 在 `--` 后提供 [SDK 本地验装参数](../../deploy/sdk-release-and-platform-validation.md)，必须包含 `--local-archive`，禁止用此入口发布 |
| `packaging` | 在 `--` 后用 `--inputs` 指定同一批次的四个独立平台目录，复算 Homebrew、DEB、RPM、runtime OCI 与实际验装 |

零规则延迟按候选与基线的 p99 中位数比较，1.10 为优化目标。常规吞吐和适用的独立 Broker 确认各自保留至少 95%。基础与生命周期的三处历史限制保留 3、1、0 个原始有效对，当前仅报告候选实测。采集对照使用独立的修正基线，不继承这些限制。

同一执行批次只运行一次工程验证。它包含 Release、四种 Clippy 组合、两个合法 bench 测试和两个非法 feature 组合的指定拒绝。CI 将该任务验证过的 UI 树以同次工作流制品传给系统与测量任务，接收端重算归档 SHA-256 和树身份。主仓、子模块、三个锁文件、真实工作区字节、执行位及本次工具链共同参与签收。

常规推送执行工具、跨目标、契约夹具和工程验证。完整资格仅从 `main` 手动触发，同一时间只调度一个完整批次。等待中的工作流可能被后续请求替换，必须核实实际的 run 和 attempt。远端汇总要求 11 个上游作业组全部成功，再执行 `cargo xtask verify signoff target/qualification` 复核 12 份顶层终态。四个平台属于同一打包矩阵，必须分别有原始子结果。缺项、重名、取消、错版本和跨次拼接均不签收。

整机作业按仓库级标签 `[self-hosted, linux, x64, ng-gateway-thermal]` 路由。四组在独占的 Linux x86_64 主机上串行执行。仅使用可回收、无业务凭据、与生产网络和个人环境隔离的受信执行机，禁止承接来自拉取请求的代码。标签只决定调度，无法证明宿主隔离。分派前核实实际宿主、Docker、构建依赖及同机无其他负载。每组在构建前以只读描述符排他锁定 `/sys/devices/system/cpu/online`，持锁至作业命令退出。锁冲突立即失败。每个在线 CPU 的 `thermal_throttle` 都要提供 core 和 package 两类的 `throttle_count` 与 `throttle_total_time_ms`。用 `node ng-gateway-xtask/verification/performance/admit-workbooks.mjs --check-thermal` 检查，测量时再次核对拓扑及计数。仅能执行 amd64 指令的虚拟环境不能替代热计数器。

双环境作业要单独核实 runner 的实际磁盘容量。编译、离线镜像、容器可写层和跟踪原件在同一时段可能同时占用空间。按挂载点核对可用量和实测峰值，保留首次空间错误及资源退出结果，不从历史构建缓存大小推导最低容量。
