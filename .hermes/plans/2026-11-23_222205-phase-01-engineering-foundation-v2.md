# Phase-01 工程基础重构与 SDK 0.2.0 正式发行（V2）

**本次整体确认一套 Phase-01 实施方案。** 从 P00 冻结基线开始，依次交付可执行门禁、类型与持久化边界、控制与宿主装配、全仓迁移，以及正式 SDK 和参考宿主。下方四节供确认，后附实施细则、逐项反例和源码依据。

## 一、当前起点

根仓 `4a60f565`、UI `e8791646`、Rust/Cargo `1.99.1`，共 51 个 workspace members。现有 fmt、三个 xtask 门禁和 24 个 xtask 测试已有通过记录。完整 Release 上次以 `-15` 结束。当前 models/error 仍引入运行时、Web、ORM，控制协调器持有 DB，SDK 工厂的 C 入口仍传递 Rust trait object。P00 在实际工作区重新绑定这些基线。[现行 CI][ci] · [控制协调器][control] · [原生工厂][factory]

## 二、按依赖顺序实施

| 顺序                     | 交付内容                                                                                                                  | 退出证据                                                                           |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| **P00 基线**             | 冻结 root/UI、锁、工具链、patch、构建参数、宿主和插件摘要。登记十驱动、四北向、UI、bench、脚本与真实对端。                | 原始失败、实际终态、可重算清单和改造前五轮性能数据。                               |
| **P01.A 工程门禁**       | 先建立 11 项代码范式与 32 项 AR/RS/FD/CT 规则的好例、坏例，再实现 Cargo、AST、实际宏展开及编译检查。接入七个 xtask 入口。 | 坏例命中预期规则和符号，好例可证明已扫描。保存首次全仓红单。                       |
| **P01.B 类型与持久化**   | 纯化 models/error，分开公共插件 wire、私有管理契约与宿主领域 ports。Entity、SQL 映射和事务由 repository 的私有边界拥有。  | 依赖图、外部编译反例、真实 SQLite 提交/回滚/重启、Schema/TS 一致。                 |
| **P01.C 控制与装配**     | Application 拥有生命周期，八个 bundles 仅负责装配，Web 一次构造共享服务。控制 guard 绑定操作、调用代际和真实 owner。      | 旧 guard、晚完成、poison、等待者断开、部分启动回滚和重复停机均有真实状态断言。     |
| **P01.D 全仓切换与发行** | 十驱动、四北向、宏、UI、bench、配置与脚本一次迁移到定义路径。切换统一 C ABI，冻结宿主后验证仓外独立插件。                 | 全仓门禁归零，业务及性能通过，SDK `0.2.0` 正式发布并由两个仓外工程从公共索引实装。 |

## 三、固定公共接口与业务语义

1. **代码范式。** 逐项覆盖定义路径、宏、模块头与 import 树、block/glob/别名、无参与一元行为、多输入 owner、薄转发、长命名、错误与 lint、unsafe、inline 与性能声明。硬规则、语义审查和实跑分别留证。改宏、callee、契约、feature 或 profile 后，关联证据失效。
2. **公共 SDK。** 公开 `ng-gateway-error`、`ng-gateway-models`、`ng-gateway-plugin-wire`、`ng-gateway-sdk` 四个 `0.2.0` 包。内置和仓外扩展共用定宽 C ABI、opaque handle、明确回调及释放函数。运行时所有权留在对应镜像，跨库数据有显式 lease。
3. **管理契约。** 管理 HTTP/WS 采用 snake_case，宽整数采用类型化十进制字符串。分页默认 1/50、上限 500，历史 cursor 绑定查询与权限。Patch 区分保持、赋值、清空。凭证、状态和调解使用独立命令。Rust roots 分别生成输入/输出 Schema 和 TS。
4. **运行语义。** 批次一次发布，控制发送先取得耐久 grant。等待者离开只终止等待，未决物理占用和真实执行预算继续由执行方持有。15 条不变量分别登记本阶段 case 和后续阶段义务。

## 四、验收与公开发行

- **工程与业务。** Hard、未处置或过期 Review、unsupported、缺少必需 case 四项均为零。完成合法平台/feature、严格 Clippy、完整 Release、真实宿主、SQLite、UI/浏览器和恢复验证。
- **性能。** 同机同 profile 同负载至少五对。零规则吞吐降幅、ingress p99 增幅各以 5% 为上限，保留全部原始轮次。
- **仓外与发行。** 先用实际 .crate 在隔离 registry 排演，再正式发布并从空缓存复验。分别从公共 crates.io 构建南向和北向插件，通过实际安装入口装入同一份宿主。公开参考宿主按 OCI digest 提供，包含嵌入式 UI、Modbus、ThingsBoard。整机产品发行和实机容量认证归 P10/P11。

---

**实施细则与逐项依据**

**状态**　用户已批准 V2 并授权在主仓实施。2026-11-24 已批准测试与观测输入使用原生文件名的有限修订。原版及本次批准记录见执行账本。  
**目标**　在一次全仓切换中建立可执行的工程规范、纯领域与管理契约、显式装配，以及可在同版已构建宿主上独立安装的正式 SDK 0.2.0。  
**技术栈**　Rust 1.99.1、Cargo resolver 2、syn、rust-analyzer 语义分析、Actix、Tokio、SeaORM/SQLite、Serde/Schemars、TypeScript、Vitest、Playwright。  
**实施约束**　单一写者，按本文工作包顺序留存原始失败和修复终态。每个切片开始和结束更新 TODO。业务、源码、发布和设备认证各按自己的证据签收。

## 1. 审阅范围与已经核实的起点

本版保留上一版的全仓切换、独立安装、公共 crates.io 正式版 `0.2.0`、公共参考宿主及 P10/P11 整机发行边界。新增的执行要求是将每个范式落到可复查的判定、合法近例、最小反例、实际调用方和证据失效条件。原始范围为 T03–T11、T14、T16、T19、T32、T50、T54、T57–T60、T65。[P01 正文][phase] · [工作项来源][trace] · [P00 输入][p00]

| 实际输入                                                                                                                                                                                         | 对实施的影响                                                                                                                                                                                                                                                                                                                     |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 根仓 `4a60f5659dea89761e947d323e8a271a7924fef1`，UI `e8791646573211ea979dce0b1c69499b19da1568`，Cargo.lock SHA-256 `481fa7d14929546541593d499fd056a6eeb62f832b3a2cb5a86ed4254ba8066c`            | 本次复核为 51 个 workspace members、41 个自有包、209 个 Cargo targets。根仓已有 `deploy/env/.env` 修改。P00 以实际工作文件和子仓库重算身份，敏感输入仅在私有证据侧处理。                                                                                                                                                         |
| 上一轮在本工作区通过 fmt、24 个 xtask 测试和三个现行门禁。公开路径门禁报告 951 个源文件，布局门禁报告 146 个自有集成目标                                                                         | 现有静态检查用 `metadata --no-deps --all-features`，包名以 `ng-` 开头且只递归 `src` 的选择器不能覆盖 build script、独立 target 和实际依赖闭包。现有 bench 已区分 Modbus/OPC UA，并检查非法组合。完整 Release 历史运行的退出码为 `-15`。[metadata 入口][oldmeta] · [路径检查][oldpaths] · [现行 CI][ci] · [历史终态][release-old] |
| 现有 models 有 ORM、Actix、Tokio、SDK 依赖，Web 依赖具体服务，Core 控制持有 DB。`ActiveControl::drop` 只比对 Weak，锁 poison 仅记日志。SDK 工厂用 `void*` 传入 Rust trait object 结果槽          | 分别作为依赖反转、控制故障封锁和原生 ABI 重建的起始反例。上一次 Linux/macOS 依赖图核验可定位，切换后的接受以新产物为准。[模型依赖][models-toml] · [控制 guard][control] · [工厂槽位][factory]                                                                                                                                    |
| 本次用锁定 rustc 完成 8 个微型编译探针。`use Trait as _`、`pub(self) use`、宏转发、同名类型角色别名、closure 内 use、嵌套模块同名解析均能编译。孤儿 impl 和私有字段伪造分别得到 `E0117`、`E0451` | 编译成功仍可能命中项目 Hard。拒绝型编译 fixture 要匹配诊断码和预期符号，避免因无关错误“通过”。                                                                                                                                                                                                                                   |
| 本次用内存 SQLite 3.54.0 验证相同时间戳翻页。末行 `(11,3)` 后按 `(tick,seq)` 得 `(11,4),(11,5),(12,6)`，单独按 `tick > 11` 丢前两行。复合索引查询计划显示 `SEARCH … USING COVERING INDEX`        | 这是查询形状的研究反例。CT002 上线验收还要用网关实际 SQLite、权限、业务表、实际索引和并发插入。[SQLite 行值分页][rowvalue]                                                                                                                                                                                                       |
| 计划文档与 roadmap 被根仓 ignore，规范中 `AR009` 错入 `INV13` 行，现有稳定目录只有 31 项。oxide-arb 有按 generated 注释跳过函数审计的分支                                                        | 确认后修复 P01 原文，保留原 31 个 ID，给已明确的南向专项补 `AR009`，合计 32 项。CI 规范、fixture 和 case 注册表进入受版本控制的 xtask 目录。参考实现只用于理解机制。[错排位置][ar009] · [南向专项][south] · [参考审计][oxide-fd]                                                                                                 |

