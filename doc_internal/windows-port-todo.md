# Windows 移植 TODO

分支 `windows-p0-tier1`。按优先级排列；已完成项列在末尾便于对照。

## 已完成（2026-12-01）

- **从管道读脚本**（`printf 'echo hi\n' | fish`）：继承来的 stdin 管道可能只开写权限，
  `PeekNamedPipe` 即便只问长度也会失败（真机 `ERROR_ACCESS_DENIED`，Wine `ERROR_NOT_SUPPORTED`），
  旧代码一律当 EOF。`read_blocked` / `read_nonblocking` 改用三态 `PipePeek`，
  仅 `EWOULDBLOCK`/`EPIPE` 算 EOF，其余退回直接 `ReadFile`。
- **`command <builtin>`**：POSIX 在 execve 失败后于子进程里回落内建；Windows 没有 execve 回落，
  于是 `command echo hi` 报 127。`parse_execution::populate_plain_process` 在
  「装饰为 `command` 且无外部可执行文件且内建存在」时把进程改判为 `ProcessType::Builtin`。
  注意**不能**改 `path_try_get_path`——那会波及所有内建优先级。
- **重定向到目录**（`> .`、`> /`）：`CreateFileW` 打开目录会成功，后续写入才报错；POSIX 是 EISDIR。
  `fish_sys::Error::EISDIR` 加目录预检，`source /` 也不再报「Path not found」。
- **重定向失败后 `$status` 为 0**：`append_from_specs` 失败时 `exec_process_in_job` 直接
  `Err(())`，进程状态保持空 → `Job::statuses()` 得到 0。Windows 上内建/块因为不经 fork 子进程，
  状态不会被子进程的 wait 状态覆盖，所以显式置 `EXIT_FAILURE`（`native_exec` 同样处理）。
- **FdMonitor 自唤醒管道死锁**：`FdEventSignaller::try_consume` 的 Windows 分支原本用
  `fish_sys::read_blocked`（Peek + 阻塞等待），而后台监控线程在**持有 `data.locked`** 时调用它，
  于是唤醒管道被排空后线程持锁卡住，下一次 `FdMonitor::add` 永不返回。
  症状：同一命令行里第二个命令替换挂死（`echo (echo a) (echo b)`），启动时内嵌 `share/config.fish`
  的 `status get-file ... | source` 同样触发。改用 `read_nonblocking` 后修复。
- Windows 冒烟脚本 `tests/windows/smoke.fish`：只用内建，Linux 与 Wine 下均 16/16 通过；
  CI 的 Smoke test 步骤直接跑它。

## P2 交互（需要真机验证）

- [ ] raw 输入 / VT 序列、窗口尺寸变化（`console_size` 已有，尺寸变更事件未接）。
- [ ] 行编辑、补全、高亮在 conhost / Windows Terminal 下的回归。
- [ ] **Ctrl-C 实机验收**：控制台事件已接线（见下），但 Wine 无法投递控制台事件
      （`GenerateConsoleCtrlEvent` 返回 error 12，`wineconsole --backend=curses` 退出码 2），
      必须在真机的 conhost / Windows Terminal 里运行 `ping.exe -n 20 127.0.0.1` 时按 Ctrl-C，
      确认作业被中止、fish 继续接受输入。
- [ ] 交互式作业控制（真正的 `bg`/`fg` 挂起恢复），目前 `bg` 在非交互下按 upstream 报错。
- [ ] 交互式作业控制的基础件已完成：`JobGroup::native_job()` 持有作业对象，外部进程经
      `STARTUPINFOEX` 加入、SIGKILL 走 `TerminateJobObject`；剩下的是「挂起/恢复」本身——
      Windows 没有 SIGTSTP，需要按 Job Object 内的进程集合逐个挂起线程（或改用 Job 的
      活动进程查询）再恢复，属于 P4 的收尾项。

## 杂项平台化

- [x] `src/timer.rs`：用 `GetProcessTimes()` 填 CPU 时间（见 `src/win32.rs`）。Wine 下该 API 恒返回 0，需真机确认。
- [x] `src/fs.rs`：`LockFileEx`/`UnlockFileEx` 替代 `flock`（独立锚点文件 + 进程内簿记，见
      [`windows-port-locking.md`](windows-port-locking.md)）。
