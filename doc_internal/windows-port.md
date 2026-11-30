# fish 原生 Windows 移植方案

> 状态：设计已定稿（2026-11-29），实现从 P0 开始。本文是唯一的设计事实来源，细节变动请更新本文。

## 1. 目标与范围

让 fish 以**原生 Windows 程序**（`fish.exe`，x86_64-pc-windows-gnu / msvc）运行，而不是只能跑在 MSYS2 / Cygwin / WSL 里。

- 不追求 100% POSIX 语义；Unix 专属能力按"能模拟就模拟，不能就降级"处理。
- 与 Linux/macOS 行为保持一致的部分尽量复用同一套代码，Windows 差异集中在少量平台层。
- 权限模型不做模拟，直接使用 Windows 自带的 ACL/权限控制。

## 2. 路径模型：只读虚拟根 `/` + 盘符映射

Windows 目录结构与 POSIX 完全不同，因此**不重写 fish 的路径语义**，而是在 Windows 上虚拟一个 POSIX 视图：

```
/                 # 只读，仅作为挂载点容器
├── c/  -> C:\    # 盘符映射，字母小写
├── d/  -> D:\
├── e/  -> E:\
└── ...
```

规则：

| 项目 | 约定 |
| --- | --- |
| 盘符 | `X:\` 映射为 `/<小写字母>/`，`C:\Windows` ⇔ `/c/windows` |
| 根可写性 | `/` 只读；写操作必须落在某个盘符子路径下 |
| `$HOME` | `/c/Users/<用户名>` |
| `$TMPDIR` | `/c/Users/<用户名>/AppData/Local/Temp` |
| 路径分隔符 | fish 内部一律 `/`；翻译层负责 `/c/foo` ⇔ `C:\foo` |
| 大小写 | 跟随 Windows，**不敏感**：`/C/USERS/foo`、`/c/Users/FOO` 均可解析 |
| UNC | `/c/...` 之外的 `//server/share` 暂不支持，遇到时给出明确错误 |
| 反斜杠 | 输入中的 `\` 在路径位置按分隔符处理（仅限 Windows 翻译层），不做全局改写 |

反向翻译（POSIX → Win32）由单个模块负责：`/c/foo/bar` → `C:\foo\bar`；`/` → 错误（不可操作）；一次翻译后所有 Syscall 只看到 Win32 路径。

## 3. 总体架构：POSIX 兼容层

新增 crate **`fish-sys`**，作为唯一的平台层：

- **Unix 端**：薄封装，直接调用 `nix` / `libc`，可内联，行为与现状完全一致（此端口不改变 Unix 语义）。
- **Windows 端**：维护一张 **伪 fd 表**（`i32` fd → `HANDLE`/CRT fd/伪文件），实现 POSIX 子集：

| 能力 | Unix | Windows 实现 |
| --- | --- | --- |
| `pipe` / `pipe2` | 系统调用 | `CreatePipe` + 伪 fd 分配 |
| `dup2` / `dup` | 系统调用 | `DuplicateHandle` + 伪 fd 表重定向 |
| `read` / `write` | 系统调用 | `ReadFile`/`WriteFile`（CRT fd 兼容） |
| `fcntl(O_NONBLOCK/O_CLOEXEC)` | 系统调用 | 内部标志 + 重叠 I/O 模拟 |
| `poll` / `select` | 系统调用 | `WaitForMultipleObjects`（管道/事件/控制台输入） |
| `stat` / `lstat` / `access` | 系统调用 | `GetFileAttributesW` + `FindFirstFileW`/`GetFileInformationByHandle` |
| `opendir` / `readdir` | 系统调用 | `FindFirstFileW` / `FindNextFileW` |
| `isatty` | `isatty` | `GetConsoleMode` 成功即 tty |
| 退出码 | `WIFEXITED` 等 | 直接使用 `ExitProcess` 退出码 |

这样原有 ~650–750 处 `nix::` / `libc::` 调用点只需要**机械替换**为 `fish_sys::`，不需要重写 fish 的核心 I/O 模型。Windows 端句柄表的复杂度与风险集中在一个 crate 内。

## 4. 进程模型

| 能力 | 实现 |
| --- | --- |
| 启动外部命令 | `CreateProcessW` + `STARTUPINFOEX`，通过 attribute list 传递显式 std 句柄 |
| 管道 / 重定向 | 由 `fish-sys` 的伪 fd 完成 dup2，再映射到 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` |
| `exec` 内建 | Windows 无 `execve`：spawn 子进程后父进程 `ExitProcess` 透传退出码（行为上等价） |
| 命令查找 | 完整 PATHEXT：`.exe` `.com` `.bat` `.cmd`；命令名不区分大小写 |
| `.bat` / `.cmd` | 经 `cmd.exe /c` 启动 |
| shebang 文本 | 解析 shebang 后用解释器启动；无 shebang 的可执行文本按现状处理 |
| 退出状态 | 32 位原始退出码（`ProcStatus` 的 Windows 专用 `raw_exit` 字段），`$status` 保留完整值 |
| 进程组 | 每个 job 对应一个 Windows **Job Object**（`JobGroup::native_job`），子进程以挂起态创建、加入作业后才 `ResumeThread`；SIGKILL 路径调用 `TerminateJobObject` 整组终止 |
| 作业控制 | `jobs`/`fg`/`disown`/`wait` 已可用；没有 tty 前台与挂起语义，`bg` 对已挂起作业报错（与 upstream 一致），`fg` 为「等待并报告状态」 |
| ulimit 等 Unix 专属内建 | `ulimit -n` 走 `_setmaxstdio`；其余降级为 no-op 或固定值 |

