# 键鼠重连后跟随主共享显示器

## 目标与范围

意外断开并恢复键鼠连接后，按照主共享显示器当前归属恢复键鼠，避免显示 Mac 画面时键鼠留在 Windows。优先读取当前输入源，读不到时使用断开前最后确认的画面。重连恢复不修改显示器输入源。

- 分支 `codex/reconnect-picture`
- 工作树 `/Users/yanchengbin/.codex/worktrees/ddc-reconnect-picture/DDC`
- 目标分支 `main`

## 实施

- 对照 Mac 和 Windows 日志。Windows 引擎重连后已回到本机，应用仍显示 Mac 持有键鼠，随后等待一个已经发生的转移并超时。
- 按顺序处理引擎连接状态及输入转移，断线时将记录同步到提供端，忽略已经断开的引擎连接残留的转移事件。覆盖同一控制会话中的引擎重连和控制会话重建。
- 提供端在意外重连时读取两端的主屏 DDC，仅以主屏为恢复依据。两端读数冲突或没有来源依据时不自动转移。无读数时使用当前共享周期内的已确认来源，向另一台设备发送切源指令后清除可能过期的记录。首次开启或主动停开共享不使用自动恢复。
- 自动恢复使用现有的键鼠转移确认路径。等引擎确认后更新归属，不执行显示器切源。软断开模式没有可读的 DDC 来源，继续使用现有流程。

## 验证与遗留事项

- 通过重连回归用例，包含主副屏不一致、两端主屏读数冲突、读不到主屏及确认历史回退。用例检查接收端未确认前的归属及没有发送 DDC 写入。
- `pnpm typecheck`、`pnpm test`（85 项）、`pnpm test:native` 和 `pnpm build:web` 通过。工作树使用仓库锁定的 pnpm 11.8.0。
- `cargo test --locked --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- --test-threads=1` 全部 207 项通过。改动文件的 Rust 格式检查和 `git diff --check` 通过。
- Mac 本机完成 `pnpm prepare:engine`、完整桌面 Rust 测试（221 项单元测试、3 项监护进程测试）、内置引擎冒烟测试和 `pnpm pack:mac`。应用包已复制到 Mac 的下载文件夹，校验本地签名、版本及可执行文件 SHA-256。
- Windows 从同一代码提交 `884698c` 打包的源码已准备好，由 SSH 传入 Windows 本机编译。当前等待 SSH 登录。
- 未替换使用中的两端安装，尚未进行实体双屏与物理键鼠复验。最初导致连接中断的原因尚未确认。
- [PR #9](https://github.com/Ian3302/deskflow-ddc/pull/9) 已准备评审，可合并。[Ubuntu 检查](https://github.com/Ian3302/deskflow-ddc/actions/runs/48702234109)及 [Windows 检查](https://github.com/Ian3302/deskflow-ddc/actions/runs/48702233973)已通过。按用户要求取消尚在排队的 GitHub macOS 任务，由本机验证，交付包均由各自电脑编译。
