# Gateway 产品版本、SDK 公开发行与四平台验证

本手册供发布维护者使用。产品、SDK 及其参考宿主、原生 ABI 和运行协议各自维护。公开发行前核对各自的候选和放行条件。四平台完整构建和运行矩阵由维护者在独立环境执行。

| 工作 | 何时签收 | 签收依据 |
| --- | --- | --- |
| SDK 和参考宿主公开发行 | SDK 发行 | 四个公共包的校验和、Linux 双架构 OCI 索引及子清单摘要、仓外匿名构建与真实安装重启记录 |
| Gateway 产品版本及升级 | 本次登记版本设计和实现验收项，实际整机发版沿产品发布计划 | 标签、宿主版本和各渠道包内元数据一致，稳定版可从已支持的前一版本升级 |
| 四平台完整矩阵及专用 CI | 后续由维护者手动安排 | 按平台分别保存最终制品、真实运行、失败恢复和重启结果 |

本次使用 SDK `0.7.0` 和原生入口 `ng_gateway_plugin_v5`。插件项目更新直接依赖、重新生成 `Cargo.lock`，再用新 SDK 重编南向或北向镜像。工厂初始化接收每镜像 worker 和 blocking 线程额度。[ABI v5 头文件](../ng-gateway-sdk/abi/ng_gateway_plugin_v5.h) 与 Rust 定义应通过 `cargo xtask verify abi` 实测。

## 产品版本如何升级

历史产品标签最高为 `v0.3.0`。`v0.2.9` 和 `v0.3.0` 的 `ng-gateway-bin` 都曾继承 `0.1.0`。后来的 `0.0.0-boot` 仅用于引导开发，排序低于已发行产品。保留旧标签和制品，以其实际提交、配置和摘要查证历史。

工作区当前选择 `0.4.0-rc.1` 做安装和升级验证。相对于 `v0.3.0`，组件装载、安装身份和配置接口均有变化，因此选择新的 0.x 次版本预发布序列。通过验装后仍须独立作出稳定发行决定。`boot` 是服务与客户端的协议标识，与预发布序列、SDK 和数据库格式分开维护。

### 标签、版本和制品的对应关系