## 2. 代码范式的 11 项裁决

下面列出每一点为什么这样判，以及哪种看似合理的自动修复会损害语义。第 4 节给出每个稳定规则的正反例。这里的零 re-export、命名超过四词进入审查、inline 须有实测等属于本项目政策。Rust 上游解释语言行为，网关政策决定收敛到哪个子集。

| 原文序号             | 实施决策与判定依据                                                                                                                                                                                                                                                                             | 真实落点或易错边界                                                                                                                                                                                                                                                                   |
| -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| 1 唯一定义路径       | 自有普通 item 只从实际定义模块访问。`pub use`、所有显式受限 `pub(…) use`、glob 转发、公开 extern-crate 转发、兼容 type/旧 parser/旧路由入口均清零。`pub(self)` 在 Rust 等价于私有，此处仍按项目的显式可见性 use 规则拒绝。领域类型别名须有独立含义且未制造旧公开入口。                         | 同时验证原路径编译成功、旧路径在独立调用方得到指定未解析符号、旧 wire 输入得到规定拒绝。文件中没有 `pub use` 无法证明宏未生成转发。[Rust 可见性][visibility] · [Rust use][use] · [现有路径检查][oldpaths]                                                                            |
| 2 宏与消费者         | declarative 宏的本 crate 引用使用 `$crate` 加定义路径，proc macro 的展开按调用位置解析。为外部依赖明确声明直接依赖及其 Cargo 名称。SDK 声明宏引用第三方 crate 时显式传入路径。需要产生第三方路径的自有 proc macro 按调用方 manifest 的有效依赖名称解析，重命名消费者作为发布必测。             | 在仓外将 SDK 重命名，令同名本地模块遮蔽默认名称，验证宏仍解析到正确源。缺直接依赖、生成 facade 或调用私有 item 必须产生对应诊断。`#[macro_export]` 的语言根出口可用，第二个转发出口禁止。[宏卫生][macro] · [proc macro][proc] · [当前工厂][factory]                                  |
| 3 import 树与模块头  | 每个文件模块和 inline 模块独立判断。允许模块文档、inner attributes、模块声明及必须在词法使用前出现的 macro 定义。imports 进入首段，在第一个业务 item 前结束。只有解析根、可见性与属性语义相同的 import 可合并。不擅自等价化不同的 cfg 表达式。保留绝对路径、`self`、`super` 的解析身份。       | 现有 Core 有两个同根 models import，common 的 settings 有重复分组。具体修复后逐目标编译。不同 `cfg` 的同行为 import 强行合并可能只在另一个平台编译失败。[作用域][scopes] · [cfg_attr][cfg] · [Core imports][core-import]                                                             |
| 4 block、glob、别名  | 检查 fn/method、closure、async/const/unsafe block 及嵌套 item。生产 glob 一律拒绝，独立测试模块头可使用测试 glob。重命名检查按 namespace、trait 方法解析和真实使用位置判定。`use Trait as _` 可使扩展方法参与解析，单独建合法例。                                                              | `base64::Engine as _` 有真实语言语义。`StdMutex` 在同时使用 Tokio Mutex 的模块有区分两类锁的作用。把生产模块通过 `--test` 编译也不能取得测试源豁免。[匿名 import][use] · [样本值代码][value] · [锁的调用方][core-import]                                                             |
| 5 无参工厂与一元行为 | 自有名义类型的无参、无上下文构造归返回类型。仅在“唯一正常默认值、无失败、无环境条件”同时成立时实现 `Default`。一元函数先核实谁定义输入含义和不变量。纯数值或 slice kernel、foreign type 和测试场景构造分别判断。                                                                               | `ConnectionConfig::default` 与产生实际 SQL 选择范围的 `current_publications()` 都无参，后者归查询 owner，不能给外部 SQL 类型添加虚假的 Default。[Default][default] · [S7 配置][s7] · [查询构造][eng-query]                                                                           |
| 6 多输入行为         | 先写清谁有权改变什么状态、失败前后谁持有资源，再选择该 owner 的方法、返回类型的构造器或已存在的稳定 input value。对对称运算记录交换律/溢出/错误语义后再考虑运算 trait。                                                                                                                        | 工程发布同时涉及权限、expected revision、变更与事务，应按同一发布用例维护不变量。将所有 free fn 机械挂到第一个参数或新建一次性 extension trait 均不满足此项。[Rust 实现与 coherence][impl] · [工程发布调用][eng-query]                                                               |
| 7 薄转发             | 对参数、callee、返回/错误、await、drop 时序、可见性和所需 trait/ABI 签名逐项比较。只有没有独立契约的精确转发可判 Hard。新增无关日志不能使它成为业务边界。真实权限复核、事务、资源持有、协议适配或对外 trait 实现须提供其可观察行为。                                                           | `configure_public_routes` 是注册适配候选，先检查路由调用与 `ServiceConfig` 回调，再定去留。`BackingOwner::consume` 在 await 前后持有 receipt，挪动 Drop 会改变取消行为。[路由注册][web-routes] · [载荷保持][retained] · [Rust 作用域与析构][drop]                                    |
| 8 长函数名           | 用锁定的 `heck 0.5.0` 单词边界，去 `r#`、处理下划线/缩写，词数超过四只产生 Review。按“领域动作、对象、必要限定”审查。测试可保留能说明故障因果的名称。外部 trait 或导出符号按真实绑定登记。                                                                                                     | `snapshot_readers_cannot_observe_a_batch_between_device_envelopes` 描述了重要并发反例。保留时绑定该测试及断言，重命名不通过压缩词或移动到宏逃过审查。[命名惯例][naming] · [分词实现][heck] · [实际并发测试][batch-read]                                                              |
| 9 失败与 lint        | 确认解析到 `Result/Option::unwrap/expect` 及项目包装的真实语义。生产可失败路径必须 typed propagation 或显式处理。测试 setup 可有必要且有意义的 expect。追踪 `.ok()`、默认值、字符串和单位类型是否抹去一次真实失败。检查 attributes、cfg_attr、宿主/CI 的 lint 参数和 package/workspace lints。 | `SortParams::order` 对明确允许缺省的 Option 取默认，语义成立。`From<NGError> for ()` 与事务错误 `to_string()` 丢失因果链，必须迁移调用方。仅将 allow 改写为 expect 同样会抑制目标 lint。[Rust lint 等级][lint] · [expect 的语义][diag] · [错误来源][error] · [实际错误转换][err-src] |
| 10 unsafe            | models、domain、contracts、业务/协议纯内核按 crate 或纯模块 `forbid(unsafe_code)`。既有混合 crate 中逐项登记必要 native/platform 边界，抽到专责适配模块。检查 unsafe fn/block/impl/trait、外部符号及相应导出属性，记录调用者/被调者、布局、生命周期、回调线程和释放者。                        | 源码相同的两端共享 Rust 结果槽的现有前提，在仓外独立构建时消失。统一 C ABI 需要 layout 断言、错版拒绝、回调停用与最后引用释放测试。对上游生成细节登记来源，对项目暴露出的不安全接口检查真实表面。[Rust unsafe][unsafe] · [FFI 回调][ffi] · [当前工厂][factory]                       |
| 11 inline 与性能声明 | `inline(always)` 为 Hard。`inline`、`inline(never)` 等有意改变内联策略的场所分别登记目的，普通 `inline` 无可重复源码/profile 基准即失败。完整路径上的“lock-free/零分配/零拷贝”必须标明起点、终点、对象、工作负载、分配/锁/复制观测。Rust 属性本身只是优化提示。                                | `NGValue` 有多个 `#[inline]`。ArcSwap 同步读使用 guard，需要跨 await、返回或存储才持有所有权。测试同时覆盖载荷别名、旧对象延迟释放和竞争。已复核本锁实际选中 `arc-swap 1.9.3`。[内联语义][inline] · [ArcSwap 限制][arcswap] · [现有值和路由][value]                                  |

## 3. 检查器如何证明自己看到了全部相关代码

