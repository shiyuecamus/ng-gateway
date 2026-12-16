# Homebrew 发布（规划 + 脚本入口）

本目录用于管理 NG Gateway 的 **Homebrew（macOS）发布** 相关资源，目标是实现：

- **用户侧安装简单**：`brew install <tap>/ng-gateway`
- **运行即用**：默认提供 `gateway.toml`、内置 drivers/plugins；首次安装时执行 `ng-gateway --init-empty` 建立 SQLite 库
- **单机分发友好**：支持 `ui-embedded`（将 `ui-dist/` 内嵌到二进制），避免用户装 Node/pnpm

---

## 目录结构

```
deploy/homebrew/
├── Formula/
│   └── ng-gateway.rb.tmpl             # Formula 模板（Tap 仓库使用）
├── resources/
│   └── gateway.toml                   # Homebrew 默认运行配置（ui.mode=embedded）
└── scripts/
    ├── package-tarball.sh             # 构建并打包 macOS 发行 tar.gz（含二进制+资源）
    └── generate-formula.sh            # 根据 URL + SHA256 生成 Formula（从模板渲染）
```

---

## 发布路径（推荐：Binary Tarball + Tap Formula）

### 1) 构建并打包发行包（本机架构）

在仓库根目录执行：

```bash
VERSION="$(cargo xtask package version | jq -er '.version')"
./deploy/homebrew/scripts/package-tarball.sh
```

产物：

- `deploy/homebrew/dist/ng-gateway-${VERSION}-darwin-${ARCH}.tar.gz`
- `deploy/homebrew/dist/ng-gateway-${VERSION}-darwin-${ARCH}.tar.gz.sha256`

> 说明：该脚本会执行 `cargo xtask build --profile release -- --features ng-gateway-bin/ui-embedded`，生成 `ng-gateway-web/ui-dist` 并把 UI 内嵌到网关二进制。

建议同时在两种 macOS 架构机器上各打一次包：

- Apple Silicon：`darwin-arm64`
- Intel：`darwin-amd64`

### 2) 上传 tarball 到 GitHub Release（或任意可公开下载的 URL）

你需要准备一个可被 Homebrew 访问的下载链接（例如 GitHub Releases 的 asset URL）。

### 3) 生成 Homebrew Formula（Tap 仓库使用）

生成 Formula 需要 Ruby、jq 和仓库固定的 Rust 工具链。脚本通过 `cargo xtask package version` 核对版本。两个 URL 的文件名分别包含不带 v 的产品版本和对应架构，URL 可带查询串。用每份实际归档的校验和，两个输入不可相互替代。

```bash
VERSION="$(cargo xtask package version | jq -er '.version')"
base="https://github.com/shiyuecamus/ng-gateway/releases/download/v$VERSION"
URL_ARM64="$base/ng-gateway-$VERSION-darwin-arm64.tar.gz" \
SHA256_ARM64="<sha256_arm64>" \
URL_AMD64="$base/ng-gateway-$VERSION-darwin-amd64.tar.gz" \
SHA256_AMD64="<sha256_amd64>" \
./deploy/homebrew/scripts/generate-formula.sh
```

输出文件：

- `deploy/homebrew/Formula/ng-gateway.rb`

### 4) 发布到 Tap 仓库

本项目的 Tap 仓库为：

- `shiyuecamus/homebrew-ng-gateway`

将 `ng-gateway.rb` 放到 Tap 仓库的 `Formula/` 目录并推送：

```bash
# 推荐（隐式 tap）：Homebrew 会自动拉取 shiyuecamus/ng-gateway 这个 tap
brew install shiyuecamus/ng-gateway/ng-gateway

# 可选（显式 tap）：用于离线环境或调试
brew tap shiyuecamus/ng-gateway
brew install ng-gateway
```

---

## 运行时目录设计（重要）

因为网关运行时会将 drivers/plugins 的路径以“运行根目录相对路径”的方式写入 SQLite：

- `./drivers/builtin/libng_driver_*.dylib`
- `./plugins/builtin/libng_plugin_*.dylib`

因此 Homebrew Formula 会在安装时创建运行目录：

- `$(brew --prefix)/var/lib/ng-gateway/`

并把如下文件/目录放到这个运行目录（或建立符号链接）：

- `gateway.toml`
- `data/`（显式初始化后数据库位于 `./data/ng-gateway.db`）
- `drivers/`、`plugins/`
- `certs/`、`pki/`（运行时生成/写入）

