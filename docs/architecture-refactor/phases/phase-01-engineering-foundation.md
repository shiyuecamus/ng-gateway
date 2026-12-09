# P01 — 工程基础、可执行门禁与全仓规范收敛

P01 正在主仓执行，依赖 [P00](phase-00-baseline.md)。[确认版 V2](../../../.hermes/plans/2026-11-23_222205-phase-01-engineering-foundation-v2.md)规定实际交付。[执行账本](../../../ng-gateway-xtask/verification/README.md)逐项记录进度与退出证据。P01 是 P02—P11 的强制前置。 [现行平台与发行范围修订](../../../ng-gateway-xtask/verification/release/platform-and-release-scope.md)只将四平台最终完整构建运行及专用 CI 移交[手册](../../../deploy/sdk-release-and-platform-validation.md)。普通开发 CI 和双 Linux SDK 参考镜像发行继续由 P01 验收。

负责范围：T03—T11、T14、T16、T19、T32、T50、T54、T57—T60、T65。后续阶段不得承担这里遗漏的范式/契约/边界整改。

[本阶段完成条件](../../../ng-gateway-xtask/verification/exit-criteria.md)规定当前交付验收的有限范围和七个正式入口。主仓及其 UI 子模块使用同一套正常构建与验证流程。构建目录和证据留存遵守 [构建目录与证据](../../../ng-gateway-xtask/verification/build-artifacts.md)。

## 1. 为什么必须首先做

用户本轮明确要求先建立代码范式、可执行约束、边界与契约，保证后续代码统一。顺序固定为“规则与正反例 → canonical 类型/接口/装配 → 全仓违规清理 → 编译/契约/行为/性能基线证明”，而非新旧混跑后再补 lint。

模型纯化、SDK 依赖反转、私有 Entity、错误适配、Web 窄 ports 和 composition root 是一个相互制约的编译切换。允许以多个工作包实现，但整体工作区构建、全部 caller 迁移、旧路径删除之前，不得宣称本 phase 完成。

## 2. 实施入口和目标

V2 固定公共发行集合为 error、models、plugin-wire、SDK。宿主领域用例、权限和持久化 ports 位于私有 ng-gateway-domain，管理 HTTP/WS 契约位于私有 ng-gateway-contracts。与仓外厂商共享的原生 ABI 使用版本化 C 结构和显式资源归属。 宿主侧制品探测、准入与镜像驻留由私有 ng-gateway-native 持有。共享的平台数值标识由 ng-gateway-models::artifact_platform 定义。

| 当前路径                                                                                                                                                          | 处理                                                  | 拟新增/最终位置                                                                     |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------- | ----------------------------------------------------------------------------------- |
| [models](../../../ng-gateway-models/src/)、[SDK models](../../../ng-gateway-sdk/src/sample.rs)、[control state](../../../ng-gateway-sdk/src/control_operation.rs) | 拆除 ORM/Web/runtime/SDK 耦合，提纯类型与状态机       | `models/src/domain/{value,sample,control,alarm,lifecycle,query,change,deployment}/` |
| [models web](../../../ng-gateway-models/src/web.rs)、[domain DTO](../../../ng-gateway-models/src/domain/)、[Web API](../../../ng-gateway-web/src/api/boot/)       | 按语义逐类型归属，wire 统一                           | `ng-gateway-contracts/src/management/` 与 `ng-gateway-plugin-wire/src/`                                |
| [models entities](../../../ng-gateway-models/src/entities/)、[repository](../../../ng-gateway-repository/src/)                                                    | Entity 私有，调用方接收 record/projection 和事务用例  | `repository/src/persistence/` 与 `ng-gateway-domain/src/ports/`                                  |
| [error](../../../ng-gateway-error/src/)、[Web response](../../../ng-gateway-models/src/web.rs)                                                                    | 基础错误纯化，cause 不丢，HTTP/ORM 转换归本地适配     | error 分类；repository/core/Web 私有 adapter                                        |
| [core control](../../../ng-gateway-core/src/control/mod.rs)                                                                                                           | 纯 registry/guard 与 I/O-heavy progress 分开          | `models/src/domain/control/runtime.rs`                                              |
| [common context](../../../ng-gateway-common/src/lib.rs)、[bin](../../../ng-gateway-bin/src/main.rs)、[Web state](../../../ng-gateway-web/src/lib.rs)              | 首阶段删除全局定位器，显式服务依赖与 composition root | `ng-gateway-app/src/{application,context,build,bundles}/`                           |
| [xtask](../../../ng-gateway-xtask/src/)、[CI](../../../.github/workflows/check-build.yml)                                                                         | 元数据/AST/契约/schema/config/系统/性能命令完整接入   | `xtask/src/{architecture,contracts,config,schema,system,performance}/`              |

路径为目标布局，实施时在同一业务域内选择唯一 canonical 定义模块；不能保留另一个模块 pub use 转发它。

## 3. 基础不变量：从 P01 起全程强制

以下 15 条是工程基础的规范正文，编号固定为 INV01—INV15，后续 phase 直接引用本节。P01 完成类型、边界、owner/预算契约和既有行为回归；后续新业务必须在自己的实现阶段提交对应真实证据。源码中出现类型、方法或测试名不等于已经满足不变量。