1. **锁定来源和构建单元。** 从 `cargo metadata --locked --format-version 1` 得到 workspace/package/target、依赖重命名和 `resolve`。按实际目标及 feature 分别取图，与选中 package 的 `cargo tree`、真实 `cargo check/build --message-format=json` 交叉验证。分别记录 normal、build、proc-macro、dev、host 与 target。workspace feature 合并后的集合不能证明单独发布的 SDK 依赖闭包。P00 归类第一方、原样上游、自有 patch、工具和 fixture。清单以实际路径、上游版本与修改 hunk 识别。[Cargo 元数据][metadata] · [resolver 2][resolver] · [Cargo 构建消息][cargo-tools]
2. **展开真实模块图。** 由 target 的 `src_path` 遍历 inline/out-of-line mod、`#[path]`、cfg_attr、include!、build.rs 及其真实 `OUT_DIR` 产物。相同文件可被多个模块或目标以不同 cfg 引入，保留各自身份。另对仓内自有 Rust 源做覆盖对账，孤立旧文件登记并删除或找到合法入口。解析宏输入的字符串与注释只作数据处理。编译的示例/doctest 与负向 fixture 分别登记。原样第三方实现按上游身份核实，自有 patch 增量及其暴露给业务的边界纳入检查。[条件编译][cfg] · [build scripts][buildscript] · [doctest][doctest]
3. **语法、解析、编译各负其责。** 轻量 xtask 使用现有锁定 `syn 3.0.9` 的 Visitor/UseTree。独立的开发工具 `ng-gateway-xtask/semantic/` 运行 rust-analyzer 的 Cargo loader/HIR，按同版 `ra_ap_*` 锁依赖，读取同 toolchain 的 proc-macro server、build-script cfg、生成源和 target 配置。采集 resolved definition、方法/trait、泛型/关联类型、宏展开和来源映射。工作包 A 先用小工作区校准再用于产品。真实 rustc 正反编译负责命名可见性、coherence 和消费者可构建性。`cargo expand` 的文本可辅助定位，其输出会丢失语言信息，不用作单独的合格依据。[syn Visitor][syn] · [rust-analyzer 架构][ra] · [HIR Semantics][hir] · [cargo-expand 限制][expand]
4. **明确裁决。** Hard 须给出可复核的结构、已解析身份、编译结论或缺少必需描述符。语义可解析、但 owner 或真实边界需要工程判断时产生 Review。解析器不支持、宏来源不明、目标缺失、编译器与语义结果矛盾属于覆盖失败，不能转成可批准的 Review。事务、资源释放和性能对应实跑 case。所有 required case 的实际执行数与身份一一核对。
5. **让反例独立于实现。** fixture 按用例保存原生 `.rs`、`Cargo.toml`、JSON、TypeScript、JavaScript 和必要锁文件。完整用例拥有可直接识别的 Cargo 目录，独立断言保存在 `expected.json` 或相应用例运行器。临时执行按登记用例的原生结构与 Git 可交付文件复制输入。测试程序和宿主观察器继续接受适用的源码规则。源码归属核对真实 Cargo target 和模块引用，并区分文本读取与 Rust 编译。坏例断言精确 rule、item、span、severity 和退出状态。编译坏例核对诊断码和符号。好例核对目标已被扫描且没有误报。关键反例需撤掉规则或变更 fixture 后出现预期反转。缺依赖、编译环境错误或空集合不能满足坏例。[Cargo targets][targets] · [Cargo workspaces][workspaces] · [Rust 编译用例][rust-ui-tests]
6. **报告与处置可失效。** 每条 Finding 含 `rule_id`、severity、package/target/module/item、归因源与展开位置、原因、建议 owner、证据和 phase。按这些字段确定排序，text/JSON 同源，stdout 只放报告、stderr 放诊断。每个 Review 记录结论、理由、item/相关 callee、trait/契约、cfg 和 policy 的 digest 及证据。区分已修复、证据支持保留、待审和过期。改 callee、feature、宏定义、ABI、规则或相关 profile 会使受影响处置失效。没有永久名称/路径豁免，也没有批准 Hard 的入口。
7. **按失败原因阻断。** 命令成功要求报告完整、输入身份一致且本命令的退出条件成立。Hard、未处置/失效 Review（严格审计）、unsupported、缺 case、子进程非零/超时、生成物漂移或输入中途变化均非零。父进程使用单个绝对截止时间，限制输出并保留完整证据文件，取消时终止并回收所拥有的整个子进程组。报告明确区分 timeout、编译失败、行为失败及尚未到达的 required_phase。`architecture audit-functions --require-reviewed` 汇总同一输入身份的 AR/RS/FD/CT 全部 Review，验证各 producer 的完整性。功能审计自身的 FD 清单不能代替其他家族。CI 先生成 required reports，再严格汇总，缺少任一报告即失败。

8. **防止规则和期望一起被删。** 确认后的规则 ID、严重级别、required_phase、必需好坏例及阈值形成独立登记的验收基线。CI 以已接受版本的清单对照本次发现集，单独检测删除、降级、延后和缩小目标范围。不能从候选检查器自己的输出生成测试期望。删除检查和对应 fixture、把必需用例改成 ignored/仅列举、放宽 5% 阈值，各有负向门禁。涉及本版业务语义或退出条件的改动须列出影响并取得新裁决，正常的源码处置按已批准规则推进。

## 4. 32 项稳定规则的验收矩阵

表内每行是独立交付项。好例与坏例均为未来必建 fixture 的最小语义，实施时先保存检测器漏报或误报的 RED，再保存修复后的 GREEN。带“审”的条目必须验证“仅记录候选”和“严格模式因未处置失败”两个出口。行为类坏例须证明观察到的错误状态或被拒绝的动作。固定分组为 AR 9 项、RS 8 项、FD 7 项、CT 8 项。

### 4.1 架构与公开边界

| ID    | 可机器判定的规则                                                                                                                                                                                  | 应通过的近例                                                                                         | 必须命中的反例与判据                                                                                                                                                                              |
| ----- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| AR001 | 对每个合法构建单元按 crate 角色检查直接和传递边，分别检查发布包的 normal/build 闭包。SDK → 纯 models/plugin-wire，Web → 管理契约/窄 ports，Repository 实现 ports，静态 xtask 与重型宿主进程分离。 | 测试对端只经 dev edge 引入 Tokio。独立公共 SDK 能从 registry 解析。                                  | `models → helper → Tokio` 只在 Linux feature 下出现，或改名依赖引入 SeaORM。报告 target、feature、依赖 kind 和完整见证路径。                                                                      |
| AR002 | Entity、ActiveModel、SQL identifier、持久化枚举和查询构造器只存在私有持久化边界。递归检查公开字段、签名、泛型 bound、trait 关联类型和宏生成的 API。                                               | repository 内私有 SQL 映射，返回纯 projection。storage 内部负责 DDL 和连接。                         | 用 `type Row`、`impl Trait` 的公开约束、`Option<Vec<Model>>` 或 associated type 泄露 Entity。无权访问的外部调用方编译拒绝，合法 projection 客户端可编译。                                         |
| AR003 | Web 只拥有 transport、提取器和响应适配。对 Web 包的依赖、route 签名和状态类型做结构检查。缓存是否承载权威业务事实做语义审。                                                                       | HTTP body limit/extractor 在 Web。`Data<ManagementServices>` 在 factory 外一次构造并向 worker 克隆。 | handler 定义业务 DTO、持 DB/具体 manager 或在 Web cache 决定可取消资格。核对两名权限不同的用户与两个 worker 都看到正确投影。[Actix Data][actix] · [当前 worker 装配][web-state]                   |
| AR004 | 纯 models/domain 的传递依赖与公开字段不携带框架 I/O。contracts 的 wire root 递归穿透容器、generic、enum、trait bound 和手写 serializer。可信 principal/lease/registry 不得从输入构造。            | 不带 I/O 的状态机、有界同步 registry。wire View 仅输出经授权的事实。                                 | `Vec<Option<RuntimeHandle>>` 藏在 DTO 中，或对 authority 手写 Deserialize。即便 Schema 看起来只有字符串也拒绝。加外部构造反例。                                                                   |
| AR005 | 全部自有显式可见性 use、公开路径转发、glob/prelude 和清单中的旧 alias、parser/route 均由结构、解析和实际入口检查。                                                                                | `pub mod owner` 中的直接定义与普通私有 use。测试字符串包含“pub use”。                                | `pub(crate)` 换行、`pub(super)`、`pub(in …)`、`pub(self)`、宏产生的转发、公开旧 type alias 或双 parser 都被命中。旧消费者按指定符号失败。                                                         |
| AR006 | 隐式定位器、DB 获取、应用级 downcast、宽 Gateway、业务依赖持有整个 bundle 是 Hard。按实际类型及调用图归因，必要字段长期 `Option` 为审查项。                                                       | 私有 lifecycle 状态机在已结束时保存 None。SDK 中受审计的插件适配器有单独语义。                       | 把 `NGAppContext::instance` 改名藏进 helper，或把 DB 随 `Deps` 整体注入 handler。编译加实际装配双重验收。[当前全局 owner][global]                                                                 |
| AR007 | SDK 工厂宏、newtype/proc macro、生成出的导出与直接依赖完整登记。验证实际宏输入、展开及独立消费者的名称解析。                                                                                      | SDK 依赖改名后，两类工厂宏仍可使用定义路径。语言要求的宏原始出口唯一。                               | 宏只在本仓 workspace patch、隐式传递依赖、`export` 模块或同名局部 item 存在时编译。独立 fixture 锁定缺失包或错误符号。                                                                            |
| AR008 | 每一条 queue/task/spawn_blocking/native/SQL/cache/timer/旧快照及回调入口有 owner、count/bytes/work 或可证明的结构上界、预留点、释放点、取消和 drain。缺项 Hard，真实性实跑。                      | 相同原始预算随数据穿过 await，最后一个别名销毁后回收。                                               | 排队限数但不计在途字节、等待者 Drop 提前还额、报表声称取消但 blocking 任务仍运行。打满配额并阻塞实际 owner，验证拒绝和恢复。[Tokio blocking][blocking] · [真实预算对象][budget]                   |
| AR009 | 对已抽出纯内核的驱动，内核只承载 wire/地址/编解码/关联，真实 I/O、SDK session、framing/value 适配由其 owner 持有。按 manifest 边与模块来源识别。                                                  | `ng-proto-s7` 的纯帧与南向真实连接配对。合法 SDK `supervision::protocol` 导入。                      | 提取内核的驱动换目录名保留旧 parser、inline/cfg 重建 `mod protocol`，或让内核引 Tokio。已有六个内核的结构 fixture 一并迁移，并运行相应独立对端。[南向决定][south] · [现行专项反例][proto-fixture] |

