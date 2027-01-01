# 红队反审报告 · 审查面 D：安全红队（加密 / 认证 / gRPC-UDS / `ng-netd` / Wire Tap / Support Bundle）+ P1/P2 边界深挖审计

> **审计角色**：ng-gateway 重构方案红队反审委员会 · 审查面 D（攻击者 + 工业现场运维双重红队视角）  
> **审查范围**：[文档 00](../redesign/00-master-redesign-plan.md)、[文档 02](../redesign/02-architecture-simplification-and-netd-design.md)、[文档 04](../redesign/04-strong-typing-and-magic-values-design.md)、[文档 05](../redesign/05-seaorm2-and-sqlite-storage-design.md)、[文档 06](../redesign/06-drivers-protocols-and-grpc-uds-plugin-design.md)、[文档 07](../redesign/07-extreme-performance-and-soa-seqlock-design.md)、[文档 08](../redesign/08-security-hardening-and-bug-remediation-design.md)、[文档 10](../redesign/10-admission-quota-retirement-and-lifecycle-design.md)、[文档 11](../redesign/11-web-axum-openapi-and-ui-redesign.md)、[文档 12](../redesign/12-support-bundle-and-wire-tap-design.md)、[文档 13](../redesign/13-roadmap-mqtt5-sparkplug-and-store-forward.md)，并交叉比对现网仓库核心安全实现  
> **审计模式**：纯只读审查（零修改仓库源码）

---

## 执行摘要与发现总览

本次红队反审从**真实攻击者利用链**与**无人值守工业现场运维故障链**双重视角，对全套重构方案的安全闭环、Linux 内核沙箱边界、诊断包脱敏与抓包解包保真度、以及 P1/P2 接口预留进行了逐行代码与跨文档交叉取证。

总体评价：重构蓝图在顶层威胁建模（脱离 `User=root`、静态化去 `dlopen`、AES-256-GCM 信封加密、Argon2id、`memfd` 加封防 `SIGBUS`、三层脱敏、PcapNG 伪头合成）上方向极为正确；但**跨文档并行起草导致多处致命契约撞车，且在 Linux 内核 cgroup v2 铁律、非 root 插件同 UID 横向提权、密文/快照/轮换闭环、Support Bundle 正则穿透、Wireshark PcapNG 解码和 P2 预留挂点落地方面存在 11 项 `[P0]` 致命阻断问题与 8 项 `[P1]` 必须修复缺陷**，若不先统一收口就按图施工，将在 Wave 2–4 必然引发编译/建表失败、生产启动 `EBUSY`/`EROFS`、凭证永久报废或敏感凭据泄漏。

### 发现严重度统计与索引矩阵

| 编号 | 等级 | 归属域 | 一句话致命根因摘要 | 涉事文档与精确位置 |
| :---: | :---: | :--- | :--- | :--- |
| **D-01** | **`[P0]`** | 凭证加密 | **4 套互不兼容的密文信封格式 + 2 套 AAD 格式 + 2 处 KEK 路径**；`certificate` SQL `CHECK` 与文档 08 密文格式直接打架，且文档 12 正则 `R07` 漏扫文档 08 密文 | `04:L1597,L1674` · `05:L348,L677,L682,L686` · `06:L699` · `08:L1465,L1479,L1533` · `12:L408,L462` |
| **D-02** | **`[P0]`** | 凭证/快照 | **AAD 绑定 `row_id` 与快照回滚/克隆撞车，且 `rotate-key --prune-old` 漏扫 `config_snapshot`/`certificate`/`app_ext`**，轮换后全部历史快照永久无法解密 | `02:L869` · `05:L348,L565,L621,L662` · `08:L1429,L1486,L1809` |
| **D-03** | **`[P0]`** | 凭证/JSON | **嵌套 JSON 透明加解密 5 处断口**：不支持数组路径（`opcua-server.users[].password` 明文裸奔）、`PUT` 缺省键误清原密文、外部插件漏标 `sensitive` 无兜底、缺少运行时解密下发规范、`v1:` 前缀误判真实 Token | `06:L948,L2259` · `08:L1434,L1817,L1854-L1910` |
| **D-04** | **`[P0]`** | 凭证/运维 | **容器/K8s 下 `master.key` 零防呆（缺 `kek_fingerprint`）+ 首次启动覆盖竞态 + `ng-gateway.service` `ReadWritePaths` 漏掉 `secrets/` 导致 `EROFS`** | `02:L824` · `05:L376-L386` · `08:L1465-L1475` |
| **D-05** | **`[P0]`** | 内核/沙箱 | **非 root `Delegate=yes` 违背 Linux cgroup v2 "No Internal Processes Rule"（必然 `-EBUSY` / `ENOENT`）+ `ProtectControlGroups=true` 与 `Delegate=yes` 直接冲突（`EROFS`）+ systemd 版本陷阱** | `02:L828` · `06:L2322-L2347` · `08:L799` · `10:L503-L504` |
| **D-06** | **`[P0]`** | 沙箱/提权 | **外部 gRPC-UDS 插件与主进程共享 `UID=ng-gateway`（非 root 无法 `setuid` 成 `ng-plugin`），任意失陷插件可直连 `/run/ng-netd/api.sock` 接管宿主机网络，并直读 `0600` `master.key` 与 `ng-gateway.db`！** | `02:L700-L712,L790` · `06:L2320` · `08:L789,L805` |
| **D-07** | **`[P0]`** | 脱敏红队 | **Support Bundle 三道防线 5 处真实穿透**：URL `?token=` / 路径 Token 逃逸、驼峰键（`saslPassword`/`authToken`/`provisionDeviceSecret`）被 `\b` 彻底漏扫、JSON 引号导致 `R02/R03/R04` 失效、`ng-netd` 错误回显 Wi-Fi/AP 密码、`PathGuard` 漏禁 `signing.key`/`bootstrap-admin.json`/`data/state/` | `02:L513,L596` · `12:L275-L279,L430-L476` |
| **D-08** | **`[P0]`** | Wire Tap | **PcapNG 导出 4 颗 Wireshark `Malformed Packet` 炸弹**：Kafka/Pulsar 逻辑 JSON 硬塞伪 TCP `9092` 必 100% 损坏、`TlsPlain` 在 `normalize_ports=false` 时撞 `8883`/`3782` TLS Dissector、`snaplen` 截断/丢帧击穿 TCP 重组、缺 `orig_port` 与 TCP/UDP 校验和、OPC UA 加密/无 UACP 壳断层 | `12:L716,L984,L1044,L1125-L1280` |
| **D-09** | **`[P0]`** | 插件/契约 | **`.ngpkg` 规范与 Wire Tap `.proto` 在文档 06 与文档 08/12 之间完全打架**：ZIP vs `tar.zst`、内嵌 vs 独立 `ui-schema.json`、`/probe` 权限分歧、`WireTapService` vs `PluginControl` gRPC 路径不互通 | `06:L2231-L2303,L2416` · `08:L120-L185` · `12:L729` |
| **D-10** | **`[P0]`** | 认证/限流 | **跨文档退回单键限流 + 权限越权冲突**：文档 11 限流退回单 `username`（复发 `HIGH-06` 全站锁号）且放开 `wire_tap:read` 绕过文档 12 的 `SYSTEM_ADMIN` 红线；WS 路由与票据未绑定 `wiretap_session_id` | `08:L1185` · `11:L195,L433,L795-L806` · `12:L1327-L1355` |
| **D-11** | **`[P0]`** | P2 预留 | **文档 13 声称本轮强制预留的 16 项挂点中，7 项核心 SPI/核心代码挂点在文档 06/07/12 中完全断链（0 命中）**；且文档 11 偷跑了 3 项已锁定本轮不做的模块（`audit_log` / `config_gitops` / `backup`） | `00:L231-L238` · `05:L2172` · `06:L174,L709,L1031` · `07:L1410` · `11:L154,L330` · `12:L471` · `13:L1105-L1129` |
| **D-12** | **`[P1]`** | 认证/内存 | **512MB 边缘机 Argon2id 并发峰值（48 MiB）叠加插件触发 75% 软熔断，且 16 并发错密登录 5s 排队可直接打满 `ConcurrencyLimitLayer(16)` 造成全站控制面 DoS** | `08:L1922-L1925,L2020` · `10:L651-L664` |
| **D-13** | **`[P1]`** | 认证/缓存 | **`auth_session` 热缓存存在经典 Cache-Aside 吊销回填复活竞态（Stale Refill Race）**；JWT 密钥与 `master.key` 治理割裂；文档 08 SQL 仍写旧列名 `password` 而非文档 05 的 `password_hash` | `05:L216` · `08:L1315-L1321,L1981` · 现网 `auth/bootstrap.rs:L65` |
| **D-14** | **`[P1]`** | 认证/WS | **Axum 0.8 + Hyper 1.x `serve_listener` 未注入 `ListenerScheme`，导致 WS `Origin` 同源校验失效** | `11:L480-L535` · 现网 `streams/mod.rs:L179-L234` |
| **D-15** | **`[P1]`** | 沙箱/部署 | **3 份文档的 `ng-gateway.service` 与 `ng-netd` 配置全面漂移**：`ReadWritePaths` 过宽或过窄、漏 `RuntimeDirectory`、`MemoryMax` 差 2 倍、`KillMode` 冲突、UDS 路径 `api.sock` vs `netd.sock` 冲突 | `02:L494,L700-L835` · `08:L784-L805` · `10:L460-L515` · `12:L279` |
| **D-16** | **`[P1]`** | 协议/安全 | **`jaq-core 3.1.2` `CompiledMappedJsonPlan` 缺失 `max_eval_steps` 步数限制**，恶意/手误 `until(false; . + 1)` 表达式永久死循环卡死北向 Worker（CPU DoS） | `06:L1031,L1110` · `13:L1118` |
| **D-17** | **`[P1]`** | Wire Tap | **串口 `serial_mode=raw` 与 `serial_mode=wrapped` 共用 `DLT_USER0 (147)` 导致装完 Lua 插件后裸帧无法解码**；`ModbusRtuOverTcp` 遗漏端口映射 | `12:L1132-L1142,L1217-L1280` |
| **D-18** | **`[P1]`** | 运维/兼容 | **`config_snapshot` 表结构在文档 02 与文档 05 之间完全不兼容**；`app.queue_policy` vs `delivery_policy` 字段名漂移 | `02:L869` · `05:L542,L621` · `08:L1354` |
| **D-19** | **`[P2]`** | 认证/加密 | **Access Token 缺失最大 TTL / 滑动续期边界声明**；Support Bundle 需显式禁止采集 `/proc/self/environ` 与 `/proc/self/cmdline` | `08:L1315` · `11:L790` · `12:L274` |

---

## 一、AES-256-GCM 凭证信封加密的跨模块撞车与边界缺陷审计

### [P0 致命撞车] D-01：4 套互不兼容的密文信封格式、2 套 AAD 规范、2 处 KEK 路径全面打架

#### 1. 精确证据链
全套设计文档在核心安全原语 `EncryptedSecret` 上竟然演化出 **4 种互相不认的实现**：