1. **产品线沿用 `v<产品版本>`。** 从标签解引用得到提交，在该提交对 `cargo metadata --locked --no-deps --format-version 1` 的结果精确选取 `ng-gateway-bin`。用 SemVer 解析标签去掉一个前导 `v` 后的字符串，并和包版本逐字核对。产品打包脚本、本地入口和 CI 消费同一解析结果。单独传入版本仅可用于核对。宿主 `--version` 可独立回读该值。[宿主版本入口](../ng-gateway-bin/src/main.rs) · [Cargo metadata](https://doc.rust-lang.org/cargo/commands/cargo-metadata.html)
2. **SDK 有独立发布入口。** 从冻结提交读取四个 manifest，核对 SDK 版本 `0.7.0`。参考宿主发布到 `docker.io/shiyuecamus/ng-gateway:sdk-0.7.0`，交付使用 `@sha256:…`。`boot` 标识运行协议，`ng_gateway_plugin_v5` 标识原生 ABI。[协议标识](../ng-gateway-sdk/boot-contract) · [0.7.0 ABI 头文件](../ng-gateway-sdk/abi/ng_gateway_plugin_v5.h)
3. **正式分发的版本使用可跨渠道表示的 SemVer 稳定号或预发布号。** 预发布只接受 `alpha.N`、`beta.N`、`rc.N`，其中 N 是单独的十进制整数分量。`rc10` 与 `rc2` 在 SemVer 和 Linux 包管理器中的排序相反，因此必须写成 `rc.10`、`rc.2`。Git SHA、UI gitlink、锁文件摘要和 OCI revision 记录构建来源。若提交以 `+build` 区分候选，仅元数据不同的两个构建在 SemVer 中优先级相同，发布入口要在远端写入前提示选择独立分发版本。对无法无损映射或会造成渠道版本排序冲突的标识，明确指出受影响渠道。[SemVer 2.0](https://semver.org/spec/v2.0.0.html) · [RPM 版本比较](https://rpm.org/docs/6.0.x/man/rpm-version.7) · [Debian 版本规则](https://www.debian.org/doc/debian-policy/ch-controlfields.html#version)

在[根清单](../Cargo.toml)更新 `[workspace.package].version`，由 `ng-gateway-bin`、内置驱动、插件、bench 及内部运行时继承。内部运行时只用 path 依赖。四个公开 crate 独立采用精确同版依赖。SDK 使用三段无符号 16 位版本，拒绝预发布和构建后缀。仅升级 SDK 的版本常量时，仍要重建宿主和插件，并用[经审查的 ABI v5 基准](../ng-gateway-xtask/verification/architecture/native-abi-v5-lp64.json)检查接口。具体方法见[原生 ABI](../docs/architecture/native-abi.md)。

产品修复通常提升补丁号，新的功能或 0.x 兼容性边界变化提升次版本。已经向外部分发的候选如果更改字节，必须选择下一个预发布序号或后继版本。单次开发构建用 Git 提交和制品摘要区分。禁止用时间戳、`latest`、`+build` 或额外的连字符编码渠道版本。更新 Cargo 锁后，检查所有依赖和特性差异，并逐一复核 [AR008 的锁与来源](../ng-gateway-xtask/verification/architecture/resource-contracts.iec-worker.json)。只有完成差异审查才可更新批准输入。

从仓库根运行下列命令。普通版本读取不写清单，带标签的校验要求完整 Git 历史、同提交和干净检出，不能回退到旧版本。

```bash
cargo metadata --locked --offline --format-version 1 > /dev/null
cargo xtask package version --target aarch64-unknown-linux-gnu
cargo xtask package version --target x86_64-apple-darwin
cargo xtask verify bindings
cargo xtask sdk check
cargo xtask verify abi
```

创建正式 Git 标签后运行 `cargo xtask package version --release-tag "$RELEASE_TAG"`。校验通过不执行上传。将已构建的宿主 `--version`、实际安装包头、容器内运行程序及 OCI 版本标签与输出逐一比较。

下表用同一条候选序列演示预发布与稳定版的渠道表达。示例不表示已发布。

| 发布表面 | 预发布示例 | 稳定版示例 |
| --- | --- | --- |
| GitHub 产品标签 | `v0.4.0-rc.1` | `v0.4.0` |
| Cargo 产品版本、Homebrew tarball 版本、产品 OCI tag | `0.4.0-rc.1` | `0.4.0` |
| DEB 的 `Version` | `0.4.0~rc.1` | `0.4.0` |
| RPM 的 `Version` 和 `Release` | `0.4.0~rc.1` 和 `1` | `0.4.0` 和 `1` |
| 随产品发行的 Helm chart `version` 和 `appVersion` | `0.4.0-rc.1` | `0.4.0` |

Homebrew 下载路径使用原始 Git 标签，Formula 的版本、文件名和两种架构的 SHA-256 从实际 tarball 得到。Helm `version` 标识 chart，`appVersion` 标识默认应用镜像，两者可独立演进。更新产品时同步核对 `appVersion`，chart 的内容或安装行为变化时另行提升 `version`。离线打包只改临时副本中的镜像配置。用 `helm show chart` 及 `helm template` 核对元数据和最终渲染的镜像。用 `dpkg-deb -f "$deb_file" Version` 与 `rpm -qp --qf '%{VERSION}-%{RELEASE}\n' "$rpm_file"` 读取实际包头，再用包管理器验证 `rc.2 < rc.10 < 稳定版 < 下一补丁版`。[Helm Chart](https://helm.sh/docs/topics/charts/) · [仓库 Chart](helm/ng-gateway/Chart.yaml) · [镜像渲染](helm/ng-gateway/templates/_helpers.tpl) · [nFPM 版本字段](https://nfpm.goreleaser.com/docs/configuration/)

Linux 资格与产品发布都由同一个[打包入口](linux/scripts/packaging/package.sh)取得构建宿主对应的 nFPM。按[打包器升级步骤](linux/README.md#复核或升级打包器)复核上游归档、实际包头、RPM 解压流长度和安装钩子。打包器升级会改变制品身份，已公开的旧包不得覆盖。

### 断点续发与升级验收

- **产品作业。** [发布工作流](../.github/workflows/release-publish.yml)只响应 GitHub Release 的 `published` 事件。先在隔离环境核对候选，不在普通推送或 PR 上传。事件标签、提交、预发布标记和 Cargo 版本必须一致。已有附件、被占用的 OCI 或 chart 目的地、无法判明的远端响应都会中止本次自动写入。稳定 Homebrew tap 只接受稳定版。产品作业不写 `latest`。若某项已公开，先保留原件并按下条逐一确认，禁止原样重跑发布作业。
- **逐件恢复。** 按产品或 SDK 的版本串行写入。同名 Git 标签先核对提交，同名资产、crate 或镜像先核对摘要。相同则复用，缺失则从同一批已保存的制品补传，冲突则停止并报告两个摘要。网络超时后先查远端。已经公开的不可变制品需要修正时，使用新版本。跨仓库发布有多个可见时点，逐项保存已完成结果。
- **升级验证。** 在隔离环境覆盖稳定版、预发布、标签和 Cargo 不符、非法版本、部分上传续跑、同名不同摘要、较旧维护分支晚于新稳定版结束，以及 SDK 作业和产品作业的分流。对承诺支持的升级链，用旧包建立带配置与数据的测试实例，再装新包，核对内置组件、配置、SQLite、重启和卸载钩子。[Linux 升级钩子](linux/scripts/hooks/preremove.sh)

当前支持指定安装、数据格式和目录摘要匹配时换用同格式构建。`build_id` 记录建库时的构建身份。跨格式升级须另行登记源格式、目标格式和迁移事务，并验收中断重试及一致备份恢复。[数据库身份检查](../ng-gateway-repository/src/persistence/installation/mod.rs) · [SQLite 一致备份](https://www.sqlite.org/backup.html)

## SDK 0.7.0 发版流程

### Linux x64 的指令集兼容性

本次参考宿主的 `rand` 启用了 `chacha20` 的 `rng` 特性。Rust 的 `x86_64-unknown-linux-gnu` 默认目标支持 SSE2，不能假定存在 SSE4.1。`chacha20 0.10.0` 的 SSE2 路径调用了[要求 SSE4.1 的函数](https://doc.rust-lang.org/core/arch/x86_64/fn._mm_extract_epi32.html)。根锁已采用[上游修复](https://github.com/RustCrypto/stream-ciphers/pull/580)所在的 `0.10.2`。即使一次优化构建能在模拟器上运行，也须核对[调用所需的目标特性](https://doc.rust-lang.org/reference/attributes/codegen.html#the-target_feature-attribute)。

升级时用 `rustc --print cfg --target x86_64-unknown-linux-gnu` 确认默认指令集，再用 `cargo tree --locked --offline --target x86_64-unknown-linux-gnu -p ng-gateway-bin -e normal,build -i chacha20` 核对实际依赖来源。分别记录参考宿主的根锁、归档内锁和仓外消费者独立解析的锁。上游撤回的版本仍可能存在于已有锁中，[新解析的依赖图](https://doc.rust-lang.org/cargo/reference/resolver.html#yanked-versions)需单独验证。

### 发行凭据

维护者核对四个包的 owner 和发布权限。需要补配时，在 crates.io 为这四个包创建限时 Token，在自己的终端交互执行 `cargo login --registry crates-io`，或配置 GitHub Actions Trusted Publishing。[SDK owner](https://crates.io/api/v1/crates/ng-gateway-sdk/owners) · [创建 crates.io Token](https://crates.io/settings/tokens) · [Trusted Publishing](https://crates.io/docs/trusted-publishing)

Docker Hub 使用对 `shiyuecamus/ng-gateway` 有推送权的身份。本机可通过 `docker login --username shiyuecamus` 交互输入读写 Token。使用 Actions 时，在仓库 `Settings → Secrets and variables → Actions` 核对 `DOCKERHUB_USERNAME` 和 `DOCKERHUB_TOKEN`。凭据留在凭据提供器或 Secrets 中，交接只记录账号、用途和已配置状态。[Docker Hub 仓库](https://hub.docker.com/r/shiyuecamus/ng-gateway) · [Docker 访问令牌](https://docs.docker.com/security/access-tokens/)

### 1. 冻结并排练

在干净的发布 checkout 中运行 `git submodule update --init --checkout ng-gateway-ui`。托管 runner 需要读取 UI gitlink 所指提交的权限。核对工具链、四个 manifest 和 Cargo.lock。以下命令在仓库根目录用 Bash 执行，使用 `shasum`、`jq` 和仓库固定的 Cargo。`out` 指向仓外的新目录，本次操作结束后保存其中的材料。[UI 子模块地址](../.gitmodules)

```bash
set -euo pipefail
out=$(mktemp -d "${TMPDIR:-/tmp}/ng-sdk-release.XXXXXXXX")
sdk_version=0.7.0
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
  archive="$out/packages/package/$pkg-$sdk_version.crate"
  (cd "$out/packages/package" && shasum -a 256 "$pkg-$sdk_version.crate") >> "$out/crates.sha256"
  tar -tzf "$archive" > "$out/$pkg.members"
done
```

审查每个归档的成员、规范化 `Cargo.toml` 和实际公开依赖。先冻结参考宿主，再从同一批四份归档独立编译南向驱动、北向插件和预算消费者。前两者在网关安装，第三个由独立 C 程序通过发行头文件调用。记录所有独立的锁文件、制品、提交和归档 SHA-256。隔离排练通过后，向发行人展示目标版本、归档摘要和待公开的镜像索引摘要。[SDK 原生入口与兼容边界](../ng-gateway-sdk/README.md) · [Cargo 发布](https://doc.rust-lang.org/cargo/reference/publishing.html)

### 2. 准备双架构参考镜像

在支持 `linux/amd64` 和 `linux/arm64` 的 Buildx builder 上，用冻结 checkout 构建 `sdk-reference` stage 并导出本机 OCI 归档。归档包含宿主、内嵌 UI、Modbus、ThingsBoard、示例配置和许可文件。[Dockerfile 的参考宿主阶段](docker/gateway.Dockerfile) · [参考宿主配置](docker/resources/sdk-reference.toml) · [Buildx OCI 导出](https://docs.docker.com/build/exporters/oci-docker/)

```bash
source_commit=$(cat "$out/source.commit")
ui_commit=$(cat "$out/ui.commit")
test "$(git rev-parse HEAD)" = "$source_commit"
test -z "$(git status --porcelain --ignore-submodules=none)"
oci_archive="$out/sdk-reference.oci.tar"
context="$out/sdk-context"
mkdir -p "$context/ng-gateway-ui"
git archive "$source_commit" | tar -xf - -C "$context"
git -C ng-gateway-ui archive "$ui_commit" | tar -xf - -C "$context/ng-gateway-ui"
docker buildx build --platform linux/amd64,linux/arm64 --target sdk-reference --build-arg SDK_VERSION="$sdk_version" \
  --file "$context/deploy/docker/gateway.Dockerfile" --tag "sdk-reference:$source_commit" \
  --label "org.opencontainers.image.revision=$source_commit" \
  --label "com.ng-gateway.ui.gitlink=$ui_commit" \
  --metadata-file "$out/image-build.json" --output "type=oci,dest=$oci_archive" "$context"
test "$(git rev-parse HEAD)" = "$source_commit"
test -z "$(git status --porcelain --ignore-submodules=none)"
index_digest=$(jq -er '.["containerimage.digest"]' "$out/image-build.json")
tar -xOf "$oci_archive" "blobs/sha256/${index_digest#sha256:}" > "$out/oci-index.json"
test "sha256:$(shasum -a 256 "$out/oci-index.json" | cut -d ' ' -f 1)" = "$index_digest"
linux_manifest() {
  jq -er --arg arch "$1" \
    '[.manifests[] | select(.platform.os == "linux" and .platform.architecture == $arch) | .digest] |
     if length == 1 then .[0] else error("expected one Linux manifest") end' "$out/oci-index.json"
}
amd64_digest=$(linux_manifest amd64)
arm64_digest=$(linux_manifest arm64)
printf '%s\n' "$index_digest" "$amd64_digest" "$arm64_digest" > "$out/oci-digests"
```

回读两个平台镜像的主仓提交、UI gitlink 和 SDK 版本。按下节准备 Modbus 对端后，给验装命令加上 `--local-archive "$oci_archive"`，并将 `--output` 设为 `$out/staged-consumption`。发行前将 `staged-consumption.json` 与 `journey-results.json` 放在同一目录。检查器会核对平台、OCI 子清单和归档校验和，再从业务读回和预算记录重新计算每个用例的摘要。[OCI 镜像配置](https://specs.opencontainers.org/image-spec/config/)

### 3. 正式发布与匿名验装

维护者获得独立发布授权后，可用本机仓外验装的收据执行下面的第 1 至 3 步。[Rust 发行入口](../ng-gateway-xtask/src/sdk/publication/mod.rs) 在同一仓库的工作树之间互斥执行。它先核实主仓和 UI 的远端版本，再逐包对比重新打包的字节，最后用 ORAS 保持原摘要复制双平台 OCI。已公开且内容相同的制品可以复用。遇到退出 101、连接中断或超时，先匿名读取索引与原件。结果仍不明确时停止，不自动重发。每次调用在输出根下单独保存输入、命令终态和复核结果。凭据交给相应的发布工具处理，受保护命令的输出不落盘。

```bash
cargo xtask sdk publish \
  --checkout "$PWD" --staged-receipt "$out/staged-consumption/staged-consumption.json" \
  --packages "$out/packages/package" --oci-archive "$oci_archive" --output "$out/publication"
```

已发布时，给上述命令加 `--verify-only`，只回读四个 crate、OCI 索引和两份 Linux 清单，不上传或覆盖远端制品。验装仍按下面步骤独立执行。

1. 按 `ng-gateway-error → ng-gateway-models → ng-gateway-plugin-wire → ng-gateway-sdk` 顺序执行，每次处理一个包。先查 `https://index.crates.io/ng/-g/<包名>` 中 `vers == "0.7.0"` 的记录。已存在时核对未撤回状态和冻结归档 checksum。404 或索引中无该版本可进入发布步骤。
2. 对待发包，为 `publish_pkg` 设置本轮选定的一个包名，例如首轮 `publish_pkg=ng-gateway-error`。从同一冻结 checkout 做官方 registry 的 dry-run，用 `cargo package` 输出可独立比对的单包归档。与第 1 节冻结归档逐字节一致后，再执行正式发布。每次等待公共索引出现该包的目标版本及对应 `cksum`，再处理依赖它的下一包。公共版本一旦发布不能替换。[crates.io 发布与 yank](https://doc.rust-lang.org/cargo/reference/publishing.html)

   ```bash
   : "${publish_pkg:?请设置本轮待发包名}"
   cargo publish --dry-run --locked --registry crates-io --target-dir "$out/check" -p "$publish_pkg"
   cargo package --locked --registry crates-io --target-dir "$out/check" -p "$publish_pkg"
   cmp "$out/packages/package/$publish_pkg-$sdk_version.crate" "$out/check/package/$publish_pkg-$sdk_version.crate"
   cargo publish --locked --registry crates-io --target-dir "$out/check" -p "$publish_pkg"
   ```

3. 在获得发行放行后，查看公共仓库 `sdk-0.7.0` 的现有摘要。标签缺失时复制本机归档，已存在时按上文的逐件恢复规则处理。复制需保留索引和两个平台摘要。[Skopeo 复制选项](https://github.com/containers/skopeo/blob/main/docs/skopeo-copy.1.md)

   ```bash
   public_repo=docker.io/shiyuecamus/ng-gateway
   skopeo copy --all --preserve-digests "oci-archive:$oci_archive" \
     "docker://$public_repo:sdk-$sdk_version"
   docker buildx imagetools inspect "$public_repo:sdk-$sdk_version"
   ```

4. 使用匿名 Docker 配置按 `docker.io/shiyuecamus/ng-gateway@sha256:…` 从公共仓库读回镜像。每种架构各准备两个仓外消费者，使用独立空 `CARGO_HOME`、target 目录、公共 crates.io 和自己的 `Cargo.lock`。依赖固定为 `ng-gateway-sdk = "=0.7.0"`。生成锁后执行 `cargo build --release --locked`，核对 registry 来源及 checksum。
5. 在隔离运行目录启动拉回的宿主。用有插件安装权限的测试账号，通过 Web 的驱动管理和插件管理分别探测、安装对应平台的 `.so` 或 `.dylib`。两个页面上传 multipart 字段 `file`，对应 `POST /api/driver/probe`、`/api/driver/install`、`/api/plugin/probe`、`/api/plugin/install`。公开镜像的插件为 Linux `.so`。在测试 Modbus 对端验证读取与获准写入，在独立 MQTT 对端核对发布和 PUBACK。重启同一宿主并重开同一份 SQLite，复核已安装项、数据和行为，比较安装前后的宿主摘要。[南向安装入口](../ng-gateway-web/src/api/boot/driver/mod.rs) · [北向安装入口](../ng-gateway-web/src/api/boot/plugin/mod.rs)

在冻结 checkout 中执行公开 SDK 验证器。仓内独立对端使用 libmodbus 3.2.0 处理本机回环的保持寄存器读取和写入。[Modbus 对端源码](../ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c) · [libmodbus 3.2.0](https://github.com/stephane/libmodbus/releases/tag/v3.2.0)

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

[Rust 验装入口](../ng-gateway-xtask/src/sdk/exercise.rs) 在两种 Linux 架构上分别构建三个仓外消费者。每次使用空的 Cargo 缓存、锁和构建目录，解析与下载完成后断网编译，记录执行架构与原生或仿真模式。真实宿主需要一个空的可写目录，镜像内公开配置与许可证固定为 0644。独立 Modbus 从站记录一次物理写入，独立 MQTT 订阅者核对写入前后和重启后的消息，网关端同时核对确认数。重放必须返回相同的操作 ID，回滚必须恢复安装前的数据库和身份。独立预算宿主验证跨库持有、全额释放、容量恰好、少一字节和关闭后拒绝。退出时回收本轮的进程、容器、临时镜像、registry 与构建目录，只保留两份关联摘要。

```bash
crate_args=()
for pkg in "${packages[@]}"; do
  checksum=$(shasum -a 256 "$out/packages/package/$pkg-$sdk_version.crate" | cut -d ' ' -f 1)
  crate_args+=(--crate "$pkg=$checksum")
done
cargo xtask sdk verify \
  --commit "$source_commit" --ui-commit "$(cat "$out/ui.commit")" \
  --index "$index_digest" --amd64 "$amd64_digest" --arm64 "$arm64_digest" \
  "${crate_args[@]}" --packages "$out/packages/package" \
  --modbus-peer "$modbus_peer" --output "$out/public-consumption"
```

记录本次部分完成、失败或撤回的具体包和镜像 digest。发生回退时选用已验证且数据库匹配的宿主、插件和 UI 组合。公共 crate 有缺陷时由 owner 评估 yank，并以新版本修复。对外说明用户应使用的精确 SDK 版本和宿主 digest。

## 四平台完整验收

每个目标需要能执行对应制品的环境，可复用本机、已有自托管 runner 或 GitHub 托管 runner。首次运行记录原生或翻译执行方式，保留实际 `uname -sm` 和 `rustc -vV`。编译器目标、布局检查、成功启动与真实业务旅程分别记录。[仓库目标格式检查](../ng-gateway-xtask/src/package/native/mod.rs) · [GitHub 托管 runner](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)

| 操作系统与 CPU | `RELEASE_TARGET` | 托管 runner 示例 |
| --- | --- | --- |
| Linux ARM64 | `aarch64-unknown-linux-gnu` | `ubuntu-24.04-arm` |
| Linux x86_64 | `x86_64-unknown-linux-gnu` | `ubuntu-24.04` |
| macOS ARM64 | `aarch64-apple-darwin` | `macos-15` |
| macOS Intel | `x86_64-apple-darwin` | `macos-15-intel` |

在每个平台独立检出同一 Gateway 提交和 UI gitlink，准备仓库固定的 Rust 工具链、Node/pnpm、CMake、protoc 及平台构建依赖。`RELEASE_TARGET` 从表中按本次预期目标设置。`run_dir` 是每台验证机独立的全新目录。

```bash
set -euo pipefail
: "${RELEASE_TARGET:?请从平台表设置本机目标}"
run_dir=$(mktemp -d "${TMPDIR:-/tmp}/ng-platform.XXXXXXXX")
run_dir=$(cd "$run_dir" && pwd -P)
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
cargo xtask package stage --kind full --cohort "$(cat "$run_dir/full-cohort.path")" \
  --output "$run_dir/payload" --target "$RELEASE_TARGET"
bash deploy/linux/scripts/runtime/verify-builtin.sh --package-only "$run_dir/payload"
```

逐平台使用独立配置、仅供测试的 SQLite、可用端口及测试对端。把 `[general].runtime_dir` 指向该平台的 `payload`，绑定回环或隔离测试网络，用 `payload/bin/ng-gateway-bin --config <该平台配置文件>` 启动。首次管理员凭据的位置由启动日志给出。完整构建包含宿主、十个南向驱动和四个北向插件，`libexec/ng-plugin-build-manifest.json` 和 `libexec/ng-plugin-build-payload.sha256` 是本次实物清单。[构建与启动](../README.zh-CN.md) · [制品打包器](../ng-gateway-xtask/src/package/stage.rs)

每个平台交付一行结果，并附原始输出。

| 检查 | 操作与核对项 |
| --- | --- |
| 构建组合 | 执行适用的默认、非 bench 合法全 features、UI 嵌入开关、分别启用 `modbus` 和 `opcua` 的 bench 组合，保存具体命令、退出码、测试通过/失败/忽略数 |
| 原生兼容 | 核对十南四北实物与清单，实际加载工厂及其描述符。用不匹配的架构或 ABI 测试拒绝，并核对授权、超时、迟到回调、末次释放和停机的可观察结果 |
| IEC 原件校验 | 原生暂存和安装验收均直接执行入包宿主，按[独立样本](../ng-gateway-xtask/src/verify/schema_probe/mod.rs)复核四版 SCL 和三版 NSD 的正反结果、退出码、宿主摘要与目标平台。交叉暂存只检查制品，须在目标平台补齐执行证据。 |
| 业务与恢复 | 在同一冻结宿主执行南北向安装、独立对端收发、同库重启，保留业务值、确认结果及宿主摘要。记录 Web UI 的实际加载和操作结果 |
| 环境或行为失败 | 标明平台、冻结提交及制品摘要、数据和发生环节。区分构建失败、缺可用 runner、翻译运行及原生业务失败。修复后仅复用仍与当前输入匹配的证据 |

四个平台的完整结果单独交给维护者归档。发布者用双 Linux 参考镜像的实测结果签收 SDK 发行。