### 4.2 Rust 源码范式

| ID    | 判定                                                                                                                                             | 应通过的近例                                                                            | 必须命中的反例与判据                                                                                                                            |
| ----- | ------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| RS001 | 单一模块头内，同一解析 root、visibility、attrs/cfg 的 imports 合树。规范化 UseTree 时保留 `self`、绝对路径、属性次序及注释归属。                 | 两个不同 cfg 的 std import。inline 子模块拥有自己的模块头。                             | 同组重复，业务 item 后才 use，或合并时丢 cfg。正例在各支持目标编译，反例带本模块和两处 span。                                                   |
| RS002 | 遍历所有可执行 block、closure、async、const、trait 默认方法和宏产生的项目代码。测试代码也遵守模块头规则。                                        | `#[cfg(test)] mod tests { use … }` 的模块头。                                           | closure 里、嵌套 block 里或在 fn 内造局部 mod 藏 import。包括 cfg 包装后的同项。                                                                |
| RS003 | 生产来源禁 glob。按可达编译入口和词法来源识别测试，正常生产源码在 `--test` 下仍是生产来源。                                                      | 专属集成测试/测试模块头里的 `use super::*`。精确的生产 trait import。                   | `pub` 省略的生产 `use domain::*`、测试 target 以 `#[path]` 重用的生产文件内 glob。宏/生成注释不豁免。                                           |
| RS004 | 明确的纯缩写/机械路径 alias 为 Hard。有真实 namespace 冲突或领域意义时审查解析身份和调用点。`as _` 检查 trait 参与的方法选择。                   | 同一模块的 std/Tokio Mutex 明确区分，或 trait 匿名导入确实使方法可调用。                | 无冲突时把内部唯一路径改名以保留旧业务名。伪造同名但实未使用的占位 import 仍失败。绝不自动按拼写删掉必要扩展方法。                              |
| RS005 | 生产可失败的 unwrap/expect、已知错误路径吞并为成功是 Hard。解析到自定义同名方法或受上下文影响的默认值先审证。                                    | 批准的 Option 缺省排序。错误转稳定 code 同时保留内部 cause。测试 setup 有明确失败语义。 | DB 失败变空 Vec、外部解析 `unwrap`、`let _ = …` 丢必需提交错误。用实际失败验证状态和 cause。未断言真实错误的测试 setup 补到位。                 |
| RS006 | 扫描 `allow/expect`、嵌套 `cfg_attr`、crate 内属性、workspace/package lint 配置与自有 CI 命令。禁对 clippy/unused 的掩盖，以及对目标规则的降级。 | 提高 lint 等级、移除死代码、将专属 helper 放到真正测试模块。                            | `cfg_attr(feature=…,expect(clippy::…))`、`allow(unused)`、自有编译命令用 `-A` 或 `--cap-lints` 掩盖问题。Cargo 对外部依赖的固有处理按来源记录。 |
| RS007 | 每条有效 unsafe 边界绑定 item、代码、协议、责任侧、测试及 ABI。纯层开启 forbid。未登记、过期或越界使用均 Hard，内存安全仍需行为和人工审。        | 对齐/长度、ownership、异步回调终止、panic 边界均有论证的本地 native adapter。           | 在业务 helper 中加 unsafe，或改 ABI 字段/释放函数后沿用旧证明。错误 target/回调世代拒绝，释放发生在约定 owner。[Rust 布局][layout] · [FFI][ffi] |
| RS008 | `inline(always)` 禁止。`#[inline]` 绑定函数、调用者、产物和重复 A/B。对 lock-free/零分配/零拷贝等声明检查相应观测范围。                          | 移除无证据 inline。经实测保留且 profile/target 匹配的特定热点。                         | 只提交微基准却声称端到端零分配，或在 LTO/调用点变化后复用旧结果。结构缺证 Hard，性能 case 独立判断。                                            |

### 4.3 函数设计与所有权

| ID    | 判定                                                                                                                           | 应通过的近例                                                                            | 必须命中的反例与判据                                                                                                                                                                                      |
| ----- | ------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| FD001 | 超四词只产 Review。保留有诊断价值的场景名称或受外部 trait/ABI 约束名称。                                                       | 四词通过。长测试名经源绑定处置后通过严格审计。                                          | 同一长名称首次未处置时严格模式非零。修改测试要证明的行为后旧处置失效。单靠词数绝不产 Hard。                                                                                                               |
| FD002 | 已解析到本地名义返回类型、无上下文且确是构造的 free factory 归返回类型。完全等价时用 Default。                                 | 有失败/资源准入的 `try_new`。测试构造不同于正常默认并有场景意义。读取环境的装配 owner。 | 生产 free fn 返回本地类型固定默认值，保留并行 `make_default_x`。用同名外部返回类型作反例，防止尾名匹配。                                                                                                  |
| FD003 | 一元行为随真实语义 owner。固有 impl、Drop、上下文无关判断与定义同归属。                                                        | 纯 slice 算法、外部类型适配和 trait 必需回调。上下文不独立的行为留给其适配层。          | 本地类型固有状态判断散落 free fn。遇到跨 crate orphan 禁止时改所有权，禁止为了过门禁新造 extension trait。                                                                                                |
| FD004 | 多输入先确定谁维护不变量、事务或构造结果。默认 Review，需要业务判定的参数次序不得判 Hard。                                     | repository 负责原子 publication。带授权的投影由拥有授权上下文的服务执行。               | 因首参是 ID 就把发布授权挂到 ID，或为单次调用制造无语义 input struct。审查写出状态改变点、失败边界和所有者。                                                                                              |
| FD005 | 解析 exact forward 的唯一 callee。检查入参、结果/错误、同步/async、Drop、框架签名和可见性。无语义转发 Hard，有真实边界则审查。 | `BackingOwner::consume`、Actix extractor、保留 cause 的协议适配。                       | 仅 `target(args)`、仅同义 `.await` 且无额外契约，或添加无用日志包装旧 API。取消/析构时机改变必须通过行为测试后裁决。                                                                                      |
| FD006 | 唯一、无上下文且保持语义的转换用 From/TryFrom，canonical 文本用 FromStr/Display。上下文/权限/协议解释用具名方法。              | 协议字节序、时区、授权投影有显式语境。带合法非默认编码策略的序列化入口。                | 同一对类型保留 `try_to_x` 与 `TryFrom`。`SortOrder → sea_orm::Order` 移至 repository 时两端都外部，使用私有 SQL 映射或已有本地 record，不写违反 orphan 的 impl。[当前 SortOrder][sort] · [转换语义][from] |
| FD007 | 每条持久化/服务 I/O 由有状态 repository 或具体事务用例负责。连接不进入业务服务或 Web 的公开泛型。                              | 私有同步 SQL 构造器供事务 owner 使用。独立 port 返回纯记录/提交事实。                   | free DB helper 对外传 `&ConnectionTrait`、公开 Select，或拆两个事务分别写事件与投影。外部 caller 编译和实际 SQLite 回滚共同证明。                                                                         |

### 4.4 DTO、错误与管理契约

