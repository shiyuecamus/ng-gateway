# 红队反审报告 C：Wave 0–4 真实编译依赖死锁、Fork 退场隐蔽传递链、测试资产误删风险与前端构建落地审计

> **审查角色**：红队反审委员会 · 审查面 C（Wave 0–4 真实编译依赖死锁、Fork 退场隐蔽传递链、测试资产误删风险与前端构建落地审计官）
> **工作目录**：`ng-gateway` 仓库根目录（只读实证，未改动仓库内任何文件）
> **被审设计文档**：[00-master-redesign-plan.md](../redesign/00-master-redesign-plan.md)、[03-testing-verification-and-ci-redesign.md](../redesign/03-testing-verification-and-ci-redesign.md)、[09-third-party-fork-elimination-and-crate-adoption.md](../redesign/09-third-party-fork-elimination-and-crate-adoption.md)、[11-web-axum-openapi-and-ui-redesign.md](../redesign/11-web-axum-openapi-and-ui-redesign.md)

---

## 执行总览：红队风险总账

通过全仓源码 `rg`、`Cargo.toml`/`Cargo.lock` 依赖图穿透、`ng-gateway-xtask` 与 `.github/workflows/check-build.yml` 规则核查及 `ng-gateway-ui` 子模块实地检视，共查出 **11 项 `[P0 阻塞级施工坑]`**、**6 项 `[P1 需调整顺序或细化]`** 与 **3 项 `[P2 建议完善]`**。若不先修正以下阻塞项直接按 `redesign/00` 开工，**Wave 0 当天即会编译失败且 100% 卡死在现网 CI，Wave 1 会误删 `open62541`/`VirtualMelsecR` 唯一构建资产并把 `deploy/` 打包链打断 8 周，Wave 2 会陷入不可编译的超级耦合死锁环，前端 `ng-gateway-ui` 会因 monorepo 循环依赖和不存在的 `test:unit` 脚本直接红灯**。

| 编号 | 等级 | 归属波次 | 核心红队发现（一句话定性） |
|---:|:---:|:---:|---|
| **C-01** | **`[P0 阻塞级施工坑]`** | Wave 0 | `W0-02` 卸载 `third-party/aws-lc-rs` 时漏改 `async-opcua-crypto` 私有符号 `RSA_PKCS1_SHA1_FOR_LEGACY_USE_ONLY`（生产代码）及 `tests/authentication.rs` 5 处私有符号；且严禁在 Wave 0 删除 `SecurityPolicy::{Basic128Rsa15,Basic256}` 枚举变体（30+ 处 `async-opcua-{core,client,server}` 直接匹配） |
| **C-02** | **`[P0 阻塞级施工坑]`** | Wave 0 | `W0-02` 卸载 `third-party/pkcs5` & `scrypt` 漏改 `third-party/sfio-rustls-config/Cargo.toml` 中 **2 处硬路径**（第 49 行 `path = "../pkcs5"` + 第 112 行 `[patch.crates-io]`），直接删目录会导致 Cargo 当场无法解析依赖图 |
| **C-03** | **`[P0 阻塞级施工坑]`** | Wave 0 / 1 | **Wave 0 排在 Wave 1 之前在现网 `main` 上 100% 过不了 CI**：`check-build.yml` 强制执行的 `native_review.rs:488` 硬断言 `panic = "abort"`、`AR008` 锁死 `Cargo.lock` SHA-256、`vendor_provenance.rs` 锁死 29 个 Fork 清单、`native-cases.toml` 锁死 Wave 0 修改的多个文件；且 `W0-02` 验收依赖的 `deny.toml` 要到 Wave 1 才落盘 |
| **C-04** | **`[P0 阻塞级施工坑]`** | Wave 2 | `third-party/dnp3` 保留引发的 `sfio-rustls-config` 隐蔽断裂链：`redesign/09` §1.4 仅改 `dnp3/src/tcp/tls/master.rs`，漏掉 `outstation.rs`、`tls/mod.rs`、`master/owner_tests.rs` 及 `ng-driver-dnp3/tests/native_tls_*.rs` 4 处编译面，直接删 `sfio-rustls-config` 会导致 `dnp3` 当场编不过 |
| **C-05** | **`[P0 阻塞级施工坑]`** | Wave 1 | `redesign/03` 资产迁移与删除时序倒置：**Phase 1 先 `git rm -rf` 删除了 `verify/gateway/`、`verify/peers/`、`verify/iec61850/` 和 `verification/`，Phase 2 才建 `tools/test-peers/Dockerfile`**——导致仓库内唯一的 `open62541` 构建脚本与 C 源码（`subscription.c`）、`VirtualMelsecR` 锁文件（`melsec.json`）与构建代码（`melsec.rs`）在提取前即被物理销毁 |
| **C-06** | **`[P0 阻塞级施工坑]`** | Wave 1 | `redesign/03` Phase 1 要求将 `schema_probe` 7 组 XML 样本迁入 `ng-iec61850-lint/tests/schema_smoke.rs`，但 `ng-iec61850-lint` 直到 **Wave 3 (`W3-05`)** 才创建，形成跨波次悬空目录 |
| **C-07** | **`[P0 阻塞级施工坑]`** | Wave 1 | `redesign/03` 的 `deny.toml`（禁用 `actix-*`/`libloading`）、`ci-nightly.yml`（构建 `--bins gateway,netd,iec61850-lint` 与运行 `miri` 测 `realtime::seqlock`/`ng-gateway-plugin-sdk`）把 **Wave 2–4 的终态硬编码进了 Wave 1 门禁**，Wave 1 一上线就会连续红灯 8–12 周 |
| **C-08** | **`[P0 阻塞级施工坑]`** | Wave 2 | `redesign/00` 的 `W2-01/02 → W2-04 → W2-03` 切分顺序**存在绝对编译死锁环**：`ng-gateway-web` 16 个文件直接读写 `third-party/actix-http` 私有字段 `head.output_owner`，`storage/repository` 紧绑 `sqlx-sqlite`/`sea-orm` 魔改 API，10 个第三方 Fork 反向依赖 `ng-gateway-runtime`。不倒置为 **Leaf-First 退 Fork → 最后解散 `ng-gateway-runtime`** 就无法拆成独立可编译 PR |
| **C-09** | **`[P0 阻塞级施工坑]`** | Wave 2 | 前端 Monorepo 循环依赖坑：`redesign/11` 删除 `packages/types/src/generated/`（6 文件）与 `packages/effects/layouts/.../logging/generated/`（5 文件）并改由 `apps/web-antd/src/api/generated/openapi.d.ts` 替代，但 `packages/*` 实际直接 import 这些文件，且 pnpm workspace 禁止 `packages/*` 反向依赖 `apps/web-antd/*` |
| **C-10** | **`[P0 阻塞级施工坑]`** | Wave 1 / 2 | `redesign/03` `ci-pr.yml` 执行 `pnpm --filter @vben/web-antd test:unit`，但 `ng-gateway-ui/apps/web-antd/package.json` **根本没有 `test:unit` 脚本**（它只在根 `ng-gateway-ui/package.json:37` 定义），PR 前端 CI 上线即 100% 报错 |
| **C-11** | **`[P0 阻塞级施工坑]`** | Wave 1 / 2 | `redesign/03` 与 `redesign/11` 对 `xtask openapi` 存在 **3 重直接冲突**（CLI 参数 `--check` vs `check`、输出路径 `openapi.json`+`schema.d.ts` vs `openapi.v1.json`+`openapi.d.ts`、进程隔离 `--bin ng-openapi-export` vs 直接库依赖 `ng_gateway_web` 毁掉 `<4s` 编译目标） |
| **C-12** | `[P1 需调整顺序或细化]` | Wave 1 | 漏掉第 7 个真实协议对端 **EtherNet/IP**（`verify/ethernet_ip/` + `cip-scalar-reference` CMake/Patch + `logix-reference` C#）及 `verification/system/locks/{opcua,mms,broker}.json` 的迁移/处置边界 |
| **C-13** | `[P1 需调整顺序或细化]` | Wave 1 | 现网 6 个 `deploy/{linux,homebrew,docker}` 打包脚本与 `apps/web-antd/package.json` (`test:e2e`) 强依赖旧 `xtask verify-ui` / `--cohort-path-file` / `package stage` / `package nfpm`，Wave 1 直接删除旧子命令会导致全平台打包与本地 E2E 在 Wave 1–2 期间失能 |
| **C-14** | `[P1 需调整顺序或细化]` | Wave 2 | `redesign/09` 清退 `triomphe` 漏掉了 `ng-gateway-sdk/src/allocation/mod.rs:194-296` 与 `ng-gateway-runtime/src/admission/delegate.rs:142` 的 `Arc::into_unique` + `Finalizer` 副本 |
| **C-15** | `[P1 需调整顺序或细化]` | Wave 2 | `ng-gateway-ui` 是独立 Git Submodule（`.gitmodules` 指向 `ng-gateway-ui.git`），缺少主仓与子模块的双仓分支协同、OpenAPI 漂移门禁跨仓提交顺序、`.npmrc` 硬编码 `npmmirror.com` 在 GitHub Actions 美区抖动及离线 `pnpm-lock.yaml` 同步方案 |
| **C-16** | `[P1 需调整顺序或细化]` | Wave 2 | `apps/web-antd/tests/e2e/gateway.ts` 硬编码导入旧 `api/generated/*.d.ts`、直写已删表 `commissioning_draft`/`commissioning_source`/`gateway_boot` 及强绑 `NG_TEST_NATIVE_ARTIFACT_DIR` cohort 目录；E2E 删改清单漏列 `iec61850-nsd.spec.ts` 与 Python fixtures |
| **C-17** | `[P1 需调整顺序或细化]` | Wave 2 | 菜单种子 `id: 20`（`/maintenance/resource-quotas` → `/maintenance/system-health`）不仅需改新库初始化，还必须在 `sea-orm-migration` 中补充存量库 `UPDATE menu` 幂等迁移，否则老库升级后侧边栏仍跳转已删除路由报 404 |
| **C-18** | `[P2 建议完善]` | Wave 1–3 | `redesign/03` 中 `deny.toml` `wrappers` 引用了重命名/尚未存在的 crate 名（`ng-gateway-repository`、`ng-gateway-plugin-host`），且 `ci-pr.yml`/`ci-nightly.yml`/`release.yml` 在 Wave 3 移除 `libpcap` 后仍保留 `apt-get install libpcap0.8-dev` |
| **C-19** | `[P2 建议完善]` | Wave 1 / 4 | `redesign/03` 多处称 `SoA Seqlock` 为 `unsafe primitives` 并要求 `#[expect(unsafe_code)]`，与 `redesign/00`/`07` 锁定的“0 `unsafe` 纯安全原子 `SoA + Per-Slot Seqlock`”口径冲突（仅 `memfd` 共享内存 `ringbuf` 需要 `unsafe`） |
| **C-20** | `[P2 建议完善]` | Wave 0 | `W0-02` 目标版本 `aws-lc-rs >= 1.20.0` 需在落地前于真实 crates.io 索引校验确切可用补丁号及与 `rustls 0.23.46`/`rcgen 0.14.10`/`jsonwebtoken 11.1.0` 的最小兼容版本，避免写死不存在的版本号导致 `cargo update` 失败 |

