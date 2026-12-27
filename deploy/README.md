# NG Gateway 部署与发布（All-in-one 单镜像/单进程）

本目录（`deploy/`）统一管理 **部署、离线交付** 相关内容。项目主线采用 **All-in-one** 架构：

- **单个网关镜像/二进制** 同时提供 **Web UI（`/`）+ API（`/api`）**

---

## 管理客户端迁移

宿主和内嵌 UI 应按同一发布批次切换。客户端登录提交 `request_id`，改密提交 `old_password` 和 `new_password`，从登录及 `/user/userinfo` 读取 `must_change_password`。WebSocket 票据响应包含 `protocol`、`ticket_protocol` 与十进制毫秒字符串 `expires_in_ms`。登录响应的 `exp`、`nbf`、`iat` 和 `access_token_expire` 为十进制秒数字符串。签发 JWT 内的 NumericDate 使用 JSON 数字。已发布的 SDK 0.2.0 参考镜像按其冻结版本的管理字段验收。

点位创建和更新使用相同的 `device_id`、`data_type`、`access_mode`、`min_value` 等字段。详情、列表与分页返回同一份点位投影。驱动私有配置封装在 `driver_config`，其内部键按驱动定义。更新时省略可空配置表示保留，显式 `null` 表示清除。

设备、通道和动作的管理对象使用 snake_case。详情、列表和分页共享各自的记录格式。动作输入参数中的 `data_type`、`transform_data_type` 和 `driver_config` 也遵守这一规则。通道连接策略的毫秒时长和配置版本使用十进制字符串。创建通道时，省略 `status` 或显式传入 `0` 会启用通道，需要同时具有创建与启用授权。传入 `1` 会禁用通道，只需创建授权。后续启用操作仍需单独授权。

进程保留启动器提供的工作目录。相对 `--config` 在启动目录查找，`general.runtime_dir` 也只在启动时相对该目录解析一次。数据库相对路径位于安装根的 `data/`；日志、Web 资源、TLS、设备/插件文件和已安装扩展使用同一安装根。显式绝对路径继续使用原文件。IEC 61850、DNP3 的带摘要 TLS 材料以及外部验证器、资源限制工具继续要求绝对路径。

## 首次数据库安装

普通启动要求已有格式 `ng-gateway.sqlite.3` 并核对完整 DDL。仅对独立空目标执行一次 `--init-empty`，更换相同格式的程序或重启时直接启动。旧格式会被拒绝，不提供迁移、兼容读取或自动重置。保留旧软件、原库和身份目录，回退只恢复匹配的软件和停稳后的一致快照。切换安装前应核对原有未决操作与现场状态，确保旧实例已停止控制。已有配置应移除 `db.sqlite.auto_create` 与 `NG__DB__SQLITE__AUTO_CREATE`。旧配置的 `db.sqlite.max_connections` 与 `NG__DB__SQLITE__MAX_CONNECTIONS` 应迁为 `max_read_connections` 与 `NG__DB__SQLITE__MAX_READ_CONNECTIONS`。候选软件配置含 4 个物理读连接，另有 1 个专用写连接。初始化完成即产生私有数据库及安装 UUID，首次正常运行在允许业务请求前生成一次性管理员凭据。管理员从数据库旁受保护身份目录的 `bootstrap-admin.json` 领取。恢复安装时配对保留数据库与身份目录。

设备接入首页的发布余量包含接入和快捷编辑各自的预留。查看预览中的新增历史、预计发布后占用和差额。暂时不足时，先在原窗口取消不需要的预览或放弃未完成接入，等回收完成后再预览。已提交版本、原件、核验记录和未决控制均受保护，正常使用会产生长期存储增长。

需要调整限额时，先核对挂载卷可用空间和实际增长量。停稳服务并保全完整的同格式数据库、安装身份、受管原件、配置和匹配的软件集合，在隔离位置核实文件清单、数据库完整性及外键。确认容量后再分别调整 `general.commissioning.max_source_bytes`、`general.commissioning.max_evidence_bytes` 或 `general.engineering` 下相应的原件限额。重新启动后核对历史回执、控制占用与最新发布余量。不要删除历史、手改目录摘要或用运行中的数据库主文件代替快照。

Compose 使用同一份服务配置和同一个命名数据卷。以下命令适用于空的 single 部署，其他 Compose 栈替换为实际使用的 Compose 文件。


