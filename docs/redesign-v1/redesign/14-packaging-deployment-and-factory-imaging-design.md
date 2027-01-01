# 文档 14：打包分发、Docker/Compose/Helm 容器化、产线黄金镜像刷机与非 root 降权迁移完整工程设计

> **文档定位**：`ng-gateway` 终极重构蓝图 · 红队增补核心闭环文档（彻底闭环红队审查报告 B 第 4 章 `B-4.1` / `B-4.2` / `B-4.3` 检出的全部打包、部署、降权、密钥持久化与产线母盘 P0 缺陷）  
> **适用范围**：Linux DEB/RPM（`nfpm`）与 systemd、工业边缘产线黄金镜像制镜与首启刷机、Docker 多架构镜像、Docker Compose、Kubernetes Helm Chart、macOS Homebrew Formula、`--init-empty` CLI 权威契约与 Stage 4–6 端到端实机/容器验收  
> **交叉一致基线**：与 [文档 00](00-master-redesign-plan.md)、[文档 02](02-architecture-simplification-and-netd-design.md)、[文档 03](03-testing-verification-and-ci-redesign.md)、[文档 05](05-seaorm2-and-sqlite-storage-design.md)、[文档 06](06-drivers-protocols-and-grpc-uds-plugin-design.md)、[文档 08](08-security-hardening-and-bug-remediation-design.md)、[文档 10](10-admission-quota-retirement-and-lifecycle-design.md)、[文档 11](11-web-axum-openapi-and-ui-redesign.md) 保持 100% 字节级一致

---

## 0. 核心锁定决策与边界声明

在动工改造仓库 `deploy/` 与发布流水线之前，全团队必须无条件遵守以下 6 条锁定决策与 1 条明确排除边界：

