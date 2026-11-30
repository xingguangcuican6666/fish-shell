# Windows 文件锁实现（LockFileEx）

涉及：`src/fs.rs`（`LockedFile`、`win_lock`）、`crates/fish-sys/src/windows.rs`（`open_lock_file`、`lock_fd`、`unlock_fd`）。

## 为什么不能直接照搬 flock

Unix 上 `LockedFile` 对整个**目录**加 `flock`，因为：

- 数据文件会被 rename 替换，锁在数据文件上会在 rename 后失效；
- 目录路径稳定，锁定它才能在“读-改-写”全程互斥。

Windows 无法对目录句柄加字节范围锁，所以改为在目录里放一个锚点文件 `.fish-lock`，所有 fish 实例对同一个目录争用这个文件上的第 0 字节锁。数据文件本身不加锁（否则 `ReplaceFile`/`MoveFileEx` 会失败）。

## 端点

- `fish_sys::open_lock_file(path)`：`CreateFileW`，`GENERIC_READ|GENERIC_WRITE`，
  share 全开，`OPEN_ALWAYS`，`FILE_ATTRIBUTE_NORMAL`（隐藏名不好排查，所以不用 HIDDEN）。
- `fish_sys::lock_fd(fd, exclusive)` / `unlock_fd(fd)`：`LockFileEx`/`UnlockFileEx` 第 0 字节。
  `LockFileEx` 是阻塞调用（不带 `LOCKFILE_FAIL_IMMEDIATELY`）。

## 进程内互斥（关键坑）

`LockFileEx` 的锁**不可重入**：同一进程即使对**同一个句柄**重复请求共享锁，也会得到
`ERROR_LOCK_VIOLATION` 而不是成功。而 fish 里有多个线程会同时读写：
`env_universal_common` 的 uvar 同步线程、history 的保存，可嵌套调用。

因此 `win_lock` 在进程内再做一层簿记：

- `shared_readers: HashMap<fd, usize>` —— 每个 fd 的共享锁计数；只有第一个共享者真正做
  `LockFileEx`，最后一个释放时才 `UnlockFileEx`。
- `exclusive: bool` —— 有写者时新读者等待；写者等待 `exclusive` 清空。
- 两个 `Condvar`（reader_cv / writer_cv），`Mutex<State>` 保护。

**笔记**：第一版实现忘了在 `Drop` 里释放，导致同进程第二次写锁永久阻塞（Wine 下表现为
`set -U` 卡死、tmpfile 残留）。`Lock` 的 `Drop` 必須调用 `unlock()`；`LockedFile` 里用
`Option<Lock>` 而不是 `ManuallyDrop`，因为 `Option::take` 更不容易写错。

## 句柄生命周期

- 锚点句柄打开一次就长期留在伪 fd 表里（`open_lock_file` 返回的 fd 归表管理）。
- `lock_fd`/`unlock_fd` 只做字节范围加/解锁，**不关闭句柄**——如果关闭，另一个正在
  `LockFileEx` 中阻塞的线程会拿到一个已关闭的句柄（use-after-close）。
- 进程退出时句柄由系统回收，Windows 自动释放该进程持有的所有字节范围锁。

## 回退路径

如果锚点文件打不开（只读目录、无权限），`LockedFile::new` 返回错误，调用方
（`lock_and_load`、`try_rewriting`）会走无锁回退实现。这一点与 Unix 一致，不要
让锁失败变成致命错误。

## 与 rename 的关系

`fs.rs` 里的 `rename` 在 Windows 分支必须先 `to_native`，否则 `/c/tmp/...` 会被
std 当相对当前盘符解析，得到 `ERROR_PATH_NOT_FOUND`。uvar 保存曾经因此静默失败
（`error: 重命名文件时出错：找不到路径`）。

## Wine 限制

- `fixme:file:NtLockFile I/O completion on lock not implemented yet`：Wine 不完整实现
  `LockFileEx` 的 blocking 语义，但基本互斥可用。
- `fixme:file:NtSetInformationFile unsupported flags: 0x3`：`ReplaceFile` 相关，
  在 Wine 下偶发 `ERROR_ACCESS_DENIED`，真机未必出现。
- 测试时务必先 `pkill -f fish.exe`，否则 Wine 会保留挂起的进程，干扰重跑。