本地构建需要锁定的 Rust 工具链、jq、Docker 和 Buildx。从源码构建使用 `cargo xtask package version` 选择产品。Compose 需要设置不带 v 的 `GATEWAY_TAG`。以下示例使用本地构建的镜像。使用公共仓库时，先确认目标版本确已发布，并核对远端摘要。
```bash
export GATEWAY_TAG="$(cargo xtask package version | jq -er '.version')"
export GATEWAY_IMAGE=ng-gateway
docker compose -f deploy/compose/docker-compose.single.yaml build gateway
docker compose -f deploy/compose/docker-compose.single.yaml run --rm --no-deps gateway ./ng-gateway-bin --init-empty --config /app/gateway.toml
docker compose -f deploy/compose/docker-compose.single.yaml up -d
```

## 构建代理（Proxy）

如你的网络环境需要代理（公司内网 / CI / 海外依赖拉取慢），以下脚本均支持透传：

- `deploy/docker/scripts/build-single.sh`
- `deploy/docker/scripts/package-offline.sh`
- `deploy/helm/scripts/package-helm-offline.sh`

使用方式：设置环境变量即可（未设置则不会传递 build-arg）：

```bash
export HTTP_PROXY=http://x.x.x.x:7890
export HTTPS_PROXY=http://x.x.x.x:7890
export NO_PROXY=localhost,127.0.0.1
```

---

## 目录结构

```
deploy/
├── docker/                        # 网关单镜像 Dockerfile（包含 UI dist）
│   ├── gateway.Dockerfile
│   └── scripts/
│       ├── build-single.sh            # 在线构建 all-in-one 网关镜像
│       ├── build-push-docker.sh       # buildx 多架构构建/推送
│       └── package-offline.sh         # Docker 离线包（zip，目标机 docker run）
├── helm/                          # Helm Chart（all-in-one：仅 gateway）
│   ├── ng-gateway/
│   └── scripts/
│       ├── package-helm-offline.sh    # Helm 离线包（zip）
│       └── package-push-helm.sh       # Helm Chart 打包并 push（OCI）
├── compose/                       # docker-compose 示例（本地/离线/可观测性）
```

---

## Observability（本地 Prometheus + Grafana，一键可观测）

本仓库提供一个开箱即用的可观测性栈（Prometheus + Grafana），内置 dashboards 与告警规则：

- Compose 文件：`deploy/compose/docker-compose.observability.yaml`
- 配置目录：`deploy/compose/observability/`
  - Prometheus 配置与 rules：`observability/prometheus/`
  - Grafana provisioning 与 dashboards：`observability/grafana/`

### 启动

```bash
# 默认：拉起 Prometheus + Grafana + Gateway（同栈一键闭环）
docker compose -f deploy/compose/docker-compose.observability.yaml up -d
```

如果你只想部署 Prometheus + Grafana，并抓取宿主机上运行的网关（host 模式）：

```bash
docker compose -f deploy/compose/docker-compose.observability.host.yaml up -d
```

### 表格导入导出限额

`web.template_import` 在进程启动时生效，部署配置示例包含全部默认字段。`max_jobs` 统计上传与实际解析/导出工作，只有原 native join 完成才归还工作槽；`timeout_ms` 从原 HTTP 到达计时。`capacity_bytes` 是随解析结果或输出保留的应用容量预留，不是第三方私有分配或 RSS 的精确计量。它与 `limits.max_file_bytes` 之和不能超过 `general.runtime.storage_bytes`。

`limits` 分别限制压缩文件、条目、单项与总展开字节、压缩比、sheet/row/column/cell、共享字符串、样式、XML 及映射/校验工作量。行列坐标包含表头，`max_cells` 同时约束稀疏读取数量和最终矩形范围；`max_export_bytes` 在实际 writer 扩张前限制输出。提高任一目标时应核对其他共同约束和进程容量。OPC UA 点表导出复用这些作业、行列/单元格/文本/工作量和输出限额；inspector JSON 先做无 DOM 的资源预检，再按原 DTO 解码。原 capability 的输入、身份和 publication 约束仍独立保留，不把 XLSX 文件限额套用于 JSON。原文件超限返回 413；并发或原域容量不足返回带 `Retry-After` 的 429；原截止时间到期返回 408；工作簿逻辑限额及整批字段校验失败返回 422，修正输入后重试。文件格式或 CRC 错误返回 400。含坏行的 commit 不再提交有效前缀配置，UI 也不提供部分导入。

### 访问

- Prometheus：`http://localhost:9090`
- Grafana：`http://localhost:3000`（默认账号：`admin/admin`）

### 接入 ng-gateway 指标

Prometheus 预置了两条抓取路径：