**已落地（分支 `windows-p0-tier1`）**：

- `exec` 内建：`CreateProcessW` spawn + 等待 + `ExitProcess` 透传退出码。
- 管道非阻塞读：`PeekNamedPipe` 探测后再 `ReadFile`，避免读完端后阻塞。
- `wait`：裸调用、带 pid、`--on-process-exit` 均可；注意 upstream 语义本身不回显退出状态。
- 退出码不再被 `assert!(ret < 256)` 截断；`or`/`and`/`not` 对 ≥256 的码行为正确。
- 子进程回收循环里每轮调用 `signal_dispatch_pending()`，把控制台事件转成 topic。


## 5. 终端模型

**本地 VT + 管道**（第一版不引入 ConPTY）：

- 输出：fish 现有的 `Outputter` 本来就是字节流，直接写入标准输出；要求终端支持 VT 序列（Windows Terminal 默认支持，conhost 需开启 VT 处理）。
- 输入：`SetConsoleMode` 开启 `ENABLE_VIRTUAL_TERMINAL_INPUT`，让控制台把按键编码成 VT 序列，现有 escape 解码器可直接复用。
- 终端尺寸：`GetConsoleScreenBufferInfo`；`SIGWINCH` 等价物用 `WaitForMultipleObjects` 监听控制台输入句柄 + 轮询尺寸变化。
- 信号：`SetConsoleCtrlHandler` 接收 `CTRL_C_EVENT` / `CTRL_BREAK_EVENT`；`SIGWINCH` 由尺寸轮询产生；`SIGTSTP`/`SIGTTIN`/`SIGTTOU`/`SIGUSR*` 直接忽略。`CTRL_CLOSE_EVENT` 暂不特殊处理。
- 交互式外部程序（vim、ssh 等）第一版走管道，后续版本可选启用 ConPTY。

**控制台事件接线（已落地）**：`fish_sys::windows::console` 封装 `SetConsoleCtrlHandler` 与一条非继承唤醒管道。

- 回调 `console_bridge` 运行在系统线程，只允许做：置 `CANCELLATION_SIGNAL = SIGINT` / `CANCEL_PENDING = true`，再 `WriteFile` 1 字节到唤醒管道。
  **禁止在回调里 `topic_monitor::post()`**——Windows 的 Pipes 信号量按阻塞写实现，管道满会永久挂住 handler 线程。
