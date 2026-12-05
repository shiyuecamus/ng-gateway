# Phase-01 平台与发行范围修订

2026-11-28 用户确认本修订。它调整已批准 [Phase-01 V2](../../../.hermes/plans/2026-11-23_222205-phase-01-engineering-foundation-v2.md) 的平台验收边界，并登记产品版本契约。原批准文件 SHA-256 为 `5896d5c8eef46b2080e80fc446854c78eae9070166530838b86076755f3a4907`。原文件和历史原始成功及失败均保留。零规则入口 p99 的既有有限修订继续生效。

## 阶段外人工移交

最终 Linux ARM64、Linux x86_64、macOS ARM64、macOS x86_64 的产品完整构建与目标运行矩阵，以及专用四平台 CI，由用户按[发行和平台手册](../../../deploy/sdk-release-and-platform-validation.md)独立执行。这两项不作为 Phase-01 的完成条件或阻塞项。手册也提供本阶段 SDK 公开发行的操作依据。

## 阶段内验证和发行

七个本机正式入口、适用工程检查、合法 Cargo feature 和平台条件的静态分析、本机同源 SDK 与 C ABI、真实南北向插件安装及原库重启继续验收。保留所有本阶段业务不变量、失败恢复和既定负载。三档原 P00 基线受限的固定变更按[当前退出标准](../exit-criteria.md)验收，其他组合沿用原配对要求。按 2026-12-02 裁决，普通远端 GitHub CI 的后续处理和签收移交维护者。

向 crates.io 正式发布 `ng-gateway-error`、`ng-gateway-models`、`ng-gateway-plugin-wire` 和 `ng-gateway-sdk` 的 `0.2.0` 四个包。Docker Hub 的独立 SDK 参考宿主镜像应交付同一 OCI index 下的 Linux ARM64 和 Linux AMD64 制品。验收按不可变 index digest 拉取并核对各架构制品，以公共匿名、空缓存的仓外工程构建独立南向和北向插件并实际安装到同源宿主。保留 V2 的发行资格、恢复和回退契约。双 Linux SDK 参考镜像的构建、拉取和消费由本段验收。

先完成可逆的打包、同源制品及仓外验装排演。可发行候选冻结后再单独核对所选发布身份、目标仓库和实际外发放行。

## 主机产品版本与发行契约设计

Phase-01 登记设计和后续验收计划。已有产品标签沿用 `v<SemVer>`，包括已核实的 `v0.1.0`、`v0.2.1` 至 `v0.2.9` 及 `v0.3.0`。当前工作区的 `ng-gateway-bin` Cargo 版本为 `0.0.0-boot`，四个公共 SDK 包为 `0.2.0`。移除产品工作流的唯一 boot 标签限制时，应先解引用所选标签，在该提交中解析实际分发的 Cargo 产品版本，再与去掉 `v` 的标签严格比对。所选产品版本只承载可跨渠道排序的稳定号或预发布号，构建来源另记提交 SHA。

同一份权威版本解析结果依次驱动 Homebrew tarball 与 Formula、nfpm DEB/RPM、Helm chart/app/image 和 OCI 标签。示例 `v0.4.0-rc.1` 对应产品和镜像 `0.4.0-rc.1`、DEB `0.4.0~rc.1`、RPM Version `0.4.0~rc.1` 且 Release `1`。这个示例供验证映射和升级次序。跨渠道版本不可用、版本冲突或同版本材料不同都在写入前拒绝。

SDK 发行采用独立受控入口，可在冻结提交上手动启动。参考镜像使用 `sdk-<SDK_VERSION>` 版本标签以及不可变 OCI digest。SDK 工作流与产品 tap、chart 和稳定频道的写入彼此隔离。产品先备齐草稿资产再发布，同版本串行。冻结结果以提交和制品 digest 标识，重试复用相同资产、补传缺失资产，冲突时停止。稳定 tap 和可选 `latest` 各自防止预发布或旧版本覆盖。

验收计划包括稳定版、`rc.2` 与 `rc.10` 的排序、非法与错配输入、各包内部版本元数据与升级次序、SDK 发行隔离和部分资产重试。数据库 `boot` 契约、API header 和 C ABI 指纹分别定义。当前根 path 依赖为私有 `ng-gateway-runtime` 显式指定工作区产品版本，该 crate 自身继承工作区版本。整机升版须校准工作区版本、根依赖要求与 `Cargo.lock`，并通过所选提交的完整锁定 Cargo 依赖图。SQLite 当前核对 `build_id` 和 `schema_hash`。旧库原地升级须另用迁移与恢复回放证明保留 `installation_id` 并正确提交新的身份与 schema。此项交付设计和计划。后续实现按验收计划安排。整机实际新版发行由原产品阶段执行。
