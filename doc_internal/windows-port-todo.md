# Windows 移植 TODO

分支 `windows-p0-tier1`。按优先级排列；已完成项列在末尾便于对照。

## 已完成（维护中）

- **`mkdir` / `uname` 内建**：Windows 没有这两个可执行文件，而启动脚本
  （`__fish_config_interactive` 的 `mkdir -p $__fish_cache_dir/generated_completions`、
  `__fish_uname`）直接调用它们，原生构建启动即报 `Unknown command`。
  - `src/builtins/mkdir.rs`：与 `uname` 一样**只在 Windows 注册**，支持 `-p/-v/-m/--version`；
    创建目录走 `std::fs::create_dir[_all]`（`-m` 只做语法校验，Windows 目录没有权限位），
    错误文本用 `FormatMessageW`（如 `Path not found`）。
  - `src/builtins/uname.rs`：仅 Windows 注册。字段取自 `win32::os_info`——NT 版本
    （`major.minor.build`）读注册表 `SOFTWARE\Microsoft\Windows NT\CurrentVersion`
    （`CurrentMajorVersionNumber`/`CurrentBuildNumber`），架构与计算机名读环境变量
    （`PROCESSOR_ARCHITEW6432`/`COMPUTERNAME`），`-s` 为 `Windows_NT`（与 MSYS2/Cygwin 一致）。
    无参数时与 POSIX 一致只输出系统名，`-a` 才输出全部字段。
  - 不需要 `share/functions/` 包装层：内建只在 Windows 存在，Unix 上 `mkdir`/`uname` 仍解析到
    外部命令；在 Windows 上直接解析到内建（`type -q` 为真）。
  - 测试：`tests/checks/mkdir.fish`（用 `builtin mkdir`，非 Windows 自动跳过），
    `tests/windows/smoke.fish` 增加 mkdir/uname 用例；Wine 下 smoke 全部通过。

- **`ls` / `dir` 内建**：`share/functions/ls.fish` 包装 `command ls`，而 Windows 没有 `ls`
  可执行文件（`dir` 只是 cmd.exe 内建，不在 PATH 上），于是 `ls` 报 `Unknown command`。
  - `src/builtins/ls.rs`：同样**仅在 Windows 注册**，`ls` 与 `dir` 共用实现；支持
    `-a/-A`、`-l`、`-h`、`-r`、`-t`、`-S`、`-d`、`-F`、多操作数（带 `name:` 头），
    长格式的权限位用 Windows 的只读属性近似（`-rw-r--r--` / `drwxr-xr-x`）。
    `--color=auto` 等 GNU 风格长选项被接受并忽略，`ls.fish` 的探测因此不会失败。
  - 注意 Windows 控制台默认开启 quick-edit，选中文本会暂停输出——这是控制台行为，不是 fish。
  - 测试：`tests/windows/smoke.fish` 增加 ls 用例；Wine 下全部通过。

## 已完成（2026-12-01，晚）

- **真机交互输入修复**：`win32::set_raw_console_mode` 此前只清 `PROCESSED_INPUT` 与
  `QUICK_EDIT_MODE`，控制台仍开着 `LINE_INPUT`/`ECHO_INPUT`，于是 Tab 被控制台吞掉、
  退格被控制台字面回显（`abcd` 按退格变成 `abcd` + 一个字节），而且控制台自己的行缓冲
  与 fish 的重绘互相打架。现在进入 raw 模式时清掉 `LINE_INPUT`、`ECHO_INPUT`、
  `MOUSE_INPUT`（fish 自己不开鼠标跟踪，任何鼠标上报都只会被当按键插入），
  `set_cooked_console_input()` 再把 `LINE_INPUT`/`ECHO_INPUT` 打开交还控制台。
- **Windows 上 0x7F 规范化为退格**：`key::canonicalize_keyed_control_char` 原先在 Windows 上
  把 0x7F 视为 `DELETE`；控制台（及 ConPTY）发的正是 0x7F，默认绑定 `backspace` 因此匹配不上。
  现在 Windows 上 0x7F → `BACKSPACE`。