- **Host 模式**：`host.docker.internal:8978/metrics`（macOS/Windows 默认可用；Linux compose 已加 `host-gateway` 映射）
- **Docker 模式**：`gateway:5678/metrics`（使用 `docker-compose.observability.yaml` 同栈启动网关时生效）

> 注意：不要同时启用 host + docker 两个网关实例，否则 Prometheus 可能会抓到两份相同指标，导致 dashboard/告警双倍统计。

---

## All-in-one（Docker 在线部署）

### 构建镜像

```bash
./deploy/docker/scripts/build-single.sh
```

支持的环境变量（不传则使用默认值）：

- `VERSION` 仅用于断言 Cargo 选择的产品版本，不允许覆盖。构建参数 `GATEWAY_VERSION`、运行程序 `--version` 与 OCI 版本标签必须一致。
- `IMAGE_PREFIX`：镜像名前缀（默认 `ng`，最终镜像名为 `${IMAGE_PREFIX}-gateway`）
- `REGISTRY`：可选镜像仓库前缀（如 `ghcr.io/xxx`）
- `PLATFORM`：可选平台（如 `linux/amd64`），会透传到 `docker build --platform`
- `build-push-docker.sh` 默认本地构建。发布时须显式设置 `PUSH=true`、指定目标仓库，并在受信的完整标签检出中检查远端。已有标签或结果不确定时先核对原件，禁止覆盖。

示例：

```bash
export GATEWAY_TAG="$(cargo xtask package version | jq -er '.version')"
IMAGE_PREFIX=ng ./deploy/docker/scripts/build-single.sh
```

### 验证镜像是否可用（推荐流程）

1. 启动容器（最小可运行配置）：

```bash
docker run -d \
  --name ng-gateway \
  --privileged=true \
  --restart unless-stopped \
  --stop-timeout 301 \
  -p 8978:5678 \
  -p 8979:5679 \
  -v gateway-data:/app/data \
  -v gateway-drivers:/app/drivers/custom \
  -v gateway-plugins:/app/plugins/custom \
  "ng-gateway:${GATEWAY_TAG:?Select the local Gateway version}"
```

2. 检查容器状态与日志：

```bash
docker ps --filter "name=ng-gateway"
docker logs -f ng-gateway
```

3. 健康检查（HTTP）：

- `GET /health/ready`

```bash
curl -fsS "http://127.0.0.1:8978/health/ready" && echo
```

4. UI 验证（如果开启 UI）：

- 访问：`http://127.0.0.1:8978/`

5. 停止/清理（可选）：

```bash
docker stop -t 301 ng-gateway
docker rm ng-gateway
```

### 运行

```bash
# 说明：这是一个“单容器”网关，直接 docker run 即可
# 自定义配置时，从 deploy/env/.env.template 复制 .env，填写要覆盖镜像 gateway.toml 的键。

docker run -d \
  --name ng-gateway \
  --privileged=true \
  --restart unless-stopped \
  --stop-timeout 301 \
  --env-file ./.env \
  -p 8978:5678 \
  -p 8979:5679 \
  -v gateway-data:/app/data \
  -v gateway-drivers:/app/drivers/custom \
  -v gateway-plugins:/app/plugins/custom \
  "ng-gateway:${GATEWAY_TAG:?Select the local Gateway version}"
```

### 访问

- **Web UI**：`http://<host>:8978/`
- **API**：`http://<host>:8978/api`

Docker 和 Compose 的网关停机等待上限为 301 秒，覆盖应用允许的最长
`general.shutdown_timeout_ms`。Gateway 会在排空完成后退出。

> 网关镜像构建时会把 `web-antd` 的 公开 `dist` 经 `stage-ui` 生成 V2 store 后复制到容器 `/app/ui`，并默认启用：
>
> - `NG__WEB__UI__ENABLED=true`
> - `NG__WEB__UI__MODE=filesystem`
> - `NG__WEB__UI__FILESYSTEM_ROOT=/app/ui`

---

## Offline（Docker 离线交付，zip 包）

### 生成离线包（构建 + 导出镜像 tar + 打包 zip）

```bash
./deploy/docker/scripts/package-offline.sh
```

常用参数：

- `VERSION` 为可选的严格版本断言，实际版本从 `ng-gateway-bin` 的锁定元数据读取。已有同名 ZIP 时停止。
- `PLATFORM`：平台（默认 `linux/arm64`）
- `IMAGE_PREFIX`：镜像仓库前缀（默认 `ng`）
- `REGISTRY`：可选镜像仓库前缀

示例：

```bash
PLATFORM=linux/amd64 ./deploy/docker/scripts/package-offline.sh
```