`drivers/builtin` 和 `plugins/builtin` 指向 Homebrew 当前安装的包目录。首次迁移会将旧目录保留为相邻的 `builtin.pre-package`。配置、数据和自定义模块继续放在原运行目录。

启动脚本会检查两个内置目录都指向自身安装版本，并核对宿主、14 个模块及包内 XSD 校验器的 SHA-256，再从运行目录启动进程。XSD 校验范围包括可执行文件、版权和构建清单。首次初始化管理员时，启动日志会报告保存一次性凭据的受保护 `bootstrap-admin.json` 路径。

---

## 用户侧验证（macOS + Homebrew）

> 目标：验证 tap 安装、二进制可运行、并能通过 `brew services` 管理为后台服务。

### 1) 安装

```bash
# 推荐（隐式 tap）：Homebrew 会自动拉取 shiyuecamus/ng-gateway 这个 tap
brew install shiyuecamus/ng-gateway/ng-gateway

# 可选（显式 tap）：用于离线环境或调试
brew tap shiyuecamus/ng-gateway
brew install ng-gateway
```

> 提示：安装完成后，Homebrew 会输出一段「caveats」说明，包含配置文件、日志路径、运行时目录与健康检查等常用信息。

### 2) 基础运行验证

```bash
ng-gateway --help
ng-gateway --version || true
```

默认运行目录与配置文件位置：

- 运行目录：`$(brew --prefix)/var/lib/ng-gateway/`
- 配置文件：`$(brew --prefix)/var/lib/ng-gateway/gateway.toml`

默认 Web 端口（来自 Homebrew 默认 `gateway.toml`）：

- HTTP：`8978`
- HTTPS（auto TLS）：`8979`

健康检查：

```bash
curl -fsS "http://127.0.0.1:8978/health/ready"
```

### 3) brew services 管理

如果你的环境里还没有 `brew services`：

```bash
brew tap homebrew/services
```

启动/查看/停止：

```bash
ng-gateway --init-empty   # 仅首次安装空库时执行
brew services start ng-gateway
brew services list
brew services stop ng-gateway
```

查看日志（Homebrew service 定义写入到 `$(brew --prefix)/var/log/`）：

```bash
tail -n 200 "$(brew --prefix)/var/log/ng-gateway.log"
tail -n 200 "$(brew --prefix)/var/log/ng-gateway.error.log"
```

### 4) 常见排障

- 端口被占用：编辑 `$(brew --prefix)/var/lib/ng-gateway/gateway.toml`（`[web].port` / `[web.tls].port`），然后 `brew services restart ...`
- 配置改坏导致启动失败：先看 `ng-gateway.error.log`，再用 `brew services restart ...` 重启验证

---

## IEC 61850 原件校验器

打包需要固定的 Rust 工具链、CMake 和目标 C 编译器。`cargo xtask package stage` 核对本次构建目录，随宿主和 14 个模块装入 libxml2 2.15.4 的 `libexec/xmllint`、版权及构建清单。官方原包须通过固定 SHA-256。跨架构构建指定 `XSD_VALIDATOR_CMAKE_TOOLCHAIN`，离线原包使用 `XSD_VALIDATOR_SOURCE_ARCHIVE`。脚本支持用 `OUT_DIR` 选择私有输出目录，拒绝覆盖已存在的归档或校验文件。

Formula 在初次安装的配置中写入该包的绝对校验器路径。既有用户配置保持原值，升级后需将 `[general.engineering].validator_path` 明确设置为 Formula 的 `libexec/libexec/xmllint`，或用既有 `NG__GENERAL__ENGINEERING__VALIDATOR_PATH` 覆盖。原系统 `/usr/bin/xmllint` 的 2.9.x 不能通过原版 schema 的 whitespace／角色能力探针，会显示工程校验不可用；原件不会被改写或宽松解析。

## 卸载与数据清理（重要）

Homebrew 的惯例是：**卸载软件不自动删除 `var/` 下的用户数据**（避免误删）。  
因此 `brew uninstall ng-gateway` 只会卸载程序本体，不会删除运行目录与数据。

如果你确认要“彻底卸载”（包含运行目录与数据），建议按以下顺序执行：

```bash
# 1) 停止后台服务
brew services stop ng-gateway || true

# 2) 卸载程序本体
brew uninstall ng-gateway

# 3) 删除运行目录（会删除 SQLite DB、证书、drivers/plugins 等）
rm -rf "$(brew --prefix)/var/lib/ng-gateway"

# 4) 可选：删除日志
rm -f "$(brew --prefix)/var/log/ng-gateway.log" \
      "$(brew --prefix)/var/log/ng-gateway.error.log"
```