| ID    | 判定                                                                                                                                                                                                                                               | 应通过的近例                                                                                      | 必须命中的反例与判据                                                                                                                                                                                        |
| ----- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| CT001 | 按 Request、Command、Record/Projection、View 登记每个实际角色和授权时点。外部请求不可反序列化可信 authority。                                                                                                                                      | Request 校验后形成 command。执行前重新验凭证、授权代际、revision、deadline 和物理占用。           | body 中伪造 principal/可取消/已提交，或登录后撤权仍可执行。观察真实拒绝和零新增执行事实。[现有撤权回归][revocation]                                                                                         |
| CT002 | PageWindow 默认页 1、size 50、上限 500。合法语法中的 0/超限返回 typed 422，格式错误按 400。历史使用有索引的稳定顺序与唯一 tie-breaker，游标绑定查询/权限范围，首屏固定历史序列上界，后续在同一上界内继续并重验权限。分页算术溢出返回 typed error。 | 缺省、1/500 边界正常。相同时间戳、并发追加、不同 scope、权限变更均有确定行为。                    | 非法值静默 clamp、无 tie-breaker 漏行、换用户/过滤器套游标、深 OFFSET。实际 DB 比对行身份和 EXPLAIN。真实模型已有唯一 sequence 时优先用它。                                                                 |
| CT003 | `Patch<T>` 为保持/赋值，显式 null 拒绝。`NullablePatch<T>` 为保持/赋值/清空。区分字段遗漏与 null，状态/凭证/调解使用独立命令。                                                                                                                     | 每种状态经 serde、生成 TS、真实 mutation 后回读一致。                                             | 单层 Option 把遗漏和 null 混同，或通用 patch 改密/调解。验证原状态和审计记录。[Serde 字段][serde] · [双层 Option 适配语义][nullable]                                                                        |
| CT004 | 追踪 serializer→值/字节→deserializer 的实际数据流。内部同构搬运 Hard。真实 wire、持久 JSON、协议解析和契约测试记录其边界。                                                                                                                         | 测试对同一 wire 做 encode/decode 检查。数据库文档带 schema 身份及预算。                           | A → JSON → 同构 B 藏在跨 helper 中。两处 serde 调用彼此无数据流是合法近例，不能按字符串共现判错。                                                                                                           |
| CT005 | 保留稳定 code、安全 detail、结构化字段和内部 cause。SQL/Actix/Tokio 适配由本地 owner 完成，内部 error 不把框架带回纯层。                                                                                                                           | typed error 链可沿 `Error::source()` 追到原始失败，对外响应移除敏感细节。                         | `From<Error> for ()`、日志后 `Ok(empty)`、只有字符串的数据库错误、改写第一失败为次要清理错误。断言原 cause/顺序/副作用。[当前错误链][err-src]                                                               |
| CT006 | 400 语法、401 未认证、403 未授权、404 不存在、409 CAS/幂等内容/occupancy 冲突、410 未登记意图提交窗关闭、413 body/工程大小、422 业务输入、429 请求准入、503 服务/耐久容量。意外内部错误保留安全 500。对已登记操作通过 operation 资源返回原事实。   | HTTP waiter 断开后实际操作仍可按原 operation ID 查询。413/429/503 分别由对应资源条件触发。        | 将等待超时写为物理失败、将已登记旧意图变成新资格、大小超限和服务容量都映射同码。P01 做十类 adapter HTTP 契约及已实现路径真 SQLite。完整 epoch/窗口行为登记 P09 必须实跑。[HTTP 语义][http] · [429][http429] |
| CT007 | 按明确 wire root 分别生成 serde 输入/输出 Schema，再派生 TS。禁嵌套 runtime/authority。生成器与选项锁定且只在工具侧运行。                                                                                                                          | Rust root → 输入/输出 Schema → TS → UI 消费方编译，重复生成内容相同。                             | 根遗漏、generic 内藏 permit、手工改 TS、把仅输出的字段当输入。比较字节摘要、实际 serde 正反向量和 TypeScript 负编译。[Schemars contract][schemars] · [TS 生成器][tsgen]                                     |
| CT008 | 管理 HTTP/WS 保持 snake_case。i64/u64/i128/u128 保持有类型的十进制字符串。样本区分数值、质量、freshness、源时间、接收/接纳时间与 origin。工业标准协议字段按真实规范。                                                                              | 0、负数、±2^53 边缘、各类型最大/最小、未知/缺失/null、同值异质量、重复观测均经 Rust/TS/对端核对。 | JSON number 损失高位、静默接受旧 camelCase 导致业务字段回落默认，或给未知时间补当前时间。检查实际持久/外发值与 UI 显示。[JSON 互操作边界][json] · [现有时间回归][sampletime]                                |

## 5. INV01–INV15 的业务回归台账

每行在 registry 内展开为 `package/target/exact-case + legal_cfg + required_phase + evidence_kind`。下列是已定位的入口和要补的行为。重构导致 case 迁移时保留旧身份映射及原始失败，迁移后重新枚举和运行。没有现成功能的行区分“P01 契约可验”和“后续业务待验”。已存在的资源告警、控制、工程、WS 行为在 P01 即为必测。

| ID    | P01 要观察的业务事实                                                                                                                          | 对照入口或后续资格                                                                                              |
| ----- | --------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| INV01 | 两设备一批，其中一项预算/校验失败则整批拒绝。并发读取只能看见发布前或发布后。                                                                 | [跨设备拒绝][batch] · [并发快照][batch-read]。P05/P07 增加新路径。                                              |
| INV02 | 注册、部署、源观测、控制 invocation、发送 attempt/ACK 分别有类型身份。旧结果、重连前 ACK、删除重建的 ID 和代际溢出均不能写入新代际。          | [旧 ACK][ack] · [旧配置完成][oldrev]。新代际能力分别在 P04–P09 实跑。                                           |
| INV03 | 同值且质量变化可见。重复观测刷新 observation，保留正确 state/source clock。明确未知与缺失。                                                   | [重复观测][repeat] · [源质量与原始值][quality-test] · [协议时间编码][sampletime]。                              |
| INV04 | 断开 HTTP、取消等待、队列 deadline、已开始 blocking/native/SQL 四条路径分别验证。只有真实完成或可证实退出后才释放工作资源。                   | [SQL 与 shutdown][blocking-test] · [native 工作登记][native-work]。                                             |
| INV05 | 耐久 grant 必须先于物理 send。已登记、已发送、部分完成与未知各自保真。以独立对端计数确认拒绝或撤权后零次新发送，晚完成仍按原 operation 查询。 | [物理占用][occupancy] · [取消与发送竞争][cancelrace] · [晚完成][late]。P09 扩展提交窗口。                       |
| INV06 | 定义 `AlarmCommit` 输入、固定 event ID、occurrence/projection/delivery/capacity 的单次事务意图和未知提交结果。当前配额告警跑真 SQLite 回归。  | [现有配额告警事务][alarm]。P02 建 schema，P08 对新的告警事务执行崩溃、按原 ID 回查、去重和交付。各自登记 case。 |
| INV07 | 工作入口计入排队、执行、保留、回调与退役阶段。采取 count/bytes/work 或可证明的结构边界，压满时可观测拒绝，shutdown 后按 owner 对账。          | [预算根][budget] · [原生镜像配额][native-bytes]。现有 quota 全部回归，P03 补整机账本。                          |
| INV08 | 替换 snapshot/payload 前同时承担原对象和新对象的峰值。旧别名存在仍有效且计费，最后引用销毁后释放。                                            | [旧别名峰值][alias] · [collection binary 共享][binary]。逻辑预算和 RSS 分别记录。                               |
| INV09 | 部分 startup 的已构造 owner 逆序关闭，始终沿一个绝对 deadline。重复 stop 和 waiter 取消不会复活 deadline 或丢掉原错误。                       | [构造取消][start-test] · [停机 deadline][stop-test]。离线 durable pending 按可恢复状态退出。                    |
| INV10 | 同步读持 guard。跨 await/任务/存储/返回的快照有独立所有权。核对每个 `load_full` 的真实作用域、旧对象存留、引用计数和端到端负载。              | [现有路由快照][router] · [ArcSwap 局限][arcswap]。只在证据覆盖的路径发布性能声明。                              |
| INV11 | AR005/AR007 扫描源、宏和消费者。定义路径成功，第二路径、兼容 shim 与旧 parser 实际失败。                                                      | [现有公开路径检测][oldpaths] · [宏卫生][macro]。                                                                |
| INV12 | FD002–FD007 对照类型 owner、固有 impl/Drop、coherence 和转换语义。权限投影、工程解析和协议解释有明确输入上下文。                              | [SortOrder 映射][sort] · [coherence][impl]。在真实 crate 边界编译新旧 caller。                                  |
| INV13 | RS001–RS004、FD002–FD005 处理导入、工厂和转发，AR009 约束南向内核、会话和连接 owner。                                                         | [模块规范][south]。同步跑六个已提取内核和十个驱动各自适用的真实入口。                                           |
| INV14 | FD001 有审查，RS005/006/008 正反例覆盖错误、lint 和内联。严格模式下待审与过期均为零。                                                         | [实际 suppression 与排序][sort-file] · [现有长名测试][batch-read]。                                             |
| INV15 | native/platform 的最小 unsafe 面有逐项证据，纯层 forbid。认证、撤权、可信身份和物理控制的失败路径都必须观察到拒绝。                           | [已有撤权行为][revocation] · [FFI 生命周期][ffi]。release `panic=abort` 的进程故障用子进程验收。                |

**资源和热路径的附属检查。** 复制 UUID/固定摘要等小 Copy 身份按值传递，Clippy `clone_on_copy` 与实际类型检查共同验证。`Arc<T>` 的显式复制使用 `Arc::clone`。同步计算借用 `&T`/`&[T]`，跨任务共享可观的大型不可变数据沿真实 backing 转移，审查 `Arc<[T]>` 或已有受预算表示。队列、`spawn_blocking`、线程池/并行工作不能将预算释放早于实际执行终态。准入发生在分配/入队前，接收端能够证明 lease 和最终 backing 的对应关系。用 RS008/AR008、INV04/07/08/10 记录判定和度量，不给工业浮点样本套用金融金额类型约束。[Arc][arc] · [Tokio 预留][sender] · [当前 backing owner][retained]

## 6. 逐包实施顺序和完成条件

确认后将本版裁决写回原 P01 第 3–6、8–12 节，修 `INV13/AR009`，每个基础义务仍在 P01 正文和退出条件出现。规则目录、目标矩阵、Review 与 case 登记的机器输入由 `ng-gateway-xtask/policy/` 唯一维护。阶段文档说明意图并引用相同 ID。更新依赖图和公共/私有包归属时同步修 [目标架构][target-arch]、[验收矩阵][capacity] 的相应行。裁决变更必须指出被推翻的反例、新证据、影响的规则/调用方及需要重跑的 gate。

