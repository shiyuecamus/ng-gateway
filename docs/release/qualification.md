# 发行与性能资格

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

历史对照提交为主仓 `4a60f565`、UI `e8791646`、原产品 `f96e681e` 和工具 `51944fdf`。通过冻结工具树核验补丁对象及输入，缺少对象直接报告。原固定变化三档曾仅取得 3、1、0 个配对，保留失败原因与不可比较状态。历史 0.3.0 的独立 MQTT 容差只适用于登记的 1,000/100 坐标。新版本不能继承。

`components` 验证状态、编码、投递和监控的 37 个坐标，每个执行五轮。`gateway` 验证真实整机及配对结果。测量构建显式启用 `ng_measurement`，使用独立 profile，生产发行只取普通 Release 制品。任何缺少读回、错误身份、资源未退役或未匹配热状态的窗口不能记为通过。

## 历史依据

旧技术方案 SHA-256 为 `5896d5c8eef46b2080e80fc446854c78eae9070166530838b86076755f3a4907`。平台范围修订的 Git 对象为 `4f404a4b38db20b5efe4df5b2611c0d2f69ea726`，原始工具提交为 `51944fdf`。仅作为历史来源。当前验证从受控代码和实际制品重新计算。