- 主线程 `signal_dispatch_pending()` 排空唤醒管道后投递 `Topic::SigHupIntTerm`；调用点：`SigChecker::check/wait`、子进程回收循环、`FdReadableSet::check_readable`（Windows 无 `poll()`，读等待按 ≤50ms 切片轮询）。
  若尚无 principal（`fish_key_reader` 这类不走 `topic_monitor::init` 的程序），用 `try_principal()` 跳过投递，只保留 `CANCELLATION_SIGNAL`。
- 行编辑器里的 Ctrl-C：回调同时调 `signal_safe_reader_handle_sigint()`（和 Unix 的 handler 一样），
  `next_input_event` 在控制台分支开头先看 `signal_dispatch_pending()`，有取消就返回 `Interrupted`，
  于是走 `select_interrupted` → `enqueue_interrupt_key` → 普通 `cancel` 绑定（清行、打印 `^C`）。
  注意**不能**只依赖 `console_input::pump` 的字节或 `FdReadableSet` 的超时：`PROCESSED_INPUT` 关掉后
  控制台把 Ctrl-C 变成控制事件而不是输入记录，没人读它就永远不会被投递。
- 子进程以完整进程组共享控制台，Ctrl-C 会广播给组内所有进程，因此**不需要** `CREATE_NEW_PROCESS_GROUP`。
- 真机验收待做：Wine 的 `GenerateConsoleCtrlEvent` 返回 error 12，`wineconsole --backend=curses` 退出码 2，无法在 Wine 中验证 Ctrl-C。

**输入（P2，已落地，待真机回归）**：两条路径，运行时按控制台是否接受 VT 输入自动选择。

1. *VT 输入*（首选）：`ENABLE_VIRTUAL_TERMINAL_INPUT` 让控制台把按键编码成 VT 序列，直接进 `decode.rs`。
   `console_input::pump()` 用 `GetNumberOfConsoleInputEvents` 探到有数据才 `ReadFile`——**控制台上的 `ReadFile` 没数据会阻塞**，不能先读后判。
2. *`INPUT_RECORD` 回落*（老控制台拒绝 VT 标志时）：`ReadConsoleInputW` 只读条数已知的记录，
   `encode_key()` 把 `KEY_EVENT_RECORD` 翻译成 xterm 序列：方向键 `CSI A–D`、Home/End `CSI H/F`、
   Insert/Delete/PgUp/PgDn `CSI 2~/3~/5~/6~`、F1–F4 `SS3 P–S`、F5–F12 `CSI 15~..24~`，
   修饰键参数 `1 + shift + alt*2 + ctrl*4`；Alt 按 meta 加 `ESC` 前缀，Ctrl+字母出控制字符，Enter → `\r`，Back → `0x7f`。
   按键松开（`bKeyDown == 0`）与纯修饰键记录直接丢弃，`wRepeatCount` 展开成重复字节。

- **raw/cooked 切换**：Windows 上 `Termios` 就是 `win32::RawConsoleMode`（输入/输出两组 `SetConsoleMode` 值）。
  `set_shell_modes` → `ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_EXTENDED_FLAGS`，关 `PROCESSED_INPUT`/`QUICK_EDIT_MODE`；
  执行命令前 `set_cooked_console_input()`（对应 `term_donate`）让控制台回到行缓冲+回显，Ctrl-C 走控制台事件。
  `reader_init` 在交互会话 + `isatty(0)` 时快照模式，退出时 `restore_console_mode` 原样还原。
- **尺寸变化**：没有 `SIGWINCH`。`WINDOW_BUFFER_SIZE_EVENT` 置全局 `RESIZED` 标志，`next_input_event`
  返回 `InputEventTrigger::Interrupted`，`select_interrupted` 顺手让 termsize 失效，`reader_update_termsize` 重新扫描。
  `console_size` 返回**窗口矩形**（`srWindow`）而不是缓冲区大小。