- [x] `src/locale.rs`：`GetLocaleInfoEx` 填小数分隔符、千分位与分组。
- [x] `src/history/history.rs`：时间戳格式化（`crate::win32::strftime_local`）。
- [x] `src/path.rs`：目录「远程/网络」判定（`GetDriveTypeW`/`GetVolumeInformationW`）。
- [ ] 其余 `std::fs` 调用点排查：凡是用 `PathBuf`/`std::fs` 直接吃 `wstr` 路径的地方，
      都必须先 `fish_sys::path::to_native`（已修 `path.rs` 建目录、`fs.rs` rename/tempfile）。
- [ ] `set -eU`（擦除）后首次保存：Wine 下偶发 `ReplaceFile` 的 `ERROR_ACCESS_DENIED`
      （`fixme:NtSetInformationFile unsupported flags: 0x3`），真机需复核。

## 已完成（2026-11-30 晚）

- **通用变量持久化打通**：`src/path.rs` 建目录、`fs.rs` 的 `rename`/`create_temporary_file`
  统一先 `to_native`；`win_lock` 用 `Option<Lock>` 保证 Drop 释放。Wine 下跨进程
  `set -U` 写入/读取已验证。
- 平台杂项：`src/win32.rs`（`process_cpu_times`、`locale_string`）、timer、locale、LockFileEx。

## 已完成（2026-11-30）

### P4 控制台事件（Ctrl-C）

- `fish_sys::windows::console`：`set_handler` / `remove_handler`（`SetConsoleCtrlHandler`），
  外加一条**非继承**的唤醒管道 `wake()` / `wake_reader()` / `wake_available()` / `drain_wake()`。
- `src/signal.rs` 的 `console_bridge` 回调只做原子写（`CANCELLATION_SIGNAL` / `CANCEL_PENDING`）+ `console::wake()`；
  **绝不在 handler 线程里 `post()`**——Windows 的 Pipes 信号量按阻塞写，管道满会把进程挂死。
- 主线程 `signal_dispatch_pending()` 排空唤醒管道后才 `Topic::SigHupIntTerm`；
  挂在三处：`SigChecker::check/wait`、`proc.rs` 的回收循环、`fd_readable_set` 的读等待切片。
- `signal_reset_handlers()` 卸载回调。

### 退出码 ≥ 256

- `ProcStatus` 加 Windows 专用 `raw_exit: Option<u32>`；`from_exit_code` 不再 `assert!(ret < 256)`。
- `exit_code()` 在 Windows 返回 `u32` 原始码；`normal_exited()` 对原始码恒真；`status_value()` 返回原值。
- 已验收：`cmd.exe /c "exit 300"` → `$status = 300`，`or`/`and`/`not` 行为正常。
- [x] 把 `0xC000013A` 映射为「被 SIGINT 杀死」：`ProcStatus::status_value()` 对
      `NTSTATUS_CONTROL_C_EXIT` 返回 130，`$status` 与 `$pipestatus` 均为 130（2026-12-01）。
      注：`jobs` 的汇总文字走 `signal_exited()`，Windows 进程一律按正常退出处理，
      所以不会打印「Job 1 ... INT」那样的行；需要的话可以再补。

### 路径 / 杂项

- `\\?\` 逐字前缀修正：`std::fs::canonicalize` 回吐 `\\?\Z:\...`，导致 `status fish-path` 与嵌套 fish 失败；
  `wrealpath` 的 `strip_verbatim_prefix` 与 `resolve_executable` 的 canonicalize 双重去掉。
- `EEXIST` 进 `fish_sys::Error`（`ERROR_FILE_EXISTS` / `ERROR_ALREADY_EXISTS`），
  `>?` / `>>?`（noclobber）正确报「already exists」。
- `wait`（裸 / 带 pid / `--on-process-exit`）、`exec`（spawn + wait + exit）、`ulimit -n`（`_setmaxstdio`）、
  `fg`、`disown`、`jobs`；`/dev/null` → `NUL`；管道非阻塞读；PATH 分隔符。
- 非交互 `bg` 的「不受作业控制」报错与 upstream 一致，不是缺陷；`kill` 内建在 Windows 未定义。