- **负退出码崩溃**：`ProcStatus::from_exit_code` 的 `ret >= 0` 断言是 POSIX 不变量；
  Windows 的 32 位退出码可以高于 `INT32_MAX`（程序 `return -1`、`NTSTATUS`），
  真机上 `fish.exe` 启动时因此 panic（`proc.rs:251`）。Windows 分支改为直接保存原值。
- **`share/` 定位**：`ConfigPaths` 只认「源码树构建目录」和「带 `etc/fish` 的可重定位树」，
  windows zip 的布局（`fish.exe` 旁边只有 `share/`）掉进默认路径，导致 `ls.fish` 等函数
  找不到。新增「可执行文件旁边的 `share/fish` 存在」分支。

- **`crates/fish-sys/src/windows.rs`：Win32 句柄是裸指针**，几乎每个函数都把它转交给
  `unsafe` 的 Win32 调用，clippy 的 `not_unsafe_ptr_arg_deref` 对整模块太吵且不增加安全性
  （句柄只来自 fish 自己的 fd 表或 `GetStdHandle`），故模块级 `#![allow]`。
- **P2 交互输入落地**：`fish_sys::windows::console_input`（VT 输入优先、`INPUT_RECORD` 回落 +
  `encode_key`）、`win32` 的 `RawConsoleMode` / `set_cooked_console_input`、reader 的
  raw↔cooked 切换与 `term_restore_modes`、尺寸事件经 `Interrupted` + termsize 失效、
  `wait_readable` 轮询控制台待读记录。细节见 `windows-port.md` §5。
- **内建退出码不再截断到 255**：`builtin_run` 末尾的 `if code > 255 { code = 255 }` 只在
  POSIX 上保留；Windows 的 32 位退出码原样进 `ProcStatus::raw_exit`。此前 `exit 300` 在
  `fish -c` 内被报成 255。
- **`command <builtin>` 落地时引入的 Linux 回归**：`#[cfg(windows)]` 误包住了整个 `if` 分支，
  非 Windows 上连「命令未找到」的处理一起被编译掉了（`handle_command_not_found` 变成死代码）。
  改为 `let builtin_fallback = { cfg(...) }` + 统一分支。
- **`source` 无 stdin 的报错文本回退**：移植时把 `err_str!(Error::STDIN_CLOSED)` 写成了字面量
  `"Standard input is closed"`，与 `tests/checks/source.fish` 期望的 `stdin is closed` 不符。
- `tests/windows/smoke.fish` 的 32 位退出码用例改用 `SystemRoot` 作为 Windows 判定（fish 变量
  区分大小写，`SYSTEMROOT` 查不到），并新增函数内 `return 300` 的用例；Wine 下全部通过。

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
- Windows 冒烟脚本 `tests/windows/smoke.fish`：只用内建；临时文件落在 `%TEMP%`，不污染检出目录；
  CI 的 Smoke test 步骤直接跑它（当前 19 项，Wine 下全部通过）。

## P2 交互

- [x] raw 输入：`Termios` = `win32::RawConsoleMode`，`set_shell_modes` 开 VT 输入、关
      `PROCESSED_INPUT`/`QUICK_EDIT_MODE`；启动时快照模式、退出时原样还原；命令运行期间
      `set_cooked_console_input()` 交出控制台（`term_donate` 的等价物）。
- [x] VT 输入 + `INPUT_RECORD` 回落：`ENABLE_VIRTUAL_TERMINAL_INPUT` 被拒时用
      `ReadConsoleInputW` + `encode_key()`（方向键/功能键/修饰键参数 xterm 编码）。控制台上的
      `ReadFile` 会阻塞，必须先 `GetNumberOfConsoleInputEvents` 探条数。
- [x] 窗口尺寸变化：`WINDOW_BUFFER_SIZE_EVENT` 置标志 → `next_input_event` 返回 `Interrupted`
      → termsize 失效重扫；`console_size` 返回窗口矩形。