| 工作包                | 实施动作与主要入口                                                                                                                                                                                                                                                                                                                                                                                                                                    | 当前切片交接时必须有                                                                                                                                                                                                                                         |
| --------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| P00 基线冻结          | 冻结 root/UI 的内容身份、锁、工具链、实际 cfg/feature、上游 patch、开发与 Linux 制品、真实嵌入 UI。按十驱动、四北向、Web、bench、脚本登记 caller 与现有能力。捕获同机五次性能对照。若旧代码缺观测点，先冻结同一测量定义和独立 observer，在隔离基线及候选上使用相同测量输入。                                                                                                                                                                          | source/产物清单、基线 checks、失败分类、case 与运行条件、五轮原始分布。既有 `-15` 保留。硬件认证输入归 P11。                                                                                                                                                 |
| A1 引擎与自证         | 在 `ng-gateway-xtask/src/architecture/` 建 source index、rule/report，在 `ng-gateway-xtask/semantic/` 建独立工具，不把 HIR 或业务栈链接进静态 CLI。先用 cfg 切换、shadow、renamed dependency、build.rs include、声明宏/proc macro 五类来源跑通来源与定义校准。各 `ra_ap_*` 以 `=0.0.358` 作为本次资格候选，已查公开包的 MSRV 为 1.98。只有匹配 1.99.1 的真实宏服务、构建单元和编译 fixture 全部通过才建立锁定资格。                                   | 解析失败必须以真实失败退出。出具每个 fixture 的解析身份、展开来源和 rustc 交叉结果。该工具资格当前待实现和实跑。                                                                                                                                             |
| A2 范式先行           | 按 AR→RS→FD→CT 实现第 4 节，先独立冻结期望，再实现每条检查。合并 `protocol_boundary.rs`、`sdk_public_paths.rs`、`test_layout.rs` 的有效能力，迁 CI、脚本、说明和调用方，验证旧 architecture 子命令失效。保留 build/stage-ui/verify-ui 等实际构建用途。                                                                                                                                                                                                | 32 个 ID 各有好例/坏例和归因。对当前实际工作区跑出首次完整违规与待审清单，保存此时的真实红单。                                                                                                                                                               |
| A3 工程命令           | 在 `ng-gateway-xtask/src/{contracts,config,schema,system,performance}/` 实现真实编排。contracts 读明确 wire roots，config 对实际部署模板/单位/预算做双向验证，schema 在临时实际 SQLite 建库并验约束/标记/拒绝，system/performance 枚举 registry 的必需场景。                                                                                                                                                                                          | 7 条命令 help、退出码、JSON/文本、真实子进程受控测试。坏配置、错误 Schema、取消、超时、零 case、缺对端都能被断言。                                                                                                                                           |
| B1 身份、模型与数据层 | 建“定义→impl/Drop/serde/宏→Rust/UI/bench/配置/脚本 caller→删除断言”逐类型清单。公共 `ng-gateway-models` 收纳共享领域值、样本、控制状态和纯 `LiveControlRegistry<P>`，保留原始有界 backing/计量语义。`ng-gateway-error` 仅稳定分类和结构化 cause。私有 `ng-gateway-domain` 持有宿主用例、可信 authority 与 ports，`ng-gateway-repository/src/persistence/` 持有私有 Entity/SQL/映射。配置写入、凭证、控制登记/授权/完成、工程发布按事务不变量建 port。 | SDK→纯 models，业务层零 ORM/DB 泄漏。资源分配、枚举/字符串持久映射、错误优先级与原始失败 cause 有对照。storage 由 app 显式传当前宿主 provenance，同一候选宿主实际同库重启。新数据库格式及跨版本恢复归 P02。                                                  |
| B2 管理和插件 wire    | 对身份/改密/票据，控制 list/detail/cancel/reconcile，工程 browse/capture/compare/preview/commit/publication，配置/系统日志/网络/证书及 WS 建私有 `ng-gateway-contracts` roots。北向 envelope 等公共 `ng-gateway-plugin-wire` 与 SDK 独立发行。统一转换与输入、输出 Schema，UI 下的生成 TS 作为受版本控制的产物。在临时目录生成，再与提交内容逐字节比较。                                                                                              | 实际前缀由配置解析，默认 `/api`。接口注册、权限、Rust serde、两端 Schema、TS、bench 和业务脚本均匹配。wire 向量涵盖精度、缺省、null、未知、旧字段和权限。现有 UI adapter 与 i18n 被真实使用。[当前路由注册][web-routes] · [UI 控制基线][ui-control]          |
| C1 控制与资源         | `LiveControlRegistry<P>` 有界登记，只有实际 invocation 注册者取得不可 Clone/serde 的 guard。记录 operation ID、独立 invocation generation、Weak owner。Drop 同时比对代际与 `Weak::ptr_eq`，只撤销本次实时取消资格。poison/溢出设置可见故障，关闭相关准入。物理占用、grant 和持久审计由执行 owner 持有。                                                                                                                                               | 同 ID 换 owner/换代、旧 guard 晚 Drop、容量耗尽、poison、等待者离开、重启历史无实时资格及未知执行均有真实状态断言。[当前 Drop][control] · [Weak 身份][weak]                                                                                                  |
| C2 显式装配           | `ng-gateway-app` 的 Application 唯一拥有生命周期。Infrastructure、Identity、Southward、Configuration、Control、Alarm、Northward、Management 八个 bundle 仅在 app 构造。服务保存精确 Deps。只读 AppContext 提供已就绪句柄。Web 在 factory 外构建 `Data<ManagementServices>`。定义 TaskInstanceKey、ShutdownReport、一个绝对 deadline 与真实 owner 注册/配额。删除全局 context/get_db、应用级 downcast 和宽 Gateway。                                   | 启动成功、部分失败逆序回滚、服务关闭、重复 stop、断开 HTTP/WS 和迟到完成都能观察。P03 在此基础上深化故障监督。                                                                                                                                               |
| D1 独立插件 ABI       | 私有 native adapter 与 SDK 宏统一使用一个版本化 C ABI 引导入口，描述符包含 SDK 契约、ABI 指纹、平台、插件种类及能力表。使用 `repr(C)`、定宽字段、opaque handle、回调和原 owner 的释放函数。同步借用限于调用期，异步显式 retain/release。跨库异步经 operation handle 与一次终态回调。受信扩展按现有授权入口及制品摘要准入。跨库无 Rust trait object、Future、Arc 或分配器所有权。保持镜像驻留，宿主原始配额通过接口持有，按批传递采集载荷。            | 用生成 C 头与 C 编译器核对目标布局及函数签名。两个仓外工程各自独立锁定依赖和构建。同一宿主验证采集、控制、北向 ACK、停机、重启、ABI 拒绝与过期回调。官方十四个内置库继续绑定发布批次，仓外库保留自己的制品身份。[Rust 布局][layout] · [头文件生成][cbindgen] |
| D2 全仓清零           | 从 A2 红单按语义 owner 批次迁移。每批包含定义、宏/impl、全部调用层、测试、wire、历史删除清单。核对十驱动/四插件、UI 子仓库、部署模板、工具、测试、bench 和过时 Windows 产品路径。对每个 Review 独立做“改到 owner”或“带证据保留”的处置。                                                                                                                                                                                                               | 每一批有 before/after 和精准回归。在候选正式合并点，全部合法构建、旧路径拒绝、Hard=0、未决或过期 Review=0、unsupported=0。                                                                                                                                   |
| D3 资格与公开发布     | 固定最终源/产物执行第 7 节，包括 stage registry 排演、真实宿主性能与公共索引消费。先通过所有可逆资格，再按依赖序发表并从公共端复验。                                                                                                                                                                                                                                                                                                                  | 能从 registry 匿名安装 `ng-gateway-sdk = "=0.2.0"`，从公共仓库按 digest 取回同一参考宿主，仓外安装与完整在仓业务矩阵分别有终态。                                                                                                                             |

**仓外分发对类型归属的调整。** 对外发布 `ng-gateway-error → ng-gateway-models → ng-gateway-plugin-wire → ng-gateway-sdk` 的拓扑顺序，Cargo 只声明实际需要的边。宿主私有管理 DTO/authority、DB、具体 runtime、私有 `[patch]` 及仅处理数据库的派生工具留在产品侧。公开包内容以实际 `.crate` 解包检查，公开依赖按 registry 可独立解析验收。feature 只能改变编译图，无法隔离一个已经被打入归档的私有源文件。外部宏无隐式工作区依赖。[Cargo 发布][publish] · [Cargo patch 作用域][patch] · [构建身份现状][identity]

### 来源工作项如何签收

| 原始项                  | 本阶段负责人和签收对象                                                                                                 | 后续阶段接口                                                             |
| ----------------------- | ---------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------ |
| T03、T04、T05           | B1/C1 签共享模型、SDK 依赖、错误和 ActiveControl。B2 签管理/插件 wire。分别交实际编译图、guard 竞态和端到端契约向量。  | 后续业务直接消费定型接口。                                               |
| T06、T07、T08、T09      | B1 签私有实体与事务 port，B2/C2 签 Web 与 DTO/转换/错误。A2/D2 签每一项代码范式及全仓 caller。                         | P02 深化持久实现，P01 先消除业务层 ORM 泄漏。                            |
| T10、T11、T14、T16      | C2 签显式装配、八个 bundles、任务身份、原始 owner 和边界预算。A3 与 INV04/07/09 交实际限额、迟到完成和停机回归。       | P03 深化故障监督与整机资源账本。                                         |
| T19、T32、T50、T54      | B1/C1 签类型化身份与控制状态，B2/C2 签共享 Web 状态、权限投影、Rust→TS 和 UI。追踪无逐点 DB 鉴权。状态快照在锁外编码。 | P05 稠密槽布局、P06 同权限/版本的 WS body 共享、P04/P09 新业务各自实测。 |
| T57、T58、T59、T60、T65 | A1–A3 交全部命令/目标/fixture。D2 交删除与处置清单。D3 交合法特性、真实故障、UI、性能与发布证据。P00 给 T59 提供对照。 | 每个后续 phase 在自己的 required_phase 激活新增场景。                    |