---

## 一、Wave 0 真实编译依赖死锁与现网 CI 冲突实证核查

### 1.1 炸弹 1：`W0-02` 卸载 `aws-lc-rs`、`pkcs5`、`scrypt` 的编译断裂链

#### `[P0 阻塞级施工坑]` C-01：`third-party/aws-lc-rs` 私有魔改符号在 `async-opcua-crypto` 的真实全量调用面与级联枚举陷阱

实地核查 [vendor-provenance.json](../../../ng-gateway-xtask/verification/architecture/vendor-provenance.json) 与 [third-party/aws-lc-rs](../../../third-party/aws-lc-rs/Cargo.toml#L84-L90)，`third-party/aws-lc-rs`（`1.18.2`）共修改了 5 个文件，新增了私有 feature **`legacy-rsa`** 与以下 **5 组上游 `aws-lc-rs` 完全不存在的私有符号**：

| 私有符号 / 补丁 | 源码定义位置 | 全仓真实调用方（100% `rg` 实证） | `redesign/00` & `09` 是否覆盖 |
|---|---|---|---|
| `feature = "legacy-rsa"` | [third-party/aws-lc-rs/Cargo.toml#L87](../../../third-party/aws-lc-rs/Cargo.toml#L87) | [third-party/async-opcua-crypto/Cargo.toml#L110](../../../third-party/async-opcua-crypto/Cargo.toml#L110) | `09` 覆盖；`00` 未提及 |
| `RsaKeyPair::generate_legacy(bits)` | [third-party/aws-lc-rs/src/rsa/key.rs#L182](../../../third-party/aws-lc-rs/src/rsa/key.rs#L182) | [rsa_key.rs#L197](../../../third-party/async-opcua-crypto/src/rsa_key.rs#L197)、**[tests/authentication.rs#L255](../../../third-party/async-opcua-crypto/src/tests/authentication.rs#L255)** | **漏改 `tests/authentication.rs`** |
| `RsaKeyPair::from_legacy_pkcs8` / `from_legacy_der` | [third-party/aws-lc-rs/src/rsa/key.rs#L164-L175](../../../third-party/aws-lc-rs/src/rsa/key.rs#L164-L175) | [rsa_key.rs#L254-L256](../../../third-party/async-opcua-crypto/src/rsa_key.rs#L254-L256)、**[tests/authentication.rs#L178](../../../third-party/async-opcua-crypto/src/tests/authentication.rs#L178)** | **漏改 `tests/authentication.rs`** |
| `PrivateDecryptingKey::from_legacy_pkcs8` & `PublicEncryptingKey::from_legacy_der` | [third-party/aws-lc-rs/src/rsa/encryption.rs#L71](../../../third-party/aws-lc-rs/src/rsa/encryption.rs#L71), [#L204](../../../third-party/aws-lc-rs/src/rsa/encryption.rs#L204) | [rsa_key.rs#L379](../../../third-party/async-opcua-crypto/src/rsa_key.rs#L379)、**[tests/authentication.rs#L180](../../../third-party/async-opcua-crypto/src/tests/authentication.rs#L180)**、**[#L188](../../../third-party/async-opcua-crypto/src/tests/authentication.rs#L188)** | **漏改 `tests/authentication.rs`** |
| **`signature::RSA_PKCS1_SHA1_FOR_LEGACY_USE_ONLY`** | [third-party/aws-lc-rs/src/signature.rs#L857-L858](../../../third-party/aws-lc-rs/src/signature.rs#L857-L858) | **[rsa_key.rs#L304](../../../third-party/async-opcua-crypto/src/rsa_key.rs#L304)**（生产代码！）、**[tests/authentication.rs#L194](../../../third-party/async-opcua-crypto/src/tests/authentication.rs#L194)** | **`00` 与 `09` 均完全遗漏！必编译失败！** |
| `OaepPublicEncryptingKey::max_plaintext_size` `saturating_sub` | [third-party/aws-lc-rs/src/rsa/encryption/oaep.rs#L169](../../../third-party/aws-lc-rs/src/rsa/encryption/oaep.rs#L169) | 仅由 [tests/authentication.rs#L228-L229](../../../third-party/async-opcua-crypto/src/tests/authentication.rs#L228-L229) 的 1024-bit legacy key 测试触发 | 删 legacy 测试后无影响 |

此外，**`ng-gateway-pki/`、`ng-gateway-southward/opcua/`、`ng-gateway-northward/opcua-server/` 均未直接调用 `aws-lc-rs` 私有符号**，所有私有调用 100% 集中在 `third-party/async-opcua-crypto`。

**更隐蔽的级联编译陷阱（枚举删除误伤）**：
- `redesign/09` §1.3 Wave 0 步骤 1 要求在 [ng-gateway-southward/opcua/src/types.rs#L491-L505](../../../ng-gateway-southward/opcua/src/types.rs#L491-L505) 移除 `SecurityPolicy::Basic128Rsa15` 和 `Basic256`，但漏改了同一 crate 的 [ng-gateway-southward/opcua/src/trust.rs#L34](../../../ng-gateway-southward/opcua/src/trust.rs#L34) 及测试 [#L292-L294](../../../ng-gateway-southward/opcua/src/trust.rs#L292-L294)（直接匹配这两个变体）。
- 如果有人据此在 `third-party/async-opcua-crypto/src/security_policy.rs` 也删掉 `Basic128Rsa15`/`Basic256` 变体，会瞬间炸毁 **30+ 处**同仓调用方：
  - [third-party/async-opcua-server/src/builder.rs#L132-L159](../../../third-party/async-opcua-server/src/builder.rs#L132-L159)、[config/endpoint.rs#L89-L182](../../../third-party/async-opcua-server/src/config/endpoint.rs#L89-L182)、[authenticator.rs#L354-L399](../../../third-party/async-opcua-server/src/authenticator.rs#L354-L399)；
  - [third-party/async-opcua-client/src/session/client.rs#L904-L905](../../../third-party/async-opcua-client/src/session/client.rs#L904-L905)、[config.rs#L704-L829](../../../third-party/async-opcua-client/src/config.rs#L704-L829)；
  - [third-party/async-opcua-core/src/tests/{comms,secure_channel,chunk}.rs](../../../third-party/async-opcua-core/src/tests/comms.rs#L11) 及 [token_lifecycle_tests.rs#L179-L180](../../../third-party/async-opcua-core/src/comms/secure_channel/token_lifecycle_tests.rs#L179-L180)。

---

#### `[P0 阻塞级施工坑]` C-02：`W0-02` 卸载 `third-party/pkcs5` & `scrypt` 漏改 `sfio-rustls-config/Cargo.toml` 隐藏硬路径

实地 `rg "pkcs5|scrypt"` 发现 `third-party/pkcs5` 的路径依赖分散在 **4 处 Manifest** 中：
1. 根 [Cargo.toml#L75-L76](../../../Cargo.toml#L75-L76)（`exclude`）与 [#L173](../../../Cargo.toml#L173)（`[patch.crates-io]`）；
2. [third-party/dnp3/Cargo.toml#L140-L141](../../../third-party/dnp3/Cargo.toml#L140-L141)（`[patch.crates-io] pkcs5 = { path = "../pkcs5" }`）；
3. **[third-party/sfio-rustls-config/Cargo.toml#L47-L50](../../../third-party/sfio-rustls-config/Cargo.toml#L47-L50)**（`[dependencies.pkcs5] version = "0.7.1", path = "../pkcs5"` —— 直接相对路径依赖！）；
4. **[third-party/sfio-rustls-config/Cargo.toml#L111-L112](../../../third-party/sfio-rustls-config/Cargo.toml#L111-L112)**（`[patch.crates-io] pkcs5 = { path = "../pkcs5" }` —— `redesign/09` §1.3 漏掉此节！）。

**好消息（实证确认无私有 API 阻断）**：检查 [third-party/sfio-rustls-config/src/pem/kdf.rs](../../../third-party/sfio-rustls-config/src/pem/kdf.rs#L1-L185) 与 [third-party/pkcs5/src/pbes2/encryption.rs](../../../third-party/pkcs5/src/pbes2/encryption.rs#L1-L125) 确认：`third-party/pkcs5` 与 `third-party/scrypt` 的魔改仅为内部 `Zeroizing` 内存擦除，未添加任何私有公开 API，`sfio-rustls-config` 只调用了 `pkcs5 0.7.1` 上游标准 API。因此只要**同步清理上述全部 4 处路径/patch**，即可安全退回 crates.io 上游 `pkcs5 0.7.1` + `scrypt 0.11.0`。

#### `W0-02` 精确可编译修正步骤（确保 Wave 0 100% 独立编译通过）
1. **在 `third-party/async-opcua-crypto` 剥离全部 `legacy-rsa` 私有符号（保留 `SecurityPolicy` 变体定义不删枚举）**：
   - [third-party/async-opcua-crypto/Cargo.toml#L110](../../../third-party/async-opcua-crypto/Cargo.toml#L110)：`features = ["non-fips", "legacy-rsa"]` → `features = ["non-fips"]`；
   - [third-party/async-opcua-crypto/src/rsa_key.rs](../../../third-party/async-opcua-crypto/src/rsa_key.rs#L180-L385)：
     - `PrivateKey::generate`（L197）：`< 2048` 位直接返回 `Err(Error::new(StatusCode::BadSecurityPolicyRejected, "RSA keys < 2048 bits are deprecated"))`，删除 `RsaKeyPair::generate_legacy(bits)` 分支；
     - `PrivateKey::from_der`（L250-L258）与 `PublicKey::from_spki`（L375-L382）：若 `legacy == true`（< 2048 位）直接返回 `Err(invalid_key())`，仅保留 `RsaKeyPair::from_pkcs8` / `from_der` 与 `PublicEncryptingKey::from_der`；
     - `PrivateKey::sign`（L304）：`RsaSignatureAlgorithm::Pkcs1Sha1` 分支改为直接返回 `Err(Error::new(StatusCode::BadSecurityPolicyRejected, "RSA PKCS#1 SHA-1 signing is deprecated"))`，不再引用 `&signature::RSA_PKCS1_SHA1_FOR_LEGACY_USE_ONLY`；
     - `PublicKey::verify`（L407-L413）：保留仅对现代策略调用 `RSA_PKCS1_2048_8192_SHA256` / `RSA_PSS_2048_8192_SHA256`，`Pkcs1Sha1` 直接返回 `false`；
   - [third-party/async-opcua-crypto/src/tests/authentication.rs#L170-L290](../../../third-party/async-opcua-crypto/src/tests/authentication.rs#L170-L290) 与 [rsa_key/tests.rs#L189-L430](../../../third-party/async-opcua-crypto/src/rsa_key/tests.rs#L189-L430)：删除直接调用 5 个 `aws-lc-rs` 私有 legacy 符号的测试，并将 `Basic128Rsa15`/`Basic256` 用例改为断言返回拒绝错误（或先在 `policy/aes.rs`、`tests/crypto.rs` 中显式更新预期）。
2. **在 `ng-gateway-southward/opcua` 同步收敛**：若 Wave 0 在 [types.rs#L491-L505](../../../ng-gateway-southward/opcua/src/types.rs#L491-L505) 移除枚举变体，必须同步更新 [trust.rs#L34](../../../ng-gateway-southward/opcua/src/trust.rs#L34) 与 [#L292-L294](../../../ng-gateway-southward/opcua/src/trust.rs#L292-L294)（或保留反序列化拒绝报错以确保旧配置反序列化给出可读错误而非 serde 未知变体 panic）。
3. **一次性清除全部 4 处 `pkcs5` / `scrypt` 路径引用**：
   - 删根 [Cargo.toml#L72,75,76](../../../Cargo.toml#L72-L76)（`exclude`）与 [#L145,173](../../../Cargo.toml#L145-L173)（`[patch.crates-io]`）；
   - 删 [third-party/dnp3/Cargo.toml#L140-L141](../../../third-party/dnp3/Cargo.toml#L140-L141) 的 `[patch.crates-io]`；
   - 删 [third-party/sfio-rustls-config/Cargo.toml#L49](../../../third-party/sfio-rustls-config/Cargo.toml#L49) 的 `path = "../pkcs5"` 及 [#L111-L112](../../../third-party/sfio-rustls-config/Cargo.toml#L111-L112) 的 `[patch.crates-io]`；
   - 物理删除 `third-party/{aws-lc-rs,pkcs5,scrypt}`，升级根 `Cargo.toml` 的 `aws-lc-rs` 至 crates.io 已发布且修复 CVE 的最新 1.x 版本（见 **C-20**），执行 `cargo update -p aws-lc-rs -p pkcs5 -p scrypt && cargo check --workspace --all-targets -j 2`。

---

### 1.2 炸弹 2：`third-party/dnp3` 暂维持现状引发的隐藏传递链实证

#### `[P0 阻塞级施工坑]` C-04：Wave 2 删除 `third-party/sfio-rustls-config` 漏改 `dnp3` 4 处调用面导致编不过

实地读取 [third-party/dnp3/Cargo.toml](../../../third-party/dnp3/Cargo.toml#L40-L141) 与 [third-party/sfio-rustls-config/Cargo.toml](../../../third-party/sfio-rustls-config/Cargo.toml#L25-L112) 确认完整传递链如下：

```text
ng-gateway-southward/dnp3 (features = ["unstable", "serial", "tls-aws-lc"])
  └─▶ third-party/dnp3 (1.7.0)
        ├── [无 ng-gateway-* 直接依赖；无 third-party/tokio PreparedBlockingTask 调用]
        ├── [patch.crates-io] pkcs5 = { path = "../pkcs5" }  ──▶ Wave 0 必须删！
        └── sfio-rustls-config = { version = "0.4.0", path = "../sfio-rustls-config", optional = true }
              ├── ng-gateway-pki = { path = "../../ng-gateway-pki" }  ← 反向依赖首方！
              ├── pkcs5 = { version = "0.7.1", path = "../pkcs5" }    ──▶ Wave 0 必须删！
              └── [patch.crates-io] pkcs5 = { path = "../pkcs5" }     ──▶ Wave 0 必须删！
```

**关键实证结论**：
1. **`dnp3` 不依赖其他任何 `third-party/*` 魔改补丁**：全量 `rg` 证实 `third-party/dnp3/src/` 对 `PreparedBlockingTask`、`ByteBudget`、`ByteLease`、`DataLease`、`ng_gateway_*` 均为 **0 命中**（仅 [master.rs#L30,172](../../../third-party/dnp3/src/tcp/tls/master.rs#L30) 有一个纯泛型占位字段 `_material_owner: Option<Arc<dyn Send + Sync>>` 与 `retain_material()`）。
2. **crates.io 上确实存在官方 `sfio-rustls-config = "0.4.0"`**（`MIT OR Apache-2.0`，且零首方反向依赖）。本地 Fork `third-party/sfio-rustls-config` 仅新增了 `ng-gateway-pki` 严格 PEM 解析、PBES2/scrypt 资源门禁（`pem/kdf.rs`）和自定义函数 **`sfio_rustls_config::client::authority_pem()`**（[client.rs#L88](../../../third-party/sfio-rustls-config/src/client.rs#L88)）。
3. **为什么 `redesign/09` §1.4 的 Wave 2 删法会当场编译失败**：`redesign/09` 仅要求删除 `third-party/dnp3/Cargo.toml` 的 `sfio-rustls-config` 依赖并改动 `master.rs`，但实证显示 **`third-party/dnp3` 与 `ng-driver-dnp3` 共有 6 处编译面依赖 `sfio-rustls-config`**：
   - [third-party/dnp3/src/tcp/tls/master.rs#L1,94,128,156](../../../third-party/dnp3/src/tcp/tls/master.rs#L1-L166)：`ServerNameVerification`、`authority()`、`self_signed()`、`authority_pem()`；
   - **[third-party/dnp3/src/tcp/tls/outstation.rs#L1,170,199](../../../third-party/dnp3/src/tcp/tls/outstation.rs#L1-L216)**（漏改！）：`TlsServerConfig::{new,full_pki,self_signed}` 全部调用 `sfio_rustls_config::server::{authority,self_signed}` 和 `ClientNameVerification`；
   - **[third-party/dnp3/src/tcp/tls/mod.rs#L51-L52,99-113](../../../third-party/dnp3/src/tcp/tls/mod.rs#L51-L115)**（漏改！）：`impl From<sfio_rustls_config::Error> for TlsError`、`impl From<MinTlsVersion> for sfio_rustls_config::ProtocolVersions`；
   - **[third-party/dnp3/src/tcp/tls/master/owner_tests.rs#L10,39](../../../third-party/dnp3/src/tcp/tls/master/owner_tests.rs#L10-L45)**（漏改！）：调用 `sfio_rustls_config::server::authority`；
   - **[ng-gateway-southward/dnp3/tests/native_tls_ownership.rs#L68](../../../ng-gateway-southward/dnp3/tests/native_tls_ownership.rs#L68)**（漏改！）：调用 `TlsClientConfig::full_pki`；
   - **[ng-gateway-southward/dnp3/tests/native_tls_outstation_ownership.rs#L98](../../../ng-gateway-southward/dnp3/tests/native_tls_outstation_ownership.rs#L98)**（漏改！）：调用 `TlsServerConfig::full_pki`。
   - 且 [third-party/dnp3/Cargo.toml#L123-L134](../../../third-party/dnp3/Cargo.toml#L123-L134) 开启了 `missing_docs = "deny"`、`unreachable_pub = "deny"`、`unused = "deny"`，删不干净即直接触发编译器 error。

#### 可执行修正方案（二选一）
- **方案 A（推荐 · 零 `sfio-rustls-config` 依赖且最小化维护面）**：
  1. 删 `third-party/sfio-rustls-config` 目录，并从 `third-party/dnp3/Cargo.toml` 移除 `sfio-rustls-config` 依赖与 `tls`（ring）feature，保留 `tls-aws-lc = ["enable-tls", "tokio-rustls"]`；
  2. 在 `master.rs` 与 **`outstation.rs`** 分别提供 `TlsClientConfig::from_rustls_config(ServerName<'static>, Arc<rustls::ClientConfig>, bool)` 与 `TlsServerConfig::from_rustls_config(Arc<rustls::ServerConfig>)`，彻底移除依赖 `sfio_rustls_config` 的 `new`/`full_pki`/`self_signed`/`authority_pem` 及 `tls/mod.rs` 中的两个 `From` impl；
  3. 同步改写 `third-party/dnp3/src/tcp/tls/master/owner_tests.rs` 及 `ng-gateway-southward/dnp3/tests/native_tls_{outstation_,}ownership.rs`，改为通过 `ng_gateway_pki` / `rustls` 原生构建 `ClientConfig`/`ServerConfig` 注入。
- **方案 B（最小改动方案 · 保留 `dnp3` 全部既有公开 API）**：
  1. 删 `third-party/sfio-rustls-config` 目录，将 `third-party/dnp3/Cargo.toml:75-78` 改为指向 **crates.io 官方上游 `sfio-rustls-config = "0.4.0"`**（去掉 `path = "../sfio-rustls-config"`）；
  2. 仅删除 `master.rs` 私有补丁 `authority_pem()` & `retain_material()`，新增 `TlsClientConfig::from_rustls_config(...)` 供 `ng-gateway-southward/dnp3/src/tls.rs` 调用。如此既 **100% 消除本地 Fork 与反向首方依赖**，又零破坏保留 `outstation.rs` 及全部现有 TLS 测试。

---

### 1.3 炸弹 3：Wave 0 排在 Wave 1 之前引发的现网 CI 四重死锁

#### `[P0 阻塞级施工坑]` C-03：现网 `check-build.yml` + `xtask` 100% 拒收 Wave 0 所有改动

实地核查 [.github/workflows/check-build.yml#L1-L280](../../../.github/workflows/check-build.yml#L1-L280)（对 `main` 的每次 `push`/`pull_request` 自动触发）及 `ng-gateway-xtask/src/`，Wave 0 四个任务会**全部撞死在现网闸门上**：

| Wave 0 任务与改动 | 触发的现网 `xtask` / CI 硬锁 | 精确源码证据 | 结果 |
|---|---|---|---|
| **W0-01**：`Cargo.toml` 切 `panic = 'unwind'` | `native_review.rs` 硬断言 `panic = "abort"`；`isolated_compiler` / `verify/compiler` / `injection` 校验 `-C panic=abort` | [native_review.rs#L488](../../../ng-gateway-xtask/src/architecture/authored/native_review.rs#L488) (`release.get("panic") == Some("abort")`)、[isolated_compiler.rs#L148](../../../ng-gateway-xtask/src/isolated_compiler.rs#L148) | **CI `quick` Job 必红** |
| **W0-02**：删 `aws-lc-rs`/`pkcs5`/`scrypt` 并更新 `Cargo.lock` | `AR008` 全量 8 份 `resource-contracts*.json` 锁死 `Cargo.lock` SHA-256；`vendor_provenance.rs` 锁死 29 个 `third-party/*` 包及 `manifest_sha256`/`source_sha256`；且 `deny.toml` 尚不存在（Wave 1 才创建），`W0-02` 验收命令 `cargo deny check advisories` 无配置可跑 | [resource_policy.rs#L26,81-104](../../../ng-gateway-xtask/src/architecture/resource_policy.rs#L81-L104)、[vendor_provenance.rs#L14](../../../ng-gateway-xtask/src/architecture/vendor_provenance.rs#L14)、[vendor-provenance.json](../../../ng-gateway-xtask/verification/architecture/vendor-provenance.json) | **CI `quick` + `compiler-contexts` 必红** |
| **W0-01 / W0-03 / W0-04**：改 `cors.rs`、`/probe`、停 [QuotaAlarmMonitor](../../../ng-gateway-core/src/northward/alarm_monitor.rs#L48)、改 SQLite 连接池及 Modbus/OPC UA/DLT645/CJT188 | `native-cases.toml` 实测锁定 `Cargo.toml`、`probe`、`network`、`quota`、`sqlite`、`modbus`、`opcua`、`cjt188`、`dnp3` 等输入 SHA-256；[verify/cases/collection.rs#L34-L336](../../../ng-gateway-xtask/src/verify/cases/collection.rs#L34-L336) 锁定具体测试名；`check-build.yml` 每次 PR 强跑 `verify bindings`、`verify isolation`、`verify fixtures`、`qualification` | [native-cases.toml](../../../ng-gateway-xtask/verification/architecture/native-cases.toml)、[check-build.yml#L55-L62](../../../.github/workflows/check-build.yml#L55-L62) | **任意一行改动即触发 `Unreviewed registry / inputs changed` 阻断** |

#### 必须调整的分支策略与前置解锁顺序
**严禁按当前 `redesign/00` 在带 `check-build.yml` 的 `main` 上先做 Wave 0 再做 Wave 1！** 修正为两轨择一（强烈推荐 **方案 1**）：
1. **方案 1（重构分支先解 CI 枷锁 → 立即做 Wave 0 止血 → 再收尾 Wave 1）**：
   - 从 `main` 切出长期重构集成分支 **`refactor/v1`**（并与 `ng-gateway-ui` 子模块同步切出 `refactor/v1`）；
   - **Step 0（Day 1，`PR-0.0` 解锁 PR）**：在 `refactor/v1` 上先落盘 **Wave 1 适配过渡版** `ci-pr.yml`（先仅跑 `fmt` + `clippy` + `cargo nextest` + `cargo deny check advisories/sources/licenses`，**暂不启用** Wave 2 才合法的 `actix-*`/`libloading` `[bans].deny`）、移除 `check-build.yml` 的强制闸门，并把 `ng-gateway-xtask` 的 `AR008`/`native_review`/`vendor_provenance` 退出阻断（暂不动待迁移的对端源码）；
   - **Step 1（Day 2–5，Wave 0 `W0-01`..`W0-04`）**：在 5–10 分钟绿色新 CI 下立即落地所有 P0 安全/密码库/闪存/协议止血；
   - **Step 2（Week 2，Wave 1 收尾）**：先完成对端资产提取至 `tools/test-peers/`，再物理删除 96% `xtask`、53 文件 `ng_measurement` 与 `verification/`。
2. **方案 2（若现网 `0.4.x` 急需线上热修发版）**：单独拉 `hotfix/0.4.x` 仅落 `W0-01`..`W0-04`（临时跳过旧 CI 哈希审计并走手工冒烟发版），而重构主线 `refactor/v1` 按上述方案 1 推进。

---

## 二、Wave 1 裁撤 96% `ng-gateway-xtask` 的高价值资产误删与断链核查

实地普查全仓测试对端、锁文件、IEC 61850 夹具和打包脚本，绘制真实资产坐标总表如下：

| 高价值资产 | 真实仓库坐标 | `redesign/03` 当前处置 | 实证风险定级 |
|---|---|---|---|
| **Modbus TCP C 对端** | `ng-gateway-southward/modbus/tests/fixtures/reference_peer.c` + [ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c](../../../ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c) + 构建代码 [src/verify/peers/modbus.rs](../../../ng-gateway-xtask/src/verify/peers/modbus.rs)（注：同目录 `budget_host.c` 属 ByteBudget C ABI 废品，可删） | Phase 1 迁 `modbus_tcp.c` 但**先删 `modbus.rs`**，Phase 2 才建 `Dockerfile` | **`[P0]` 时序倒置** |
| **IEC 104 / DNP3 / S7 C/C++ 对端** | 源码在 `ng-gateway-protocols/iec104/tests/fixtures/{reference,interrogation,cadence}_peer.c`、`ng-gateway-southward/dnp3/tests/fixtures/reference_peer.cpp`、`ng-gateway-southward/s7/tests/fixtures/snap7_peer.c`；构建代码在 [src/verify/peers/native.rs](../../../ng-gateway-xtask/src/verify/peers/native.rs) | 源码安全，但 Phase 1 **先删 `native.rs`**（含 `snap7 1.4.2.7z` 解压与静态库编译配方），Phase 2 才建 `Dockerfile` | **`[P0]` 时序倒置** |
| **IEC 61850 (`libiec61850` + `mbedtls-3.6.0`)** | C 源码在 `ng-gateway-protocols/iec61850/tests/fixtures/{mms,control,engineering,goose}_peer_driver.c`、`goose_{live,prepared,engineering}_peer.c`；URCB 事件源在 **`ng-gateway-xtask/verification/performance/commissioning-events/reports.c`**；构建代码在 [src/verify/iec61850/build.rs](../../../ng-gateway-xtask/src/verify/iec61850/build.rs#L312-L414)（含 `-DCONFIG_MMS_SUPPORT_TLS=1`） | Phase 1 **先删 `src/verify/iec61850/` 与 `verification/`**，Phase 2 才建 `Dockerfile` | **`[P0]` 时序倒置 + `reports.c` 误删** |
| **`open62541` (OPC UA C 对端)** | **唯一构建代码**：[src/verify/gateway/commissioning/events/build.rs](../../../ng-gateway-xtask/src/verify/gateway/commissioning/events/build.rs#L23-L194)；**唯一 C 服务端源码**：[verification/performance/commissioning-events/subscription.c](../../../ng-gateway-xtask/verification/performance/commissioning-events/subscription.c#L1-L35) | Table A Row 3 整目录删 `verify/gateway/`，Table B Row 2 整目录删 `verification/`；§3.3 虚构了不存在的 `server_peer.c` | **`[P0]` 高价值资产直接误删！** |
| **三菱 MC Cython `VirtualMelsecR`** | **锁文件**：[ng-gateway-xtask/verification/system/locks/melsec.json](../../../ng-gateway-xtask/verification/system/locks/melsec.json)（`commit 0b0e021b` + `cython 3.3.2`）；**构建代码**：[src/verify/peers/runtime/melsec.rs](../../../ng-gateway-xtask/src/verify/peers/runtime/melsec.rs)；Python 夹具在 `ng-gateway-southward/mc/tests/fixtures/vendor_peer.py` | Table B Row 2 Phase 1 整目录 `git rm -rf verification/`，Table A Row 9 删 `verify/peers/`，Phase 2 才编入镜像 | **`[P0]` 锁文件与构建代码被先删！** |
| **第 7 个对端：EtherNet/IP (CIP + Logix)** | 源码在 `ng-gateway-southward/ethernet-ip/tests/fixtures/{cip-scalar-reference/,logix-reference/}`（含 `loopback.cmake`、5 份 `.patch`、`Program.cs`）；构建代码在 [src/verify/ethernet_ip/{mod.rs,logix/mod.rs}](../../../ng-gateway-xtask/src/verify/ethernet_ip/mod.rs#L342)（1,093 LOC），实为 [prepare/mod.rs#L38-L45](../../../ng-gateway-xtask/src/verify/peers/prepare/mod.rs#L38-L45) 6 大原生协议之一 | **§3.3 对端表彻底遗漏**，Table A Row 9 直接划入删除 | **`[P1]` 漏迁移真实对端构建代码** |
| **IEC 61850 官方 XSD / SCL 测试夹具** | 官方 XSD 在 `ng-gateway-protocols/iec61850/assets/{scl/{2003,2007B,2007B4,2007C5},nsd/{2016,2017B5,2017B6}}/*.xsd`；测试 SCL/NSD 在 `ng-gateway-protocols/iec61850/tests/fixtures/{scl,goose-engineering}/`；`schema_probe` 样本在 [src/verify/schema_probe/mod.rs](../../../ng-gateway-xtask/src/verify/schema_probe/mod.rs)（287 LOC） | XSD/SCL 不在 `xtask` 内故安全；**但 Phase 1 要求把 `schema_probe` 迁到 Wave 3 才建的 `ng-iec61850-lint/tests/schema_smoke.rs`** | **`[P0]` 跨波次悬空目标路径** |
| **`ng-gateway-xtask/src/package/` & `deploy/` 打包链** | `xtask/src/package/` 5 文件 1,481 LOC（`mod.rs` 246、`stage.rs` 414、`native/mod.rs` 431、`nfpm/mod.rs` 155、`version/mod.rs` 235）+ `deploy/linux/scripts/packaging/*.sh` (284 LOC) + `deploy/homebrew/scripts/*.sh` (206 LOC) + `deploy/docker/gateway.Dockerfile` | `stage-rootfs.sh`、`package.sh`、`package-tarball.sh`、`gateway.Dockerfile`、`apps/web-antd/package.json` 全部硬调旧 `xtask verify-ui` / `--cohort-path-file` / `package stage` / `package nfpm` | **`[P1]` 提前删除旧子命令导致 Wave 1–2 打包与 E2E 全面瘫痪** |

### 关键补充审计发现（C-05 ~ C-07, C-11 ~ C-13）

1. **`[P0 阻塞级施工坑]` C-05 & C-06（必须先抽离迁移，后物理删除）**：
   - **修正顺序**：在 Wave 1 删除 `ng-gateway-xtask/src/verify/` 和 `verification/` **之前**，必须先在一个前置 PR 中完成：
     1. 依据 `modbus.rs`、`native.rs`、`iec61850/build.rs`、`gateway/commissioning/events/build.rs`、`runtime/melsec.rs`、`ethernet_ip/` 提取全部版本/SHA/编译参数落盘 `tools/test-peers/{Dockerfile,peers.toml,compose.interop.yml}`，并把 `modbus_tcp.c`、`subscription.c`、`reports.c` 迁入 `tools/test-peers/fixtures/`；
     2. 把 `schema_probe/mod.rs` 的 7 组 XML 样本先迁入已存在的 **`ng-gateway-protocols/iec61850/tests/schema_smoke.rs`**（或 `ng-gateway-xsd/tests/`），待 Wave 3 `W3-05` 创建 `ng-iec61850-lint` 时再随 `ng-gateway-xsd` 整包迁出。
2. **`[P0 阻塞级施工坑]` C-07（Wave 1 门禁不能写死 Wave 2–4 才满足的断言）**：
   - [redesign/03 §2.2](../redesign/03-testing-verification-and-ci-redesign.md#L417-L433) 的 `deny.toml` 在 Wave 1 落盘，却在 `[bans].deny` 里直接禁止了 `actix-web`/`actix-http`/`actix-server`/`actix-rt`（Wave 2 才退场）和 `libloading`（Wave 3 才退场），并把 `zbus` 锁给 `ng-netd`（Wave 3 才建）、`tonic` 锁给 `ng-gateway-plugin-host`/`ng-gateway-plugin-sdk`（Wave 4 才建）！
   - [redesign/03 §4.3](../redesign/03-testing-verification-and-ci-redesign.md#L1170-L1230) 的 `ci-nightly.yml` 在 Wave 1 上线，却调用了 `--bins gateway,netd,iec61850-lint` 和 `miri` 测试 `realtime::seqlock` / `ng-gateway-plugin-sdk::ringbuf`（Wave 3–4 才存在）！
   - **修正方案**：将 `deny.toml` `[bans]`、`ci-pr.yml` 和 `ci-nightly.yml` 拆为 **分波次激活表**：Wave 1 仅启用当前已满足的规则（`advisories` + `licenses` 含 `dnp3` 豁免 + `sources` + `openssl`/`native-tls` 禁令 + `nextest` 3 分片）；Wave 2 迁完 Axum 后追加 `actix-*` 禁令与 `openapi-drift` Job；Wave 3 建完 `ng-netd`/`ng-iec61850-lint` 后追加 `libloading`/`zbus` 规则与多二进制矩阵；Wave 4 建完 `ringbuf` 后启用 `miri-concurrency` 与 `proto-and-sdk` Job。
3. **`[P0 阻塞级施工坑]` C-11（`redesign/03` vs `redesign/11` `xtask openapi` 三重规格打架）**：
   - `redesign/03` §1.2(C.3)：`cargo xtask openapi --check` / `--write` → 调子进程 `cargo run -p ng-gateway-web --bin ng-openapi-export` → 产出 `docs/api/openapi.json` + `src/api/generated/schema.d.ts`；
   - `redesign/11` §3.3–3.4：`cargo xtask openapi export` / `check` → 在 `xtask` 内直接调用 `ng_gateway_web::openapi::export_deterministic_json()` → 产出 `docs/api/openapi.v1.json` + `src/api/generated/openapi.d.ts`。
   - **裁决修正**：**必须采用子进程 `--bin ng-openapi-export` 架构**（严禁让 `ng-gateway-xtask/Cargo.toml` 依赖 `ng-gateway-web`，否则 `xtask` 将拖入全套 Axum/storage 依赖，冷编译时间从 `<4s` 恶化到 >60s）；统一子命令为 `cargo xtask openapi export` / `cargo xtask openapi check`，统一产物路径为 `docs/api/openapi.v1.json` 与 `ng-gateway-ui/packages/types/src/generated/openapi.d.ts`（见 C-09）。
4. **`[P1 需调整顺序或细化]` C-13（`package/` 过渡兼容）**：
   - 保留 `ng-gateway-xtask/src/package/version/mod.rs`（235 LOC，逻辑清晰、可复用其 SemVer 与 `0.4.0~rc.1` DEB/RPM 映射），并在 Wave 1 保留精简的 `xtask package` 过渡适配以兼容现有 `deploy/` 脚本，直到 Wave 3 (`W3-01`+`W3-04`+`W3-05`) 完成静态化与伴生进程拆分后再统一切换到新的 `xtask package linux/macos` + `release.yml`。

---

## 三、Wave 2–3 渐进落地耦合环与最小可编译 PR 切分序列审计

### 3.1 `[P0 阻塞级施工坑]` C-08：`redesign/00` 的 Wave 2 顺序存在绝对编译死锁环

实地扫描全仓依赖图，共有 **10 个直接 + 1 个间接**第三方 Fork 反向依赖首方 crate，且首方 **30+ 个 crate（>600 文件）** 深度依赖 `ng-gateway-runtime`：

```mermaid
flowchart LR
    WEB["ng-gateway-web (104 文件)\n直接读写 head.output_owner"] -->|"强绑定私有字段"| ACTIX["third-party/actix-http\n+ h2 + http_02 + flate2"]
    ACTIX -->|"反向 path 依赖"| RT["ng-gateway-runtime\n(ByteBudget / Shared)"]
    ACTIX -->|"反向 path 依赖"| COMP["ng-gateway-compression"]
    COMP --> RT

    REPO["ng-gateway-storage & repository\n(126 文件) 调 with_sqlite_connection\n& NativeJoinScope"] -->|"强绑定魔改 API"| DB["third-party/sea-orm\n+ sqlx-sqlite + futures-intrusive"]
    DB -->|"反向 path 依赖"| RT

    OPC["ng-driver-opcua & opcua-server\n(30 文件) 调 DecodeScope"] --> OPCF["third-party/async-opcua-*\n(7 个 crate 反向依赖)"]
    OPCF -->|"反向 path 依赖"| RT

    CORE["ng-gateway-core (141 文件)\n+ native (45) + transport"] -->|"调 PreparedBlockingTask"| TOK["third-party/tokio"]
    CORE --> RT
    SDK["ng-gateway-sdk/src/allocation\n+ runtime/allocation"] -->|"调 Arc::into_unique + Finalizer"| TRI["third-party/triomphe"]
```

**实证证伪 `redesign/00` 第六章的切分承诺**：
- `redesign/00` 第六章声称：“*独立 PR 撤 `ByteBudget`+基础 Fork（`W2-01/02`）→ 独立 PR 迁 SeaORM 2.0（`W2-04`）→ 独立 PR 迁 Axum 0.8+前端（`W2-03/05`），每个子任务 ≤3–5 天可独立编译过单测合并*”。
- **源码铁证证明该顺序绝无可能编译通过**：
  1. `ng-gateway-web` 16 个文件（[ingress/mod.rs#L235,244](../../../ng-gateway-web/src/ingress/mod.rs#L235-L244)、[capability/mod.rs#L215](../../../ng-gateway-web/src/capability/mod.rs#L215)、[response/owned.rs#L79,140](../../../ng-gateway-web/src/response/owned.rs#L79-L140)、[response/error.rs#L314](../../../ng-gateway-web/src/response/error.rs#L314)、[api/boot/ws/common.rs#L596](../../../ng-gateway-web/src/api/boot/ws/common.rs#L596) 等）直接读写 [third-party/actix-http/src/responses/head.rs#L18](../../../third-party/actix-http/src/responses/head.rs#L18) 新增的 `pub output_owner: Option<ng_gateway_runtime::admission::output::Output>`！因此**在把 `ng-gateway-web` 迁到 Axum（`W2-03`）之前，既不能删 `third-party/actix-http` / `h2` / `ng-gateway-compression`，也不能删 `ng-gateway-runtime`！**
  2. `ng-gateway-storage` & `ng-gateway-repository`（[sqlite.rs#L427-L485](../../../ng-gateway-storage/src/sql/sqlite.rs#L427-L485)、[lib.rs#L18-L67](../../../ng-gateway-storage/src/lib.rs#L18-L67)、4 处 `with_sqlite_connection`）直接强绑定 `third-party/sqlx-sqlite` 与 `third-party/sea-orm`，因此**在迁完 `W2-04` 之前，同样不能先删 `sqlx-sqlite`/`sea-orm` 和 `ng-gateway-runtime`！**
  3. 7 个 `third-party/async-opcua-*` crate（`codegen/types/nodes/crypto/core/client/server`）全部 `Cargo.toml` 反向依赖 `ng-gateway-runtime`，因此**在 OPC UA 整族切到 `0.20.1` 之前，同样不能先删 `ng-gateway-runtime`！**
  4. **`[P1]` C-14**：`redesign/09` 表 1.2 行 #5 清理 `triomphe` 时仅列了 `ng-gateway-runtime/src/allocation/mod.rs`，**遗漏了 [ng-gateway-sdk/src/allocation/mod.rs#L194-L296](../../../ng-gateway-sdk/src/allocation/mod.rs#L194-L296) 和 [ng-gateway-runtime/src/admission/delegate.rs#L142](../../../ng-gateway-runtime/src/admission/delegate.rs#L142)** 两处独立的 `Arc::into_unique` + `Finalizer` 副本！

### 3.2 破环正解：Leaf-First 倒拆法 + 精确 9 步最小可编译 PR 序列与分支集成策略

**核心破环原则**：**绝不能先删 `ng-gateway-runtime`，而必须“保持 `ng-gateway-runtime` 在 Wave 2 期间作为临时递减兼容层，自叶向根逐子系统退掉第三方 Fork，最后一步再一键物理解散 `ng-gateway-runtime`”**！

**分支集成策略（当前 14 份设计文档均缺失，必须显式补入 `redesign/00`）**：
- 在主仓与 `ng-gateway-ui` 子模块**同步建立长期集成分支 `refactor/v1`**（主仓 `refactor/v1` 的 gitlink 始终指向 `ng-gateway-ui` 的 `refactor/v1` 最新提交）；
- Wave 1–3 所有破坏性 PR 均以短周期（2–5 天）合并至 `refactor/v1`，严禁向生产 `main` 合入半成品；每个 PR 合并前必须满足 **`cargo check --workspace --all-targets` + 受影响 `cargo nextest` 100% 全绿**；Wave 4 Exit Gate 全绿后一次性快进/发布 `v1.0.0`。

| 顺序 | PR 编号 | 精准范围与变更内容 | 本 PR 物理退场的 Fork / Crate | 为什么本 PR 100% 独立可编译 |
|---:|---|---|---|---|
| **1** | **`PR-2.1`** | `ng-gateway-northward-codec`：`jmespath` → `jaq-core 3.1.2` | 删 `third-party/jmespath` | 纯叶子 crate，零跨层依赖 |
| **2** | **`PR-2.2`** | `third-party/dnp3` + `ng-driver-dnp3` 按 **C-04 方案 A/B** 解耦 `sfio-rustls-config` | 删 `third-party/sfio-rustls-config` | 仅影响 `dnp3` 驱动，零波及主干 |
| **3** | **`PR-2.3`** | `third-party/{pulsar,rust-ethernet-ip,rust-ethernet-ip-protocol}` 剥离计费字段瘦身并同步适配驱动调用方 | 0 删（3 个协议 Fork 瘦身） | 独立南北向插件，零反向依赖 |
| **4** | **`PR-2.4`** | OPC UA 全族升 `0.20.1`：清 `opcua`/`opcua-server`/`opcua-codegen` 的 `DecodeScope`/`ByteBudget` | **删 7 个纯污染 `async-opcua-*`**（`codegen/xml/types/macros/core-namespace/nodes/crypto`），瘦身 `core/client/server` | 一次消除 7/10 第三方反向依赖，自成闭合子图 |
| **5** | **`PR-2.5`** | 替换全仓 9 处 `PreparedBlockingTask`（`runtime` 2、`native` 2、`southward-transport` 1、`core` 3、`web` 1）为标准 `spawn_blocking` + `Semaphore` | **删 `third-party/tokio`** | `tokio` 仅此 1 个私有公开符号，替换后零编译阻碍 |
| **6** | **`PR-2.6` (W2-04)** | 合并 `storage`+`repository` → `ng-gateway-storage`，切上游 `sea-orm 2.0.4` + `sqlx-sqlite` + `WAL+FULL` + `sea-orm-migration` + 21 表 + `mqtt_checkpoint.bin`（含 `menu` `id:20` 数据迁移） | **删 `third-party/{sea-orm,sqlx-sqlite,futures-intrusive}`** | 消除第 8/10 第三方反向依赖；`ng-gateway-web` 仍经 domain Port 接口调用，不受 ORM 切换阻断 |
| **7** | **`PR-2.7` (W2-03 + W2-05)** | **双仓联调 PR**：主仓 `ng-gateway-web` 切 `axum 0.8 + hyper 1.x + garde + governor + utoipa + rust-embed + RFC 9457 + 8978/8979`；子模块 `ng-gateway-ui` 同步删配额/审批/NSD、接 `openapi-fetch` 并产出 `@vben/types` `openapi.d.ts` | **删 `third-party/{actix-http,actix-server,h2,http_02,flate2}`** + **`ng-gateway-{compression,contracts,ui-artifact,ui-manifest}`** | 消除最后 2 个第三方反向依赖（`actix-http`/`h2`），全仓第三方反向依赖**正式归零**！随即在 `deny.toml` 激活 `actix-*` 禁令 |
| **8** | **`PR-2.8a` (W2-01 上)** | 清退 `ng-gateway-core`/`domain`/`common`/`native`/`sdk`/`utils` 中所有 `ByteBudget`/`UC-35`/`Shared`/`Finalizer`（含 `ng-gateway-sdk/src/allocation/mod.rs`！）+ 落地 75%/90% RSS 软熔断 + `prometheus-client 0.26` | 删 `ng-gateway-utils`（用 `async_zip` 替换 `zip_stream`） | 此时已无任何第三方 Fork 牵制，纯首方重构 |
| **9** | **`PR-2.8b` (W2-01 下)** | 物理解散残余壳体，替换最后残留 `Cancellation` 为 `tokio_util::CancellationToken` + `TaskTracker` | **删 `ng-gateway-runtime`、`ng-gateway-plugin-runtime`、`third-party/triomphe`** | 收官 PR，Wave 2 Exit Gate 100% 达成（29 → 7 Fork） |

> **Wave 3 衔接提示**：`PR-2.8b` 完成后进入 Wave 3，此时 **31-Crate 收敛 (`W3-01`)** 必须作为 Wave 3 第一个 PR（先定 crate 边界与驱动静态化），随后 `W3-02`（强类型）、`W3-03`（CRUD/双缓冲热更新）、`W3-04`（`ng-netd`）、`W3-05`（`ng-iec61850-lint` + `AF_PACKET`）、`W3-06`（AES-256-GCM + Argon2id）即可无冲突并行推进！

---

## 四、前端 `ng-gateway-ui` 真实依赖、Submodule、路由与 E2E 清单核查

### 4.1 已实地核验无误的清单（确认精确）
逐一检查了 `redesign/11` §4.2–4.4 列出的全部 26 项文件路径，**26/26 真实存在且规模吻合**：
- `views/maintenance/resource-quotas/`（实测 18 文件）、`api/core/resource-quota.ts`、`api/core/resource-alarms.ts`、`tests/unit/views/maintenance/resource-quotas/`（3 文件）；
- `router/routes/core.ts`、`router/guard.ts`、`router/access.ts` 均含 `RESOURCE_QUOTAS_PATH` / `RESOURCE_QUOTA_RECOVERY_PATH` 逻辑；
- `edit-review.vue`、`edits.ts`、`channel-update.ts` 及 5 个 IEC 61850 NSD/Contract `.vue` 文件全部存在；
- `apps/web-antd/src/api/generated/`（144 文件）、`packages/types/src/generated/`（6 文件）、`packages/effects/layouts/src/widgets/preferences/blocks/logging/generated/`（5 文件）、`apps/web-antd/tests/types/`（实测 78 文件，文档估 80+）；
- 后端菜单种子 [menu.rs#L418-L429](../../../ng-gateway-repository/src/persistence/installation/tables/menu.rs#L418-L429) 确实为 `id: 20`（`/maintenance/resource-quotas`），`id: 19` 为 `/maintenance/network`。

### 4.2 实证查出的 5 个真实阻断坑与偏差

#### `[P0 阻塞级施工坑]` C-09：`packages/*` 直接引用旧 `generated/*.d.ts`，单文件放到 `apps/web-antd` 会引爆 Monorepo 循环依赖

实地 `rg "generated/" ng-gateway-ui/packages/` 查出以下 **6 个位于 `packages/` 公共层的直接消费点**：
- [packages/types/src/metrics.ts#L1-L2](../../../ng-gateway-ui/packages/types/src/metrics.ts#L1-L2) → `./generated/ws-metrics-{request,view}`
- [packages/types/src/monitor.ts#L1](../../../ng-gateway-ui/packages/types/src/monitor.ts#L1) → `./generated/ws-monitor-view`
- [packages/types/src/network.ts#L7,15,34](../../../ng-gateway-ui/packages/types/src/network.ts#L7-L34) → `./generated/network-{view,request}`
- [packages/types/package.json#L18-L19](../../../ng-gateway-ui/packages/types/package.json#L18-L19) → 显式导出 `"./generated/ws-*": { "types": "./src/generated/ws-*.d.ts" }`
- [packages/effects/layouts/src/widgets/preferences/blocks/logging/log-download-modal.vue#L2-L5](../../../ng-gateway-ui/packages/effects/layouts/src/widgets/preferences/blocks/logging/log-download-modal.vue#L2-L5) & [logging-files.vue#L2](../../../ng-gateway-ui/packages/effects/layouts/src/widgets/preferences/blocks/logging/logging-files.vue#L2) → `./generated/system-log*`

**致命矛盾**：`redesign/11` §4.2 行 5 删除这 11 个 `packages/*/generated/*.d.ts` 后，将唯一生成产物放在 `apps/web-antd/src/api/generated/openapi.d.ts`。然而在 pnpm workspace 依赖拓扑中 `@vben/web-antd → @vben/layouts → @vben/types`，**`packages/types` 与 `packages/effects/layouts` 绝对不能反向导入 `apps/web-antd` 下的类型文件**（直接破坏 `pnpm build:antd` 与 `vsh check-circular`）。

**修正方案**：
1. 将唯一 `openapi-typescript` 输出路径改为 **`ng-gateway-ui/packages/types/src/generated/openapi.d.ts`**，在 `packages/types/package.json` 导出 `"./openapi": { "types": "./src/generated/openapi.d.ts" }`（取代 `"./generated/ws-*"`）；
2. `packages/types/src/{metrics,monitor,network}.ts` 与 `packages/effects/layouts/.../logging/*.vue` 以及 `apps/web-antd/src/api/client.ts` 统一从 `@vben/types/openapi`（或包内 `./generated/openapi`）读取 `components['schemas'][...]` 与 `paths`，保持 100% 合法单向 DAG！

#### `[P0 阻塞级施工坑]` C-10：`ci-pr.yml` 调用了根本不存在的 `@vben/web-antd` `test:unit` 脚本

- 实地核查 [ng-gateway-ui/apps/web-antd/package.json#L18-L26](../../../ng-gateway-ui/apps/web-antd/package.json#L18-L26)，仅有 `build`、`build:analyze`、`dev`、`preview`、`test:e2e`、`typecheck:e2e`、`typecheck` 七个脚本——**不存在 `test:unit`**！
- 真实的 Vitest 入口在根 [ng-gateway-ui/package.json#L37](../../../ng-gateway-ui/package.json#L37)（`"test:unit": "vitest run --dom"`）配合根 [vitest.config.ts](../../../ng-gateway-ui/vitest.config.ts)（已配置 `gatewayIcons()` 与 `happy-dom`）。
- **修正方案**：在 `apps/web-antd/package.json` 新增 `"test:unit": "vitest run --config ../../vitest.config.ts tests/unit"`（或 `ci-pr.yml` 改调 `pnpm exec vitest run apps/web-antd/tests/unit`），避免 `pnpm --filter @vben/web-antd test:unit` 报 `ERR_PNPM_NO_SCRIPT`。

#### `[P1 需调整顺序或细化]` C-15：Git Submodule 双仓协同、`openapi-typescript` 离线缓存与 `.npmrc` 镜像源坑

1. **Git Submodule 双仓协同**：[.gitmodules](../../../.gitmodules) 显示 `ng-gateway-ui` 是独立仓库 `shiyuecamus/ng-gateway-ui.git`。若 `ci-pr.yml` 启用 `openapi-drift` 门禁，任何改动 Rust Web API 的 PR 都**必须先在 `ng-gateway-ui` 提交更新后的 `openapi.d.ts` 并推至子模块分支，再在主仓 PR 更新 `ng-gateway-ui` gitlink 指针**；`redesign/03` & `11` 未对此写明开发/CI 协同规范（含 PR 阶段若未合入子模块 `main`，`actions/checkout` `submodules: recursive` 要求子模块目标 commit 已被 push 至远端）。
2. **`pnpm-workspace.yaml` Catalog 与 Docker 离线缓存**：实测 [ng-gateway-ui/pnpm-workspace.yaml](../../../ng-gateway-ui/pnpm-workspace.yaml) 当前**无 `openapi-typescript` 与 `openapi-fetch`**；新增它们时必须同步加进 `catalog:`、更新 `pnpm-lock.yaml`，并在 `deploy/docker/gateway.Dockerfile:44,54` 的 `pnpm install --frozen-lockfile --prefer-offline` 构建前刷新离线 `/pnpm/store` 缓存。同时 `apps/web-antd/package.json:19` 的 `build` 会自动执行 [verify-offline.mjs](../../../ng-gateway-ui/apps/web-antd/build/verify-offline.mjs)（校验零外链与 `pro-avatar.webp` 硬编码 SHA-256），升级依赖后须保持该离线检查通过。
3. **`.npmrc` 镜像源**：[ng-gateway-ui/.npmrc#L1](../../../ng-gateway-ui/.npmrc#L1) 硬编码 `registry=https://registry.npmmirror.com`，在 GitHub Actions 美区 Runner 上存在拉包缓慢/间歇 502 风险，建议在 `ci-pr.yml`/`ci-nightly.yml`/`release.yml` 注入 `npm_config_registry: https://registry.npmjs.org`。

#### `[P1 需调整顺序或细化]` C-16：E2E 底座 `gateway.ts`、`test:e2e` 与清单遗漏

实地核查 `ng-gateway-ui/apps/web-antd/tests/e2e/`（共 43 个 `.spec.ts` / 103 处静态 `test()` 调用）：
1. **`gateway.ts` 3 处强耦合必须随 Wave 1–2 重写**：
   - [gateway.ts#L4-L5](../../../ng-gateway-ui/apps/web-antd/tests/e2e/gateway.ts#L4-L5) 直接导入旧 `../../src/api/generated/commissioning-{change,edit}-view`；
   - [gateway.ts#L67-L80](../../../ng-gateway-ui/apps/web-antd/tests/e2e/gateway.ts#L67-L80) `seedPublishedSources()` 通过 `node:sqlite` 直接向 Wave 2 被删掉的旧表 `commissioning_draft` / `commissioning_source` / `gateway_boot` 执行 `INSERT`；
   - [gateway.ts#L126](../../../ng-gateway-ui/apps/web-antd/tests/e2e/gateway.ts#L126) 与 [apps/web-antd/package.json#L23](../../../ng-gateway-ui/apps/web-antd/package.json#L23) 强绑已废除的 `NG_TEST_NATIVE_ARTIFACT_DIR` cohort 与 `xtask build --cohort-path-file`，Wave 1 拆 cohort 时必须同步改造为直接接收 `NG_E2E_GATEWAY_BIN` 单二进制路径。
2. **E2E 清单遗漏项**：`redesign/03` §3.4 漏列了删除 **[iec61850-nsd.spec.ts](../../../ng-gateway-ui/apps/web-antd/tests/e2e/iec61850-nsd.spec.ts)**（对应 NSD 页面已随 `redesign/11` 全量下线）以及清理/整合 [tests/e2e/fixtures/](../../../ng-gateway-ui/apps/web-antd/tests/e2e/fixtures) 下的 3 个 Python 探针脚本与 `time-brokers.compose.yaml`（应与 `tools/test-peers/compose.interop.yml` 统一）。

#### `[P1 需调整顺序或细化]` C-17：菜单种子 `id: 20` 缺少存量库升级迁移

[tables/menu.rs#L418-L429](../../../ng-gateway-repository/src/persistence/installation/tables/menu.rs#L418-L429) 仅作用于全新空库初始化。随 Wave 2 接入 `sea-orm-migration`，必须补写一条幂等数据迁移脚本，将存量库中 `id = 20`（或 `path = '/maintenance/resource-quotas'`）的记录更新为 `/maintenance/system-health`、`component = '/maintenance/system-health/index'`、`title = 'page.maintenance.systemHealth.title'`、`icon = 'mdi:heart-pulse'`，防止老现场升级后导航栏点击进入 404。

---

## 五、其余跨文档口径与细节修正清单（`[P2 建议完善]`）

- **C-18（`deny.toml` crate 名与 `libpcap0.8-dev` 残留）**：`redesign/03` §2.2 的 `deny.toml` 在 `wrappers` 中同时写了 `ng-gateway-repository`（Wave 2 已合并入 `ng-gateway-storage`）与 `ng-gateway-plugin-host`（与 `redesign/01` 31-crate 名录不一致，需统一 crate 命名）；且 `ci-pr.yml`、`ci-nightly.yml`、`release.yml` 在 Wave 3 (`W3-05`) 切纯 Rust `AF_PACKET` 后应删除 `apt-get install libpcap0.8-dev`。
- **C-19（`SoA + Seqlock` 0 `unsafe` 口径统一）**：`redesign/00` 与 `redesign/07` 锁定南向状态层为 **0 `unsafe` 纯安全原子 `SoA + Per-Slot Seqlock`**，但 `redesign/03` lines 313/623/1219 仍多处将其写成 `unsafe primitives` 并要求 `#[expect(unsafe_code)]`。应修正为：Miri 专项继续对 `SoA + Seqlock` 跑并发内存序验证（无需 `unsafe_code` 豁免），仅对 Linux `memfd` 共享内存 `ringbuf` 保留最小 `#[expect(unsafe_code)]` 豁免。
- **C-20（`aws-lc-rs >= 1.20.0` 落地前版本复核）**：当前 `Cargo.lock` 锁在 `aws-lc-rs 1.18.2` + `aws-lc-sys 0.46.0`，`W0-02` 在根 `Cargo.toml` 更新版本号前需先执行 `cargo search aws-lc-rs` 核实 crates.io 实际最新安全补丁版本并与 `rustls 0.23.x`/`rcgen`/`jsonwebtoken` 做一次 `cargo update --dry-run` 校验，避免在 `Cargo.toml` 写死未发布或非兼容版本。