- [x] `wait_readable`：控制台改为轮询 `console_input::has_pending()`，不再恒返回可读。
- [ ] **行编辑、补全、高亮在 conhost / Windows Terminal 下的回归**（需真机）。
- [ ] **Ctrl-C 实机验收**：控制台事件已接线，但 Wine 无法投递控制台事件
      （`GenerateConsoleCtrlEvent` 返回 error 12，`wineconsole --backend=curses` 退出码 2），
      必须在真机的 conhost / Windows Terminal 里运行 `ping.exe -n 20 127.0.0.1` 时按 Ctrl-C，
      确认作业被中止、fish 继续接受输入。
- [ ] 交互式输入在 Wine 下**不可验证**：`wineconsole` 的 pty 后端不为键入生成 `KEY_EVENT`、
      也不回显；`ReadConsoleInputW` 无记录时永久阻塞（独立探针程序复现，与 fish 无关）。
- [x] 交互式作业控制按 Windows 语义收口（2026-12-01 决定）：Windows 没有 SIGTSTP，控制台程序也无法像
      POSIX 那样挂起——`Ctrl-Z` 在 fish 里本来就绑成 `undo`，不是挂起；而 Windows 子进程始终共享 fish 的
      控制台句柄，不存在「脱离前台」的状态。因此**不实现挂起/恢复**：`bg` 因为找不到 `is_stopped()` 的作业
      而按 upstream 报「not under job control」，`fg` 退化为「等待选中的后台作业结束并报告状态」。
      若日后需要真挂起，可用 `NtSuspendProcess`/`NtResumeProcess`（未导出，需 `GetProcAddress`）。

## P3 终端探测 / 分页器

- [x] 启动时的终端能力探测（kitty keyboard、XTGETTCAP、背景色、DA1）在 Windows 上整体跳过：
      `querying_allowed()` 直接返回 false。控制台答不上来会让 fish 每次启动空等
      `LONG_READ_TIMEOUT` 秒；`win_tty.rs` 里的协议开关本来就是 no-op。
- [ ] 分页器（`fish_pager`）在 conhost 下的渲染与按键（需真机）。
- [ ] `fish_config`（浏览器打开、`share/` 资源定位）。

## P5 打包

- [x] `.github/workflows/windows-build.yml`：tag push 与手动 `workflow_dispatch`（可指定已有 tag）
      触发，`windows-latest` + msvc 构建 release，跑 smoke 脚本，打包 `fish-<版本>-windows-x86_64.zip`
      （`fish.exe` + `share/`），上传 artifact 并在 tag 构建时附加到该 tag 的 release；普通 push 不触发。
- [ ] 真机跑一遍 zip 解压后的 `fish.exe`（`share/` 相对定位、历史/通用变量目录）。

## 杂项平台化

- [x] `src/timer.rs`：用 `GetProcessTimes()` 填 CPU 时间（见 `src/win32.rs`）。Wine 下该 API 恒返回 0，需真机确认。
- [x] `src/fs.rs`：`LockFileEx`/`UnlockFileEx` 替代 `flock`（独立锚点文件 + 进程内簿记，见
      [`windows-port-locking.md`](windows-port-locking.md)）。
- [x] `src/locale.rs`：`GetLocaleInfoEx` 填小数分隔符、千分位与分组。
- [x] `src/history/history.rs`：时间戳格式化（`crate::win32::strftime_local`）。
- [x] `src/path.rs`：目录「远程/网络」判定（`GetDriveTypeW`/`GetVolumeInformationW`）。
- [x] `std::fs` 调用点排查（2026-12-01）：生产路径上所有直接吃路径的都已在入口 `to_native`
      （`wstat`/`lwstat`/`LockedFile`/`wopen_cloexec`/`fs::rename`/`file_id_for_path_narrow`/`cd` 的
      `try_chdir`/`reader_run_command` 的脚本打开）；其余 60 余处命中全在 `#[cfg(test)]` 里，
      用的是相对路径。新增 `std::fs` 调用时仍需先过 `to_native`。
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
