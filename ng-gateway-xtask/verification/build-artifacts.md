# 构建目录与证据

P00—P11 都遵守本页。验收以重新执行正式入口为准，不以某次留下的编译目录为准。

## 裁决

不保留最近 1–2 份完整 Cargo 编译目录。

Cargo 的增量编译只在同一个 `CARGO_TARGET_DIR` 里复用 `deps/`、`incremental/` 和 fingerprint。每新开一个目录，就是一份冷缓存。`target/phase-03` 因此堆积了数百个一次性目录，其中还有被收成 `0555` 的整棵源码快照；只读位不能代替 Git 身份，只会让删除失败。保留两份完整 `target` 仍然是两份数 GB 到数十 GB 的依赖副本，而且路径不同就不能共享增量。

「最近 1–2 次」只适用于结果摘要，不适用于编译目录。

## 编译目录

- 长期缓存只有仓库根目录 `target/`。日常 `cargo build`、`cargo test`、`cargo xtask` 都不设置 `CARGO_TARGET_DIR`。
- 禁止把会在进程结束后留下来的 `CARGO_TARGET_DIR` 指到 `target/phase-*`、带运行号的子目录、`roadmap/` 或家目录。P03 验证的默认目录也是仓库根 `target/`；调用方已经设置环境变量时不覆盖。
- 交叉编译继续用这一个目录。Cargo 会自己写入 `target/<triple>/`，不要为每次交叉编译另建根目录。
- 两个 Cargo 共用一个 `target/` 时由 Cargo 文件锁串行。这是预期行为。不要用新目录绕开锁。
- 在 24 GB 内存的开发机上，本机验收的 Cargo 并行度不超过 `-j 2`。这是开发机限制，不写进跨平台 CI 的通用并行度。
- 磁盘不足时，确认没有 Cargo 正在写这个 `target/`，然后 `cargo clean`，再重试原来的命令。不要另分配一个 target 来躲开满盘。

必须隔离时（对照基线、仓外消费者、会污染增量缓存的探针）使用临时目录，并在进程结束时删除，包括失败路径：

```bash
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
CARGO_TARGET_DIR="$scratch" cargo test --locked -p ng-gateway-bin
```

隔离目录不要放在 `roadmap/` 下。不要在结束后把 `scratch` 改名留存。

## 证据留什么

持久保留的是源码、可重跑的测试和夹具、锁文件，以及最多两份结果摘要。

摘要只包含：Git HEAD、工作区是否脏、`rustc -vV`、完整命令、退出码、被测制品的 SHA-256、未决项。验收脚本写在 `target/phase-01/current-results.json` 的那份随 `cargo clean` 消失，只用于同一次还没清理的检查。

需要在 `cargo clean` 之后仍能读到时，只把这一份 JSON 放到 `ng-gateway-xtask/verification/results/<phase>/current-results.json`。替换前若已有当前摘要，把它改名为同目录的 `previous-results.json`，再写新的当前摘要。此目录不进 Git。单文件超过 20 MB，说明混入了原始日志或编译输出，先截成上述字段再保留。

禁止把下列内容拷进 `roadmap/evidence`、`roadmap/recovery` 或结果目录：`target/`、`deps/`、`incremental/`、二进制依赖、整棵源码树、恢复包、全量旧日志。不要重建 `roadmap/evidence` 和 `roadmap/recovery`。启动和完成检查不得依赖它们，也不得依赖其他会话的 scratch 或以前的编译目录。

阶段文档记录命令、退出码、源码身份和已知限制。可以链接仓库内的源码、夹具和本页。不要把 `target/` 或 `roadmap/` 下的路径写成通过条件。已有文档里的这类链接是历史记录，复现时重跑正式入口，不为修好链接去找回已删目录。

## 代理会话结束前

1. 本次设置过的临时 `CARGO_TARGET_DIR` 已经删除。
2. 没有新增 `target/phase-*` 或其他会留下来的第二编译根。
3. 若保留摘要，`results/<phase>/` 里最多 `current-results.json` 和 `previous-results.json`。
4. 正式入口的退出码写在当轮结论里。编译目录还在，不等于检查通过。
