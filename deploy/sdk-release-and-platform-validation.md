# Gateway 产品版本、SDK 公开发行与四平台验证

本手册供发布维护者使用。Phase-01 负责将四个 Rust 包 `0.2.0` 发布到 crates.io，并交付可由仓外用户按摘要拉取、安装插件的 Linux 参考宿主。四平台完整构建和运行矩阵由维护者在后续独立执行。产品版本升级采用下述设计，下一个整机版本及其发布时间由产品发布时确定。

| 工作 | 何时签收 | 签收依据 |
| --- | --- | --- |
| SDK 和参考宿主公开发行 | 本次 Phase-01 | 四个公共包的校验和、Linux 双架构 OCI 索引及子清单摘要、仓外匿名构建与真实安装重启记录 |
| Gateway 产品版本及升级 | 本次登记版本设计和实现验收项，实际整机发版沿产品发布计划 | 标签、宿主版本和各渠道包内元数据一致，稳定版可从已支持的前一版本升级 |
| 四平台完整矩阵及专用 CI | 后续由维护者手动安排 | 按平台分别保存最终制品、真实运行、失败恢复和重启结果 |

## 产品版本如何升级

截至 2026-11-28，远端有 `v0.1.0`、`v0.2.1` 至 `v0.2.9`、`v0.3.0` 等历史标签。核对 `v0.2.9` 和 `v0.3.0` 两个标签的 manifest，`ng-gateway-bin` 当时都继承了 Cargo 产品版本 `0.1.0`。新契约从下一次产品发行向前生效，两个旧标签可用 `git show v0.3.0:Cargo.toml` 等命令复查。

当前 `ng-gateway-bin` 的 Cargo 版本为 `0.0.0-boot`。发布工作流只接受同名裸标签，Linux 包装器重写为 `0.0.0~boot`，Homebrew 两个脚本和 Helm 打包路径也固定了版本。现有 `release.published` 作业在构建前还要求 GitHub Release 的附件数为零，部分附件已上传时重试会被拒绝。[产品版本源](../Cargo.toml) · [发布工作流](../.github/workflows/release-publish.yml) · [Linux 打包](linux/scripts/packaging/package.sh) · [Homebrew 打包](homebrew/scripts/package-tarball.sh) · [Formula 生成](homebrew/scripts/generate-formula.sh) · [Helm 发布](helm/scripts/package-push-helm.sh)

### 标签、版本和制品的对应关系

