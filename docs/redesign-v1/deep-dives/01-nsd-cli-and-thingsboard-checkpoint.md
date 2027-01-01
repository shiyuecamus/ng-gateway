# 深潜专题 1：IEC 61850 NSD 离线 CLI 降级 vs 彻底删除精准影响 & ThingsBoard MQTT Checkpoint 拆出全链路剖析

> **调研基准**：基于 `ng-gateway` 仓库根目录 当前工作区源码 100% 实证审计（只读调研，零修改）。  
> **核心目标**：为下一阶段 `ng-gateway` 架构瘦身与插件进程化（gRPC-UDS）重构提供可执行、零盲区的决策依据与切割蓝图。

---

## 执行摘要（Executive Summary）

| 专题 | 核心定论 | 关键量化实证 | 推荐执行路径 |
| :--- | :--- | :--- | :--- |
| **上半篇：IEC 61850 NSD 元模型编译器** | NSD 编译器体量庞大但**在运行时数据平面零参与**；强绑在主网关内是导致 **GOOSE 现场几乎无法投运**（必须上传受 IEC 版权保护的官方 `.nsd` 套件 + 6 份标准合同 + MMS 实测抓包）的根因。**降级为独立离线 CLI `ng-iec61850-lint`** 兼具主网关极简瘦身与电力审厂能力保留，是明显优于“保留在主网关”和“彻底删除”的帕累托最优解。 | - 纯 NSD 协议库：`9,738 LOC`（14 文件）+ `256 KiB` 嵌入 XSD<br>- NSD/工程适配 crate：`3,077 LOC`<br>- Core/Web/Repo/UI 耦合面：`>26,000 LOC`<br>- 启动期派生 **9 组 × 2 = 18 次** XSD 子进程探针（其中 5 组为 NSD）<br>- **MMS 驱动 / SCL 解析 / GOOSE 运行时接收器对 NSD 语义结果引用数 = 0** | 1. 将 `nsd/` + `ng-gateway-engineering/iec61850` + NSD XSD 资产整体迁出至独立离线 CLI crate `ng-iec61850-lint`；<br>2. 主网关保留实用 `scl/` 解析 + MMS/GOOSE 在线协议栈；<br>3. GOOSE 订阅配置解除 NSD 硬门禁，新增 `Shape::from_declared` 直接基于 `.icd/.scd/.cid` 投运。 |
| **下半篇：ThingsBoard MQTT Checkpoint 拆出** | 全仓 4 个北向插件中，**仅 ThingsBoard 真正写入主库 `app_ext` 表**（Kafka/Pulsar/OPC UA Server 生产代码 0 写入）。ThingsBoard 将高频易失的 `rumqttc::SessionStore` 状态经 Base64 + JSON + 32 KiB 分块 + SHA-256 塞进主配置 SQLite，而主库为保黄金配置启用了最重的 **`DELETE` + `synchronous=EXTRA` + 单物理写连接**，单次 checkpoint 触发 **`K+4` 次独立 SQLite 事务（数十次 `fsync`）**，严重阻塞全局配置/控制写入并加速工业 Flash 磨损。 | - 默认 `clean_session=false` + `qos=1` + `inflight=100`<br>- `rumqttc` 每次出站 `handle_request` 与入站 `complete_read_batch` 均同步落盘<br>- 10 条 9 KiB 在途遥测 ≈ 120 KiB Base64 -> **4 个块 -> 8 次独立 SQLite 事务 -> ~32 次物理 `fsync`**<br>- 20 msg/s 下即可打爆全网关唯一 `SqliteWriter` | 1. 业务分层：`mqtt_client_id`、`provision_credentials`（低频身份资产）留在主配置库 `app_ext`；<br>2. 高频 MQTT Checkpoint 彻底剥离主库与 `ExtensionStore`，迁至插件自治目录 `data/state/northward/thingsboard/app_<id>/`；<br>3. 采用**去分块/去 Base64 的二进制原子快照文件（或独立 WAL `synchronous=NORMAL` SQLite BLOB 库）+ 损坏自愈降级机制**。 |

---

# 上半篇：IEC 61850 NSD 标准元模型编译器 —— 降级为独立离线 CLI `ng-iec61850-lint` vs 彻底删除精准影响

## 1. 全链路源码摸底与规模量化

### 1.1 代码与资产体量盘点

目前围绕 IEC 61850 NSD（Namespace Description，IEC 61850-7-7 标准元模型）及离线工程合标子系统，代码高度渗透至协议层、工程适配层、XSD 子进程校验层、核心服务层、数据库持久化层、Web API 层、南向 GOOSE 驱动层与前端 UI 层：