## 7. 门禁、证据失效和发行顺序

### 合法矩阵与固定命令

已存在的入口按当前 manifest/脚本执行。以下七条为 P01 必须新增的 CLI，后一阶段只增加自己真正实现的必需场景。CI 使用锁定依赖的 `cargo run --locked -p ng-gateway-xtask -- …` 执行同一子命令，防止任务调度本身改动锁文件。

```bash
cargo xtask architecture check --format json
cargo xtask architecture audit-functions --format json --require-reviewed
cargo xtask contracts check
cargo xtask config check
cargo xtask schema verify
cargo xtask system verify --phase P01
cargo xtask performance run --phase P01
```

- Rust 覆盖 workspace 默认、非 bench 合法全 features、bench 的 `modbus` 和 `opcua` 两个独立 profile，明确拒绝同时启用或全关。`ui-embedded` 开/关、SDK 仓外、工具和所有插件各有自己的生产与测试构建。平台包括 Linux ARM64、Linux x86_64、macOS ARM64/x86_64。交叉编译与目标用户态实际运行分别留证，CI 宿主资格不推出 RK3588J-RT 实机容量。
- 延用并扩展现有实际命令。`cargo fmt --all -- --check`。`cargo clippy --locked --workspace --exclude ng-gateway-bench --all-targets --all-features -- -D warnings`。`cargo test --locked --workspace --exclude ng-gateway-bench --all-features --release -j 2`。两个 bench 分别使用 `--no-default-features --features modbus`、`--no-default-features --features opcua` 跑严格 Clippy 与 Release tests。保留现有 factory/配置、不可变 UI 制品和测试布局校验。全局默认组合另跑严格 Clippy 与 Release tests，验证 host 与相应独立动态库。
- UI checkout 精确 gitlink 和锁文件，执行 `pnpm lint`、`pnpm --filter @vben/web-antd typecheck`、`pnpm exec vitest run --dom`（工作目录 UI 根，纳入现有正式 unit 配置/目标），`pnpm --filter @vben/web-antd typecheck:e2e`、`pnpm --filter @vben/web-antd test:e2e`。复用真实生成的 UI/宿主批次。身份/权限、控制查询与取消、工程提交、质量/时间和 WebSocket 都走真实浏览器。每个适用用例分别查镜像身份、SQLite 原事实和独立测试 peer。P01 的 required cases 显式列出失败或缺失前置。
- 规则自测要先跑好例和反例，再运行引擎自身的严格 fmt/Clippy/test 和全仓检查。期望报告是可测试的公共 CLI 接口。造一个 `expected_rule=AR005` 的坏例而只得到编译环境错误，必须让检测器测试本身失败。用故意过期的审查/inline/native 记录、丢一项 required case、超时子进程、两次不同顺序的目录输入做防漂移回归。

### 性能对照

在产品码变动前先冻结测量脚本、观察点、预热/测量窗口、配置、输入负载及独立对端。用同机、同工具链、等价 profile/feature 的原/新动态宿主交错运行至少五对。现行 Release 为 `opt-level="s"`、fat LTO、单 codegen unit、`panic=abort`。测量保留每次原始分布、p50/p95/p99/max、吞吐、CPU、RSS、线程/FD、分配/复制、实际扫描数、队列和原生镜像存留。每组基线和候选记录不同源码与二进制各自的摘要。[性能合同][capacity] · [Cargo profile][profiles]

两条零规则门槛分别为 `median(candidate throughput) / median(baseline throughput) ≥ 0.95` 与 `median(candidate ingress p99) / median(baseline ingress p99) ≤ 1.05`。固定 dirty 扩总点数、collection 准备、snapshot、mapped JSON、fan-out、WS、新 ABI 跨库批调用与慢 sink 独立测。结果跨阈值且受噪声影响时追加成对测量，保留全部轮次。仍无法区分则标记待验证。禁止删慢轮、用静态 bench 代替动态宿主或凭一个微基准声明全链路性能。

### 证据与发布

1. P00/P01 原始证据按阶段和 source digest 保存在私有证据目录 `roadmap/evidence/architecture-refactor/` 和 CI 归档。版本控制内的 policy/fixture 提供复现入口。每次附 root/UI/lock/toolchain/target/features/policy/ABI/UI/DB/peer 身份、命令、case 清单、时间、退出码及产物摘要。相同身份可引用原终态，变更的输入沿依赖关系标红并重跑。单纯改行号可用符号/内容映射。只看同一 Git HEAD 不足以复用。
2. 用三个变更验证失效传播。改宏定义，AR007、实际展开、相关外部消费者及本次 ABI 验证过期。改 projection callee，关联 FD005/CT001 处置和权限测试过期。改默认 feature 或 profile，受影响的依赖图、内联证据、宿主产物和性能比对过期。改部署模板或 UI gitlink，配置或嵌入 UI 对应的真实宿主/浏览器证据过期。登记变更前后的影响集以及每个结果的终态。
3. 候选先用真实 `.crate`、隔离 registry、空 `CARGO_HOME`、全新的南/北向消费者各自的 Cargo.lock 排演。先冻结宿主，再编译插件，核对安装前后宿主摘要相同。源码工作区在该实验中不可用。发布按依赖拓扑逐项恢复。已有同版本项必须与待发 crate checksum 相同，冲突立即停止该版本。未完成的包继续按拓扑验证。公共索引真正可见之后从空缓存重新构建和实装。发布权限走实际 owner 或受控 CI 身份。
4. 参考宿主沿现有公开 Docker Hub 仓库使用独立 SDK 标签和不可变 OCI digest。各目标包包含真实宿主、内嵌 UI、Modbus、ThingsBoard、示例配置和许可文件。公开包清单与十驱动四插件的全量在仓验收分别登记。DNP3 按其随附许可处理外部分发。公开 SDK 的 `0.2.0`、原生 ABI 契约和 Gateway 产品版本分别管理。[Docker Hub 制品][oci] · [DNP3 1.7.0 许可][dnp]
5. 控制链回退先关闭新增准入，按原 operation ID 核对已提交、未决和晚完成，再切回验证过且与自身数据库身份匹配的宿主/插件/UI 集合。候选验证使用隔离数据库与 peer。公共 crate 版本不可覆盖，发现发行缺陷时按 Cargo 的 yank/修正版流程处置，并更新参考宿主指针。完整产品安装渠道和真实硬件认证仍分别在 P10/P11 执行。[Cargo 发布][publish]

**P01 完成判据。** 所有适用 T 项有产物、32 项规则均通过正反与全仓验收、15 条不变量的本阶段义务有实证。要求 Hard=0、未处置或失效 Review=0、unsupported=0、缺少必需 case=0。模式/生成物/源码与产物一致。完整 Rust/UI、真实业务、性能、正式公共包与仓外安装均取得终态后，更新 P01 状态并交接 P02。各项实施及签收状态以执行账本的当前收据为准。

## 8. 可照做的首次验收样例

**样例一，宏转发。** 下列是 AR005 的完整负向 fixture。它能在 Rust 1.99.1 上编译。验收它时，`owner::Token` 的外部消费者成功，架构检查必须定位 `legacy::Old`、给出宏定义和 invocation 两处来源。删除转发后原消费者仍成功，使用 `legacy::Old` 的消费者必须因该路径失效而失败。

```rust
pub mod owner {
    pub struct Token;
}

macro_rules! forward {
    () => {
        pub use crate::owner::Token as Old;
    }
}

pub mod legacy {
    forward!();
}
```

**样例二，跨 crate 转换。** 原 `SortOrder::into_sea_order` 位于 models，返回 ORM 类型。先在两 crate fixture 中使纯层依赖检测实际失败，再验证机械搬成 repository 内的 `impl From<DomainSortOrder> for sea_orm::Order` 遇到 orphan 约束。最终将 ASC/DESC 解释放在 repository 实际查询构造边界，以私有 match 保持排序方向。验证纯层依赖归零、ASC/DESC 的真实读取顺序、非法输入的 typed error、单一合法入口和旧方法消失。这一项同时关闭 AR001、AR002、FD006，公共 From 规则继续适用于两端归属合法的类型。[现有定义][sort] · [Rust coherence][impl] · [TryFrom][tryfrom]

**样例三，冻结处置。** 审查 `BackingOwner::consume` 时记录“在 receiver future 退出前持有 retained owner”的约束，挂接真实取消回归。保留决定涉及实现、被调用的接收契约与测试断言。将 `drop(retained)` 挪到 await 前，必须同时使旧处置失效并让生命周期用例失败。单纯添加日志无法让一个旧 API 转发取得边界资格。[实际实现][retained] · [任务取消及数据释放][cancel-data]