1. **产品线沿用 `v<产品版本>`。** 从标签解引用得到提交，在该提交对 `cargo metadata --locked --no-deps --format-version 1` 的结果精确选取 `ng-gateway-bin`。用 SemVer 解析标签去掉一个前导 `v` 后的字符串，并和包版本逐字核对。产品打包脚本、本地入口和 CI 消费同一解析结果。单独传入版本仅可用于核对。宿主 `--version` 可独立回读该值。[宿主版本入口](../ng-gateway-bin/src/main.rs) · [Cargo metadata](https://doc.rust-lang.org/cargo/commands/cargo-metadata.html)
2. **SDK 有独立发布入口。** 入口接收冻结提交，读取四个公开 manifest 的版本并核对本批 `0.2.0`。参考宿主发布到 `docker.io/shiyuecamus/ng-gateway:sdk-0.2.0`，交付使用 `@sha256:…`。SDK 的受控手动发布仅处理这些包和参考镜像。`boot` 是运行协议标识，`ng_gateway_plugin_v1` 是原生 ABI 入口，两者分别按自己的兼容规则演进。[协议标识](../ng-gateway-sdk/boot-contract) · [ABI 头文件](../ng-gateway-sdk/abi/ng_gateway_plugin_v1.h)
3. **正式分发的版本使用可跨渠道表示的 SemVer 稳定号或预发布号。** 常用预发布序列为 `alpha.N`、`beta.N`、`rc.N`。Git SHA、UI gitlink、锁文件摘要和 OCI revision 记录构建来源。若提交以 `+build` 区分候选，仅元数据不同的两个构建在 SemVer 中优先级相同，发布入口要在远端写入前提示选择独立分发版本。对无法无损映射或会造成渠道版本排序冲突的标识，明确指出受影响渠道。[SemVer 2.0](https://semver.org/spec/v2.0.0.html) · [RPM 版本比较](https://rpm.org/docs/6.0.x/man/rpm-version.7) · [Debian 版本规则](https://www.debian.org/doc/debian-policy/ch-controlfields.html#version)

版本升级在候选提交中完成。更新 `[workspace.package].version` 时，同步核对继承该值的 `ng-gateway-runtime` 及根 manifest 对它的依赖版本，正常更新 `Cargo.lock` 后以 `cargo metadata --locked` 验证完整依赖图。内置驱动和插件清单里也有各自的组件版本，逐项按真实兼容性和发布归属决定是否升级。正式离线包和镜像构建均显式使用已解析的版本，使本地工具的 `latest` 或时间戳缺省值只用于开发用途。[根 manifest](../Cargo.toml) · [运行时包](../ng-gateway-runtime/Cargo.toml) · [Docker 本地构建](docker/scripts/build-single.sh) · [离线打包](docker/scripts/package-offline.sh)

下表的 `0.4.0` 用来演示升级，实际版本在发布提交中决定。

| 发布表面 | 预发布示例 | 稳定版示例 |
| --- | --- | --- |
| GitHub 产品标签 | `v0.4.0-rc.1` | `v0.4.0` |
| Cargo 产品版本、Homebrew tarball 版本、产品 OCI tag | `0.4.0-rc.1` | `0.4.0` |
| DEB 的 `Version` | `0.4.0~rc.1` | `0.4.0` |
| RPM 的 `Version` 和 `Release` | `0.4.0~rc.1` 和 `1` | `0.4.0` 和 `1` |
| 随产品发行的 Helm chart `version` 和 `appVersion` | `0.4.0-rc.1` | `0.4.0` |

Homebrew 下载路径使用原始 Git 标签，Formula 的版本、文件名和两种架构的 SHA-256 从实际 tarball 得到。Helm `version` 标识 chart，`appVersion` 标识默认应用镜像，本仓随产品发版时两者取同一产品版本。线上和离线打包共用该规则，独立 chart 修订应单独提升 chart 版本。用 `helm show chart` 及 `helm template` 核对元数据和最终渲染的镜像。用 `dpkg-deb -f "$deb_file" Version` 与 `rpm -qp --qf '%{VERSION}-%{RELEASE}\n' "$rpm_file"` 读取实际包头，再用包管理器验证 `rc.2 < rc.10 < 稳定版 < 下一补丁版`。[Helm Chart](https://helm.sh/docs/topics/charts/) · [仓库 Chart](helm/ng-gateway/Chart.yaml) · [镜像渲染](helm/ng-gateway/templates/_helpers.tpl) · [nFPM 版本字段](https://nfpm.goreleaser.com/docs/configuration/)

### 断点续发与升级验收

- **先构建，再公开。** 产品作业从 `v…` 标签或显式选定的同一标签开始，固定解引用后的 Git SHA、UI gitlink 和锁文件。在草稿中准备制品及 SHA-256 清单，核对完整后发布 GitHub Release。预发布标记与 SemVer 对齐。稳定 Homebrew tap 及启用的 `latest` 指针只由成功的稳定版推进。每条稳定渠道的更新在各版本间串行，取得更新权后重读当前版本与摘要，防止较早的作业晚结束时回拨指针。[GitHub 不可变发行](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases)
- **逐件恢复。** 按产品或 SDK 的版本串行写入。同名 Git 标签先核对提交，同名资产、crate 或镜像先核对摘要。相同则复用，缺失则从同一批已保存的制品补传，冲突则停止并报告两个摘要。网络超时后先查远端。已经公开的不可变制品需要修正时，使用新版本。跨仓库发布有多个可见时点，逐项保存已完成结果。
- **验收设计。** 在隔离环境覆盖稳定版、预发布、标签和 Cargo 不符、非法版本、部分上传续跑、同名不同摘要、较旧维护分支晚于新稳定版结束，以及 SDK 作业和产品作业的分流。对承诺支持的升级链，用旧包建立带配置与数据的测试实例，再装新包，核对内置组件、配置、SQLite、重启和卸载钩子。[Linux 升级钩子](linux/scripts/hooks/preremove.sh)

**未来整机原地升级需要单独交付数据库迁移。** 当前启动会核对 `gateway_boot` 中的安装 ID、`build_id` 和 `schema_hash`。即使 schema 相同，新宿主的指纹改变也会触发拒绝。正式支持一条升级路径前，应列明允许的起始数据格式和目标格式，保留安装 ID，先取得可恢复的一致备份，在仓储事务内执行经验证的迁移并更新标记。分别验收同格式换版、结构变化、中断重试、未知旧库拒绝和恢复备份。修改版本字符串或手改库标记无法提供这项保证。[数据库身份检查](../ng-gateway-repository/src/persistence/installation/mod.rs) · [SQLite 一致备份](https://www.sqlite.org/backup.html)

## 本次 SDK 0.2.0 如何公开发行

**维护者准备两种身份。** crates.io 上的 `ng-gateway-sdk` owner 为 `shiyuecamus`，2026-11-28 复核时只有 `0.1.0`，另外三个包的公共索引均为 404。首发需要可创建这三个包和为已有 SDK 发布新版的身份。优先复用已配置且范围合适的凭据。需要补配时，在 crates.io 为这四个包创建限时 Token，在自己的终端交互执行 `cargo login --registry crates-io`。也可给已建立 owner 的包配置 GitHub Actions Trusted Publishing。[SDK owner](https://crates.io/api/v1/crates/ng-gateway-sdk/owners) · [创建 crates.io Token](https://crates.io/settings/tokens) · [Trusted Publishing](https://crates.io/docs/trusted-publishing)

Docker Hub 使用对 `shiyuecamus/ng-gateway` 有推送权的身份。本机可通过 `docker login --username shiyuecamus` 交互输入读写 Token。使用 Actions 时，在仓库 `Settings → Secrets and variables → Actions` 核对 `DOCKERHUB_USERNAME` 和 `DOCKERHUB_TOKEN`。凭据留在凭据提供器或 Secrets 中，交接只记录账号、用途和已配置状态。[Docker Hub 仓库](https://hub.docker.com/r/shiyuecamus/ng-gateway) · [Docker 访问令牌](https://docs.docker.com/security/access-tokens/)

### 1. 冻结并排练

在干净的发布 checkout 中初始化固定的 UI 子模块。当前 `.gitmodules` 使用本机 SSH 别名 `github.com-shiyuecamus`。在托管 runner 上将它解析到正确的 GitHub 仓库，并给 checkout 身份读取该 UI 提交的权限。核对工具链、四个 manifest 和 Cargo.lock。以下命令在仓库根目录用 Bash 执行，使用 `shasum`、`jq` 和仓库固定的 Cargo。`out` 指向仓外的新目录，本次操作结束后保存其中的材料。[UI 子模块地址](../.gitmodules)

```bash
set -euo pipefail
out=$(mktemp -d "${TMPDIR:-/tmp}/ng-sdk-release.XXXXXXXX")
git submodule update --init --recursive
test -z "$(git status --porcelain)"
test "$(git rev-parse HEAD:ng-gateway-ui)" = "$(git -C ng-gateway-ui rev-parse HEAD)"
git rev-parse HEAD > "$out/source.commit"
git -C ng-gateway-ui rev-parse HEAD > "$out/ui.commit"
rustc -vV > "$out/rustc.txt"
shasum -a 256 Cargo.lock ng-gateway-ui/pnpm-lock.yaml > "$out/locks.sha256"
packages=(ng-gateway-error ng-gateway-models ng-gateway-plugin-wire ng-gateway-sdk)
cargo package --locked --registry crates-io --target-dir "$out/packages" \
  -p ng-gateway-error -p ng-gateway-models -p ng-gateway-plugin-wire -p ng-gateway-sdk
for pkg in "${packages[@]}"; do
  archive="$out/packages/package/$pkg-0.2.0.crate"
  (cd "$out/packages/package" && shasum -a 256 "$pkg-0.2.0.crate") >> "$out/crates.sha256"
  tar -tzf "$archive" > "$out/$pkg.members"
done
```

审查每个归档的成员、规范化 `Cargo.toml` 和实际公开依赖。把这四份归档作为一个批次，在隔离 registry 中由两个独立的仓外 `cdylib` 工程排练，分别作为南向驱动和北向插件。先冻结参考宿主，再构建两个扩展。记录提交、归档和两个独立锁文件的 SHA-256。隔离排练通过后，向发行人展示目标版本、归档摘要和待公开的镜像索引摘要。[SDK 原生入口与兼容边界](../ng-gateway-sdk/README.md) · [Cargo 发布](https://doc.rust-lang.org/cargo/reference/publishing.html)

### 2. 准备双架构参考镜像

在支持 `linux/amd64` 和 `linux/arm64` 的 Buildx builder 上，用冻结 checkout 构建 `sdk-reference` stage。它包含真实宿主、内嵌 UI、Modbus、ThingsBoard、示例配置和许可文件。下面使用交付方控制的隔离暂存 registry。`SDK_STAGE_REPO` 填可由验证机访问的暂存镜像名，包含 registry 与仓库路径。[Dockerfile 的参考宿主阶段](docker/gateway.Dockerfile) · [参考宿主配置](docker/resources/sdk-reference.toml)

```bash
: "${SDK_STAGE_REPO:?请设置隔离暂存镜像的完整仓库名}"
source_commit=$(cat "$out/source.commit")
test "$(git rev-parse HEAD)" = "$source_commit"
test -z "$(git status --porcelain --ignore-submodules=none)"
docker buildx build --platform linux/amd64,linux/arm64 --target sdk-reference \
  --file deploy/docker/gateway.Dockerfile --tag "$SDK_STAGE_REPO:$source_commit" \
  --label "org.opencontainers.image.revision=$source_commit" \
  --metadata-file "$out/image-build.json" --push .
test "$(git rev-parse HEAD)" = "$source_commit"
test -z "$(git status --porcelain --ignore-submodules=none)"
index_digest=$(jq -er '.["containerimage.digest"]' "$out/image-build.json")
docker buildx imagetools inspect "$SDK_STAGE_REPO@$index_digest"
```

核对索引下两个 Linux 用户态的子清单摘要，从各自按摘要寻址的镜像配置读取 `org.opencontainers.image.revision` 并与冻结提交比对。在对应架构启动暂存制品并执行下一节的插件旅程。记录镜像索引、两个子清单和内置宿主摘要。已有通过验证的 OCI 制品也可作为复制来源。若采用本地 OCI 归档，可用 Buildx 的 `--output type=oci,dest=…` 导出，在本地暂存环境验装后按原摘要复制。两条路径最终交付同一份已验内容。[OCI 镜像配置](https://specs.opencontainers.org/image-spec/config/) · [Buildx OCI 导出](https://docs.docker.com/build/exporters/oci-docker/)

### 3. 正式发布与匿名验装

1. 按 `ng-gateway-error → ng-gateway-models → ng-gateway-plugin-wire → ng-gateway-sdk` 顺序执行，每次只处理一个包。先查 `https://index.crates.io/ng/-g/<包名>` 中 `vers == "0.2.0"` 的记录。已存在时检查 `cksum` 和 `yanked`，仅未撤回且校验和与冻结归档一致可复用。404 或索引中无该版本可进入发布步骤，网络故障和权限错误需单独处理。
2. 对待发包，为 `publish_pkg` 设置本轮选定的一个包名，例如首轮 `publish_pkg=ng-gateway-error`。从同一冻结 checkout 做官方 registry 的 dry-run，用 `cargo package` 输出可独立比对的单包归档。与第 1 节冻结归档逐字节一致后，再执行正式发布。每次等待公共索引出现该包的目标版本及对应 `cksum`，再处理依赖它的下一包。公共版本一旦发布不能替换。[crates.io 发布与 yank](https://doc.rust-lang.org/cargo/reference/publishing.html)

   ```bash
   : "${publish_pkg:?请设置本轮待发包名}"
   cargo publish --dry-run --locked --registry crates-io --target-dir "$out/check" -p "$publish_pkg"
   cargo package --locked --registry crates-io --target-dir "$out/check" -p "$publish_pkg"
   cmp "$out/packages/package/$publish_pkg-0.2.0.crate" "$out/check/package/$publish_pkg-0.2.0.crate"
   cargo publish --locked --registry crates-io --target-dir "$out/check" -p "$publish_pkg"
   ```

3. 在获得发行放行后，查看公共仓库 `sdk-0.2.0` 的现有摘要。标签缺失时才复制已验镜像，已存在则按上文的逐件恢复规则处理。使用能够完整复制多架构索引的工具。例如通过 Skopeo 复制时，为其配置源 registry 的读取权限和 Docker Hub 的推送权限，再执行下列命令。检查远端标签返回的顶层 digest 与 `$index_digest` 一致，并保存两个平台的子清单。[Skopeo 复制选项](https://github.com/containers/skopeo/blob/main/docs/skopeo-copy.1.md)

   ```bash
   public_repo=docker.io/shiyuecamus/ng-gateway
   skopeo copy --all --preserve-digests "docker://$SDK_STAGE_REPO@$index_digest" \
     "docker://$public_repo:sdk-0.2.0"
   docker buildx imagetools inspect "$public_repo:sdk-0.2.0"
   ```

   使用本地 OCI 归档时，将复制命令的源写为 `oci-archive:$out/sdk-reference.oci.tar:$source_commit`。归档路径和引用需对应实际导出时的 `--output` 与 `--tag`。沿用 `--all --preserve-digests` 和相同的远端摘要核对。

4. 在空镜像缓存的干净环境中，用匿名 Docker 配置按 `docker.io/shiyuecamus/ng-gateway@sha256:…` 拉取镜像。在仓库外分别准备南、北两个消费者的源码，各用独立空 `CARGO_HOME`、全新 target 目录、公共 crates.io 和自己的 `Cargo.lock`，依赖精确固定为 `ng-gateway-sdk = "=0.2.0"`。首次生成锁后执行 `cargo build --release --locked`，核对锁中的 registry 来源及 checksum。消费环境应能独立于 Gateway 源码、私有暂存 registry 和发布凭据工作。
5. 在隔离运行目录启动拉回的宿主。用有插件安装权限的测试账号，通过 Web 的驱动管理和插件管理分别探测、安装对应平台的 `.so` 或 `.dylib`。两个页面上传 multipart 字段 `file`，对应 `POST /api/driver/probe`、`/api/driver/install`、`/api/plugin/probe`、`/api/plugin/install`。公开镜像的插件为 Linux `.so`。在测试 Modbus 对端验证读取与获准写入，在独立 MQTT 对端核对发布和 PUBACK。重启同一宿主并重开同一份 SQLite，复核已安装项、数据和行为，比较安装前后的宿主摘要。[南向安装入口](../ng-gateway-web/src/api/boot/driver/mod.rs) · [北向安装入口](../ng-gateway-web/src/api/boot/plugin/mod.rs)

在冻结 checkout 中运行正式 System 入口即可执行两种 Linux 参考宿主的匿名验装。仓内保留独立 Modbus 对端的 C 源码，它使用官方 libmodbus 3.2.0 处理本机回环的保持寄存器读取和写入。以下步骤在同一个临时目录内构建并校验其输入。[Modbus 对端源码](../ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c) · [libmodbus 3.2.0](https://github.com/stephane/libmodbus/releases/tag/v3.2.0)

```bash
curl --fail --location --output "$out/libmodbus-3.2.0.tar.gz" \
  https://github.com/stephane/libmodbus/releases/download/v3.2.0/libmodbus-3.2.0.tar.gz
(
  cd "$out"
  printf '%s  %s\n' 72239f319b9b8483e3d393c5a60865d734fcff18a8abbb2486e389834a2f6ef1 libmodbus-3.2.0.tar.gz |
    shasum -a 256 --check
  tar -xzf libmodbus-3.2.0.tar.gz
  cd libmodbus-3.2.0
  ./configure --disable-shared --enable-static
  make -C src
)
modbus_peer="$out/libmodbus-peer"
cc -std=c11 -Wall -Wextra -Werror -O2 -I "$out/libmodbus-3.2.0/src" \
  ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c \
  "$out/libmodbus-3.2.0/src/.libs/libmodbus.a" -o "$modbus_peer"
```

System 入口下载实际公开镜像层，为四次 Cargo 构建各建空缓存，最后复核同库重启和安装前备份回退。
显式设置 `NG_GATEWAY_P01_SDK_PACKAGES` 时，入口核验该目录中的冻结归档。省略时使用标准 Cargo `target/package`，归档缺失或身份不匹配时从当前干净提交重新打包并核对公开 checksum。

```bash
NG_GATEWAY_P01_SDK_PUBLIC_INDEX="$index_digest" \
  NG_GATEWAY_P01_SDK_PACKAGES="$out/packages/package" \
  NG_GATEWAY_P01_MODBUS_REFERENCE_PEER="$modbus_peer" \
  cargo xtask system verify --phase P01
```

记录本次部分完成、失败或撤回的具体包和镜像 digest。发生回退时选用已验证且数据库匹配的宿主、插件和 UI 组合。公共 crate 有缺陷时由 owner 评估 yank，并以新版本修复。对外说明用户应使用的精确 SDK 版本和宿主 digest。

## 四平台完整验收（后续手动）

每个目标需要能执行对应制品的环境，可复用本机、已有自托管 runner 或 GitHub 托管 runner。首次运行记录原生或翻译执行方式，保留实际 `uname -sm` 和 `rustc -vV`。编译器目标、布局检查、成功启动与真实业务旅程分别记录。[仓库目标格式检查](../scripts/native_target.py) · [GitHub 托管 runner](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)

| 操作系统与 CPU | `RELEASE_TARGET` | 托管 runner 示例 |
| --- | --- | --- |
| Linux ARM64 | `aarch64-unknown-linux-gnu` | `ubuntu-24.04-arm` |
| Linux x86_64 | `x86_64-unknown-linux-gnu` | `ubuntu-24.04` |
| macOS ARM64 | `aarch64-apple-darwin` | `macos-15` |
| macOS Intel | `x86_64-apple-darwin` | `macos-15-intel` |

在每个平台独立检出同一 Gateway 提交和 UI gitlink，准备仓库固定的 Rust 工具链、Node/pnpm、Python、CMake、protoc 及平台构建依赖。`RELEASE_TARGET` 从表中按本次预期目标设置。`run_dir` 是每台验证机独立的全新目录。

```bash
set -euo pipefail
: "${RELEASE_TARGET:?请从平台表设置本机目标}"
run_dir=$(mktemp -d "${TMPDIR:-/tmp}/ng-platform.XXXXXXXX")
uname -sm | tee "$run_dir/system.txt"
rustc -vV | tee "$run_dir/rustc.txt"
test "$(sed -n 's/^host: //p' "$run_dir/rustc.txt")" = "$RELEASE_TARGET"
git submodule update --init --recursive
test -z "$(git status --porcelain)"
git rev-parse HEAD > "$run_dir/source.commit"
test "$(git rev-parse HEAD:ng-gateway-ui)" = "$(git -C ng-gateway-ui rev-parse HEAD)"
git -C ng-gateway-ui rev-parse HEAD > "$run_dir/ui.commit"
cargo xtask build --profile release --no-deploy \
  --cohort-path-file "$run_dir/full-cohort.path" -- --locked
python3 scripts/stage-build-cohort.py --source "$(cat "$run_dir/full-cohort.path")" \
  --output "$run_dir/payload" --target "$RELEASE_TARGET"
python3 scripts/build-xsd-validator.py --target "$RELEASE_TARGET" --output "$run_dir/payload/libexec"
export NG__GENERAL__ENGINEERING__VALIDATOR_PATH="$run_dir/payload/libexec/xmllint"
```

逐平台使用独立配置、仅供测试的 SQLite、可用端口及测试对端。把 `[general].runtime_dir` 指向该平台的 `payload`，绑定回环或隔离测试网络，用 `payload/bin/ng-gateway-bin --config <该平台配置文件>` 启动。首次管理员凭据的位置由启动日志给出。完整构建包含宿主、十个南向驱动和四个北向插件，`libexec/ng-plugin-build-manifest.json` 和 `libexec/ng-plugin-build-payload.sha256` 是本次实物清单。[构建与启动](../README.zh-CN.md) · [制品打包器](../scripts/stage-build-cohort.py)

每个平台交付一行结果，并附原始输出。

| 检查 | 操作与核对项 |
| --- | --- |
| 构建组合 | 执行适用的默认、非 bench 合法全 features、UI 嵌入开关、分别启用 `modbus` 和 `opcua` 的 bench 组合，保存具体命令、退出码、测试通过/失败/忽略数 |
| 原生兼容 | 核对十南四北实物与清单，实际加载工厂及其描述符。用不匹配的架构或 ABI 测试拒绝，并核对授权、超时、迟到回调、末次释放和停机的可观察结果 |
| 业务与恢复 | 在同一冻结宿主执行南北向安装、独立对端收发、同库重启，保留业务值、确认结果及宿主摘要。记录 Web UI 的实际加载和操作结果 |
| 环境或行为失败 | 标明平台、冻结提交及制品摘要、数据和发生环节。区分构建失败、缺可用 runner、翻译运行及原生业务失败。修复后仅复用仍与当前输入匹配的证据 |

四个平台的完整结果单独交给维护者归档。发布者用双 Linux 参考镜像的实测结果签收 SDK 发行。
