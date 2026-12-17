# Linux Packaging And Factory Flow

`deploy/linux/` 负责 Linux 平台的三类事情：

1. **打包**：把 `ng-gateway` 构造成 `.deb` / `.rpm`
2. **运行时安装**：定义设备安装后的 `/opt/ng-gateway`、`/etc/ng-gateway`、`/var/lib/ng-gateway` 布局
3. **工厂量产**：黄金样机封板、镜像导出、烧录、QA 校验

这三类职责的生命周期不同，所以脚本目录按职责做了分层，但**不会为了分层而增加设备运行时路径复杂度**：

- `packaging/`：CI / 发布入口
- `factory/`：工厂 / 量产工具
- `runtime/`：仓库中的运行时脚本源码
- `shared/`：运行时 / 工厂共享函数
- `hooks/`：包管理器 hook

## 目录分层

```text
deploy/linux/
├── README.md
├── nfpm/                        # nfpm 模板
├── resources/                   # 默认配置资源
├── systemd/                     # systemd unit 模板
└── scripts/
    ├── packaging/               # 打包入口（仓库/CI 使用）
    │   ├── package.sh
    │   ├── stage-rootfs.sh
    │   └── render-nfpm-config.sh
    ├── factory/                 # 工厂/量产工具（样机/工位使用）
    │   ├── golden-sanitize.sh
    │   ├── create-golden-image.sh
    │   └── flash-image.sh
    ├── hooks/                   # 包管理器 hook
    │   ├── postinstall.sh
    │   ├── preremove.sh
    │   └── postremove.sh
    ├── runtime/                 # 运行时脚本源码（仓库内）
    │   ├── init-network.sh
    │   ├── ap-setup.sh
    │   ├── ap-teardown.sh
    │   ├── ap-auto-provision.sh
    │   ├── first-boot-resize.sh
    │   └── verify-image.sh
    └── shared/
        └── _common.sh
```

## 分层原则

| 层级 | 典型脚本 | 谁来执行 | 是否进入最终设备安装产物 |
| --- | --- | --- | --- |
| `packaging/` | `package.sh`、`stage-rootfs.sh` | CI / 发布工程师 | 否 |
| `factory/` | `golden-sanitize.sh`、`create-golden-image.sh`、`flash-image.sh` | 工厂 / 工位 / 样机制作人员 | 否 |
| `runtime/` | `init-network.sh`、`first-boot-resize.sh`、`verify-image.sh` | 安装脚本 / systemd / QA | 其产物会进入设备 |
| `shared/` | `_common.sh` | 运行时 / 工厂脚本共享 | 会以 `_common.sh` 名称进入设备 |
| `hooks/` | `postinstall.sh`、`preremove.sh`、`postremove.sh` | `dpkg` / `rpm` / `nfpm` | 以 hook 形式引用 |

关键规则：

- **只有设备运行真正依赖的脚本**才会被 `stage-rootfs.sh` 复制到 `/opt/ng-gateway/scripts`
- **工厂工具**保留在仓库、SD 制作系统或工位环境，不默认塞进最终设备
- **不保留兼容 wrapper**，仓库内统一使用 canonical 路径

## Canonical 入口

推荐以后优先使用这些路径：

### 打包

