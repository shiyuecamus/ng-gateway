# ng-gateway 代理约定

阶段实施、验证和清理时，构建目录与证据留存以 [build-artifacts.md](ng-gateway-xtask/verification/build-artifacts.md) 为准。

- 长期 Cargo 缓存只有仓库根 `target/`。不要设置会在进程结束后留下来的 `CARGO_TARGET_DIR`。
- 隔离构建用临时目录，进程结束必须删除。不保留最近 1–2 份完整编译目录。
- 不把 `target/`、依赖缓存或整棵源码树拷进 `roadmap/evidence` 或 `roadmap/recovery`。这两个目录不是验收输入，不要重建。
- 可以留下的历史只有结果摘要：当前一份，替换时最多再留上一份。摘要含命令、退出码、Git 身份、工具链和制品 SHA-256。
- 磁盘不足时 `cargo clean` 唯一的 `target/`，然后重试原命令。开发机上 Cargo 并行度不超过 `-j 2`。