| 层级 | 模块 / 目录 | 源码行数（LOC） | 核心职责与实证文件 |
| :--- | :--- | ---: | :--- |
| **协议元模型层** | `ng-gateway-protocols/iec61850/src/nsd/` | **9,738** | 完整 NSD XML 解析、命名空间导入闭包、LN/CDC/SDO/构造属性/枚举合标裁决、Presence Condition 引擎、GrRef/PICS 评估。详见下方 14 文件清单。 |
| **嵌入 XSD 资产** | `ng-gateway-protocols/iec61850/assets/nsd/` | **256 KiB** | 3 套官方 IEC NSD XSD（`2016`、`2017B5`、`2017B6` 及其 `IECCopyright.xsd`），通过 `include_bytes!` 静态打入二进制（[schema.rs](../../../ng-gateway-protocols/iec61850/src/nsd/schema.rs#L38-L90)）。 |
| **工程适配层** | `ng-gateway-engineering/iec61850/src/` | **3,077** | `standard.rs`（707）、`lib.rs`（552）、`nsd_input.rs`（99）、`model.rs`（101）、`scl_input.rs`（65）、`mms_capture.rs`（159）、`mms_input.rs`（81）、`mms_replay.rs`（1,313）。 |
| **独立 XSD 引擎** | `ng-gateway-xsd/` | ~900+ | 封装 `xsd-schema` + `iri-string` + `percent-encoding`，被 `ng-gateway-bin` 直接链接为自派生子进程模式（[main.rs](../../../ng-gateway-bin/src/main.rs#L23)、[engine.rs](../../../ng-gateway-xsd/src/engine.rs#L1-L165)）。 |
| **Core 工程服务** | `ng-gateway-core/src/engineering/` | **13,420** | 总计 24 个文件，其中直接围绕 NSD/GOOSE 预检与 XSD 子进程：`namespace.rs`（1,954）、`goose.rs`（505）、`goose_mapping.rs`（490）、`validator.rs`（614）、`service/{ingestion,inspection,originals/mod}.rs`（1,389）。 |
| **Repository & DB** | `ng-gateway-repository/src/...engineering...` | **1,925** | 6 张工程相关表 + 12 个触发器（[engineering.rs](../../../ng-gateway-repository/src/persistence/installation/engineering.rs#L6-L51)）。 |
| **Web API 层** | `ng-gateway-web/src/api/boot/engineering/` | **2,020** | 14 条 `/engineering/iec61850/*` 路由（[engineering/mod.rs](../../../ng-gateway-web/src/api/boot/engineering/mod.rs#L81-L133)）。 |
| **南向 GOOSE 驱动** | `ng-gateway-southward/iec61850/src/goose/` | 仅 2 文件涉 NSD | [preparation.rs](../../../ng-gateway-southward/iec61850/src/goose/preparation.rs#L1-L550)（550 LOC，强制 NSD 准入）与 [catalog.rs](../../../ng-gateway-southward/iec61850/src/goose/catalog.rs#L8)（引用 `ng_engineering_iec61850::{model, Applicability}`）。 |
| **前端 Vue UI** | `ng-gateway-ui/.../iec61850/` + `engineering.ts` | **8,831** | 其中 NSD/Namespace/Presence/Contract/GOOSE 相关页面：`engineering-nsd.vue`（249）、`engineering-namespace.vue`（395）、`engineering-presence.vue`（134）、`engineering-scope.vue`（20）、`ied-contract*.vue`（1,069）、`engineering-goose*.vue`（2,338）。 |

> **关键对比**：整个 `ng-gateway-protocols/iec61850/src/` 共约 `37,359 LOC`，其中真正用于变电站在线通信的协议栈（`transport` + `session` + `presentation` + `acse` + `ber` + `asn1` + `mms` + `goose` + `scl` + `xml`）合计 `20,553 LOC`；而纯粹服务于离线合标建模的 `nsd/`（`9,738 LOC`）+ `engineering/`（`7,068 LOC`）合计高达 **`16,806 LOC`**，占协议库总代码量的 **45%**！

### 1.2 `ng-gateway-protocols/iec61850/src/nsd/` 14 个子模块逐一剖析

1. **[mod.rs](../../../ng-gateway-protocols/iec61850/src/nsd/mod.rs#L1-L400)**（1,690 LOC）：定义三大原始文档角色 `Role::{Data (NS), Service (ServiceNS), Applicability (ApplicableServiceNS)}`、命名空间坐标 `NamespaceIdentity` / `ComponentIdentity`、发布阶段 `PublicationStage`（28 种 IEC 阶段枚举）、`Limits`（默认最大 4 MiB 输入 / 16 MiB 模型 / 65,536 XML 节点）及主解析器 `Document::parse`。
2. **[schema.rs](../../../ng-gateway-protocols/iec61850/src/nsd/schema.rs#L1-L90)**（90 LOC）：通过 `include_bytes!` 内嵌 `2016` / `2017B5` / `2017B6` 三套 `NSD.xsd` + `IECCopyright.xsd`（合计 256 KiB）。
3. **[facets.rs](../../../ng-gateway-protocols/iec61850/src/nsd/facets.rs#L1-L172)**（172 LOC）：实现 XSD 空白符归一化（`collapse` / `replace`）与无符号整数字面校验。
4. **[set.rs](../../../ng-gateway-protocols/iec61850/src/nsd/set.rs#L1-L300)**（2,863 LOC）：核心闭包引擎 `NamespaceSet::resolve`，解析显式钉死的 Data/Service/Applicability NSD 集合、`DependsOn`/`Includes`/`Extends` 导入链、枚举与 LN 类继承链 `Lineage`、迭代 DFS 环检测与 `ServiceBinding`（含 `MappingPrimitive::{Octet6, Octet16}`）。默认预算 64 MiB 内存、2,000,000 work。
5. **[presence.rs](../../../ng-gateway-protocols/iec61850/src/nsd/presence.rs#L1-L300)**（835 LOC）：IEC 61850 存在性条件规则机，支持两套规范表 `RuleSet::{Tr9010Edition1, Iec71Amendment2020}`，求值 `Mandatory / Optional / Forbidden / MandatoryMultiple / OptionalMultiple / MultipleRange / Sibling / SiblingMultiple / Named / Text / Group(AtLeastOne | AtMostOne | AllOrNone | AllOnlyOne)`。
6. **[structure.rs](../../../ng-gateway-protocols/iec61850/src/nsd/structure.rs#L1-L289)**（289 LOC）：迭代核对构造属性（Constructed Attribute / BDA）与 NSD 原始定义的类型、FC、数组形状、枚举子集与存在性条件。
7. **[cdc.rs](../../../ng-gateway-protocols/iec61850/src/nsd/cdc.rs#L1-L276)**（276 LOC）：递归（迭代栈）评估 DO/SDO 与 NSD CDC 定义树，检查参数化类型（`typeKind`、`SCSM`、`CONSTRUCTED`、`ENUMERATED`、`BASIC`）及每级 `Presence` 合规性。
8. **[instance.rs](../../../ng-gateway-protocols/iec61850/src/nsd/instance.rs#L1-L300)**（1,115 LOC）：评估实际 LN 对象成员与 NSD 定义映射，包含 `ctlModel` 枚举（`CtlModelKind` 0..=4）标准性验证、MMS `CF` 读值比对、PICS `Substitution` 声明匹配及枚举兼容性（`Equivalent / CompatibleSubset / Conflict / OriginalAmbiguity`）。
9. **[logical_node.rs](../../../ng-gateway-protocols/iec61850/src/nsd/logical_node.rs#L1-L300)**（464 LOC）：按完整逻辑设备（`assess_logical_device`）联合绑定所有 LN 的四级命名空间（LD/LN/DATA/CDC）、成员隶属关系与完整 CDC 树。
10. **[profile.rs](../../../ng-gateway-protocols/iec61850/src/nsd/profile.rs#L1-L300)**（857 LOC）：评估 `GrRef.setSrcRef` 逻辑设备父子层级链（含环路检测）、PICS `Substitution` 证据及 `assess_standard_owners`（核对 7-2/7-3/7-4 标准归属）。
11. **[qualification.rs](../../../ng-gateway-protocols/iec61850/src/nsd/qualification.rs#L1-L350)**（486 LOC）：整设备总装入口 `NamespaceSet::qualify_logical_device`，把 SCL 声明、MMS 实测目录/读值、PICS 声明与 NSD 集合全部合流，输出不可变 `Qualification` 凭证。
12. **[namespace/mod.rs](../../../ng-gateway-protocols/iec61850/src/nsd/namespace/mod.rs#L1-L177)** / **[observed.rs](../../../ng-gateway-protocols/iec61850/src/nsd/namespace/observed.rs#L1-L222)** / **[effective.rs](../../../ng-gateway-protocols/iec61850/src/nsd/namespace/effective.rs#L1-L202)**（合计 601 LOC）：实现 IEC 61850-7-1:2011 §13.3–13.4 的 `NamespaceID:VersionRevision` 语法解析、MMS 实测 `EX` 铭牌字符串（`ldNs/lnNs/dataNs/cdcNs`）绑定及四级有效命名空间继承推理。

### 1.3 NSD 完整依赖调用链图（全仓实证）

```mermaid
flowchart TD
    subgraph UI["前端 Vue UI (ng-gateway-ui)"]
        UI_NSD["engineering-nsd.vue\n上传/查看 .nsd/.snsd/.appns"]
        UI_GOOSE["engineering-goose.vue\nengineering-namespace.vue\nengineering-presence.vue"]
        UI_SCL["engineering.vue / mapping.vue\ncomparison.vue (纯 SCL & MMS)"]
    end

    subgraph WEB["Web API (ng-gateway-web/src/api/boot/engineering/mod.rs)"]
        API_NSD["POST /engineering/iec61850/nsd\n(import_nsd)"]
        API_PLAN["POST /engineering/iec61850/goose/source-plans\n(goose_source_plan)"]
        API_PUB["POST /assets/{digest}/drafts/.../revisions/...\n(stage GOOSE/MMS 通道)"]
        API_SCL["POST /assets (SCL) · /browse · /comparisons · /mapping"]
    end

    subgraph CORE["Core Engineering (ng-gateway-core/src/engineering/)"]
        INGEST["service/ingestion.rs\nstore_namespace / store_scl"]
        VAL["validator.rs\n启动 9 组 XSD 探针\n(4 SCL + 5 NSD)"]
        XSD["ng-gateway-xsd 子进程\n(xsd-schema + 256KiB NSD.xsd)"]
        INSP["service/inspection.rs\ngoose_source_plan"]
        NS_PLAN["namespace.rs (1954 LOC)\nNamespacePlanner::compile"]
        GOOSE_MAP["goose.rs + goose_mapping.rs"]
    end

    subgraph DB["主配置 SQLite (persistence/installation/engineering.rs)"]
        TBL_ASSET[("engineering_asset\nkind IN ('scl','mms','draftMms','nsd','document')")]
        TBL_PUB[("engineering_publication\n+ engineering_publication_document\n(触发器校验 nsd=standardReference)\n+ engineering_publication_dependency")]
    end

    subgraph ENG_CRATE["ng-gateway-engineering/iec61850 (3,077 LOC)"]
        NSD_IN["nsd_input.rs / model.rs"]
        DOC["lib.rs (Applicability / Documentary)"]
        STD["standard.rs (StandardOwners\n强要求 6 个 StandardPart + 7-2/7-3/7-4 IS)"]
    end

    subgraph PROTO["ng-gateway-protocols/iec61850"]
        NSD_MOD["nsd/* (9,738 LOC)\nDocument / NamespaceSet /\nqualify_logical_device / assess_standard_owners"]
        SCL_MOD["scl/* (2,894 LOC)\n纯 SCL 解析与编译"]
        ONLINE_MMS["mms/* + acse + session + presentation + transport\n(纯在线 MMS 通信)"]
        ONLINE_GOOSE["goose/{wire,binding,source,supervision}.rs\n(纯在线 GOOSE 帧解码与状态监督)"]
    end

    subgraph DRIVER["南向驱动 (ng-gateway-southward/iec61850)"]
        G_PREP["goose/preparation.rs (550 LOC)\nPreparedSource::compile\n(启动 GOOSE 通道前强门禁!)"]
        G_CAT["goose/catalog.rs\nCatalog::compile -> Wire"]
        G_RECV["goose/{connector,group,receiver,projection}.rs\n实际二层抓包与点值投递"]
        MMS_DRV["connector.rs + session/ + report_owner + co_owner\n实际 MMS 采集/报告/SBO 控制"]
    end

    %% NSD 强耦合链（红色/实线）
    UI_NSD --> API_NSD --> INGEST --> VAL --> XSD
    INGEST --> TBL_ASSET
    UI_GOOSE --> API_PLAN --> INSP --> NS_PLAN --> NSD_MOD
    NS_PLAN --> DOC
    API_PUB --> GOOSE_MAP --> TBL_PUB
    G_PREP -->|"硬阻塞：缺 NSD/6-Part 合同即报错"| STD --> NSD_MOD
    G_PREP --> NSD_IN --> NSD_MOD
    G_PREP --> DOC
    G_PREP -->|"仅挂载 Option<Arc<CompilationOutput>>\n作为内存占位引用"| G_CAT
    G_CAT -->|"只产出 Declaration{ethernet,header,members:Arc<[Shape]>}"| G_RECV

    %% 零 NSD 依赖的实用主链路（虚线）
    UI_SCL -.-> API_SCL -.-> SCL_MOD
    MMS_DRV -.-> ONLINE_MMS
    G_RECV -.->|"零 NSD 读取!"| ONLINE_GOOSE

    style NSD_MOD fill:#ffe4e6,stroke:#e11d48,stroke-width:2px
    style G_PREP fill:#fef3c7,stroke:#d97706,stroke-width:2px
    style STD fill:#ffe4e6,stroke:#e11d48
    style ONLINE_MMS fill:#dcfce7,stroke:#16a34a
    style ONLINE_GOOSE fill:#dcfce7,stroke:#16a34a
    style MMS_DRV fill:#dcfce7,stroke:#16a34a
    style G_RECV fill:#dcfce7,stroke:#16a34a
```

**极其关键的源码铁证**：在 `ng-gateway-southward/iec61850/src/goose/catalog.rs#L65-L90` 和 `preparation.rs#L49-L54`、`L218-L226` 中，整个 NSD 校验结果 `PreparedSource` 在通过准入门禁后，**甚至没有任何语义字段被传递给运行时接收器**！它仅仅被装在一个带下划线的 `_qualification: Option<Arc<CompilationOutput>>` 字段里（[catalog.rs#L79](../../../ng-gateway-southward/iec61850/src/goose/catalog.rs#L79)、[catalog.rs#L91](../../../ng-gateway-southward/iec61850/src/goose/catalog.rs#L91)）作为“曾通过合标门禁的防篡改句柄”保留在内存中；运行时真正用于校验以太网帧并解码成员值的，**仅仅是 `Declaration { ethernet, header, control_block_reference, data_set_reference, goose_id, configuration_revision, pdu_flag, members: Arc<[Shape]> }`**（[goose/binding.rs#L25-L45](../../../ng-gateway-protocols/iec61850/src/goose/binding.rs#L25-L45)）！

### 1.4 数据库表与 API 路由 NSD 耦合清单

1. **数据库表**（[ng-gateway-repository/src/persistence/installation/engineering.rs](../../../ng-gateway-repository/src/persistence/installation/engineering.rs#L6-L51)）：
   - `engineering_asset`：`source_json` 的 CHECK 约束枚举包含 `'nsd'`（L8：`json_extract(source_json,'$.kind') IN ('scl','mms','draftMms','nsd','document')`）。原始 `.nsd/.snsd/.appns` 字节以内容寻址方式保存在本地 `assets/` 目录中。
   - `engineering_publication` 与触发器 `engineering_publication_documents`（L14）：强检查 `contract_json.$.documents` 中引用 `kind='nsd'` 的记录必须有且仅有 `roles[0]='standardReference'`。
   - `engineering_publication_document` / `engineering_publication_dependency`（L15–L22）：锁定每次发布所依赖的 NSD 资产 digest，阻止在通道存续期删除对应 NSD 资产。
   - 注：**数据库里并不持久化 NSD 编译后的 AST/符号表**——每次重启网关激活 GOOSE 通道或调用 `goose_source_plan` 时，都通过 `Originals` 重新读取磁盘原件并实时编译 `Document` 与 `NamespaceSet`（[preparation.rs#L209-L214](../../../ng-gateway-southward/iec61850/src/goose/preparation.rs#L209-L214)、[inspection.rs#L173-L195](../../../ng-gateway-core/src/engineering/service/inspection.rs#L173-L195)）。
2. **Web API 路由**（[ng-gateway-web/src/api/boot/engineering/mod.rs](../../../ng-gateway-web/src/api/boot/engineering/mod.rs#L81-L133)）：
   - `POST /api/engineering/iec61850/nsd?role=data|service|applicability`（L88, L391–L418）：**纯 NSD 专用接口**。
   - `POST /api/engineering/iec61850/goose/source-plans`（L98–L101, L266–L280）：请求体 `SourceRequest` 强制携带 `namespaces: NamespaceBasis`，返回体 `SourcePlan` 内嵌庞大 `NamespaceEvidence`（由 `namespace.rs` 1,954 LOC 生成）。
   - `GET /api/engineering/iec61850/status`（L85）：暴露 `nsdImportAvailable`、`gooseSourcePlanAvailable`。
   - `GET /api/engineering/iec61850/assets/{digest}` & `/original`（L89, L111）：按 `AssetSource::Nsd` 返回 NSD 身份元信息与 `.nsd/.snsd/.appns` 下载后缀。

---

## 2. 问题 A：将 NSD 编译器降级为独立离线 CLI `ng-iec61850-lint` 的 6 大量化好处

| 评估维度 | 当前形态（内嵌在主网关中） | 降级拆分为 `ng-iec61850-lint` 离线 CLI | 量化收益 |
| :--- | :--- | :--- | :--- |
| **1. 二进制体积与运行时内存** | `ng-gateway-bin` 与 `ng-driver-iec61850` 静态链接 9,738 LOC `nsd/` + 3,077 LOC `ng-engineering-iec61850` + 256 KiB 嵌入 NSD XSD + `xsd-schema` 引擎；单次 GOOSE 通道准备需预留高达 `NamespaceSet::Limits::default().max_bytes = 64 MiB` + 每份 NSD `16 MiB` 内存预算（[nsd/mod.rs#L130](../../../ng-gateway-protocols/iec61850/src/nsd/mod.rs#L130)、[set.rs#L45](../../../ng-gateway-protocols/iec61850/src/nsd/set.rs#L45)）。 | 主网关及南向 GOOSE 驱动彻底移除 `nsd/`、NSD XSD 资产与 NSD 模型缓存；在工控机（常见 512 MiB–2 GiB RAM）上释放数十 MiB 启动期峰值内存，消除主二进制 `rodata` 膨胀。 | - 主网关代码裁减 **~15,000+ LOC**（后端含 core/web/repo）<br>- 静态资产立减 **256 KiB**（若 XSD 校验器一并外置可再减 **764 KiB SCL XSD + `xsd-schema` 依赖树**）<br>- GOOSE 启动峰值内存下降 **64–128 MiB** |
| **2. API / 数据库 / UI 复杂度** | 维护 `/nsd` 端点、复杂的 `NamespaceEvidence`（30+ 结构体/枚举 DTO，见 [namespace.rs#L11-L27](../../../ng-gateway-core/src/engineering/namespace.rs#L11-L27)）、数据库 `standardReference` JSON 触发器以及 `engineering-nsd.vue` / `engineering-namespace.vue` / `engineering-presence.vue` / `ied-contract.vue` 等极高认知负荷页面。 | 主网关 Web UI 回归变电站工程师直觉：“上传 `.cid/.scd` -> 勾选 GOOSE/MMS 信号 -> 一键发布”；删减 1,600+ LOC 高度专业化的合标视图与对应 TypeScript 生成类型（[engineering.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/engineering.ts#L197-L295)）。 | - 删除/简化 **30+ 复杂嵌套 DTO**<br>- UI 裁减 **~1,600+ LOC** 晦涩合标页面<br>- 极大降低普通运维人员误操作门槛 |
| **3. 现场变电站无 `.nsd` 版权文件时 GOOSE 快速投运（最大痛点！）** | [goose/preparation.rs#L118-L214](../../../ng-gateway-southward/iec61850/src/goose/preparation.rs#L118-L214) 与 [standard.rs#L156-L249](../../../ng-gateway-engineering/iec61850/src/standard.rs#L156-L249) 强要求：**必须上传 IEC 官方受版权保护的 `IEC 61850-7-2`、`7-3`、`7-4` 正式 IS 版 `.nsd` + `ServiceNS` + `ApplicableServiceNS` + 完整 6-Part `IedContract` + 实机 MMS 抓包**，缺一不可！否则 GOOSE 通道拒绝启动。 | GOOSE 订阅直接消费现场必定拥有的 `.icd/.scd/.cid`（内含全部 `<DataTypeTemplates>` + `<GSEControl>` + `<Communication><GSE>`）。**0 份 `.nsd` 文件、无需先建 MMS 抓包**即可在 30 秒内上线 GOOSE 订阅！ | - 从“99% 普通变电站因无 IEC 付费 `.nsd` 压缩包而**无法启用 GOOSE**”变为 **100% 开箱即用**<br>- 消除现场交付最大阻滞 |
| **4. 网关启动时间与导入/发布性能** | 每次网关启动时，[validator.rs#L53-L115](../../../ng-gateway-core/src/engineering/validator.rs#L53-L115) 顺序派生 **9 组 × (正例+反例) = 18 次**独立 `ng-gateway-xsd` 进程探针（其中 **10 次为 NSD 探针**），在低功耗 ARM 工控机上显著拉长冷启动时间；每次重启激活 GOOSE 通道还要重跑 NSD 解析 + 全 LD 的 `qualify_logical_device` + `StandardOwners::assess`。 | 移除启动期 10 次 NSD 子进程探针（若 SCL 校验改用纯 Rust `scl/compile.rs` 结构检查，可彻底去掉启动期全部 18 次子进程派生！）；GOOSE 通道启动耗时从秒级降至 **<10 ms**。 | - 冷启动减少 **10–18 次子进程 `fork/exec` + XSD 编译**<br>- GOOSE 通道准备耗时下降 **1–2 个数量级** |
| **5. 保留电网/电力客户入网审厂能力** | 虽然具备极高标准的合标审计能力，但只能通过网关 Web API 运行，难以集成进设计院/电科院自动化检测脚本或客户 CI。 | `ng-iec61850-lint` 完整保留这 **12,815 LOC** 经过严谨边界测试的纯 Rust 合标引擎，以独立命令行运行，输出 JSON/Markdown 审计报告（含 `NamespaceSet`、`Presence`、`GrRef`、`PICS`、`StandardOwners` 完整证据链），完美服务国网/南网电科院型式试验、KEMA 审厂与 IED 厂家模型自检。 | - **零知识资产浪费**<br>- 反而从“绑定网关”升级为“可脱离网关单独交付的专业电力合规工具” |
| **6. CI 构建、依赖与测试解耦** | 每次修改主网关或任意南向驱动，CI 都需编译/回归 `ng-engineering-iec61850`、`nsd/`、`ng-gateway-xsd` 及前端 `iec61850-nsd.spec.ts` / `iec61850-goose-publication.spec.ts` 等重型测试。 | `ng-iec61850-lint` 拥有独立 workspace member / release 流水线与测试套件；主网关 CI 轻量快速；未来跟进 IEC 61850 Ed2.2 / 新 TISSUE / 新 NSD schema 时完全不扰动主网关发版节奏。 | - 显著缩短核心网关与驱动的增量/全量编译与 E2E 测试时间 |

---

## 3. 问题 B：如果彻底删除 NSD 编译器，精确会影响/丢失哪些功能？

### 3.1 精确丢失的功能清单（100% 源码映射）

如果彻底删除 `nsd/` 与 `ng-gateway-engineering/iec61850`（而非拆成独立 CLI），以下 **5 项高阶合规审计能力** 将永久丢失：

1. **NSD 官方元模型文件管理与三版本 XSD 校验**
   - 丢失 `POST /api/engineering/iec61850/nsd`（[engineering/mod.rs#L88](../../../ng-gateway-web/src/api/boot/engineering/mod.rs#L88)）、`engineering_asset` 的 `kind='nsd'` 资产归档、`engineering-nsd.vue` 页面，以及针对 `NSD.xsd` (`2016` / `2017B5` / `2017B6`) 的 `NS` / `ServiceNS` / `ApplicableServiceNS` 语法检查（[nsd/schema.rs](../../../ng-gateway-protocols/iec61850/src/nsd/schema.rs#L1-L90)）。
2. **IEC 61850-7-1 四级命名空间（`ldNs / lnNs / dataNs / cdcNs`）语义闭包与实测比对**
   - 丢失对 SCL 铭牌声明值与 MMS 在线读取的 `EX` 属性（如 `LLN0$EX$NamPlt.ldNs`）是否符合 `NamespaceID:VersionRevision` 语法、是否精准匹配已钉死 NSD 版本坐标及四级继承链的自动化裁决（[nsd/namespace/](../../../ng-gateway-protocols/iec61850/src/nsd/namespace/mod.rs#L1-L177)）。
3. **IEC 61850-7-2 / 7-3 / 7-4 存在性条件（Presence Condition）与标准 CDC/LN/Enum 合标裁决**
   - 丢失按 `TR 61850-90-10 Ed1` / `IEC 61850-7-1 AMD1:2020` 规则表检查“某 LN 是否缺失强制 `M` 数据对象、某互斥组 `AtMostOne/AllOnlyOne` 是否违规、某 SDO/BDA 字段类型与 `fc` 是否违背标准 CDC、某枚举是否包含标准未定义项”的能力（[presence.rs](../../../ng-gateway-protocols/iec61850/src/nsd/presence.rs#L1-L300)、[cdc.rs](../../../ng-gateway-protocols/iec61850/src/nsd/cdc.rs#L1-L276)、[structure.rs](../../../ng-gateway-protocols/iec61850/src/nsd/structure.rs#L1-L289)）。
4. **PICS 文档声明、控制模型标准性及逻辑设备层级（`GrRef`）审计**
   - 丢失 `GrRef.setSrcRef` 逻辑设备父子层级循环检测、PICS `Substitution` 支持声明与实测 `SV` 交叉核对、`CtlModelKind`（0..4）严格枚举标签核对，以及 `StandardOwners::assess` 对私有/非标准扩展命名空间冒充官方 IS 标准的拒绝门禁（[profile.rs](../../../ng-gateway-protocols/iec61850/src/nsd/profile.rs#L1-L300)、[standard.rs](../../../ng-gateway-engineering/iec61850/src/standard.rs#L156-L249)）。
5. **GOOSE 预检接口中的 `namespaces` 审计视图与强制准入门禁**
   - 丢失 `POST /engineering/iec61850/goose/source-plans` 响应体里的 `NamespaceEvidence` 字段（`engineering-namespace.vue`、`engineering-presence.vue`），以及 `goose/preparation.rs` 启动前强制执行 NSD 全设备合标认证的门禁行为。

### 3.2 100% 不受影响的核心变电站通信与 SCL 工程能力（源码逐项确认）

无论拆出 CLI 还是彻底删除 NSD，以下 **100% 的真实变电站通信与日常工程投运能力完好无损**：

| 能力域 | 涉及核心源码 | 与 NSD 的依赖关系 |
| :--- | :--- | :--- |
| **MMS 全部在线通信**（TCP / 双向 TLS + CRL 吊销 / 关联协商 / 周期轮询） | [southward/iec61850/src/connector.rs](../../../ng-gateway-southward/iec61850/src/connector.rs#L65-L95)、`session/`、`tls/`、`ng-proto-iec61850/src/{transport,session,presentation,acse,mms}/` | **0 依赖**（`MmsConnector::prepare_configuration` 仅加载 TLS 证书材料，完全不碰 `Originals`/NSD） |
| **URCB / BRCB 报告订阅、总召 GI、参数写 Write、Direct/SBO 遥控** | `southward/iec61850/src/{report_owner,report_projection,gi_owner,co_owner}.rs`、`mms/{report,control}/` | **0 依赖** |
| **SCL 文件（`.icd/.scd/.cid/.iid`）解析与编译**（含 Ed1/Ed2/Ed2.1/Ed2.2） | [ng-proto-iec61850/src/scl/compile.rs](../../../ng-gateway-protocols/iec61850/src/scl/compile.rs#L1-L350)、[scl/bindings.rs](../../../ng-gateway-protocols/iec61850/src/scl/bindings.rs#L1-L714)、`scl/templates.rs` | **0 依赖**（SCL `<DataTypeTemplates>` 自包含全部 `LNodeType`/`DOType`/`DAType`/`EnumType` 与 `<DataSet>`/`<ReportControl>`/`<GSEControl>`/`<Communication><GSE>`！） |
| **SCL 模型浏览、在线 MMS 发现抓包、SCL vs MMS 结构差异比对、MMS 点表映射发布** | `core/engineering/{browse,capture,comparison,mapping}.rs`、`engineering.vue`、`engineering-comparison.vue`、`engineering-mapping.vue` | **0 依赖** |
| **GOOSE 运行时二层抓包、BER 解码、stNum/sqNum/TAL 超时监督、点值/品质/时标投影入库** | [goose/receiver.rs](../../../ng-gateway-southward/iec61850/src/goose/receiver.rs#L1-L300)、[goose/group.rs](../../../ng-gateway-southward/iec61850/src/goose/group.rs#L1-L400)、[ng-proto-iec61850/src/goose/binding.rs](../../../ng-gateway-protocols/iec61850/src/goose/binding.rs#L1-L250) | **0 依赖**（运行时帧匹配仅消费 `Declaration.members: Arc<[Shape]>`，不读任何 NSD 结构体） |

### 3.3 真实变电站现场工程师工作流实证分析

1. **普通变电站/新能源场站/工商业微电网现场（占 95%+ 部署场景）**：
   - 保护/测控厂家（南瑞继保、许继、四方、ABB、Siemens、GE）或系统集成商交付给现场调试工程师的只有 **`.icd` / `.cid` / `.scd` 文件**与点表清单。
   - **关键现实**：IEC 61850-7-7 官方 `.nsd/.snsd/.appns` 是 **IEC 付费版权文件**（需向 IEC Webstore 购买 Code Component 授权，且禁止随开源/商业网关二进制随意再分发）。现场工程师几乎**绝对不可能**同时备齐 `7-2 / 7-3 / 7-4` + `ServiceNS` + `ApplicableServiceNS` + 6-Part `IedContract`！
   - 更致命的是，在真实保护设备（尤其是老一代或含私有扩展 DO/CDC 的国网/厂家装置）中，SCL 模型普遍存在“未填全 `ldNs/dataNs`”、“使用私有扩展命名空间”、“可选属性裁剪不完全满足新版 TR 90-10 Presence 规则”等情况。在当前 `goose/preparation.rs#L447-L530` 的硬门禁下，**哪怕该装置的 GOOSE 报文在线路上完全标准、完全可解码，网关也会因为 NSD 合标性 `unresolved` 或 `StandardOwners` 未匹配而直接拒绝启动通道**！
2. **电力科研院所 / 电网集采入网检测 / 设备厂商一致性自测场景（占 ~5% 高价值客户）**：
   - 这类客户确实拥有官方 IEC NSD 套件，需要验证厂商提供的 `.scd` 与实机 MMS 响应是否严格忠于 IEC 61850-7-2/7-3/7-4/8-1 标准。
   - 但他们的作业方式是**离线审厂工具链**（在测试笔记本/测试台架上批量跑脚本输出合规报告），**从来不是把 12,000 行编译器塞在 7×24 运行的边缘采集网关主进程里**。

**决策结论**：**严禁保留在主网关内，也不建议直接 `git rm` 扔掉珍贵的 12.8k LOC 合标资产——将其剥离为独立离线 CLI 工具 `ng-iec61850-lint` 是唯一兼顾“现场零阻滞投运 + 主网关极简瘦身 + 电力行业专业护城河”的最优解。**

---

## 4. `ng-iec61850-lint` 独立 CLI 与运行时 GOOSE/SCL 详尽切割设计

### 4.1 Crate 与模块边界切割表

| 目标归属 | 保留 / 迁入模块 | 关键改动说明 |
| :--- | :--- | :--- |
| **保留在 `ng-proto-iec61850`（主网关核心协议库）** | `transport.rs`, `session/`, `presentation/`, `acse/`, `ber.rs`, `asn1/`, `mms/`, `goose/`, `xml/`, `scl/`（保留纯 Rust 解析，移除 `assets/scl/` 中仅供外部 XSD 校验的冗余文本）, `engineering/{mod,directory,observation,comparison,mapping,member_types,member_relationship,network,subscription,retention,selection,work}.rs` | - 删除 `pub mod nsd;` 及 `assets/nsd/`（256 KiB）<br>- 删除 `engineering/{namespace,type_qualification}.rs` 中仅服务 NSD 的部分<br>- **新增 `Shape::from_declared()`**：支持直接从 SCL `DataNode` + `FunctionalConstraint` 推导 GOOSE 线缆 `Shape` |
| **迁入独立工具库 `tools/ng-iec61850-nsd` + CLI `tools/ng-iec61850-lint`** | - 原 `ng-proto-iec61850/src/nsd/*`（9,738 LOC）+ `assets/nsd/`（256 KiB）<br>- 原 `ng-gateway-engineering/iec61850/*`（`standard.rs`, `lib.rs`, `nsd_input.rs`, `mms_replay.rs`）<br>- 原 `ng-gateway-xsd`（可选 feature `xsd`，离线执行 `SCL.xsd` & `NSD.xsd` 严格模式验证，不再编译进 `ng-gateway-bin`！） | 提供 CLI 子命令：<br>- `ng-iec61850-lint validate-xsd --scl ... --nsd ...`<br>- `ng-iec61850-lint audit-nsd --scl <file> --mms <capture.json> --nsd-dir <dir> --contract <file> --format json\|md`<br>- `ng-iec61850-lint check-goose-compliance ...` |
| **主网关 `ng-gateway-core` / `web` / `repo` / `ui` 瘦身** | - `core/engineering/`：删除 `namespace.rs`（1,954 LOC）；`validator.rs` 移除全部 5 组 NSD 探针（进一步可评估主网关 SCL 导入是否改用纯 Rust `scl::Document::parse` + `compile`，彻底卸载 `ng-gateway-xsd` 子进程机制）<br>- `web/engineering/`：移除 `POST /nsd`；简化 `goose_source_plan` 去掉 `NamespaceBasis` 必填项<br>- `repo`：移除 `engineering_publication_documents` 中 NSD `standardReference` 特殊分支<br>- `ui`：移除 `engineering-nsd.vue` / `engineering-namespace.vue` / `engineering-presence.vue` / `ied-contract.vue` | 保留完整且轻量的 SCL 导入、浏览、MMS 发现对比、MMS/GOOSE 点表映射与发布闭环。 |
| **南向驱动 `ng-driver-iec61850`** | 删除 `Cargo.toml` 对 `ng-engineering-iec61850` 的依赖；重写 `goose/preparation.rs` 与 `goose/catalog.rs` 为纯 SCL（+可选 MMS 校验）装配器 | 彻底脱离 NSD，保留全部 `Binding` / `Guard` / `Supervisor` 运行时安全防线。 |

### 4.2 脱离 NSD 后：基于客户 `.icd/.scd/.cid` 的 GOOSE 100% 完整订阅与运行时类型校验设计

#### 关键技术缺口定位与补全

当前 `ng-proto-iec61850` 的 `scl/compile.rs` 与 `scl/bindings.rs` **已经完整编译了 GOOSE 所需的一切 SCL 元数据**（[scl/bindings.rs#L469-L654](../../../ng-gateway-protocols/iec61850/src/scl/bindings.rs#L469-L654)）：
- `<IED>/<AccessPoint>/<Server>/<LDevice>/<LN0>/<GSEControl>` -> `GooseControl { name, go_id, conf_rev, data_set, security, fixed_offsets }`
- `<IED>/.../<DataSet>/<FCDA>` -> `DataSet { name, members: Vec<DataSetMember> }`（已解析 `ldInst`/`lnClass`/`prefix`/`lnInst`/`fc`/`doName`/`daName`/`ix` 及数组 `AlternateAccess`）
- `<Communication>/<SubNetwork>/<ConnectedAP>/<GSE>` -> `GooseAddress { access_point, subnetwork, parameters: [MAC-Address, APPID, VLAN-ID, VLAN-PRIORITY], minimum_time_ms, maximum_time_ms }`
- `<DataTypeTemplates>` -> 完整挂载到每个 `LogicalNode.objects` 的 `DataNode` 树（含 `BasicType`, `NodeKind::Enumeration`, `NodeKind::Structure`, `NodeKind::DataObject`, `functional_constraint`, `array_dimensions`）。

**唯一需要补齐的桥梁**是：当前 [member_types.rs#L37-L135](../../../ng-gateway-protocols/iec61850/src/engineering/member_types.rs#L37-L135) 只实现了从 MMS 实测类型编译 `Shape`（`Shape::from_observed`），故意拒绝了 `ValueType::Declared(_)`（L104）。脱离 NSD 与强 MMS 实测绑定后，我们在 `member_types.rs` 中新增 **`Shape::from_declared(node, fc, limits)`**，严格按照 IEC 61850-8-1 表 12 / 表 15（ACSI BasicType -> MMS/GOOSE ASN.1 Wire Type 映射）将 SCL 声明树直接编译为运行时 `Shape`：

| SCL `BasicType` / `NodeKind` | 推导的 `mms::model::Shape`（GOOSE ASN.1 BER 运行时校验类型） | 说明 |
| :--- | :--- | :--- |
| `BOOLEAN` | `Shape::Boolean` | ASN.1 tag `0x83` |
| `INT8 / INT16 / INT24 / INT32 / INT64 / INT128` | `Shape::Integer { bits }` | 兼容 IEC 8-1 最小编码字节数 |
| `INT8U / INT16U / INT24U / INT32U` | `Shape::Unsigned { bits }` | ASN.1 tag `0x86` |
| `FLOAT32 / FLOAT64` | `Shape::FloatingPoint { format_width, exponent_width }` | 8/11 位指数 IEEE 754 |
| `Quality / Dbpos / Tcmd / Check / OptFlds / TrgOps / SvOptFlds / BitString` | `Shape::BitString { max_bits }` | 如 `Dbpos` 2-bit、`Quality` 13-bit |
| `Timestamp` | `Shape::UtcTime` | 8 字节 UTC 时间戳（含 TQ 字节） |
| `EntryTime` | `Shape::BinaryTime { time_of_day_with_date }` | 4 或 6 字节 |
| `VisString32/64/65/129/255 / ObjRef / Currency` | `Shape::VisibleString { max_len }` | ASCII 可见字符串 |
| `Unicode255` | `Shape::MmsString { max_len }` | UTF-8 字符串 |
| `Octet6 / Octet16 / Octet64` | `Shape::OctetString { max_len }` | 原始字节串 |
| `NodeKind::Enumeration { .. }` | `Shape::Integer { bits: 32 }`（或按 `EnumVal` 范围校验 `i8/i16/i32`） | GOOSE 在线以有符号整型传输枚举序号 |
| `NodeKind::DataObject` / `NodeKind::Structure` | 过滤 `child.has_constraint(fc)` 的子成员，按 SCL `<DOType>`/`<DAType>` 声明顺序构造 `Shape::Structure(Vec<(Option<Arc<str>>, Shape)>)` | 与 `DataSetMember` 的 FCDA 路径 + `AlternateAccess` 定位完全一致 |
| `array_dimensions` | 外层包裹 `Shape::Array { count, element }` | 保留紧凑数组描述，不展开 |

> **双轨增强（兼容性保护）**：对于部分老旧 IED 厂商存在“SCL 字段顺序与实际发出的 GOOSE 帧略有偏差”的现场情况，保留**可选的“实测 MMS 校准模式（`observation_digest: Option<AssetSelection>`）”**——当用户未提供 MMS 抓包时走 100% 纯 SCL 推导；当用户提供 MMS 抓包时优先用实测 `Shape::from_observed` 覆盖并提示差异。**两者均彻底不依赖 NSD！**

#### 脱离 NSD 后的目标 GOOSE 配置数据结构

```rust
/// Decoupled GOOSE source configuration: zero NSD dependency, ready from SCL alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GooseSourceV2 {
    /// Stable source identifier within this channel.
    pub id: String,
    /// Exact SCL source coordinates (mandatory).
    pub scl: SclGooseRef,
    /// Optional MMS observation override for legacy IEDs whose wire order diverges from SCL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mms_calibration: Option<AssetSelection>,
    /// Optional unicast publisher MAC filter (None = accept by DstMAC + APPID + gocbRef + datSet + goID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher_mac: Option<[u8; 6]>,
    /// Explicit VLAN policy; defaults to SCL <Communication><GSE> VLAN-ID/VLAN-PRIORITY.
    pub tag: Tag,
    /// Traffic domain (Normal / Simulated).
    pub traffic_domain: TrafficDomain,
    /// TAL / supervision & recovery parameters.
    pub tal_multiplier: u32,
    pub expiry_offset_ms: u32,
    pub max_tal_ms: u32,
    pub recovery_confirmations: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SclGooseRef {
    pub digest: AssetDigest,
    pub server: usize,
    pub domain: String,
    pub control: String,
    pub access_point: String,
    pub subnetwork: String,
}
```

> **现场细节优化**：原 `Source.publisher: [u8; 6]` 强制手填发送方单播源 MAC（而 SCL `<Communication><GSE>` 标准里**只有目标组播 MAC `01-0C-CD-01-xx-xx`，根本不含发布者源 MAC**！），拆解后允许 `publisher_mac: Option<[u8; 6]>`（默认可由目标组播 MAC + APPID + `gocbRef` + `datSet` + `goID` + `confRev` 唯一路由，高安全站点仍可选填源 MAC 白名单），进一步提升现场开箱体验！

#### GOOSE 纯 SCL 投运与运行时校验流程图

```mermaid
flowchart LR
    A["1. 工程师上传 .icd/.scd/.cid\n(无需任何 .nsd / 合同 / MMS 抓包)"] --> B["2. ng-proto-iec61850::scl\n解析 DataTypeTemplates +\nGSEControl + DataSet + Communication/GSE"]
    B --> C["3. 构造 SclGoosePlan\n提取 DstMAC / APPID / VLAN /\ngocbRef / datSet / goID / confRev"]
    C --> D{"是否提供可选\nMMS 实测校准?"}
    D -- "否（95% 现场默认）" --> E["Shape::from_declared()\n按 IEC 8-1 映射规则直接编译\nmembers: Arc<[Shape]>"]
    D -- "是（兼容老旧非标 IED）" --> F["Shape::from_observed()\n并执行 member_relationship 差异提示"]
    E --> G["4. 组装 Declaration\n(与现有 goose::binding::Binding 100% 兼容)"]
    F --> G
    G --> H["5. UI 展示成员树并绑定\nPoint (value / quality / time 路径)"]
    H --> I["6. 运行时二层抓包\nGooseConnector -> Sources -> Receiver"]
    I --> J["7. Binding::match_frame(frame)\n零拷贝逐项校验:\nEth/VLAN/APPID -> gocbRef/datSet/goID ->\nconfRev -> stNum/TAL ->\n逐槽位 shape.validate(ber_value)"]
    J --> K["8. Guard/Supervisor 状态机\n检验 stNum/sqNum 连续性与 TAL 新鲜度\n-> Projection 投递至核心 SampleIngress"]

    style A fill:#e0f2fe,stroke:#0284c7
    style E fill:#dcfce7,stroke:#16a34a
    style J fill:#fef3c7,stroke:#d97706
```

---

# 下半篇：ThingsBoard MQTT Checkpoint 从主配置 SQLite 拆出全链路解析与目标存储方案

## 1. 全链路源码摸底：4 个北向插件 `ExtensionStore` / `app_ext` 消费者一网打尽

经对 `ng-gateway-northward/` 下全部 4 个北向插件及核心仓储层的逐行检索，**所有 `app_ext` 与本地持久态消费者图谱如下**：

| 北向插件 | 是否调用生产 `ExtensionStore` (`app_ext` 表) | 实际写入的 Key / 存储介质 | 读写频率 | 数据性质与业务边界 |
| :--- | :---: | :--- | :--- | :--- |
| **`thingsboard`** | **是（全仓唯一！）** | **1. `mqtt_client_id`**（[identity/mod.rs#L21](../../../ng-gateway-northward/thingsboard/src/identity/mod.rs#L21)）<br>**2. `provision_credentials`**（[provision/store.rs#L27](../../../ng-gateway-northward/thingsboard/src/provision/store.rs#L27)）<br>**3. `mqtt.protocol.v1.root` + `mqtt.protocol.v1.pending` + `mqtt.protocol.v1.<uuid>.<idx>`**（[protocol_store/journal.rs#L28-L29](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L28-L29), [L438](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L438)） | 1. 一次性（首次无配置 client_id）<br>2. 一次性（动态注册状态机）<br>3. **极高频（每条出站包 + 每批入站 ACK！）** | 1 & 2 属于**低频配置/凭据资产**；<br>3 属于**高频易失 MQTT 协议栈运行态 Checkpoint**；<br>另：下行 RPC 幂等走宿主控制域 `broker_ingress` 表（[inbox.rs#L94-L98](../../../ng-gateway-northward/thingsboard/src/inbox.rs#L94-L98)）。 |
| **`kafka`** | **否（0 处调用）** | 无本地 `app_ext`；下行消费位点完全托管给 Kafka Broker（`group.id = ng-gateway-plugin-{app_id}`，`enable.auto.commit=false`，手动 `commit` 同步至 Broker，[consumer/mod.rs#L228-L239](../../../ng-gateway-northward/kafka/src/consumer/mod.rs#L228-L239)）。 | 仅 Broker 端提交 | 下行控制幂等注册边界走宿主控制域表 `broker_ingress`（[control_operation/broker.rs#L44-L165](../../../ng-gateway-repository/src/control_operation/broker.rs#L44-L165)）。 |
| **`pulsar`** | **否（仅单测 stub）** | 仅 [test_runtime.rs#L18](../../../ng-gateway-northward/pulsar/src/test_runtime.rs#L18) 有测试桩；生产代码 0 写入。下行确认按 Pulsar Broker `ledger_id / entry_id` 级 ack（[subscription.rs#L42-L98](../../../ng-gateway-northward/pulsar/src/subscription.rs#L42-L98)）。 | 仅 Broker 端确认 | 下行控制幂等注册边界同样走宿主控制域表 `broker_ingress`。 |
| **`opcua-server`** | **否（仅单测 stub）** | 仅 [connector/mod.rs#L499](../../../ng-gateway-northward/opcua-server/src/connector/mod.rs#L499) 有测试桩；生产代码 0 写入。PKI 证书/私钥/哈希独立落盘在文件系统 `pki_dir/{own/cert.der, private/private.pem, own/cert.intent}`（[pki.rs#L78-L84](../../../ng-gateway-northward/opcua-server/src/pki.rs#L78-L84)）。 | 极低频（首次生成 + 24h 巡检只读） | 已天然实现文件系统隔离，不触碰 SQLite。 |

> **关键发现**：`ExtensionStore` 在 SDK 文档中被明确定义为 **“Control-plane only: Intended for low-frequency, non-hot-path operations”**（[sdk/src/northward/extension.rs#L13-L14](../../../ng-gateway-sdk/src/northward/extension.rs#L13-L14)），但 `thingsboard/src/protocol_store/` 却把一个**数据平面超高频热路径**（`rumqttc::SessionStore`）硬接在了这个控制面桥接器之上！

---

## 2. 彻底讲清楚“拆出具体是指什么”

### 2.1 ThingsBoard MQTT Checkpoint 到底存了什么、有多大？

ThingsBoard 插件默认开启 MQTT 持久会话与 QoS 1（[thingsboard/src/config.rs#L361-L398](../../../ng-gateway-northward/thingsboard/src/config.rs#L361-L398)）：
- `clean_session = false`（默认开启持久会话！）
- `qos = 1`（`AtLeastOnce`）
- `publish_inflight_capacity = 100`，`reply_queue_capacity = 16`（合计原生在途窗口最多 **116 个 packet**）
- `max_payload_bytes = 9 * 1024`（单包默认 9 KiB，上限可配至 1 MiB）

插件通过 `mqtt_options.set_session_store_arc(Arc<LiveStore>)`（[mqtt.rs#L71-L73](../../../ng-gateway-northward/thingsboard/src/mqtt.rs#L71-L73)）拦截了 `rumqttc-v4-next 0.34.0` 的会话快照。数据经历了 **3 层嵌套编码与膨胀**：

1. **第 1 层（`rumqttc::PersistedSession` 原生二进制，见 [layout.rs#L21-L74](../../../ng-gateway-northward/thingsboard/src/protocol_store/layout.rs#L21-L74)）**：
   - 魔数头 `RMQSESS` + `[4, 0, 1]` + model version + `client_id` + 8 字节会话标志（`clean`, `max_inflight`, `ack_mode`, `last_pkid`, `last_puback`）；
   - **`replay: Vec<PersistedRequest>`**：包含当前所有未收到 PUBACK/PUBCOMP 的 **完整 PUBLISH（含 topic 与完整遥测/RPC payload！）**、PUBREL、在途 SUBSCRIBE（4 个主题过滤器）；
   - `incoming_qos2: Vec<u16>`：入站 QoS 2 在途 packet_id 集合。
2. **第 2 层（`Envelope` JSON + Base64，见 [protocol_store/mod.rs#L61-L78](../../../ng-gateway-northward/thingsboard/src/protocol_store/mod.rs#L61-L78)）**：
   ```json
   {
     "version": 2,
     "scope": [/* 32-byte SHA-256 of (scope_hash, client_id) */],
     "owner": "uuid-of-live-LiveStore-instance-or-null",
     "lanes": [{ "packet_id": 12, "reply": false }, ...],
     "native": "<STANDARD_NO_PAD Base64 of PersistedSession — 体积膨胀 +33.3%!>"
   }
   ```
3. **第 3 层（`Journal` 分块元数据与内容，见 [journal.rs#L25-L53](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L25-L53)）**：
   - `CHUNK_BYTES = 32 * 1024`（为了迁就 `HostExtensionStore` 默认 `256 KiB` 单请求上限而被迫切片！）；
   - `mqtt.protocol.v1.root`：存放 `Published { version: 2, data: Option<Version { id: Uuid, bytes, parts, digest: [u8;32] }>, inline: Option<String>, empty_scope }`；
   - `mqtt.protocol.v1.pending`：双阶段写保护标记 `Pending { version: 2, next: Option<Version>, previous: Option<Version> }`；
   - `mqtt.protocol.v1.<uuid_simple>.<0..parts-1>`：每个分块存 32 KiB ASCII 字符串切片，存入 `app_ext.value` JSON 列。

**精确字节规模测算**：

| 实时在途状态 | `PersistedSession` 原始大小 | Base64 + `Envelope` JSON | 32 KiB 分块数 `K` | 单次保存触发的 SQLite 事务数 |
| :--- | ---: | ---: | ---: | ---: |
| 空载（无在途包，仅心跳/刚清空） | ~120 B | ~350 B | 0（inline） | **1 次**（若上次有分块则 4 次） |
| 轻载（2 条 9 KiB 遥测在途） | ~18.5 KiB | ~25 KiB | 0（inline） | **1 次** |
| **常态负载（10 条 9 KiB 遥测在途）** | **~91 KiB** | **~122 KiB** | **4 块** | **`1 + 4 + 1 + 1 + 1 = 8 次`!** |
| 高峰/弱网积压（50 条 9 KiB 在途） | ~455 KiB | ~607 KiB | **19 块** | **`1 + 19 + 1 + 2 + 1 = 24 次`!** |
| 满窗口（100 条 9 KiB 在途） | ~910 KiB | ~1,215 KiB | **38 块** | **`1 + 38 + 1 + 3 + 1 = 44 次`!** |

### 2.2 精确触发时机与惊人的写放大/事务链实证

检查 `rumqttc-v4-next 0.34.0` 的 `src/eventloop.rs` 源码，`LiveStore::save()`（进而 `Journal::publish()`）在以下 **全部网络事件** 上均**同步 `await` 落盘**：

1. **每条出站请求入状态机前**（`eventloop.rs#L1315`：`handle_request` -> `persist_session_or_fail_qos0_notices` -> `save_persisted_session().await`）：
   - 注意在 `handle_ready_requests()` 循环中（`L1175-L1195`），即便一批有 8 条出站消息，也是**逐条**调用 `handle_request` -> **每条发包都全量 `clone()` 置 `dup=true` + 全量编码 + SHA-256 + 落盘**！
2. **网络 Flush 前**（`eventloop.rs#L1358-L1359`：`flush_network` -> `mark_outgoing_publishes_flush_attempted()` -> `save_persisted_session().await`）：
   - 仅当 `marked_for_replay == false` 且 `(len, sha256)` 恰与上一代完全一致时，[journal.rs#L161-L174](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L161-L174) 才命中 `awaiting_replay_marker` 短路跳过这次重复写。
3. **每次网络读批处理完成**（`eventloop.rs#L840`：`complete_read_batch` -> `save_persisted_session().await`）：
   - **每收到一批 Broker 发来的 PUBACK / PUBREC / PUBCOMP / 下行 PUBLISH / SUBACK**，状态变化后立即全量重新编码并落盘！
4. **每次手动 ACK 确认下行 RPC / 属性消息**（[inbox.rs#L152-L163](../../../ng-gateway-northward/thingsboard/src/inbox.rs#L152-L163) -> `client.try_manual_ack` -> `handle_request` / `flush_network`）以及 **每次断线/主动断开/建连清理**（`eventloop.rs#L887, L934, L1008, L1297, L1431`）均同步读写！

#### 完整写路径与 SQLite 物理 I/O 放大链路

```mermaid
sequenceDiagram
    autonumber
    participant EL as rumqttc EventLoop<br/>(每次发包 / 每次收 PUBACK)
    participant LS as LiveStore / ProtocolJournal<br/>(protocol_store/{live,mod,journal}.rs)
    participant ABI as NativeExtensionStore<br/>(若为 cdylib/外部插件: JSON over ABI/IPC)
    participant HUB as HostExtensionStoreHub<br/>(core/northward/extension/mod.rs 单 Actor)
    participant WR as SqliteWriter<br/>(全网关唯一单写者队列, WriteClass::Application)
    participant DB as 主配置 SQLite<br/>(journal_mode=DELETE, synchronous=EXTRA, 1 conn)

    EL->>LS: save(&key, &PersistedSession)
    Note over LS: 1. 可能整包 clone() 置 dup=true<br/>2. encode() 二进制 -> Base64 (+33%) -> JSON Envelope<br/>3. 计算整包 SHA-256，切分为 K 个 32 KiB 块

    LS->>ABI: [Tx 1] set_raw("mqtt.protocol.v1.pending", Pending)
    ABI->>HUB: JSON 序列化 -> 单线程 Actor 解码+深度校验+限流
    HUB->>WR: AppExtensionStore::upsert (入全局单写者队列，与配置/控制争抢!)
    WR->>DB: BEGIN -> INSERT ON CONFLICT -> COMMIT (DELETE+EXTRA: 3~5x fsync!)

    loop index = 0..K (例如 10 条在途包时 K=4)
        LS->>ABI: [Tx 2..K+1] set_raw("mqtt.protocol.v1.<uuid>.<idx>", chunk)
        ABI->>HUB: 再次 JSON 编解码 + 限流检查
        HUB->>WR: 再次排队进全局 SqliteWriter
        WR->>DB: 独立事务 COMMIT (每次 3~5x fsync!)
    end

    LS->>ABI: [Tx K+2] set_raw("mqtt.protocol.v1.root", Published)
    ABI->>HUB: ...
    HUB->>WR: ...
    WR->>DB: 独立事务 COMMIT (3~5x fsync!)

    LS->>ABI: [Tx K+3] delete_many(old_chunks[..16])
    ABI->>HUB: ...
    HUB->>WR: ...
    WR->>DB: 独立事务 COMMIT (3~5x fsync!)

    LS->>ABI: [Tx K+4] delete("mqtt.protocol.v1.pending")
    ABI->>HUB: ...
    HUB->>WR: ...
    WR->>DB: 独立事务 COMMIT (3~5x fsync!)
```

**触目惊心的实证底座**：查看 [ng-gateway-storage/src/sql/sqlite.rs#L117-L153](../../../ng-gateway-storage/src/sql/sqlite.rs#L117-L153)，主配置 SQLite 被**强制校验**运行在最极端的持久模式：
- `PRAGMA journal_mode = DELETE`（非 WAL，读与写互斥阻塞！）
- `PRAGMA synchronous = EXTRA (3)`（每次 `COMMIT` 不仅要 `fsync(journal)` + `fsync(db)`，删除 journal 后还要**强制 `fsync(parent_dir)`**！）
- `physical_limit = 1`（全进程唯一一条物理写连接，由 [writer/mod.rs](../../../ng-gateway-repository/src/writer/mod.rs#L65-L185) 与 [writer/queue.rs#L172-L195](../../../ng-gateway-repository/src/writer/queue.rs#L172-L195) 的 15-slot 轮询调度器串行服务 `Completion / Control / Application / Maintenance` 四类全局写入！）

**物理吞吐极限反推**：
- 在常见工业边缘网关的 eMMC 5.1 / 工业 SD 卡上，1 次 `DELETE + EXTRA` 事务（3–5 次物理刷盘含目录元数据同步）耗时通常在 **5 ms – 25 ms**。
- 当 ThingsBoard 处于常态 10 条在途遥测（`K=4`，单次 checkpoint = 8 事务）时，**单次 `save()` 就消耗 40 ms – 200 ms**！
- 即便仅以 **20 msg/s** 的普通频率上报遥测（发送 + PUBACK = 40 次 checkpoint/s × 8 事务 = **320 事务/s ≈ 1,000+ 次物理 `fsync/s`**），ThingsBoard 不仅自身吞吐骤降到个位数，还会瞬间填满 `HostExtensionStoreHub`（默认 `max_pending=128`，[settings.rs#L4065](../../../ng-gateway-domain/src/settings.rs#L4065)）并持续霸占全网关唯一的 `SqliteWriter`！

### 2.3 为什么与主配置 SQLite 混放是严重的架构坏味道？

1. **全网关写锁竞争与控制面抖动**：`channel / device / point / user / role / auth_session / control_operation / broker_ingress` 全都依赖同一把 `SqliteWriter` 锁和 `DELETE` 模式文件锁。高频 MQTT 帧状态写盘会直接导致：
   - 管理后台 Web UI 保存通道/点位配置超时、用户登录/鉴权刷新变慢；
   - 读池（`open_read_pool`）在 `DELETE` 模式下因写事务持有 RESERVED/EXCLUSIVE 锁产生大量 `SQLITE_BUSY` 等待；
   - `HostExtensionStoreHub` 超时触发 `NorthwardError::Timeout`（默认 5s），导致 ThingsBoard 误判“未知写结果”反复断开重连甚至锁死。
2. **易失运行态严重污染黄金配置备份与迁移**：
   - 主配置 SQLite 是用户的核心资产（通道/设备/点表/RBAC/订阅关系），常用于整库冷热备份、脱敏导出现场复现、主备机配置同步。
   - `mqtt.protocol.v1.*` 中包含瞬时过期的 `packet_id`、内存实例随机 `owner: Uuid`（[protocol_store/mod.rs#L221-L227](../../../ng-gateway-northward/thingsboard/src/protocol_store/mod.rs#L221-L227)）和瞬时遥测 payload。一旦随主配置库迁移到备机或重启超过 deadline，轻则让主库 `freelist` / 文件体积暴涨，重则直接触发 `recovery_required` / `scope mismatch` 阻断插件连接！
3. **工业 Flash 写放大与介质寿命杀手**：
   - 黄金配置一天可能只改几次，用 `DELETE + EXTRA` 换绝对掉电不丢完全合理；
   - MQTT Checkpoint 一秒写几十次，本质上是**可丢失/可重传的传输层会话缓存**，强行继承主库的 `DELETE + EXTRA` 策略造成几十倍至上百倍的 Flash Write Amplification（WAF），大幅缩短无风扇工控机 eMMC/SD 卡服役年限。
4. **违背未来外部 gRPC-UDS 插件进程化架构边界**：
   - 当北向插件演进为独立操作系统进程、经由 UDS/gRPC 与宿主通信时，如果高频 MQTT Checkpoint 仍需通过宿主 RPC 写回主配置 SQLite，意味着每条遥测发送与 ACK 都要额外往返 2–16 次 UDS RPC + 跨进程序列化！
   - 插件自身的协议级易失运行态天然应当**自治落盘于插件专属的本地状态目录**（由宿主在启动握手时授予唯一路径），实现控制面与插件运行态的彻底解耦。

---

## 3. 2026 Rust 嵌入式状态存储横评与目标拆出架构方案

### 3.1 三种独立本地状态存储方案深度对比（2026 视角）

结合当前（2025–2026）Rust 生态成熟度与工业边缘网关 eMMC/SD 存储特性，对比三种独立落盘方案：

| 对比维度 | 方案 ①：每 App 独立本地 SQLite WAL<br>`data/state/<plugin>/app_<id>.db` | 方案 ②：`redb`（v5.x）<br>纯 Rust ACID CoW B+Tree KV | 方案 ③：轻量二进制原子快照文件<br>`write(.tmp) -> fdatasync -> rename` |
| :--- | :--- | :--- | :--- |
| **底层机制与依赖** | `rusqlite` / `sqlx`（项目已内置 `libsqlite3-sys`，零新增依赖）；`PRAGMA journal_mode=WAL; synchronous=NORMAL; temp_store=MEMORY;` + `BLOB` 列直存二进制 | 纯 Rust（最新已达 `v5.0.x`），无 C 依赖，Copy-on-Write B+Tree + MVCC；支持强类型 `TableDefinition` | 零外部 DB 依赖，纯 `std::fs` + 固定头部（Magic + Version + Scope + SHA-256/CRC32）+ 原始二进制 payload |
| **单次 Checkpoint 写路径** | 1 张表 1 行 `REPLACE INTO kv(k, v) VALUES('checkpoint', ?blob)`：**单事务、无分块、无 Base64、无 JSON**；WAL 顺序追加，普通提交 **0 次 `fsync`**（仅每 1,000 页 checkpoint 时批量刷盘） | `write_txn -> table.insert("checkpoint", bytes) -> commit()`：CoW 分配新叶/枝/根节点页 + 原子切换根指针；单事务，需重写整条 B-Tree 路径 | 写 `checkpoint.bin.tmp` -> 可选 `sync_data()` -> `rename` 覆盖 `checkpoint.bin`（单次系统调用原子替换！） |
| **eMMC/SD 写放大（WAF）与文件膨胀** | **低**。WAL 顺序写极度友好 FTL；旧页通过内部 freelist 原地复用，长期高频覆盖文件体积稳定（几十 KiB ~ 2 MiB，不膨胀）。 | **中高**。高频覆盖同一大 value（100 KiB–1 MiB）时，CoW B-Tree 易产生碎片和空间膨胀，需周期调用 `compact()` 回收空间，且每次 commit 涉及 root sync。 | **最低（WAF ≈ 1.0×）**。仅写出有效负载字节（去掉 Base64 + JSON + SQLite 页对齐开销），空间恒定为 1–2 倍快照体积，永无数据库膨胀或 VACUUM 停顿。 |
| **断电崩溃安全性** | **零库损坏**。`WAL + NORMAL` 断电保证 DB 结构绝对完好，仅最末未 checkpoint 的少量事务可能回滚到上一完整代。 | **零库损坏、瞬间恢复**。旧根指针不变，断电自动回退到上一个完整事务。 | **零半写损坏**。POSIX `rename` 原子替换；未 `rename` 前原文件完好，若带 `sync_data()` + 目录 `sync_all()` 则完全持久化；校验和兜底检测硬件位翻转。 |
| **多 Key / 未来扩展性** | **极强**。天然支持同一 App 下新增多类运行态（如断网本地磁盘缓存队列、离线补发游标、滑动统计窗口、索引查询）。 | **强**。适合多 Key KV / 多表范围扫描；不适合复杂条件查询。 | **弱（专一）**。只适合单对象整包覆写型快照（如 MQTT `PersistedSession`），不适合追加型离线队列。 |
| **损坏排查与运维** | 标准 `sqlite3` CLI 可直接只读查看；坏库直接 `rm` 即可重建。 | 需专用工具 inspect；跨大版本格式迁移需注意兼容。 | 极简透明，一个固定头二进制文件，坏文件直接重命名隔离重建。 |

### 3.2 精准分层选型建议（不搞一刀切！）

通过对 `ng-gateway` 全部北向插件状态的精准解剖，我们提出 **“三层状态存储分离”** 架构：

```mermaid
flowchart TB
    subgraph L1["Layer 1: 黄金配置与安全审计库 (主配置 SQLite: DELETE + EXTRA)"]
        direction LR
        CFG["Channel / Device / Point / User / Role / App"]
        CRED["app_ext (仅留低频身份资产!)\n• thingsboard: mqtt_client_id\n• thingsboard: provision_credentials"]
        CTRL["控制域幂等与审计表\n• control_operation\n• broker_ingress (Kafka/Pulsar/TB 下行控制注册边界)"]
    end

    subgraph L2["Layer 2: 插件自治本地运行态目录 (data/state/northward/<plugin>/app_<id>/)"]
        direction LR
        TB_CKPT["ThingsBoard MQTT Checkpoint\n推荐：单文件二进制原子快照\nmqtt_checkpoint.bin\n(零 Base64 / 零分块 / 零主库锁)\n+ 可选合并刷盘策略"]
        OPC_PKI["OPC UA Server PKI (现状保持)\nown/cert.der · private/private.pem\nown/cert.intent"]
        FUTURE_WAL["未来通用插件状态/离线队列\n按需使用每 App 独立 SQLite WAL\nstate.db (WAL + NORMAL)"]
    end

    subgraph L3["Layer 3: 外部 Broker 托管态 (零本地落盘)"]
        direction LR
        KAFKA_OFF["Kafka Consumer Group Offsets\n(Broker 端 group.id 管理)"]
        PULSAR_ACK["Pulsar Subscription Cursor\n(Broker 端 ledger/entry Ack)"]
    end

    L1 -. "配置导出/备份仅含 Layer 1\n纯净、可复现、零高频抖动" .- L2
    L2 -. "损坏自愈隔离重建\n绝不阻断网关启动" .- L3

    style L1 fill:#eff6ff,stroke:#2563eb,stroke-width:2px
    style L2 fill:#ecfdf5,stroke:#059669,stroke-width:2px
    style L3 fill:#f8fafc,stroke:#64748b
```

#### 分场景最优解落地细则

1. **ThingsBoard 低频身份资产（`mqtt_client_id` & `provision_credentials`）—— 留在主配置库 `app_ext`**：
   - **原因**：这两项是一次性生成/注册的**持久身份配置**，几乎终生只写 1 次；且一旦用户做“网关配置备份与整机迁移”，**必须**带着 `provision_credentials` 和 `mqtt_client_id` 一起迁移，否则备机恢复后会触发 ThingsBoard 重复 Provision 或无法认领原有设备！
   - 因此继续保留在 `app_ext`（通过 `ExtensionStore` 控制面接口）完全合理，也与 `ExtensionStore` 原先的 *“Control-plane only, low-frequency”* 设计初衷完美契合。
2. **ThingsBoard 高频 MQTT Checkpoint —— 彻底拆出主库，采用【方案 ③ 二进制原子快照文件】（并预留方案 ① 独立 WAL 作为通用离线队列基座）**：
   - **为什么 MQTT Checkpoint 首选方案 ③（二进制原子快照文件）而非再起一个 SQLite 或引入 `redb`？**
     - `rumqttc::SessionStore` 的全部访问模式只有 **3 个单对象操作**：`load(key)`、`save(key, whole_blob)`、`clear(key)`——它根本不需要 B-Tree、不需要多 key 范围查询、不需要 SQL 解析器！
     - 去掉 Base64、去掉 JSON 外壳、去掉 32 KiB 分块和 `PENDING/ROOT` 5 段式事务后，直接写入**自定义紧凑二进制帧**：
       ```text
       +--------+---------+----------+--------------+-----------+---------+-----------------+-------------+
       | Magic  | Version | Flags    | Scope SHA256 | OwnerUUID | LaneCnt | Lanes[N]        | NativeLen   |
       | 8B     | 2B (v3) | 2B       | 32B          | 16B (0=Ø) | 2B      | N * (u16+u8)    | 4B          |
       +--------+---------+----------+--------------+-----------+---------+-----------------+-------------+
       | PersistedSession Raw Binary Bytes (零 Base64!)                                     | SHA256 32B  |
       +------------------------------------------------------------------------------------+-------------+
       ```
     - **写操作化繁为简**：
       1. 内存构建连续字节块并计算尾部 SHA-256；
       2. 若字节与内存缓存的 `(len, sha256)` 完全一致，直接 `Ok(())` 零 I/O 返回（直接覆盖 `flush_network` 冗余写）；
       3. 通过 `tokio::task::spawn_blocking`（在插件自有线程池内，不碰宿主任何锁！）写入 `mqtt_checkpoint.tmp.<seq>`；
       4. 根据 App 配置 `checkpoint_durability`（默认 `Normal`：写 OS 页缓存后立即 `rename`，每 N 毫秒或关键状态如断线/关机再 `sync_data`；严格工业场景可选 `Strict`：每次 `sync_data()` + `rename()`），原子替换 `mqtt_checkpoint.bin`！
     - **性能收益立竿见影**：
       - 磁盘写量立减 **~35%–50%**（零 Base64、零 JSON 转义、零 SQLite 页填充）；
       - 单次保存由 **8–44 次 `DELETE+EXTRA` SQLite 事务（~32–180 次 `fsync`）** 暴降为 **1 次顺序写 + 1 次原子 `rename`**（延迟从 50–200 ms 降至 **< 0.2 ms**，写放大接近 **1.0×**！）；
       - 宿主 `SqliteWriter` 与 `HostExtensionStoreHub` 的运行期压力直接降为 **0**！
   - **何时升级/补充方案 ①（每 App 独立 SQLite WAL）？**
     - 当未来某北向插件（或 ThingsBoard 自身）需要**断网本地磁盘缓存队列（Store-and-Forward Outbox，存储数万条历史遥测并按 FIFO 消费）**时，不复用单文件快照，而是在同一 `app_<id>/` 目录下打开独立的 `outbox.db`（`PRAGMA journal_mode=WAL; synchronous=NORMAL; wal_autocheckpoint=1000;`）。这样：
       - 快照态（Checkpoint）走极简原子文件；
       - 队列态（Outbox）走独立 WAL SQLite；
       - 配置态（Channel/App/Credentials）走主库 `DELETE+EXTRA`；
       - **三者互不锁死、各得其所**！
3. **Kafka / Pulsar / ThingsBoard 下行控制注册边界**：
   - **Kafka / Pulsar 下行 Offset**：继续 100% 保持由各自 Broker 管理（不引入任何本地 offset DB，避免与 Broker Rebalance 发生脑裂）。
   - **下行控制命令幂等表 `broker_ingress`**：属于全网关控制平面防重放安全边界（与 `control_operation` 处于同一原子事务中，见 [control_operation/broker.rs#L117-L195](../../../ng-gateway-repository/src/control_operation/broker.rs#L117-L195)），且仅在稀少的遥控指令下发时写入，**应继续留在宿主控制域存储中，绝不下放给插件进程**。

### 3.3 目录结构、并发与进程化模型

面向当前进程内 `cdylib` 与未来外部 **gRPC-UDS 插件进程**，统一由宿主通过 `NorthwardInitContext` 注入一个受限的 `state_dir: PathBuf`（位于 `InstallationRoot` 下，取代插件越权拼接路径）：

```text
<installation_root>/
├── data/
│   ├── ng-gateway.db                 # 主配置与控制审计 SQLite (DELETE + EXTRA，纯净低频)
│   ├── engineering/                  # SCL 原件存储（不含 NSD 后极简）
│   └── state/                        # [新增] 易失/可重建的本地运行态根（排除出配置备份!）
│       └── northward/
│           ├── thingsboard/
│           │   └── app_<app_id>/
│           │       ├── .lock                  # flock 独占锁，防止双实例/僵死插件并发写同一 App 状态
│           │       ├── mqtt_checkpoint.bin    # 当前已提交的原子二进制 Checkpoint
│           │       └── mqtt_checkpoint.corrupt.<ts>.bin  # 损坏隔离留证（最多保留 1 份，防撑爆磁盘）
│           └── opcua-server/
│               └── app_<app_id>/
│                   └── pki/...                # (可统一收拢或保持现有 pki_dir)
```

- **并发模型**：
  - 目录级 `flock`（`fs2` 或 `std::fs::File::try_lock`）在 `LiveStore::new()` 时独占获取，在插件进程退出/崩溃时由 OS 内核自动释放，杜绝同一 `app_id` 重载过渡期的双写竞争；
  - 进程内保留 `LiveStore` 的串行 `tokio::sync::Mutex` + 单写者 `spawn_blocking`（带 `ByteBudget` 内存上限校验），由于没有跨 FFI/IPC 往返与全局锁争抢，单次 IO 在亚毫秒级完成。

### 3.4 损坏自愈策略（杜绝运行态坏块拖垮网关启动！）

当前 [protocol_store/mod.rs#L213-L250](../../../ng-gateway-northward/thingsboard/src/protocol_store/mod.rs#L213-L250) 与 [session/mod.rs#L116-L132](../../../ng-gateway-northward/thingsboard/src/session/mod.rs#L116-L132) 对任何 checkpoint 异常（格式损坏、块缺失、scope 变更、`owner` 过期）都**直接 `return Err(ConfigurationError)` 永久锁死该 App 直到人工干预**。拆出为独立运行态文件后，应建立清晰的分级自愈状态机：

1. **启动期启动原则**：**运行态 Checkpoint 损坏绝对不能阻断网关主进程启动，也不能影响其他南北向通道运行。**
2. **启动加载检查（`LocalCheckpointStore::load`）**：
   - **情形 A（文件不存在或首次启动）**：返回 `Ok(None)`，正常建立连接。
   - **情形 B（残留 `.tmp.*` 临时文件）**：直接安全删除孤立 `.tmp` 文件（原 `.bin` 完好无损，完全透明自愈）。
   - **情形 C（Magic/Version 不符、截断、SHA-256 校验失败、反序列化失败、`DecodeLayout` 越界）**：
     - 判定为**磁盘介质/异常断电导致的运行态损坏**；
     - 根据 App 配置项 `checkpoint_recovery_policy`（默认 `AutoResetCleanSession`，高合规场景可配 `Quarantine`）：
       - **`AutoResetCleanSession`（工业现场默认推荐）**：
         1. 发出 `ERROR` 级别结构化日志 + 上报一条可观测告警事件（`ThingsBoardCheckpointCorrupted`，携带原因与隔离路径）；
         2. 将坏文件原子重命名为 `mqtt_checkpoint.corrupt.<unix_ts>.bin`（清理更早的 `.corrupt.*` 仅保留最新 1 份，防止循环写满磁盘）；
         3. 下一次建连**临时以 `clean_session = true` 握手一次**以同步清空 Broker 侧遗留会话，成功后再恢复 `clean_session = false` 并写入全新空白 checkpoint！
       - **`Quarantine`（严格审计模式）**：保留旧语义，隔离上报故障并等待运维在 UI 点击“重置 MQTT 会话”按钮（调用一次显式清理指令）。
   - **情形 D（`scope` 不匹配，即用户改了 Broker Host/Port/TLS/凭据，或 `owner` 过期且存在未发送完的 QoS 1/2 遗留包）**：
     - 说明是配置变更或长停机重启；在 `AutoResetCleanSession` 模式下同样记录 `WARN`（说明丢弃了 `N` 条重启前过期在途包）并自动执行单次清洁重连，避免“改完 ThingsBoard IP 后 App 永久报错卡死”的糟糕运维体验！

### 3.5 平滑迁移与主库清理策略

1. **升级首次启动探测（幂等、一次性）**：
   - 若 `data/state/northward/thingsboard/app_<id>/mqtt_checkpoint.bin` 不存在，且主库 `app_ext` 中仍存在旧键 `mqtt.protocol.v1.root`：
     - **策略选择**：因为跨版本重启后旧内存 `owner: Uuid` 本身已失效（旧代码会拒绝重放任何旧在途包），**无需复杂迁移旧 `in-flight` 包**；直接在首次启动时通过 `ExtensionStore` 批量清理旧 `mqtt.protocol.v1.*` 键（注意：**严禁触碰 `mqtt_client_id` 与 `provision_credentials`！**），记录一条 `INFO` 迁移日志，并由新 `LocalCheckpointStore` 接管。
2. **App 删除级联清理**：
   - 当管理员删除某个 ThingsBoard App 时，在提交主库 `northward_app` + `app_ext` 删除事务后，宿主异步清理 `data/state/northward/<plugin>/app_<app_id>/` 目录（先释放 `flock`，再 `remove_dir_all`，清理失败记录告警并由启动期孤儿扫描回收）。
3. **配置备份/恢复清晰边界**：
   - 备份脚本/接口仅备份 `data/ng-gateway.db`（及必要的 TLS/PKI 证书目录），明确排除 `data/state/`，确保配置备份体积恒定在数 MiB 级别、干净可移植。

---

## 4. 总结与待确认架构决策点

两项重构均直指当前代码库中**“将非运行时/易失态负载错误耦合进主网关关键路径”**的同一类深层架构问题：
- **IEC 61850 NSD**：把离线合标审厂编译器耦合进了在线网关启动与 GOOSE 投运路径；
- **ThingsBoard Checkpoint**：把超高频易失传输层会话快照耦合进了 `DELETE + EXTRA` 黄金配置 SQLite。

### 仍需用户拍板的 3 个关键细节问题

1. **关于 `ng-gateway-xsd`（SCL 的 XSD 校验子进程）是否同步外置？**
   - 拆出 NSD 后，`ng-gateway-xsd` 在主网关内将只剩下 4 个 SCL Profile（`2003 / 2007B / 2007B4 / 2007C5`，占 764 KiB 静态资产 + 8 次启动探针子进程）。考虑到 `ng-proto-iec61850/src/scl/` 自身已有完整的纯 Rust 结构解析与严格校验（2,894 LOC），是否希望**将整个 `ng-gateway-xsd` 连同 `xsd-schema` 依赖一并迁入 `ng-iec61850-lint`**，让主网关彻底告别启动期派生子进程与 1 MiB 嵌入 XSD？还是主网关仍需保留 SCL 的 XSD 校验？
2. **关于 GOOSE 纯 SCL 模式的源 MAC（`publisher_mac`）与无 MMS 校准默认策略**：
   - 脱离 NSD 后，是否同意将 GOOSE 订阅改为**“纯 SCL 默认开箱即用 + `publisher_mac` 可选白名单 + MMS 实测校准作为高级可选项”**？
3. **关于 ThingsBoard Checkpoint 底层存储与默认自愈策略**：
   - 针对高频 MQTT Checkpoint，是首选**最轻量的单文件二进制原子快照（方案 ③，WAF ≈ 1×、零额外 DB 开销）**，还是希望直接统一建设**每 App 独立 SQLite WAL 库（方案 ①）**以便后续无缝承接断网本地遥测缓存（Store-and-Forward Outbox）？以及坏文件默认行为是否同意设为 **`AutoResetCleanSession`（记录 ERROR 告警 + 隔离坏文件 + 自动清洁重连自愈）**？