在 Linux 构建机上安装 `curl`、`jq` 和 GNU tar。生成 RPM 还需要 `rpm` 和 `rpm2cpio`。打包入口为本次作业准备经过核验的 nFPM，无须全局安装 Go 或 nFPM。离线环境可用 `NFPM_SOURCE_ARCHIVE` 指定[官方发布页](https://github.com/goreleaser/nfpm/releases)上的原始 Linux 压缩包。交叉构建时按**构建机**选工具包，按 `TARGET_TRIPLE` 选网关产物。两者可以使用不同的 CPU 架构。

```bash
# 同架构的两个包从一次构建产生
TARGET_TRIPLE=aarch64-unknown-linux-gnu bash deploy/linux/scripts/packaging/package.sh --format both

# 单独打包时显式核对格式的架构名
TARGET_TRIPLE=x86_64-unknown-linux-gnu PKG_ARCH=amd64 bash deploy/linux/scripts/packaging/package.sh --format deb
TARGET_TRIPLE=x86_64-unknown-linux-gnu PKG_ARCH=x86_64 bash deploy/linux/scripts/packaging/package.sh --format rpm
```

### 工厂工具

```bash
bash deploy/linux/scripts/factory/golden-sanitize.sh
bash deploy/linux/scripts/factory/create-golden-image.sh --help
bash deploy/linux/scripts/factory/flash-image.sh --help
```

### 运行时/设备侧

```bash
/opt/ng-gateway/scripts/init-network.sh
/opt/ng-gateway/scripts/first-boot-resize.sh
/opt/ng-gateway/scripts/verify-image.sh
```

## 设备安装后的实际布局

包安装完成后，运行时关注的是这套目录，而不是仓库里的 `deploy/linux/scripts/`：

```text
/opt/ng-gateway/
├── bin/ng-gateway-bin
├── gateway.toml
├── drivers/builtin/
├── plugins/builtin/
├── systemd/
│   ├── ng-gateway.service
│   ├── ng-gateway-ap-setup.service
│   ├── ng-gateway-hostapd.service
│   ├── ng-gateway-dnsmasq.service
│   ├── ng-gateway-ap-auto.service
│   └── ng-gateway-first-boot.service
└── scripts/
    ├── _common.sh
    ├── init-network.sh
    ├── ap-setup.sh
    ├── ap-teardown.sh
    ├── ap-auto-provision.sh
    ├── first-boot-resize.sh
    └── verify-image.sh
```

运行期不会默认携带这些工厂工具：

- `golden-sanitize.sh`
- `create-golden-image.sh`
- `flash-image.sh`

## 打包链路

### `.deb` / `.rpm` 生成

```text
check-build.yml / release-publish.yml
  └─ deploy/linux/scripts/packaging/package.sh
      ├─ cargo xtask package nfpm
      ├─ deploy/linux/scripts/packaging/stage-rootfs.sh
      ├─ deploy/linux/scripts/packaging/render-nfpm-config.sh
      ├─ nfpm/*.tmpl
      ├─ deploy/linux/scripts/hooks/postinstall.sh
      ├─ deploy/linux/scripts/hooks/preremove.sh
      └─ deploy/linux/scripts/hooks/postremove.sh
```

#### 复核或升级打包器

[nFPM 工具选择](../../ng-gateway-xtask/src/package/nfpm/mod.rs)统一维护发行版本和两个 Linux 宿主归档的 SHA-256。在线下载和离线读取都在解压前核验同一份字节，再校验唯一的 `nfpm` 可执行文件及其 ELF 架构。指定归档不合格时直接退出。构建结束后随私有目录回收该程序。

升级时将发布页的资产摘要和官方 `checksums.txt` 逐文件对照，用同一份安装载荷比较两个版本生成的包头、依赖、文件权限、内容和安装钩子。在隔离目标中检查实际安装、重启、重装和移除，确认配置和数据库按约定保留。已有工具产生的历史包保持原样。

旧版 nFPM 2.44.1 使用的 [rpmpack](https://github.com/google/rpmpack/blob/v0.7.1/rpm.go) 以各文件正文的字节和填写归档长度。[RPM 4.18 的转换器](https://github.com/rpm-software-management/rpm/blob/rpm-4.18.0-release/rpm2cpio.c)按整个解压流判断成功，字节数还包括 CPIO 头、路径、填充和尾记录。[nFPM 2.48.0 更换了 RPM 实现](https://github.com/goreleaser/nfpm/releases/tag/v2.48.0)。打包入口在公开输出文件前要求 `rpm2cpio` 正常退出，且实际流长度等于 RPM 头中的 `LONGARCHIVESIZE`。

### `stage-rootfs.sh` 负责什么

- 构建 Linux 目标二进制
- 暂存 `/opt/ng-gateway` 安装区内容
- 拷贝内置 drivers/plugins
- 拷贝运行时 systemd unit
- 只拷贝运行期脚本到 `/opt/ng-gateway/scripts`

## 运行时链路

### 正常安装

```text
apt install ./ng-gateway_*.deb
  └─ postinstall.sh
      ├─ 初始化 /etc/ng-gateway 和 /var/lib/ng-gateway
      ├─ 调用 /opt/ng-gateway/scripts/init-network.sh
      ├─ 部署并 enable first-boot service
      └─ enable/start ng-gateway.service
```

在主仓运行 `cargo xtask package version --target aarch64-unknown-linux-gnu`，读取产品和发行包的版本。打包器需要 jq。`PKG_VERSION` 只可断言产品版本。以 `0.4.0-rc.1` 为例，DEB 与 RPM 的 Version 为 `0.4.0~rc.1`，RPM Release 为 `1`。用 `dpkg-deb -f` 和 `rpm -qp` 验证实际包头与架构，并在隔离目标上确认 `ng-gateway-bin --version`。协议标识 `boot` 独立维护。详见[升级与恢复](../sdk-release-and-platform-validation.md#产品版本如何升级)。

配置软件包时会先校验宿主、14 个内置模块及包内 XSD 校验器的 SHA-256。XSD 校验范围包括可执行文件、版权和构建清单。运行目录的
`drivers/builtin` 和 `plugins/builtin` 指向 `/opt/ng-gateway` 中的软件包目录。
首次迁移会将旧内置目录保留为相邻的 `builtin.pre-package`。如果迁移中断，
可重新配置同一个软件包，已有链接和已保留目录可继续使用。系统服务会在
每次启动前重新核对制品摘要和两个目录的指向。

系统服务从 `/var/lib/ng-gateway/config/gateway.toml` 启动。安装时只在活动文件缺失的情况下导入旧
`/etc/ng-gateway/gateway.toml` 或包内模板。运行中的设置和配额保存到活动文件所在目录。
AP 生成文件由 `/var/lib/ng-gateway/ap/` 承载，供手机配网和运行时 AP 管理共同使用。

在线配置时，systemd 重载、启用或启动 Gateway 失败会使配置脚本返回非零状态。启动请求
完成后，可通过 `/health/ready` 确认网关已就绪。首次初始化管理员时，Gateway 会在启动
日志中报告受保护的 `bootstrap-admin.json` 路径，其中保存一次性登录凭据。

离线安装只在目标根内启用服务单元，并记录待处理的 AP 初始化。目标启动后，
`ng-gateway-ap-bootstrap.service` 执行初始化，成功后清除标记，失败时保留标记以便重试。
新安装使用一次性的 `.installation-pending` 标记。目标机的 `ng-gateway-installation.service` 在首次启动前初始化空库。自定义配置的首次安装可在运行目录中执行 `/opt/ng-gateway/bin/ng-gateway-bin --init-empty --config /var/lib/ng-gateway/config/gateway.toml`。已有安装在每次启动时验证数据库格式和 DDL；旧格式需要使用匹配的程序与数据库快照。

普通离线安装已标记工厂首次启动步骤完成，延迟 AP 初始化不会扩展分区或重置系统身份。
RPM 离线根应与宿主的 `/run/systemd` 隔离。Oracle Linux 的 `systemd` 软件包自带文件触发器，检测到 `/run/systemd/system` 时会独立发出重载请求。

`ng-gateway.service` 将停机信号发给 Gateway 主进程，由主进程排空其子任务。
systemd 最多等待 301 秒，覆盖应用允许的 300 秒停机预算。主进程退出或超时时，
systemd 会清理服务组中剩余的进程。

在使用 systemd 的运行环境中，包的预移除脚本先确认 Gateway 主服务已停止。
状态查询或停机失败会中止后续清理。

安装本版后，Debian 升级钩子只停止并确认 Gateway 主服务，保留 AP 配置、服务单元及启用状态。最后一次移除软件包仍会执行原有清理。
从将 AP 文件放在 `/etc/ng-gateway/` 的版本升级时，可在维护窗口保存原有 `ap-env`、`hostapd.conf` 和
`dnsmasq-ap.conf`。如需继续使用该组 AP 配置，在运行新包配置步骤前将三份文件一并导入
`/var/lib/ng-gateway/ap/`，目录权限设为 `0700`，文件权限设为 `0600`。

RPM 在解包前确认旧 Gateway 已停止，并在 `%posttrans` 完成配置和启动。
从本版起，RPM 被替换时保留共享运行资源，最后一次卸载仍执行清理。
Oracle Linux 9.8 的 `rpm` 可在记录 `%posttrans` 失败警告后仍以 0 退出。
遇到该警告时，修复日志所示的原因，用同一个包执行 `rpm --reinstall <包路径>`，
然后运行 `/opt/ng-gateway/scripts/verify-builtin.sh` 核对制品和运行目录。
在线安装还需通过 `/health/ready` 确认服务已就绪。

### 量产设备用手机完成首次配网

1. 在 QA 工位完成单台设备的首次开机，确认热点能获得地址并打开网关 Web。设备生成独立的热点口令和一次性管理员凭据。
2. 从该设备的受控维护终端，在权限为 `0700` 的目录中执行
   `sudo ng-gateway-device-label --serial <设备编号> --output <私有目录>/label.json`。
   该程序由 QA 工位单独构建并校验，只在授权的 Linux 维护环境使用。设备上需已完成首次启动和 AP 初始化。默认管理端口为 8978，可使用 `--url-port` 指定安装时使用的 HTTP 端口。输出文件系统需支持匿名临时文件和独占发布，已有文件不会被覆盖。
   使用 `wifi_qr` 生成接入二维码，单独封装 `bootstrap_admin` 中的临时凭据。工位台账可以保存命令输出的设备编号、安装身份和 SSID。
3. 手机加入热点，打开标签的 `management_url` 并完成首次登录和强制改密。在现有网络管理页面选择 Wi-Fi，或按现场方案配置有线网络。
4. 如果配网使独占无线网卡从 AP 切回 STA，手机改连现场网络，再使用设备的新地址验证。电脑始终可以从已配置的现场网络按网关现有 HTTP 和 HTTPS 地址管理。

### 首次启动

```text
ng-gateway-first-boot.service
  └─ /opt/ng-gateway/scripts/first-boot-resize.sh
      ├─ growpart + resize2fs
      ├─ regenerate machine-id / SSH host keys
      └─ FORCE_REGENERATE=1 init-network.sh
```

网关数据库只从空 SQLite 文件按 `boot` 基线初始化。数据库内的 `installation_id` 与同名数据库路径后缀 `.identity/installation.json` 共同标识一台安装；程序重启会核对这两个身份、同批构建指纹及实际表结构。不同构建或身份不一致会拒绝启动，不执行数据或版本迁移。重新制作安装时须把数据库文件与对应 `.identity` 目录作为一组更换；旧备份只能由原同批构建读取。

### QA

```text
目标设备首启完成后
  └─ /opt/ng-gateway/scripts/verify-image.sh
```

## 工厂链路

### 黄金样机封板

```bash
sudo bash deploy/linux/scripts/factory/golden-sanitize.sh
sudo shutdown -h now
```

### 导出黄金镜像

脚本会自动探测源设备的分区布局（GPT/MBR、单分区/双分区），无需手动指定分区号：

```bash
# 推荐：自动探测布局（兼容所有板型）
sudo bash deploy/linux/scripts/factory/create-golden-image.sh \
  --device /dev/mmcblk0 \
  --output /mnt/usb/ng-gateway-boot
```

> **注意**：`--device` 填的是 eMMC 设备号，不是 SD 卡。请先用 `lsblk` + `findmnt /` 确认。
> 不同板型的设备号可能不同（例如 5 Plus 常见 `mmcblk1`，4 Pro 常见 `mmcblk0`）。

### 板型分区布局参考

| 板型 | 典型分区表 | 分区数量 | 典型布局 |
| --- | --- | --- | --- |
| Orange Pi 5 Plus | GPT | 2 | `p1=boot(vfat)` + `p2=rootfs(ext4)` |
| Orange Pi 5 Pro | GPT | 2 | `p1=boot(vfat)` + `p2=rootfs(ext4)` |
| Orange Pi 4 Pro | MBR (dos) | 1 | `p1=rootfs(ext4)`，boot 嵌入 rootfs |

脚本会自动适配以上所有布局。如需覆盖探测结果，可显式指定 `--root-partnum N` 和 `--boot-partnum N`。

### 烧录目标板

```bash
sudo bash deploy/linux/scripts/factory/flash-image.sh \
  --image /mnt/usb/ng-gateway-boot.img.zst \
  --device /dev/mmcblk1
```

烧录后的 rootfs 校验会自动从 manifest 或设备布局中识别 root 分区，不再依赖固定的 `p2`。

## 当前终态原则

IEC 61850 离线工程校验使用包内 `/opt/ng-gateway/libexec/xmllint` 和 `util-linux` 提供的 `/usr/bin/prlimit`。独立准备时运行 `cargo xtask package xsd`。Linux 打包由 `cargo xtask package stage --kind full` 同时装配宿主、模块和校验器。两处都核验 libxml2 2.15.4 官方源码的 SHA-256，保留许可与构建清单，并检查 ELF 或 Mach-O 的实际架构。准备固定的 Rust 工具链、CMake 和目标 C 编译器。离线打包用 `XSD_VALIDATOR_SOURCE_ARCHIVE` 指定源包，跨编译用 `XSD_VALIDATOR_CMAKE_TOOLCHAIN` 指定工具链。直接调用 xtask 时分别使用 `--source-archive` 和 `--cmake-toolchain`。交叉产物还须在对应平台运行版本和正反 schema 探针。

`gateway.toml` 的 `[general.engineering]` 定义原始／UTF-8 文档、任务、缓存、诊断输出、进程地址空间／CPU 和持久资产额度；文件存放于运行目录下的 `data/engineering`，源文件按原始字节 SHA-256 命名，数据库只在文件和目录完成同步后引用它。启动必须通过真实 schema 的正／反用例、数值 whitespace 和独立文档角色探针。旧系统 libxml2 2.9.x 的误拒绝不能解释为原件非法；不合格后端会显示校验不可用，不会改写上传文件或降级校验。既有配置需明确将 `validator_path` 改为上述包内路径，也可通过既有 `NG__GENERAL__ENGINEERING__VALIDATOR_PATH` 配置绝对路径；升级不会自动修改用户配置。

这版目录整理后，统一遵循下面的终态原则：

1. `packaging/` 和 `factory/` 使用子目录
2. `runtime/` 只影响仓库源码组织，不改变设备内 `/opt/ng-gateway/scripts/*.sh` 路径
3. 不再保留兼容 wrapper
4. 仓库内文档、CI、脚本引用全部指向 canonical 路径
