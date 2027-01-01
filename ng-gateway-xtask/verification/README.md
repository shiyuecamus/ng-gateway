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
```

IEC 61850 工程校验随 `ng-gateway-bin` 构建。系统、SDK 本地验装、打包与隔离验收使用[独立的七组合法和非法输入](../src/verify/schema_probe/mod.rs)，直接执行同批宿主的单次校验进程。复核时逐项比对版本、原件摘要、结果字节与退出码。内存、超时或程序故障不得算作拒绝非法输入。Linux 需要 `util-linux` 提供的 `prlimit`。

**IEC 校验语义。** 原件来自 [SCL](../../ng-gateway-protocols/iec61850/src/scl/schema.rs) 和 [NSD](../../ng-gateway-protocols/iec61850/src/nsd/schema.rs) 的编译期成员集合。保持 XSD 1.0 规则，拒绝缺失的包含文件、额外成员和不完整判定。SCL 2003 含字母类别的模式先按 1.0 严格语法编译，再按 [W3C 字符类别规则](https://www.w3.org/TR/xmlschema-2/#dt-category) 采用引擎所带 ICU 属性表。按引擎解析的 [anyURI](https://www.w3.org/TR/2004/REC-xmlschema-2-20041028/#anyURI) 类型检查属性和元素。SCL 的 `Private` 和 NSD 的 `NSDoc/Doc` 允许厂商扩展，实例可通过 `xsi:type` 指定内置类型。字符引用、CDATA 和空白由引擎合并、规范化后，再执行 XLink 转义及 URI 引用语法检查。保留相对引用、空引用和无类型扩展，不加载 URI。月份词法采用 [XSD 1.0 第二版 3.2.14.1](https://www.w3.org/TR/2004/REC-xmlschema-2-20041028/#gMonth) 的 `--MM` 和可选时区。旧样本与独立验证器的差异单列。

执行 `cargo test --locked -p ng-gateway-xsd --features engine --test embedded`，然后执行 `cargo test --locked -p ng-proto-iec61850 --test scl --test nsd_facets --test engineering_namespace` 及 `cargo test --locked -p ng-gateway-bin --test iec_xsd -p ng-gateway-native --test worker_heap`。分别审核正反结果、规则编号、故障退出和无副作用。正式验收再用选定的原生宿主核验公开 SCL 工程文件和 IEC Light 原件。

**独立通用符合性检查。** 固定 [W3C 测试集](https://github.com/w3c/xsdtests/tree/7bc3365c652a322f3d762021b3879eb92dae7e30)，GitHub codeload tar.gz 原包 SHA-256 为 `2aeff935632a3a13967fbe3d9a99a874de4bad7d9dde2987ac7adcc517b603ab`。在独立目录取工作区锁定版 xsd-schema 的 `tests/conformance/driver.rs` 和 `report.rs`，用该版库和 quick-xml 构建，启用 xsd11 特性。以 `--test-suite <目录> --version 1.0 --verbose --expect-pass` 运行。单列通过、失败、跳过及执行错误，逐项查看原清单和争议原因。该检查覆盖上游通用实现，不能取代本产品的有界读取、固定规则集、URI 与字符类别、故障回收或真实安装验收。

`cargo xtask verify abi` 分别使用 Clang、C11 和所选 Rust 库验证[原生 ABI 契约](../../docs/architecture/native-abi.md)。只读核对[v5 独立基准](architecture/native-abi-v5-lp64.json)，构建和测试不会重写批准值。当前头文件原始摘要标识构建输入。每个成员、类型、偏移、回调和状态的准入另由基准决定。

## 直接运行独立对端测试

工程和契约命令会构建并核对同一工作区的 `ng-gateway-verification-peer`，把私有副本和 SHA-256 传给 libtest。直接用 Cargo 调试配额日记、校验器故障或 Linux hostapd 时，先在仓库根目录按本次编译事件绑定该程序。以下命令使用 jq，校验器故障测试还会在各自的临时目录创建独占只读副本。

```bash
set -eo pipefail
peer="$(cargo build --locked -j 2 -p ng-gateway-verification-peer --message-format=json-render-diagnostics |
  jq -ser 'if .[-1].success then [.[] | select(.reason == "compiler-artifact" and .target.name == "ng-gateway-verification-peer" and .profile.test == false) | .executable] | if length == 1 then .[0] else error("unexpected peer count") end else error("build failed") end')"
test -x "$peer"
peer_dir="$(mktemp -d)"
trap 'rm -f -- "$peer_dir/working-peer" && rmdir -- "$peer_dir"' EXIT
NG_GATEWAY_VERIFICATION_PEER_SHA256="$(shasum -a 256 "$peer" | cut -d' ' -f1)"
export NG_GATEWAY_VERIFICATION_PEER_SHA256
export NG_GATEWAY_VERIFICATION_PEER="$peer_dir/working-peer"
install -m 0500 "$peer" "$NG_GATEWAY_VERIFICATION_PEER"
printf '%s  %s\n' "$NG_GATEWAY_VERIFICATION_PEER_SHA256" "$NG_GATEWAY_VERIFICATION_PEER" | shasum -a 256 -c -
```

请使用独立的 Bash 子进程，保证运行结束时清理本次临时副本。直接运行工作区测试会根据工作区特性重新链接同名程序，因此先用上面的只读副本固定独立对端，保留原始摘要。对端只读取该次测试的私有安装目录。配额检查核对数据库与启动配置的设备号和 inode。hostapd 使用 Linux 本地 Unix datagram，客户端退出后由对端向原始抽象地址再发一包，确认地址已经回收。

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

契约登记以主仓 `3776c3fe4b806499a2fd6ecc3c3fd7a9e1fb5b9f` 的 [contracts.rs](../src/verify/cases/contracts.rs) 中 107 项为历史输入。设备接入撤下独立的 `engineering-publish` 和 `engineering-capture`，按 [资源清单](../src/verify/cases/mod.rs) 增加 24 项，覆盖工作台、工作表和控制。核验时先还原这两项，再按 ID 升序对照原始的 libtest 名称和规则分组。历史摘要采用紧凑 JSON 对象，每个键对应一个含名称与分组的数组。相同数量的替换、旧终态及重算输出摘要均不能代替新登记的实际执行。

开发中如果有已跟踪的原文件随本轮重构删除，可对这三个命令各自指定 `--worktree` 做本地预检。预检把删除路径、当前主仓和 UI 物化内容写入输入身份，仍执行原登记用例、编译器检查和前后复验。必需的输入不能删除。预检结束即销毁临时构建与回执，不能作为工程、完整工作区、CI 或发布证明。不带该选项的检查仍拒绝缺失的跟踪文件。

## 浏览器验收

交互排查本地页面、查看布局和复现操作时优先用 Codex 内置浏览器。正式验收由 Playwright 执行并核对测试报告。Gateway 的采集、投递、完整浏览器套件和 `web-antd` 的 `test:e2e` 默认使用锁文件对应的 Chromium Headless Shell。运行时保持 `headless: true` 并省略 `channel`，指定 `chromium` 会切换到完整浏览器。

在 UI 依赖安装完成后，从主仓根目录安装一次。Linux CI 另加 `--with-deps`。缺少对应版本时安装该版本，禁止探测系统 Chrome 或自动回退。

```bash
pnpm --dir ng-gateway-ui/apps/web-antd exec playwright install --only-shell chromium
```

浏览器程序可复用 Playwright 的版本缓存。每次正式运行单独创建临时目录，隔离用户资料、下载和测试输出。每条用例使用新的非持久化 BrowserContext，不连接已有调试端口，不导入个人登录状态。通过、失败、超时或取消时只回收本次进程和临时目录。保留正式摘要，禁止按名称关闭浏览器或批量删除其他会话的文件。

局域网验收使用 `tests/e2e/offline-console.spec.ts`。夹具默认以 `filesystem` 模式启动。验证嵌入式交付时，使用同一 UI 树构建带 `ng-gateway-bin/ui-embedded` 的 Release 制品，并设置本次命令的 `NG_TEST_UI_MODE=embedded`。两个模式都核对网关实际加载的 `sourceMode` 和 `treeId`。冷启动时禁止 Service Worker 并检查外连尝试，升级用例保留真实 HTTP 缓存。

仅在明确需要系统 Chrome 兼容性验证时，使用单次命令设置 `NG_PLAYWRIGHT_CHANNEL=chrome`。下例需要已构建的 Release 制品和上文的 UI 环境。兼容性结果单独报告，不替代正式验收。不要把该变量写入 shell 配置或 CI。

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

`system` 支持 `foundation`、`lifecycle`、`collection`、`delivery`。生命周期需要 Linux 用户服务管理器。在 Linux 上直接使用本机管理器。单独记录 macOS 上的资格时，执行 `cargo xtask verify job system-lifecycle -- --systemd-machine <已运行的机器名>`。在 macOS 上，干净检出可以通过 `cargo xtask verify system --suite all --systemd-machine <已运行的机器名>` 选择 OrbStack Linux 虚拟机。此路径需要 Buildx、隔离的 Linux 用户服务管理器和可执行限定命令的 Linux 用户。工具会从同一对冻结提交构建匹配架构的 Linux 宿主和内置校验能力，再执行四条独立的服务管理用例。缺少服务、机器或制品身份会使套件失败。采集和投递使用实际网关、独立对端、浏览器及 Broker。各套件运行条件不同，不能仅按测试数量互相替代。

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

### 未提交源码的 SDK 本地验装

`cargo xtask sdk check` 检查包声明、ABI、文档及仓外样例清单。执行真实安装时需要本次构建的宿主、固定版本的 libmodbus 对端及本机已经具备的指定 Mosquitto 镜像。只连接本地 Docker 套接字。

```bash
host="$(cargo xtask cohort-dir --profile release)/ng-gateway-bin"
cargo xtask sdk stage --worktree \
  --host "$host" \
  --modbus-peer "$NG_GATEWAY_MODBUS_REFERENCE_PEER" \
  --broker-image "$broker_image"