| 维度 | [文档 08](../redesign/08-security-hardening-and-bug-remediation-design.md) | [文档 05](../redesign/05-seaorm2-and-sqlite-storage-design.md) | [文档 04](../redesign/04-strong-typing-and-magic-values-design.md) & [文档 12](../redesign/12-support-bundle-and-wire-tap-design.md) | 撞车后果 |
| :--- | :--- | :--- | :--- | :--- |
| **密文线缆格式** | `L1479, L1522, L1720`：`v1:<key_id>:<b64url(nonce\|\|ct\|\|tag)>`（纯 String，3 段） | `L348, L682, L707`：`$enc:v1:aes256gcm:<key_id>:<nonce_b64>:<ct_tag_b64>`（纯 String，5 段） | `04:L1674` & `12:L408`：`{"$enc": "v1:aes256gcm:<key_id>:<nonce>:<ct>"}`（JSON 对象！） | 1. 文档 05 `certificate` 表 DDL (`L348`) 写死 `CHECK (private_key_enc LIKE '$enc:v1:%')`，按文档 08 写入**直接触发 SQLite CHECK 约束失败**；<br>2. 文档 04/12 把 JSON String 字段改成 Object，破坏文档 08 `L1868` 的 `Value::String` 匹配；<br>3. 文档 12 防线 ③ 正则 `R07` (`L462`) 只匹配 `v1:aes256gcm:...`，**完全漏扫文档 08 格式的密文**！ |
| **AAD 构造格式** | `L1533`：`"{table}:{row_id}:{field_path}"`（字段路径用点号 `connection.access_token`） | `L686, L738`：`"ng-gateway:v1\|{table}\|{row_id}\|{field_path}"` | `06:L699` 宏 `secret_json_pointers()` 输出 RFC 6901 `"/connection/password"` | 加密方与解密方 AAD 字节流永远不一致，100% `DecryptFailed` |
| **KEK 路径与环境变量** | `L1465`：`/var/lib/ng-gateway/secrets/master.key`；`NG__SECURITY__MASTER_KEY_FILE` | `L677-L678`：`<installation_root>/pki/secrets.key`；`NG_MASTER_KEY_FILE` | `12:L471` 同时列了两个路径 | 存储层与安全层各自读写不同路径的密钥文件 |
| **脱敏导出占位符** | `L1519`：API 用 `"********"` | `L706`：API 用 `"********"` | `04:L1594`：`SECRET_EXPORT_REDACTED = "__REDACTED__"`；`12:L372`：`REDACTED_PLACEHOLDER = "[REDACTED]"` | 导出/脱敏测试断言分裂 |

#### 2. 修复方案（锁定唯一 SSOT）
在 `ng-gateway-types::secret` 与 `ng-gateway-storage::crypto` 建立全仓唯一契约，同步修正 `04`/`05`/`06`/`08`/`12`：
1. **统一密文字符串格式（纯字符串、不改变 JSON 字段类型、抗前缀碰撞）**：
   ```text
   $enc:v1:aes256gcm:<key_id>:<base64url_nopad(nonce_12B || ciphertext || tag_16B)>
   ```
   - 保留 `$enc:v1:aes256gcm:` 明确魔术前缀（与文档 05 `CHECK (private_key_enc LIKE '$enc:v1:%')` 和文档 12 正则 `R07` 天然对齐，且绝不与用户真实 Token `v1:prod:...` 误碰撞）；
   - 在 JSON 中保持为 `Value::String`（不包成 `{"$enc": ...}` 对象），确保 JSON Schema 与 `serde` 字段类型始终为 `String`，同时避免前端/后端类型错乱；
   - 合并 `nonce || ciphertext || tag` 为单段 Base64URL（比拆两段少一次解码分配，且格式更紧凑）。
2. **统一 AAD 规范（域分离 + 不可变路径规范）**：
   - 统一采用 RFC 6901 JSON Pointer（标量列用 `"/<column_name>"` 如 `"/private_key_enc"`，JSON 列内字段用 `"/connection/password"` 或数组规范路径），与文档 06 `#[derive(DriverMetadata)]` 生成的 `secret_json_pointers()` 完全一致；
   - AAD 统一构造为 `format!("ng-gateway:enc:v1|{table}|{binding_id}|{json_pointer}")`（`binding_id` 见 D-02）。
3. **统一 KEK 路径与环境变量**：
   - 默认路径唯一锁定 `/var/lib/ng-gateway/secrets/master.key`（容器/systemd 优先读取 `$CREDENTIALS_DIRECTORY/master.key`，其次 `NG__SECURITY__MASTER_KEY_FILE`），彻底删除 `<root>/pki/secrets.key`。

---

### [P0 致命撞车] D-02：AAD 绑定 `row_id` 与 `config_snapshot` 回滚/重建撞车，且 `rotate-key --prune-old` 漏重加密直接炸毁快照与证书