**输入摘要的边界。** 分开计算被审源码/宏/契约/工具策略摘要与处置文件自身的完整性摘要。Review 的有效性只取决于它所声明的被审输入。新写入一条处置不会反过来改变它引用的源码摘要。总报告另行绑定整份处置集、测试注册表和结果，以防旧审查或删 case 混入。每次交接写明当前规则/切片、实际红例、预期 owner、变更文件、命令与终态、尚未覆盖的调用方和下一个受影响的 gate。

[phase]: ../../docs/architecture-refactor/phases/phase-01-engineering-foundation.md
[trace]: ../../docs/architecture-refactor/01-source-traceability.md
[p00]: ../../docs/architecture-refactor/phases/phase-00-baseline.md
[oldmeta]: ../../ng-gateway-xtask/src/protocol_boundary.rs#L20
[oldpaths]: ../../ng-gateway-xtask/src/sdk_public_paths.rs#L9
[ci]: ../../.github/workflows/check-build.yml#L106
[release-old]: ../../roadmap/evidence/2026-10-20-unified-closure/restart-20261123/first-production-refactor/workspace-release/terminal.json#L43
[models-toml]: ../../ng-gateway-models/Cargo.toml#L15
[control]: ../../ng-gateway-core/src/control.rs#L134
[factory]: ../../ng-gateway-sdk/src/southward/mod.rs#L446
[ar009]: ../../docs/architecture-refactor/phases/phase-01-engineering-foundation.md#L63
[south]: ../../docs/architecture-refactor/05-southward-module-conventions.md#L38
[core-import]: ../../ng-gateway-core/src/control.rs#L10
[value]: ../../ng-gateway-sdk/src/value.rs#L6
[s7]: ../../ng-gateway-southward/s7/src/connection.rs#L106
[eng-query]: ../../ng-gateway-repository/src/engineering_publication.rs#L42
[web-routes]: ../../ng-gateway-web/src/api/mod.rs#L20
[retained]: ../../ng-gateway-runtime/src/allocation.rs#L57
[batch-read]: ../../ng-gateway-core/tests/unit/southward/ingress.rs#L1537
[err-src]: ../../ng-gateway-error/src/lib.rs#L210
[web-state]: ../../ng-gateway-web/src/lib.rs#L290
[global]: ../../ng-gateway-common/src/process.rs#L33
[budget]: ../../ng-gateway-runtime/src/admission.rs#L52
[proto-fixture]: ../../ng-gateway-xtask/src/protocol_boundary.rs#L566
[sort]: ../../ng-gateway-models/src/domain/common.rs#L75
[revocation]: ../../ng-gateway-core/tests/unit/auth/mod.rs#L237
[sampletime]: ../../ng-gateway-sdk/tests/sample_time.rs#L51
[batch]: ../../ng-gateway-core/tests/unit/southward/ingress.rs#L1443
[ack]: ../../ng-gateway-core/src/northward/latest_delivery.rs#L1288
[oldrev]: ../../ng-gateway-repository/tests/channel_configuration.rs#L41
[repeat]: ../../ng-gateway-core/tests/unit/southward/ingress.rs#L3251
[quality-test]: ../../ng-gateway-core/tests/unit/southward/ingress/goose.rs#L970
[blocking-test]: ../../ng-gateway-core/tests/unit/northward/extension.rs#L363
[native-work]: ../../ng-gateway-core/tests/unit/configuration_capability.rs#L287
[occupancy]: ../../ng-gateway-repository/tests/control_operation/physical_authority.rs#L233
[cancelrace]: ../../ng-gateway-repository/tests/control_operation/operator_cancellation.rs#L314
[late]: ../../ng-gateway-repository/tests/control_operation/completion_evidence.rs#L51
[alarm]: ../../ng-gateway-repository/tests/unit/resource_alarm/app_queue/mod.rs#L73
[native-bytes]: ../../ng-gateway-sdk/tests/native_residency_bytes.rs#L13
[alias]: ../../ng-gateway-runtime/tests/bytes_backing.rs#L121
[binary]: ../../ng-gateway-sdk/tests/collection_output.rs#L586
[start-test]: ../../ng-gateway-common/tests/unit/process.rs#L48
[stop-test]: ../../ng-gateway-common/tests/unit/shutdown.rs#L103
[router]: ../../ng-gateway-core/src/northward/router.rs#L250
[sort-file]: ../../ng-gateway-models/src/domain/common.rs#L7
[target-arch]: ../../docs/architecture-refactor/02-target-architecture.md
[capacity]: ../../docs/architecture-refactor/04-verification-and-capacity.md#L128
[ui-control]: ../../ng-gateway-ui/apps/web-antd/tests/e2e/control-history.spec.ts
[identity]: ../../ng-gateway-sdk/build_identity.rs#L129
[cancel-data]: ../../ng-gateway-runtime/tests/task_work_owner.rs#L59
[oxide-fd]: /Users/eason/code/personal/rebirth/oxide-arb/crates/quant-pivot-xtask/src/function_design.rs#L209
[rowvalue]: https://www.sqlite.org/rowvalue.html
[visibility]: https://doc.rust-lang.org/reference/visibility-and-privacy.html
[use]: https://doc.rust-lang.org/reference/items/use-declarations.html
[macro]: https://doc.rust-lang.org/reference/macros-by-example.html
[proc]: https://doc.rust-lang.org/reference/procedural-macros.html
[scopes]: https://doc.rust-lang.org/reference/names/scopes.html
[cfg]: https://doc.rust-lang.org/reference/conditional-compilation.html
[default]: https://doc.rust-lang.org/std/default/trait.Default.html
[impl]: https://doc.rust-lang.org/reference/items/implementations.html
[drop]: https://doc.rust-lang.org/reference/destructors.html
[naming]: https://rust-lang.github.io/api-guidelines/naming.html
[heck]: https://docs.rs/heck/latest/heck/
[lint]: https://doc.rust-lang.org/rustc/lints/levels.html
[diag]: https://doc.rust-lang.org/reference/attributes/diagnostics.html
[error]: https://doc.rust-lang.org/std/error/trait.Error.html
[unsafe]: https://doc.rust-lang.org/reference/unsafety.html
[ffi]: https://doc.rust-lang.org/nomicon/ffi.html
[inline]: https://doc.rust-lang.org/reference/attributes/codegen.html#the-inline-attribute
[arcswap]: https://docs.rs/arc-swap/latest/arc_swap/docs/limitations/index.html
[metadata]: https://doc.rust-lang.org/cargo/commands/cargo-metadata.html
[resolver]: https://doc.rust-lang.org/cargo/reference/resolver.html
[cargo-tools]: https://doc.rust-lang.org/cargo/reference/external-tools.html
[buildscript]: https://doc.rust-lang.org/cargo/reference/build-scripts.html
[doctest]: https://doc.rust-lang.org/rustdoc/write-documentation/documentation-tests.html
[syn]: https://docs.rs/syn/latest/syn/visit/index.html
[ra]: https://rust-analyzer.github.io/book/contributing/architecture.html
[hir]: https://docs.rs/ra_ap_hir/0.0.358/ra_ap_hir/struct.Semantics.html
[expand]: https://github.com/dtolnay/cargo-expand
[actix]: https://docs.rs/actix-web/latest/actix_web/web/struct.Data.html
[blocking]: https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html
[layout]: https://doc.rust-lang.org/reference/type-layout.html
[from]: https://doc.rust-lang.org/std/convert/trait.From.html
[serde]: https://serde.rs/field-attrs.html
[nullable]: https://docs.rs/serde_with/latest/serde_with/rust/double_option/index.html
[http]: https://www.rfc-editor.org/rfc/rfc9110.html
[http429]: https://www.rfc-editor.org/rfc/rfc6585.html
[schemars]: https://docs.rs/schemars/1.1.0/schemars/generate/enum.Contract.html
[tsgen]: https://github.com/bcherny/json-schema-to-typescript
[json]: https://www.rfc-editor.org/rfc/rfc8259.html
[arc]: https://doc.rust-lang.org/std/sync/struct.Arc.html
[sender]: https://docs.rs/tokio/latest/tokio/sync/mpsc/struct.Sender.html
[weak]: https://doc.rust-lang.org/std/sync/struct.Weak.html
[cbindgen]: https://github.com/mozilla/cbindgen
[publish]: https://doc.rust-lang.org/cargo/reference/publishing.html
[patch]: https://doc.rust-lang.org/cargo/reference/overriding-dependencies.html
[profiles]: https://doc.rust-lang.org/cargo/reference/profiles.html
[oci]: https://docs.docker.com/docker-hub/repos/manage/hub-images/oci-artifacts/
[dnp]: https://raw.githubusercontent.com/stepfunc/dnp3/1.7.0/LICENSE.txt
[tryfrom]: https://doc.rust-lang.org/std/convert/trait.TryFrom.html
[targets]: https://doc.rust-lang.org/cargo/reference/cargo-targets.html
[workspaces]: https://doc.rust-lang.org/cargo/reference/workspaces.html
[rust-ui-tests]: https://rustc-dev-guide.rust-lang.org/tests/ui.html