```

本地模式不能传入外部归档。它在临时目录运行 [Cargo 打包和包内构建验证](https://doc.rust-lang.org/cargo/commands/cargo-package.html)，通过 `--locked --offline --allow-dirty` 保留真实 Git 状态，并与逐包的工作树改动、完整文件、版本、锁和依赖校验和比对。三个仓外消费者通过临时只读注册表构建。南北向库交给真实网关安装，C 程序独立检查内存边界，校验单次写入、订阅者实收、重启和同操作查回。输出固定为 `local_worktree_installation`、`release_eligible=false`，执行完销毁临时注册表和制品。正式归档、工程验收和发布仍拒绝未提交来源。

## 单机连续运行与后验

同一台机器可以直接复用已经验过的文件系统版 Release。先从交接记录取出该次 `ng-plugin-build-manifest.json` 的完整 SHA-256，设为 `expected`，将同批安装包的绝对目录设为 `candidate`，再运行后面的准备命令。若 `target/ng-gateway-cohorts/release/full/CURRENT` 指向其他版本，请停止。独立安装包中的可执行文件和运行目录不能替代验证器选中的构建。对新检出的源码，先执行文首的准备步骤，在不设置 `expected` 的新终端里生成独立候选，并记录实际选中的版本。主机和内置库仍须来自同一 SDK 构建。独立验收工具变更时保留原制品摘要，并按新判据复验受影响的部分。

**签收身份**　工作区 SDK 由实际交付根、正常及有效构建依赖、锁定版本、特性和生产输入决定。构建器复核实际编译事件。四平台汇总从已核对的安装包、角色、目标、交付文件、UI 和构建清单得到 `production_sha256`。另将验收程序、清单、测试、工具链和方法输入绑定至 `verification_sha256`，各任务保留独立原件、对端、参数和环境。正式签收逐份核对双仓、gitlink、三锁、生产和验收身份、同一工作流运行及尝试、11 组上游和 12 份终态回执，核准后给出批次摘要。验收方法变动或跨次执行需要重新核定批次。独立测量和故障制品不得替换普通交付件。

本项会新建临时安装库，只允许本机回环和独立的 libmodbus 寄存器。它不会使用现有生产配置、现场设备或已有账号。按上文准备 UI 和本机 Docker 后，从仓库根目录执行。第一次安装依赖后，同一候选可直接复用。源码、依赖、工具链、UI 或对端改变时重新生成。使用独立新目录保留对端，避免替换其他运行中的输入。

```bash
set -eo pipefail
export CARGO_BUILD_JOBS=2
export NG_UI_ARTIFACT_STORE="$PWD/target/e2e-ui"
export NG_UI_ARTIFACT_TREE="$(cat "$NG_UI_ARTIFACT_STORE/CURRENT")"
host="$(rustc -vV | sed -n 's/^host: //p')"
if test -n "${candidate:-}"; then
  test -n "${expected:-}"
  test "$expected" = "$(shasum -a 256 "$candidate/libexec/ng-plugin-build-manifest.json" | cut -d' ' -f1)"
  bash deploy/linux/scripts/runtime/verify-builtin.sh --package-only "$candidate"
fi
image=eclipse-mosquitto@sha256:49175e3b4f7609389193c86525f3f235b236b0843cae27960a62fad6649eeebf
docker image inspect "$image" >/dev/null
cargo build --locked -j 2 -p ng-gateway-xtask -p ng-gateway-verification-peer
runner="$PWD/target/debug/ng-gateway-xtask"
slot="$PWD/target/ng-gateway-cohorts/release/full"
if test -z "${expected:-}"; then
  "$runner" build --profile release --no-deploy --ui-dist-dir ng-gateway-ui/apps/web-antd/dist --ui-out-dir target/e2e-ui -- --locked
  expected="$(cat "$slot/CURRENT")"
fi
test "$expected" = "$(cat "$slot/CURRENT")"
manifest="$slot/objects/$expected/ng-plugin-build-manifest.json"
test "$expected" = "$(shasum -a 256 "$manifest" | cut -d' ' -f1)"
jq -e --arg ui "$NG_UI_ARTIFACT_TREE" '.package.ui_tree == $ui and (.package.ui_embedded == false) and (.artifacts | length == 15)' "$manifest"
printf 'Selected Release %s\n' "$expected"
peers="$PWD/target/stability-peers-$(date -u +%Y%m%dT%H%M%SZ)"
"$runner" verify prepare-peers --peer modbus --peer iec104 --output "$peers"
"$runner" verify commissioning-stability --peers "$peers" --duration diagnostic
diagnostic="$PWD/target/commissioning-stability-90/current-results.json"
jq -e --arg build "$expected" '.passed and .rechecked and (.cohort["ng-plugin-build-manifest.json"] == $build)' "$diagnostic"
```

检查本机 Docker 上的镜像身份。若尚无上述镜像，先在许可联网的环境取得该固定摘要的镜像并导入本机。运行器不自动拉取镜像。启动前核对 `target/commissioning-stability-90/current-results.json` 内的 `cohort`、`sdk_build`、`inputs` 和 `passed`。这轮 90 秒用于检查操作链。保持机器供电并关闭自动休眠，期间不要替换当前 Release、编译其他候选、修改源码、切换 Docker 上下文或执行性能配对。以下命令沿用同一终端变量，可在持久终端中无人值守运行。

```bash
set -eo pipefail
test "$expected" = "$(cat "$slot/CURRENT")"
log="$PWD/target/stability-$(date -u +%Y%m%dT%H%M%SZ).log"
result="$PWD/target/commissioning-stability-86400/current-results.json"
if "$runner" verify commissioning-stability --peers "$peers" --duration day 2>&1 | tee "$log"; then
  rc=0
else
  rc=$?
fi
printf 'exit=%s\n' "$rc" | tee -a "$log"
test "$rc" = 0
jq -e --arg build "$expected" --slurpfile pre "$diagnostic" '
  .passed and .rechecked and .seconds == 86400
  and .cohort["ng-plugin-build-manifest.json"] == $build
  and .cohort == $pre[0].cohort and .sdk_build == $pre[0].sdk_build
  and .inputs == $pre[0].inputs and .trends.sustained_growth == []
  and (.observed.process | length) == 1440 and .observed.station.writes == 1440