离线包只带 `deploy/env/.env.template` 中的公共默认值。现场覆盖保留在目标机，避免将仓库根 `.env` 或凭据带入分发包。南、北向组件启动等待各为 2000ms，其余设置取镜像内 `/app/gateway.toml`。打包器校验实际程序版本和 `--check-config`。升级时删除独立缓存 provider 的 `[cache]` 或 `NG__CACHE__*` 设置。

### 目标机部署

```bash
unzip ng-gateway-offline-*.zip
cd ng-gateway-offline-*
./deploy.sh
```

离线包会自动：

- `docker load` 加载镜像
- `docker run` 启动单容器网关（`deploy.sh` 内已包含 volume/端口/重启策略）

---

## Offline（Helm 离线交付，zip 包）

### 生成离线包（构建 + 导出镜像 tar + 打包 Chart tgz + zip）

```bash
./deploy/helm/scripts/package-helm-offline.sh
```

常用参数：

- `VERSION` 为可选的严格版本断言，实际版本从 `ng-gateway-bin` 的锁定元数据读取。已有同名 ZIP 时停止。
- `PLATFORM`：平台（默认 `linux/arm64`）
- `IMAGE_PREFIX`：镜像仓库前缀（默认 `ng`）
- `REGISTRY`：可选镜像仓库前缀

### 目标机部署（推送镜像到 Harbor 可选）

```bash
unzip ng-gateway-helm-offline-*.zip
cd helm-package-*
./deploy.sh
```

之后在 Kubernetes 集群执行：

```bash
helm install ng-gateway charts/*.tgz -n default --create-namespace
```

> Helm Chart 采用 all-in-one：Ingress（如果启用）会把 `/` 路由到 gateway Service，由网关进程同时提供 UI 与 API。

---

## Observability（Helm / Prometheus Operator / Grafana）

Helm Chart 中提供了 4 类可观测性资源（可选，通过 values 开关启用）。推荐直接使用 **一键开关**：

- `observability.enabled=true`

它会默认开启：

- ServiceMonitor（推荐）
- PrometheusRule
- Grafana dashboards ConfigMaps

并默认关闭 PodMonitor（避免与 ServiceMonitor 重复抓取）。

你也可以逐项启用/关闭（手动模式）：

- `templates/servicemonitor.yaml`：Prometheus Operator 的 **ServiceMonitor**
- `templates/podmonitor.yaml`：Prometheus Operator 的 **PodMonitor**
- `templates/prometheusrule.yaml`：Prometheus Operator 的 **PrometheusRule**
- `templates/grafana-dashboards.yaml`：Grafana sidecar 自动导入的 **Dashboard ConfigMaps**

要“开箱即用”，你通常还需要：

1. 集群安装 Prometheus Operator（建议直接用 Helm 安装 `kube-prometheus-stack`）
2. 确认 Prometheus 的 selector label 规则：kube-prometheus-stack 常见要求 `release=<kps-release>`，本 Chart 默认用 `release=kube-prometheus-stack`；如不同请改：
   - `observability.prometheusOperator.selectorLabelValue`
3. Grafana dashboards 的“自动导入”依赖 Grafana sidecar 的 namespace watch 策略：
   - 要么让 sidecar watch `ALL`（或包含网关 namespace）
   - 要么把 dashboards ConfigMap 直接创建到 Grafana namespace：
     - `observability.grafanaDashboards.namespace=<grafana-namespace>`

详细参数见：

- `deploy/helm/ng-gateway/values.yaml` 中的 `observability`

---

## 本地开发（建议）

### 网关 + UI（统一用 cargo xtask）

```bash
# 1) 构建网关（含 drivers/plugins 部署）并构建 UI（会生成 dist + immutable ui-dist tree）
#    说明：需要本机具备 Node + pnpm（用于 UI build）
cargo xtask build

# 如当前环境没有 Node/pnpm，或只想构建后端，可显式跳过 UI：
# cargo xtask build --without-ui

# 2) 运行
cohort="$(cargo xtask cohort-dir --profile debug)" &&
  "$cohort/ng-gateway-bin"
```

### UI dev server（更快的前端开发体验）

推荐让 UI dev server 走自己的端口（如 5666/），API 指向网关 `http://localhost:8978/api`

---

## Homebrew（macOS 单机分发）

Homebrew 发行相关资源统一放在 `deploy/homebrew/`：

- 目标：提供 **单二进制（可选内嵌 UI）+ 内置 drivers/plugins + 初始 SQLite DB** 的 tarball，并生成 Homebrew Formula（Tap 模式）用于安装与升级。

> 详细流程与脚本入口请见：`deploy/homebrew/README.md`