#### 1. 精确证据链
1. **快照存密文 + AAD 绑定自增 `row_id` 的冲突**：
   - [文档 05#L662](../redesign/05-seaorm2-and-sqlite-storage-design.md#L662) 明确：`config_snapshot` 中“敏感字段保持数据库中的 `$enc:v1:...` 密文形态，绝不落明文”。
   - [文档 08#L1533](../redesign/08-security-hardening-and-bug-remediation-design.md#L1533) 与 [文档 05#L686](../redesign/05-seaorm2-and-sqlite-storage-design.md#L686) 将 AAD 强绑定到 `row_id`（`INTEGER PRIMARY KEY AUTOINCREMENT`）。
   - **触发崩溃的 3 个真实场景**：
     - **场景 A（删除通道/App 后从快照恢复，或克隆通道）**：新建记录获得新 `row_id`（如原 `id=7` 变为 `id=8`），快照中密文 AAD 绑定 `7`，恢复写入 `id=8` 后，每次运行时解密必因 AAD 不匹配返回 `DecryptFailed`！
     - **场景 B（`Commissioning` 批量提交 `BatchReplace` 或快照回滚重建子实体 `device`）**：回滚整个通道拓扑树时，若采取“删除旧 `device` 再重插快照内 `device`”，`device.id` 自增改变——一旦任意驱动在 `device.driver_config` 存放敏感凭证（如分设备写密码/设备级访问密钥），全部设备凭证立刻解密报废！
     - **场景 C（`rotate-key --prune-old` 永久毁掉历史快照与遗漏表！）**：
       - 核查 [文档 08#L1809](../redesign/08-security-hardening-and-bug-remediation-design.md#L1809)：`ng-gateway-bin rotate-key` 的 Phase 2 只扫描重加密 `app.config`、`channel.driver_config`、`credentials`——
         1. **根本没有重加密 `config_snapshot.payload_blob`！** 一旦管理员执行 `rotate-key --prune-old` 销毁旧密钥 `k0`，最近 20 个历史快照内全部是用 `k0` 加密的密文；未来只要执行一键回滚，网关写回 `k0` 密文，启动热重载立刻报 `UnknownKeyId("k0")` 导致通道/App 彻底瘫痪！
         2. **遗漏两张真实存储敏感凭证的新表**：文档 05 的 21 表中**已无 `credentials` 表**，真正存密文的是 **`certificate.private_key_enc`** ([文档 05#L348](../redesign/05-seaorm2-and-sqlite-storage-design.md#L348)) 与 **`app_ext.value_json WHERE is_secret = 1`** ([文档 05#L565](../redesign/05-seaorm2-and-sqlite-storage-design.md#L565)，含 ThingsBoard `provision_credentials`)！按文档 08 写的 `rotate-key --prune-old` 一跑，**全部 TLS 私钥和自动注册凭证瞬间永久报废！**

#### 2. 修复方案
1. **快照明确存密文 + AAD 与回滚/克隆解耦机制**：
   - `config_snapshot` 继续严禁落明文，仅保存密文；
   - **同实体原地回滚**：要求 `channel` / `app` 回滚必须 `UPDATE` 原 `id`（`scope_id == row_id`），且对 `device` 优先按原 `device.id` `UPSERT` 保持 ID 稳定；
   - **跨实体克隆 / 删后重建 / ID 变化回滚**：回滚器在事务内读取快照前，记录快照原始 `(orig_table, orig_row_id)`，若目标 `new_row_id != orig_row_id`，则在 `WriteTx` 内对每个密文字段执行 `cipher.rebind_aad(old_ctx, new_ctx)`（先用旧 AAD 解密验证合法性 → 用新 AAD + 新随机 Nonce 重新加密，明文全程包裹在 `Zeroizing` 中毫秒擦除）。
2. **`rotate-key` 强制全表清册 + `--prune-old` 零残留引用校验**：
   - 将受管密文表注册为编译期穷举清单 `ALL_ENCRYPTED_TARGETS`：
     1. `channel.driver_config`（按驱动 Schema 递归）
     2. `device.driver_config`（按驱动 Schema 递归）
     3. `app.config_json`（按插件 Schema 递归）
     4. `app_ext.value_json`（`WHERE is_secret = 1`）
     5. `certificate.private_key_enc`（`WHERE private_key_enc IS NOT NULL`）
     6. **`config_snapshot.payload_blob`**（逐条解压 → 重加密内部所有密文 → 重算 `payload_sha256` → 重新 zstd 压缩写回；同时保持 `config_snapshot` 可完整回滚！）
   - 在 Phase 3 执行 `--prune-old` 之前，强制执行全库残余扫描，确认上述 6 张表中**引用旧 `key_id` 的密文计数严格等于 0**，才允许从 `master.key` 擦除旧密钥！

---

### [P0 致命漏洞] D-03：`driver_config` / `app.config` 嵌套 JSON 透明加解密存在 5 处未闭环漏洞

#### 1. 精确证据链
核查 [文档 08#L1854-L1910](../redesign/08-security-hardening-and-bug-remediation-design.md#L1854-L1910) 与 [文档 06#L699, L948](../redesign/06-drivers-protocols-and-grpc-uds-plugin-design.md#L699)：
1. **数组内嵌套凭证直接漏加密（明文落库 + API 明文回显！）**：
   - 文档 06 `L948` 为 `opcua-server` 设计了 `users: Vec<OpcUaUserCredential>`（每个元素含 `password`）；未来外部插件也会出现 `endpoints[].token` / `brokers[].saslPassword` 等数组结构。
   - 但文档 08 `L1904` 的 `get_json_path` / `get_json_path_mut` 写的是：
     ```rust
     dot_path.split('.').try_fold(root, |cur, seg| cur.as_object()?.get(seg))
     ```
     遇到 `Value::Array` 直接返回 `None` 跳过！导致 `users[0].password` **完全绕过加密、明文存进 SQLite，且 `GET /api/v1/apps/{id}` 原样明文吐回浏览器！**
2. **外部 gRPC-UDS 插件漏标 `sensitive: true` 无兜底防线**：
   - 文档 08 `L1434` 完全依赖第三方插件作者在 `ui-schema.json` 中自觉标注 `sensitive: true`。工业现场第三方闭源/外包插件（Go/Python/C++）极易漏标，一旦漏标即明文裸奔。
3. **`PUT` 更新请求省略敏感字段时静默清空原密文**：
   - 文档 08 `L1861`：`let Some(slot) = incoming_slot else { continue; };`。若前端 `PUT` 提交的 JSON 对象省略了未改动的密码键（而不是回传 `"********"`），函数直接 `continue`，随后把不含该键的 `incoming_doc` 整列覆写回 SQLite，**导致原有加密凭证被静默删除，通道重连立即认证失败**！
4. **缺少“运行时读取解密”与外部插件下发安全路径设计**：
   - 文档 08 仅写了“写入加密”与“GET 脱敏”，未给出 `unseal_sensitive_fields_for_runtime` 递归解密实现（尤其是数组路径还原、AAD 中数组元素的下标/键定位问题：如果 `users` 数组删掉第 0 个元素导致原 `users[1]` 变成 `users[0]`，**把数组下标塞进 AAD 会让 `users[1]` 原本合法的密码瞬间全部解密失败！！**）。
   - 同时未明确：经 gRPC-UDS `ConfigureChannel`/`ConfigureApp` 传给外部插件子进程的 JSON 必为解密后明文，插件侧必须禁止打印 `plugin_config_json` 原文至 `stderr`，且宿主在读取插件 `stderr` 日志时须过 `StreamingLineRedactor`。
5. **存量明文迁移 `looks_encrypted` 误判真实 Token**：
   - 文档 08 `L1817` 用 `v1:<alnum>:<nonempty>` 判定已加密。若客户存量 API Token 恰好是 `v1:live:9f8a7b...`，升级钩子会误判为已加密而跳过，运行时解码直接崩溃（改用 D-01 的 `$enc:v1:aes256gcm:` 前缀后彻底根除）。

#### 2. 修复方案
1. **升级 `JsonSecretWalker` 支持通配数组路径 + 安全 AAD 路径规范化**：
   - 路径语法支持 RFC 6901 + 数组通配符 `*`（如 `/users/*/password`、`/connection/sasl/password`）；
   - **数组元素 AAD 铁律**：严禁把易变的数组下标 `0`/`1` 拼进 AAD！对数组内敏感字段，AAD 绑定**抽象 Schema 路径**（如 `ng-gateway:enc:v1|app|42|/users/*/password`），既防止跨行（App #1 → App #2）与跨字段替换，又避免增删数组第 0 项导致其余元素密文全军覆没！
2. **四条路径完整闭环（Write / Read-Runtime / Read-API / Update-Merge）**：
   - **写路径（Create/Update）**：① 先按 Schema `sensitive: true` 路径集合提取；② 对外部 gRPC-UDS 插件叠加**键名启发式安全网**（匹配 `password`/`passwd`/`secret`/`token`/`privateKey`/`passphrase`/`apiKey` 且未在 Schema 中显式声明 `sensitive: false` 时，强制按敏感字段加密并在 `/probe` 阶段提示 `WARN`）；③ Update 时，若敏感字段为 `"********"` **或被省略且非显式 `null`**（`PATCH` 语义）则从 `existing_doc` 拷贝原密文保留（`PUT` 显式清空必须传 `null` 或 `""`）；④ Create 时传入 `"********"` 返回明确 RFC 9457 `422 VALIDATION_ERROR`。
   - **运行时读路径（Read-Runtime）**：`unseal_json_for_runtime(cipher, table, row_id, schema_paths, stored_doc) -> Zeroizing<Vec<u8>>`，递归遍历（含 `*` 数组）将所有 `$enc:v1:aes256gcm:...` 原地解密，外层返回 `Zeroizing` 缓冲区，反序列化为驱动强类型配置后立刻擦除中间 JSON 字节。
   - **API 读路径（Read-API）**：递归匹配 Schema 路径 **+** 全树扫描任何以 `$enc:v1:aes256gcm:` 开头的值（**双保险！即使插件升级后旧配置残留废弃敏感键，只要值以密文前缀开头就绝不会被吐回浏览器！**），统一替换为 `"********"`。

---

### [P0 致命运维灾难] D-04：容器/K8s 下 `master.key` 持久化漂移无防呆 + 首次生成竞态 + `ReadWritePaths` 导致 `EROFS`

#### 1. 精确证据链
1. **全套 14 份文档零防呆校验（`kek_fingerprint` 检索 0 命中）**：
   - [文档 05#L376-L386](../redesign/05-seaorm2-and-sqlite-storage-design.md#L376-L386) 的 `installed_run` 表只持久化了 `signing_key_digest`（JWT 密钥摘要），没有绑定任何 KEK 指纹。
   - [文档 08#L1471](../redesign/08-security-hardening-and-bug-remediation-design.md#L1471) 规定：“首次启动文件不存在时，自动生成 32 字节随机密钥并原子落盘”。
   - **K8s / Docker 真实灾难复现**：运维只给 `/var/lib/ng-gateway/data` 挂了 PVC（含 `ng-gateway.db`），忘了单独挂 `/var/lib/ng-gateway/secrets`（因为文档 08 把 `master.key` 放在 `data/` 之外！）。容器重建后 `master.key` 消失 → 网关默默生成新 `master.key` → 启动进入 `Ready` → 所有通道/北向 App 集体爆神秘 `AES-256-GCM decryption failed`，若运维尝试重启或保存配置，旧密文彻底不可恢复！
2. **首次启动 `rename` 覆盖竞态**：
   - 文档 08 `L1471` 在未说明持锁顺序的情况下直接 `tmp -> rename("master.key")`。POSIX `rename()` 会静默覆盖已存在的目标文件！若两个初始化进程并发（如安装服务与主服务误重叠），后写者将静默覆盖前者刚写入并已用于加密的 `master.key`。
3. **systemd 沙箱 `EROFS` 自杀**：
   - [文档 02#L824](../redesign/02-architecture-simplification-and-netd-design.md#L824) 的 `ng-gateway.service` 设置了 `ProtectSystem=strict`，而 `ReadWritePaths=/var/lib/ng-gateway/data /var/lib/ng-gateway/logs /var/lib/ng-gateway/certs` **漏掉了 `/var/lib/ng-gateway/secrets`**！首次启动自动生成 `master.key` 将直接报 `Read-only file system (EROFS)` 启动失败！

#### 2. 修复方案
1. **在 `installed_run` 表新增 `kek_fingerprint` 强绑定（Fail-Fast 运维防呆）**：
   - 在 [文档 05#L376](../redesign/05-seaorm2-and-sqlite-storage-design.md#L376) 的 `installed_run` 表增加列：`kek_key_id TEXT NOT NULL` 与 `kek_fingerprint TEXT NOT NULL CHECK (length(kek_fingerprint) = 64)`，值为 `HMAC-SHA256(key = active_kek, msg = b"ng-gateway:kek-fingerprint:v1")` 的 64 位小写 hex（绝不直接对密钥裸做 SHA-256）。
   - **启动防呆状态机**：
     - 严格在获取 `InstallationLock` 排他锁**之后**加载 KEK；
     - 若 `installed_run` 已存在历史记录（非全新空库），但 `master.key` 不存在 → **绝对禁止自动生成新密钥！** 立即退出（如 `exit 78 / EX_CONFIG`）并打印清晰排障指引：`FATAL: database is bound to KEK (key_id=..., fingerprint=...) but /var/lib/ng-gateway/secrets/master.key is missing. Restore the original master.key or mount the persistent volume containing secrets/.`
     - 若 `master.key` 存在，但密钥环中没有任何密钥能匹配 `installed_run.kek_fingerprint` → 同上硬拒启动（防止挂载了另一台网关的 `master.key` 静默写坏数据）；
     - 仅当全新初始化（`installed_run` 为空且全库 0 条密文）且 `master.key` 不存在时，才以 `O_CREAT | O_EXCL`（绝不覆盖）+ `sync_all` + 父目录 `fsync` 原子创建。
2. **容器部署零错配**：在 Docker/Helm 清单中明确将 `/var/lib/ng-gateway` 整卷（或显式挂载 K8s `Secret` 到 `NG__SECURITY__MASTER_KEY_FILE`）作为持久化单元，并在 `ng-gateway.service` 补齐 `ReadWritePaths=/var/lib/ng-gateway/secrets`（详见 D-15）。

---

## 二、Argon2id + 认证 + JWT + WebSocket 鉴权红队审计

### [P1 必须补充修复] D-12：512MB 低配工控机 Argon2id 内存峰值触发软熔断 + 16 并发登录排队打满全站连接池 DoS

#### 1. 精确证据链与量化推演
1. **代码与表格不一致 + 逼近 75% 软熔断红线**：
   - [文档 08#L1922](../redesign/08-security-hardening-and-bug-remediation-design.md#L1922) 表格写 `constrained` 档位 Argon2id 信号量“推荐 `2`、硬顶 `4`（`24–48 MiB`）”，但 [文档 08#L2020](../redesign/08-security-hardening-and-bug-remediation-design.md#L2020) 的代码写的是 `let permits = max_concurrency.clamp(1, 4);`，没有按 `HardwareProfile::Constrained` 夹紧到 `2`！
   - 对照 [文档 10#L651-L664](../redesign/10-admission-quota-retirement-and-lifecycle-design.md#L651-L664) 的 `constrained`（512MB RAM）物理预算：
     - `systemd MemoryHigh = 320 MiB`、`limits.memory_soft_limit_mb = 320 MiB` → **75% Warning 软熔断线 = `240 MiB`**，90% Critical 线 = `288 MiB`；
     - 实测堆叠峰值：主网关热运行 RSS（~80 MiB）+ 1 个外部插件子 cgroup（配额 96 MiB，**按 cgroup v2 记账规则，子 cgroup 内存全部累计计入父级 `ng-gateway.service/memory.current`！**）+ 2 个 Wire Tap 环形池（8 MiB）+ Support Bundle（4 MiB）+ 4 并发 Argon2id（48 MiB）= **`236 MiB`**（距 240 MiB 软熔断仅剩 4 MiB 余量！若有 2 个外部插件或突发请求立即触发 Warning/Critical 熔断与 `MemoryHigh` 内核强制节流抖动！）。
2. **极低成本登录排队 DoS（单 IP 16 并发即可瘫痪全站 HTTP！）**：
   - [文档 10#L658](../redesign/10-admission-quota-retirement-and-lifecycle-design.md#L658)：`constrained` 档位全站 `ConcurrencyLimitLayer = 16`；
   - [文档 08#L1180](../redesign/08-security-hardening-and-bug-remediation-design.md#L1180)：登录 IP 限流 `burst = 20`；
   - [文档 08#L1925](../redesign/08-security-hardening-and-bug-remediation-design.md#L1925)：每个登录请求等待 `crypto_semaphore` 的超时长达 **`5 秒`**！
   - **攻击路径**：攻击者从单 IP 瞬时并发发送 **16 个随机用户名的错密登录请求**（低于 `burst=20`，且因不同用户名完全绕过 `(ip, user)` 桶！）→ 16 个请求全部通过限流，进入 `verify(dummy_hash)` → 2 个在跑 Argon2id（~250ms/次），其余 14 个挂起在 `crypto_semaphore` 排队长达 2–5 秒 → **全站 `ConcurrencyLimitLayer(16)` 被 100% 占满**，合法管理员的设备控制、拓扑操作全部返回 `503`！

#### 2. 修复方案
1. **`HardwareProfile::Constrained` 硬夹紧**：代码层强制 `let max_permits = match profile { Constrained => 2, Standard | High => 4 };`（`constrained` 峰值锁定 `2 × 12 MiB = 24 MiB`；对 512MB RAM 单核极低配也可允许配置 `m = 9 MiB, t = 4, p = 1`——符合 OWASP 2025 最低合规基线）。
2. **登录路由独立隔离并发槽位（Bulkhead 舱壁隔离）**：
   - 严禁登录路由与受保护管理 API 共享唯一 `ConcurrencyLimitLayer`！为 `/api/v1/auth/login` 单独挂载轻量 `ConcurrencyLimitLayer::new(match profile { Constrained => 4, _ => 8 })`，且将 `crypto_semaphore` 的 `acquire_timeout` 缩短为 **`1.5s`**（超时立即返回 `429 Too Many Requests` + `Retry-After: 2`）；
   - 将 `constrained` 档位单 IP 登录 `burst` 压低至 `8`（`1 req / 3s`），彻底阻断单 IP 瞬发 16 并发排队攻击。

---

### [P0 致命撞车] D-10：文档 11 限流退回单 `username` 复发 `HIGH-06`，且 WS 权限/路由/票据绑定全面分裂

#### 1. 精确证据链
1. **`HIGH-06` 账号锁死漏洞在文档 11 死灰复燃**：
   - [文档 08#L1185-L1200](../redesign/08-security-hardening-and-bug-remediation-design.md#L1185-L1200) 明确以 **`(IpAddr, String)` 复合键** 根治 `HIGH-06`（防止攻击者 IP-A 锁死运维 IP-B 上的 `admin` 账号）；
   - 但 [文档 11#L195](../redesign/11-web-axum-openapi-and-ui-redesign.md#L195) 的 `AuthState` 与 [L433](../redesign/11-web-axum-openapi-and-ui-redesign.md#L433) 却写成了 `account_limiter: Arc<RateLimiter<String, DashMapStateStore<String>, DefaultClock>>`（纯 `username` 单键！），且在 `L433` 写启用 `tower_governor` 内置 `SmartIpKeyExtractor`（若不配合精确可信代理 CIDR 剥离，极易被伪造 `X-Forwarded-For` 绕过！）。
2. **Wire Tap 权限收口被文档 11 穿透**：
   - [文档 12#L5, L1330, L1344](../redesign/12-support-bundle-and-wire-tap-design.md#L1330) 强制规定全部 Wire Tap 端点（含 WS）**仅允许 `SYSTEM_ADMIN`**；
   - [文档 11#L806](../redesign/11-web-axum-openapi-and-ui-redesign.md#L806) 却改为“要求 **`wire_tap:read` 或系统管理员权限**”，直接破坏最小权限红线！
3. **WS 路由路径分裂 + 一次性 Ticket 缺少目标资源绑定（跨会话越权风险）**：
   - 路由分裂：文档 11 是 `POST /api/v1/auth/ws-ticket` + `GET /api/v1/ws/wire-tap` (`L795, L806`)；文档 12 是 `POST /api/ws/ticket` + `GET /api/ws/wire-tap/{session_id}` (`L1327-L1329`)；
   - 核查现网 [`ng-gateway-web/src/streams/mod.rs#L80-L85`](../../../ng-gateway-web/src/streams/mod.rs#L80-L85)，现网 `Ticket` 结构仅有 `(endpoint, origin, expires, session)`，**未绑定 `wiretap_session_id: Option<Uuid>` 或 `client_ip`**。若 Wire Tap 沿用旧 Ticket 结构而不将 `session_id` 写入票据并在 `consume()` 中强断言 `ticket.wiretap_session_id == Some(path_session_id)`，一旦未来开放细粒度权限或前端并发多开会话，票据可被跨会话乱用。

#### 2. 修复方案
1. 统一文档 11 `AuthState` 对齐文档 08：`LoginAccountIpLimiter`（`(IpAddr, String)` 复合键）+ 自定义 `TrustedProxyIpExtractor`（严禁使用无 CIDR 白名单的 `SmartIpKeyExtractor`）；
2. 统一 WS 路由前缀为 `/api/v1`：`POST /api/v1/auth/ws-ticket` 与 `GET /api/v1/ws/wire-tap/{session_id}`；
3. `Endpoint::WireTap` 权限硬锁定为仅 `Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE])`（删除 `wire_tap:read`）；
4. 扩展 `Ticket` 结构增加 `bound_resource_id: Option<Uuid>`（Wire Tap 必填 `wiretap_session_id`），在 `consume()` 原子弹出后强校验 `endpoint`、`origin`、`bound_resource_id`、`!session.is_cancelled()`、`now < expires` 五项全部通过方允许升级。

---

### [P1 必须补充修复] D-13：`auth_session` 热缓存吊销回填复活竞态 + JWT 密钥治理割裂 + SQL 列名漂移

#### 1. 精确证据链
1. **Cache-Aside 吊销穿透/回填复活竞态（经典安全 Bug）**：
   - [文档 08#L1315-L1321](../redesign/08-security-hardening-and-bug-remediation-design.md#L1315-L1321) 设计的 `DashMap<Uuid, CachedSession>` 热缓存读未命中回源 SQLite 并回填，吊销时“写库 → 驱逐缓存”。
   - **竞争时序**：
     1. T1：`authenticate(jwt)` 查 `session_cache` Miss → 查 SQLite 读到有效 `session`；
     2. T2：并发 `logout` / `change_password` 写库吊销 → 从 `session_cache` 驱逐（键尚不存在，驱逐为空操作！）；
     3. T3：T1 恢复执行，将刚才读到的**已吊销会话**插入 `session_cache`！
     4. 结果：该已吊销 JWT 在整个 `exp` 周期内持续命中缓存返回 `200 OK`，**登出与改密强制踢下线完全失效！**
2. **JWT 签名密钥与 `master.key` 治理割裂**：
   - 现网 [`ng-gateway-core/src/auth/bootstrap.rs#L65-L71`](../../../ng-gateway-core/src/auth/bootstrap.rs#L65-L71) 使用独立文件 `<db>.identity/signing.key`，文档 05 `L382` 保留了 `installed_run.signing_key_digest`，但整套重构文档未明确 JWT 密钥是继续独立存放在 `secrets/jwt-signing.key` 还是由 `master.key` 经 HKDF-SHA256 派生（推荐**独立密钥或由独立派生版本管理**，避免 `rotate-key` 轮换 DB KEK 时意外把所有正在操作的管理员全踢下线！），且 `<db>.identity/signing.key` 与 `bootstrap-admin.json` 均被遗漏在文档 12 `PathGuard` 禁采黑名单之外（见 D-07）。
3. **惰性重哈希 SQL 列名撞车**：
   - [文档 08#L1981](../redesign/08-security-hardening-and-bug-remediation-design.md#L1981)：`UPDATE user SET password = new_hash WHERE id = uid AND password = old_hash`；
   - [文档 05#L216](../redesign/05-seaorm2-and-sqlite-storage-design.md#L216)：新 `user` 表该列已重命名为 **`password_hash`**！

#### 2. 修复方案
1. **Epoch 围栏彻底根除 Cache-Aside 回填复活**：
   ```rust
   // Inside AuthenticationService:
   // Monotonically incremented inside `session_gate` on EVERY logout, change_password, user disable/delete, or role mutation.
   revocation_epoch: AtomicU64,

   // Read path (authenticate):
   let epoch_before_db = self.revocation_epoch.load(Ordering::Acquire);
   let session = self.store.validate(session_id, user_id, ...).await?;
   // Only populate cache if no revocation raced with our DB read!
   if self.revocation_epoch.load(Ordering::Acquire) == epoch_before_db {
       self.session_cache.insert(session_id, CachedSession::from(&session));
   }
   ```
   - 并在 `logout` / `change_password` 写库提交后，先 `revocation_epoch.fetch_add(1, Ordering::AcqRel)`，**再**驱逐 `session_cache`（顺序不可颠倒：保证任何在写库前开始读 DB 的协程，在尝试回填时必定看到不同的 `epoch` 而放弃回填！）；
   - 同时为 `session_cache` 的每个条目设短 TTL 上限或与 `user.credential_generation` 二次校验联动。
2. **明确 JWT 签名密钥归属**：将 `signing.key` 与 `bootstrap-admin.json` 收拢至 `/var/lib/ng-gateway/secrets/`（`0700` 目录、`0600` 文件），统一纳入 `PathGuard` 硬禁采目录，并与 `master.key` 解耦以便分别轮换（DB KEK 轮换不踢活跃管理会话；JWT 密钥轮换单独提供 `rotate-jwt-key` 紧急踢全员下线能力）。
3. 修正文档 08 `L1981` 列名为 `password_hash`。

---

### [P1 必须补充修复] D-14：Axum 0.8 + Hyper 1.x `serve_listener` 遗漏 `ListenerScheme`，导致 WS `Origin` 同源校验失效

#### 1. 精确证据链
- 现网 [`ng-gateway-web/src/streams/mod.rs#L179-L185`](../../../ng-gateway-web/src/streams/mod.rs#L179-L185) 通过 Actix 的 `request.app_config().secure()` 判定当前连接是 `https` 还是 `http`，从而与请求头 `Origin` 做严格同源比对（防御跨站 WebSocket 劫持 CSWSH）。
- 核查 [文档 11#L480-L535](../redesign/11-web-axum-openapi-and-ui-redesign.md#L480-L535)：迁到 Hyper 1.x `serve_listener` 后，`map_request` 仅向 `req.extensions_mut()` 注入了 `ConnectInfo<SocketAddr>(peer_addr)`，**没有注入 `ListenerScheme(Http | Https)`**！由于 HTTP/1.1 请求 URI 通常是 origin-form（`/api/v1/ws/...`，不含 scheme），Handler 中 `req.uri().scheme()` 为 `None`，会导致同源校验无法区分 HTTP 与 HTTPS（若错误退化为信任 `X-Forwarded-Proto` 或默认 `http`，则直接引入协议降级/CSWSH 绕过）。

#### 2. 修复方案
在 `serve_listener` 中根据 `tls.is_some()` 显式向每个请求注入不可伪造的 Extension：`#[derive(Clone, Copy)] pub struct ListenerScheme(pub bool /* is_tls */);`，WS `origin()` 校验器直接读取该 Extension 构造精确服务端 Origin。

---

## 三、Wire Tap & Support Bundle 深度技术与红队审查

### [P0 致命技术缺陷] D-08：PcapNG 导出引擎的 4 颗 Wireshark `Malformed Packet` 炸弹

经逐行审查 [文档 12 第 7–8 章](../redesign/12-support-bundle-and-wire-tap-design.md#L930-L1315) 并核实 Wireshark 对端口 `8883` / `3782` / `9092` / `4840` 及 TCP 重组机制的实际行为，发现 **4 处必然触发 `Malformed Packet` 的真实工程硬伤**：

#### 1. 精确证据链
1. **炸弹 ①（Kafka / Pulsar 逻辑 JSON 硬塞伪 TCP `9092` → 100% 满屏 `Malformed Packet`！）**：
   - [文档 12#L716, L984](../redesign/12-support-bundle-and-wire-tap-design.md#L716)：Kafka 抓包挂在 `rdkafka` Produce/Consume 回调边界，抓取的是**纯业务逻辑载荷**（`TransportKind::NorthwardKafka { topic, partition }`，即 JSON/Protobuf 字节，根本不是 Kafka TCP Wire Protocol 二进制帧！）。
   - 然而 [文档 12#L1142](../redesign/12-support-bundle-and-wire-tap-design.md#L1142) 端口表将 `NorthwardKafka` 映射到 **TCP `9092` (`kafka`)**，且 [L1199](../redesign/12-support-bundle-and-wire-tap-design.md#L1199) 的 `_ => tcp_flows.build_eth_segments(...)` 直接把纯业务 JSON 塞进目的端口 `9092` 的伪 TCP 包！Wireshark `kafka` Dissector 按 4B Length + 2B ApiKey 去解 JSON 文本，**每一包必报 `[Malformed Packet: Kafka]`**，直接击穿文档 12 自己写的 `tshark -Y "_ws.malformed" | wc -l == 0` CI 门禁 ([L1461](../redesign/12-support-bundle-and-wire-tap-design.md#L1461))！
   - `NorthwardPulsar`（若为逻辑帧）与 `ExternalUds` 存在完全相同的误塞伪 TCP 问题；`ModbusRtuOverTcp` 在端口映射表中完全遗漏，误落入 TCP `502` 会被 `mbtcp` 当 MBAP 头解成 Malformed！
2. **炸弹 ②（`TlsPlain` 在 `normalize_ports=false` 时撞 `8883` / `3782` TLS Dissector + 代码漏写 `orig_port`）**：
   - [文档 12#L1354](../redesign/12-support-bundle-and-wire-tap-design.md#L1354) 暴露了 `?normalize_ports=true|false` 开关。如果运维对已解密的 MQTTS（`8883`）或 IEC 61850 MMS-TLS（`3782`，Wireshark 内置注册为 `iso-tsap-c2` over TLS）关闭 `normalize_ports`，导出的伪 TCP 端口填为 `8883` / `3782`，Wireshark 会强行以 TLS Record 层解析明文 MQTT/TPKT 帧，**满屏 `Malformed Packet`**！
   - 更糟的是，对照 [L1072](../redesign/12-support-bundle-and-wire-tap-design.md#L1072) 示例与 [L1168-L1178](../redesign/12-support-bundle-and-wire-tap-design.md#L1168-L1178) 实际 Rust 导出代码：**Rust 代码中根本没有向 `EnhancedPacketOption::Comment` 写入 `orig_port=` 和 `tls_decrypted=true`！**
3. **炸弹 ③（`snaplen` 截断 / 丢帧击穿虚拟 TCP `seq/ack` 重组状态机 + 缺少 TCP/UDP 校验和）**：
   - 核查 [文档 12#L1125](../redesign/12-support-bundle-and-wire-tap-design.md#L1125) 与 [L1200-L1209](../redesign/12-support-bundle-and-wire-tap-design.md#L1200-L1209)：
     - 伪 TCP 的 `seq` 按 `payload.len()` 递增，且 `EPB.original_len: segment.len() as u32`！一旦某帧因 `snaplen` 被截断（如一条 8 KiB 的 S7/MMS/OPC UA 响应被截成 4 KiB），Wireshark 看不到截断长度差异，且看到下一个分段 `seq` 紧接 4096，**就会把下一条完全独立报文的帧头拼接到上一条残缺报文的尾部**，导致整条 TCP 流后续全部错位报 `Malformed`！
     - 当环形缓冲丢帧（`dropped_rate_or_backpressure`）发生跳帧时，虚拟 `seq` 仍然无缝连续，同样导致跨帧粘连错位；
     - [L1144](../redesign/12-support-bundle-and-wire-tap-design.md#L1144) 只提了计算 IPv4 头校验和，**未计算 TCP/UDP 伪头部校验和**（在 Wireshark 开启 checksum validation 或 IPv6 UDP 下会导致直接丢弃/拒绝重组）。
4. **炸弹 ④（OPC UA 抓包挂接点与 UACP 封壳断层）**：
   - [文档 12#L710, L1044](../redesign/12-support-bundle-and-wire-tap-design.md#L710) 既说抓“明文解密后消息体”，又说解析 UACP `MSG` 帧并交给 Wireshark `opcua`（TCP `4840`）。OPC UA 并非 TLS，而是自带 SecureChannel 对称加密（UACP `MSG` 内加密）；如果抓的是解密后的纯 `ServiceMessage` 字节而不补全合法未加密 UACP `MSGF` + `SymmetricAlgorithmSecurityHeader` + `SequenceHeader` 封壳，Wireshark `opcua` Dissector 直接报 `Malformed`；反之如果抓的是加密后的原生 UACP 帧，则在 `SignAndEncrypt` 模式下根本无法按字节偏移定位 `ActivateSessionRequest (i=467)` 脱敏！

#### 2. 修复方案
1. **TLS 明文强制端口归一化不可关闭**：
   - 对 `TransportKind::TlsPlain`（及 `NorthwardMqtt { tls: true }`），**无论 `normalize_ports` 参数为何值，均强制映射至标准明文端口**（`NorthwardMqtt -> 1883`、`Iec61850Mms -> 102`、`Iec104 -> 2404`、`Dnp3 -> 20000`），并在 `EnhancedPacketOption::Comment` 强制输出 `orig_port=<peer_port> transport=tls_decrypted`；
2. **物理线缆帧 vs 逻辑消息分流封装**：
   - `NorthwardKafka` / `NorthwardPulsar`（若挂在客户端逻辑回调而非原始 TCP 流）与 `ExternalUds` 自定义逻辑协议，**禁止**写进伪 TCP `9092`/`6650`！改用独立 IDB **`DataLink::USER1 (148)`** 封装 `NG_LOGICAL_HDR`（Magic `"NGLG"` + protocol + topic + partition + headers + payload），配合配套 Lua 脚本清晰展示 Topic/Key/JSON，实现真正的 `tshark -Y "_ws.malformed" == 0`；
   - `ModbusRtuOverTcp` 显式归入串口/RTU 封装（`DataLink::USER0` `ProtocolCode=1`），并在 Comment 中注明 `peer=<ip:port> transport=rtu_over_tcp`。
3. **健壮的 `SyntheticTcpTracker` 状态机（抗截断 + 抗丢帧 + 完整校验和）**：
   - 推进 `seq` 必须以 **`frame.frame_len`（截断前原始线长）** 计算，单分段截断时 `EPB.original_len = eth_ip_tcp_hdr_len + frame.frame_len`（让 Wireshark 原生识别截断而不错误重组）；
   - 当检测到截断帧、丢帧间隙（`frame.seq != last_seq + 1`）或帧长与协议边界断裂时，对下一次同连接新帧推进 `seq` 留出真实 Gap（或插入虚拟 `RST` + 换新临时源端口），防止坏帧雪崩污染后续全部报文；
   - 实现完整的 RFC 791 IPv4 Header Checksum 与 RFC 793/8200 TCP/UDP Pseudo-Header Checksum。
4. **OPC UA 明文抓包补全标准 UACP 封壳**：
   - 明确 OPC UA 抓包点在 `async-opcua` 解密后的 `ServiceMessage` 边界（天然可精准结构化脱敏 `UserNameIdentityToken.password` 与 `IssuedIdentityToken.tokenData`，无需易碎二进制盲扫！），导出 PcapNG 时由 `PcapNgExporter` 自动包裹 24 字节标准无加密 `MSGF` UACP 头（`MessageType="MSGF"`, `SecureChannelId`, `TokenId=0`, `SeqNum`, `ReqId`），保证 Wireshark `opcua` Dissector 零配置 100% 解码且零 `Malformed`！

---

### [P1 必须补充修复] D-17：串口 `serial_mode=raw` 与 `serial_mode=wrapped` 共用 `DLT_USER0 (147)` 导致 Lua 插件吞包

#### 1. 精确证据链
- [文档 12#L1217-L1280](../redesign/12-support-bundle-and-wire-tap-design.md#L1217-L1280)：
  - `serial_mode=wrapped` 写入 `DataLink::USER0 (147)` + 16 字节 `NGWT` 头，配套 `ng_gateway_serial.lua` 在 `L1278` 执行 `DissectorTable.get("wtap_encap"):add(wtap.USER0, ng_ser)`，并在首行检查 `if buf(0,4):string() ~= "NGWT" then return end`；
  - `serial_mode=raw` 同样写入 `DataLink::USER0 (147)`（无 `NGWT` 头）。一旦运维装了官方 Lua 脚本又导出 `raw` 文件，Lua 会直接匹配 `USER0` 并在非 `NGWT` 时 `return`，直接覆盖掉用户在 Wireshark 偏好设置里给 `DLT=147` 绑定的 `mbrtu`！

#### 2. 修复方案
- `serial_mode=wrapped` 固定独占 `DataLink::USER0 (147)`（配套 `ng_gateway_serial.lua`）；
- `serial_mode=raw` 固定使用 `DataLink::USER2 (149)`（`USER1 (148)` 留给 D-08 的逻辑消息头 `NGLG`），两者永不冲突！同时在 `ng_gateway_serial.lua` 中若 `buf(0,4) ~= "NGWT"`，自动回退调用 `Dissector.get("data")` 并在 Info 列提示格式不匹配。

---

### [P0 致命信息泄漏] D-07：Support Bundle 三道脱敏防线的 5 处真实红队穿透绕过

按 [文档 12 第 3 章](../redesign/12-support-bundle-and-wire-tap-design.md#L350-L479) 逐条实施红队构造穿透，发现 **5 处可直接带出真实明文凭据的绕过缺口**：

| 穿透编号 | 真实攻击/日志样本（可直接穿透现有防线！） | 绕过根因精确取证 | 修复方案 |
| :---: | :--- | :--- | :--- |
| **穿透 1** | `https://broker.iot/api?token=opaque_tok_9981&sig=abcd1234` <br>`https://tb.iot/api/v1/MY_TB_ACCESS_TOKEN/telemetry` | `R05` (`L460`) 仅匹配 `user:pass@`；`R06` (`L461`) 漏掉独立 `token`/`sig`/`auth`/`key` 键名，且 `\S+` 对 URL `&` 边界和路径内嵌 Token（ThingsBoard HTTP API）完全失效！ | 新增专用规则 **`R09`（URL Query 凭据）**：`(?i)([?&](?:access[_-]?token\|refresh[_-]?token\|id[_-]?token\|auth[_-]?token\|token\|api[_-]?key\|apikey\|key\|secret\|sig\|signature\|password\|passwd\|pwd\|auth\|session)=)[^&\s"'<>]+` → `${1}[REDACTED:URL_PARAM]`；新增 ThingsBoard URL 路径规则 `(/api/v1/)[^/\s"'<>]+(/(?:telemetry\|attributes\|rpc))` → `${1}[REDACTED:TB_TOKEN]${2}` |
| **穿透 2** | `{"saslPassword": "SuperSecret!99"}` <br>`{"keyPassword": "KeyPass#1"}` <br>`{"provisionDeviceSecret": "prov_xyz"}` <br>`{"authToken": "tok_88123"}` | **致命正则边界 Bug**：`R06` (`L461`) 写了 `\b(?:password\|...\|secret\|...)`，但全仓 JSON 统一 `#[serde(rename_all = "camelCase")]`！在 `saslPassword` / `keyPassword` / `provisionDeviceSecret` / `authToken` 中，`password`/`secret`/`token` 前面紧邻字母而非单词边界 `\b`，导致 `R06` **匹配率为 0%**！ | 将 `R06` 升级为支持驼峰后缀匹配：`(?i)((?:[A-Za-z0-9_.-]*(?:password\|passwd\|passphrase\|secret\|token\|api[_-]?key\|private[_-]?key\|access[_-]?key\|client[_-]?secret\|psk\|credential))\s*"?\s*[:=]\s*)(?:"[^"]*"\|'[^']*'\|\S+)`，配合无害字段精确白名单（`passwordMinLength`、`maxTokens`、`tokenBucket*`、`passwordPolicy`），并在 `Aho-Corasick` 预过滤锚点补全 `passphrase`、`credential`、`sas`、`sig=` |
| **穿透 3** | `{"authorization": "Basic dXNlcjpwYXNz"}` <br>`{"authorization": "Bearer opaque_secret_123"}` <br>`Proxy-Authorization: Basic dXNlcjpwYXNz` | **致命引号漏网**：`R02` (`L457`)、`R03` (`L458`)、`R04` (`L459`) 均未允许 `[:=]` 后面出现 JSON/Debug 引号 `["']?`，导致所有结构化 JSON 日志输出的 `Authorization: Basic/Bearer` 与 `Cookie` **100% 穿透**！且 `R03` 漏了 `Proxy-Authorization` 与无头裸 `Basic <b64>` 凭据！ | 修正 `R02/R03/R04` 在 `[:=]` 后允许可选引号 `["']?\s*`，将 `R03` 扩展为 `(?:proxy-)?authorization`，并新增对标准 `Set-Cookie`/`Cookie` 全值脱敏（不止拦截到首个 `;` 前，防止多 Cookie 中第二个敏感 Cookie 逃逸！） |
| **穿透 4** | `ng-netd` 返回：`D-Bus error: invalid 802-11-wireless-security.psk 'MyWifiSecret'` 或 `hostapd: line 8 invalid wpa_passphrase 'ApPass99'` | [文档 02#L596](../redesign/02-architecture-simplification-and-netd-design.md#L596) 直接把 `ng-netd` / D-Bus / `hostapd` 错误透传并记日志；且 `GET /v1/ap` (`02:L513`) 未声明禁止返回 `password` 字段 | ① `ng-netd` 内部建立 `sanitize_netd_error()`，对所有 D-Bus / `hostapd` / `dnsmasq` 错误仅返回映射后的安全错误码与固定可读描述，**严禁回显配置文件内容行或 D-Bus Variant Dump**；② `ApStatus` DTO 强制仅返回 `passwordConfigured: bool`，绝不含 `password` 字段 |
| **穿透 5** | 禁采红线遗漏 3 类核心高危路径 + `/proc/self/environ` | [文档 12#L471-L476](../redesign/12-support-bundle-and-wire-tap-design.md#L471-L476) 的 `PathGuard` 黑名单漏了：① `<db>.identity/signing.key`（JWT 密钥）；② `<db>.identity/bootstrap-admin.json`（首次明文管理员密码）；③ `data/state/`（含 `mqtt_checkpoint.bin` 与 P2 WAL，与文档 13 `R-10` 断链！） | 将 `secrets/*`、`*.identity/*`、`signing.key`、`bootstrap-admin.json`、`data/state/**` 全部写入 `PathGuard` 硬拒绝列表；`system/hardware_and_os.json` 采集 `/proc/self/*` 时显式声明仅允许白名单 `{status, limits, statm, fd}`，严禁读取 `/proc/self/environ` 与 `/proc/self/cmdline` |

> **红队回归用例补充**：在文档 12 第 10.3 节 `SEC-01..10` 的基础上，强制追加 `SEC-11`（驼峰 JSON 日志 `saslPassword`/`provisionDeviceSecret`/`authToken`）、`SEC-12`（JSON 引号包裹的 `Authorization: Basic/Bearer` 与 `Proxy-Authorization`）、`SEC-13`（URL `?token=` 与 ThingsBoard URL 路径 Token）与 `SEC-14`（`ng-netd` 错误注入 Wi-Fi 密码），全部必须满足 0 字节泄漏门禁！

---

## 四、`ng-netd` 与外部 gRPC-UDS 插件 Linux 沙箱 / 权限 / cgroup v2 红队审查

### [P0 致命内核铁律违背] D-05：`ng-gateway.service` 非 root `Delegate=yes` 全面违背 Linux cgroup v2 "No Internal Processes Rule" 且与 `ProtectControlGroups=true` 自相矛盾

#### 1. 精确证据链与内核实证
1. **内核铁律实证（Linux `cgroups(7)` & `Documentation/admin-guide/cgroup-v2.rst`）**：
   - cgroup v2 强制执行 **No Internal Processes Rule（无内部进程规则）**：任何非根 cgroup **不能同时**在自己的 `cgroup.procs` 中拥有活跃进程、又在自己的 `cgroup.subtree_control` 中启用子控制器（`+memory +cpu +pids`）。
   - 当 systemd 按 [文档 02#L828](../redesign/02-architecture-simplification-and-netd-design.md#L828) 与 [文档 10#L504](../redesign/10-admission-quota-retirement-and-lifecycle-design.md#L504) 以 `User=ng-gateway` + `Delegate=yes` 拉起 `ng-gateway-bin` 时，systemd 会把主进程直接放入 `/sys/fs/cgroup/system.slice/ng-gateway.service/cgroup.procs`，且该目录的 `cgroup.subtree_control` 默认为空！
   - 核查全套 14 份文档，对 `DelegateSubgroup`、`subtree_control`、"No Internal Processes" 检索均为 **0 命中**！
   - 因此，按 [文档 06#L2322-L2347](../redesign/06-drivers-protocols-and-grpc-uds-plugin-design.md#L2322-L2347) 执行 `mkdir plugin-{id}/` 后：
     - **现象 1**：直接写 `plugin-{id}/memory.max` → 内核报 **`ENOENT`**（因为父级 `cgroup.subtree_control` 未开 `+memory`，子目录根本不会生成 `memory.max`/`cpu.max`/`pids.max`！）；
     - **现象 2**：尝试先往父级 `cgroup.subtree_control` 写 `"+memory +cpu +pids"` → 因为主进程自己还在父级 `cgroup.procs` 里，内核立刻报 **`-EBUSY` (`Device or resource busy`)**！
2. **指令直接互斥（必报 `EROFS`）**：
   - [文档 08#L799](../redesign/08-security-hardening-and-bug-remediation-design.md#L799) 在 `ng-gateway.service` 中开启了 **`ProtectControlGroups=true`**；
   - 依据 `systemd.exec(5)`，**`ProtectControlGroups=true` 会将 `/sys/fs/cgroup/` 以只读方式挂载给该服务，与 `Delegate=yes` 直接冲突**！二者并存时主进程根本无法创建任何子 cgroup 目录。
3. **systemd 版本陷阱**：
   - 现代 systemd 的 `DelegateSubgroup=host` 指令可以由 systemd 自动把主进程放进叶节点，**但该指令直到 systemd v254 才引入**；而工业边缘最主流的 **Debian 12 (Bookworm) 是 systemd 252**，**Ubuntu 22.04 LTS 是 systemd 249**，在这些系统上 `DelegateSubgroup=` 会被直接忽略！

#### 2. 修复方案（100% 兼容 systemd 249–257+ 与 Debian 12 / Ubuntu 22.04 / 24.04）
1. **统一 `ng-gateway.service` 委派配置**：
   ```ini
   [Service]
   # 显式仅委派需要的 3 类控制器，并开启上层记账确保控制器被父 slice 下发至本服务
   Delegate=memory cpu pids
   MemoryAccounting=true
   CPUAccounting=true
   TasksAccounting=true
   # 严禁设置 ProtectControlGroups=true！（它与 Delegate= 直接互斥，导致 /sys/fs/cgroup 只读 EROFS）
   ```
2. **宿主进程启动期叶节点自迁移协议（`ng-gateway-bin` `main()` 入口，在初始化 Tokio 多线程 Runtime 之前执行！）**：
   ```text
   1. 读取 /proc/self/cgroup 解析 unified v2 相对路径 (0::<rel_path>)，拼出 <svc_cg> = /sys/fs/cgroup<rel_path>
   2. 若 <svc_cg>/cgroup.controllers 非空且 <svc_cg>/cgroup.subtree_control 尚未包含所需控制器：
      a. 若当前进程不在叶目录（例如不以 "/host" 结尾），创建目录 <svc_cg>/host/
      b. 将自身 PID (std::process::id()) 写入 <svc_cg>/host/cgroup.procs
         --> 此时 <svc_cg>/cgroup.procs 彻底清空，满足 No Internal Processes Rule！
      c. 读取 <svc_cg>/cgroup.controllers，取与 ["memory", "cpu", "pids"] 的交集，
         向 <svc_cg>/cgroup.subtree_control 写入 "+memory +cpu +pids"
   3. 后续拉起任意外部插件时：
      a. 创建兄弟叶目录 <svc_cg>/plugin-<id>/（内核自动生成 memory.max / memory.high / memory.swap.max / cpu.max / pids.max / cgroup.kill！）
      b. 写入配额限制
      c. 在子进程 pre_exec（或父进程 fork 后未 exec 前）将 child PID 写入 <svc_cg>/plugin-<id>/cgroup.procs
   4. 非 systemd / 容器无写权限时记录一条 INFO 降级日志，回落至 rlimit + RSS 看门狗，绝不阻断启动！
   ```
   > **附带工程收益**：将主网关迁入 `<svc_cg>/host/` 而插件放入 `<svc_cg>/plugin-<id>/` 后，[文档 10#L616](../redesign/10-admission-quota-retirement-and-lifecycle-design.md#L616) 的 `PhysicalMemoryGuard` 就能精确读取 `<svc_cg>/host/memory.current` 监测主进程自身内存，**不再被外部插件的内存波动误触发主网关全局软熔断**！

---

### [P0 致命沙箱逃逸与横向提权] D-06：外部插件继承 `UID=ng-gateway`，可直连 `ng-netd` 接管宿主机网络并直读 `master.key` / `ng-gateway.db`！

#### 1. 精确攻击链取证
这是全套方案中最隐蔽但危害最大的架构级安全边界漏洞：
1. [文档 06#L2320](../redesign/06-drivers-protocols-and-grpc-uds-plugin-design.md#L2320) 的时序图把外部插件标注为独立用户 **`User=ng-plugin`**；
2. **然而这是 Linux 内核物理不可能实现的幻想**：宿主 `ng-gateway-bin` 本身以非特权 `User=ng-gateway`、`NoNewPrivileges=true`、`CapabilityBoundingSet=`（零特权）运行（[文档 02#L790-L814](../redesign/02-architecture-simplification-and-netd-design.md#L790-L814)），它**绝对没有 `CAP_SETUID`/`CAP_SETGID`**，不可能通过 `fork + exec` 把子进程切到另一个用户 `ng-plugin`！
3. 因此，在真实运行环境中，外部第三方插件子进程**必然以与主进程完全相同的 `UID=ng-gateway`、`GID=ng-gateway`、`SupplementaryGroups=dialout` 运行**！
4. 由此直接打通 **两条灾难级提权/窃密链**：
   - **提权链 1（插件接管宿主机网络）**：`/run/ng-netd/api.sock` 属主 `ng-netd:ng-gateway`、权限 `0660`，且 `SO_PEERCRED` 校验 `peer_uid == ng-gateway`（[文档 02#L700-L712](../redesign/02-architecture-simplification-and-netd-design.md#L700-L712)、[文档 08#L805](../redesign/08-security-hardening-and-bug-remediation-design.md#L805)）。任何被攻破或恶意的第三方插件（哪怕连 `allow_unsigned` 下的调试插件！）**绕过主网关 JWT/RBAC，直连 `/run/ng-netd/api.sock`**，即可随意修改网卡 IP、关闭网关网络、篡改管理 AP 密码实现全机失联或中间人劫持！
   - **窃密链 2（插件直偷全站主密钥与数据库）**：`/var/lib/ng-gateway/secrets/master.key`（`0600 ng-gateway`）、`signing.key`（`0600 ng-gateway`）、`/var/lib/ng-gateway/data/ng-gateway.db` 均归属 `ng-gateway` 用户！同 UID 的外部插件直接 `open("/var/lib/ng-gateway/secrets/master.key")` + `open(".../ng-gateway.db")` 即可瞬间解出全站所有 PLC/SCADA/云平台凭证，甚至伪造 `SYSTEM_ADMIN` JWT！

#### 2. 修复方案（非 root 可落地的三层内核纵深隔离）
1. **第一层（核心解）：在插件 `pre_exec` 强制启用 Linux Landlock LSM（Linux 5.13+，非特权进程可直接调用，Debian 12 / RK3588 Linux 6.1 原生支持！）**：
   - 使用成熟 Rust crate `landlock`（ABI v1–v4 自动协商），在 `pre_exec` 设置 `PR_SET_NO_NEW_PRIVS` 后立即对插件子进程施加文件系统最小白名单策略：
     - **仅只读放行**：系统动态库路径（`/usr/lib`, `/lib`, `/etc/ld.so.*`, `/etc/ssl/certs`, `/etc/resolv.conf`）+ 该插件自身解压目录 `/var/lib/ng-gateway/plugins/extracted/<plugin_id>/`；
     - **仅读写放行**：该插件专属 UDS 运行目录 `/run/ng-gateway/plugins/<instance_id>/` + 专属状态目录 `data/state/plugins/<plugin_id>/` +（仅当 `manifest.hardware.serial_devices == true` 时）`/dev/ttyS*`/`/dev/ttyUSB*`/`/dev/ttyACM*`；
     - **内核级硬封死（返回 `EACCES`）**：`/var/lib/ng-gateway/secrets/`、`/var/lib/ng-gateway/data/`、`/var/lib/ng-gateway/config/`、`/run/ng-netd/`！即使与主进程同 UID，失陷插件连 `open()` 都过不了内核 LSM 检查！
2. **第二层（`ng-netd` PID / 启动令牌双校验）**：
   - 仅校验 `SO_PEERCRED` 的 `uid` 无法区分“主进程 `ng-gateway-bin`”与“同 UID 的插件子进程”！
   - 升级 `ng-netd` 校验逻辑：除 `uid == ng_gateway_uid` 外，叠加验证 **① `ng-netd` 仅接受来自宿主主进程 `PID`（或 `peer_pid` 对应 `/proc/<pid>/exe` 精确等于 `/opt/ng-gateway/bin/ng-gateway-bin`）的连接**，或 **② 使用 systemd `LoadCredential` / `0600` 共享内部秘钥文件**（外部插件被 Landlock 封死无法读取）；同时 `ng-gateway-bin` 在 `pre_exec` 中通过 `close_range(4, ~0, 0)` 确保不向插件泄漏任何宿主打开的 DB/KEK/`ng-netd` 文件描述符！
3. **第三层（更强隔离可选方案）**：
   - 修正文档 06 `L2320` 时序图，诚实标注默认沙箱形态为 `User=ng-gateway + cgroup v2 + Landlock LSM + close_range`；高安全隔离场景可选走 `systemd` 模板服务 `ng-gateway-plugin@.service` 以真正独立的 `DynamicUser=yes`（或独立静态用户 `ng-plugin`）拉起外部插件，彻底实现 OS UID 级隔离。

---

### [P0 致命撞车] D-09：`.ngpkg` 包规范、`/probe` 权限与 Wire Tap `.proto` 在文档 06 / 08 / 12 之间完全不兼容

#### 1. 精确证据链

| 契约项 | [文档 06](../redesign/06-drivers-protocols-and-grpc-uds-plugin-design.md) | [文档 08](../redesign/08-security-hardening-and-bug-remediation-design.md) | [文档 12](../redesign/12-support-bundle-and-wire-tap-design.md) |
| :--- | :--- | :--- | :--- |
| **`.ngpkg` 归档格式** | `L2231, L2238`：**`tar.zst`**（`zstd` + `tar`） | `L121, L179`：**`ZIP`**（`zip::ZipArchive`） | — |
| **包内文件布局** | `L2239-L2243`：`manifest.toml` + 独立 `ui-schema.json` + **`manifest.sig`**（raw 64B 或 PEM） | `L122-L125`：`manifest.toml`（内嵌 `ui_schema`）+ **`manifest.toml.sig`**（Base64） | — |
| **信任公钥目录** | `L2292`：`/etc/ng-gateway/trust/plugins` | `L129`：`/etc/ng-gateway/trusted-keys/*.pub` | — |
| **`/probe` 权限策略** | `L2303`：`SYSTEM_ADMIN` **或** `driver:create`/`plugin:create` | `L131`：**严格仅 `SYSTEM_ADMIN`**（明确移除 `driver:create`） | — |
| **Wire Tap gRPC Service** | `L2395, L2416`：`SetWireTap` / `StreamTapFrames` 属于 **`service PluginControl`** | — | `L729`：属于独立 **`service WireTapService`** |

#### 2. 修复方案（锁定唯一契约）
1. **`.ngpkg` 统一对齐文档 06 的 `tar.zst` 规范**（压缩率显著优于 ZIP，且天然支持保留可执行位与流式解压，配合 `Read::take(max + 1)` + 严格拒绝软链/硬链/设备节点/`..` 路径）：
   - 文件布局统一：`manifest.toml` + `ui-schema.json` + `manifest.sig`（仅接受标准 64B raw 或 Base64，签名为对 `manifest.toml` 规范字节的 Ed25519 签名，`manifest.toml` 强制包含 `ui_schema_sha256` 与 `binary_sha256` 形成完整信任链）+ `bin/<entrypoint>`；
   - 公钥目录统一锁定 `/etc/ng-gateway/trusted-keys/*.pub`；
2. **`/probe` 与 `/install` 权限统一对齐文档 08**：**严格仅允许 `SYSTEM_ADMIN`**，绝不开放给普通 `driver:create` 角色（防止非管理员探测/植入外部可执行文件）；
3. **Wire Tap gRPC 契约统一对齐文档 06**：`SetWireTap` 与 `StreamTapFrames` 归入 `service PluginControl`（减少插件注册服务样板），同步更新文档 12 `L729` 的 `.proto` 声明。

---

### [P1 必须补充修复] D-15：3 份文档的 `ng-gateway.service` 与 `ng-netd` 配置全面漂移

#### 1. 精确证据链

| 配置项 | [文档 02](../redesign/02-architecture-simplification-and-netd-design.md) | [文档 08](../redesign/08-security-hardening-and-bug-remediation-design.md) | [文档 10](../redesign/10-admission-quota-retirement-and-lifecycle-design.md) | [文档 12](../redesign/12-support-bundle-and-wire-tap-design.md) |
| :--- | :--- | :--- | :--- | :--- |
| **`ng-netd` UDS 路径 & 属组** | `L494, L700`：`/run/ng-netd/api.sock`，`ng-netd:ng-gateway` | `L789, L805`：`/run/ng-netd/netd.sock`，`root:ng-netd-client` | — | `L279`：`/run/ng-netd/netd.sock`，调不存在的 `GetRedactedNetworkSummary` |
| **`ng-gateway` `ReadWritePaths`** | `L824`：`data/logs/certs`（**漏 `secrets`/`plugins`/`/run/ng-gateway`!**） | `L801`：`/var/lib/ng-gateway /run/ng-gateway`（**过宽！包含 `ap/` 与 `config/`**） | `L512`：`/var/lib/ng-gateway /run/ng-gateway`（**同上过宽！**） | — |
| **`RuntimeDirectory`** | `L780-L835`：**漏配！**（插件 UDS 目录不会被创建） | **漏配！** | `L483`：`RuntimeDirectory=ng-gateway` (`0700`) | — |
| **`ProtectControlGroups`** | 未设（正确） | `L799`：`true`（**直接炸毁 `Delegate=yes`!**） | 未设（正确） | — |
| **`MemoryHigh/Max/TasksMax`** | `L829`：`1536M / 2G / 512` | 未设 | `L497`：`768M / 1024M / 256`（差 2 倍） | — |
| **`KillMode`** | `L810`：`mixed` | 未设 | `L507`：`control-group` | — |

#### 2. 修复方案（锁定唯一生产单元文件规范）
1. **`ng-netd` 唯一契约**：
   - 运行用户 `User=ng-netd`、`Group=ng-gateway`（非 `root`！保留文档 02 的最小特权 + polkit 规则）；
   - UDS 路径统一锁定 **`/run/ng-netd/api.sock`**（`0660`），在文档 02 的 16 个接口表新增第 17 个只读接口 **`GET /v1/diagnostics/summary`**（专门服务文档 12 Support Bundle，严禁包含任何 Wi-Fi PSK/AP 密码），并在 `ng-netd` 接入层实施 D-06 的 `SO_PEERCRED` PID/exe 双校验。
2. **`ng-gateway.service` 唯一基准（`standard` 档位）**：
   - `RuntimeDirectory=ng-gateway` + `RuntimeDirectoryMode=0700`；
   - `ReadWritePaths=/var/lib/ng-gateway/data /var/lib/ng-gateway/logs /var/lib/ng-gateway/certs /var/lib/ng-gateway/secrets /var/lib/ng-gateway/plugins /run/ng-gateway`（精确最小写集合，**严格隔离 `/var/lib/ng-gateway/ap` 与只读 `/var/lib/ng-gateway/config`**！）；
   - `Delegate=memory cpu pids` + `MemoryAccounting=true` + `CPUAccounting=true` + `TasksAccounting=true`（**严禁 `ProtectControlGroups=true`**）；
   - 统一内存护栏对齐文档 10 三档预设表（`standard`: `MemoryHigh=768M` / `MemoryMax=1024M` / `MemorySwapMax=0` / `TasksMax=256`），`KillMode=control-group`（确保停机超时后连同失控插件子进程整棵 cgroup 树干净回收）。

---

### [P1 必须补充修复] D-16：`jaq-core 3.1.2` `CompiledMappedJsonPlan` 缺失步数上限，存在死循环 CPU DoS 漏洞

#### 1. 精确证据链
- [文档 13#L1118 (R-07)](../redesign/13-roadmap-mqtt5-sparkplug-and-store-forward.md#L1118) 明确要求封装 `jaq-core 3.1.2` 内置 `max_output_bytes + max_eval_steps` 防 DoS 护栏。
- 然而核查 [文档 06#L1028-L1120](../redesign/06-drivers-protocols-and-grpc-uds-plugin-design.md#L1028-L1120) 的实际代码 `CompiledMappedJsonPlan`：
  - `MappedJsonLimits` 只有 `max_output_bytes` 和 `max_rules`（**没有 `max_eval_steps`**！）；
  - `evaluate()` 直接在 Tokio worker 线程同步调用 `filter.run(...).next()`！
  - **攻击/误配利用**：只需在北向 `mapped_json` 规则里写入合法的 jq 表达式 `until(false; . + 1)` 或 `def f: f; f`（或者 `[range(1000000000)]`），编译期完全通过，运行时 `iter.next()` 将**无限死循环 100% 永久卡死当前 Tokio worker 线程**，4 个 App 就可彻底饿死整个 4 核网关！

#### 2. 修复方案
1. **编译期 AST 安全子集裁剪（零运行时开销）**：在 `jaq_core::load::Loader` 中构建受限标准库 `safe_jaq_defs()`，**显式剔除无界循环/递归生成原语**（禁止 `while`、`until`、`repeat`、`recurse`、`range` 超大区间，并在 AST/编译阶段禁止用户自定义递归 `def`）；
2. **输出体积 + 评估步数硬熔断**：检查每个 `filter.run(...)` 产出的元素数量与序列化后字节上限（`max_output_bytes`），对 `range` 等迭代器通过自定义 native 函数限定最大迭代数（如 `<= 4096`），确保所有合法映射在微秒级有界终止。

---

## 五、P2 Roadmap（文档 13）接口预留完整性与范围边界交叉审计

### [P0 致命断链] D-11：文档 13 强制检查表（R-01 ~ R-16）与文档 00/05/06/07/11/12 逐项对账 — 7 项核心挂点断链 + 3 项范围偷跑

对照 [文档 00 第五章](../redesign/00-master-redesign-plan.md#L231-L238) 宣称的 4 项本轮预留挂点与 [文档 13#L1105-L1129](../redesign/13-roadmap-mqtt5-sparkplug-and-store-forward.md#L1105-L1129) 的 16 项强制 DoD 检查表，逐项核实其在文档 05/06/07/11/12 中的真实落地状态：

| 预留项 | 文档 13 要求 | 目标承载文档 | 真实核查结果 | 断链状态 |
| :---: | :--- | :---: | :--- | :---: |
| **R-01** | `NorthwardInitContext.state_dir: PathBuf` | `05`, `06` | `06:L2936` 外部 gRPC `ConfigureAppRequest` 已写 `state_dir`；`05:L1953` 与 `06:L961` 文字引用了 `NorthwardInitContext::state_dir`，但 **`06:L174-L210` 的内置 `NorthwardPlugin` Trait 漏掉了 `NorthwardInitContext` 结构体与构造契约** | ⚠️ 半断链 |
| **R-02** | `DeliveryRequest.delivery_meta: DeliveryMeta` (`is_replay` / `trace_id` / `enqueued_at_ms` / `expire_at_ms`) | `06`, `07` | 全仓搜索 `DeliveryMeta` / `is_replay` 在文档 06 与文档 07 **均为 0 命中**！`06:L187` `deliver_batch(batch: NorthwardBatchRef<'_>, deadline)` 无此字段 | ❌ **彻底断链** |
| **R-03** | `DeliveryError` 区分可溢写重试（`Backpressure`/`NotConnected`/`Timeout`）vs 不可重试死信 | `06` | `06:L198` 仅定义 `DeliveryOutcome`，未定义 `NorthwardError` 错误重试分类契约 | ❌ **彻底断链** |
| **R-04** | 下行控制 `Command`/`WritePoint` 预留 `reply_envelope: Option<ReplyEnvelope>`（`reply_topic` + `correlation_data`） | `02`, `04`, `06` | 全仓搜索 `reply_envelope` / `ReplyEnvelope` 在文档 02/04/06 **均为 0 命中**！文档 00 `L234` 宣称已预留但代码完全空白 | ❌ **彻底断链** |
| **R-05** | `ng-gateway-spi` 固化 `OutboxBuffer` Trait + `DeliveryPolicyMode` 枚举 | `06` | 全仓搜索 `OutboxBuffer` / `DeliveryPolicyMode` 在文档 06 **均为 0 命中** | ❌ **彻底断链** |
| **R-06/08** | `trait UplinkEncoder` + `EncodedPayload { format_indicator, content_type }` + 开放式 `UplinkPayloadConfig` | `06` | `06:L709` 仅口头提 `PayloadEncoder`（命名不一致且无 Trait 签名），未定义 `EncodedPayload` 与 `format_indicator` | ❌ **断链** |
| **R-07** | 可复用 `CompiledJaqFilter`（含 `max_eval_steps` 防 DoS） | `06` | `06:L1047` 命名 `CompiledMappedJsonPlan` 且**缺失 `max_eval_steps`**（见 D-16） | ❌ **缺安全护栏** |
| **R-09** | `AppActor` 抽象 `DeliveryEngine { Latest(...) /* P2: StoreAndForward(Box<dyn OutboxBuffer>) */ }` | `07` | `07:L1410-L1455` 的 `StripedAppInbox::drain_into` 直接硬编码耦合 `ExclusiveLatestLedger`，**无 `DeliveryEngine` 也无文档 00 `L235` 宣称的 `Option<Box<dyn OutboxBuffer>>` 挂点** | ❌ **彻底断链** |
| **R-10** | Support Bundle 与热备硬排除 `data/state/` | `05`, `12` | `05:L1945` 目录规划到位；但 **`12:L471` Support Bundle `PathGuard` 禁采清单漏列 `data/state/`** | ❌ **漏禁采** |
| **R-11** | 预留 `ng_gateway_northward_disk_buffer_*` 指标命名空间 | `10`, `11` | `11:L836` 已列出指标名，但文档 10 第 4.3 节黄金指标表需同步对齐 | ⚠️ 局部对齐 |
| **R-12** | `app.queue_policy` JSON 列不写死 CHECK 约束 | `05`, `08` | `05:L542` 仅 `CHECK (json_valid(queue_policy))` 已满足；但 `08:L1354` DTO 叫 `delivery_policy` 命名未统一 | ✅ 满足(待统一名) |
| **R-13** | ThingsBoard 双泳道 + `LocalCheckpointStore` 插件无关抽象 | `05`, `06` | `05:L1941` 与 `06:L710, L955` 已明确抽取 `DualLaneMqttEngine` 与 `LocalCheckpointStore` | ✅ 已预留 |
| **R-14** | `ng-plugin-kafka` `KafkaTransportBackend` 解耦 + `config.rs` 零引用 `rdkafka` | `06` | `06:L711` 叫 `KafkaTransportBackend`，同文档 `L1204` 又叫 `KafkaProducerBackend`，且无具体 Trait 定义 | ⚠️ 命名漂移 |
| **R-15** | `DataType` 15 判别值 `0..=14` 永久冻结 | `04`, `05` | `05:L475` `CHECK (data_type BETWEEN 0 AND 14)` 严格锁定 | ✅ 已对齐 |
| **R-16** | 前端 `DeliveryPolicySection` + OpenAPI `DeliveryPolicyMode` 联合类型 | `11` | `11:L780` 甚至提前写了 `max_app_disk_buffer_mb` 校验，但缺少后端 `DeliveryPolicyMode` 枚举定义 | ⚠️ 缺上游枚举 |

#### 额外发现：文档 11 越界偷跑 3 项已锁定本轮 Out-of-Scope 功能
[文档 00#L46](../redesign/00-master-redesign-plan.md#L46)、[文档 05#L2172-L2177](../redesign/05-seaorm2-and-sqlite-storage-design.md#L2172-L2177)、[文档 08#L55](../redesign/08-security-hardening-and-bug-remediation-design.md#L55) 和 [文档 12#L25](../redesign/12-support-bundle-and-wire-tap-design.md#L25) 均已锁定本轮**不纳入**通用 `audit_log` 表、GitOps 导入导出与 `VACUUM INTO` 热备恢复；但 [文档 11#L154, L183, L218, L330, L342](../redesign/11-web-axum-openapi-and-ui-redesign.md#L154) 却在 `AppState` 和 `OpenApiRouter` 中直接挂载了 `audit: Arc<dyn AuditLogService>`、`routes::config_gitops::routes()` 以及 `backup/restore`！必须立即从文档 11 中裁除这 3 个悬空挂点，否则 Wave 2 装配 `AppState` 时将找不到存储层实现。

#### 修复方案
在进入 Wave 1/Wave 2 施工前，将以下极轻量零成本契约补回 [文档 06](../redesign/06-drivers-protocols-and-grpc-uds-plugin-design.md) 与 [文档 07](../redesign/07-extreme-performance-and-soa-seqlock-design.md)：
1. `ng-gateway-spi` 补齐：`NorthwardInitContext { app_id, state_dir, ... }`、`DeliveryMeta { is_replay, trace_id, enqueued_at_ms, expire_at_ms }`、`ReplyEnvelope { reply_topic, correlation_data }`（挂在 `ControlRequest`/`ControlOutcome`）、`NorthwardError::is_retryable_for_outbox() -> bool`、`OutboxBuffer` Trait + `DeliveryPolicyMode` 枚举（本轮仅执行 `LatestOnly`）、`UplinkEncoder` Trait + `EncodedPayload`；
2. 文档 07 `AppActor` 补齐：`enum DeliveryEngine { Latest(ExclusiveLatestLedger) }` 封装层（零运行时虚调用开销，P2 加变体零改动主循环）；
3. 文档 06 `ng-plugin-kafka` 统一 Trait 名为 `KafkaTransportBackend` 并给出清晰 `Cargo.toml` feature 边界；
4. 文档 11 清理 `AuditLogService` / `config_gitops` / `backup/restore` 越界路由与状态字段。

---

## 六、其他跨文档 Schema 撞车与细节完善项

### [P1 必须补充修复] D-18：`config_snapshot` 表结构在文档 02 与文档 05 之间完全不兼容

- **证据**：
  - [文档 02#L869-L882](../redesign/02-architecture-simplification-and-netd-design.md#L869-L882)：`config_snapshot(id, channel_id, version, operation, summary, actor, payload_zstd, payload_sha256, created_at)`——仅支持 `channel`，不支持 `app`，且无 `STRICT` 约束；
  - [文档 05#L621-L634](../redesign/05-seaorm2-and-sqlite-storage-design.md#L621-L634)：`config_snapshot(id, scope_kind, scope_id, revision, actor_user_id, summary, encoding, payload_blob, payload_sha256, created_at_ms) STRICT`——同时支持 `channel` 与 `app`，且带 `actor_user_id` 外键；
- **修复**：统一以 **文档 05** 的 `STRICT` 多作用域 Schema 为唯一真源（顺带补上 `operation TEXT NOT NULL` 列），更新文档 02 §3.1 同步对齐，并统一 `app.delivery_policy` 字段命名。

### [P2 建议细化] D-19：JWT 会话 TTL 边界与进程信息采集最小化

1. **JWT Access Token 生命周期边界**：明确锁定 Access Token 默认有效期（如 `8h`，可配置 `15m..=24h`）、是否允许滑动续期（建议显式 `/api/v1/auth/renew` 签发新 `jti` 并吊销旧 `jti`，严禁长效免验证 Token），并在管理控制台闲置超时自动登出。
2. **Support Bundle `/proc/self/*` 白名单声明**：在文档 12 §2.2 `system/hardware_and_os.json` 明确写出：仅允许读取 `/proc/self/{status, limits, statm}` 及统计 `/proc/self/fd` 计数，**硬编码禁止读取 `/proc/self/environ`、`cmdline` 与 `/proc/self/maps`**（防环境变量秘密与 ASLR 内存布局泄漏）。

---

## 七、合并前安全红队强制修正优先级清单（修完才可启动编码）

1. **立即可合入总宪章的 4 项单一真源（SSOT）裁决（消灭 80% 跨文档撞车）**：
   - **SSOT-1（凭证加密）**：密文格式锁定 `$enc:v1:aes256gcm:<kid>:<b64url(nonce||ct||tag)>`（纯 String）、AAD 锁定 `ng-gateway:enc:v1|{table}|{row_id}|{rfc6901_or_wildcard_path}`、KEK 路径锁定 `/var/lib/ng-gateway/secrets/master.key` + `installed_run.kek_fingerprint` 防呆校验、`rotate-key` 覆盖全 6 张密文表（含 `config_snapshot`/`certificate`/`app_ext`）。
   - **SSOT-2（Linux 沙箱与 cgroup v2）**：`ng-gateway.service` 统一 `Delegate=memory cpu pids` + 禁用 `ProtectControlGroups=true` + 启动期叶节点自迁移（`<svc_cg>/host/`）遵守 No Internal Processes Rule + 外部插件 `pre_exec` 强制 **Landlock LSM + `close_range`** 阻断同 UID 访问 `secrets/`/`data/`/`ng-netd` + `ng-netd` 统一 `/run/ng-netd/api.sock` 并校验 `SO_PEERCRED` PID/exe。
   - **SSOT-3（`.ngpkg` 与 Wire Tap / Support Bundle）**：`.ngpkg` 统一 `tar.zst`（文档 06）+ `/probe` 仅 `SYSTEM_ADMIN`（文档 08）+ Wire Tap RPC 统一归 `PluginControl`；Support Bundle 修复驼峰/引号/URL Query/ThingsBoard 路径/`ng-netd` 错误 5 处脱敏穿透；PcapNG 修复 `TlsPlain` 强制明文端口、Kafka/Pulsar 走 `DLT_USER1`、`raw` 串口走 `DLT_USER2`、`SyntheticTcpTracker` 按原始 `frame_len` 推进并算完整校验和。
   - **SSOT-4（认证与 P2 挂点）**：文档 11 修正为 `(IpAddr, String)` 限流 + `SYSTEM_ADMIN` Wire Tap 门禁 + `ListenerScheme` 注入 + 裁除偷跑的 `audit_log`/`config_gitops`/`backup`；`auth_session` 缓存加 `revocation_epoch` 防回填复活；`jaq-core` 裁剪无限循环原语；文档 06/07 补齐 R-01/R-02/R-03/R-04/R-05/R-09 全部 SPI 与 `DeliveryEngine` 预留挂点。
