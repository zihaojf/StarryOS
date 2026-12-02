# `kernel/src/syscall/task/schedule.rs`

> 对应源码：`kernel/src/syscall/task/schedule.rs`
> 所属子系统：调度/睡眠/亲和性/优先级
> 依赖：`axtask::{AxCpuMask, current, future::{block_on, interruptible, sleep_until}}`、`linux_raw_sys::general::{CLOCK_*, TIMER_ABSTIME, PRIO_*, SCHED_RR, timespec}`、`starry_vm::{VmMutPtr, VmPtr, vm_load, vm_write_slice}`
> 被依赖：`syscall/task/mod.rs`、`syscall/mod.rs`

## 1. 文件职责

实现 `sched_yield/nanosleep/clock_nanosleep/sched_getaffinity/sched_setaffinity/sched_getscheduler/sched_setscheduler/sched_getparam/getpriority`。

## 2. 关键实现

### 2.1 睡眠

`nanosleep` 和相对模式的 `clock_nanosleep` 共用 `sleep_relative`。零时长立即返回 0。其余请求先用当前墙上时间加上请求时长，得到定时器队列使用的截止时间，再通过 `block_on(interruptible(sleep_until(deadline)))` 等待。

绝对模式的 `clock_nanosleep` 按调用方选择的时钟换算截止时间。

| 时钟 | 绝对时间换算 |
|---|---|
| `CLOCK_REALTIME` | 直接使用请求值 |
| `CLOCK_MONOTONIC`、`CLOCK_BOOTTIME` | 加上 `epochoffset_nanos()`，换算到定时器队列使用的墙上时间 |

入队前，两个模式都把截止时间限制在有符号 64 位纳秒可表示的范围内。已到期的绝对请求立即成功。若信号打断一个仍未到期的请求，两种模式都返回 `EINTR`。仅相对模式会向非空的 `rem` 写入按实际排队截止时间计算的剩余时长。

### 2.2 亲和性

| syscall | 行为 |
|---|---|
| `sched_getaffinity(pid, cpusetsize, mask)` | `cpusetsize*8 < cpu_num` → `InvalidInput`；`pid != 0` → `OperationNotPermitted`；写 `current().cpumask().as_bytes()`，返回字节数 |
| `sched_setaffinity(pid, cpusetsize, mask)` | 读 `min(cpusetsize, cpu_num.div_ceil(8))` 字节 → 构造 `AxCpuMask` → `set_current_affinity`（pid 忽略） |

### 2.3 其他

| syscall | 行为 |
|---|---|
| `sched_yield` | `axtask::yield_now()` |
| `sched_getscheduler` | 恒 `SCHED_RR` |
| `sched_setscheduler` | 返回 0（不生效） |
| `sched_getparam` | 返回 0（不写参数） |
| `getpriority(which, who)` | `PRIO_PROCESS/PGRP` 校验存在性后返回 20；`PRIO_USER` who=0 → 20，否则 `NoSuchProcess` |

## 3. 不变量与约束

- **C24**：`cpusetsize` 必须足够容纳 CPU 数（`*8 >= cpu_num`）；`nanosleep` 的 `timespec` 经 `TimeValueLike` 校验。
- 判断是否仍有剩余时长时使用注册等待前算出的同一截止时间。信号与到期同时发生时，已到期的请求成功返回。
- `CLOCK_BOOTTIME` 与 `CLOCK_MONOTONIC` 在当前未实现系统挂起的内核中使用同一时间基准。
- `sched_getaffinity` 只支持 `pid == 0`（当前线程）。
- `sched_setaffinity` 的 pid 被忽略（总是设置当前线程）。
- `getpriority` 恒 20（nice 的最小值），不反映真实调度优先级。

## 4. 与其他模块的关系

| 模块 | 关系 |
|---|---|
| `axtask::future` | `sleep_until`/`interruptible`/`block_on` |
| `task/signal.rs` | 打断睡眠的信号（`interruptible`） |
| `task/ops.rs` | `get_process_data/get_process_group` |
| `axhal::time` | `wall_time/epochoffset_nanos` |
| `time.rs` | `TimeValueLike` |
| `syscall/task/mod.rs` | 门面 |

## 5. 已知局限 / TODO

- 调度策略/参数是占位（`SCHED_RR`、20）。
- `sched_setaffinity` 只对当前线程生效（pid 忽略）。
- 无 `sched_getrlimit/sched_setrlimit`、`sched_rr_get_interval`。
- `PRIO_USER` 非 0 → `NoSuchProcess`（简化）。

## 6. 变更影响面

改本文件 → `axtask` 使用点、`task/signal.rs.md`、`time.rs.md`、`syscall/task/mod.rs.md`、`CONSTRAINTS.md` C24。
