# `kernel/src/syscall/net/opt.rs`

> 对应源码：`kernel/src/syscall/net/opt.rs`
> 所属子系统：socket 选项
> 依赖：`axnet::options::{Configurable, GetSocketOption, SetSocketOption}`、`linux_raw_sys::net::*`、`mm::{UserConstPtr, UserPtr}`、`time::TimeValueLike`
> 被依赖：`syscall/net/mod.rs`

## 1. 文件职责

实现 `getsockopt/setsockopt`：把 Linux 的 `(level, optname)` 分派到 `axnet` 的选项 API，并做类型转换。

## 2. 结构

```rust
const PROTO_TCP = IPPROTO_TCP;  const PROTO_IP = IPPROTO_IP;
mod conv {
    pub struct Int<T>;       // TryFrom<i32> + TryInto<i32>
    pub struct IntBool;      // i32 ↔ bool
    pub struct Duration;     // timeval ↔ Duration（TimeValueLike）
    pub struct Ucred;        // ucred ↔ UnixCredentials
}
macro_rules! call_dispatch { ... }   // 两层：匹配 (level, optname) → dispatch!(Which as Conv)
```

### 支持的选项

| level | optname | 转换 |
|---|---|---|
| `SOL_SOCKET` | `SO_REUSEADDR` | `IntBool` |
| `SOL_SOCKET` | `SO_ERROR` | `Error` |
| `SOL_SOCKET` | `SO_DONTROUTE` | `IntBool` |
| `SOL_SOCKET` | `SO_SNDBUF`/`SO_RCVBUF` | `Int<usize>` |
| `SOL_SOCKET` | `SO_KEEPALIVE` | `IntBool` |
| `SOL_SOCKET` | `SO_RCVTIMEO`/`SO_SNDTIMEO` | `Duration` |
| `SOL_SOCKET` | `SO_PASSCRED` | `IntBool` |
| `SOL_SOCKET` | `SO_PEERCRED` | `Ucred` |
| `PROTO_TCP` | `TCP_NODELAY` | `IntBool` |
| `PROTO_TCP` | `TCP_MAXSEG` | `Int<usize>` |
| `PROTO_TCP` | `TCP_INFO` | `get_tcp_info` 读取 TCP 连接快照，按 Linux `tcp_info` 字段偏移写回 |
| `PROTO_IP` | `IP_TTL` | `Int<u8>` |

其他 `(level, optname)` → `ENOPROTOOPT`。

## 3. 关键流程

- 除 `TCP_INFO` 外，`getsockopt` 沿用定长分派。`optlen = optlen.get_as_mut()?`；`get::<T>(optval, len)` 要求 `*len >= size_of::<T>()`，写回 `*len = size_of::<T>()`；`dispatch!` 宏分两种（直接传 `&mut T` / 先读 `val` 再转换）。
- `getsockopt(IPPROTO_TCP, TCP_INFO)` 读取一次连接快照，返回 Linux 结构中截至 `tcpi_total_retrans` 的 104 字节。写回的长度取输入长度与 104 的较小值，支持短缓冲区、未对齐缓冲区和零长度查询。
- 该分支通过 `VmPtr` 将长度读入内核，释放网络锁后先写回长度，再用 `vm_write_slice` 复制输出。这一顺序也适用于长度和结果地址重叠的调用。
- `setsockopt`：`get::<T>(optval, len)` 要求 `len == size_of::<T>()`（精确）；`sys_to_rust` 后 `set_option`。
- `Default::default()` 用于 `as $conv` 分支的中间值（`Option<T>` 类型推断）。

## 4. 不变量与约束

- **C6**：`optval` 经 `UserPtr`/`UserConstPtr`；`optlen` 必须可写。
- **C24** 要求定长读取检查 `*len >= size`，定长设置检查 `len == size`。`TCP_INFO` 按调用方提供的长度截断输出，并拒绝按有符号整数解释为负的长度。
- `ENOPROTOOPT` 用于未知选项（不是 `EINVAL`）；调用方（如 `ss`）依赖它判断"不支持"。
- `Duration` 转换用 `TimeValueLike`：`timeval` 的 `tv_usec` 越界会 `InvalidInput`。
- `Ucred` 的结构必须与 `linux_raw_sys::net::ucred` 一致。
- `TCP_INFO` 仅支持在 TCP 套接字上读取。UDP 和 Unix 套接字读取返回 `EOPNOTSUPP`。设置该只读选项时，TCP 和 UDP 返回 `ENOPROTOOPT`，Unix 套接字返回 `EOPNOTSUPP`。
- `Int<u8>` 的 `TryFrom<i32>` 会拒绝 >255（`IP_TTL` 合法范围 1..255）。

## 5. 与其他模块的关系

| 模块 | 关系 |
|---|---|
| `file/net.rs` | `Socket`/`nonblocking()` 用 `NonBlocking` 选项 |
| `syscall/net/socket.rs` | 创建 socket |
| `axnet::options` | `Get/SetSocketOption`、`Configurable` |
| `time.rs` | `TimeValueLike` |

## 6. 已知局限 / TODO

- 选项覆盖不全（无 `SO_BROADCAST/SO_LINGER/SO_REUSEPORT/SO_BINDTODEVICE/IP_MTU/IPV6_*`）。
- 定长 `getsockopt` 读缓冲区过短会返回 `InvalidInput`。
- `TCP_INFO` 提供 TCP 状态、发送 MSS、重传超时、已采样的平滑 RTT 与波动、启用拥塞控制时的窗口，以及累计重传段数。三个时间字段的单位为微秒。底层 RTT 估计按毫秒采样，尚未采样时 RTT 和波动均为零。
- 此版本对 104 字节前缀中尚未跟踪的统计项填零；未启用拥塞控制时窗口字段也为零。使用前缀之后的扩展字段前，调用方需要检查返回的 `optlen`。
- 无 `SO_DOMAIN/SO_TYPE/SO_PROTOCOL`。
- `call_dispatch!` 宏的两层展开较难维护。

## 7. 变更影响面

改本文件 → `file/net.rs.md`、`syscall/net/mod.rs.md`、`time.rs.md`、`CONSTRAINTS.md` C6/C24。