1. 每个通道有唯一写入/接纳顺序 owner；完成全部可能失败的校验与预算准备后一次发布完整 batch，保留跨设备批次原子性。
2. 配置、采集、规则、路由、连接、任务、attempt 与 ACK 各有明确身份；旧完成不能发布新代际。
3. 源质量、gateway freshness、源时间、时间质量、接收/接纳时间独立；质量变化和重复观测不能被数值相等合并。
4. Caller cancellation 只停止等待；真实执行 owner 保留 count/bytes/native image/DB 资源直至有证据完成。
5. 物理 send 必须先有耐久 phase grant；不确定不得自动重发，未决 physical occupancy 不因 Drop、历史回收或 epoch 轮换释放。
6. 告警事件与相关 occurrence/projection/delivery/capacity 一个事务；未知提交通过同一 ID 查询恢复，不能新建 ID 重试。
7. 所有入口同时审计数量、字节、工作量或结构上界，包括执行中、缓存、pool、timer、旧快照/原生镜像、回调和退役 token。
8. 当前有效快照仍被引用时，新版本预算先行；不能发布后才发现超预算。内存回收由最后引用释放，RSS 与逻辑 budget 分开观测。
9. Startup 显式逆序回滚；shutdown 使用一个不可续期绝对 deadline。离线 sink 的 durable pending 留待下次恢复。
10. 同步读取保持 ArcSwap guard；跨 await/任务/返回/存储才持有 owned Arc。整个链路是否 lock-free 必须逐层证明。
11. 所有自有公开路径使用定义模块。禁止 pub use（包括受限可见性的转发）、glob re-export、prelude alias、旧接口 alias、wrapper、旧 parser；第三方自身的合法 export 不为迁就本项目规则而修改。
12. 模型的固有实现随定义移动；From/TryFrom 仅用于无上下文唯一转换；权限投影、工程解析、协议解释用具名 owner 方法。
13. 同 root 的 import 在模块头合树，类型使用短名，普通调用最多保留一个限定者。命名冲突和错误类型的约定别名见[使用点规则](#rust-use-sites)。首方目录父模块使用 `mod.rs`。禁止生产 glob、函数内 import 和机械 alias。无参工厂归返回类型，删除无验证、授权、事务或生命周期语义的薄转发。
14. 函数名超过四词属于 review 候选，不机械缩写；hard 与 review 分开。不添加 clippy/unused 抑制，不新增 fallible unwrap/expect 或无证据 inline。
15. 业务层禁止 unsafe；原有必要 native/platform 边界逐项审计，纯协议内核继续 forbid unsafe。未知行为、认证、凭证和资金/物理控制入口 fail closed。

第 11 条中的 wrapper 指兼容或无语义转发；具有真实验证、授权、事务、生命周期或框架适配语义的层按第 13 条审查。资金约束仅适用于实际金融值，工业浮点样本按其原生数值语义处理。

| 不变量                                               | P01 必须建立的约束与验证                                                                                    | 新业务/完整验收阶段                                                                           |
| ---------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| INV01 单 owner 与 batch 原子                         | 接纳 owner/发布线性化点/预算预留契约；保留现有跨设备 batch 竞争测试                                         | P05、P07                                                                                      |
| INV02 身份与 generation                              | 独立 ID/revision/generation/attempt 类型；现有旧样本、旧激活、旧 ACK 测试                                   | P04—P09                                                                                       |
| INV03 完整样本语义                                   | 质量/freshness/time/origin 独立类型和 wire fixture；同值不同质量、重复 observation 测试                     | P05—P08                                                                                       |
| INV04 取消不释放执行资源                             | waiter 与 execution owner 分开，lease 生命周期契约；现有 control/SQL/native cancel 回归                     | P02、P03、P08、P09                                                                            |
| INV05 耐久 grant 与 occupancy                        | 保留完整 control phase/transition，禁止无 grant send 的接口路径；现有 send/uncertainty/late completion 测试 | P02、P09                                                                                      |
| INV06 告警原子事实与固定 ID                          | 定义完整 AlarmCommit 用例输入/结果和未知提交分类；明确禁止零 case 或 fake commit 作为证明                   | P02 schema、P08 真 SQLite                                                                     |
| INV07 全生命周期资源上界                             | 入口 inventory、count/bytes/work/结构上界描述；配置约束检查和既有 quota 测试                                | P03 整机账本、P05—P09 各 owner                                                                |
| INV08 先预算后发布、最后引用释放                     | snapshot/payload/lease 的所有权契约；现有 retained allocation 与超限拒绝测试                                | P05、P06                                                                                      |
| INV09 启动回滚与绝对停机 deadline                    | 明确 startup/shutdown 状态、owner、deadline 传递接口；迁移现有 stop/timeout/repeated stop 测试              | P03、P10 release 恢复                                                                         |
| INV10 ArcSwap 读取与性能声明                         | 同步 guard/owned 边界审查；load_full 出现位置进入审查，性能声明绑定完整 source/profile 证据                 | P05、P06、P11                                                                                 |
| INV11 唯一公开路径                                   | AR005/AR007 自动硬门禁，包含 macro 生成的路径与 restricted re-export                                        | P01 完成，全部 phase 持续                                                                     |
| INV12 类型/行为/转换归属                             | FD 系列 + Rust 编译/coherence + converter/权限投影 fixture                                                  | P01 完成，全部 phase 持续                                                                     |
| INV13 模块布局、import、工厂、薄转发 | `module_layout`、RS001—RS004、FD002—FD005 与 AR009。审计首方目录父模块、南向内核、真实 I/O 和 SDK 会话的所有权 | P01 完成，全部 phase 持续 |
| INV14 命名/错误处理/lint/inline                      | FD001 review，RS005/RS006/RS008，hard=0且review无未处置                                                     | P01 完成，全部 phase 持续                                                                     |
| INV15 unsafe 与 fail closed                          | RS007、纯层 crate 约束与审计证据，认证/权限/物理控制拒绝路径测试                                            | P01、P03、P09—P11                                                                             |

P01 不得把尚未实现的告警业务或实机能力标成已验证。相应 case 以明确的 required_phase 注册，到了所属阶段成为阻断门禁；已存在的行为不得借此延期、忽略或退化。

## 4. DTO、转换和错误：P01 的完整契约

### 4.1 四类类型与信任边界

1. Request：未经信任的传输入参，定义在 contracts；反序列化及基础输入校验不产生 authority。
2. Command：完成基础校验后的业务意图，定义在 models/domain；执行前继续复核权限、revision/generation、deadline 和物理占用。
3. Record/Projection：持久化内部记录与查询投影；ORM 行类型留在 repository 私有模块，业务可见结果使用纯领域类型。
4. View：结合权限和运行事实后的出站表示，定义在 contracts；其可用性/取消资格/提交状态来自 server projection。

四类不共用带 ORM/框架/authority 的混合 struct，也不为机械分层复制所有字段。DTO roles 按实际语义与定义所有者登记，不能靠 Request/View 后缀识别。

### 4.2 固定规则

- 分页边界接收 `PageWindow`；默认第 1 页、每页 50 条、上限 500；显式非法值返回类型化校验错误，不 clamp、不吞为默认值。
- 历史事件使用稳定 sequence/cursor；不使用深 OFFSET 扫描；游标含权限/查询范围所需约束。
- 更新使用 `Patch<T>` / `NullablePatch<T>`，区分保持、赋值和清空；serde omission/null 的行为具有明确 fixture。
- 状态变化、凭证变化、控制调解使用独立业务命令，不经通用字段 patch 绕过授权与状态机。
- 无上下文、唯一且保持语义的转换使用 `From/TryFrom`；canonical 文本使用 `FromStr/Display`；不保留平行 `to_*/try_to_*` 转换入口。
- 权限投影、配置解析、协议解释使用具名 owner 方法；不强行套标准转换，不把多参数行为机械归到第一个参数。
- 不通过 serde round-trip 转换内部同构类型；真正 wire 编解码、持久 JSON 文档和协议解析边界按各自真实用途检查。
- ORM→领域映射由持久化适配层实现；类型固有 impl/Drop/serde 随定义移动，trait impl 遵守孤儿规则；Actix `Responder/FromRequest` 由 Web 本地 adapter 或框架 JSON wrapper 处理。
- u64/u128/i64/i128 wire 为类型化十进制字符串，保持未知/缺失/null、质量/时间/origin；管理 HTTP/WS 统一 snake_case，标准协议字段遵规范；Rust→TS/Schema 从明确契约根生成。

### 4.3 错误与 HTTP 映射

错误使用稳定分类、结构化字段和可追溯 cause。基础 error crate 无 Web/ORM/runtime 依赖；适配层保留底层错误链，向外发送安全 code/detail。删除字符串兜底转换、`From<Error> for ()`、失败返回空结果，以及用日志代替错误传播的路径。

| HTTP | 精确语义                                         |
| ---- | ------------------------------------------------ |
| 400  | 格式/语法错误                                    |
| 401  | 未认证                                           |
| 403  | 无权限                                           |
| 404  | 资源不存在                                       |
| 409  | revision/CAS、幂等载荷或物理占用冲突             |
| 410  | 未登记意图的提交窗口已经关闭、过期或无效         |
| 413  | body/工程输出大小超过明确上界；与资源准入429区分 |
| 422  | 格式合法但业务语义校验失败                       |
| 429  | 请求 count/bytes/work 准入限流                   |
| 503  | 服务不可用或耐久容量不可用                       |

已经登记的控制使用 operation 资源表达后续状态。HTTP waiter timeout/disconnect 不伪造执行失败，不换 key/epoch 重发；已知旧 epoch 操作可按权限返回原事实，不能授予新执行资格。

## 5. 代码范式和可执行约束

1. 所有自有 Rust 代码使用唯一规范定义路径；禁止 `pub use` 转发（含 restricted visibility）、glob re-export、兼容 alias 和旧 parser，不建立 export/prelude 兜底路径。
2. SDK 宏直接引用实际定义模块；删除依赖 re-export 的宏出口，必要第三方依赖在消费者 manifest 显式声明。宏导出只使用语言要求的定义出口，不增加第二个转发路径。
3. 同 root、同 visibility 和同 attributes/cfg 的 import 在所属模块头合树。测试 import 在测试模块头。结构体字段、签名和函数体遵守[使用点规则](#rust-use-sites)。
4. 禁止生产 glob import、可执行 block 内 import 和机械路径式 alias。使用约定的错误类型别名，遇到真实命名冲突时在私有 `use` 声明中按来源或职责消歧。
5. 无参名义工厂归返回类型，完全等价时使用 `Default`；unary 行为归语义 owner；无 owner 的数值/slice kernel 可以是 free function。
6. 多参数行为归维护不变量的 owner、返回类型构造器或具有真实稳定语义的 input value；不机械归第一个参数，不造一次性 extension trait 或空 wrapper 骗过检查。
7. 删除无语义薄转发；只有真实验证、typed error、授权、事务、生命周期、观测或 adapter 边界才有保留理由；多写一条无用日志不构成边界。
8. 超过四词的函数名进入语义 review；允许审查后保留准确名称，禁止机械缩写或损坏测试描述来满足计数规则。
9. 禁生产 fallible `unwrap/expect`，禁以 `allow/expect/cfg_attr` 抑制 clippy/unused 来遮蔽问题；删除字符串化/单位类型错误吞并。
10. `unsafe` 限于真实、逐项审计的 native/platform 边界；业务、models/contracts 和纯协议内核禁止。外部代码按来源 inventory 区分，不为规避检查修改 vendor。
11. 禁 `inline(always)`；`inline` 必须有绑定源码/profile的可重复基准证据。“lock-free/零拷贝/零分配”等完整链路声明逐层核验，不能由单个 crate 或局部指标推断。

规范在 P01 同时覆盖当前自有实现、SDK 宏与生成物的自有来源；generated/test/framework 标签不能成为整文件跳过规则的理由。语言要求的 foreign trait/ABI 入口按实际编译结构识别，只影响相关命名/ownership 判断，不豁免业务安全或公开路径。

### 5.1 首方 Rust 模块文件布局

2026-11-27 用户有限裁决统一首方 Rust 模块文件布局，包含南向驱动和协议内核。原批准 V2 文本按原 SHA-256 `5896d5c8eef46b2080e80fc446854c78eae9070166530838b86076755f3a4907` 保存。此裁决沿用 11 项范式、32 个稳定规则 ID 和已有架构入口。

1. 叶子文件模块使用 `name.rs`。拥有外置 Rust 子模块的目录，用 `name/mod.rs` 作为父模块唯一入口。行内模块留在其所在文件。与源码同名的数据或资源目录不决定模块布局。
2. `#[path]` 实际加载的文件模块纳入判定。显式选择的叶子夹具保留表达行为的物理文件名，局部声明可继续用有意义的别名。Cargo crate 根按实际 target 识别，包括 `lib.rs`、`main.rs`、`build.rs`、bin、test、example 和 bench。
3. 根据真实 Cargo target 和模块声明确认旧父文件与移入目录的位置。重新核对相对 `#[path]`、`cfg_attr`、`include!`、夹具、文档和制品输入。迁移保留逻辑模块身份、可见性与业务 owner，旧父文件随迁移移除。第三方与生成输出继续按语义及来源审计。

南向 `connection/mod.rs`、`bus/mod.rs` 与其子模块保留真实连接、总线与试次的原有职责。具体调用及独立对端证据见 [南向统一范式](../05-southward-module-conventions.md)。

<a id="rust-use-sites"></a>

### 5.2 模块头导入与使用点路径

2026-12-03 起，本规则适用于全部首方手写 Rust，包括产品、SDK、驱动、工具、测试、示例和基准。沿用 RS001、RS002 和 RS004。P03 最终候选须以新规则验收，历史 P01 收据按原版本复验。

- **类型使用短名。** 首方类型和 trait 从定义模块导入，标准库与第三方库使用其公开路径，导入放在所属模块头。已经在作用域内的本地类型、泛型参数和 prelude 名称直接使用。字段、枚举载荷、函数参数和返回值、泛型实参、约束、`impl`、局部类型标注及类型转换都使用短名。例如导入 `ProcessMemory`、`TaskExit` 后，分别写 `memory: ProcessMemory` 和 `Option<TaskExit>`。
- **调用最多保留一个限定者。** 自由函数可直接调用或用 `模块::函数`，关联函数、常量和枚举成员可用 `类型::成员`。同样适用于将函数项当作值传递。导入 `tokio::{runtime::Builder, time}` 后写 `Builder::new_current_thread().enable_all()` 和 `time::sleep(delay).await`。按路径段判断，`Vec::<T>::new()` 的泛型实参和 `.` 方法链不增加限定层数。
- **同名按真实身份消歧。** 在模块头用私有 `use … as …`。项目固定将 `std::io::Result`、`std::io::ErrorKind`、`anyhow::Result` 分别导入为 `StdResult`、`StdErrorKind`、`AnyhowResult`。标准二参数 `Result<T, E>` 和已有领域结果类型保留原语义。两个不同的 `Builder` 同时使用时，可将 Tokio 的命名为 `TokioRuntimeBuilder`。别名只改变本模块的拼写，保持可见性、错误类型和 trait 选择。沿用现有的禁止转发规则，不用 `pub use`、额外的 `type` 声明、包装函数或通配导入缩短路径。
- **保持 Rust 的解析语义。** 保留 `Self::Item`、`T::Item` 和消除歧义所需的 `<T as Trait>::method`，其中可导入的类型及 trait 仍使用短名。宏调用方手写的 Rust 表达式也适用，包括 `select!` 的分支。导出宏的 `$crate` 及生成给仓外调用方的代码，只在宏卫生或调用方名称解析实际需要的位置使用定义路径。导入声明、模块声明和可见性路径按各自的语法检查。第三方源码和历史固定输入按来源审计。[Rust 限定路径](https://doc.rust-lang.org/reference/paths.html#qualified-paths) · [宏卫生](https://doc.rust-lang.org/reference/macros-by-example.html#hygiene)

同时用到下列名字时，模块头的写法如下。实际文件只导入自己的使用项。

```rust
use anyhow::Result as AnyhowResult;
use ng_gateway_models::lifecycle::TaskExit;
use ng_gateway_runtime::execution::ProcessMemory;
use std::io::{ErrorKind as StdErrorKind, Result as StdResult};
use tokio::{runtime::Builder, time};
```

架构门禁应在实际 Cargo 模块上下文定位类型和调用，报告文件、使用点和解析目标。正例覆盖模块函数、关联函数、同名类型、上述三种错误别名、泛型关联项及仓外宏调用。反例覆盖字段、返回值、函数体和宏参数中的可导入长路径，以及将 `anyhow::Result` 写在签名中。用同名模块与泛型关联类型的编译反例检验消歧，避免按大写、小写或 `::` 文本计数误判。入口为 `cargo xtask architecture check --format json`。

<a id="rust-function-test-cfg"></a>

### 5.3 函数体内禁止测试条件分支

所有首方手写 Rust 的函数、方法、闭包及其嵌套块内禁止 `#[cfg(test)]`。语句、`match` 分支、构造器字段和调用参数都在检查范围内。通过 `not(test)`、`all`、`any`、`cfg_attr`、`cfg!(test)` 或宏展开按测试模式选择另一条执行路径，同样违规。此规则从 P03 起持续适用。

测试驱动、故障注入、计数探针和测试断言在测试模块或夹具中装配，让具名用例继续经过实际的业务入口。模块级 `#[cfg(test)] mod tests;` 和独立测试项可以保留。迁移时同时核对原分支覆盖的成功、失败及资源退役行为。

`cargo xtask architecture check --format json` 应对照首方源码语法树和实际默认、测试编译上下文，报告文件及函数内位点。反例包含门控语句、门控的 `match` 分支和宏中的测试分叉，正例包含模块级单测挂载。P03 最终冻结前清零，后续发现新增位点时阻断验收。

## 6. xtask 可执行设计与阻断规则

本节是 P01 要实现的 CLI/规则契约，目前 ng-gateway 尚未具备这里的完整检查器。P01 必须实现真实检查、正反 fixture、全仓整改与 CI；不能只把命令写进文档或给脚本空壳。

### 6.1 命令与判定层级

```bash
cargo xtask architecture check --format json
cargo xtask architecture audit-functions --format json --require-reviewed
cargo xtask contracts check
cargo xtask config check
cargo xtask schema verify
cargo xtask system verify --phase P01
cargo xtask performance run --phase P01
```

以上 `--format`、`--require-reviewed`、`--phase` 为拟新增 CLI 参数，实施时与 tests/help/CI 一起定义。后续 system/performance phase 依据 registry 自动选择必需 case；不让调用者任意删掉关键 case 取得成功。

- **Hard**：有明确结构/编译/契约依据的违规；命令非零退出，不能靠 review disposition、ignore 或 allowlist 通过。
- **Review**：需要判断语义归属、真正边界或性能证据的候选；审计命令必须输出。CI 使用 `--require-reviewed`，未处置/证据失效的 review 非零退出。
- **Behavior / Performance**：事务、取消、线性化、顺序、恢复与真实资源/性能只能用对应 harness/实验判定；测试未运行、零 case、超时、源码漂移均不能算通过。

syntax/metadata 读失败、未知 package/type role、未解析宏、缺 required descriptor 或不支持的 syntax/cfg 必须报告诊断并阻断，不能静默忽略。Rust 编译负责类型/coherence 证明，AST 不冒充完整类型检查器。

### 6.2 稳定规则目录

| Rule ID | 检查内容                                                                                                   | 判定与执行入口                                                                              |
| ------- | ---------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| AR001   | models/contracts/error/SDK/core/Web/repository/common/app/protocol 的直接与传递依赖、target/feature        | architecture check：metadata + layer graph，Hard                                            |
| AR002   | Entity/ActiveModel/SQL identifier/ORM derives/DB handles 仅在私有持久化边界，无公开泄漏                    | architecture check：AST可见性/签名/字段/宏来源 + compile，Hard                              |
| AR003   | Web API/routes/handlers 无业务状态、wire DTO、权威cache/事务；仅 transport与ports                          | architecture check：role/module/signature与依赖，结构违规Hard，语义缓存Review               |
| AR004   | models纯状态无 I/O/runtime；contracts无 registry/Handle/permit/任务；runtime/authority不进入serde/schema根 | architecture/contract check：类型图与traits/roots，Hard                                     |
| AR005   | 全部 `pub use`/restricted re-export、glob/prelude兼容出口、旧symbol/parser/alias                           | architecture check：UseTree/导出路径/调用方与删除inventory，Hard                            |
| AR006   | 无全局context/instance/get_db/downcast/宽Gateway；bundle不进入业务Deps，必要依赖不是未初始化Option         | architecture check：符号引用与类型关系，确定违规Hard，其余Review                            |
| AR007   | SDK factory宏引用定义路径，macro外部依赖在消费者声明，禁export兜底                                         | architecture check：token/known expansion + package manifest + compile fixture，Hard        |
| AR008   | 所有工作入口存在owner、count/bytes/work或结构上界、取消/drain/retire契约                                   | config/architecture check：描述缺失或非法Hard；真实所有权由INV行为case证明                  |
| AR009 | 纯南向协议内核及连接、SDK 会话、framing/value 适配所有权。已抽取内核的驱动清除旧 protocol namespace | architecture check 检查 Cargo 依赖、模块结构、实际宏与原入口删除。Hard/Review 依据对应判据 |
| RS001   | 模块头按 root、visibility 和属性合树，类型在使用点用短名，调用最多保留一个限定者 | architecture check 核对模块作用域、UseTree 及使用点解析，确定违规为 Hard |
| RS002   | 禁函数/method/closure/任意block内import                                                                    | architecture check：block-aware Visitor，Hard                                               |
| RS003   | 生产glob import禁止，test来源准确区分                                                                      | architecture check：AST/cfg/target来源，Hard                                                |
| RS004   | 标准错误类型使用约定的私有导入名，其他别名与真实冲突或领域角色一致 | architecture check 核对绑定的定义和使用点，确定违规为 Hard，存在语义歧义时进入 Review |
| RS005   | 生产fallible unwrap/expect、错误吞并路径                                                                   | architecture check + strict Clippy + typed行为fixture，确定违规Hard，未能证明的路径Review   |
| RS006   | 禁mask违规的lint allow/expect/cfg_attr，包括宏自有来源                                                     | architecture check：attribute/meta/token，Hard                                              |
| RS007   | unsafe只在已审计native/platform边界，纯层forbid unsafe                                                     | architecture check + compile：无有效source-bound审计证据Hard；具体安全性仍须Review/行为测试 |
| RS008   | inline(always)禁止；inline/性能声明绑定可重复证据                                                          | architecture/performance check：禁止项或缺证据Hard，链路性质Review + benchmark              |
| FD001   | 超过四词名称                                                                                               | audit-functions：Review，不能照搬reference的Hard计数政策                                    |
| FD002   | 无参名义工厂/Default归属                                                                                   | audit-functions：已解析owner且无额外上下文的错位Hard，语义歧义Review                        |
| FD003   | unary行为的实际owner                                                                                       | audit-functions：已证明归属错误Hard，边界/foreign operand语义Review                         |
| FD004   | 多参数/同类operand/返回构造器归属                                                                          | audit-functions：Review后改到真实owner，不机械强制第一参数或运算符                          |
| FD005   | 私有exact forward与public边界                                                                              | audit-functions：无实际边界的exact forward Hard；存在授权/事务/生命周期/adapter的候选Review |
| FD006   | context-free标准转换与contextual projection/parse                                                          | audit-functions：确定平行手写转换Hard，有上下文/语义歧义Review                              |
| FD007   | Repository/服务I/O由具体transaction/invariant owner拥有                                                    | audit-functions + architecture：free DB helper/连接外泄Hard，真正adapter边界Review          |
| CT001   | Request/Command/Record-Projection/View独立role与authority信任边界                                          | contracts check：类型inventory/roots +反序列化/授权fixture                                  |
| CT002   | PageWindow 1/50/500与稳定cursor，无非法默认/深OFFSET                                                       | contracts/schema/system：边界fixture、查询shape和真实DB行为                                 |
| CT003   | Patch/NullablePatch与独立状态/凭证/调解command                                                             | contracts check + mutation行为，omission/value/null正反fixture                              |
| CT004   | 内部同构serde round-trip禁止                                                                               | architecture check：dataflow/source角色，确定内部转换Hard，真实wire/存储/协议边界Review     |
| CT005   | typed error/cause，无字符串兜底/`From<Error> for ()`/空结果吞并                                            | architecture/contract check：类型/实现/dataflow +cause/失败fixture                          |
| CT006   | 400/401/403/404/409/410/413/422/429/503和operation waiter语义                                              | contracts/system：真实HTTP+持久状态，不仅比对常量                                           |
| CT007   | 明确schema/TS根、嵌套runtime排除、生成物无漂移                                                             | contracts check：type graph +确定性生成/compile，Hard                                       |
| CT008   | wide integer精度、quality/time/unknown、snake_case与协议原生字段                                           | contracts/system：wire fixture +Rust/TS/协议对端向量                                        |

这些 ID 是稳定诊断身份，附属 fixture/case 随同对应规则实现。Layer/type-role inventory 描述允许的最终架构；删除inventory描述必须不存在的旧路径，不能成为保留违规的 allowlist。

### 6.3 扫描、模块与宏的正确边界

RS006 的编译匹配器可在原 Cargo 事件流、编译器 wrapper receipts 和 lint registry 上使用
`--emit-match-receipt` 记录一次实际调用的结果。对应的 `--verify-match-receipt`
从同一组原件重新执行匹配，并比对全部结构化字段。每个第一方 Cargo 角色都有明确的当前匹配、
仅缓存或缺失状态。仅缓存和匹配缺失按原规则处理，不能提供当前编译调用证据。
对于 Cargo 清单声明 `harness = false` 的 test 或 bench，编译收据必须带有 `cfg(test)`，
并和 Cargo 记录中的同一目标及物理产物匹配。

该收据只描述本次已选 Cargo 事件。正式架构覆盖继续要求正常命令的同源快照和完整 Cargo unit/cfg
清单，还需独立核对扩展目标、合规 feature 组合及每条规则的正反与实际业务场景。

1. 使用 Cargo metadata识别真实workspace members/targets/dependency rename/cfg/features，并按源来源区分自有、第三方和自有patch；不能假设ng-gateway也采用oxide的crates/<crate>布局。
2. 用 `syn::parse_file` / `Visit` / `UseTree` 建立文件/inline/out-of-line模块图；类型索引以package+target+完整module+nominal identity定位，处理shadow/alias/re-export来源，不只比对type尾名。
3. 在AST中遍历attributes/cfg_attr、impl/trait、字段/签名、closure/block及已知factory/newtype宏。不能靠一段contains或统计函数名次数证明规范/运行正确性。
4. 宏注册必须说明自有定义、输入形状和可检查输出；未知/proc macro语义由明确编译fixture与实际展开验证。不能仅见到generated注释就跳过整文件，也不能对不支持的宏返回空结果。
5. 同一规则覆盖全部合法target/feature，变化cfg、rename、包装token或把代码藏进macro都不能绕过；测试与外部ABI入口只适用其真实结构差异。

需要验证模块绑定退役时，可向 `resolve_module_binding` 明确传入 `expect: "absent"`。查询会检查当前实际 Cargo 的每个活跃模块上下文。任一上下文出现已解析绑定或仍待解析的同名条目，查询都失败。没有活跃编译上下文时也会失败。默认查询仍要求绑定能够解析。

`architecture check` 和严格函数审计都独立报告 `module_layout`。手写图从 Cargo target 出发解析源码。`module_layout.compiled` 读取与当前源码和同一次默认 HIR 运行绑定的直接外置子模块边，复核实际具名父文件。默认上下文中观察不到子模块的文件，仍须对照实际测试与其他合法 cfg。行内声明、生成 include、宏展开及各平台覆盖按对应编译输入核定。目录布局沿用现有范式与门禁身份。

2026-10-14 南向模块实际决策见[统一范式](../05-southward-module-conventions.md)。该专项已进入协议主计划；采用真实 connection/session/framing/value_codec 或 bus/client/association 所有者。当前 `check-protocol-boundaries` 的 Cargo/模块 AST 检查不代替宏展开、全类型归属、业务行为或性能证据，不能把其它尚未实施的 P01 命令称为已存在门禁。

### 6.4 实施文件与报告契约

拟在 `ng-gateway-xtask/src/architecture/` 下分开 source index、layer rules、export/import rules、function audit、findings/report；`src/contracts/` 管理DTO/schema/TS检查。具体policy放 `ng-gateway-xtask/policy/`：layers、type roles、runtime contracts、source-bound inline/native审计和review dispositions。

static命令依赖CLI/metadata/AST/轻量序列化/哈希，不链接core/repository/storage/models的运行实现；schema/contract generation/system/performance通过受管子进程编排。所有验证子进程有timeout/cancel/reap/真实exit状态。

每条 Finding 至少包含 `rule_id`、`severity`、`package/target/module`、`path/span/item`、原因、建议语义owner、证据状态和对应phase。总报告包含source/policy digest、target/features、inspected/unsupported数、hard/review计数。输出确定排序，text与JSON同源，不能打印secret或把截断报告当完整成功。

Review disposition记录rule/item identity、source及必要callee/contract digest、判断理由、证据和结论。源码或相关依赖/契约变化后必须重新审查；不能用glob/path/name永久豁免。Hard永远不能通过disposition“批准”。native/inline审计是定义必要真实边界和证据，不能变成legacy违规免检名单。

Runtime contract registry将INV01—INV15绑定到实际package/target/case、legal cfg、required_phase与证据类型。已经实现的路径进入P01真实回归；新增能力在对应phase阻断。不能选空filter、忽略已有case、返回`passed`替代执行；报告分别列出已验证、失败、阻塞与未到实施阶段的约束。

### 6.5 CI 与防绕过验收

CI固定运行architecture check、audit-functions --require-reviewed、contracts/config/schema和适用system/performance phase。任何Hard、未处置Review、缺mandatory case、child process失败/超时、生成物漂移或source mismatch都使对应job非零。PR不得绕过、禁用或引入永久例外。

P01必须先建立正反fixture：同root/不同cfg import、block/closure import、rename/shadow/cross module、所有可见性re-export、macro出口、context-free与contextual转换、合法adapter与无语义forward、typed cause、Page/Patch/null/HTTP、runtime嵌套schema、generated标记绕过、unsupported syntax与零case。Rule engine自己同样通过fmt/严格Clippy/unit tests。

## 7. oxide-arb 参考：复用机制，按网关规范调整

本轮只读核验以下reference源码，其HEAD为 `78cdaa96651cc5c3801bb2e822ab1ceb5f6df49c`；这些是当前源码机制证据，不是本轮运行检查通过的结论。

| Reference入口                                                                                                             | 可参考机制                                                              | 网关调整                                                                                   |
| ------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ |
| [xtask command enum](/Users/eason/code/personal/rebirth/oxide-arb/crates/quant-pivot-xtask/src/main.rs:179)               | architecture check/audit-functions命令拆分                              | 保留清晰命令族，增加structured report与require-reviewed                                    |
| [architecture runner](/Users/eason/code/personal/rebirth/oxide-arb/crates/quant-pivot-xtask/src/architecture.rs:72)       | Cargo metadata、依赖/边界和AST检查统一阻断                              | 增加网关pure models/contracts、private ORM、Web DTO与runtime schema规则                    |
| [public API/source style](/Users/eason/code/personal/rebirth/oxide-arb/crates/quant-pivot-xtask/src/architecture.rs:2047) | syn解析、UseTree、preamble、visibility+attrs+root分组和BodyStyleVisitor | 自有re-export零容忍；不继承facade/受限macro re-export例外                                  |
| [function audit](/Users/eason/code/personal/rebirth/oxide-arb/crates/quant-pivot-xtask/src/function_design.rs:19)         | FD001—FD007、TypeIndex、import scopes、Hard/Review、span诊断与fixture   | FD001从Hard改Review，多参数/转换/forward按真实语义判定，类型索引升级完整module identity    |
| [reference CI](/Users/eason/code/personal/rebirth/oxide-arb/.github/workflows/ci.yml:68)                                  | CI实际运行architecture check                                            | 网关还必须运行require-reviewed，使未处置Review无法漏过                                     |
| [reference xtask dependencies](/Users/eason/code/personal/rebirth/oxide-arb/crates/quant-pivot-xtask/Cargo.toml)          | 可检查CLI/AST依赖与重型任务边界                                         | reference当前依赖含API/ORM/storage/repository/system-tests；网关static检查保持轻量进程编排 |

Reference的一部分业务检查采用source fragment/count；网关只允许它辅助删除inventory，不用它证明取消、事务原子性、generation/ACK或budget真实性。其固定线程/分区、PostgreSQL/ClickHouse、allocator和Polymarket业务规则不移植到盒子。第三方trait/FFI等结构边界按真实语言要求处理，不建立旧symbol例外。

## 8. 工作包 A：规则与真实可执行检查

- [ ] P01.A1 按第6节规则目录/CLI/报告契约实现 architecture check 与 audit-functions 的 AST/module/metadata 引擎，先写正反 fixture。覆盖自有生产/test、cfg、嵌套模块、rename、宏展开的公开路径、generic/associated type、trait orphan/coherence、schema 根穿透。
- [ ] P01.A2 硬规则：无 pub use/受限转发/glob re-export/旧 alias、树形 imports 在模块头、无 fallible unwrap/expect/新 suppression/无审计 unsafe/无证据 inline；models/contracts/SDK/Web/repository 依赖与 private Entity。
- [ ] P01.A3 所有权审计：无参工厂归返回类型/Default、 unary 归语义 owner、多参数归维护不变量的 owner；无上下文转换 From/TryFrom；无意义薄转发删除。名称超过四词及语义不可静态判定项为 review，逐项留结论；不机械截短测试描述。
- [ ] P01.A4 禁内部 serde round-trip、字符串兜底、`From<Error>` for ()、失败空结果；runtime model 不进入 serde/schema 根；Web DTO/业务状态定义只允许在相应 owner。
- [ ] P01.A5 同期实现 contracts/config/schema check 与 system/performance 真实 harness 编排：使用明确 roots/默认值/单位/现有测试场景/临时 DB 与 reference peers。缺少场景、零 case、未知命令、运行超时不能成功。static 命令不能链接业务栈。
- [ ] P01.A6 普通开发 CI 核合法 target/feature 组合，执行 audit-functions --require-reviewed、结构化诊断及不变量注册检查。分别验证合法 Modbus 和 OPC UA bench。保留协议边界和 SDK 检查，退役旧命令转发。专用四平台 CI 在阶段外交接。

## 9. 工作包 B：类型、DTO、错误与私有持久化

- [ ] P01.B1 建立逐类型 inventory：定义、行为/impl、serde/schema、DB trait、macro caller、全部消费者。遵循 [唯一归属表](../02-target-architecture.md)，不能按 Request/Info 后缀批量搬文件。
- [ ] P01.B2 迁 NGValue、PointSample/质量/时间、控制状态/phase/binding、ID/revision 与纯 runtime 模型；SDK→models，models 不再依赖 SDK。移除 ORM 派生，enum/string/JSON DB mapping 留在 persistence。
- [ ] P01.B3 拆出 contracts：身份/改密/WS ticket、控制 list/detail/cancel/reconcile、工程 browse/capture/compare/preview/commit/publication、配置、系统/log、网络/诊断/证书、WS snapshot/messages、北向 envelope。管理 snake_case/wide integer 字符串一次切换；协议字段按其规范。
- [ ] P01.B4 Request→Command→Record/Projection→View 信任边界清楚。PageWindow 默认 1/50/500；cursor 稳定；Patch/NullablePatch 分清保持/赋值/null。状态、凭证、调解用独立命令；基础校验不替代执行时授权/代际校验。
- [ ] P01.B5 error 无 ORM/Web/Tokio；repository/core 保留 cause 与结构化错误，Web 统一 400/401/403/404/409/410/413/422/429/503。控制 waiter timeout 不改变 operation 的持久状态。
- [ ] P01.B6 所有 Entity/SQL identifier 移到持久化私有模块；业务/查询/多实体事务用例 ports 放 models，明确返回 record/projection/commit facts。迁移 core 中直接 ORM/Repository/Storage 使用和 Web 直接 manager/DB 使用；不暴露事务句柄或 DB 泛型。
- [ ] P01.B7 无 I/O 校验、固有 impl、Drop、标准转换和 serde 随定义迁移，使用本地 adapter 遵守孤儿规则。去除 models 中 atomic store/config loader/认证通知具体 runtime 对象，执行层拥有这些对象，pure authority 不可反序列化。
- [ ] P01.B8 contracts 的 management/plugin-wire 家族清楚；SDK 无管理导入/ORM；Schema 和 TS 只从明确 wire roots 生成，嵌套 runtime/authority 对象同样禁止。生成物提交策略与 package 元数据符合统一发布集合。

## 10. 工作包 C：ActiveControl 与装配闭环

- [ ] P01.C1 `LiveControlRegistry<P>`/`ActiveControl<P>` 在 models control runtime；ID+InvocationGeneration+Weak owner 完全私有；有界登记，guard 不 Clone/serde，Drop 同 crate。
- [ ] P01.C2 Drop 比较代际与 Weak::ptr_eq，只删除本次取消资格。它不取消业务、不发协议 Cancel、不释放 occupancy、不写审计、不授权重发。历史/恢复记录永远不能 register 为 live owner。
- [ ] P01.C3 锁内只有有界内存行为；poison/异常进入明确 unavailable，core 从故障位关闭相关准入。登记容量、退役项、旧 guard 都有结构上界。
- [ ] P01.C4 新 app 建立真实 composition root 与八个 bundles；Repository 实例和各服务只注入准确 ports/Deps；AppContext 仅只读句柄，Application 唯一 lifecycle owner。不等 P03 才删除 APP_CONTEXT/Gateway/downcast/get_db。
- [ ] P01.C5 拆宽泛 NGGateway；Web 初始化一次 `Data<ManagementServices>`，仅持有 ports，framework adapter 私有 transport。common 只保留 runtime 设施，无数据库、应用定位或业务配置写入。
- [ ] P01.C6 确立 TaskInstanceKey/ShutdownReport 与执行 owner 注册/预算契约，将现有 spawn/CPU/队列/cache 入口分类并使其实际受管、有界；P03 深化启动/故障/停机算法，不接受新的无 owner 或无预算工作入口。

## 11. 工作包 D：全仓 caller 迁移与删除

一次性迁移十驱动、四插件、宏生成路径、core/repository/storage、Web、UI、benchmark、部署配置/schema 和测试。SDK 宏引用实际定义路径，需要的第三方依赖在消费者 manifest 显式声明；不通过 export 模块偷偷转发。

必须删除旧 DTO/Entity/model 声明、domain/entities prelude 转发、SDK/common/repository/lib.rs re-export、旧管理 wire parser、旧 import/alias、`From<Error>` for ()、serde round-trip、全局 context、隐式 DB、应用级 downcast、宽 Gateway 及过时自有 Windows 产品路径。已审计第三方代码不为本项目规则修改。

目录父模块迁移按文件前像和实际 Cargo 模块图分批实施。每批记录旧路径退出、新入口、受影响调用、相对文件引用和同源门禁。子模块改名或职责变化按各自业务语义另行验证。历史收据继续绑定其原始文件清单。

## 12. RED / GREEN 与退出条件

2026-11-28 用户有限修订仅适用于 P01.D3 Modbus 零规则入口 p99。原批准 V2 及其历史 1.05 阈值和终态保留。现行优化目标为候选与基线的 p99 中位数比值 ≤1.10。超出时记录基线、候选、绝对差值、比值及偏差追踪状态，此偏差本身不否决签收或触发加跑。实际同机同构建条件、至少五对交错原始轮次、完整性、绑定、业务正确性、吞吐保留 ≥95% 和其他矩阵义务维持硬要求。

| 必须先失败、修复后通过                                              | 证明                                            |
| ------------------------------------------------------------------- | ----------------------------------------------- |
| 禁止路径/依赖/DTO/Entity/runtime schema/import/macro 各正反 fixture | 检查器确实识别违规且不误伤定义模块              |
| Request/Patch/null/整数/分页/HTTP 错误 fixture                      | 语义与生成 TS 一致；cause 没有被字符串吞掉      |
| ActiveControl 旧 Drop、新代际、同 ID/不同 owner、poison、历史无资格 | 类型迁移保持并加强取消语义                      |
| 跨 crate trait/serde/macro 编译和动态 host+插件 smoke               | orphan、依赖与 native cohort 完整合法           |
| 原控制/工程 publication/latest/认证/WS suite                        | 代码整理没有缩减既有状态与权限                  |
| Modbus 零规则真实同机成对基准 | 至少五对原始轮次，吞吐保留 ≥95%。入口 p99 ≤1.10 为优化目标，超出时记录偏差及追踪状态。 |

- [ ] INV01—INV15规范、DTO/错误与代码范式正文在本phase完整定义，AR/RS/FD/CT规则及其正反fixture/mandatory runtime case已注册；后续phase不能只靠文档引用自称已验证。
- [ ] 所有新 xtask 命令与参数可运行且接入 CI，无空壳、零 case、永久 allowlist 或 compatibility path；Hard/未处置或失效Review均真实非零退出。
- [ ] 全仓范式/类型/边界 hard=0，包括适用首方目录父模块。所有 review 已判定并说明，完整 resolved target/feature 图符合设计。
- [ ] 所有 caller 已迁移，旧路径/实现已删除，canonical schema/TS 生成无漂移。
- [ ] 显式 app/ports 真实装配并可运行；root/UI 全 workspace 的适用 fmt/Clippy/test/typecheck/浏览器基线通过。
- [ ] 行为与性能证据绑定当前 source 和真实动态产物；P02 没有被迫携带基础违规。

- [ ] 四个 SDK `0.2.0` crate 的 crates.io 发布、Docker Hub 上双 Linux SDK 参考宿主的不可变 OCI index digest、公共匿名空缓存安装及同源仓外插件行为具备实际收据。发行恢复与回退按批准 V2 核验。
- [ ] 登记主机产品版本与发行契约的设计和验收计划。已批准标签为 `v<SemVer>`，产品版本取自标签解引用提交的 Cargo 产品包。计划覆盖跨渠道版本映射、稳定及预发布升级次序、Linux 包、Homebrew、Helm、OCI、草稿及同源资产重试。产品版本、SDK 版本、数据库 `boot`、API header 和 C ABI 分别定义。当前交付设计和验收计划，整机实际新版发行仍归原产品阶段。

阶段后续：P02 深化 schema/事务/单写者；P03 深化 lifecycle/runtime 配额。任何工程规范缺陷在后续发现都要立即修复，不能回退或关闭这里的门禁。
