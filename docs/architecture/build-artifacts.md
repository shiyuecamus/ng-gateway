# 构建目录与验证证据

长期 Cargo 缓存只有仓库根目录 `target/`。日常构建不设置持久的 `CARGO_TARGET_DIR`。开发机同时编译的 Cargo 作业数不超过 2。并发调用等待 Cargo 锁，不通过新目录绕过文件锁。

## 隔离与回收

生产发布使用 `release`。内部性能测量使用单独的 `measurement` profile，受控中断使用 `fault-injection` profile。两者继承发布优化配置，输出不进入正式安装、打包或发布目录。基线、独立消费者和必须隔离的探针只在本次使用期间持有临时目录，成功、错误和取消后均需回收。禁止把构建目录、依赖缓存、原始日志或源码快照当成验收材料。不要重建 `roadmap/evidence` 和 `roadmap/recovery`。

磁盘余量仅作运行观测。空间实际耗尽时，确认所有写者已经退役，再清理唯一的 `target/` 并重试原命令。保留工作树、用户配置和待查失败的身份。

## 结果

持久输入包括 Git 源码、固定测试与夹具、工具链、锁文件及可重建的基线。工具将当前汇总写到 `target/`。需要跨清理保留的结果存于忽略目录 `ng-gateway-xtask/verification/results/<suite>/`，每个套件只保留 `current-results.json` 和可选的 `previous-results.json`。

摘要列出主仓和 UI 提交、工作区状态、工具链、锁文件摘要、完整命令、实际退出码、被测制品 SHA-256、适用范围及未决项。发行记录另保留公共 checksum 和 OCI index、两个平台 manifest 的 digest。摘要上限 20 MiB。源码、制品或验证方式变化后重新验证，禁止用先前成功覆盖当前失败。