- **`wait_readable`**：控制台句柄不再视为恒可读，改为轮询 `console_input::has_pending()`（队列非空/尺寸标志/记录数 > 0）；
  非控制台的普通 fd（管道、文件）照旧走 `WaitForMultipleObjects`。
- **已知限制（Wine）**：`wineconsole` 的 pty 后端不为键入生成 `KEY_EVENT`，也不回显，`ReadConsoleInputW` 无记录时永久阻塞——
  交互输入无法在 Wine 下回归，只能用 `tests/windows/smoke.fish` 覆盖非交互路径。这一点已在独立探针程序上复现，与 fish 无关。

## 6. 文件与元数据

- 可执行位、SUID/SGID、inode、设备号在 Windows 上无对应物：
  - `access(X_OK)` → 依据扩展名与 PATHEXT 判断，或对任意存在的普通文件返回可执行；
  - 目录遍历的 `d_type` → 由 `GetFileAttributesW` 推出；
  - `FileId` 去重 → 改用 `GetFileInformationByHandleEx(FileIdInfo)`，失败时退化为路径字符串比较；
  - `flock` → `LockFileEx`；`fchmod`/`chown` → no-op；`statfs` 远程性检测 → no-op / 默认本地。
- `/dev/null` → `NUL`；在翻译层统一映射。

## 7. 构建

- 目标：`x86_64-pc-windows-gnu`（本机已有 mingw-w64、`lld-link`、`clang-cl`、`wine`）。
- pcre2 的 C 部分由 `cc` 使用 mingw 交叉编译。
- Windows 下不提供 CMake 安装流程（第一版只产出 `cargo build` 的二进制），share/ 资源通过 `rust-embed` 内嵌。
- Unix 构建流程（CMake / GNUmakefile）保持不变。

## 8. 实施阶段

| 阶段 | 内容 | 验收 |
| --- | --- | --- |
| P0 ✅ | `fish-sys` 骨架 + PATH/HOME 虚拟化 + 公共 crate 可编译 | `cargo check --target x86_64-pc-windows-gnu` 通过（允许 stub） |
| P1 ✅ | 非交互：`fish -c 'echo hi'`、内建、外部命令、管道/重定向、noclobber、退出码 | wine 下运行基本脚本 |
| P2 ◐ | 交互：raw/cooked 控制台模式、VT 输入 + `INPUT_RECORD` 回落、尺寸事件、行编辑/补全/高亮、Ctrl-C、`$status` | 代码已落地；行编辑/补全/高亮/Ctrl-C 需真机（Wine 不为键入生成控制台键事件） |
| P3 ◐ | 分页器、`fish_config` 相关、终端查询协议（Windows 上整体跳过探测，见 todo） | 分页器/`fish_config` 需真机 |
| P4 ✅ | `jobs`/`fg`/`wait`/`disown`、控制台事件映射、Job Object 整组终止；挂起/恢复按 Windows 语义不实现（见 todo） | 控制台事件需真机 |
| P5 | 打包（便携 zip/安装包）、PATH 默认值、文档 | — |

剩余细项见 `doc_internal/windows-port-todo.md`。

## 9. 已知风险

1. 伪 fd 表与 C 运行时 fd 的边界（子进程句柄继承、`cmd.exe` 只认 CRT fd 0/1/2）。
2. `fork` 语义完全无法模拟，`src/fork_exec/*` 必须整模块替换为 `CreateProcessW` 路径。
3. `$PATH` 分隔符保持 `:`（`src/env/var.rs:10`），需保证 `C:` 风格的路径永不进入 PATH 字符串。
4. 作业控制的 `tcgetpgrp`/`tcsetpgrp` 无对应物，`src/tty_handoff.rs` 需要 Windows 专用简化实现。
5. `share/functions` 中的 `/usr/bin`、`/bin` 等硬编码路径需要在路径层提供兼容视图或逐步改写。
6. 大小写不敏感会影响补全/通配/高亮中的路径比较，需要统一在 `fish-sys` 路径比较函数里处理。