| 维度 | 锁定决策（零偏差执行） | 对应解决的红队 P0 风险 |
| :--- | :--- | :--- |
| **产物形态** | 14 个内置驱动/插件全静态编译入单一 `ng-gateway-bin`；Linux 伴生进程 **`ng-netd`** 与其 systemd/polkit 随主安装包交付；离线审厂 CLI **`ng-iec61850-lint`** 独立打包发布（可选工具包，绝不强塞进边缘运行时服务）；Linux GOOSE 切纯 Rust `AF_PACKET`，**彻底移除 `libpcap0.8` / `libpcap0.8-dev` 依赖** | 消除 15 个内置 `.so`/`.dylib`、[`verify-builtin.sh`](../../../deploy/linux/scripts/runtime/verify-builtin.sh#L1-L60)、`cohort` 与 C `libpcap` 链接依赖 |
| **非 root 降权运行** | `ng-gateway.service` 彻底告别 `User=root`，改用 **`User=ng-gateway` + `Group=ng-gateway` + `SupplementaryGroups=dialout`** + `Delegate=memory cpu pids`（**严禁设置 `ProtectControlGroups=true`**）+ `/etc/sysctl.d/99-ng-gateway-ping.conf` 无特权 ICMP ping；`ng-netd.service` 以专有最小特权用户 `User=ng-netd` + `Group=ng-gateway` + `CapabilityBoundingSet=CAP_NET_ADMIN` + `AmbientCapabilities=CAP_NET_ADMIN` 运行，创建 `/run/ng-netd/api.sock`（`0660`），并用 `SO_PEERCRED` 强验连接者为 `/opt/ng-gateway/bin/ng-gateway-bin` | 彻底终结网关主进程 `root` 运行风险、堵死同 UID 外部插件横向接管宿主机网络、解决降权后 `EACCES`/`EROFS`/ICMP 失效 |
| **端口与 TLS 策略** | 全平台统一 **`8978` (HTTP) / `8979` (HTTPS)**；开启 TLS（`web.tls.mode != "disabled"`）且默认 `web.tls.allow_plaintext_http = false` 时**彻底关闭明文 `8978`**；`/metrics`、`/health/live`、`/health/ready` 保持根路径同端口无鉴权（Helm 探针、`Service`、`ServiceMonitor`、`PodMonitor` 随 TLS 开关自动切换 `https:8979` 或 `http:8978`） | 根治全仓 `5678/5679` vs `8978/8979` 端口分裂及开 TLS 后探针与 Prometheus 抓取断裂 |
| **密钥与状态红线** | 唯一 KEK 路径 `/var/lib/ng-gateway/secrets/master.key`（容器内 `/app/secrets/master.key`，权限 `0600` 属主 `ng-gateway`），独立 JWT 密钥 `secrets/signing.key`（`0600`），配合 `installed_run.kek_fingerprint` 启动防呆（缺失或失配直接 `exit 78`）；运行时易失状态独立落盘 `/var/lib/ng-gateway/data/state/`（ThingsBoard `mqtt_checkpoint.bin` 与 P2 缓冲） | 根治 Docker/Helm 重建丢 `master.key` 毁库事故，杜绝高频易失状态污染 SQLite 写锁 |
| **产线母盘安全红线** | `golden-sanitize.sh` 必须**强制彻底删除 `secrets/master.key`、`secrets/signing.key` 与 `data/ng-gateway.db*`**，并按非 root 属主重建空骨架；`verify-empty-root.sh` 强断言 `secrets/` 零残留文件，确保每台出厂工控机首次开机独立生成设备专属随机 KEK | **彻底堵死全产线 10,000 台出厂设备共享同一把 `master.key` 的致命安全漏洞** |
| **CLI 初始化契约** | 明确保留并规范 **`ng-gateway-bin --init-empty --config <path>`**（持 `InstallationLock` 初始化空 SQLite + `sea-orm-migration` + 原子生成唯一 `master.key`/`signing.key` 与 `kek_fingerprint` + 初始化 bootstrap 凭据），统一服务 Linux `ng-gateway-installation.service`、Helm `installation-job.yaml`、Docker Compose `init` 与 Homebrew Formula | 维持“数据库意外缺失时严禁静默新建空库掩盖丢盘事故”的工业级安全纪律 |

> **明确排除项（Scope Boundary）**：本阶段打包与升级脚本**暂不纳入** SQLite `VACUUM INTO` 升级前自动热备与 systemd 启动失败自动回滚编排（与 [文档 00](00-master-redesign-plan.md#L46) 及 [文档 05 §6.1](05-seaorm2-and-sqlite-storage-design.md#L2155) 一致）。DEB/RPM 升级钩子仅保证：先优雅停旧服务（含 `ng-netd`）、完成 `root -> ng-gateway` 目录权限平滑迁移、保留现有 `/var/lib/ng-gateway/data/`、`secrets/`、`pki/` 与 `config/gateway.toml` 完整无损，再拉起新版本服务。

---

## 1. 全新多制品分发体系总图与废弃清单

### 1.1 全平台制品分发架构总图

重构完成后，仓库构建与分发彻底告别“主程序 + 15 个动态库 + `cohort` 清单 + `verify-builtin.sh` 运行期验签”的脆弱耦合模式，收敛为**四大清晰制品、四条正交分发通道**：

```mermaid
flowchart TB
    subgraph SRC["Workspace 构建源码 (Rust 2024 / rustc 1.99.1 / 31 Crates)"]
        S_GW["ng-gateway-bin\n(14 内置驱动/插件全静态链接\n纯 Rust AF_PACKET GOOSE · 零 libpcap)"]
        S_NETD["ng-netd\n(Linux 专属宿主机网络伴生守护进程\n原生 zbus 6.0 · CAP_NET_ADMIN)"]
        S_LINT["ng-iec61850-lint\n(独立离线 SCL/NSD 审厂 CLI\n含 764 KiB SCL XSD + 256 KiB NSD XSD)"]
        S_SDK["ng-gateway-plugin-sdk\n+ proto/ng/gateway/plugin/v1/*.proto\n(外部 gRPC-UDS + memfd SHM 插件 SDK)"]
        S_UI["ng-gateway-ui (web-antd)\n(pnpm 预构建静态产物 + .br/.gz)"]
    end

    S_UI -->|"ui-embedded (rust-embed)"| S_GW
    S_UI -->|"Docker /app/ui (ServeDir)"| D_IMG

    subgraph DIST["四大分发渠道与最终制品"]
        subgraph LINUX["1. Linux 工控机 (DEB / RPM via nfpm + 产线黄金镜像)"]
            L_PKG["ng-gateway_ver_arch.deb / .rpm\n• /opt/ng-gateway/bin/ng-gateway-bin\n• /opt/ng-gateway/bin/ng-netd\n• systemd units + 50-ng-netd.rules\n• 99-ng-gateway-ping.conf\n• 零 libpcap0.8 / 零 .so / 零 XSD"]
            L_IMG["产线黄金镜像 .img / .img.zst\n(经 golden-sanitize 零残留 secrets\n+ verify-empty-root 强门禁)"]
            L_PKG --> L_IMG
        end

        subgraph CONT["2. 容器与云原生 (Docker / Compose / Helm)"]
            D_IMG["OCI 多架构镜像 linux/amd64 + linux/arm64\n• USER 10001:10001 (非 root)\n• EXPOSE 8979 8978 · 无 ng-netd\n• 零 libpcap0.8 / 零 verify-builtin"]
            D_CMP["docker-compose.*.yaml\n(强制挂载 data + secrets + pki + config)"]
            D_HLM["Helm Chart ng-gateway\n(gatewaySecrets PVC/Secret + TLS 自适应探针\n+ ServiceMonitor/PodMonitor 自适应)"]
            D_IMG --> D_CMP
            D_IMG --> D_HLM
        end

        subgraph MAC["3. macOS 开发者与轻量部署 (Homebrew)"]
            M_FRM["Homebrew Formula ng-gateway\n• 仅 ng-gateway-bin (embedded UI)\n• 无 ng-netd / 无 .dylib\n• 保留 --init-empty 初始化契约"]
        end

        subgraph TOOLS["4. 独立工具包与第三方生态 (非边缘运行时必装)"]
            T_LINT["ng-iec61850-lint 独立包\n• GitHub Release tarball (linux/macos)\n• 可选 .deb/.rpm 工具包\n• 可选 Homebrew Formula"]
            T_SDK["crates.io: ng-gateway-plugin-sdk\nBSR / GitHub: plugin.v1 Protobuf"]
        end
    end

    S_GW --> L_PKG
    S_NETD --> L_PKG
    S_GW --> D_IMG
    S_GW --> M_FRM
    S_LINT --> T_LINT
    S_SDK --> T_SDK
```

### 1.2 四大核心制品精准规格矩阵

| 制品名 | 目标平台 | UI 打包方式 | 运行时系统依赖 | 安装路径 / 载体 | 是否进入边缘主服务包 |
| :--- | :--- | :--- | :--- | :--- | :---: |
| **`ng-gateway-bin`** | `x86_64/aarch64-unknown-linux-gnu`、`aarch64/x86_64-apple-darwin` | Linux/macOS：`--features ui-embedded`（单二进制零散文件）；Docker：`filesystem`（`/app/ui`） | Linux：`ca-certificates`、`util-linux`（**零 `libpcap0.8`**）；macOS：无外部依赖 | Linux: `/opt/ng-gateway/bin/ng-gateway-bin`<br/>Docker: `/app/ng-gateway-bin`<br/>macOS: `#{libexec}/bin/ng-gateway-bin` | **是（主核心）** |
| **`ng-netd`** | 仅 Linux（`x86_64/aarch64-unknown-linux-gnu`） | 无 | `dbus`、`polkitd`/`polkit`（推荐）、`hostapd`/`dnsmasq`/`iw`/`iptables`（推荐，用于 AP 模式） | Linux: `/opt/ng-gateway/bin/ng-netd`（Docker/macOS 不包含） | **是（Linux 伴生）** |
| **`ng-iec61850-lint`** | Linux & macOS（工作站 / 电科院 / CI） | 无 | 纯静态/glibc 零额外运行库（内嵌 764 KiB SCL XSD + 256 KiB NSD XSD） | 独立 Release tarball、可选 `ng-iec61850-lint` `.deb`/`.rpm` 与 Homebrew Formula（装至 `/usr/bin/ng-iec61850-lint`） | **否（单独可选）** |
| **`ng-gateway-plugin-sdk`** | 跨平台（第三方插件作者） | 无 | 0 个私有 Workspace 依赖（`tonic` + `prost` + 可选 Linux `memfd` SHM） | `crates.io` + Buf Schema Registry (`proto/ng/gateway/plugin/v1/*.proto`) | **否（开发生态）** |

### 1.3 彻底废弃组件与现网清理对照清单

以下组件在现网中全部围绕“动态 `cdylib` 装载 + `libpcap` 抓包 + 自证式 UI/Cohort 哈希锁链”构建，重构时随 Stage 4–5（`S4.4` 退场 FFI/15 `.so` + `S5.4` 打包脚本清零）**物理删除、零残留**：

| # | 废弃组件 / 依赖 | 现网精确出处 | 废弃原因与替代方案 |
|---:|---|---|---|
| 1 | **15 个内置 `.so`/`.dylib`（10 驱动 + 4 插件 + 辅助产物）** | [`nfpm.deb.yaml.tmpl#L31-L34`](../../../deploy/linux/nfpm/nfpm.deb.yaml.tmpl#L31-L34)、[`nfpm.rpm.yaml.tmpl#L35-L38`](../../../deploy/linux/nfpm/nfpm.rpm.yaml.tmpl#L35-L38)、[`gateway.Dockerfile#L256-L258`](../../../deploy/docker/gateway.Dockerfile#L256-L258) | 14 个内置驱动/插件静态编译入 `ng-gateway-bin`；第三方外部扩展迁移至进程外 `.ngpkg`（gRPC-UDS + `memfd` SHM） |
| 2 | **`verify-builtin.sh` 与 `ng-plugin-build-manifest.json` / `.sha256`** | [`verify-builtin.sh#L1-L60`](../../../deploy/linux/scripts/runtime/verify-builtin.sh#L1-L60)、[`postinstall.sh#L15`](../../../deploy/linux/scripts/hooks/postinstall.sh#L15)、[`ng-gateway.service#L28`](../../../deploy/linux/systemd/ng-gateway.service#L28)、[`ng-gateway-installation.service#L14`](../../../deploy/linux/systemd/ng-gateway-installation.service#L14)、[`ng-gateway.rb.tmpl#L32-L87`](../../../deploy/homebrew/Formula/ng-gateway.rb.tmpl#L32-L87) | 无动态 `.so` 混版风险，单一 ELF/Mach-O 由操作系统包管理器（dpkg/rpm/OCI digest/Homebrew sha256）天然保证原子替换 |
| 3 | **`cohort` 目录、`--cohort-path-file` 与 `libexec/` 占位** | [`stage-rootfs.sh#L56-L69`](../../../deploy/linux/scripts/packaging/stage-rootfs.sh#L56-L69)、[`gateway.Dockerfile#L155-L169`](../../../deploy/docker/gateway.Dockerfile#L155-L169)、[`package-tarball.sh#L82-L90`](../../../deploy/homebrew/scripts/package-tarball.sh#L82-L90) | 极简 `cargo xtask package linux/macos` 直接按目标三元组装配单二进制，彻底淘汰 cohort 状态目录 |
| 4 | **`libpcap0.8-dev` 与 `libpcap0.8` 依赖** | [`gateway.Dockerfile#L88`](../../../deploy/docker/gateway.Dockerfile#L88) (`libpcap0.8-dev`)、[`gateway.Dockerfile#L248`](../../../deploy/docker/gateway.Dockerfile#L248) (`libpcap0.8`) | Linux GOOSE 切纯 Rust `AF_PACKET` + 内核 BPF 过滤（见 [文档 06 §4.3](06-drivers-protocols-and-grpc-uds-plugin-design.md#L3150-L3180)），Wire Tap 导出用纯 Rust `pcap-file 3.0` |
| 5 | **`sdk-reference-builder`、`systemd-verification` 与 `verify-ui`** | [`gateway.Dockerfile#L152,L172-L222`](../../../deploy/docker/gateway.Dockerfile#L152-L222)、[`stage-rootfs.sh#L38`](../../../deploy/linux/scripts/packaging/stage-rootfs.sh#L38) | 告别 C-ABI SDK 参照镜像与 UI 自证哈希校验；`xtask stage-ui` 取代旧 `verify-ui` |
| 6 | **离线脚本 `--privileged=true` 特权启动** | [`package-offline.sh#L206`](../../../deploy/docker/scripts/package-offline.sh#L206) | 容器以非特权 UID `10001` 运行；串口透传使用显式 `--device /dev/ttyUSB0:/dev/ttyUSB0` 替代全特权容器 |
| 7 | **Helm 40+ 个微配额键与配额告警规则** | [`values.yaml#L137-L380`](../../../deploy/helm/ng-gateway/values.yaml#L137-L380)、[`configmap.yaml#L20-L370`](../../../deploy/helm/ng-gateway/templates/configmap.yaml#L20-L370)、[`prometheusrule.yaml#L83-L148`](../../../deploy/helm/ng-gateway/templates/prometheusrule.yaml#L83-L148) | 收敛为 `limits.profile`（3 档预设）+ ≤12 个直觉运维硬上限 + 物理内存软熔断指标 |

---

## 2. 标准文件系统 FHS 目录权限与非 root 归属矩阵

### 2.1 系统服务账户、组与特权边界规划

Linux 原生安装（DEB/RPM 与产线黄金镜像）强制建立**双低权系统账户 + 单共享业务组**模型，将“业务暴露面”与“宿主机网络配置面”在 OS UID 级别物理切开：

| 账户 / 组 | 类型 | Shell / Home | 主组 / 附加组 | 持有 Linux Capabilities | 精确职责边界 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`ng-gateway`** (group) | 系统组 | — | — | — | 网关运行期文件与 `/run/ng-netd/api.sock` 访问授权组 |
| **`ng-gateway`** (user) | 系统用户 | `/usr/sbin/nologin` / `/var/lib/ng-gateway` | 主组 `ng-gateway`；附加组 **`dialout`** | **空（零特权）**；仅开启 L2 GOOSE 时经 drop-in 按需加 `CAP_NET_RAW` | 运行 `ng-gateway-bin`（Web/API/工业驱动/SQLite/加密）与 `ng-gateway-installation.service`；通过 `dialout` 访问 `/dev/ttyS*`/`/dev/ttyUSB*`；通过 `net.ipv4.ping_group_range` 无特权发送 ICMP Echo |
| **`ng-netd`** (user) | 系统用户 | `/usr/sbin/nologin` / `/nonexistent` | 主组 **`ng-gateway`**；无附加组 | **`CAP_NET_ADMIN`**（`CapabilityBoundingSet` + `AmbientCapabilities`） | 运行 Linux 伴生守护进程 `ng-netd`；经 polkit `50-ng-netd.rules` 调用 NetworkManager D-Bus 与启停 3 个 AP 单元；管理 `/var/lib/ng-gateway/ap/*`；绝不接触 SQLite、KEK 或业务数据 |

> **关键设计一致说明（为什么 `/run/ng-netd/api.sock` 属主锁定 `ng-netd:ng-gateway` 而非 `root:ng-gateway`）**：  
> `ng-netd.service` 以专有非 root 系统用户 `User=ng-netd`、`Group=ng-gateway`、`UMask=0007` 运行，配合 `RuntimeDirectory=ng-netd`（`0750 ng-netd:ng-gateway`）由进程自身创建 `/run/ng-netd/api.sock`（`0660 ng-netd:ng-gateway`），并依赖 `AmbientCapabilities=CAP_NET_ADMIN` 与 `/usr/share/polkit-1/rules.d/50-ng-netd.rules`（显式校验 `subject.user === "ng-netd"`）实现最小权限网络控制。若改以 `User=root` 运行，`root` 将直接绕过全部 polkit 规则（使 `50-ng-netd.rules` 形同虚设），且无法隔离宿主机任意文件的写权限。锁定 **`User=ng-netd` + `Group=ng-gateway` + `0660 ng-netd:ng-gateway`** 使本蓝图与 [文档 02 §2.7.1](02-architecture-simplification-and-netd-design.md#L700-L779)、[文档 08 §0.3](08-security-hardening-and-bug-remediation-design.md#L71-L76) 及红队审计报告 B 达到 **100% 字节级一致**。同时，`ng-netd` 在 `accept()` 入口对每个连接强验 `SO_PEERCRED`（`uid == ng-gateway` + `MainPID` + `/proc/<pid>/exe == /opt/ng-gateway/bin/ng-gateway-bin`），彻底阻止同 UID 的外部插件子进程连接该 socket。

### 2.2 Linux 宿主机 FHS 目录权限、读写方与 Landlock 隔离全景矩阵

| 路径 | 类型 | Owner:Group | Mode | `ng-gateway` 权限 | `ng-netd` 权限 | `hostapd` / `dnsmasq` 权限 | 外部插件 Landlock 策略 | Support Bundle `PathGuard` | 用途与说明 |
| :--- | :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `/opt/ng-gateway/` | dir | `root:root` | `0755` | `R/X` | `R/X` | `R/X` | 禁止（除系统库） | 忽略 | 只读安装包根目录 |
| `/opt/ng-gateway/bin/ng-gateway-bin` | file | `root:root` | `0755` | `R/X` | 校验路径 | — | 禁止 | 仅版本摘要 | 主网关单二进制（含 14 驱动 + 嵌入式 UI） |
| `/opt/ng-gateway/bin/ng-netd` | file | `root:root` | `0755` | — | `R/X` | — | 禁止 | 仅版本摘要 | Linux 宿主机网络管理伴生守护进程 |
| `/opt/ng-gateway/gateway.toml` | file | `root:root` | `0644` | `R` | — | — | 禁止 | 忽略 | 出厂配置模板（只读基准，供首次/脱敏初始化比对） |
| `/opt/ng-gateway/scripts/*` | file | `root:root` | `0755` | — | `R/X` | `R/X` | 禁止 | 忽略 | 运行时/AP/产线脚本（已删除 `verify-builtin.sh`） |
| `/etc/ng-gateway/` | dir | `root:ng-gateway` | `0750` | `R/X` | — | — | 禁止 | 忽略 | 管理员覆盖配置与公钥信任锚目录 |
| `/etc/ng-gateway/env` | file | `root:ng-gateway` | `0640` | `R` | — | — | **硬封死 (`EACCES`)** | **严禁采集** | systemd `EnvironmentFile` 可选环境变量覆盖 |
| `/etc/ng-gateway/trusted-keys/` | dir | `root:ng-gateway` | `0750` | `R/X` (`ReadOnlyPaths`) | — | — | **硬封死 (`EACCES`)** | 仅指纹列表 | `.ngpkg` 外部插件 Ed25519 公钥锚 (`*.pub`, `0644`) |
| `/etc/sysctl.d/99-ng-gateway-ping.conf` | file | `root:root` | `0644` | — | — | — | 禁止 | 忽略 | 开启 `net.ipv4.ping_group_range` 无特权 ICMP |
| `/usr/share/polkit-1/rules.d/50-ng-netd.rules` | file | `root:root` | `0644` | — | polkit 读取 | — | 禁止 | 忽略 | 仅授权 `ng-netd` 调 NM D-Bus 与 3 个 AP 单元 |
| `/var/lib/ng-gateway/` | dir | `ng-gateway:ng-gateway` | `0750` | `R/X`（WorkingDir） | `R/X`（穿越进入 `ap/`） | `R/X` | **根不可列** | 按白名单子目录 | 运行时工作根；保留组 `X` 供 `ng-netd` 穿越到 `ap/` |
| `/var/lib/ng-gateway/config/` | dir | `ng-gateway:ng-gateway` | `0750` | `R/X` (`ReadOnlyPaths`) | — | — | **硬封死 (`EACCES`)** | 脱敏后采集 | 活跃运行配置目录（运行期只读，禁止写穿） |
| `/var/lib/ng-gateway/config/gateway.toml` | file | `ng-gateway:ng-gateway` | `0640` | `R` | — | — | **硬封死 (`EACCES`)** | 脱敏后采集 | 活跃生产配置（告别旧 `root:root 0600` 致 `EACCES`） |
| `/var/lib/ng-gateway/data/` | dir | `ng-gateway:ng-gateway` | `0700` | `R/W` (`ReadWritePaths`) | — | — | **硬封死 (`EACCES`)** | **严禁原样采集** | SQLite 主库 `ng-gateway.db`、`*.db-wal`、`.installation.lock`、`.last-exit.json`、`ng-gateway.db.identity/bootstrap-admin.json` (`0600`) |
| `/var/lib/ng-gateway/data/state/` | dir | `ng-gateway:ng-gateway` | `0700` | `R/W` (`ReadWritePaths`) | — | — | 仅放行 `.../plugins/<id>/` | 仅统计字节数 | 独立易失状态目录：ThingsBoard `northward/thingsboard/app_<id>/mqtt_checkpoint.bin`、P2 断网缓冲 `store_forward/`、外部插件自治子目录 `plugins/<id>/` |
| `/var/lib/ng-gateway/secrets/` | dir | `ng-gateway:ng-gateway` | **`0700`** | `R/W` (`ReadWritePaths`) | — | — | **硬封死 (`EACCES`)** | **绝对红线禁采** | 密钥隔离根目录（`O_NOFOLLOW` + 权限/属主强验） |
| `/var/lib/ng-gateway/secrets/master.key` | file | `ng-gateway:ng-gateway` | **`0600`** | `R/W`（首次建/轮换） | — | — | **硬封死 (`EACCES`)** | **绝对红线禁采** | 全仓唯一 AES-256-GCM DB 字段加密 KEK KeyRing |
| `/var/lib/ng-gateway/secrets/signing.key` | file | `ng-gateway:ng-gateway` | **`0600`** | `R/W`（首次建） | — | — | **硬封死 (`EACCES`)** | **绝对红线禁采** | 独立 JWT 签名密钥（与 `master.key` 生命周期解耦） |
| `/var/lib/ng-gateway/pki/` | dir | `ng-gateway:ng-gateway` | `0700` | `R/W` (`ReadWritePaths`) | — | — | **硬封死 (`EACCES`)** | 仅公钥元数据 | `pki/web/`（自管 Web TLS CA/叶证书）、`pki/own/` & `pki/private/`（OPC UA Client/Server 证书与私钥） |
| `/var/lib/ng-gateway/certs/` | dir | `ng-gateway:ng-gateway` | `0700` | `R/W` (`ReadWritePaths`) | — | — | **硬封死 (`EACCES`)** | 仅公钥元数据 | 运维手动放置的 `provided` 模式 TLS 证书与私钥 |
| `/var/lib/ng-gateway/logs/` | dir | `ng-gateway:ng-gateway` | `0750` | `R/W` (`ReadWritePaths`) | — | — | **硬封死 (`EACCES`)** | 流式脱敏采集 | 按日/按体积轮转的结构化日志文件 |
| `/var/lib/ng-gateway/ap/` | dir | **`ng-netd:ng-gateway`** | **`0750`** | **无写权限（未入 `ReadWritePaths`）** | `R/W` (`ReadWritePaths`) | `R`（root 服务读） | **硬封死 (`EACCES`)** | **严禁采集 `hostapd.conf`** | AP 热点配置：`ap-env` (`0640`), `dnsmasq-ap.conf` (`0640`), `hostapd.conf` (**`0600 ng-netd:ng-gateway`**，含 WPA2 PSK) |
| `/var/lib/ng-gateway/drivers/custom/` | dir | `ng-gateway:ng-gateway` | `0750` | `R/W` (`ReadWritePaths`) | — | — | 禁止跨插件读写 | 仅清单摘要 | 用户上传的外部南向 `.ngpkg` 归档 |
| `/var/lib/ng-gateway/plugins/custom/` | dir | `ng-gateway:ng-gateway` | `0750` | `R/W` (`ReadWritePaths`) | — | — | 禁止跨插件读写 | 仅清单摘要 | 用户上传的外部北向 `.ngpkg` 归档 |
| `/var/lib/ng-gateway/plugins/extracted/` | dir | `ng-gateway:ng-gateway` | `0750` | `R/W` | — | — | **仅只读放行自身 `<plugin_id>/`** | 仅清单摘要 | 验签后解压的外部插件可执行镜像与 `ui-schema.json` |
| `/run/ng-gateway/` | dir | `ng-gateway:ng-gateway` | `0700` | `R/W` (`RuntimeDirectory`) | 读 PID（若启用） | — | **仅读写自身 `plugins/<inst>/`** | 忽略 | 主进程 PID 文件 + 外部插件按实例独占 `0700` UDS 目录 |
| `/run/ng-netd/` | dir | **`ng-netd:ng-gateway`** | `0750` | `X`（仅连 `api.sock`） | `R/W` (`RuntimeDirectory`) | — | **硬封死 (`EACCES`)** | 忽略 | 承载 `/run/ng-netd/api.sock`（`0660 ng-netd:ng-gateway`） |

### 2.3 容器环境（Docker / Kubernetes）统一目录与 UID 映射

容器化环境**不运行 `ng-netd`、不运行 `hostapd`/`dnsmasq`**，全部服务以固定不可变非特权身份 **`UID 10001 : GID 10001` (`ng-gateway`)** 运行于 `WORKDIR /app`：

| 容器内路径 | 权限 / 属主 | 挂载属性（生产强制） | 对应 Linux 宿主机路径 | 丢失后果警告 |
| :--- | :---: | :--- | :--- | :--- |
| `/app/ng-gateway-bin` | `0755 root:root` | 镜像只读层 | `/opt/ng-gateway/bin/ng-gateway-bin` | 随镜像不可变替换 |
| `/app/ui/` | `0755 root:root` | 镜像只读层 | 内嵌于二进制 (`ui-embedded`) | 随镜像不可变替换 |
| `/app/config/` | `0750 10001:10001` | 持久化卷或只读 ConfigMap 挂载 `gateway.toml` | `/var/lib/ng-gateway/config/` | 丢失将回退镜像默认配置 |
| `/app/data/`（含 `/app/data/state/`） | `0700 10001:10001` | **强制持久化卷（RWO PVC / Named Volume）** | `/var/lib/ng-gateway/data/` | 丢失全量拓扑、用户、历史快照与 Checkpoint |
| **`/app/secrets/`** | **`0700 10001:10001`** | **强制独立持久化卷或只读 K8s Secret（严禁落入临时容器层！）** | `/var/lib/ng-gateway/secrets/` | **容器重建即永久丧失 `master.key`，触发 `exit 78` 阻断启动，全库加密凭证无法解密！** |
| `/app/pki/` | `0700 10001:10001` | **强制持久化卷**（启用 `managed` TLS 或 OPC UA 安全通道时必挂） | `/var/lib/ng-gateway/pki/` | 丢失后客户端信任的 CA / OPC UA 证书将重新生成导致断链 |
| `/app/certs/` | `0700 10001:10001` | 可选只读 Secret / 卷挂载（`provided` TLS 证书） | `/var/lib/ng-gateway/certs/` | — |
| `/app/logs/` | `0750 10001:10001` | 可选持久化卷或 `emptyDir`（容器推荐同时输出 stdout JSON） | `/var/lib/ng-gateway/logs/` | — |
| `/app/drivers/custom/` & `/app/plugins/custom/` | `0750 10001:10001` | 持久化卷（使用外部 `.ngpkg` 插件时必挂） | `/var/lib/ng-gateway/{drivers,plugins}/custom/` | 丢失已安装的第三方 `.ngpkg` 扩展 |

---

## 3. Linux DEB / RPM（`nfpm`）与 systemd 完整生产配置蓝图

### 3.1 打包编排脚本（`stage-rootfs.sh` 与 `package.sh`）关键改造对照

对照现网 [`stage-rootfs.sh#L38-L90`](../../../deploy/linux/scripts/packaging/stage-rootfs.sh#L38-L90) 与 [`package.sh#L56-L106`](../../../deploy/linux/scripts/packaging/package.sh#L56-L106)，在 Stage 4 (`S4.4`) 静态化合流并在 Stage 5 (`S5.4`) 打包交付时做以下手术级简化：

1. **彻底移除旧动态库与自证链路**：删除 `cargo xtask verify-ui`、`--cohort-path-file`、`cargo xtask package stage --cohort ...`、[`verify-builtin.sh`](../../../deploy/linux/scripts/runtime/verify-builtin.sh#L1-L60) 调用（现网 `stage-rootfs.sh#L66`、`package.sh#L74`）以及空的 `drivers/builtin/`、`plugins/builtin/`、`libexec/` 目录；
2. **双主程序静态装配**：调用 `cargo xtask stage-ui` 产出嵌入式 UI 资源，单次执行 `cargo build --locked --release --target "${TARGET_TRIPLE}" -p ng-gateway-bin --features ui-embedded -p ng-netd`（严格遵守 `-j 2` 本地构建预算），将 `ng-gateway-bin` 与 `ng-netd` 共同以 `0755` 装配进 `${ROOTFS_DIR}/opt/ng-gateway/bin/`；
3. **新增安全基建资产装配**：在 `${ROOTFS_DIR}/opt/ng-gateway/` 同步装配：
   - `systemd/ng-gateway.service`、`systemd/ng-gateway-installation.service`、`systemd/ng-netd.service` 及 AP/首启单元（`ng-gateway-{ap-bootstrap,ap-setup,hostapd,dnsmasq,ap-auto,first-boot}.service`）；
   - `polkit/50-ng-netd.rules`；
   - `sysctl/99-ng-gateway-ping.conf`；
   - `scripts/` 仅保留 8 个有效运行脚本（`_common.sh`, `initialize-config.sh`, `init-network.sh`, `ap-setup.sh`, `ap-teardown.sh`, `ap-auto-provision.sh`, `first-boot-resize.sh`, `verify-image.sh`，永久剔除 `verify-builtin.sh`）；
4. **`ng-iec61850-lint` 独立工具包构建**：作为独立命令 `cargo xtask package iec61850-lint --target "${TARGET_TRIPLE}"` 产出独立包 `ng-iec61850-lint_${VERSION}_${ARCH}.{deb,rpm}` 与单文件压缩包 `ng-iec61850-lint-v${VERSION}-${TARGET_TRIPLE}.tar.gz`，仅安装 `/usr/bin/ng-iec61850-lint`，与边缘运行时 `ng-gateway` 包完全解耦。

### 3.2 权威终版 `nfpm.deb.yaml.tmpl` 与 `nfpm.rpm.yaml.tmpl`

#### A. 新版 `deploy/linux/nfpm/nfpm.deb.yaml.tmpl`（对照现网 [`nfpm.deb.yaml.tmpl#L1-L54`](../../../deploy/linux/nfpm/nfpm.deb.yaml.tmpl#L1-L54)）

```yaml
name: ng-gateway
arch: {{DEB_ARCH}}
platform: linux
version: {{PKG_VERSION}}
section: net
priority: optional
maintainer: "NG Gateway CI <ci@users.noreply.github.com>"
description: "High-throughput industrial IoT edge gateway (static runtime + ng-netd companion)"
homepage: "https://github.com/shiyuecamus/ng-gateway"
license: "Apache-2.0"

# Runtime dependencies:
# - Zero libpcap0.8 dependency (Linux GOOSE uses pure-Rust AF_PACKET + BPF).
# - Zero built-in .so modules (all 14 drivers/plugins are statically linked into ng-gateway-bin).
depends:
  - adduser
  - ca-certificates
  - passwd
  - util-linux
recommends:
  - polkitd
  - network-manager
  - hostapd
  - dnsmasq-base
  - iw
  - iptables
suggests:
  - ng-iec61850-lint

contents:
  # Core statically-linked host binary + Linux network companion daemon
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/bin/ng-gateway-bin
    dst: /opt/ng-gateway/bin/ng-gateway-bin
    file_info:
      mode: 0755
      owner: root
      group: root
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/bin/ng-netd
    dst: /opt/ng-gateway/bin/ng-netd
    file_info:
      mode: 0755
      owner: root
      group: root

  # Read-only factory stock configuration template (active file lives at /var/lib/ng-gateway/config/gateway.toml)
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/gateway.toml
    dst: /opt/ng-gateway/gateway.toml
    file_info:
      mode: 0644
      owner: root
      group: root

  # Managed systemd unit files (direct package ownership ensures clean upgrades & removal)
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/systemd/ng-gateway.service
    dst: /lib/systemd/system/ng-gateway.service
    file_info:
      mode: 0644
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/systemd/ng-gateway-installation.service
    dst: /lib/systemd/system/ng-gateway-installation.service
    file_info:
      mode: 0644
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/systemd/ng-netd.service
    dst: /lib/systemd/system/ng-netd.service
    file_info:
      mode: 0644

  # Least-privilege polkit rule for ng-netd + unprivileged ICMP ping sysctl
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/polkit/50-ng-netd.rules
    dst: /usr/share/polkit-1/rules.d/50-ng-netd.rules
    file_info:
      mode: 0644
      owner: root
      group: root
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/sysctl/99-ng-gateway-ping.conf
    dst: /etc/sysctl.d/99-ng-gateway-ping.conf
    file_info:
      mode: 0644
      owner: root
      group: root

  # Auxiliary runtime & AP hotspot templates/scripts (init-network.sh deploys AP units on Wi-Fi hardware)
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/systemd/*
    dst: /opt/ng-gateway/systemd/
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/scripts/*
    dst: /opt/ng-gateway/scripts/

  # NOTE: /etc/ng-gateway and /var/lib/ng-gateway are intentionally created & chowned in postinstall.sh
  # (never via `type: dir` here) so dpkg does not claim ownership of /opt or /etc during purge.

scripts:
  postinstall: {{POSTINSTALL}}
  preremove: {{PREREMOVE}}
  postremove: {{POSTREMOVE}}
```

#### B. 新版 `deploy/linux/nfpm/nfpm.rpm.yaml.tmpl`（对照现网 [`nfpm.rpm.yaml.tmpl#L1-L64`](../../../deploy/linux/nfpm/nfpm.rpm.yaml.tmpl#L1-L64)）

```yaml
name: ng-gateway
arch: {{RPM_ARCH}}
platform: linux
version: {{PKG_VERSION}}
release: "1"
maintainer: "NG Gateway CI <ci@users.noreply.github.com>"
description: "High-throughput industrial IoT edge gateway (static runtime + ng-netd companion)"
homepage: "https://github.com/shiyuecamus/ng-gateway"
license: "Apache-2.0"

# Runtime dependencies (RHEL/Rocky/Fedora/openEuler baseline; zero libpcap dependency).
depends:
  - bash
  - ca-certificates
  - shadow-utils
  - systemd
  - util-linux
recommends:
  - polkit
  - NetworkManager
  - hostapd
  - dnsmasq
  - iw
  - iptables
suggests:
  - ng-iec61850-lint

contents:
  # Core statically-linked host binary + Linux network companion daemon
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/bin/ng-gateway-bin
    dst: /opt/ng-gateway/bin/ng-gateway-bin
    file_info:
      mode: 0755
      owner: root
      group: root
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/bin/ng-netd
    dst: /opt/ng-gateway/bin/ng-netd
    file_info:
      mode: 0755
      owner: root
      group: root

  # Read-only factory stock configuration template
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/gateway.toml
    dst: /opt/ng-gateway/gateway.toml
    file_info:
      mode: 0644
      owner: root
      group: root

  # Managed systemd unit files (/usr/lib/systemd/system on RPM distros)
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/systemd/ng-gateway.service
    dst: /usr/lib/systemd/system/ng-gateway.service
    file_info:
      mode: 0644
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/systemd/ng-gateway-installation.service
    dst: /usr/lib/systemd/system/ng-gateway-installation.service
    file_info:
      mode: 0644
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/systemd/ng-netd.service
    dst: /usr/lib/systemd/system/ng-netd.service
    file_info:
      mode: 0644

  # Least-privilege polkit rule for ng-netd + unprivileged ICMP ping sysctl
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/polkit/50-ng-netd.rules
    dst: /usr/share/polkit-1/rules.d/50-ng-netd.rules
    file_info:
      mode: 0644
      owner: root
      group: root
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/sysctl/99-ng-gateway-ping.conf
    dst: /etc/sysctl.d/99-ng-gateway-ping.conf
    file_info:
      mode: 0644
      owner: root
      group: root

  # Auxiliary runtime & AP hotspot templates/scripts
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/systemd/*
    dst: /opt/ng-gateway/systemd/
  - src: {{ROOTFS_DIR}}/opt/ng-gateway/scripts/*
    dst: /opt/ng-gateway/scripts/

scripts:
  preinstall: {{RPM_PREINSTALL}}
  preremove: {{PREREMOVE}}
  postremove: {{POSTREMOVE}}

rpm:
  scripts:
    posttrans: {{POSTINSTALL}}
```

### 3.3 权威终版 `postinstall.sh`、`preremove.sh`、`postremove.sh` 与 `initialize-config.sh`

#### A. 新版 `deploy/linux/scripts/hooks/postinstall.sh`（对照现网 [`postinstall.sh#L1-L211`](../../../deploy/linux/scripts/hooks/postinstall.sh#L1-L211)）

```bash
#!/usr/bin/env bash
set -euo pipefail
umask 027

# postinstall.sh
#
# Prepares least-privilege system accounts, FHS runtime directories, root->ng-gateway
# ownership migration on in-place upgrades, default config, sysctl, and systemd units.
# Shared by both `.deb` (postinst) and `.rpm` (posttrans) packages via nfpm.
#
# Scope note:
# - Preserves existing data/secrets/pki/config on upgrade and migrates ownership safely.
# - Intentionally excludes automated pre-upgrade SQLite VACUUM INTO backup and systemd
#   auto-rollback choreography (per project scope decision).

runtime_dir="/var/lib/ng-gateway"
config_dir="/etc/ng-gateway"
active_config="${runtime_dir}/config/gateway.toml"
opt_dir="/opt/ng-gateway"
systemd_dir="/lib/systemd/system"

if [[ -d /usr/lib/systemd/system ]]; then
  systemd_dir="/usr/lib/systemd/system"
fi

# ─── 1. Idempotently provision least-privilege system accounts & dialout membership ───

if ! getent group ng-gateway >/dev/null 2>&1; then
  groupadd --system ng-gateway
fi

if ! id -u ng-gateway >/dev/null 2>&1; then
  useradd --system \
    --gid ng-gateway \
    --home-dir "${runtime_dir}" \
    --no-create-home \
    --shell /usr/sbin/nologin \
    --comment "NG Gateway unprivileged service account" \
    ng-gateway
fi

# Grant RS-485/RS-232 serial port access (/dev/ttyS*, /dev/ttyUSB*, /dev/ttyACM*).
if getent group dialout >/dev/null 2>&1; then
  usermod -aG dialout ng-gateway
fi

if ! id -u ng-netd >/dev/null 2>&1; then
  useradd --system \
    --gid ng-gateway \
    --home-dir /nonexistent \
    --no-create-home \
    --shell /usr/sbin/nologin \
    --comment "NG Gateway network companion daemon (ng-netd)" \
    ng-netd
fi

# ─── 2. Reject symlink tampering on top-level state directories ───

for guarded in "${runtime_dir}" "${config_dir}"; do
  if [[ -L "${guarded}" ]]; then
    echo "[postinstall] Refusing to operate on symbolic link: ${guarded}" >&2
    exit 1
  fi
done

# ─── 3. Create FHS directory tree with least-privilege modes ───

install -d -m 0750 -o ng-gateway -g ng-gateway "${runtime_dir}"
install -d -m 0750 -o root -g ng-gateway "${config_dir}" "${config_dir}/trusted-keys"

install -d -m 0700 -o ng-gateway -g ng-gateway \
  "${runtime_dir}/data" \
  "${runtime_dir}/data/state" \
  "${runtime_dir}/secrets" \
  "${runtime_dir}/certs" \
  "${runtime_dir}/pki" \
  "${runtime_dir}/pki/web" \
  "${runtime_dir}/pki/own" \
  "${runtime_dir}/pki/private"

install -d -m 0750 -o ng-gateway -g ng-gateway \
  "${runtime_dir}/config" \
  "${runtime_dir}/logs" \
  "${runtime_dir}/drivers" \
  "${runtime_dir}/drivers/custom" \
  "${runtime_dir}/plugins" \
  "${runtime_dir}/plugins/custom" \
  "${runtime_dir}/plugins/extracted"

install -d -m 0750 -o ng-netd -g ng-gateway "${runtime_dir}/ap"

# ─── 4. Clean up obsolete legacy builtin symlinks from pre-static versions ───
# Built-in drivers/plugins are now statically linked into ng-gateway-bin.
for kind in drivers plugins; do
  legacy_link="${runtime_dir}/${kind}/builtin"
  if [[ -L "${legacy_link}" ]]; then
    rm -f -- "${legacy_link}"
  fi
done

# ─── 5. In-place upgrade migration: root -> ng-gateway / ng-netd ownership ───
# Uses `-h` (no dereference) + regular directory guard to prevent symlink-following chown attacks.
migrate_tree_owner() {
  local dir="$1" owner="$2" group="$3"
  [[ -d "${dir}" && ! -L "${dir}" ]] || return 0
  # Reject any symlinks inside sensitive trees before recursive chown.
  if [[ -n "$(find "${dir}" -type l -print -quit 2>/dev/null)" ]]; then
    echo "[postinstall] Unexpected symbolic link inside ${dir}; aborting ownership migration." >&2
    exit 1
  fi
  chown -hR "${owner}:${group}" -- "${dir}"
}

for gw_dir in data secrets certs pki logs config drivers/custom plugins/custom plugins/extracted; do
  migrate_tree_owner "${runtime_dir}/${gw_dir}" ng-gateway ng-gateway
done
migrate_tree_owner "${runtime_dir}/ap" ng-netd ng-gateway

# Re-assert strict modes on secret & AP credential files after ownership migration.
chmod 0700 "${runtime_dir}/data" "${runtime_dir}/data/state" "${runtime_dir}/secrets" \
  "${runtime_dir}/certs" "${runtime_dir}/pki" "${runtime_dir}/pki/web" \
  "${runtime_dir}/pki/own" "${runtime_dir}/pki/private"
for secret_file in "${runtime_dir}/secrets/master.key" "${runtime_dir}/secrets/signing.key" \
  "${runtime_dir}/data/ng-gateway.db.identity/bootstrap-admin.json"; do
  if [[ -f "${secret_file}" && ! -L "${secret_file}" ]]; then
    chmod 0600 "${secret_file}"
  fi
done
if [[ -f "${runtime_dir}/ap/hostapd.conf" && ! -L "${runtime_dir}/ap/hostapd.conf" ]]; then
  chmod 0600 "${runtime_dir}/ap/hostapd.conf"
fi
for ap_pub in "${runtime_dir}/ap/ap-env" "${runtime_dir}/ap/dnsmasq-ap.conf"; do
  if [[ -f "${ap_pub}" && ! -L "${ap_pub}" ]]; then
    chmod 0640 "${ap_pub}"
  fi
done

# ─── 6. Authorize first empty-DB initialization ONLY on truly fresh installs ───
# Never re-arm initialization when a previously installed database is missing!
if [[ ! -e "${active_config}" && ! -L "${active_config}" &&
      ! -e "${config_dir}/gateway.toml" && ! -L "${config_dir}/gateway.toml" &&
      ! -e "${config_dir}/env" && ! -e "${runtime_dir}/data/ng-gateway.db" &&
      ! -L "${runtime_dir}/data/ng-gateway.db" ]]; then
  install -m 0600 -o ng-gateway -g ng-gateway /dev/null "${runtime_dir}/.installation-pending"
fi

# Publish active gateway.toml owned by ng-gateway:ng-gateway (0640).
bash "${opt_dir}/scripts/initialize-config.sh" "${runtime_dir}/config" \
  "${config_dir}/gateway.toml" "${opt_dir}/gateway.toml"

# Create optional environment override file readable by ng-gateway group.
if [[ ! -e "${config_dir}/env" && ! -L "${config_dir}/env" ]]; then
  {
    printf "%s\n" "# NG Gateway environment overrides (optional)"
    printf "%s\n" "# Example: NG__LIMITS__PROFILE=standard"
    printf "%s\n" "# Example: NG__SECURITY__MASTER_KEY_FILE=/var/lib/ng-gateway/secrets/master.key"
    printf "%s\n" ""
  } > "${config_dir}/env"
fi
if [[ -f "${config_dir}/env" && ! -L "${config_dir}/env" ]]; then
  chown root:ng-gateway "${config_dir}/env"
  chmod 0640 "${config_dir}/env"
fi

# ─── 7. Detect live vs offline (chroot golden-image build) systemd mode ───

systemd_mode=none
if command -v systemctl >/dev/null 2>&1; then
  systemd_mode=offline
  if [[ -d /run/systemd/system ]] && command -v systemd-detect-virt >/dev/null 2>&1; then
    detection=0
    systemd-detect-virt --quiet --chroot 2>/dev/null || detection=$?
    if [[ "$detection" -eq 1 ]]; then
      systemd_mode=live
    fi
  fi
fi

# Package installation on an already-provisioned host marks first-boot complete;
# golden-sanitize.sh clears this marker before factory imaging.
if [[ ! -f "${runtime_dir}/.first-boot-done" ]]; then
  date -Iseconds > "${runtime_dir}/.first-boot-done"
  chown root:ng-gateway "${runtime_dir}/.first-boot-done"
  chmod 0644 "${runtime_dir}/.first-boot-done"
fi

factory_unit="ng-gateway-first-boot.service"
ap_unit="ng-gateway-ap-bootstrap.service"
ap_pending="${runtime_dir}/.ap-bootstrap-pending"
init_script="${opt_dir}/scripts/init-network.sh"

if [[ "$systemd_mode" != none ]]; then
  install -m 0644 "${opt_dir}/systemd/${ap_unit}" "${systemd_dir}/${ap_unit}"
  if [[ -f "${opt_dir}/systemd/${factory_unit}" ]]; then
    install -m 0644 "${opt_dir}/systemd/${factory_unit}" "${systemd_dir}/${factory_unit}"
    if [[ "$systemd_mode" == offline ]]; then
      systemctl --root=/ enable "${factory_unit}"
    fi
  fi
fi

if [[ "$systemd_mode" == live ]]; then
  # Apply unprivileged ICMP ping sysctl immediately without requiring reboot.
  if [[ -x /lib/systemd/systemd-sysctl ]]; then
    /lib/systemd/systemd-sysctl /etc/sysctl.d/99-ng-gateway-ping.conf 2>/dev/null || true
  elif command -v sysctl >/dev/null 2>&1; then
    sysctl --system >/dev/null 2>&1 || true
  fi

  if ! systemctl daemon-reload; then
    echo "[postinstall] systemctl daemon-reload failed." >&2
    exit 1
  fi

  if [[ -f "${opt_dir}/systemd/${factory_unit}" ]]; then
    systemctl reenable "${factory_unit}" 2>/dev/null || systemctl enable "${factory_unit}" 2>/dev/null ||
      echo "[postinstall] WARN: Could not enable ${factory_unit}." >&2
  fi

  # Initialize wireless AP if present (non-fatal on wired-only industrial boxes).
  if [[ -f "${init_script}" ]]; then
    ap_command=(bash "${init_script}")
    if [[ -f "${ap_pending}" ]]; then
      ap_command=(systemctl start "${ap_unit}")
    fi
    if ! "${ap_command[@]}"; then
      echo "[postinstall] WARN: Network initialization had issues. See: ${init_script}" >&2
    fi
  fi

  # Enable and start ng-netd companion daemon if D-Bus is available (non-fatal on minimal hosts).
  if systemctl enable ng-netd.service >/dev/null 2>&1; then
    if ! systemctl restart ng-netd.service; then
      echo "[postinstall] WARN: ng-netd.service failed to start; gateway will run with host network UI degraded." >&2
    fi
  fi

  # Enable and start the main least-privilege gateway (auto-triggers ng-gateway-installation.service if armed).
  if ! systemctl enable ng-gateway.service || ! systemctl restart ng-gateway.service; then
    echo "[postinstall] Gateway service activation failed." >&2
    exit 1
  fi
  activation="ng-netd and ng-gateway are enabled and started. Check /health/ready for runtime readiness."
else
  activation="Services enabled for first boot on the target system."
  if [[ -f "${init_script}" ]]; then
    touch -- "${ap_pending}"
    echo "[postinstall] AP initialization deferred to the booted target."
  fi
  if [[ "$systemd_mode" == offline ]]; then
    if [[ -f "${ap_pending}" ]] && ! systemctl --root=/ enable "${ap_unit}"; then
      echo "[postinstall] Could not enable deferred AP initialization." >&2
      exit 1
    fi
    if ! systemctl --root=/ enable ng-netd.service; then
      echo "[postinstall] Could not enable ng-netd.service in the offline root." >&2
      exit 1
    fi
    if ! systemctl --root=/ enable ng-gateway.service; then
      echo "[postinstall] Could not enable ng-gateway.service in the offline root." >&2
      exit 1
    fi
  fi
fi

# Determine active health check URL hint from gateway.toml TLS mode.
tls_mode="$(awk -F= '/^\[web\.tls\]/{s=1;next} /^\[/{s=0} s && $1 ~ /^[[:space:]]*mode[[:space:]]*$/{gsub(/[[:space:]"#].*/,"",$2); print $2; exit}' "${active_config}" 2>/dev/null || echo "managed")"
if [[ "${tls_mode}" == "disabled" ]]; then
  health_hint="curl -fsS http://127.0.0.1:8978/health/ready"
  web_hint="http://127.0.0.1:8978/"
else
  health_hint="curl -kfsS https://127.0.0.1:8979/health/ready  # plaintext 8978 is closed by default when TLS is active"
  web_hint="https://127.0.0.1:8979/"
fi

cat <<EOF

============================================================
NG Gateway package configuration complete (non-root mode)
============================================================

Service activation:
  ${activation}

Service accounts:
  - Main gateway:   ng-gateway:ng-gateway (SupplementaryGroups: dialout)
  - Network daemon: ng-netd:ng-gateway    (CAP_NET_ADMIN + polkit)

Runtime directory & critical paths:
  - Active config:  ${active_config}
  - Env overrides:  ${config_dir}/env
  - SQLite & state: ${runtime_dir}/data (and data/state)
  - Master secrets: ${runtime_dir}/secrets (0700; BACK UP master.key!)
  - PKI / certs:    ${runtime_dir}/pki, ${runtime_dir}/certs
  - External pkgs:  ${runtime_dir}/drivers/custom, ${runtime_dir}/plugins/custom

Health check & Web access:
  - Health: ${health_hint}
  - Web UI: ${web_hint}

First administrator sign-in:
  - One-time credentials are written to:
    ${runtime_dir}/data/ng-gateway.db.identity/bootstrap-admin.json (0600 ng-gateway)

============================================================

EOF

exit 0
```

#### B. 新版 `deploy/linux/scripts/hooks/preremove.sh`（对照现网 [`preremove.sh#L1-L142`](../../../deploy/linux/scripts/hooks/preremove.sh#L1-L142)）

```bash
#!/usr/bin/env bash
set -euo pipefail

# preremove.sh
#
# Stops ng-gateway and ng-netd cleanly before upgrade or removal, cleans up runtime
# sockets, and removes auxiliary deployed units on final package uninstall.

action="${1:-}"
if [[ "$action" =~ ^0*[1-9][0-9]*$ ]]; then
  # RPM preun with remaining package count > 0 (upgrade): handled by new package preinstall --stop-gateway.
  exit 0
fi
case "$action" in
  remove|0) remove_resources=true ;;
  upgrade|failed-upgrade|deconfigure|--stop-gateway) remove_resources=false ;;
  *)
    echo "[preremove] Unsupported action: ${action:-<missing>}" >&2
    exit 1
    ;;
esac

config_dir="/etc/ng-gateway"
gateway_unit="ng-gateway.service"
netd_unit="ng-netd.service"

live_systemd=false
if command -v systemctl >/dev/null 2>&1 && [[ -d /run/systemd/system ]] &&
  command -v systemd-detect-virt >/dev/null 2>&1; then
  detection=0
  systemd-detect-virt --quiet --chroot 2>/dev/null || detection=$?
  if [[ "$detection" -eq 1 ]]; then
    live_systemd=true
  fi
fi

stop_and_confirm() {
  local unit="$1" required="$2" state
  if ! state="$(systemctl show --property=ActiveState --value "$unit" 2>/dev/null)"; then
    [[ "$required" == true ]] && { echo "[preremove] Could not read ${unit} state." >&2; exit 1; }
    return 0
  fi
  case "$state" in
    inactive|deactivating|"") return 0 ;;
    *)
      if ! systemctl stop "$unit"; then
        [[ "$required" == true ]] && { echo "[preremove] Failed to stop ${unit}." >&2; exit 1; }
        return 0
      fi
      if [[ "$required" == true ]]; then
        state="$(systemctl show --property=ActiveState --value "$unit" 2>/dev/null || echo unknown)"
        if [[ "$state" != "inactive" ]]; then
          echo "[preremove] ${unit} did not reach inactive state (got: ${state})." >&2
          exit 1
        fi
      fi
      ;;
  esac
}

# Stop main gateway first (drains channels, plugins, SQLite WAL), then stop ng-netd.
if [[ "$live_systemd" == true ]]; then
  stop_and_confirm "$gateway_unit" true
  stop_and_confirm "$netd_unit" false
fi

# Remove stale UDS sockets on both upgrade and final removal.
rm -f -- /run/ng-netd/api.sock 2>/dev/null || true
rm -rf -- /run/ng-gateway 2>/dev/null || true

if [[ "$remove_resources" == false ]]; then
  exit 0
fi

if command -v systemctl >/dev/null 2>&1; then
  ap_units=(
    ng-gateway-ap-bootstrap.service
    ng-gateway-dnsmasq.service
    ng-gateway-hostapd.service
    ng-gateway-ap-setup.service
    ng-gateway-ap-auto.service
    ng-gateway-first-boot.service
  )
  if [[ "$live_systemd" == true ]]; then
    for unit in "${ap_units[@]}"; do
      systemctl stop "$unit" >/dev/null 2>&1 || true
      systemctl disable "$unit" >/dev/null 2>&1 || true
    done
    systemctl disable "$netd_unit" >/dev/null 2>&1 || true
    systemctl disable "$gateway_unit" >/dev/null 2>&1 || true
  else
    for unit in "${ap_units[@]}" "$netd_unit" "$gateway_unit"; do
      systemctl --root=/ disable "$unit" >/dev/null 2>&1 || true
    done
  fi

  # Remove auxiliary AP/first-boot unit files copied outside nfpm ownership.
  # (ng-gateway.service, ng-gateway-installation.service, ng-netd.service, 50-ng-netd.rules,
  # and 99-ng-gateway-ping.conf are directly owned and removed by dpkg/rpm.)
  for unit in "${ap_units[@]}"; do
    rm -f "/lib/systemd/system/${unit}" "/usr/lib/systemd/system/${unit}" 2>/dev/null || true
  done

  if [[ "$live_systemd" == true ]]; then
    for svc in dnsmasq.service hostapd.service; do
      if systemctl is-masked "$svc" 2>/dev/null | grep -q masked; then
        systemctl unmask "$svc" 2>/dev/null || true
        echo "[preremove] Unmasked ${svc}"
      fi
    done
    systemctl daemon-reload >/dev/null 2>&1 || true
  fi
fi

# Clean auto-generated AP runtime files; preserve data/secrets/pki/config until purge.
for f in ap-env hostapd.conf dnsmasq-ap.conf; do
  rm -f -- "/var/lib/ng-gateway/ap/${f}" 2>/dev/null || true
done
rm -f -- /var/lib/ng-gateway/.ap-bootstrap-pending
rmdir -- /run/ng-netd 2>/dev/null || true

cat <<EOF

[preremove] Pre-removal cleanup finished.
[preremove] Preserved (use 'dpkg -P ng-gateway' or 'apt purge ng-gateway' to remove):
  - /var/lib/ng-gateway/config/gateway.toml  (active user configuration)
  - /var/lib/ng-gateway/secrets/             (master.key & signing.key — BACK UP BEFORE PURGE!)
  - /var/lib/ng-gateway/data/                (SQLite database & runtime state)
  - /var/lib/ng-gateway/pki/                 (TLS & OPC UA certificates)
  - ${config_dir}/env                        (environment overrides)

EOF

exit 0
```

> **`postremove.sh` 说明**：[`postremove.sh#L1-L43`](../../../deploy/linux/scripts/hooks/postremove.sh#L1-L43) 在 `purge` 分支中删除 `/etc/ng-gateway`、`/var/lib/ng-gateway` 与 `/var/log/ng-gateway`；遵循 Debian Policy，系统账户 `ng-gateway` 与 `ng-netd` 在 `purge` 后默认保留并锁定（不自动 `userdel`，防止遗留文件 UID 悬空冲突）。

#### C. 新版 `deploy/linux/scripts/runtime/initialize-config.sh`（对照现网 [`initialize-config.sh#L1-L34`](../../../deploy/linux/scripts/runtime/initialize-config.sh#L1-L34)）

解决现网以 `root:root 0600` 落盘导致 `User=ng-gateway` 启动必报 `EACCES` 的 P0 故障：

```bash
#!/usr/bin/env bash
set -euo pipefail
umask 027

[[ $# == 3 ]] || { echo "Usage: initialize-config.sh DIRECTORY LEGACY_TOML TEMPLATE" >&2; exit 2; }
config_dir="$1"
legacy="$2"
template="$3"
active="${config_dir}/gateway.toml"

[[ ! -L "$config_dir" ]] || { echo "Gateway configuration directory is a symbolic link" >&2; exit 1; }
mkdir -p -- "$config_dir"

owner_user="root"
owner_group="root"
if id -u ng-gateway >/dev/null 2>&1 && getent group ng-gateway >/dev/null 2>&1; then
  owner_user="ng-gateway"
  owner_group="ng-gateway"
fi

chown "${owner_user}:${owner_group}" -- "$config_dir"
chmod 0750 -- "$config_dir"

if [[ ! -e "$active" && ! -L "$active" ]]; then
  source="$template"
  if [[ -e "$legacy" || -L "$legacy" ]]; then
    source="$legacy"
  fi
  [[ -f "$source" ]] || { echo "Gateway configuration source is unavailable" >&2; exit 1; }
  candidate="$(mktemp "${config_dir}/.gateway-toml.XXXXXXXX")"
  trap 'rm -f -- "$candidate"' EXIT
  cat -- "$source" > "$candidate"
  chown "${owner_user}:${owner_group}" -- "$candidate"
  chmod 0640 -- "$candidate"
  sync -- "$candidate"
  # Atomic no-clobber publish: a concurrent installer that already published wins.
  mv -nT -- "$candidate" "$active"
fi

[[ -f "$active" && ! -L "$active" ]] || {
  echo "Gateway configuration must be a regular file" >&2
  exit 1
}
chown "${owner_user}:${owner_group}" -- "$active"
chmod 0640 -- "$active"
sync -- "$active" "$config_dir" "$(dirname -- "$config_dir")"
```

### 3.4 权威终版 systemd 单元、sysctl 与 polkit 规则完整文件文本

以下 5 份配置文件为全平台 Linux 发行版唯一权威真源，与 [文档 02 §2.7](02-architecture-simplification-and-netd-design.md#L700-L925)、[文档 06 §5.2](06-drivers-protocols-and-grpc-uds-plugin-design.md#L3305-L3335)、[文档 08](08-security-hardening-and-bug-remediation-design.md#L59-L80) 和 [文档 10 §2.5](10-admission-quota-retirement-and-lifecycle-design.md#L670-L710) 100% 字节级一致：

#### ① `deploy/linux/systemd/ng-gateway.service`（对照现网 [`ng-gateway.service#L1-L48`](../../../deploy/linux/systemd/ng-gateway.service#L1-L48)）

```ini
[Unit]
Description=NG Gateway (Industrial IoT Edge Gateway)
After=network-online.target ng-gateway-installation.service
Requires=ng-gateway-installation.service
Wants=network-online.target ng-netd.service
After=ng-netd.service
StartLimitIntervalSec=120s
StartLimitBurst=5

[Service]
Type=notify
NotifyAccess=main
WatchdogSec=30s
TimeoutStartSec=90s
TimeoutStopSec=90s

# Least-privilege execution: completely dropped from User=root!
User=ng-gateway
Group=ng-gateway
# dialout grants access to RS-485/RS-232 serial ports (/dev/ttyS*, /dev/ttyUSB*)
SupplementaryGroups=dialout
UMask=0077

# Zero Linux capabilities by default (ICMP ping uses net.ipv4.ping_group_range DGRAM socket;
# enable CAP_NET_RAW via drop-in ONLY when L2 AF_PACKET GOOSE is enabled)
CapabilityBoundingSet=
AmbientCapabilities=

EnvironmentFile=-/etc/ng-gateway/env
WorkingDirectory=/var/lib/ng-gateway
RuntimeDirectory=ng-gateway
RuntimeDirectoryMode=0700

ExecStartPre=/usr/bin/test -f /var/lib/ng-gateway/config/gateway.toml
ExecStartPre=/usr/bin/test ! -L /var/lib/ng-gateway/config/gateway.toml
ExecStart=/opt/ng-gateway/bin/ng-gateway-bin --config /var/lib/ng-gateway/config/gateway.toml
Restart=on-failure
RestartSec=2s

# Terminate main process and any runaway external plugin cgroup subtree cleanly on stop timeout
KillMode=control-group

# Filesystem & kernel hardening
# CRITICAL: NEVER set ProtectControlGroups=true! It mounts /sys/fs/cgroup read-only and breaks Delegate=.
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectKernelLogs=true
RestrictRealtime=true
LockPersonality=true
SystemCallArchitectures=native
ReadWritePaths=/var/lib/ng-gateway/data /var/lib/ng-gateway/secrets /var/lib/ng-gateway/pki /var/lib/ng-gateway/certs /var/lib/ng-gateway/logs /var/lib/ng-gateway/drivers/custom /var/lib/ng-gateway/plugins/custom /var/lib/ng-gateway/plugins/extracted /run/ng-gateway
ReadOnlyPaths=/var/lib/ng-gateway/config /etc/ng-gateway/trusted-keys

# OS-level resource guardrails (aligned with Document 10 `standard` tier) + cgroup v2 delegation
Delegate=memory cpu pids
MemoryAccounting=true
CPUAccounting=true
TasksAccounting=true
MemoryHigh=768M
MemoryMax=1024M
MemorySwapMax=0
OOMPolicy=kill
TasksMax=256
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
```

> **按需 systemd Drop-in 模板（仅两种特殊现场场景使用，无需修改主 unit 文件）**：
> - **变电站 L2 GOOSE 纯 Rust `AF_PACKET` 授权**（`/etc/systemd/system/ng-gateway.service.d/goose-af-packet.conf`）：
>   ```ini
>   [Service]
>   CapabilityBoundingSet=CAP_NET_RAW
>   AmbientCapabilities=CAP_NET_RAW
>   ```
> - **硬件档位切换**（`/etc/systemd/system/ng-gateway.service.d/profile.conf`）：`constrained` 档覆写 `MemoryHigh=320M` / `MemoryMax=448M` / `TasksMax=128`；`high` 档覆写 `MemoryHigh=3072M` / `MemoryMax=4096M` / `TasksMax=512`。

#### ② `deploy/linux/systemd/ng-gateway-installation.service`（对照现网 [`ng-gateway-installation.service#L1-L22`](../../../deploy/linux/systemd/ng-gateway-installation.service#L1-L22)）

```ini
[Unit]
Description=Initialize the explicitly provisioned stock NG Gateway installation
ConditionPathExists=/var/lib/ng-gateway/.installation-pending
After=local-fs.target ng-gateway-first-boot.service
Before=ng-gateway.service

[Service]
Type=oneshot
WorkingDirectory=/var/lib/ng-gateway
# MUST run as ng-gateway so ng-gateway.db, master.key, signing.key, and bootstrap-admin.json
# are created with ng-gateway:ng-gateway ownership (0600) — never root!
User=ng-gateway
Group=ng-gateway
UMask=0077
EnvironmentFile=-/etc/ng-gateway/env

# Only runs when .installation-pending is armed AND no existing database file is present.
# A committed installation survives power loss before .installation-pending is removed.
ExecStart=/bin/sh -ec 'if ! test -s data/ng-gateway.db; then exec /opt/ng-gateway/bin/ng-gateway-bin --init-empty --config /var/lib/ng-gateway/config/gateway.toml; fi'
ExecStartPost=/bin/rm -f -- /var/lib/ng-gateway/.installation-pending

NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectControlGroups=true
ReadWritePaths=/var/lib/ng-gateway
```

#### ③ `deploy/linux/systemd/ng-netd.service`

```ini
[Unit]
Description=NG Gateway Network Management Companion Daemon (ng-netd)
After=NetworkManager.service dbus.service
Wants=NetworkManager.service
Before=ng-gateway.service
StartLimitIntervalSec=60s
StartLimitBurst=5

[Service]
Type=notify
NotifyAccess=main
WatchdogSec=30s
TimeoutStartSec=30s

# Dedicated unprivileged service account; socket group shared with ng-gateway
User=ng-netd
Group=ng-gateway
UMask=0007

# systemd creates /run/ng-netd owned by ng-netd:ng-gateway (0750)
RuntimeDirectory=ng-netd
RuntimeDirectoryMode=0750

# Minimal Linux capability set: nl80211/link inspection & AP interface control only
CapabilityBoundingSet=CAP_NET_ADMIN
AmbientCapabilities=CAP_NET_ADMIN

ExecStart=/opt/ng-gateway/bin/ng-netd \
    --socket /run/ng-netd/api.sock \
    --socket-mode 0660 \
    --ap-dir /var/lib/ng-gateway/ap \
    --allowed-peer-exe /opt/ng-gateway/bin/ng-gateway-bin
Restart=on-failure
RestartSec=2s

# Strict filesystem & kernel sandboxing
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectKernelLogs=true
ProtectControlGroups=true
RestrictNamespaces=true
LockPersonality=true
RestrictRealtime=true
SystemCallArchitectures=native
# Only AP config directory and /run/ng-netd are writable
ReadWritePaths=/var/lib/ng-gateway/ap

# Resource guardrails (OS-level cgroup replaces application ByteBudget)
MemoryHigh=48M
MemoryMax=64M
TasksMax=64

[Install]
WantedBy=multi-user.target
```

#### ④ `deploy/linux/sysctl/99-ng-gateway-ping.conf`（安装至 `/etc/sysctl.d/99-ng-gateway-ping.conf`）

```ini
# Allow unprivileged ICMP echo sockets (SOCK_DGRAM / IPPROTO_ICMP) so
# ng-gateway (running as non-root User=ng-gateway without CAP_NET_RAW)
# can execute POST /api/v1/net-debug/ping cleanly.
# Prefix 99- ensures precedence over distro 50-/60- defaults.
# High-security operators may narrow the range to the exact ng-gateway GID:
#   net.ipv4.ping_group_range = <ng_gid> <ng_gid>
net.ipv4.ping_group_range = 0 2147483647
```

#### ⑤ `deploy/linux/polkit/50-ng-netd.rules`（安装至 `/usr/share/polkit-1/rules.d/50-ng-netd.rules`）

```javascript
polkit.addRule(function(action, subject) {
    if (subject.user !== "ng-netd") {
        return polkit.Result.NOT_HANDLED;
    }
    if (action.id.indexOf("org.freedesktop.NetworkManager.") === 0) {
        return polkit.Result.YES;
    }
    if (action.id === "org.freedesktop.systemd1.manage-units") {
        var allowed = [
            "ng-gateway-ap-setup.service",
            "ng-gateway-hostapd.service",
            "ng-gateway-dnsmasq.service"
        ];
        if (allowed.indexOf(action.lookup("unit")) !== -1) {
            return polkit.Result.YES;
        }
    }
    return polkit.Result.NOT_HANDLED;
});
```

### 3.5 Linux 出厂精简 `deploy/linux/resources/gateway.toml` 终版模板

对照现网 352 行的 [`deploy/linux/resources/gateway.toml`](../../../deploy/linux/resources/gateway.toml#L1-L352)（塞满 142 个微配额键），重构后收敛为不足 70 行的清晰生产配置：

```toml
# Default gateway config for Linux DEB/RPM and factory golden-image distributions.
# WorkingDirectory=/var/lib/ng-gateway -> keep relative paths rooted at ".".

[general]
runtime_dir = "."
startup_timeout_ms = 60000
shutdown_timeout_ms = 60000
worker_threads = 0                  # 0 = auto (bounded by limits.profile)

[limits]
profile = "standard"                # constrained | standard | high
memory_soft_limit_mb = 768
max_db_size_mb = 512
max_http_connections = 256
max_http_body_mb = 2
collection_timeout_ms = 30000
max_concurrent_collections = 64
control_max_pending = 64
northward_queue_capacity = 4096

[security]
master_key_file = "./secrets/master.key"
signing_key_file = "./secrets/signing.key"

[external_plugins]
signature_policy = "strict"         # strict (default) | allow_unsigned (non-privileged dev only)
trust_dir = "/etc/ng-gateway/trusted-keys"
max_package_bytes = 67108864

[web]
host = "0.0.0.0"
port = 8978                         # Unified HTTP port (disabled by default when TLS is active)
router_prefix = "/api/v1"

[web.ui]
enabled = true
mode = "embedded"                   # Single binary embeds pre-compressed web-antd dist

[web.tls]
mode = "managed"                    # disabled | provided | managed
port = 8979                         # Unified HTTPS port
allow_plaintext_http = false        # Close 8978 automatically when TLS is enabled
store = "./pki/web"
dns_names = ["ng.local", "localhost"]
ip_addresses = ["127.0.0.1"]

[web.jwt]
ttl_seconds = 3600
issuer = "ng-gateway"
audience = "ng-gateway-console"

[web.authentication]
allowed_ws_origins = []

[db.sqlite]
path = "ng-gateway.db"
busy_timeout_ms = 5000
max_read_connections = 4

[logging.output]
format = "text"                     # text | json
include_span_fields = true

[logging.output.file]
enabled = true
dir = "./logs"
max_days = 7
max_total_size_mb = 512
```

---

## 4. 产线批量刷机与黄金镜像安全闭环（彻底堵死全产线共享 `master.key` 漏洞）

### 4.1 现网产线脚本 P0 缺陷取证

对现网 `deploy/linux/scripts/{factory,runtime}/` 逐行审计暴露了 **4 项足以毁掉整批出厂工控机的致命漏洞**：

1. **全产线共享同一把 `master.key` 与 `signing.key`（安全 P0）**：现网 [`golden-sanitize.sh#L81-L84`](../../../deploy/linux/scripts/factory/golden-sanitize.sh#L81-L84) 仅清理 `data certs pki logs ap config`，**完全漏删 `secrets/`**；[`verify-empty-root.sh#L22`](../../../deploy/linux/scripts/factory/verify-empty-root.sh#L22) 的空目录检查列表也**漏检 `secrets/`**。一旦母盘样机在制镜前启动过一次，母盘的 `secrets/master.key` 与 `secrets/signing.key` 将被原封不动克隆至 10,000 台出厂工控机——攻破任意一台设备即等同掌握全批次所有客户现场的 DB 主密钥与 JWT 签发密钥！
2. **首启 100% `EACCES` 死循环（可用性 P0）**：现网 [`golden-sanitize.sh#L87-L90`](../../../deploy/linux/scripts/factory/golden-sanitize.sh#L87-L90) 与 [`initialize-config.sh#L12-L32`](../../../deploy/linux/scripts/runtime/initialize-config.sh#L12-L32) 以 `root:root 0700/0600` 重建目录与 `gateway.toml`，且 `.installation-pending` 也是 `root:root 0600`；降权到 `User=ng-gateway` 后，刷机首启在 `ng-gateway-installation.service` 和 `ng-gateway.service` 阶段必报 `Permission denied`！
3. **`ng-netd` 未停、未启用且 `ap/` 属主错配（功能 P0）**：[`golden-sanitize.sh#L63-L68`](../../../deploy/linux/scripts/factory/golden-sanitize.sh#L63-L68) 与 `L103` 未停、未启用 `ng-netd.service`；[`init-network.sh#L238-L355`](../../../deploy/linux/scripts/runtime/init-network.sh#L238-L355) 在 `umask 077` 下以 `root` 写出 `/var/lib/ng-gateway/ap/*`，`User=ng-netd` 无法读写 AP 配置。
4. **产线 QA 脚本 [`verify-image.sh`](../../../deploy/linux/scripts/runtime/verify-image.sh#L154-L215) 过时失明**：硬编码 `http://127.0.0.1:8978`（开 TLS 后必判 FAIL）、错查旧路径 `/etc/ng-gateway/hostapd.conf`（`L176`）、漏检 `ng-gateway` 非 root UID、`ng-netd.service` 存活、`/run/ng-netd/api.sock` 及每台设备 `master.key` 唯一性！

### 4.2 黄金镜像脱敏必删与必留清单

| 类别 | 精确路径 | 脱敏处理动作 | `verify-empty-root.sh` 断言规则 |
| :--- | :--- | :--- | :--- |
| **加密密钥（最高危）** | `/var/lib/ng-gateway/secrets/master.key`<br/>`/var/lib/ng-gateway/secrets/signing.key` | **强制清空整个 `secrets/` 目录**，再以 `0700 ng-gateway:ng-gateway` 重建空目录 | **硬阻断**：`secrets/` 内发现任意文件（含隐藏文件）立即 `exit 1` 拒镜！ |
| **数据库与凭据** | `/var/lib/ng-gateway/data/*`（含 `ng-gateway.db*`、`ng-gateway.db.identity/bootstrap-admin.json`、`.installation.lock`、`.last-exit.json`）<br/>`/var/lib/ng-gateway/data/state/*` | 强制清空 `data/` 并重建空 `data/` + `data/state/`（`0700 ng-gateway:ng-gateway`） | **硬阻断**：`data/` 与 `data/state/` 零常规文件；属主为 `ng-gateway:ng-gateway` |
| **PKI 与 TLS 身份** | `/var/lib/ng-gateway/pki/*`（自签 CA 与叶私钥）<br/>`/var/lib/ng-gateway/certs/*` | 强制清空并重建空 `pki/{web,own,private}` 与 `certs/`（`0700 ng-gateway:ng-gateway`） | **硬阻断**：零残留私钥/证书文件（防全产线共享同一 Web/OPC UA 私钥） |
| **AP 热点临时凭证** | `/var/lib/ng-gateway/ap/{ap-env,hostapd.conf,dnsmasq-ap.conf,.ap-config.intent}` | 强制清空并重建空 `ap/`（`0750 ng-netd:ng-gateway`） | **硬阻断**：零残留 `hostapd.conf`（WPA2 密码）与 `ap-env`；属主为 `ng-netd:ng-gateway` |
| **运行日志与自定义包** | `/var/lib/ng-gateway/logs/*`<br/>`/var/lib/ng-gateway/{drivers,plugins}/custom/*`<br/>`/var/lib/ng-gateway/plugins/extracted/*` | 强制清空并按 `0750 ng-gateway:ng-gateway` 重建空目录 | **硬阻断**：零日志文件、零残留测试 `.ngpkg` |
| **OS 机器身份** | `/etc/machine-id`、`/var/lib/dbus/machine-id`、`/etc/ssh/ssh_host_*`、Saved Wi-Fi `.nmconnection` | 截断 `machine-id` 为 0 字节，删除 SSH host keys 与 Wi-Fi profiles | **硬阻断**：`! -s /etc/machine-id`、零 `ssh_host_*`、零 Wi-Fi `.nmconnection` |
| **必留启动契约** | `/var/lib/ng-gateway/config/gateway.toml`（`0640 ng-gateway:ng-gateway`）<br/>`/var/lib/ng-gateway/.installation-pending`（`0600 ng-gateway:ng-gateway`）<br/>`/var/lib/ng-gateway/.ap-bootstrap-pending`（`0600 root:root`） | 用 `/opt/ng-gateway/gateway.toml` 重置配置；清除 `.first-boot-done`；挂起双待机标记；启用 4 个核心 systemd 单元 | **硬要求**：`cmp -s` 与模板一致；双标记存在；无 `.first-boot-done`；`ng-gateway.service` & `ng-netd.service` & `ng-gateway-first-boot.service` 已启用 |

### 4.3 产线设备首次开机初始化完整时序图

```mermaid
sequenceDiagram
    autonumber
    participant Sys as systemd (PID 1)
    participant FB as ng-gateway-first-boot (root)
    participant NETI as init-network.sh (root)
    participant INST as ng-gateway-installation (ng-gateway)
    participant NETD as ng-netd (CAP_NET_ADMIN)
    participant GW as ng-gateway (ng-gateway/dialout)

    Note over Sys: 产线刷入已脱敏黄金镜像（零 master.key / 零 DB / 零 machine-id）
    Sys->>FB: 1. local-fs.target 就绪后先于 SSH/Gateway 启动
    FB->>FB: 2. sgdisk -e + growpart + resize2fs 扩容至整块 eMMC
    FB->>FB: 3. 生成唯一 /etc/machine-id 与 SSH host keys
    FB->>NETI: 4. 若存在 Wi-Fi 硬件则生成 MAC 专属 SSID 与随机 WPA2 密码
    NETI->>NETI: 5. 原子落盘 /var/lib/ng-gateway/ap/* 并 chown ng-netd:ng-gateway (hostapd.conf 0600)
    FB->>Sys: 6. 写入 /var/lib/ng-gateway/.first-boot-done，完成退出

    Sys->>INST: 7. 检测到 .installation-pending 且无 DB，以 User=ng-gateway 启动
    INST->>INST: 8. 执行 ng-gateway-bin --init-empty --config .../gateway.toml
    Note right of INST: 持 InstallationLock 排他锁：生成设备专属 0600 master.key & signing.key、建 21 表、写 kek_fingerprint 与 bootstrap-admin.json
    INST->>Sys: 9. ExecStartPost 原子删除 .installation-pending

    par 伴生网络与主网关有序拉起
        Sys->>NETD: 10a. 启动 ng-netd，创建 /run/ng-netd/api.sock (0660 ng-netd:ng-gateway)
        Sys->>GW: 10b. Requires=installation + After=ng-netd 启动 ng-gateway-bin
    end

    GW->>GW: 11. 叶节点自迁移至 svc_cg/host/ 并开启 subtree_control
    GW->>GW: 12. 强校验 secrets/master.key 权限与 installed_run.kek_fingerprint
    GW->>GW: 13. 生成设备专属 Managed Web TLS CA/证书并监听 HTTPS :8979 (关闭 :8978)
    GW-->>Sys: 14. sd_notify(READY=1) — 设备进入可出厂 QA 状态
```

### 4.4 改造后的产线四大核心生产脚本

#### A. 新版 `deploy/linux/scripts/factory/golden-sanitize.sh`（对照现网 [`golden-sanitize.sh#L1-L150`](../../../deploy/linux/scripts/factory/golden-sanitize.sh#L1-L150)）

```bash
#!/usr/bin/env bash
set -euo pipefail

# golden-sanitize.sh
#
# Prepares a validated NG Gateway device for golden-image capture.
# CRITICAL SECURITY INVARIANT:
#   Every per-device secret (secrets/master.key, secrets/signing.key, pki/*,
#   bootstrap-admin.json, hostapd.conf, SSH host keys, /etc/machine-id) MUST be
#   physically wiped so cloned factory units generate unique cryptographic material
#   on first boot.

SCRIPT_NAME="$(basename "$0")"
LOG_TAG="[golden-sanitize]"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "${SCRIPT_DIR}/../shared/_common.sh"

POWER_OFF=0

usage() {
  cat <<EOF
Usage: ${SCRIPT_NAME} [OPTIONS]

Options:
  --poweroff    Power off the device after cleanup and zero-secret verification
  -h, --help    Show this help
EOF
  exit 0
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --poweroff) POWER_OFF=1; shift ;;
    -h|--help)  usage ;;
    *)          die "Unknown option: $1" ;;
  esac
done

require_root
require_commands systemctl cmp id getent install find

runtime_dir="/var/lib/ng-gateway"
config_dir="/etc/ng-gateway"
package_dir="/opt/ng-gateway"

[[ -x "${package_dir}/scripts/initialize-config.sh" && -f "${package_dir}/gateway.toml" ]] ||
  die "Install the production package before preparing the golden image"
[[ -d "$runtime_dir" && ! -L "$runtime_dir" && -d "$config_dir" && ! -L "$config_dir" ]] ||
  die "Factory state directories must belong to the installed gateway"
id -u ng-gateway >/dev/null 2>&1 || die "System user 'ng-gateway' is missing"
id -u ng-netd >/dev/null 2>&1 || die "System user 'ng-netd' is missing"

log "=========================================="
log "NG Gateway Golden Sample Sanitizer (Non-Root + Zero-Secret)"
log "=========================================="

# 1. Stop gateway, ng-netd, and AP services cleanly before wiping state.
for unit in \
  ng-gateway.service \
  ng-netd.service \
  ng-gateway-hostapd.service \
  ng-gateway-dnsmasq.service \
  ng-gateway-ap-setup.service \
  ng-gateway-ap-auto.service; do
  service_state=$(systemctl show -p LoadState --value "$unit")
  [[ "$service_state" == not-found ]] && continue
  systemctl stop "$unit" || die "Could not stop $unit before sanitizing"
  [[ "$(systemctl show -p ActiveState --value "$unit")" == inactive ]] ||
    die "Service $unit has not retired"
done

log "Removing machine identity and SSH host keys..."
truncate -s 0 /etc/machine-id
rm -f /var/lib/dbus/machine-id
rm -f /etc/ssh/ssh_host_*

log "Wiping ALL NG Gateway per-device secrets, database, PKI, state, logs, and AP files..."
# CRITICAL: `secrets` MUST be in this wipe list to prevent fleet-wide KEK/JWT key reuse!
for directory in data secrets certs pki logs ap config drivers/custom plugins/custom plugins/extracted; do
  rm -rf -- "${runtime_dir:?}/${directory}"
done
rm -f -- "${runtime_dir}/ng-gateway.db" "${runtime_dir}/ng-gateway.db-"*
rm -rf -- "${runtime_dir}/ng-gateway.db.identity"
rm -rf -- /run/ng-gateway /run/ng-netd

# Re-create empty FHS directory tree with exact least-privilege ownership.
chown ng-gateway:ng-gateway "${runtime_dir}"
chmod 0750 "${runtime_dir}"
install -d -m 0700 -o ng-gateway -g ng-gateway \
  "${runtime_dir}/data" \
  "${runtime_dir}/data/state" \
  "${runtime_dir}/secrets" \
  "${runtime_dir}/certs" \
  "${runtime_dir}/pki" \
  "${runtime_dir}/pki/web" \
  "${runtime_dir}/pki/own" \
  "${runtime_dir}/pki/private"
install -d -m 0750 -o ng-gateway -g ng-gateway \
  "${runtime_dir}/config" \
  "${runtime_dir}/logs" \
  "${runtime_dir}/drivers/custom" \
  "${runtime_dir}/plugins/custom" \
  "${runtime_dir}/plugins/extracted"
install -d -m 0750 -o ng-netd -g ng-gateway "${runtime_dir}/ap"

# Wipe legacy /etc/ng-gateway runtime overrides (keep trusted-keys/ if pre-provisioned by vendor).
rm -f -- "${config_dir}/gateway.toml" "${config_dir}/env" "${config_dir}/ap-env" \
  "${config_dir}/hostapd.conf" "${config_dir}/dnsmasq-ap.conf" "${config_dir}/.ap-config.intent"

# Re-initialize stock gateway.toml owned by ng-gateway:ng-gateway (0640).
bash "${package_dir}/scripts/initialize-config.sh" "${runtime_dir}/config" \
  "${config_dir}/gateway.toml" "${package_dir}/gateway.toml"

log "Removing saved NetworkManager Wi-Fi profiles..."
for profile in /etc/NetworkManager/system-connections/*.nmconnection; do
  [[ -e "${profile}" ]] || continue
  if grep -Eq '(^type=wifi$|^\[wifi\]$)' "${profile}" 2>/dev/null; then
    rm -f -- "${profile}"
  fi
done

log "Arming first-boot resize, empty-DB installation, AP bootstrap, ng-netd, and ng-gateway..."
rm -f -- "${runtime_dir}/.first-boot-done"
install -m 0600 -o ng-gateway -g ng-gateway /dev/null "${runtime_dir}/.installation-pending"
install -m 0600 -o root -g root /dev/null "${runtime_dir}/.ap-bootstrap-pending"
systemctl enable \
  ng-gateway-first-boot.service \
  ng-gateway-ap-bootstrap.service \
  ng-netd.service \
  ng-gateway.service

if command -v apt-get >/dev/null 2>&1; then
  log "Cleaning APT caches..."
  apt-get clean
  rm -rf /var/cache/apt/archives/*.deb
fi

if command -v journalctl >/dev/null 2>&1; then
  log "Vacuuming system journal..."
  journalctl --rotate || true
  journalctl --vacuum-time=1s || true
fi

log "Cleaning plain-text logs and shell histories..."
rm -rf /var/log/*.gz /var/log/*.old /var/log/*.1
truncate -s 0 /var/log/syslog 2>/dev/null || true
truncate -s 0 /var/log/kern.log 2>/dev/null || true
truncate -s 0 /root/.bash_history 2>/dev/null || true
if [[ -n "${SUDO_USER:-}" && "${SUDO_USER}" != "root" ]]; then
  user_home="$(getent passwd "${SUDO_USER}" | cut -d: -f6 || true)"
  [[ -n "${user_home}" ]] && truncate -s 0 "${user_home}/.bash_history" 2>/dev/null || true
fi

log "Syncing filesystem buffers and running strict zero-secret verification..."
sync
bash "${SCRIPT_DIR}/verify-empty-root.sh" /

log ""
log "Golden sample cleanup complete (zero retained secrets verified)."
log "Do not boot from eMMC again before capturing the image via SD card."

if [[ ${POWER_OFF} -eq 1 ]]; then
  log "Powering off..."
  poweroff
fi
```

#### B. 新版 `deploy/linux/scripts/factory/verify-empty-root.sh`（对照现网 [`verify-empty-root.sh#L1-L48`](../../../deploy/linux/scripts/factory/verify-empty-root.sh#L1-L48)）

此脚本同时被 `golden-sanitize.sh`（制镜前）与 [`create-golden-image.sh#L125-L132,L271`](../../../deploy/linux/scripts/factory/create-golden-image.sh#L125-L132)（压缩签发前、挂载离线根镜像时）双重强阻断调用：

```bash
#!/usr/bin/env bash
set -euo pipefail

root="${1:?Provide the mounted golden-image root}"
root="${root%/}"
runtime="${root}/var/lib/ng-gateway"
old_config="${root}/etc/ng-gateway"
active_config="${runtime}/config/gateway.toml"
package_config="${root}/opt/ng-gateway/gateway.toml"

fail() { echo "Golden root FAIL: $*" >&2; exit 1; }

# Resolve target numeric UID/GID from the mounted root's /etc/passwd and /etc/group
# so offline inspection on an SD maintenance host validates exact target ownership.
lookup_uid() { awk -F: -v u="$1" '$1==u {print $3; exit}' "${root}/etc/passwd"; }
lookup_gid() { awk -F: -v g="$1" '$1==g {print $3; exit}' "${root}/etc/group"; }

gw_uid="$(lookup_uid ng-gateway)"
gw_gid="$(lookup_gid ng-gateway)"
netd_uid="$(lookup_uid ng-netd)"
[[ -n "$gw_uid" && -n "$gw_gid" && -n "$netd_uid" ]] ||
  fail "missing required system accounts (ng-gateway / ng-netd) in target /etc/passwd"

assert_owner_mode() {
  local path="$1" want_uid="$2" want_gid="$3" want_mode="$4"
  local actual
  actual="$(stat -c '%u:%g:%a' -- "$path")" || fail "cannot stat ${path#"$root"}"
  [[ "$actual" == "${want_uid}:${want_gid}:${want_mode}" ]] ||
    fail "wrong ownership/mode on ${path#"$root"} (got ${actual}, expected ${want_uid}:${want_gid}:${want_mode})"
}

[[ -d "$runtime" && ! -L "$runtime" && -d "$old_config" && ! -L "$old_config" ]] ||
  fail "missing or linked gateway state directory"
[[ -x "${root}/opt/ng-gateway/bin/ng-gateway-bin" && -x "${root}/opt/ng-gateway/bin/ng-netd" ]] ||
  fail "missing packaged ng-gateway-bin or ng-netd binary"
[[ ! -e "${root}/opt/ng-gateway/scripts/verify-builtin.sh" ]] ||
  fail "obsolete verify-builtin.sh still present in golden root"

[[ -f "$active_config" && ! -L "$active_config" && -f "$package_config" && ! -L "$package_config" ]] ||
  fail "missing regular gateway configuration"
cmp -s -- "$active_config" "$package_config" || fail "active TOML differs from package template"

# Assert non-root ownership on active config, secrets, data, and AP directories.
assert_owner_mode "${runtime}" "$gw_uid" "$gw_gid" "750"
assert_owner_mode "${runtime}/config" "$gw_uid" "$gw_gid" "750"
assert_owner_mode "${active_config}" "$gw_uid" "$gw_gid" "640"
assert_owner_mode "${runtime}/secrets" "$gw_uid" "$gw_gid" "700"
assert_owner_mode "${runtime}/data" "$gw_uid" "$gw_gid" "700"
assert_owner_mode "${runtime}/data/state" "$gw_uid" "$gw_gid" "700"
assert_owner_mode "${runtime}/ap" "$netd_uid" "$gw_gid" "750"

# Assert first-boot installation & AP bootstrap markers are armed with valid ownership.
[[ -f "${runtime}/.installation-pending" && ! -L "${runtime}/.installation-pending" ]] ||
  fail "first-boot empty-DB installation (.installation-pending) is not armed"
assert_owner_mode "${runtime}/.installation-pending" "$gw_uid" "$gw_gid" "600"
[[ -f "${runtime}/.ap-bootstrap-pending" && ! -L "${runtime}/.ap-bootstrap-pending" ]] ||
  fail "first-boot AP initialization (.ap-bootstrap-pending) is not armed"

# CRITICAL ZERO-SECRET GATE:
# Strictly forbid ANY residual file (including hidden files) in secrets/, data/, pki/, certs/, ap/, logs/, custom/.
for directory in secrets data data/state certs pki logs ap drivers/custom plugins/custom plugins/extracted; do
  path="${runtime}/${directory}"
  [[ ! -L "$path" ]] || fail "linked ${directory} directory"
  [[ -d "$path" ]] || fail "missing required ${directory} directory"
  residual="$(find "$path" -mindepth 1 ! -type d -print -quit)"
  [[ -z "$residual" ]] ||
    fail "CRITICAL: per-device secret or runtime file remains at ${residual#"$root"}"
done

# Explicit belt-and-suspenders check for master.key / signing.key anywhere under /var/lib/ng-gateway.
leaked_key="$(find "$runtime" \( -name 'master.key*' -o -name 'signing.key*' -o -name 'bootstrap-admin.json' \) -print -quit)"
[[ -z "$leaked_key" ]] || fail "CRITICAL: leaked cryptographic key or bootstrap credential at ${leaked_key#"$root"}"

shopt -s nullglob
for path in "${runtime}/ng-gateway.db"* "${runtime}/.first-boot-done" \
  "${old_config}/gateway.toml" "${old_config}/env" "${old_config}/ap-env" \
  "${old_config}/hostapd.conf" "${old_config}/dnsmasq-ap.conf" "${old_config}/.ap-config.intent" \
  "${old_config}/.ap-bootstrap."* "${root}/etc/ssh/ssh_host_"*; do
  [[ ! -e "$path" && ! -L "$path" ]] || fail "per-device file remains at ${path#"$root"}"
done

[[ ! -s "${root}/etc/machine-id" ]] || fail "machine identity remains in /etc/machine-id"
for profile in "${root}/etc/NetworkManager/system-connections/"*.nmconnection; do
  [[ -f "$profile" && ! -L "$profile" ]] || fail "invalid NetworkManager connection"
  if grep -Eq '(^type=wifi$|^\[wifi\])' "$profile"; then
    fail "saved Wi-Fi connection remains at ${profile#"$root"}"
  fi
done

echo "Golden root PASS: zero retained secrets/master.key, valid non-root ownership, stock TOML verified"
```

#### C. `init-network.sh` 与 `first-boot-resize.sh` 权限及无 Wi-Fi 边界补丁

1. **`deploy/linux/scripts/runtime/init-network.sh`**（精确修改 [`init-network.sh#L238-L355`](../../../deploy/linux/scripts/runtime/init-network.sh#L238-L355) 的 `boot_publish_files()` 与目录初始化）：
   - 将第 240 行 `install -d -m 0700 "${CONFIG_DIR}"` 替换为 `install -d -m 0750 -o ng-netd -g ng-gateway "${CONFIG_DIR}"`（兼容尚未建用户的极早期环境回退 `root:root`）；
   - 在第 344 行 `rm -- "${CONFIG_DIR}/.ap-config.intent"` 之后增加精准赋权函数 `boot_apply_ap_permissions`：
     ```bash
     boot_apply_ap_permissions() {
       if id -u ng-netd >/dev/null 2>&1 && getent group ng-gateway >/dev/null 2>&1; then
         chown ng-netd:ng-gateway "${CONFIG_DIR}"
         chmod 0750 "${CONFIG_DIR}"
         for f in ap-env dnsmasq-ap.conf; do
           [[ -f "${CONFIG_DIR}/${f}" && ! -L "${CONFIG_DIR}/${f}" ]] || continue
           chown ng-netd:ng-gateway "${CONFIG_DIR}/${f}"
           chmod 0640 "${CONFIG_DIR}/${f}"
         done
         if [[ -f "${CONFIG_DIR}/hostapd.conf" && ! -L "${CONFIG_DIR}/hostapd.conf" ]]; then
           chown ng-netd:ng-gateway "${CONFIG_DIR}/hostapd.conf"
           chmod 0600 "${CONFIG_DIR}/hostapd.conf"
         fi
       fi
     }
     ```
   - 在 `main()` 的 `retained=true` 与 `retained=false` 两条路径收尾均调用 `boot_apply_ap_permissions`，确保升级后存量 `root:root` 文件也被修正为 `ng-netd:ng-gateway`，`ng-netd` 可无障碍读/改 AP 配置，同时 `ng-gateway` 进程与非特权用户均无法读取 `0600` 的 `hostapd.conf` WPA2 密码。
2. **`deploy/linux/scripts/runtime/first-boot-resize.sh`**（修正 [`first-boot-resize.sh#L238-L246`](../../../deploy/linux/scripts/runtime/first-boot-resize.sh#L238-L246)）：
   - 对纯有线无 Wi-Fi 无线网卡的工业网关型号，`init-network.sh` 会合法返回 `0` 且不生成 `hostapd.conf`；`first-boot-resize.sh` 应通过探测 `/sys/class/net/*/wireless` 判断设备是否配备无线硬件——仅有无线硬件时才硬断言 `[[ -f /var/lib/ng-gateway/ap/hostapd.conf ]]`，避免有线工控机首启误报失败；同时为 `.first-boot-done` 赋 `0644 root:ng-gateway`。

#### D. 新版 `deploy/linux/scripts/runtime/verify-image.sh` 产线出厂 QA 升级清单

对照现网 [`verify-image.sh#L140-L280`](../../../deploy/linux/scripts/runtime/verify-image.sh#L140-L280)，产线终检 QA 脚本增加 **`--golden-kek-fingerprint <HEX64>`** 参数并执行以下 6 项硬升级：

```bash
# ─── Phase 2: Service Health & Non-Root Privilege Verification (snippet for verify-image.sh) ───

check_service "ng-netd.service" "true"
check_service "ng-gateway.service" "true"

# Verify ng-gateway-bin runs strictly as non-root `ng-gateway` (NOT root!)
GW_MAIN_PID="$(systemctl show -p MainPID --value ng-gateway.service 2>/dev/null || echo 0)"
if [[ "${GW_MAIN_PID}" -gt 1 ]]; then
  GW_USER="$(ps -o user= -p "${GW_MAIN_PID}" 2>/dev/null | tr -d '[:space:]')"
  if [[ "${GW_USER}" == "ng-gateway" ]]; then
    check_pass "services" "ng-gateway non-root UID" "PID=${GW_MAIN_PID} user=${GW_USER}"
  else
    check_fail "services" "ng-gateway non-root UID" "Expected user=ng-gateway, got '${GW_USER}'"
  fi
else
  check_fail "services" "ng-gateway MainPID" "Service is not running"
fi

# Verify ng-netd UDS socket exists with exact 0660 ng-netd:ng-gateway permissions
NETD_SOCK="/run/ng-netd/api.sock"
if [[ -S "${NETD_SOCK}" ]]; then
  SOCK_META="$(stat -c '%U:%G:%a' "${NETD_SOCK}" 2>/dev/null || echo unknown)"
  if [[ "${SOCK_META}" == "ng-netd:ng-gateway:660" ]]; then
    check_pass "services" "ng-netd UDS socket" "${NETD_SOCK} (${SOCK_META})"
  else
    check_fail "services" "ng-netd UDS socket permissions" "Got ${SOCK_META}, expected ng-netd:ng-gateway:660"
  fi
else
  check_fail "services" "ng-netd UDS socket missing" "${NETD_SOCK} not found"
fi

# Adaptive TLS / HTTP health check based on active /var/lib/ng-gateway/config/gateway.toml
ACTIVE_CFG="/var/lib/ng-gateway/config/gateway.toml"
TLS_MODE="$(awk -F= '/^\[web\.tls\]/{s=1;next} /^\[/{s=0} s && $1 ~ /^[[:space:]]*mode[[:space:]]*$/{gsub(/[[:space:]"#].*/,"",$2); print $2; exit}' "${ACTIVE_CFG}" 2>/dev/null || echo "managed")"
ALLOW_PLAIN="$(awk -F= '/^\[web\.tls\]/{s=1;next} /^\[/{s=0} s && $1 ~ /^[[:space:]]*allow_plaintext_http[[:space:]]*$/{gsub(/[[:space:]"#].*/,"",$2); print $2; exit}' "${ACTIVE_CFG}" 2>/dev/null || echo "false")"

if [[ "${TLS_MODE}" != "disabled" ]]; then
  HTTPS_STATUS="$(curl -kfsS -o /dev/null -w "%{http_code}" https://127.0.0.1:8979/health/ready 2>/dev/null || echo "000")"
  if [[ "${HTTPS_STATUS}" == "200" ]]; then
    check_pass "services" "HTTPS 8979 health check" "HTTP ${HTTPS_STATUS}"
  else
    check_fail "services" "HTTPS 8979 health check" "HTTP ${HTTPS_STATUS} (expected 200)"
  fi
  if [[ "${ALLOW_PLAIN}" != "true" ]]; then
    PLAIN_STATUS="$(curl -sS --max-time 2 -o /dev/null -w "%{http_code}" http://127.0.0.1:8978/health/ready 2>/dev/null || echo "000")"
    if [[ "${PLAIN_STATUS}" == "000" ]]; then
      check_pass "services" "Plaintext HTTP 8978 closed under TLS" "connection refused as required"
    else
      check_fail "services" "Plaintext HTTP 8978 unexpectedly open" "HTTP ${PLAIN_STATUS} while allow_plaintext_http=false"
    fi
  fi
else
  HTTP_STATUS="$(curl -fsS -o /dev/null -w "%{http_code}" http://127.0.0.1:8978/health/ready 2>/dev/null || echo "000")"
  if [[ "${HTTP_STATUS}" == "200" ]]; then
    check_pass "services" "HTTP 8978 health check" "HTTP ${HTTP_STATUS}"
  else
    check_fail "services" "HTTP 8978 health check" "HTTP ${HTTP_STATUS} (expected 200)"
  fi
fi

# ─── Phase 3/4/5 Additions: Fix hostapd path + Verify per-device unique master.key ───

# Fix legacy bug (L176 used /etc/ng-gateway/hostapd.conf instead of /var/lib/ng-gateway/ap/hostapd.conf)
AP_SSID="$(grep '^ssid=' /var/lib/ng-gateway/ap/hostapd.conf 2>/dev/null | cut -d= -f2 || echo "")"

# Verify secrets/master.key & secrets/signing.key exist with strict 0600 ng-gateway:ng-gateway
for key_name in master.key signing.key; do
  key_path="/var/lib/ng-gateway/secrets/${key_name}"
  if [[ -f "${key_path}" && ! -L "${key_path}" && -s "${key_path}" ]]; then
    key_meta="$(stat -c '%U:%G:%a' "${key_path}" 2>/dev/null || echo unknown)"
    if [[ "${key_meta}" == "ng-gateway:ng-gateway:600" ]]; then
      check_pass "security" "Secret file ${key_name}" "present (${key_meta})"
    else
      check_fail "security" "Secret file ${key_name} mode/owner" "got ${key_meta}, expected ng-gateway:ng-gateway:600"
    fi
  else
    check_fail "security" "Secret file ${key_name} missing" "${key_path} not found or empty"
  fi
done

# Verify per-device KEK uniqueness against golden sample fingerprint (if passed via --golden-kek-fingerprint)
if [[ -n "${GOLDEN_KEK_FINGERPRINT:-}" && -f /var/lib/ng-gateway/data/ng-gateway.db ]]; then
  CURRENT_KEK_FP="$(sqlite3 /var/lib/ng-gateway/data/ng-gateway.db "SELECT kek_fingerprint FROM installed_run WHERE slot = 0;" 2>/dev/null || echo "")"
  if [[ -n "${CURRENT_KEK_FP}" && "${CURRENT_KEK_FP}" != "${GOLDEN_KEK_FINGERPRINT}" ]]; then
    check_pass "uniqueness" "KEK fingerprint differs from golden" "${CURRENT_KEK_FP:0:16}..."
  else
    check_fail "uniqueness" "KEK fingerprint collision or missing" "CRITICAL: shared master.key detected!"
  fi
fi

# Verify unprivileged ICMP ping sysctl is active
PING_RANGE="$(sysctl -n net.ipv4.ping_group_range 2>/dev/null || echo "1 0")"
if [[ "${PING_RANGE}" != "1 0" ]]; then
  check_pass "security" "Unprivileged ICMP sysctl" "net.ipv4.ping_group_range = ${PING_RANGE}"
else
  check_warn "security" "Unprivileged ICMP sysctl" "net.ipv4.ping_group_range disabled (ping will fall back to ng-netd/TCP)"
fi
```

---

## 5. Docker / Docker Compose / Kubernetes Helm 容器化完整重构设计

### 5.1 全新多阶段 `deploy/docker/gateway.Dockerfile`（非 root · 零 `libpcap` · 多架构）

对比现网 290 行的 [`deploy/docker/gateway.Dockerfile`](../../../deploy/docker/gateway.Dockerfile#L1-L290)，新版镜像执行以下 7 项彻底改造：
1. **彻底移除 `libpcap0.8-dev`（现网 `L88`）与 `libpcap0.8`（现网 `L248`）**——Linux GOOSE 切纯 Rust `AF_PACKET`，构建与运行镜像均实现零 `libpcap` C 依赖；
2. **彻底移除 `verify-ui`、`--cohort-path-file`、`verify-builtin.sh`、`sdk-reference-builder`、`systemd-probe-builder`、`drivers/builtin`、`plugins/builtin`、`libexec`（现网 `L152-L260`）**；
3. **保留已审核工具链 digest 锁定**（`RUST_VERSION=1.99.1-bookworm@sha256:e12566...`）与 `BUILDPLATFORM` 前端构建优化（避免 ARM64 QEMU 跑 Node.js），支持 `docker buildx build --platform linux/amd64,linux/arm64`；
4. **原生非 root 运行**：创建不可变系统用户 `ng-gateway`（`UID 10001 : GID 10001`），预建 `/app/{data,data/state,secrets,pki/web,pki/own,pki/private,certs,config,logs,drivers/custom,plugins/custom}` 并精准 `chown 10001:10001`（`/app/secrets` 设 `0700`），镜像末尾显式声明 **`USER 10001:10001`**；
5. **端口统一与清晰暴露**：`EXPOSE 8979 8978`（彻底清除现网 `5678`/`5679` 与注释中错误的 `8878`）；
6. **无 `ng-netd` 默认优雅降级**：镜像仅含 `ng-gateway-bin`（不装 `ng-netd`/`hostapd`/`dnsmasq`/`telnet`），容器内运行自动检测到 `/run/ng-netd/api.sock` 缺失，`GET /api/v1/system/capabilities` 返回 `{"networkDaemonAvailable": false}`，前端自动隐藏宿主机网络配置菜单；
7. **精简 `deploy/docker/resources/gateway.toml`**：与 Linux 模板共用 12 键模型，仅 `runtime_dir = "/app"`、`[web.ui] mode = "filesystem", filesystem_root = "/app/ui"`、`[web.tls] mode = "disabled", port = 8979, allow_plaintext_http = false`（方便本地快速拉起；生产 Compose/Helm 叠加配置开启 `managed` 或 `provided` TLS）。

```dockerfile
# syntax=docker/dockerfile:1.7
# Multi-architecture production Dockerfile for NG Gateway (linux/amd64 + linux/arm64).
# - Statically links all 14 built-in drivers/plugins into one binary (zero .so, zero verify-builtin.sh).
# - Pure-Rust AF_PACKET GOOSE (zero libpcap0.8-dev / libpcap0.8).
# - Non-root execution as UID/GID 10001:10001.
# - Unified ports: 8979 (HTTPS) / 8978 (HTTP).

# Keep synchronized with rust-toolchain.toml and [workspace.package].rust-version.
ARG RUST_VERSION=1.99.1-bookworm@sha256:e12566d5abc17a0da741628782cdb504b68b8961f5bfcf677936bf3e8b32de29
ARG BASE_IMAGE=debian:bookworm-slim
ARG PNPM_VERSION=10.28.2

ARG HTTP_PROXY
ARG HTTPS_PROXY
ARG NO_PROXY

# ==============================================================================
# STAGE 1: UI Builder (always runs natively on BUILDPLATFORM to avoid QEMU Node)
# ==============================================================================
FROM --platform=$BUILDPLATFORM node:22-alpine AS ui-builder

ARG PNPM_VERSION
ARG HTTP_PROXY
ARG HTTPS_PROXY
ARG NO_PROXY
ENV HTTP_PROXY="${HTTP_PROXY}" \
    HTTPS_PROXY="${HTTPS_PROXY}" \
    NO_PROXY="${NO_PROXY}" \
    http_proxy="${HTTP_PROXY}" \
    https_proxy="${HTTPS_PROXY}" \
    no_proxy="${NO_PROXY}" \
    PNPM_HOME="/pnpm" \
    PATH="/pnpm:${PATH}"

RUN corepack enable && corepack prepare "pnpm@${PNPM_VERSION}" --activate \
    && pnpm config set store-dir /pnpm/store

WORKDIR /app/ng-gateway-ui
COPY ng-gateway-ui/ ./

RUN --mount=type=cache,target=/pnpm/store \
    --mount=type=cache,target=/app/ng-gateway-ui/node_modules \
    pnpm install --frozen-lockfile --prefer-offline

ENV NODE_OPTIONS=--max-old-space-size=8192
RUN --mount=type=cache,target=/pnpm/store \
    --mount=type=cache,target=/app/ng-gateway-ui/node_modules \
    pnpm run build --filter=@vben/web-antd \
    && test -f /app/ng-gateway-ui/apps/web-antd/dist/index.html

# ==============================================================================
# STAGE 2: Rust Build Base (zero libpcap0.8-dev!)
# ==============================================================================
FROM rust:${RUST_VERSION} AS build-base

ARG CARGO_BUILD_JOBS=2
ARG HTTP_PROXY
ARG HTTPS_PROXY
ARG NO_PROXY
ENV HTTP_PROXY="${HTTP_PROXY}" \
    HTTPS_PROXY="${HTTPS_PROXY}" \
    NO_PROXY="${NO_PROXY}" \
    http_proxy="${HTTP_PROXY}" \
    https_proxy="${HTTPS_PROXY}" \
    no_proxy="${NO_PROXY}" \
    CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS}"

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
      pkg-config \
      protobuf-compiler \
      clang \
      libclang-dev \
      libsasl2-dev \
      perl \
      cmake \
      ca-certificates && \
    rm -rf /var/lib/apt/lists/*

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    cargo install cargo-chef --locked

WORKDIR /app

# ==============================================================================
# STAGE 3: Dependency Planner & Cacher (cargo-chef)
# ==============================================================================
FROM build-base AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM build-base AS cacher
WORKDIR /app
COPY --from=planner /app/recipe.json recipe.json
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    cargo chef cook --release --locked --package ng-gateway-bin --recipe-path recipe.json

# ==============================================================================
# STAGE 4: Application Builder (single statically-linked ng-gateway-bin)
# ==============================================================================
FROM build-base AS builder
ARG TARGETARCH
ARG CARGO_BUILD_JOBS=2
WORKDIR /app

COPY . .
COPY --from=cacher /app/target target
COPY --from=cacher /usr/local/cargo /usr/local/cargo

ENV RUSTFLAGS="-C strip=symbols"

# Build the single host binary with all 14 built-in drivers/plugins statically compiled.
# Docker serves UI from /app/ui (filesystem mode), so `ui-embedded` is intentionally omitted here.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    target="$(rustc -vV | sed -n 's/^host: //p')" && \
    case "${TARGETARCH}:${target}" in \
      amd64:x86_64-unknown-linux-gnu|arm64:aarch64-unknown-linux-gnu) ;; \
      *) echo "Architecture mismatch: TARGETARCH=${TARGETARCH} host=${target}" >&2; exit 1 ;; \
    esac && \
    cargo build --locked --release -j "${CARGO_BUILD_JOBS}" -p ng-gateway-bin && \
    install -m 0755 target/release/ng-gateway-bin /app/ng-gateway-bin && \
    # Assert zero libpcap dynamic linkage
    (! ldd /app/ng-gateway-bin | grep -qi libpcap)

# ==============================================================================
# STAGE 5: Minimal Non-Root Runtime Image (UID/GID 10001:10001)
# ==============================================================================
FROM ${BASE_IMAGE} AS runtime

ARG GATEWAY_VERSION
LABEL org.opencontainers.image.title="NG Gateway" \
      org.opencontainers.image.description="High-throughput industrial IoT edge gateway" \
      org.opencontainers.image.version="${GATEWAY_VERSION}" \
      org.opencontainers.image.licenses="Apache-2.0"

ARG HTTP_PROXY
ARG HTTPS_PROXY
ARG NO_PROXY
ENV HTTP_PROXY="${HTTP_PROXY}" \
    HTTPS_PROXY="${HTTPS_PROXY}" \
    NO_PROXY="${NO_PROXY}" \
    http_proxy="${HTTP_PROXY}" \
    https_proxy="${HTTPS_PROXY}" \
    no_proxy="${NO_PROXY}" \
    RUST_LOG="info"

# Minimal runtime dependencies only (zero libpcap0.8, zero telnet, zero network daemons).
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
      ca-certificates \
      curl \
      tzdata \
      util-linux && \
    rm -rf /var/lib/apt/lists/*

# Create immutable non-root system user 10001:10001 matching Kubernetes fsGroup/runAsUser defaults.
RUN groupadd --gid 10001 --system ng-gateway && \
    useradd --uid 10001 --gid 10001 --system --home-dir /app --shell /usr/sbin/nologin ng-gateway

WORKDIR /app

# Pre-create FHS-aligned container directories with exact least-privilege modes.
RUN install -d -m 0750 -o 10001 -g 10001 \
      /app/config /app/logs /app/drivers/custom /app/plugins/custom /app/plugins/extracted && \
    install -d -m 0700 -o 10001 -g 10001 \
      /app/data /app/data/state /app/secrets /app/certs /app/pki /app/pki/web /app/pki/own /app/pki/private

# Immutable binary, stock config, and pre-built web-antd dist.
COPY --from=builder --chmod=0755 /app/ng-gateway-bin /app/ng-gateway-bin
COPY --from=ui-builder --chmod=0644 /app/ng-gateway-ui/apps/web-antd/dist/ /app/ui/
COPY --chmod=0644 deploy/docker/resources/gateway.toml /app/config/gateway.toml
COPY --chmod=0644 LICENSE /app/LICENSE

# Verify binary identity before finalizing image layer.
RUN test -n "${GATEWAY_VERSION}" && \
    test "$(/app/ng-gateway-bin --version)" = "ng-gateway ${GATEWAY_VERSION}"

# Drop root permanently!
USER 10001:10001

# Unified ports across all platforms: HTTPS 8979 (primary under TLS) and HTTP 8978.
EXPOSE 8979 8978

# Adaptive container healthcheck: probes HTTPS 8979 when TLS is active, else HTTP 8978.
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD sh -ec 'if curl -kfsS https://127.0.0.1:8979/health/ready >/dev/null 2>&1; then exit 0; fi; curl -fsS http://127.0.0.1:8978/health/ready >/dev/null'

ENTRYPOINT ["/app/ng-gateway-bin"]
CMD ["--config", "/app/config/gateway.toml"]
```

> **离线 Docker 部署脚本 [`deploy/docker/scripts/package-offline.sh#L190-L216`](../../../deploy/docker/scripts/package-offline.sh#L190-L216) 必须同步修复的 3 项高危项**：
> 1. **删除 `--privileged=true`（`L206`）**——非特权镜像无需特权容器运行；串口盒子由现场按需附加 `--device /dev/ttyUSB0:/dev/ttyUSB0 --group-add dialout`；
> 2. **补齐四大核心卷**：在 `docker volume create` 与 `-v` 中新增 `gateway-secrets:/app/secrets`、`gateway-pki:/app/pki`、`gateway-config:/app/config`；
> 3. **端口对齐**：`-p "${GATEWAY_HTTP_PORT:-8978}:8978"`、`-p "${GATEWAY_HTTPS_PORT:-8979}:8979"`（同时将环境变量 `GATEWAY_WS_PORT` 正名为 `GATEWAY_HTTPS_PORT`）。

### 5.2 全新 `deploy/compose/docker-compose.single.yaml` 与 Prometheus HTTPS 抓取配置

对照现网仅挂 3 卷（漏挂 `secrets`/`pki`/`config`）且端口写死 `:5678/:5679` 的 [`docker-compose.single.yaml#L1-L24`](../../../deploy/compose/docker-compose.single.yaml#L1-L24)：

```yaml
# deploy/compose/docker-compose.single.yaml
#
# First-time bootstrap (initializes empty SQLite DB + unique master.key/signing.key):
#   docker compose -f deploy/compose/docker-compose.single.yaml --profile init run --rm gateway-init
#   docker compose -f deploy/compose/docker-compose.single.yaml up -d
#
# CRITICAL: NEVER remove or omit the `gateway-secrets` volume!
# Losing `/app/secrets/master.key` while retaining `gateway-data` triggers exit 78
# (installed_run.kek_fingerprint mismatch) to protect encrypted credentials from silent corruption.

services:
  gateway-init:
    profiles: ["init"]
    image: ${GATEWAY_IMAGE:-shiyuecamus/ng-gateway}:${GATEWAY_TAG:?Set the exact Gateway version without v}
    user: "10001:10001"
    command: ["--init-empty", "--config", "/app/config/gateway.toml"]
    environment:
      TZ: ${TZ:-Asia/Shanghai}
      NG__LIMITS__PROFILE: ${NG_LIMITS_PROFILE:-standard}
      NG__WEB__TLS__MODE: ${NG_WEB_TLS_MODE:-managed}
      NG__WEB__TLS__ALLOW_PLAINTEXT_HTTP: ${NG_ALLOW_PLAINTEXT_HTTP:-false}
    volumes:
      - gateway-data:/app/data
      - gateway-secrets:/app/secrets
      - gateway-pki:/app/pki
      - gateway-config:/app/config

  gateway:
    build:
      context: ../..
      dockerfile: deploy/docker/gateway.Dockerfile
      args:
        GATEWAY_VERSION: ${GATEWAY_TAG:?Set the exact Gateway version without v}
        HTTP_PROXY: ${HTTP_PROXY:-}
        HTTPS_PROXY: ${HTTPS_PROXY:-}
        NO_PROXY: ${NO_PROXY:-}
    image: ${GATEWAY_IMAGE:-shiyuecamus/ng-gateway}:${GATEWAY_TAG:?Set the exact Gateway version without v}
    user: "10001:10001"
    restart: unless-stopped
    stop_grace_period: 95s
    cap_drop:
      - ALL
    security_opt:
      - no-new-privileges:true
    environment:
      TZ: ${TZ:-Asia/Shanghai}
      NG__LIMITS__PROFILE: ${NG_LIMITS_PROFILE:-standard}
      NG__WEB__TLS__MODE: ${NG_WEB_TLS_MODE:-managed}
      NG__WEB__TLS__PORT: "8979"
      NG__WEB__TLS__ALLOW_PLAINTEXT_HTTP: ${NG_ALLOW_PLAINTEXT_HTTP:-false}
      NG__WEB__TLS__STORE: "/app/pki/web"
      NG__WEB__TLS__DNS_NAMES: ${NG_TLS_DNS_NAMES:-ng.local,localhost,gateway}
      NG__WEB__TLS__IP_ADDRESSES: ${NG_TLS_IP_ADDRESSES:-127.0.0.1}
    ports:
      - "${GATEWAY_HTTPS_PORT:-8979}:8979"
      # Plaintext 8978 only listens when NG_WEB_TLS_MODE=disabled or NG_ALLOW_PLAINTEXT_HTTP=true
      - "${GATEWAY_HTTP_PORT:-8978}:8978"
    volumes:
      # Four mandatory persistent volumes (data + secrets + pki + config)
      - gateway-data:/app/data
      - gateway-secrets:/app/secrets
      - gateway-pki:/app/pki
      - gateway-config:/app/config
      # Optional external .ngpkg plugin persistence
      - gateway-drivers:/app/drivers/custom
      - gateway-plugins:/app/plugins/custom

volumes:
  gateway-data:
  gateway-secrets:
  gateway-pki:
  gateway-config:
  gateway-drivers:
  gateway-plugins:
```

> **漏挂 `/app/secrets` 卷自检防呆闭环**：  
> 若运维误删 `gateway-secrets` 卷（或迁移 `docker-compose.yaml` 时漏写 `- gateway-secrets:/app/secrets`），重启容器时 `ng-gateway-bin` 读取 `gateway-data/ng-gateway.db` 发现 `installed_run` 已有记录且存在 `kek_fingerprint`，但 `/app/secrets/master.key` 缺失或指纹不匹配——程序**绝不静默生成新 `master.key`**，而是立刻输出明确排障日志并 **`exit 78`（`EX_CONFIG`）**：  
> `ERROR KEK fingerprint mismatch or missing /app/secrets/master.key for existing installation_id=<uuid>; verify persistent /app/secrets volume mount before restarting.`

#### Prometheus 抓取 HTTPS `8979/metrics` 示范（同步更新 [`prometheus.yml#L20-L35`](../../../deploy/compose/observability/prometheus/prometheus.yml#L20-L35) 与 [`prometheus.host.yml#L18-L25`](../../../deploy/compose/observability/prometheus/prometheus.host.yml#L18-L25)）

由于 `/metrics` 保持根路径同端口无鉴权，当开启 TLS 且默认关闭明文 `8978` 时，Prometheus 直接通过 HTTPS 抓取 `8979`：

```yaml
scrape_configs:
  # TLS-enabled production scrape on unified HTTPS port 8979 (plaintext 8978 is closed by default)
  - job_name: ng-gateway-docker-https
    scheme: https
    metrics_path: /metrics
    tls_config:
      # Production best practice: mount the managed/corporate CA certificate and verify server_name:
      # ca_file: /etc/prometheus/certs/gateway-ca.pem
      # server_name: gateway
      insecure_skip_verify: true   # Local self-signed lab demo only; replace with ca_file in production
    static_configs:
      - targets: ["gateway:8979"]
        labels:
          source: docker

  # Plaintext development scrape (ONLY when web.tls.mode=disabled or allow_plaintext_http=true)
  # - job_name: ng-gateway-docker-http
  #   scheme: http
  #   metrics_path: /metrics
  #   static_configs:
  #     - targets: ["gateway:8978"]
```

> 同步检查并批量对齐同目录下的 [`docker-compose.offline.yaml#L6-L11`](../../../deploy/compose/docker-compose.offline.yaml#L6-L11)、[`docker-compose.observability.yaml#L45-L50`](../../../deploy/compose/docker-compose.observability.yaml#L45-L50) 与 [`bench/docker-compose.yaml#L35-L42`](../../../deploy/compose/bench/docker-compose.yaml#L35-L42)：全部补挂 `gateway-secrets`、`gateway-pki`、`gateway-config`，端口全部迁至 `8978:8978` / `8979:8979`，`user: "10001:10001"`。

### 5.3 Kubernetes Helm Chart 完整重构设计（`deploy/helm/ng-gateway/`）

#### 1. `values.yaml` 瘦身与安全升级终版（对照现网 538 行 [`values.yaml`](../../../deploy/helm/ng-gateway/values.yaml#L1-L538)）

彻底清除现网 `L137-L380` 与 `L493-L510` 全部 **40+ 个已退役微配额键**及 3 组废弃配额告警开关，重构为默认非 root、强制 `secrets` 持久化、端口 `8978/8979` 统一、TLS 自适应的现代生产值文件：

```yaml
global:
  imageRegistry: ""
  imagePullPolicy: IfNotPresent
  imagePullSecrets: []
  storageClass: ""

gateway:
  enabled: true
  # Provision a fresh data PVC + secrets store via one-shot installation Job on `helm install`.
  initializeEmpty: false
  runtimeEnv:
    enabled: false

  image:
    registry: ""
    repository: shiyuecamus/ng-gateway
    tag: ""
    pullPolicy: ""

  # SQLite RWO PVC strictly supports replicaCount=1 with Recreate strategy.
  replicaCount: 1

  serviceAccount:
    create: true
    annotations: {}
    name: ""

  podAnnotations: {}

  # Non-root by default (matches Dockerfile UID/GID 10001:10001)
  podSecurityContext:
    runAsNonRoot: true
    runAsUser: 10001
    runAsGroup: 10001
    fsGroup: 10001
    fsGroupChangePolicy: OnRootMismatch

  securityContext:
    allowPrivilegeEscalation: false
    readOnlyRootFilesystem: false
    runAsNonRoot: true
    runAsUser: 10001
    runAsGroup: 10001
    capabilities:
      drop:
        - ALL

  # Aligned with Document 10 `standard` tier (MemoryMax=1024Mi)
  resources:
    requests:
      cpu: 250m
      memory: 256Mi
    limits:
      cpu: 2000m
      memory: 1024Mi

  # Probes automatically adapt to HTTPS :8979 when TLS is enabled and allowPlaintextHttp=false!
  livenessProbe:
    enabled: true
    path: /health/live
    initialDelaySeconds: 20
    periodSeconds: 10
    timeoutSeconds: 5
    failureThreshold: 3

  readinessProbe:
    enabled: true
    path: /health/ready
    initialDelaySeconds: 10
    periodSeconds: 5
    timeoutSeconds: 3
    failureThreshold: 3

  startupProbe:
    enabled: true
    path: /health/ready
    initialDelaySeconds: 0
    periodSeconds: 5
    timeoutSeconds: 3
    failureThreshold: 30

  service:
    type: ClusterIP
    httpPort: 8978
    httpsPort: 8979
    annotations: {}
    nodePort:
      http: 30080
      https: 30443

  # Clean 12-knob operator configuration (40+ retired ByteBudget/Quota keys permanently removed)
  config:
    logLevel: "info"
    timezone: "Asia/Shanghai"

    general:
      runtimeDir: "/app"
      startupTimeoutMs: 60000
      shutdownTimeoutMs: 60000
      workerThreads: 0

    limits:
      # Hardware preset profile: constrained | standard | high
      profile: "standard"
      memorySoftLimitMb: 768
      maxDbSizeMb: 512
      maxHttpConnections: 256
      maxHttpBodyMb: 2
      collectionTimeoutMs: 30000
      maxConcurrentCollections: 64
      controlMaxPending: 64
      northwardQueueCapacity: 4096

    security:
      masterKeyFile: "/app/secrets/master.key"
      signingKeyFile: "/app/secrets/signing.key"

    externalPlugins:
      signaturePolicy: "strict"
      trustDir: "/app/config/trusted-keys"
      maxPackageBytes: 67108864

    web:
      routerPrefix: "/api/v1"
      host: "0.0.0.0"
      port: 8978
      tls:
        mode: "disabled"             # disabled | provided | managed
        port: 8979
        allowPlaintextHttp: false    # When TLS is enabled, close plaintext 8978 by default!
        managed:
          existingClaim: ""          # Optional existing PVC; falls back to persistence.gatewayPki
          store: "/app/pki/web"
          dnsNames: ["ng.local", "localhost"]
          ipAddresses: ["127.0.0.1"]
        provided:
          certificate: ""
          privateKey: ""
      jwt:
        ttlSeconds: 3600
        issuer: "ng-gateway"
        audience: "ng-gateway-console"
      authentication:
        allowedWsOrigins: []

    db:
      sqlite:
        path: "ng-gateway.db"
        busyTimeoutMs: 5000
        maxReadConnections: 4

    logging:
      output:
        format: "json"
        includeSpanFields: true
        file:
          enabled: false             # Prefer stdout JSON in Kubernetes; enable if PVC log archive needed
          dir: "./logs"
          maxDays: 7
          maxTotalSizeMb: 512

  envFromSecrets: []
  nodeSelector: {}
  tolerations: []
  affinity: {}
  podDisruptionBudget:
    enabled: false
    minAvailable: 1
    maxUnavailable: ""
  autoscaling:
    enabled: false
    minReplicas: 1
    maxReplicas: 1

persistence:
  gatewayData:
    enabled: true
    storageClass: ""
    accessMode: ReadWriteOnce
    size: 10Gi
    annotations: {}

  # MANDATORY FOR PRODUCTION: separates master.key/signing.key from data snapshots!
  # Mode A (recommended): set `existingSecret` (K8s Secret containing keys `master.key` & `signing.key`, mounted 0400 read-only).
  # Mode B (auto-generated): leave `existingSecret` empty and set `storageClass` (or global.storageClass) to provision a dedicated 100Mi PVC.
  gatewaySecrets:
    enabled: true
    existingSecret: ""
    storageClass: ""
    accessMode: ReadWriteOnce
    size: 100Mi
    annotations: {}

  gatewayPki:
    enabled: true
    storageClass: ""
    accessMode: ReadWriteOnce
    size: 256Mi
    annotations: {}

  gatewayDrivers:
    enabled: true
    storageClass: ""
    accessMode: ReadWriteOnce
    size: 2Gi
    annotations: {}

  gatewayPlugins:
    enabled: true
    storageClass: ""
    accessMode: ReadWriteOnce
    size: 2Gi
    annotations: {}

observability:
  enabled: false
  prometheusOperator:
    selectorLabelKey: release
    selectorLabelValue: "kube-prometheus-stack"
  scrape:
    kind: ServiceMonitor             # ServiceMonitor | PodMonitor
    interval: 10s
    scrapeTimeout: 8s
    # Optional TLS client verification when scraping HTTPS :8979
    tlsConfig:
      insecureSkipVerify: true       # Override with ca.secret / ca.configMap + serverName in production
      serverName: ""
      ca: {}
    labels: {}
    annotations: {}
    metricRelabelings: []
    relabelings: []
  grafanaDashboards:
    enabled: true
    namespace: ""
    labels:
      grafana_dashboard: "1"
    annotations: {}
  alerts:
    enabled: true
    labels: {}
    annotations: {}
    thresholds:
      queueSaturationRatio: 0.8
      dropsPerSecond: 0.1
      reconnectPerMinute: 10
      publishSuccessRate: 0.95
```

#### 2. `values.schema.json` 重写要点（对照现网 [`values.schema.json#L1-L237`](../../../deploy/helm/ng-gateway/values.schema.json#L1-L237)）

- **彻底删除**：`gateway.config.general.runtime`（全部 10 个退役键）、`web.tls.pemLimits`、`web.tls.workLimits`；
- **新增严格校验**：
  - `gateway.config.limits.profile`：`enum: ["constrained", "standard", "high"]`；
  - `gateway.config.web.tls.allowPlaintextHttp`：`type: "boolean"`；
  - `gateway.config.general.shutdownTimeoutMs`：`minimum: 1000, maximum: 300000`；
  - 禁止传入已退役顶级字段（`nativeLibraries: false`、`extensionStore: false`），防旧版 `values.yaml` 静默漂移；
  - 当 `persistence.gatewayData` 启用持久化且 `persistence.gatewaySecrets` 既未配置 `existingSecret` 也未配置 `storageClass` 时，在 `deployment.yaml` 中直接 `fail` 阻断安装（**硬性堵死“数据持久化但密钥落入 `emptyDir`”的毁库陷阱！**）。

#### 3. 核心模板改动：`pvc.yaml`、`installation-job.yaml`、`deployment.yaml`、`service.yaml`

##### A. `templates/_helpers.tpl` 新增统一 TLS / 端口 / 密钥计算辅助函数

```gotmpl
{{/* Compute effective TLS / HTTP listener and probe scheme flags */}}
{{- define "ng-gateway.tlsEnabled" -}}
{{- $web := default (dict) .Values.gateway.config.web -}}
{{- $tls := default (dict) $web.tls -}}
{{- if ne (default "disabled" $tls.mode) "disabled" -}}true{{- end -}}
{{- end -}}

{{- define "ng-gateway.httpEnabled" -}}
{{- $web := default (dict) .Values.gateway.config.web -}}
{{- $tls := default (dict) $web.tls -}}
{{- $tlsEnabled := ne (default "disabled" $tls.mode) "disabled" -}}
{{- if or (not $tlsEnabled) (default false $tls.allowPlaintextHttp) -}}true{{- end -}}
{{- end -}}

{{- define "ng-gateway.probePort" -}}
{{- if include "ng-gateway.httpEnabled" . -}}http{{- else -}}https{{- end -}}
{{- end -}}

{{- define "ng-gateway.probeScheme" -}}
{{- if include "ng-gateway.httpEnabled" . -}}HTTP{{- else -}}HTTPS{{- end -}}
{{- end -}}

{{- define "ng-gateway.scrapeScheme" -}}
{{- if include "ng-gateway.httpEnabled" . -}}http{{- else -}}https{{- end -}}
{{- end -}}
```

##### B. `templates/pvc.yaml` 新增 `gateway-secrets` 与 `gateway-pki` 独立 PVC（仅当未指定 `existingSecret`/`existingClaim` 时自动创建）

```yaml
{{- $globalStorageClass := default "" .Values.global.storageClass }}
{{- $secretsSC := or (default "" .Values.persistence.gatewaySecrets.storageClass) $globalStorageClass }}
{{- if and .Values.gateway.enabled .Values.persistence.gatewaySecrets.enabled (not .Values.persistence.gatewaySecrets.existingSecret) $secretsSC }}
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: {{ include "ng-gateway.fullname" . }}-secrets
  labels:
    {{- include "ng-gateway.gateway.labels" . | nindent 4 }}
spec:
  accessModes:
    - {{ .Values.persistence.gatewaySecrets.accessMode }}
  storageClassName: {{ if eq "-" $secretsSC }}""{{ else }}{{ $secretsSC | quote }}{{ end }}
  resources:
    requests:
      storage: {{ .Values.persistence.gatewaySecrets.size }}
{{- end }}

{{- $pkiSC := or (default "" .Values.persistence.gatewayPki.storageClass) $globalStorageClass }}
{{- $managedClaim := default "" ((default (dict) ((default (dict) .Values.gateway.config.web).tls)).managed).existingClaim }}
{{- if and .Values.gateway.enabled .Values.persistence.gatewayPki.enabled (not $managedClaim) $pkiSC }}
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: {{ include "ng-gateway.fullname" . }}-pki
  labels:
    {{- include "ng-gateway.gateway.labels" . | nindent 4 }}
spec:
  accessModes:
    - {{ .Values.persistence.gatewayPki.accessMode }}
  storageClassName: {{ if eq "-" $pkiSC }}""{{ else }}{{ $pkiSC | quote }}{{ end }}
  resources:
    requests:
      storage: {{ .Values.persistence.gatewayPki.size }}
{{- end }}
```

##### C. `templates/deployment.yaml` 核心修复片段（对照现网 [`deployment.yaml#L60-L185`](../../../deploy/helm/ng-gateway/templates/deployment.yaml#L60-L185)）

```yaml
{{- $tlsEnabled := eq (include "ng-gateway.tlsEnabled" .) "true" }}
{{- $httpEnabled := eq (include "ng-gateway.httpEnabled" .) "true" }}
{{- $probePort := include "ng-gateway.probePort" . }}
{{- $probeScheme := include "ng-gateway.probeScheme" . }}
{{- $secretsExisting := default "" .Values.persistence.gatewaySecrets.existingSecret }}
{{- $secretsHasSC := or (default "" .Values.persistence.gatewaySecrets.storageClass) $globalStorageClass }}
{{- $secretsPersistent := and .Values.persistence.gatewaySecrets.enabled (or $secretsExisting $secretsHasSC) }}
{{- if and $gatewayDataClaim (not $secretsPersistent) }}
{{- fail "CRITICAL: gatewayData is backed by a PVC but gatewaySecrets is ephemeral! Configure persistence.gatewaySecrets.existingSecret or storageClass to prevent losing master.key on Pod restart." }}
{{- end }}

      # Ephemeral mode initContainer MUST mount BOTH /app/data and /app/secrets under UID 10001
      {{- if not $gatewayDataClaim }}
      initContainers:
        - name: install-ephemeral-database
          image: "{{ include "ng-gateway.gateway.image" . }}"
          imagePullPolicy: {{ include "ng-gateway.gateway.imagePullPolicy" . }}
          command: ["/app/ng-gateway-bin", "--init-empty", "--config", "/app/config/gateway.toml"]
          envFrom:
            - configMapRef:
                name: {{ include "ng-gateway.fullname" . }}-config
          securityContext:
            {{- toYaml .Values.gateway.securityContext | nindent 12 }}
          volumeMounts:
            - name: gateway-data
              mountPath: /app/data
            - name: gateway-secrets
              mountPath: /app/secrets
              {{- if $secretsExisting }}
              readOnly: true
              {{- end }}
      {{- end }}

      containers:
        - name: gateway
          securityContext:
            {{- toYaml .Values.gateway.securityContext | nindent 12 }}
          image: "{{ include "ng-gateway.gateway.image" . }}"
          imagePullPolicy: {{ include "ng-gateway.gateway.imagePullPolicy" . }}
          ports:
            {{- if $httpEnabled }}
            - name: http
              containerPort: {{ $httpPort }}
              protocol: TCP
            {{- end }}
            {{- if $tlsEnabled }}
            - name: https
              containerPort: {{ $httpsPort }}
              protocol: TCP
            {{- end }}
          {{- if .Values.gateway.livenessProbe.enabled }}
          livenessProbe:
            httpGet:
              path: {{ .Values.gateway.livenessProbe.path }}
              port: {{ $probePort }}
              scheme: {{ $probeScheme }}
            initialDelaySeconds: {{ .Values.gateway.livenessProbe.initialDelaySeconds }}
            periodSeconds: {{ .Values.gateway.livenessProbe.periodSeconds }}
            timeoutSeconds: {{ .Values.gateway.livenessProbe.timeoutSeconds }}
            failureThreshold: {{ .Values.gateway.livenessProbe.failureThreshold }}
          {{- end }}
          {{- if .Values.gateway.readinessProbe.enabled }}
          readinessProbe:
            httpGet:
              path: {{ .Values.gateway.readinessProbe.path }}
              port: {{ $probePort }}
              scheme: {{ $probeScheme }}
            initialDelaySeconds: {{ .Values.gateway.readinessProbe.initialDelaySeconds }}
            periodSeconds: {{ .Values.gateway.readinessProbe.periodSeconds }}
            timeoutSeconds: {{ .Values.gateway.readinessProbe.timeoutSeconds }}
            failureThreshold: {{ .Values.gateway.readinessProbe.failureThreshold }}
          {{- end }}
          {{- if .Values.gateway.startupProbe.enabled }}
          startupProbe:
            httpGet:
              path: {{ .Values.gateway.startupProbe.path }}
              port: {{ $probePort }}
              scheme: {{ $probeScheme }}
            initialDelaySeconds: {{ .Values.gateway.startupProbe.initialDelaySeconds }}
            periodSeconds: {{ .Values.gateway.startupProbe.periodSeconds }}
            timeoutSeconds: {{ .Values.gateway.startupProbe.timeoutSeconds }}
            failureThreshold: {{ .Values.gateway.startupProbe.failureThreshold }}
          {{- end }}
          volumeMounts:
            - name: gateway-data
              mountPath: /app/data
            - name: gateway-secrets
              mountPath: /app/secrets
              {{- if $secretsExisting }}
              readOnly: true
              {{- end }}
            - name: gateway-pki
              mountPath: /app/pki
            - name: gateway-drivers
              mountPath: /app/drivers/custom
            - name: gateway-plugins
              mountPath: /app/plugins/custom
      volumes:
        - name: gateway-secrets
          {{- if $secretsExisting }}
          secret:
            secretName: {{ $secretsExisting | quote }}
            defaultMode: 0400
          {{- else if $secretsHasSC }}
          persistentVolumeClaim:
            claimName: {{ include "ng-gateway.fullname" . }}-secrets
          {{- else }}
          emptyDir:
            medium: Memory
          {{- end }}
        - name: gateway-pki
          {{- if and $managedTls $tls.managed.existingClaim }}
          persistentVolumeClaim:
            claimName: {{ $tls.managed.existingClaim | quote }}
          {{- else if or (default "" .Values.persistence.gatewayPki.storageClass) $globalStorageClass }}
          persistentVolumeClaim:
            claimName: {{ include "ng-gateway.fullname" . }}-pki
          {{- else }}
          emptyDir: {}
          {{- end }}
```

> **`templates/installation-job.yaml`（对照 [`installation-job.yaml#L22-L45`](../../../deploy/helm/ng-gateway/templates/installation-job.yaml#L22-L45)）**：必须以与 `Deployment` 完全相同的 `podSecurityContext` (`10001:10001`) 与 `securityContext` 执行 `["/app/ng-gateway-bin", "--init-empty", "--config", "/app/config/gateway.toml"]`，且**必须同时挂载 `gateway-data`（`/app/data`）与 `gateway-secrets`（`/app/secrets`）**！如此 `--init-empty` 生成的 `master.key`/`signing.key` 与写入 `installed_run.kek_fingerprint` 的指纹才能被后续启动的主 Pod 100% 校验通过！  
> **`templates/service.yaml`（对照 [`service.yaml#L16-L36`](../../../deploy/helm/ng-gateway/templates/service.yaml#L16-L36)）**：用 `{{- if eq (include "ng-gateway.httpEnabled" .) "true" }}` 包裹 `http` 端口条目，当开启 TLS 且默认关闭明文时，Service 仅暴露 `https: 8979`。

#### 4. `templates/servicemonitor.yaml` 与 `templates/podmonitor.yaml`（TLS 自适应终版）

彻底修复现网 [`servicemonitor.yaml#L25-L30`](../../../deploy/helm/ng-gateway/templates/servicemonitor.yaml#L25-L30) 与 [`podmonitor.yaml#L25-L30`](../../../deploy/helm/ng-gateway/templates/podmonitor.yaml#L25-L30) 硬编码 `port: http` 导致开 TLS 关明文后 Prometheus 永久 `connection refused` 的致命缺陷：

```yaml
# deploy/helm/ng-gateway/templates/servicemonitor.yaml
{{- if and .Values.gateway.enabled .Values.observability.enabled (eq .Values.observability.scrape.kind "ServiceMonitor") }}
{{- if .Capabilities.APIVersions.Has "monitoring.coreos.com/v1" }}
{{- $scrapePort := include "ng-gateway.probePort" . }}
{{- $scrapeScheme := include "ng-gateway.scrapeScheme" . }}
apiVersion: monitoring.coreos.com/v1
kind: ServiceMonitor
metadata:
  name: {{ include "ng-gateway.fullname" . }}-servicemonitor
  labels:
    {{- include "ng-gateway.gateway.labels" . | nindent 4 }}
    {{- $k := .Values.observability.prometheusOperator.selectorLabelKey }}
    {{- $v := .Values.observability.prometheusOperator.selectorLabelValue }}
    {{- if and $k $v (not (hasKey (.Values.observability.scrape.labels | default dict) $k)) }}
    {{ $k }}: {{ $v | quote }}
    {{- end }}
    {{- with .Values.observability.scrape.labels }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
  {{- with .Values.observability.scrape.annotations }}
  annotations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
spec:
  selector:
    matchLabels:
      {{- include "ng-gateway.gateway.selectorLabels" . | nindent 6 }}
  endpoints:
    - port: {{ $scrapePort }}
      scheme: {{ $scrapeScheme }}
      interval: {{ .Values.observability.scrape.interval }}
      scrapeTimeout: {{ .Values.observability.scrape.scrapeTimeout }}
      path: /metrics
      {{- if eq $scrapeScheme "https" }}
      tlsConfig:
        {{- if .Values.observability.scrape.tlsConfig.ca }}
        ca:
          {{- toYaml .Values.observability.scrape.tlsConfig.ca | nindent 10 }}
        {{- end }}
        {{- if .Values.observability.scrape.tlsConfig.serverName }}
        serverName: {{ .Values.observability.scrape.tlsConfig.serverName | quote }}
        {{- end }}
        insecureSkipVerify: {{ default true .Values.observability.scrape.tlsConfig.insecureSkipVerify }}
      {{- end }}
      {{- with .Values.observability.scrape.metricRelabelings }}
      metricRelabelings:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with .Values.observability.scrape.relabelings }}
      relabelings:
        {{- toYaml . | nindent 8 }}
      {{- end }}
{{- end }}
{{- end }}
```

```yaml
# deploy/helm/ng-gateway/templates/podmonitor.yaml
{{- if and .Values.gateway.enabled .Values.observability.enabled (eq .Values.observability.scrape.kind "PodMonitor") }}
{{- if .Capabilities.APIVersions.Has "monitoring.coreos.com/v1" }}
{{- $scrapePort := include "ng-gateway.probePort" . }}
{{- $scrapeScheme := include "ng-gateway.scrapeScheme" . }}
apiVersion: monitoring.coreos.com/v1
kind: PodMonitor
metadata:
  name: {{ include "ng-gateway.fullname" . }}-podmonitor
  labels:
    {{- include "ng-gateway.gateway.labels" . | nindent 4 }}
    {{- $k := .Values.observability.prometheusOperator.selectorLabelKey }}
    {{- $v := .Values.observability.prometheusOperator.selectorLabelValue }}
    {{- if and $k $v (not (hasKey (.Values.observability.scrape.labels | default dict) $k)) }}
    {{ $k }}: {{ $v | quote }}
    {{- end }}
    {{- with .Values.observability.scrape.labels }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
  {{- with .Values.observability.scrape.annotations }}
  annotations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
spec:
  selector:
    matchLabels:
      {{- include "ng-gateway.gateway.selectorLabels" . | nindent 6 }}
  podMetricsEndpoints:
    - port: {{ $scrapePort }}
      scheme: {{ $scrapeScheme }}
      interval: {{ .Values.observability.scrape.interval }}
      scrapeTimeout: {{ .Values.observability.scrape.scrapeTimeout }}
      path: /metrics
      {{- if eq $scrapeScheme "https" }}
      tlsConfig:
        {{- if .Values.observability.scrape.tlsConfig.ca }}
        ca:
          {{- toYaml .Values.observability.scrape.tlsConfig.ca | nindent 10 }}
        {{- end }}
        {{- if .Values.observability.scrape.tlsConfig.serverName }}
        serverName: {{ .Values.observability.scrape.tlsConfig.serverName | quote }}
        {{- end }}
        insecureSkipVerify: {{ default true .Values.observability.scrape.tlsConfig.insecureSkipVerify }}
      {{- end }}
{{- end }}
{{- end }}
```

#### 5. `templates/configmap.yaml` 与 `templates/prometheusrule.yaml` 同步精简

- **`configmap.yaml`**：删除现网 [`configmap.yaml#L20-L110,L253-L370`](../../../deploy/helm/ng-gateway/templates/configmap.yaml#L20-L110) 全部 40+ 个退役 `NG__GENERAL__RUNTIME__*` / `NATIVE_LIBRARIES__*` / `CONTROL__*` / `SOUTHWARD__INGRESS_*` / `NORTHWARD__EXTENSION_STORE__*` / `AUTHENTICATION__*` / `DB__SQLITE__WRITER__*` 键；仅注入 `NG__GENERAL__*`、`NG__LIMITS__*`、`NG__SECURITY__*`、`NG__EXTERNAL_PLUGINS__*`、`NG__WEB__PORT`、`NG__WEB__TLS__MODE`、`NG__WEB__TLS__PORT`、`NG__WEB__TLS__ALLOW_PLAINTEXT_HTTP`、`NG__DB__SQLITE__*` 与 `NG__LOGGING__*`。
- **`prometheusrule.yaml`**：删除现网 [`prometheusrule.yaml#L83-L148`](../../../deploy/helm/ng-gateway/templates/prometheusrule.yaml#L83-L148) 全部 8 条退役的 `ExtensionStoreQuota` / `QuotaManagement` / `NorthwardAppQueueQuota` 告警；新增物理内存软熔断告警 `NGGatewayMemoryPressureWarning`（`ng_gateway_memory_pressure_level == 1 for 5m`）与 `NGGatewayMemoryPressureCritical`（`ng_gateway_memory_pressure_level == 2 for 1m`）。

---

## 6. macOS Homebrew Formula（`ng-gateway.rb.tmpl`）精简改造

### 6.1 改造范围与现网问题对照

现网 [`deploy/homebrew/Formula/ng-gateway.rb.tmpl#L28-L155`](../../../deploy/homebrew/Formula/ng-gateway.rb.tmpl#L28-L155) 与 [`deploy/homebrew/scripts/package-tarball.sh#L69-L105`](../../../deploy/homebrew/scripts/package-tarball.sh#L69-L105) 存在 5 处静态化阻塞缺陷：
1. `install` 钩子与 `bin/ng-gateway` 包装脚本每次启动都硬调 `libexec/verify-builtin.sh`（`L32, L37, L87`），并创建 `drivers/builtin` & `plugins/builtin` 软链（`L40-L76`）；
2. 未创建 `secrets/`（`0700`）与 `data/state/` 目录；
3. `package-tarball.sh#L72, L82-L96` 仍调用已废的 `verify-ui`、`--cohort-path-file`、`package stage` 并塞入 `verify-builtin.sh`；
4. macOS **不包含 `ng-netd`**（宿主机网络/Wi-Fi/AP 管理仅面向 Linux 工控机，macOS 端 UI 自动通过 `GET /api/v1/system/capabilities` 优雅隐藏网络页）；
5. 离线审厂工具 **`ng-iec61850-lint`** 单独作为可选独立 Formula（`brew install ng-iec61850-lint`）发布，不强绑在主网关 Formula 内。

### 6.2 权威终版 `deploy/homebrew/Formula/ng-gateway.rb.tmpl`

```ruby
require "shellwords"

class NgGateway < Formula
  desc "High-throughput industrial IoT gateway (all 14 built-in drivers/plugins statically linked)"
  homepage "https://github.com/shiyuecamus/ng-gateway"
  license "Apache-2.0"

  version "{{VERSION}}"

  on_macos do
    on_arm do
      url "{{URL_ARM64}}"
      sha256 "{{SHA256_ARM64}}"
    end

    on_intel do
      url "{{URL_AMD64}}"
      sha256 "{{SHA256_AMD64}}"
    end
  end

  def install
    # Single-binary packaging contract (no built-in .dylib modules, no verify-builtin.sh, no ng-netd).
    odie "Invalid tarball layout: missing gateway.toml or bin/ng-gateway-bin" unless
      (buildpath/"gateway.toml").file? && (buildpath/"bin/ng-gateway-bin").executable?

    libexec.install "bin/ng-gateway-bin"
    libexec.install "gateway.toml"
    libexec.install "LICENSE" if (buildpath/"LICENSE").file?

    runtime_dir = var/"lib/ng-gateway"
    runtime_dir.mkpath

    # Clean up obsolete builtin symlinks left over from pre-static versions.
    %w[drivers plugins].each do |kind|
      legacy_link = runtime_dir/kind/"builtin"
      legacy_link.unlink if legacy_link.symlink?
    end

    # Provision runtime FHS subdirectories (preserving user edits across upgrades).
    %w[
      config
      data
      data/state
      secrets
      certs
      pki/web
      pki/own
      pki/private
      logs
      drivers/custom
      plugins/custom
      plugins/extracted
    ].each do |subdir|
      (runtime_dir/subdir).mkpath
    end

    # Enforce strict 0700 permissions on secret and data directories.
    chmod 0700, runtime_dir/"secrets"
    chmod 0700, runtime_dir/"data"
    chmod 0700, runtime_dir/"data/state"
    chmod 0700, runtime_dir/"pki"
    chmod 0700, runtime_dir/"pki/private"

    # Preserve existing configuration on upgrades (support legacy runtime_dir/gateway.toml fallback).
    active_config = runtime_dir/"config/gateway.toml"
    legacy_config = runtime_dir/"gateway.toml"
    unless active_config.exist? || active_config.symlink?
      source = legacy_config.file? ? legacy_config : (libexec/"gateway.toml")
      active_config.write(source.read)
      chmod 0600, active_config
    end

    # Thin launcher wrapper forwarding all CLI flags (including --init-empty, --check-config, rotate-key).
    (bin/"ng-gateway").write <<~EOS
      #!/bin/bash
      set -euo pipefail
      libexec_dir=#{Shellwords.escape(libexec.to_s)}
      runtime_dir=#{Shellwords.escape(runtime_dir.to_s)}
      cd "$runtime_dir"
      exec "$libexec_dir/ng-gateway-bin" --config "$runtime_dir/config/gateway.toml" "$@"
    EOS
    chmod 0755, bin/"ng-gateway"
  end

  service do
    run [opt_bin/"ng-gateway"]
    keep_alive true
    working_dir var/"lib/ng-gateway"
    log_path var/"log/ng-gateway.log"
    error_log_path var/"log/ng-gateway.error.log"
  end

  def caveats
    runtime_dir = var/"lib/ng-gateway"
    <<~EOS
      NG Gateway has been installed (macOS standalone mode; host network daemon ng-netd is Linux-only).

      Runtime directory (working directory):
        #{runtime_dir}

      Configuration & critical directories:
        - Config:  #{runtime_dir}/config/gateway.toml
        - Data:    #{runtime_dir}/data (and data/state)
        - Secrets: #{runtime_dir}/secrets (0700; master.key & signing.key — BACK UP!)
        - PKI:     #{runtime_dir}/pki

      First installation only (creates empty SQLite DB + unique master.key + bootstrap admin):
        ng-gateway --init-empty

      Start/Stop/Restart background service:
        brew services start ng-gateway
        brew services restart ng-gateway
        brew services stop ng-gateway

      Health checks & Web UI (unified ports 8978 HTTP / 8979 HTTPS):
        - HTTPS (default when TLS is enabled; plaintext 8978 is closed):
            curl -kfsS https://127.0.0.1:8979/health/ready
            https://127.0.0.1:8979/
        - HTTP (only when web.tls.mode = "disabled" or allow_plaintext_http = true):
            curl -fsS http://127.0.0.1:8978/health/ready
            http://127.0.0.1:8978/

      Optional offline IEC 61850 SCL/NSD compliance CLI:
        brew install shiyuecamus/tap/ng-iec61850-lint
    EOS
  end

  test do
    assert_match "ng-gateway #{version}", shell_output("#{opt_bin}/ng-gateway --version", 0)
    assert_match "Configuration is valid", shell_output("#{opt_bin}/ng-gateway --check-config", 0)
  end
end
```

> **`package-tarball.sh` 同步精简**：删除 `verify-ui`、`--cohort-path-file`、`verify-builtin.sh` 打包与 15 个 `.dylib` 复制；直接运行 `cargo xtask stage-ui && cargo build --locked --release --target "${target_triple}" -p ng-gateway-bin --features ui-embedded`，打包单目录归档 `ng-gateway-v${VERSION}-darwin-${arch}.tar.gz`（仅含 `bin/ng-gateway-bin`、`gateway.toml`、`LICENSE`）。同步将 [`deploy/homebrew/resources/gateway.toml`](../../../deploy/homebrew/resources/gateway.toml#L1-L338) 精简至 12 键模板并统一 `allow_plaintext_http = false`。

---

## 7. `--init-empty` CLI 权威契约规范

### 7.1 为什么必须永久保留 `--init-empty`（工业数据安全铁律）

现网 [`ng-gateway-bin/src/main.rs#L90-L133`](../../../ng-gateway-bin/src/main.rs#L90-L133)、[`ng-gateway-app/src/installation.rs#L12-L28`](../../../ng-gateway-app/src/installation.rs#L12-L28) 与 [`ng-gateway-repository/src/persistence/installation/mod.rs#L36-L70`](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L36-L70) 已经建立了一条极有价值的工业安全防线：
- **正常启动（不带 `--init-empty`）**：要求已初始化的 SQLite 库与匹配的 `master.key` 必须存在；若磁盘未挂载、PVC 挂载错位或 DB 文件丢失，**严禁静默新建空库掩盖生产故障**，必须直接报错退出；
- **显式初始化（`--init-empty`）**：全平台 4 大部署形态统一使用同一条命令完成首启冷初始化：
  1. Linux 原生 / 产线黄金镜像：`ng-gateway-installation.service`（`User=ng-gateway`）；
  2. Kubernetes Helm：`installation-job.yaml`（持久化 PVC 首次安装）与 `deployment.yaml` ephemeral `initContainer`（非持久化测试）；
  3. Docker Compose：`--profile init run --rm gateway-init`；
  4. macOS Homebrew：用户首次运行 `ng-gateway --init-empty`。

### 7.2 命令签名与原子执行流水线

```bash
ng-gateway-bin --init-empty [--config <PATH>] [--if-empty]
```

| 参数 | 说明 |
| :--- | :--- |
| `--init-empty` | 初始化空白 SQLite 安装实例并生成所需主密钥与 bootstrap 管理员凭据，完成后立即退出（不启动 Web/南向/北向/插件）。与 `--check-config` 及 `rotate-key` 子命令互斥 |
| `--config <PATH>` | 配置文件路径（也可经环境变量 `NG_CONFIG` 指定；省略时读取当前工作目录 `gateway.toml`） |
| `--if-empty`（可选幂等旗标） | 若目标数据库已完成合法初始化且 `installed_run.kek_fingerprint` 与当前 `master.key` 匹配，直接返回退出码 `0`（无副作用，便于幂等重试）；不带此旗标时遇非空库严格返回 `65` 拒覆写 |

**严格 8 步原子执行序列（抗并发竞争、抗断电崩溃、零半成品残留）**：

1. **配置与路径安全预检**：解析并校验 `gateway.toml` + `NG__*` 环境变量；检验 `runtime_dir`、`data/`、`secrets/` 均非符号链接（`O_NOFOLLOW`），必要时以 `0700` 创建 `data/`、`data/state/`、`secrets/` 并验证 `secrets/` 属主为 `geteuid()` 且权限严格无 `0o077`（非同组/其他可读）；
2. **获取排他文件锁 `InstallationLock`**：在 `<runtime_dir>/data/.installation.lock`（`0600`）上调用非阻塞 `flock(LOCK_EX | LOCK_NB)`——若已有运行中的 `ng-gateway-bin` 或并发 `--init-empty` 进程持有该锁，立即返回退出码 **`73`**，绝不并发写库或争抢 KEK 创建；
3. **探测数据库现状**：以只读/检查方式查看 `<data>/ng-gateway.db`：
   - 若文件已存在且包含非 `sqlite_*` 用户对象：
     - 未传 `--if-empty` → 释放锁并直接返回退出码 **`65`**（`initialization requires an empty SQLite target`）；
     - 传了 `--if-empty` → 校验 `installed_run` 表完整性及 `master.key` 与 `installed_run.kek_fingerprint` 匹配；匹配则返回 **`0`**（幂等成功），失配或库损坏返回 **`78`** / **`65`**；
4. **原子初始化/校验 `secrets/master.key` 与 `secrets/signing.key`**：
   - **当 `master.key` 尚不存在时**：使用 `aws_lc_rs::rand::SystemRandom` 生成 256-bit 随机初始主密钥（`key_id = "k1"`），通过 `OpenOptions::create_new(true)`（`O_CREAT | O_EXCL`，mode `0600`）原子写入 `secrets/master.key` → `file.sync_all()` → `fsync(secrets/)`；
   - **当 `master.key` 已由运维/K8s Secret 预置时**（如 Helm `existingSecret` 只读挂载 `0400`）：校验其格式有效、属主合法且无组/其他读权限（`mode & 0o077 == 0`），直接复用该 KEK 而不覆写！
   - 同法原子初始化或校验独立 JWT 密钥 `secrets/signing.key`（`0600`，与 `master.key` 解耦），并计算 `signing_key_digest = SHA-256(signing_key)` 与 `kek_fingerprint = HMAC-SHA256(active_kek, "ng-gateway:kek-fingerprint:v1")`；
5. **SQLite 物理建库与 `sea-orm-migration` 全量迁移**：设置标准连接池 PRAGMA（`journal_mode = WAL`, `synchronous = FULL`, `foreign_keys = ON`, `auto_vacuum = INCREMENTAL`, `max_page_count`），在事务内执行 `Migrator::up(&db, None)` 建齐全部 **21 张核心 `STRICT` 表 + 2 个保护触发器**（[文档 05 §1.2](05-seaorm2-and-sqlite-storage-design.md#L170-L650)）及内置角色（含 `RoleGrant` 集合）、菜单（含 `id=20` 系统健康）、默认品牌种子；
6. **写入 `installed_run`（`slot = 0`）与初始管理员账号**：在单写事务内写入全新 UUIDv7 `installation_id`、`run_id`、`build_fingerprint`、`signing_key_digest`、`kek_key_id`、`kek_fingerprint`；使用 `argon2id` 为初始 `admin` 账户哈希 CSPRNG 随机 20 字符强密码（严格满足 `>= 15` 位安全红线）并落库；
7. **原子落盘一次性管理员凭据**：以 `0700` 创建 `<data>/ng-gateway.db.identity/`，通过临时文件（`0600`）→ `sync_all()` → 原子 `rename` → 父目录 `fsync` 发布 `bootstrap-admin.json`（含 `installation_id`, `username`, `password`, `created_at`），终端仅打印该受保护路径（**严禁把明文密码输出到 stdout/journald 日志！**）；
8. **完整落盘收尾**：执行 `PRAGMA wal_checkpoint(TRUNCATE)`、关闭连接池、释放 `InstallationLock`、返回退出码 **`0`**。

> **断电与中途崩溃恢复语义**：
> - 若步骤 5–6 建表或迁移中途断电，SQLite 事务回滚；下次开机因 `.installation-pending` 尚未清除且 `ng-gateway.db` 为空/无完整 `installed_run`，`ng-gateway-installation.service` 重新运行 `--init-empty` 时可安全复用步骤 4 已落盘的 `master.key` 并重新提交干净数据库；
> - 若步骤 7 完成后、移除 `.installation-pending` 前断电，下次启动时 `ng-gateway-installation.service` 的 `if ! test -s data/ng-gateway.db` 分支直接跳过并经 `ExecStartPost` 清除 `.installation-pending`，随后主进程 `ng-gateway.service` 独立校验 `installed_run.kek_fingerprint` 通过并正常启动！

### 7.3 权威退出码契约表

| 退出码 | 常量名 | 含义与触发条件 | 运维 / 编排层标准响应 |
| :---: | :--- | :--- | :--- |
| **`0`** | `OK` | 空白数据库、KEK/JWT 密钥、`installed_run` 与 bootstrap 凭据全部初始化成功（或 `--if-empty` 校验已完好存在） | 继续启动 `ng-gateway.service` / 删除 `.installation-pending` |
| **`2`** | `CLI_USAGE` | 命令行参数非法（如同时传 `--init-empty` 与 `--check-config`） | 修正启动参数 |
| **`64`** | `EX_USAGE_CONFIG` | `gateway.toml` 或 `NG__*` 配置解析/校验失败（如非法端口、退役配置键或越界限额） | 修复配置后再试 |
| **`65`** | `EX_DATAERR_NONEMPTY` | 目标数据库非空（未传 `--if-empty`）或存在残缺/被篡改的库对象 | 防止误覆写生产库，人工核查 `/var/lib/ng-gateway/data/` |
| **`73`** | `EX_CANTCREAT_LOCKED` | 获取 `InstallationLock` 失败（网关主进程或另一初始化进程正在运行） | 停止冲突进程后重试 |
| **`74`** | `EX_IOERR_FS` | 目录为符号链接、`EACCES` 权限不足、磁盘满、或 `secrets/`/`master.key` 权限不满足 `0700`/`0600` | 修复目录属主（`ng-gateway:ng-gateway`）与权限 |
| **`78`** | `EX_CONFIG_KEK_MISMATCH` | 预置 `master.key` 格式损坏，或 `--if-empty` 下现有 `installed_run.kek_fingerprint` 与 `master.key` 不匹配 | 立即检查 `secrets/` 卷挂载与备份密钥，严禁强删重建 |

---

## 8. Stage 4–6 打包部署迁移步骤与端到端实机/容器验收清单

### 8.1 Stage 4–6 分步实施路线图（对齐文档 00 v4.0 原子会话）

| 归属 Stage / 会话 | 执行顺序与核心改造项 | 依赖前置 | 产出验证产物 |
| :--- | :--- | :--- | :--- |
| **`Stage 4 (S4.4)`**<br/>*(Step 1：组合根、CLI 契约与去旧 FFI)* | 落地合并组合根 `ng-gateway-bin`（4 档 Cargo Feature 矩阵静态装配 14 内置驱动/插件、cgroup v2 `host/` 叶节点自迁移）；落地新版 `ng-gateway-bin --init-empty`（接 `sea-orm-migration` + `secrets/master.key` + `secrets/signing.key` + `installed_run.kek_fingerprint` + `InstallationLock`）与 `ng-gateway-bin rotate-key`；物理删除 35k `native` FFI 与 15 个内置 `.so`/`.dylib` | `S3.1`（21 表与 AES-256-GCM 加密）+ `S3.3–S3.5`（14 驱动静态化）+ `S4.3`（`ng-gateway-core`） | 4 档 Feature 矩阵均可独立编译；单一 Tokio Runtime；集成测试验证 `--init-empty` `exit 0 / 65 / 73 / 74 / 78` 全部路径 |
| **`Stage 5 (S5.4 · Step 2a)`**<br/>*(Linux `nfpm` DEB/RPM 与非 root systemd)* | 重写 `ng-gateway-xtask` `package linux / macos / iec61850-lint`；同步重写 `deploy/linux/{nfpm,systemd,polkit,sysctl,resources,scripts/hooks,scripts/runtime}`（非 root `User=ng-gateway` `postinstall`/`preremove` 权限迁移，**严禁 `ProtectControlGroups=true`**）；物理删除 `verify-builtin.sh` | `S4.7`（M3 Gate）+ `S2.8`（`ng-netd`）+ `S2.9`（`ng-iec61850-lint`）+ `S3.4`（纯 Rust `AF_PACKET`） | 产出无 `libpcap0.8`、无 `.so` 的 `.deb` 与 `.rpm` 及独立 `ng-iec61850-lint` 包 |
| **`Stage 5 (S5.4 · Step 2b)`**<br/>*(产线黄金镜像脚本与 SOP)* | 升级产线脚本 `golden-sanitize.sh`（**强清 `secrets/master.key`、`secrets/signing.key` 与 `data/ng-gateway.db*`**）、`verify-empty-root.sh`、`init-network.sh`、`first-boot-resize.sh`、`verify-image.sh` 与 [`FLASH-SOP.md`](../../../deploy/linux/scripts/factory/FLASH-SOP.md#L120-L150)（更新 QA 端口与 HTTPS 检查说明） | Step 2a Linux DEB 包就绪 | `verify-empty-root.sh` 零密钥残留正反例门禁全通，具备 RK3588 母盘制镜条件 |
| **`Stage 5 (S5.4 · Step 2c)`**<br/>*(Docker / Compose / Helm 与现代 `release.yml`)* | 切换 `deploy/docker/gateway.Dockerfile`、`deploy/docker/resources/gateway.toml`、`deploy/docker/scripts/package-offline.sh`、`deploy/compose/*.yaml`、Prometheus 抓取配置及全部 `deploy/helm/ng-gateway/` 模板与 `values.schema.json`（持久化 `/app/secrets` PVC + `kek_fingerprint` `exit 78` 防呆 + TLS 自适应 Monitor）；上线现代 `release.yml`（SLSA + SBOM + Cosign OIDC） | `S4.5`（Axum + `8978/8979` + TLS 关明文）+ `S4.7`（M3 Gate） | `docker buildx` 双架构镜像 + Compose 漏挂 `secrets/` `exit 78` 验证 + `helm lint/template` 双 TLS 模式验证 |
| **`Stage 5 (S5.4 · Step 2d)`**<br/>*(macOS Homebrew Formula)* | 切换 `deploy/homebrew/Formula/ng-gateway.rb.tmpl`、`package-tarball.sh`、`deploy/homebrew/resources/gateway.toml` 及可选 `ng-iec61850-lint.rb` | `S4.4` + `S4.7`（M3 Gate） | Formula 渲染与 macOS ARM64 tarball 构建校验通过 |
| **`Stage 6 (S6.1 · M4 Gate)`**<br/>*(端到端实机 / 容器 / 产线验收与 `v1.0.0` GA)* | 执行 §8.2 全部 A–E 项端到端实机与容器验收：RK3588 实机母盘脱敏 → 制镜 → 2 台实机刷机唯一 KEK 实测；Docker Compose / Kind / K3s 实测；macOS ARM64 真机 `brew install` → `--init-empty` → `brew services start` 验收；合并 `refactor/v1` → `main`（UI-First）并正式发布 `v1.0.0` GA | `S5.2–S5.5` 全绿 | M4 Gate 全绿：双机独立 KEK + `exit 78` 负例 + 非 root 升级 + 全渠道签名/SBOM 演练 100% 通过 |

### 8.2 端到端实机 / 容器 / 产线验收门禁清单（含正例与负例红队断言）

每一条验收项均须在对应真实目标环境留存执行命令与退出码摘要（严格遵循 [build-artifacts.md](../../../docs/architecture/build-artifacts.md) 留存规则，不保留多余构建目录）：

#### A. Linux DEB/RPM 安装、非 root 降权与存量原地升级验收
- [ ] **零 `libpcap` 与零 `.so` 静态纯度验证**：
  - `dpkg-deb -c ng-gateway_*.deb | grep -E '\.so$|verify-builtin\.sh|libpcap'` 返回 **0 行**；
  - `dpkg-deb -f ng-gateway_*.deb Depends` 不包含 `libpcap0.8`；
  - `ldd /opt/ng-gateway/bin/ng-gateway-bin | grep -i pcap` 返回 **0 行**。
- [ ] **非 root 进程、串口组与 cgroup v2 委派验证**：
  - `ps -o user=,group=,supgrp=,comm= -p "$(systemctl show -p MainPID --value ng-gateway.service)"` 精确输出 `ng-gateway ng-gateway dialout ng-gateway-bin`；
  - `cat /proc/"$(systemctl show -p MainPID --value ng-gateway.service)"/cgroup` 确认主进程已自迁移至 `.../ng-gateway.service/host` 叶节点，且 `.../ng-gateway.service/cgroup.subtree_control` 包含 `memory cpu pids`（零 `EBUSY`/`EROFS`）；
  - `systemctl show -p ProtectControlGroups --value ng-gateway.service` 输出 `no`。
- [ ] **`ng-netd` 最小权限与 `SO_PEERCRED` 负例攻防验证**：
  - `stat -c '%U:%G:%a' /run/ng-netd/api.sock` 输出 `ng-netd:ng-gateway:660`；
  - **正例**：通过 Web API（`SYSTEM_ADMIN` JWT）调 `GET /api/v1/network/capabilities` 返回 `200` 且 `supported: true`；
  - **负例（红队必测）**：以同 UID 模拟恶意外部插件执行 `sudo -u ng-gateway curl --unix-socket /run/ng-netd/api.sock http://localhost/v1/interfaces`，必须被 `ng-netd` `SO_PEERCRED` PID/exe 核验立即**断连拒绝**（`ECONNRESET` / `PermissionDenied`）！
- [ ] **无特权 ICMP Ping 验证**：以非 root `ng-gateway` 调 `POST /api/v1/net-debug/ping` 探测局域网 PLC IP 返回有效 RTT（确认 `sysctl net.ipv4.ping_group_range` 生效）。
- [ ] **老版本 `root -> ng-gateway` 原地升级验证**：在预装旧版（`root:root 0600` 的 `gateway.toml` / `ng-gateway.db` / `ap/hostapd.conf`）的测试机上执行 `dpkg -i` / `rpm -Uvh` 新版包，验证：① 旧库与配置无损保留；② 目录属主全部自动迁移为 `ng-gateway:ng-gateway`（`ap/` 为 `ng-netd:ng-gateway`）；③ 新服务正常启动且既有通道/账号可用。

#### B. 产线黄金镜像安全闭环验收（零共享 `master.key` 硬门禁）
- [ ] **负例（防共享密钥门禁有效性验证）**：在执行完 `golden-sanitize.sh` 的根文件系统内，人为放回一个伪造文件 `touch /var/lib/ng-gateway/secrets/master.key`，随后执行 `bash /opt/ng-gateway/scripts/verify-empty-root.sh /`——**必须返回非 0 退出码并报错 `CRITICAL: per-device secret or runtime file remains at /var/lib/ng-gateway/secrets/master.key`**！
- [ ] **负例（防 `root` 权限遗留验证）**：人为将 `/var/lib/ng-gateway/config/gateway.toml` 改为 `chown root:root`，执行 `verify-empty-root.sh /`——**必须返回非 0 退出码阻断制镜**！
- [ ] **正例（双机独立刷机密钥唯一性实测）**：由同一份 `.img` 刷入 **设备 A** 与 **设备 B**，各自首次通电完成后分别执行 `sudo bash /opt/ng-gateway/scripts/verify-image.sh --golden-machine-id <母盘MID> --golden-kek-fingerprint <母盘KEK_FP>`：
  - 两台设备均输出 `Overall: PASS`；
  - 核验两台设备的 `/etc/machine-id`、`/var/lib/ng-gateway/secrets/master.key`（SHA-256）、`installed_run.kek_fingerprint`、`secrets/signing.key` 与 AP SSID **100% 互不相同**；
  - 核验 HTTPS `8979/health/ready` 返回 `200` 且明文 `8978` 拒绝连接（`ECONNREFUSED`）。

#### C. Docker / Docker Compose 验收
- [ ] **多架构与非 root 验证**：`docker run --rm --entrypoint id <image>` 精确输出 `uid=10001(ng-gateway) gid=10001(ng-gateway)`；镜像 `linux/amd64` 与 `linux/arm64` 均构建通过且 `ldd` 零 `libpcap`。
- [ ] **正例（容器重建凭证存活）**：按 Compose 执行 `--profile init run --rm gateway-init` → `up -d` → 录入 1 条含密码的 MQTT 北向 App → 执行 `docker compose up -d --force-recreate` → 容器重启后服务健康且 MQTT 凭据自动解密正常连线；浏览器登录控制台确认左侧无「网络配置」菜单且零报错。
- [ ] **负例（漏挂 `secrets` 卷防呆自检）**：保持 `gateway-data` 卷不变，故意移除 `gateway-secrets` 卷后重启容器——主进程**必须以退出码 `78` 立即退出并打印 `kek_fingerprint` 失配告警**，且绝不自动新建覆盖性的空 `master.key`！

#### D. Kubernetes Helm Chart 验收
- [ ] **模板静态与 Schema 门禁**：`helm lint deploy/helm/ng-gateway` 零警告通过；尝试注入已退役键 `gateway.config.general.runtime.managedBytes=1` 触发 `values.schema.json` 硬拒绝；尝试开启持久化 `gatewayData` 但不配 `gatewaySecrets` 触发模板 `fail` 硬阻断。
- [ ] **双 TLS 模式全模板渲染与 Kind/K3s 实测**：
  - **模式 1（`web.tls.mode=disabled`）**：渲染出的 `Deployment`、`Service`、`ServiceMonitor`、`PodMonitor` 全部指向 `port: http` (`8978`) + `scheme: HTTP/http`；
  - **模式 2（`web.tls.mode=managed`, `allowPlaintextHttp=false`）**：渲染出的 `Deployment` 容器端口无 `8978` 仅含 `https: 8979`，三大探针全为 `scheme: HTTPS` + `port: https`，`Service` 仅暴露 `8979`，`ServiceMonitor`/`PodMonitor` 自动切换 `port: https` + `scheme: https` + `tlsConfig`；
  - **初始化 Job 验证**：启用 `initializeEmpty=true` + PVC，验证 `installation-job` 同时挂载 `/app/data` 与 `/app/secrets` 以 `UID 10001` 退出码 `0` 完结，随后主 Pod 零重启进入 `1/1 Ready`。

#### E. macOS Homebrew 与离线 CLI 验收
- [ ] **Homebrew 主包验收**：在 macOS 上通过生成的 Formula 执行 `brew install` → `ng-gateway --init-empty` → `brew services start ng-gateway`；验证无 `verify-builtin.sh`、无 `.dylib`、`secrets/master.key` 权限为 `0600`、`https://127.0.0.1:8979/health/ready` 返回 `200`、UI 优雅隐藏宿主机网络菜单。
- [ ] **独立离线 CLI 验收**：独立下载/安装 `ng-iec61850-lint`，离线运行 `ng-iec61850-lint validate-xsd --scl sample.scd` 返回预期合规报告，确认主网关 DEB/RPM 与 Docker 镜像中不含 `ng-iec61850-lint` 与 XSD 文件。