' "$result"
shasum -a 256 "$result" "$log"
```

在第二个终端对上一步生成的日志执行 `tail -f` 即可查看采样进度。在本机持久终端保持前台运行即可自动施加负载，无需人工登录、操作设备或补发控制。若中止或失败，先看日志和当前回执的命令、起止时间、失败原因与清理结果。运行器未写出新回执时，不得用目录中上次的成功文件替代。24 小时验收要完整运行一次。

- 本轮开发验证选择 `--duration short`，连续 1,800 秒。用户后验选择 `--duration day`，完整连续 86,400 秒。两种时长各自保留单一进程的首末时间和结果，无累计折算。即使后验成功，仍需核对完整目标负载和 [现场与额定验收](../../docs/release/qualification.md#现场与额定验收)中的全部指标，专用机器热验收和 72 小时实机认证另列。
- 固定使用一条 Modbus/TCP 通道，周期 4 秒，两个相邻寄存器。地址 0 的值由 [libmodbus 独立对端](../tests/fixtures/peers/modbus_tcp.c) 逐轮生成，地址 1 仅为受控回写的内存单元。分别检查操作重放的幂等结果、实际写帧和新轮次反馈。该工况验证持续正确性与恢复，万点和十万点吞吐由下节独立验收。
- 两个原生 ThingsBoard 目标经各自的 MQTT 连接交给同一临时 Mosquitto。慢路首条遥测确认延迟 7 秒，此后每条延迟 500 毫秒。用实际队列停顿核对报警发生与恢复。运行中另模拟一次南向失联、恢复及点位修订。按 [Mosquitto 订阅者的原始 JSON 输出](https://mosquitto.org/man/mosquitto_sub-1.html) 核对发布内容、独立订阅者实收和 PUBACK，按 [libmodbus 的独立响应](https://libmodbus.org/reference/modbus_reply/) 核对物理操作。
- 进程采样以独立对端写出的单调时钟起点为准。按照 [Rust 的等待行为](https://doc.rust-lang.org/std/thread/fn.sleep.html)和[绝对截止点的用法](https://man7.org/linux/man-pages/man2/clock_nanosleep.2.html)，每次采样的起止都须落在原始时间格内。90 秒诊断取 9 个 10 秒窗口，短测取 30 个一分钟窗口，全天取 1,440 个一分钟窗口。漏采、过期补采、CPU 时间回退均失败。独立站每个连续在采区间按首读及 4 秒间隔逐项核对，误差必须小于半周期。失联恢复和明确切换分别重建时间起点。诊断、短测和全天分别要求 3、30、1,440 次唯一写入与对应反馈。
- 先核对 `observed.station.schedule`。按观察起点、明确的失联区间和安装回执时间分别重建到期轮次，不用上一条实读的到达时间调整下一轮。正常段、恢复边界、失联豁免和停止时排空分别计数。实发 FC03 的值和序号再逐一与两个独立订阅者核对。未决操作禁止重发。
- 短测和全天还检查 `trends`。不计入趋势的报警预热、失联与配置变动仍保留原始采样。三个可比区间从首分钟结束、恢复后一个周期和切换后一个周期开始，到下一次干预或原计划结束为止。原始配额每 30 秒一份，与进程对照时每分钟用前半分钟的读数。缺采、超额、时间倒退或任一区间少于六个可比采样时拒绝签收。按时间顺序分成三段，边界取总数的三分之一和三分之二向下取整。每段取较低中位数。三个中位数严格递增且末段全部读数高于首段中位数，标为增长。恢复后和切换后均增长、切换后末段中位数又高于恢复后末段，记为持续增长并失败。另查队列清退、异常尖峰和平台监测结果。单通道实验还独立读取 `/metrics` 的 `ng_gateway_collector_active_tasks`，注册前和停用清退后须为零，运行期每次须恰好一项。这里验证的是已登记的通道采集任务，不能据此排除所有内存泄漏或推算 Tokio 的全部任务数。
- 采样时终端输出宿主 PID、RSS、线程和文件描述符。完整结果写入 `target/commissioning-stability-1800/current-results.json` 或 `target/commissioning-stability-86400/current-results.json`。保留退出码、开始和结束 UTC、制品及对端身份、物理读写计数、两路确认与实收、配置版本、告警与恢复时间、进程和各资源所有者采样。验收先确认退出码为 0、输入复核和清理成功，检查有效时长、正常采集缺口、命令与反馈、重复发送、资源增长和最终清退。缺失指标须单列；短测不会授予 24 小时通过结论。
- 使用 Ctrl+C 请求退出，等待运行器回收自己创建的进程、容器与临时库。中断、超时、任一路不匹配或资源持续增长均不得签收。记录首个错误，保留本次终端日志和当前结果摘要，复测前按留存规则归档。日志不要包含临时凭据。停止后只移除本次专用的对端目录，勿清理共享缓存或其他容器。

## 设备接入的隔离测量

在同一检出、工具链和 UI 对象下使用同一个验证程序准备对端和执行测量。先按独立对端章节准备本机回环程序。选择测量专用目录时可用 `cargo xtask verify prepare-peers --peer iec104 --peer modbus --output <新目录>`。文件路径和字节都会复核。

`cargo xtask verify commissioning --peers <目录> --period-ms 100 --mode polling --diagnostic-pair` 使用 1 万点。周期改为 `1000` 时使用 10 万点。只用 `--probe` 时运行一次，`--diagnostic-pair` 为诊断对。去掉两个诊断选项执行五对交替测量，保留失败成员。结果位于 `target/commissioning-*/current-results.json`。单机本地结果不签发部署资格或硬件额定值。

| 模式 | 独立观测 |
| --- | --- |
| `observe`、`compare`、`publish` | [IEC 104 自发上送](performance/commissioning.json)和实际观察、并发工程比对、同连接增加点位。每次发布独立核对确认标识、原始点表、版本与切换窗口。 |
| `control` | [非执行机构对端](performance/commissioning-control.json)独立还原每次命令、确认、终止和后续新样本。 |
| `polling`、`mixed` | [主动轮询与五比五混合](performance/commissioning-polling.json)。用预热前各寄存器块的第二次请求确定共同起点，实测期间不调整。每个块必须在首周期内出现，按独立相位核对截止时间。测试不授予 Modbus 自动发现能力。 |
| `slow` | [正常与延迟确认](performance/commissioning-delivery.json)各自订阅第一个完整设备的 1000 个点。分别核对数据进入应用、选取、MQTT 转发、代理确认和独立订阅者收到的原始字段。正常路要求每点每轮抵达。慢路仅允许同一点位尚未选取的旧值被下一轮入账替代，必须有直接前驱和最终实收。 |

两档均逐个身份核对 5 秒预热、20 秒稳态和排空边界。每个稳态窗口独立要求 200 万个到期样本。观测到的活动时段速率取各轮首帧到末次提交区间的并集，不能外推整机容量。进程样本、阶段额度、原生库和模型占用分别列示，额度峰值属于该所有者的整个生命周期。同一点多次通知不能补其他点的缺口。慢路使用最新值策略时，必须同时给出未收到的数量和各点确认间隔。

[MQTT 3.1.1 的 QoS 1](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html) 将发布端确认与订阅者收取分成两个交接过程。验收按原始 MQTT 载荷、代理日志及订阅者回执对应报文。测量专用的 `NGOUT003` 记录在同一应用、设备、点位和配置代次上被替换的实际前值，以及该次选取的结果。只有同一投递 ID 和代次明确返回在进入传输层前拒绝的 `UnsentPayloadTooLarge` 且原批次有多个点时才允许拆小重选。已交付样本还要核对网关收到的确认。未入账、已选未到达、缺末值、证据链中断或稳态中有点从未收到代理确认均判失败，单侧失败会传递到整对和命令退出码。

[ThingsBoard 的遥测报文](https://thingsboard.io/docs/reference/gateway-mqtt-api/)可携带多个值。发送前的通用 JSON 估算不包含所有目标端封装。只有当前批次确实触及字节上限、占用超过一半、编码器明确证明没有发送，并且原版点位仍在时，[投递账本](../../ng-gateway-core/src/northward/latest_delivery.rs)才记录拆分提示。每个应用的四类点位范围各保留最近一个分组，设备、上下文和来源代次参与匹配。再次组包保留固定外层，只将可用样本空间折半。单点仍获得原始发送上限。新会话、路由变化和设备换代清除提示。超时、断线和旧回执均不能触发此处理。

预热与稳态分别报告发送前拆分涉及的样本次数，同一版本再次拆分会再次计数。稳态另列每条确认消息实际承载的有效样本数分布。按频数复算消息数和样本数，二者分别核对原有 95% 门槛。

采集排空保留原来的 1 秒。慢端从原定起点加 26 秒、稳定性从原定起点加登记时长起算北向清退，最多 30 秒。停止观察、读取快照和停用通道都占用这一时限。两端各自从原排程计算起点，输入停止后连续两次核对原队列无待处理任务，每次至少间隔 200 ms，再关闭网关。应用账本使用 [非阻塞采样](https://doc.rust-lang.org/std/sync/struct.Mutex.html#method.try_lock)，当次返回 `data: null` 时保留缺读次数，仅重读该队列，最多额外四次。超过次数、身份变化、错误响应或原时限耗尽均失败。清退时一次缺读会中断连续空闲计数，重新读到同一所有者后仍需连续两次直接读到空闲。清退时到达的报文不增加稳态吞吐。两路各自检查稳态确认消息数和样本数的保留比例，均须达到 95%。有效替代数、未实收数和各点最长确认间隔分别报告。

IEC 104 独立站使用锁定的 [lib60870 发送队列](https://github.com/mz-automation/lib60870/blob/7a388e3e133999e1ca77ba7521d55d074b7cd2bc/lib60870-C/src/iec60870/cs104/cs104_slave.c#L3197-L3209)。非线程模式每次周期调用只推进一条已排队的高优先级报文。存在未发帧且实际发送数仍增加时，每轮最多追加一台设备所需的 20 次处理，停止、异常或无进展时退出。到期表、每帧 50 个点、协议确认窗口与绝对截止时间不变。以实际发送回调为准，超时保留站号、轮次、偏移和时刻。目的端争用时只记录待补发的设备身份，同一修复游标在遇到更早区域的更新时会再次从起始位置核对。唤醒信号可以合并，参见 [Tokio Notify](https://docs.rs/tokio/latest/tokio/sync/struct.Notify.html)。

### 订阅与报告的独立变化试验

先用同一版本的验证程序准备对端。使用普通测量账户，安装 CMake、C 编译器和 open62541 构建所需的 Python 环境。[事件工况](performance/commissioning-events/workloads.json)固定了发布端源码、独立回环站的分布、波次和计数口径。可用 `--checkout` 指定对应上游提交的干净检出，缺省时获取固定 Git 对象。试验不接受现场地址。

```bash
cargo xtask verify commissioning-events --peers <目录> --protocol opcua --points 1000 --probe
cargo xtask verify commissioning-events --peers <目录> --protocol iec61850 --points 100000 --diagnostic-pair
```

点数可选 1000、10000 和 100000。去掉诊断选项运行五对交替试验，对照侧关闭观察，试验侧只观察首站首台设备。正式接入、核验首样、静默等待、单点、百点、全量、质量变化、质量恢复、迟到源时间和首站重连均在各自的一次运行中完成。对端在网关退出后接受退役信号。逐个核对安装目录、发送端记录和宿主提交，缺失、重复、错字段或提前结束都视为失败。

- OPC UA 使用 [open62541](https://open62541.org/doc/master/server.html) 独立服务，核对请求 75 ms 后修订为 100 ms、发布间隔、队列和实际客户端句柄。重连时改变命名空间序号，原生身份仍按 URI 核对。[队列语义](https://reference.opcfoundation.org/specs/OPC-10000-4/5.13.1.5)要求单列溢出，不能用相同末值推断所有变化都已收到。
- 成对试验需要两侧的变化落在相同的发布周期位置。若在最后一次 HTTP 查询完成后立即改值，仅查询调度差异就可能引入一次采样间隔的偏差。[原工况](performance/commissioning-events/workloads.json)和原发布夹具保持冻结。构建程序在临时副本上应用[采样时机补丁](performance/commissioning-events/sampling.patch)，分别复核原件、补丁和编译输入。open62541 库及网关驱动均不打补丁。
- 独立站只在创建订阅前按单调时钟错开起点。第一个站在每 100 ms 内的第 55 ms 创建，各站相隔 10 ms。试验驱动在下一完整周期边界统一下发全量变位，创建或发送偏离目标达到半个时隙或跨周期视为输入不可比。按[锁定版本的采样实现](https://github.com/open62541/open62541/blob/0efcedd79fde32de822acac48d1fc38007cea9ea/src/server/ua_subscription.c#L1684-L1692)，实际采样间隔与发布间隔相等时随发布回调采样。用同一站第一个已订阅节点的读回调记录实际采样、值和质量，不加客户端请求。记录首个源更新、源端写完、抽样节点取值、首批开始提交和最后一批提交的时刻。全量速率仍计入等待采样的全部时间。
- IEC 61850 使用 [libIEC61850](https://support.mz-automation.de/doc/libiec61850/c/latest/group__IEC61850__SERVER__GENERAL.html) 的独立 IED，核对 SCL 导入、URCB 每一组的启用、GI、变化、质量和释放。上行请求按原始 TPKT 核实为既定健康检查，额外请求会使该次失败。
- 独立站在临时目录编译。[上游 open62541 的默认 BuildNumber](https://github.com/open62541/open62541/blob/0efcedd79fde32de822acac48d1fc38007cea9ea/plugins/ua_config_default.c#L386)含编译时间，libiec61850 的诊断含源文件路径。因此编译器使用锁定提交的提交时间作为 [SOURCE_DATE_EPOCH](https://reproducible-builds.org/docs/source-date-epoch/)，并设置[路径映射](https://gcc.gnu.org/onlinedocs/gcc/Preprocessor-Options.html)。这个设置仅用于编译。运行时仍使用原来的系统时间与单调时钟。静态库、中间源码与实际运行的可执行文件分别计算摘要，同一工况的全部成员使用同一份可执行文件。
- 对 25 个 IED 同时进行全量变化时，锁定的库会为每个变化值[逐块查询报告成员](https://github.com/mz-automation/libiec61850/blob/a13961110b8238d2d8ea577c1fb7592ba3017ad8/src/iec61850/server/mms_mapping/mms_mapping.c#L4277-L4323)，涉及[递归成员检索](https://github.com/mz-automation/libiec61850/blob/a13961110b8238d2d8ea577c1fb7592ba3017ad8/src/iec61850/server/mms_mapping/mms_mapping.c#L4091-L4150)。每个站同时启用 16 个 250 成员的 URCB，4,000 次变化对应 64,000 次数据集查找。独立站使用完整的链接时优化编译这一原版库。在临时夹具副本应用[进程计时补丁](performance/commissioning-events/report-cost.patch)，记录每站 CPU 时间、缺页和调度切换。原始工况、报告成员、发起时机和写入方法保持冻结。计时跨越站端更新、协议发送和宿主提交，不能扣除发布端耗时。对两侧分别核对实际观测，旧版站端构建的结果单独保留。
- IEC 61850 计时副本还要应用[报告调度补丁](performance/commissioning-events/report-dispatch.patch)。锁定版本的[无线程循环](https://github.com/mz-automation/libiec61850/blob/a13961110b8238d2d8ea577c1fb7592ba3017ad8/src/mms/iso_server/iso_server.c#L496-L513)先执行连接回调再等待套接字。已有报告时应立即进入该回调[处理报告](https://github.com/mz-automation/libiec61850/blob/a13961110b8238d2d8ea577c1fb7592ba3017ad8/src/iec61850/server/mms_mapping/mms_mapping.c#L3327-L3334)。只省去夹具在确有本地变化后额外执行的一次可选等待，空闲时保持原等待。原件、计时副本和最后编译输入各有独立摘要。两侧使用同一发布程序，原有事件、顺序、预热、间隔、时基和速率分母全部保留。
- [本地命令唤醒补丁](performance/commissioning-events/report-wake.patch)仅应用于已校验的独立 IED 副本。控制程序写入私有管道时，操作系统向该发布进程本身发送就绪通知。信号处理器只设置标记，只有管道里真正读到的字节才能驱动变位。[Linux 管道](https://man7.org/linux/man-pages/man7/pipe.7.html)和 [Darwin 管道](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/sys_pipe.c)均支持这种通知。保留空闲等待、已排队报告优先级和真实套接字处理，缺少管道或不支持就绪通知时拒绝启动。分开检查控制程序发令、站端开始、首帧及最终提交时间。
- IEC 全量波通过私有 Unix 数据报触发。对端就绪后，资源采样方在完成时直接传递单调时钟，接入方收到通知立即发令。验收逐次交叉核对采样时间、收到的原始时间和发令时间，要求传递值完全相同，发令间隔大于零且小于 5 ms。时间戳丢失、通知迟到和多发少发都失败，不另选时机。早期使用文件轮询和额外等待 100 ms 的试验保留原始结论，不能混合配对。每个站实际收到指令并开始更新的时间仍单列。端到端分母始终包含从第一个源更新开始到最后一次对应宿主提交的全部时间。
- 对端每次记录开始前要求真实单调时钟越过前一波的结束点。两次读数相等时先让出执行，再有限等待一次，时钟倒退或停滞都失败。保留观测时钟精度，与[平台时钟实现](https://github.com/apple-oss-distributions/Libc/blob/main/gen/clock_gettime.c)一致。IEC 61850 的本地回环转发端保留全变位首份报告的第一个完整 TPKT。从通道激活到封存，每个连接和方向最多使用 1 MiB 记录实际读写字节和时钟。健康读响应可在报告前到达或插在报告之间。逐笔核对同连接原始请求、调用编号、控制块、数据集、使能状态和配置修订。缺失、重复、冒认或时序错误都失败。退出后核对完整字节流，按 TPKT 长度和 COTP 结束位重组，逐站检查报告、数据集和 250 个成员的归属。
- 只有 IEC 61850 报告事件工况在独占临时目录中复制驱动源码输入，校验[接收记录补丁](performance/commissioning-events/mms-receipts.patch)及三个文件的前后摘要。该工况的独立测量装配才从命令行启用 `nix/time`。定周期和 OPC UA 工况使用工作区驱动源码，不读取这份补丁、不设置编译包装器。首次装配和冻结复用均按工况核对驱动来源、完整命令和接收凭证，拒绝漏用、混用或附加参数。两类测量均不授予普通发行版签收。Cargo 工作区编译包装器只为该驱动替换被核准的副本入口，记录实际参数，拒绝错目标、测试参数、额外开关和缺少记录。验收工具回核所有输入后回收临时目录。普通驱动、SDK 和发行构建均不提供该记录器。测量副本通过既有 `NG_MEASURE_COMMISSIONING_SAMPLES` 在同一私有目录记录本地明文 MMS 报告连接。每条连接至多 4,096 个标记。`NGRCB002` 用前三个标记保留报告激活前的读取次数、重组次数、累计字节位置，随后逐次记录读取及重组的字节位置和单调时钟。关闭连接后写出，按端口、会话代次和原始字节位置关联，重连不能补前一代的缺口。分别报告转发端收齐、转发写完成、宿主用户态读取、完整 TSDU、首末提交及最大批间空闲。各端的用户态时间都不能证明网卡或内核收包时刻。缺失、溢出、字节不符或终点不一致均拒绝本次结果。
- MMS 驱动的参数写入采用有界诊断。测量装配只接收已审核的 `session/mod.rs`，接收记录补丁与 `NGRCB002` 保持不变。[装配回归](../tests/unit/mms_observer.rs)分别在普通原件和实际测量副本中逆向还原导入与别名，再还原此前两处诊断改动，逐版核对两份固定摘要。旧版、混用、重算外层摘要或重复注入均须拒绝。
- 仅当修改验证工具后需要继续测同一组已装配制品，才使用 `--assembly` 加事前独立记录的完整回执 SHA-256。默认命令仍执行锁定的 Cargo 装配。此选项只供工作树的事件验证，原始成功的十次执行回执放在 `target/measurement/receipts/<摘要>/assembly.json`，同目录 `verifier.json` 按仓库相对路径保留验证器改动前的文件记录，已有文件记录 `executable` 和 `sha256`，新增验证器文件的原始值为 `null`。在修改前保存。验证器以原回执固定的完整工作树摘要校验变动范围，限定本次工具文件、原生制品的固定路径和实际字节，复核 Git、锁、UI、工具链、前后输入和回执本身。旧结果不给本次执行提供得分。禁止用它混合不同产品、恢复中断的半对或宣称正式发行资格。
- 全变位只由该波首份信息报告的第一个完整 TPKT 唤醒同一进程内的等待方。健康响应、上一份报告的续帧或其他服务均不能开始计时。转发期间不再轮询站端日志，避免同步文件读取占用处理报文的线程。所有站均观测到首帧并完成 3,200 ms 的原定等待后，再单独检查站端的 `ISSUED a` 记录。时钟、完整报文、站端记录和网关逐点提交缺一不可。
- 全量变化速率按首个源端更新至末次对应提交的实测时长计算，包含采样调度等待。每对单列保留比例和 95% 门槛，不能将结果外推为周期采集容量。每次只使用本次输入和进程终态，保留失败对与已执行数量。软件长稳、指定机器热测与硬件额定认证单独执行。

## 独立线协议检查

运行 `cargo xtask verify fixtures --suite wire`。它在独立目录使用随夹具交付的锁，运行 Serde、JSON Schema、Ajv 和 TypeScript 正反例。两次生成的输入与输出声明必须逐字节一致，拒绝例还要逐一匹配错误文件、行、错误码和字段。此命令仅覆盖 CT007 独立夹具。管理接口声明和实际 UI 消费者由 `cargo xtask verify contracts` 检查。

## 独立架构验收

**AR004 运行时额度归属。** 持有实际额度的比较页、IEC 原件、核验窗口、待确认编辑、已核准编辑和通道授权集分别由 `ports::commissioning`、`ports::configuration_write` 和 `ports::channel_activation` 负责。调用方从新属主直接导入。核验窗口的三个调用方写入[当前 AR008 登记](architecture/resource-contracts.runtime-owners.json)。逐一逆向还原导入并比对前版完整登记，保持 3 个队列、46 项源码绑定、11 项行为、原调用位置和全部额度、取消、排空条件。

**AR008 导入与别名核对。** [导入与别名版登记](architecture/resource-contracts.use-sites.json) 继承测试隔离版的 3 个队列、46 个输入绑定、11 项行为和原资源约束。短名导入涉及 12 个文件，南向状态页在两组中各登记一次。北向扩展的调用位置不变。南向观察队列和投运写者的实参不变，调用的起始字节分别从 12439、2493 移到 12445、2556。验收逐项核实原件、编译器解析的调用、容量、取消和排空，并将 13 个输入绑定和两处范围逆向还原后与上一版完整比对。保留当前摘要而换回任一旧范围也必须拒绝。

**AR008 测试隔离。** [测试隔离版登记](architecture/resource-contracts.test-isolation.json) 保留源码归属版三个队列的全部 11 项行为、所有者、额度、取消和排空条件。四个文件有变化。SQLite 写者移除测试观察分支，测试从独立连接上的实际 SQL 和触发器结果取证。南向入站测试直接核对点位绑定、投影、旧页和新页的身份。投运输出和状态存储只合并导入。状态存储的同一处 `ObservationQueue::new(&self.memory, count, bytes)` 前移 19 字节，检查会逆向恢复旧导入，核对原字节范围和完整摘要。其余调用位置与主锁不变。登记保留独立固定摘要，测试逆向核对全部旧约束。

**AR008 源码归属。** [源码归属版登记](architecture/resource-contracts.source-roles.json) 保留生产依赖选择版全部资源、调用位置、额度与行为。SDK 构建和测试使用已经锁定的 syn 3.0.9 和 proc-macro2 1.0.107 解析 Rust 声明及其范围。主锁只新增 SDK 对二者的依赖边。南向状态库与投运写者各自登记了 Core 的入口。移除分配观察模块后，检查将唯一被删的模块声明加回内存，复核上一版入口的全量字节和登记，保留原调用位置、资源额度与行为验收。资源检查独立逆推上一版及入站交接版主锁字节。普通构建按实际模块归属绑定原始输入，测量构建另含测量实现。验收身份同时绑定解析规则、独立判据和内嵌测试。正式发行还须核全量双仓、三锁和实件。

**AR008 生产依赖选择。** [选择版登记](architecture/resource-contracts.production-selection.json) 沿用入站交接版的资源归属、额度、调用位置和行为。SDK 的构建和测试共同使用已锁定的 `toml_edit`，解析生效的本地清单与锁项。用 `production_selection_adds_only_the_locked_build_parser_edge` 验证主锁只增加这一条依赖边，移除后还原上一版字节，并复核全部原登记。

**AR008 入站交接与原额度。** [入站交接登记](architecture/resource-contracts.ingress-handoff.json) 保留前三版原件。对照十万点补发版，三处队列、全部 11 个行为、边界、调用位置、取消和清退义务不变。状态存储和投运队列增加测试侧 handoff.rs 输入。它观察真实队列交付，替代原先编入普通产品的暂停接口。两个入站测试文件的六个登记用例正文未变，补发源仍保留显式南向设置。Buffer 的范围删除只用于已排序的授权表，先拒绝错误边界，删除后保留原底层分配与额度，最后释放。两个队列不调用此方法。用 admission_handoff_keeps_all_resource_contracts_and_only_the_reviewed_deltas 复核这五处引用变更及新增读者，再运行原行为和回退检查。

**AR008 十万点补发夹具。** [补发登记](architecture/resource-contracts.replay-source.json) 以 [IEC 进程版](architecture/resource-contracts.iec-worker.json) 为对照，唯一变化是 `tests/unit/southward/ingress/mod.rs` 中的 `replay_source` 接受显式南向设置。十万个 1 KiB 字符串已超过默认通道的 32 MiB。仅该用例为源通道配置 128 MiB，仍验证北向普通保留区 8192 B 和两个独立超限点。其余调用仍用默认设置。逆向还原这两行可复得原件 `d416e1ab7240e9d4c68e3c172b19103945ac6a69d92c0c705565fd0a44639e27`。用 `replay_source_budget_preserves_every_queue_contract` 对照全部字段，复核三处队列调用、11 条行为要求和锁改写拒绝用例。

**AR008 内置 IEC 校验进程。** [变更前的登记](architecture/resource-contracts.json) 固定为 `2aea9258b579510742bc8b6f37ed0d4064f39214992901f3801b628f6f5a6936`。[本次登记](architecture/resource-contracts.iec-worker.json) 保留原来的三个队列、调用位置、生命周期、计费要求和 11 个行为见证。扩展存储引用的 settings.rs 移除外部路径并统一工程堆、输入和诊断额度。采集队列和投运邮箱引用的 Core 清单只增加格式选择及测试用引擎，未改变队列依赖或计费方式。使用 `iec_worker_preserves_exact_resource_owners_and_behavior` 逐项对比前版，继续运行修改锁文件与重封外层摘要的拒绝测试。

工作区锁从 `8579bf63961031964785cf7db54ad6219dd00f9d59d9b80b4d0a443427cd3ae2` 变为 `ebe8bebd2138228047389b735ee8b3568b9f4595ec208f68d664bc00d0196498`。选定 xsd-schema 0.4.1 的 xsd11 构建特性以使用完整正则引擎，运行时为 XSD 1.0。regexml-fork 要求 ICU 2.4，连同 idna_adapter 共享的规范化组件及其支撑包一起复验。URI 检查复用锁内 iri-string 0.7.14 和 percent-encoding 2.3.2，保留已有 Windows 依赖边。需从本批重新验证 URI、证书主机名、协议工作进程、三处队列与原生装载，不复用旧发布资格。

**AR008 北向提交前的状态复核。** 上次登记为 `bf8039b6f1f4c358230020c68c25012d9ee2d6351ea52112f637114be916284e`。变更仅涉及状态库和入口测试。状态库在写者忙或复核期间发生失效时要求重新检查。目标失效、来源过期和代次不符仍拒绝提交。六处原断言分别要求得到明确的允许或拒绝，暂不可用不能满足任一断言。按这两处差异在内存中还原的原件摘要分别为 `cbdf3f3f273c6cbd017167e8003ed99ef8a26b363e0903c2944d9621c4f6cb9d` 和 `522535c96f38757eaa3c01eea0b8f451671794aae3ed838038b487b12f6ce618`。三处队列调用、位置、所有者、数量与字节限制及 11 条行为要求不变。北向等待继续占用同一选取、编码和在途名额，原截止时间不延长。验证时同时覆盖健康设备等待、失效设备拒绝和独立对端确认。

**AR008 采样期间读取安装代次。** 上次登记为 `440886560e9f0cecb5d3225c854de0e80250a2c0deb7397aa2327c41defd210e`。唯一变化的登记来源是入口测试。新增用例在采样发布前暂停写者，验证投运预览能读到同一安装代次，实际切换期间拒绝读取，退役完成前拒绝编辑。移除该新增用例后，夹具原件摘要仍为 `5dc418a997078cc15a17ab630cbc668bb82a0978fae26948d6993bf99e4a725b`。安装状态由通道持有，采样不获取安装状态写锁。三处队列调用、字节和数量限制、11 条行为要求均未改动。原六项观察队列与投运核验用例逐名重验。

**AR008 多设备同时读取。** 上次登记为 `02b2391071daa5077d5c4010604d06a9916e4253f82e159e3c0cdbd4f8a4fd7c`。状态库沿用激活前预留的每 64 槽一个 64 位字，独占写者更新原子位图，修复时先发布替换页再清位。快照只以拓扑决定新订阅的选区，读值和回执仍须通过失效范围检查。观察队列原表达式移至 `12458..12507`。三个受影响的来源为状态库、快照与入口测试。有效用例覆盖受影响设备拒绝、同通道健康设备在持锁时仍能读取及确认、修复后旧回执拒绝，六项观察与投运见证按原用例重验。

**AR008 订阅失效范围。** 上次审阅登记为 `66f805b650b8bb6571dcc978d6ff67eeb52afeea9852a46ffaa3deb9fc8e6ef2`。本次变更涉及四个输入。状态页在每槽保留最近失效版本，64 槽页的物理布局增加 512 字节，由原状态预算随页持有，旧读者释放最后引用后归还。状态库和快照按实际订阅范围检查缺口，恢复相同值不能让旧版重新取得发布资格。入口测试增加了冷槽、选区、质量和失效观察。原观察队列调用的字节位置移至 `12128..12177`，环形缓冲、消费者持有的帧和投运证据仍各由原所有者计费。对照历史原件，三个队列的表达式、数量及字节约束和 11 条行为要求保留，重新逐名运行全部行为测试。静态登记不替代编译器回执。

**AR008 采集失效与投递。** 主仓 `105215e993ebabf357988d90c6f3365f990e5481` 的登记原件为 `2b68a837b3f1fab16b45c4fbcb5b38f0f3997b8c7fa08be8bcdc32393063f45e`，原锁为 `f34471cea20a446eed81cd24aa8f3abf824c3c06e73cabdc762ef7308577bf91`。当前锁将四个 SDK 包同步到 0.7.0，Kafka 使用模型包。三处队列调用的原表达式和 11 个行为要求全部保留。扩展存储沿用原请求期限，预留的完成写入在入队前持有普通额度。采集观察队列按原序接收成帧数据，状态库预留失效位图，写时复制受阻时通知缺口，转发器在无后继样本时仍负责重试。投运核验使用槽位的质量判定和应用专属修订。登记覆盖新增的状态页、版本摘要和转发器来源，静态字节位置另与编译器调用证据核对。

**模块归属与复验。** 上次资源登记为 `041d7d754da604b60bb8a3fff1d28cee08299424e0ecb426be811e62d5691a3f`。按仓库模块规则将队列父模块移入同名目录，调整单元测试相对路径，并将核验窗口的同源导入合并。三处调用、40 个来源引用中其余 38 个的内容、入口偏移和实际额度不变。复核队列占用、关闭、末位消费者释放和窗口过载时的采集隔离。工程原件的写入前检查从原独立发布入口移入同一事务内的 Plan::install → configuration::record → assets::get，同时保留准备阶段读取。

**预览存储测算的 AR008 复核。** 本次变动前的登记为 `1fdd0b8a7ce294b6c4308b9b59a1e3126d1a83d49e209c430f103b6b5e62546d`。三个站点的 40 个来源引用中，仅接入服务入口从 `3a7672dbd2cbd332929080d8c90acb9e53a724531b3396935e17ed81ac497283` 变为 `4a37b5ad307e5551eaf8a5ba9b291e4671ba12f561f9418587e7221266a7cc63`。接入和快捷编辑返回带容量测算的预览，接入分支改由 `stage_review` 消费比较页并在同一写事务内测算发布后的占用。原权限、任务许可和接入独占期不变。消息队列创建位置、双重限额、取消和排空均未改变，保留三项消息队列测试和三项核验窗口测试。

**AR008 的设备接入变更。** [资源登记](architecture/resource-contracts.json) 的历史输入为主仓 `3776c3fe4b806499a2fd6ecc3c3fd7a9e1fb5b9f` 中同路径的原件，SHA-256 为 `936faa2eb594b638b94268f523d0d787707351ed45d001d4777e3c4f93513dda`。旧版 `Cargo.lock` 摘要为 `7ccb7213e05bf142b4d74ef610058de4e716cc9c2312fec44f914015a80d4c4c`。四个 SDK 包同步演进，新增 SeaORM 流式读取的依赖闭包以及已锁定版本的模型编解码和时间依赖。逐项审核后固定本次锁及受影响的调用点，原有扩展存储、采集观察队列和它们的拒绝、超时与排空条件继续执行。普通运行不回写登记。

- OPC UA 订阅回调使用已锁定的 [ArrayVec 0.7.6](https://docs.rs/arrayvec/0.7.6/arrayvec/struct.ArrayVec.html) 保存至多 64 个借用视图。该次锁变动仅为 `ng-driver-opcua` 新增到既有包的直接依赖，包来源、版本、校验值及 SDK 四包的依赖未变。回调按同一消息、[同一监视项的顺序](https://reference.opcfoundation.org/specs/OPC-10000-4/5.13.1.5) 和投影字节划分，不持有解码对象跨越消息。重复句柄要先提交前一组，别名和变长值各自独立准入，稀疏样本无需定时器。使用本仓 `async-opcua-client` 0.19.0 的借用回调契约。升级锁文件后复验固定队列、实际批次大小、同一监视项多次变化、受限内存、重连、重启与旧回执拒绝。
- 通道状态增加投运核验和反馈消费者。仍由同一通道写者决定可见边界，外部观察的计数、字节、未释放前缀和最终缺口继续独立计算。在原连接切换读集合时复查槽位和代次。
- [任务与证据队列](../../ng-gateway-core/src/commissioning/mailbox/mod.rs) 由同一处受控构造函数承担，按三处实际调用者分别核定容量。以本仓 Tokio 1.53.3 的 [块布局](https://github.com/tokio-rs/tokio/blob/tokio-1.53.3/tokio/src/sync/mpsc/block.rs)、[回收路径](https://github.com/tokio-rs/tokio/blob/tokio-1.53.3/tokio/src/sync/mpsc/list.rs) 和 [接收端关闭语义](https://docs.rs/tokio/latest/tokio/sync/mpsc/struct.Receiver.html#method.close) 核对固定开销及在途所有者。发送端只做即时预留，回执先关闭入口再排空已准入数据。锁和实现变化后须重新检查分配策略。
- 单点通知与整批通知共用 2048 个有界页位置。每页最多保留 128 条原始观察，首条入队后即可读取。后续提交仅尝试追加到消费者尚未取走的尾页，逐条保留原始版本、序号、时间与质量。消费者一次最多取 8 页，在编码和写库前释放共享页锁。共享头、行缓冲、可变载荷及序列化各有独立额度，生产者不等待证据消费。按 [Tokio 的非阻塞预留](https://docs.rs/tokio/latest/tokio/sync/mpsc/struct.Sender.html#method.try_reserve) 与 [通知语义](https://docs.rs/tokio/latest/tokio/sync/struct.Notify.html) 复核本仓 1.53.3 实现及 `parking_lot` 0.12.5。首次缺口唤醒核验任务，持续丢失时每秒最多增加一次进度事务。进度写入与最终封存都拒绝回退，关停时以原件和未保存计数对账。
- 每次核验使用独立的 `RunId`。替换核验窗口后，旧窗口的 `disarm` 只能移除自身的观察者。快捷预览的取消请求和正式提交共用同一请求占用，取消不能先于实际写者终止回收。
- SDK 0.7.0 的 Rust 调用者创建 `SouthwardInitContext` 时须传入 `model_budget`，`ReadExtension` 也使用同一原始模型额度。原生调用沿用本次 ABI v5 的 `NgFactoryBootstrap.model_budget`。IEC104 新旧映射、投影数组和比对集合均受进程总额度约束。保留映射的 [最后一个共享引用](https://doc.rust-lang.org/std/sync/struct.Arc.html) 负责其退役。运行时的连接、执行与管理请求保持原有独立上限。
- [行为登记](../src/verify/cases/foundation.rs) 增加命令占满、回执预留后关闭、字节差一、首个样本与首个合格样本、跨提交的突发及稀疏通知、证据队列过载六项。源码绑定、已编译调用点与实际行为须分别通过。篡改锁与登记时，即使外层摘要也已重算，仍须在已审核输入处拒绝。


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

### 本机工作树

未提交的开发树使用 `cargo xtask verify engineering --worktree`。同一轮仍执行完整 Release 工作区、原生用例、编译器和 HIR 观察、质量检查及全部六门。仅本机 SDK 装配复用工作树打包，核对真实的归档内容和 Cargo 脏状态。双仓、三锁、工具、UI 资源、显式删除和外部输入须在开始、各门及结束时相符。结果单独写到 `target/engineering-worktree/current-results.json`，标记 `qualification=false`。正式输入、受管文件及 UI 清洁度检查保持独立。

## 解释器隔离

先运行 `cargo xtask verify bindings` 和 `cargo xtask verify isolation`。`bindings` 的 `source_registration_only` 只证明登记、路径、声明和可静态验证的职责。工程回执 v3 还要求默认和测试两份编译上下文、独立用例与宏展开结果。普通架构与严格函数审核只共用同批观察，各自给出终态。缺少编译证据时，单独执行静态入口不会产生工程资格。

`isolation` 核对 Git 索引、实际文件、已退役入口和独立对端声明。受管第三方文件的解释器及退役入口始终完整检查。重导出另按固定基线比对作用域、条件、可见性、路径、别名、声明归属及重复次数。未登记文件不得借用既有声明。采集使用浏览器所需的完整集合，投递只使用对应对端，生命周期不安装参考解释器。通过静态检查还需要两侧执行证据。

使用[同一构建配方](isolation.Dockerfile)和相同源码、三锁、UI 和内嵌 IEC 原件准备两套环境。两边都从空构建目录开始，不挂载个人环境、凭据或 Docker 套接字。对照环境仅额外提供固定解释器。断网后先验证解释器探测结果，再跟踪编译和核心验证的进程树，包括启动失败的尝试。设备标签在独立的临时工位文件系统中运行。保留的协议对端按任务单独准备，不参与这两套核心环境。

隔离环境的 `Regressions` 必须完整执行，所有目标均不得忽略用例。`held_ack` 使用回环连接校验旧确认、重放、当前确认的顺序，并拒绝替换重放包号。真实重连另由 `ng-gateway-verification-peer replay-puback` 和 Core 的 `actual_v3_northward_real_delivery_lifecycle_telemetry_and_stale_session_fencing` 配对。在私有目录启动对端，通过标准输入传入仅含 `broker_port` 的 JSON 对象后关闭输入，端口必须指向独占的本机 Mosquitto。读取 `MQTT_READY` 后，核对进程、端口和目录，将 Core 的三对观察及释放路径绑定到该目录的 `seen-N` 和 `release-N`。实收须核六次发布的包号和摘要、重放前后原包一致、当前确认独立、两进程退出及目录清退。回环用例不能代替真实配对。

开发树的 `--exercise`、`--observe`、`--station` 和 `--pair` 各阶段在 `verify isolation` 后附相同的 `--worktree <UUID>`。宿主选取本次唯一的非空 UUID，容器标签使用 `worktree-<UUID>-local-<plain或control>`，工位另加 `-station`。不得设置发行运行号及重试变量。两侧从实际文件重建包含删除项的工作树身份，独立核对每个执行者的工具链和程序，配对结果明确标记 `qualification=false`。不带本机参数的正式入口仍使用原有来源和批次要求。

两侧分别核验实际编译的宿主、Rust 引擎依赖与特性，执行七套正反例并按进程轨迹核对调用。宿主摘要和完整逐例结果必须相同。配对失败时分别复核各侧的构建与运行原件。

工作流为 `plain` 和 `control` 各提供三个文件。核心观察写入 `.json`，设备标签工位写入 `.station`。宿主机从两个已退出的容器读取实际 ID、镜像、作业标签、网络与退出状态，另取核心原件、验证程序和两份输出的 SHA-256，写入 `.origin`。旧的单行镜像 ID 不能替代来源记录。两侧均齐备后执行 `verify isolation --pair <目录>`。回读按容器、环境、观察阶段与程序核对来源，允许独立过程产生相同的输出字节。

核心任务按序执行。外层耗时必须覆盖各任务实测时长之和，计算时计入 [GNU time 的百分之一秒截断](https://sources.debian.org/src/time/1.9-0.1/src/time.c/)。固定输出由实际登记项和完整结果重建。编译器事件在原件回收前与 Cargo 标准输出的相应字节区间核对，之后通过宿主机取得的原件摘要核实来源。

[设备标签场景](../../deploy/linux/scripts/factory/device-label/tests/commissioning.rs)分别报告拒绝、竞争发布、已有标签和合法端口上界。按本轮程序和 PID 关联子进程，直接从受限的测试线程记录恢复创建与等待顺序，逐项核实参数、退出和回收。两个发布者必须先后启动再等待，允许任一方获胜，但只允许一次成功。回执不记录启动器环境或标签内容。实际调用总数由场景决定。

签收作业先验证隔离回执与上游投递前的摘要一致，再复核上述事实。仅看本地文件不能证明上传来源。一个环境失败时，另一边的成功不能补足缺项。

## 分工与签收

主仓工作流把直接使用的外部动作固定到原仓提交，并在同一文件内复用 YAML 别名。更新时核实原仓 tag 或分支实际指向的提交、动作入口及输入输出。工程作业成功后由 [seal-engineering.sh](../../scripts/seal-engineering.sh) 对验证程序、清单和工程终态原件分别计算摘要。下游只接受同一 run 和 attempt 对应的上游输出。成功时，System v2 及其编译回执不带 `error` 字段，CI v3 信封必须带值为 `null` 的 `error`，工程顶层允许省略或为 `null`。失败诊断保留原进程和清理结果。

12 个顶层任务和打包矩阵中的 4 个平台分别在上传前计算原始终态文件的 SHA-256。每项工作流输出都有自己的作业或目标名和批次身份。远端签收从工作流传递的 `NG_GATEWAY_QUALIFICATION_NEEDS` 逐名核实上游状态和独立摘要，读取下载件前后均要匹配。SDK 还要结合本次命令、锁定工具链的 OCI 原始描述、六份冷消费锁和实际命令复算分项结果。只有本地摘要时，检查范围是源码、工具链、登记集合和各层观测的一致性。同时改写本地全部证据及其摘要超出单份文件的信任边界。

运行 `cargo xtask verify browser` 前先完成当前检出的 `system --suite collection`，保留同一份 Native 制品。独立 OPC UA 客户端通过 asyncua 验证浏览、读取拒绝和唯一一次写入，同源 Rust 写入回归单独验证。浏览器程序独立构建 Logix、MMS 和 TLS 对端，核对 IEC 命名空间来源。启动前用实际解释器核对 `system/requirements.txt` 和命名类型代理。在线别名代理只使用 pyasn1 0.6.5 和本地独立协议定义。历史关联向量的 0.6.1 与命名类型向量的 0.6.4 分别留在离线生成环境。在线运行必须用本次独立虚拟环境的绝对入口与 `-I -B`。进入 Playwright 前，以同批宿主交叉校验 [10 份公开 SCL 原件](system/locks/iec-scl-v1.json) 的四版判定。回执保留输入摘要、退出码、标记和诊断摘要。对声明版本为 2003 的两份独立反例，按原始 XML 同名同命名空间兄弟序号核拒因。test3.scd 第三个 IED 的 Services 不允许 ClientServices，test8.icd 第十个 LNodeType 缺少 DO。JAXP 的行号只用于定位原件，不跨引擎比较行号。其他版本的拒绝仅核有效性，不指定某个首错。另核 [5 份 IEC Light 原件](../src/verify/browser/namespaces.rs) 的角色与版本。原件仅用于隔离验证，不进入产品。Playwright 按 [当前用例清单](browser-cases.v11.json) 逐项核对完整文件集合、共享辅助代码、ID、源码、标题与唯一执行结果。[首版登记](browser-cases.json)、[第二版登记](browser-cases.v2.json)、[第三版登记](browser-cases.v3.json)、[第四版登记](browser-cases.v4.json) 、[第五版登记](browser-cases.v5.json)、[第六版登记](browser-cases.v6.json)、[第七版登记](browser-cases.v7.json)、[第八版登记](browser-cases.v8.json)、[第九版登记](browser-cases.v9.json)、[第十版登记](browser-cases.v10.json) 继续按冻结原件核验。第十一版只变更 CJ/T 188 的三种表型测试，保留全部用例标识、位置和共享辅助代码。只写及读写配置必须在发布前拒绝，两条只读别名完成实际采集。已核验路由上的写请求须拒绝且按键查无登记，独立表站始终零写。原生句柄另核旧可写标记下的明确拒因。第十版仅调整 commissioning-workspace.ts，在 IEC 编辑器可见后继续等待上传按钮可由键盘激活，避免只等到隐藏文件输入出现就选择文件。43 份用例文件和 142 条声明的位置与断言不变，仍核实际上传、符号数组长度和索引映射拒绝。第九版在 IEC 61850 发布用例展开 LLN0 和 NamPlt 的命名空间面板后，先确认范围卡片出现且两层展开均结束，再滚动一次并检查至少 90% 可见。仅新增这两项等待及原因说明。两组循环中各两个声明分别从 3124、3270 行移到 3132、3278 行，所有断言、142 项身份和 10 个辅助文件均保留。第八版仅从 point-constraints.spec.ts 移除 11 处一次性日志和一处仅供输出的重复计数，保留全部断言。四个共用声明的编辑用例从第 729 行移到第 673 行。其余身份和位置不变。第七版从两个用例文件删除三处临时日志，仅监控文件的 IEC104 真实浏览器用例从第 773 行移到第 768 行。保留全部断言、用例 ID、项目、标题及辅助文件。第六版仅删除 gateway.ts 外部程序路径检查和配置注入，保留全部测试身份、位置和其他支持文件。第五版仅隔离 GOOSE 工程测试的独立 HTTP 连接，保留全部用例身份、发布次数、回读断言和零重试要求。第四版逐项保留第三版身份，更新四个文件的声明位置或断言。同步显示须核当前版本，SQLite v4 的数值位模式与 HTTP 数值分别核对。IEC104 动作显式声明控制模式，布尔点拒绝数值上下限，数值点保留范围变更的授权与反馈对照。第三版保留第二版所有用例 ID、文件、标题与项目，按声明锚点迁移行号。新增 Modbus 网关单写和批写回执丢失、DL/T 645 与 DNP3 的工作簿、点位和动作表单，以及 CJ/T 188、S7、MC 和 EtherNet/IP 的编辑对照。监控回执按分片和应用版本核对，Modbus 回读按事务与地址关联。缺项、重复、跳过、意外通过或重试均失败。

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
