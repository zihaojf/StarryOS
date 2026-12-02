# Frontier 修改记录

[本轮逐文件记录](#current-round) · [四环境得分](#round-scores) · [上一轮记录](#previous-round) · [早期提交索引](#earlier-rounds)

<a id="current-round"></a>

## 2026-12-02　内核清零、定时等待和 TCP 状态

对比上一版 Frontier（`cea4b70e`），可用本轮数据直接折算的小计从 **1458.83 到 1460.77（+1.94）**。按约定加上 LTP 的 1000 分，并对四项缺基准测试沿用历史线上分 177.78，本轮估计 **2638.55**。上次 netperf 的 glibc-la 未取得完整样本，这次补齐后多引用 5.46 分历史值。双架构各跑完 22 组，LoongArch 用时 23 分 54 秒，RISC-V 用时 24 分 06 秒。

### 进程创建为什么变快

在 LoongArch glibc 上对 100 次进程创建采样，发现内核最终链接的 `memset` 来自 lwext4 自带的 C 库。内核创建进程时需要清除内存，这个公共函数每次只写一个字节。在 QEMU 客体执行块的加权指令计数里，清零占 40.6%。改为对齐后按机器字写入，同样采样一共从 37,273,780 条指令降到 23,099,725 条，清零占比降到 4.3%。这些比例的分母是采样区间的客体内核指令。

比赛盘原版 `lat_proc` 使用和正式启动流程相同的原生 hello 程序。对照按旧、新、新、旧的顺序，各版本每格测六次。下表是旧版 → 仅修改清零后的中位耗时，单位为微秒。

| 环境 | fork 后退出 | fork 后 exec | fork 后运行 shell 命令 |
|---|---:|---:|---:|
| LoongArch glibc | 5,049 → 2,357 | 34,344 → 12,345 | 107,184 → 37,173 |
| RISC-V glibc | 2,878 → 1,598 | 32,433 → 13,901 | 87,432 → 30,502 |
| LoongArch musl | 2,697 → 1,232 | 2,455 → 2,261 | 76,698 → 28,182 |
| RISC-V musl | 1,746 → 948 | 2,861 → 2,924 | 48,505 → 19,403 |

四组 fork 后退出耗时下降 44%–54%。RISC-V musl 的 fork 后 exec 耗时上升 2.2%。两种目标架构分别用旧、新实现各做 43,392 次边界检查，核对写入内容、哨兵字节和返回指针。反汇编确认主体使用 RISC-V 的 `sd` 和 LoongArch 的 `st.d`。另试过省略尚未发布的子页表的 TLB 刷新，首次四环境对照有三组变慢，该试验留在独立构建中。

整轮比赛盘的四组 lmbench 共 144 个有效计分项，总分从 214.55 到 216.03（+1.48）。单独看四个 `fork+exit` 计分项，合计从 5.418 到 6.605（+1.187）。`fork+/bin/sh -c` 四项合计从 7.664 到 7.882（+0.218），已接近这四项合计 8 分的上限。进程启动时间成倍缩短时，整组 36 项里只有相关的几项会随之计分。

### 两处应用能观察到的修复

- **定时等待。** 旧内核将 glibc 的绝对到期时间当作相对时长。在两个架构上，独立回归都能复现 glibc 条件变量等到闹钟终止。最终整合内核在四环境各通过 10 项检查。原比赛盘 glibc 的静态、动态 `pthread_condattr_setclock` 和动态 `sem_init` 在两个架构均从超时恢复为 `Pass!`。LoongArch 的 glibc libctest 从 174/217 到 177/217，RISC-V 从 172/217 到 175/217。两边 musl 均为 217/217。平台仅对 musl 的 libctest 计分。[Linux futex 接口](https://man7.org/linux/man-pages/man2/FUTEX_WAIT_BITSET.2const.html)
- **TCP 统计。** 上轮 glibc 的 iperf 在普通回环连接打印 774,909,488 次重传。旧版 `TCP_INFO` 返回成功但长度为零，接收缓冲区保留原内容。新版在两架构都返回最多 104 字节，受控延迟链路各报告两次重传，抓包各有三个相同序号的 SYN。短缓冲区、错误地址、重叠指针和 UDP、Unix 套接字的错误码均有回归覆盖。尚未采集的统计量填零。

### 定时器分辨率与调度延迟

读取计数器时，五类时钟在 RISC-V 实测步长为 100 ns，在 LoongArch 为 10 ns。`clock_getres` 现报告对应值。过期的绝对睡眠和零时长相对睡眠不再需要登记等待者。两架构专项调用各快 37%–66%。在 2,000 次连续读数中用非零相邻差值的最大公约数核对时间步长。

用官方 cyclictest 交错运行两版，各覆盖 32 场。按本地 1 ms 最大延迟阈值，两版均为 0/32。两种 glibc 组合的场景最大值中位数变差，两种 musl 组合变好。比赛程序严格检查 1 ns，两个平台仍出现高精度定时器提示。这轮无法从该专项推导出稳定的 cyclictest 线上分差。

### 逐文件修改

| 文件 | 本次改动 |
|---|---|
| [kernel/src/syscall/sync/futex.rs](../kernel/src/syscall/sync/futex.rs) | 按命令解释等待时间。普通 WAIT 接收相对间隔。WAIT_BITSET 接收单调钟或实时时钟的绝对期限。零位掩码返回 EINVAL，已实现命令中仅 WAIT_BITSET 接受实时时钟标志。值已改变仍返回 EAGAIN。 |
| [kernel/src/task/futex.rs](../kernel/src/task/futex.rs) | 在等待队列中使用 timeout_at 接收已经换算的绝对期限。登记监听器和重读用户字仍在同一把队列锁内完成，线程排队所花的时间计入超时预算。 |
| [tests/futex_deadline.c](../tests/futex_deadline.c) | 分别检查相对、两种绝对时钟、非法时钟标志、已过期时字值匹配和不匹配、两种零掩码，以及 pthread 条件变量和 POSIX 信号量的定时等待。闹钟限制旧版上的等待时间。 |
| [kernel/src/syscall/task/schedule.rs](../kernel/src/syscall/task/schedule.rs) | 零时长请求和已过的绝对期限可立即完成。相对请求先确定期限，提前被信号打断才写回剩余时间。CLOCK_BOOTTIME 支持两种睡眠方式。 |
| [kernel/src/syscall/time.rs](../kernel/src/syscall/time.rs) | clock_getres 从目标平台计数器的一次 tick 换算分辨率。应用现在能区分 RISC-V 的 100 ns 和 LoongArch 的 10 ns。 |
| [tests/sleep_deadline.c](../tests/sleep_deadline.c) | 检查五种时钟读数的步长、绝对与相对期限、信号打断和剩余时间写回，并对空等待路径进行批量计时。 |
| [kernel/src/syscall/net/opt.rs](../kernel/src/syscall/net/opt.rs) | 单独处理 TCP_INFO。按调用方缓冲区长度复制最多 104 字节的 Linux ABI 前缀，并写回实际长度。使用用户内存接口分次读写，支持短缓冲区、零长度和未对齐的字节输出。 |
| [vendor/axnet-ng-0.3.0-preview.2/src/options.rs](../vendor/axnet-ng-0.3.0-preview.2/src/options.rs) | 移除没有数据的 TCP_INFO 通用选项，将传输层统计类型提供给系统调用层。 |
| [vendor/axnet-ng-0.3.0-preview.2/src/tcp.rs](../vendor/axnet-ng-0.3.0-preview.2/src/tcp.rs) | 按当前套接字读取一次连接快照。监听套接字单独报告 LISTEN，避免拿来电连接的状态当监听器状态。 |
| [vendor/starry-smoltcp-0.12.1-preview.1/src/socket/tcp.rs](../vendor/starry-smoltcp-0.12.1-preview.1/src/socket/tcp.rs) | 从连接自身取得状态、MSS、RTO、已有的 RTT 样本及可用的拥塞窗口。实际发出重复序号范围的 TCP 段才计重传，复用连接前清零。 |
| [tests/tcp_info.c](../tests/tcp_info.c) | 覆盖关闭、监听、已连接三种状态，以及截断、零长度、错误地址、重叠指针和连接重用。另有可选的受控网络延时回归，用抓包核对重传数。 |
| [vendor/lwext4_rust-0.2.0/c/lwext4/src/ulibc.c](../vendor/lwext4_rust-0.2.0/c/lwext4/src/ulibc.c) | 优化最终链接进内核的弱符号 memset。处理完未对齐的起始字节后，主体每轮写四个对齐机器字，最后写剩余字节。零长度提前返回，填充值取低八位，避免编译器将循环改写为递归调用。 |
| [tests/memset_bounds.c](../tests/memset_bounds.c) | 直接编译仓库中的 ulibc.c 并重命名待测符号。用保护页检查短写、跨页写、返回地址、不同对齐以及负值和高位截断。文件头给出两种架构的构建方式。 |
| [docs/design/kernel/src/syscall/time.rs.md](../docs/design/kernel/src/syscall/time.rs.md) | 更新对应源码的接口契约、边界与控制流程。对应实现为 `kernel/src/syscall/time.rs`。 |
| [vendor/starry-smoltcp-0.12.1-preview.1/cargo-checksum.json](../vendor/starry-smoltcp-0.12.1-preview.1/cargo-checksum.json) | 同步离线依赖 starry-smoltcp-0.12.1-preview.1 的 `src/socket/tcp.rs` 的 SHA-256。 |
| [docs/design/kernel/src/syscall/task/schedule.rs.md](../docs/design/kernel/src/syscall/task/schedule.rs.md) | 更新对应源码的接口契约、边界与控制流程。对应实现为 `kernel/src/syscall/task/schedule.rs`。 |
| [docs/design/kernel/src/syscall/net/opt.rs.md](../docs/design/kernel/src/syscall/net/opt.rs.md) | 更新对应源码的接口契约、边界与控制流程。对应实现为 `kernel/src/syscall/net/opt.rs`。 |
| [docs/design/kernel/src/task/futex.rs.md](../docs/design/kernel/src/task/futex.rs.md) | 更新对应源码的接口契约、边界与控制流程。对应实现为 `kernel/src/task/futex.rs`。 |
| [vendor/axnet-ng-0.3.0-preview.2/.cargo-checksum.json](../vendor/axnet-ng-0.3.0-preview.2/.cargo-checksum.json) | 同步离线依赖 axnet-ng-0.3.0-preview.2 的 `src/options.rs`、`src/tcp.rs` 的 SHA-256。 |
| [docs/design/kernel/src/syscall/sync/futex.rs.md](../docs/design/kernel/src/syscall/sync/futex.rs.md) | 更新对应源码的接口契约、边界与控制流程。对应实现为 `kernel/src/syscall/sync/futex.rs`。 |
| [vendor/lwext4_rust-0.2.0/cargo-checksum.json](../vendor/lwext4_rust-0.2.0/cargo-checksum.json) | 同步离线依赖 lwext4_rust-0.2.0 的 `c/lwext4/src/ulibc.c` 的 SHA-256。 |
| [vendor/lwext4_rust-0.2.0/.cargo-checksum.json](../vendor/lwext4_rust-0.2.0/.cargo-checksum.json) | 同步离线依赖 lwext4_rust-0.2.0 的 `c/lwext4/src/ulibc.c` 的 SHA-256。 |
| [vendor/starry-smoltcp-0.12.1-preview.1/.cargo-checksum.json](../vendor/starry-smoltcp-0.12.1-preview.1/.cargo-checksum.json) | 同步离线依赖 starry-smoltcp-0.12.1-preview.1 的 `src/socket/tcp.rs` 的 SHA-256。 |
| [vendor/axnet-ng-0.3.0-preview.2/cargo-checksum.json](../vendor/axnet-ng-0.3.0-preview.2/cargo-checksum.json) | 同步离线依赖 axnet-ng-0.3.0-preview.2 的 `src/options.rs`、`src/tcp.rs` 的 SHA-256。 |

<a id="round-scores"></a>

### 两架构整轮验证

| 组成 | 上轮已发布版 | 本轮发布版 | 净增量 |
|---|---|---|---|
| 本地可折算小计（含功能项） | 1458.83 | 1460.77 | +1.94 |
| 历史参考项小计 | 172.32 | 177.78 | +5.46 |
| LTP 对总分的贡献 | 1000 | 1000 | +0.00 |
| **区域赛口径估计总分** | 未齐 | 2638.55 | 未齐 |

**候选版本四环境得分**

| 测试 | glibc-la | glibc-rv | musl-la | musl-rv | 合计 |
|---|---|---|---|---|---|
| basic | 102 | 102 | 102 | 102 | 408 |
| busybox | 54 | 54 | 54 | 54 | 216 |
| cyclictest | ~4 | ~4.77 | ~4 | ~4 | ~16.77 |
| iozone | 37.91 | 37.41 | 37.95 | 37.47 | 150.74 |
| iperf | ~6 | ~6 | ~6 | ~6 | ~24 |
| libcbench | ~30.19 | ~28.83 | ~28.97 | ~27 | ~114.99 |
| libctest | — | — | 217 | 217 | 434 |
| lmbench | 54.16 | 53.71 | 54.41 | 53.76 | 216.03 |
| ltp | 未跑 | 未跑 | 未跑 | 未跑 | 1000（假定） |
| lua | 9 | 9 | 9 | 9 | 36 |
| netperf | ~5.46 | ~5.76 | ~5 | ~5.80 | ~22.03 |

带 ~ 的数值引用历史线上成绩。cyclictest、iperf、libcbench 和 netperf 缺少完整的平台性能基准，因此这些行的变化无法计入本轮净增量。分差按未舍入的数值计算，表内显示至小数点后两位。

按约定跳过 LTP，1000 分只计入整轮估算。四列均无本轮通过数。

上轮已发布版本缺少可折算结果的格为 netperf/glibc-la。

**本地原始计数（基线 → 候选）**

| 指标 | glibc-la | glibc-rv | musl-la | musl-rv |
|---|---|---|---|---|
| libcbench（有耗时输出的项目） | 27 → 27 | 27 → 27 | 27 → 27 | 27 → 27 |
| netperf（成功用例） | 4 → 5 | 5 → 5 | 5 → 5 | 5 → 5 |
| iperf（成功用例） | 6 → 6 | 6 → 6 | 6 → 6 | 6 → 6 |
| cyclictest（达到本地延迟阈值的用例） | 0 → 0 | 0 → 0 | 0 → 1 | 0 → 1 |
| libctest（本地通过数） | 174 → 177 | 172 → 175 | 217 → 217 | 217 → 217 |
| unixbench（具名指标输出数） | 27 → 27 | 27 → 27 | 27 → 27 | 27 → 27 |

原始计数反映用例覆盖或本地达标情况。glibc 的 libctest 和整个 UnixBench 仅作本地核验。

**整轮耗时与串口**

| 版本 | 架构 | QEMU 实耗 | 完整结束的测试组 | 脚本退出码 |
|---|---|---|---|---|
| 基线 | LoongArch | 25 分 01 秒 | 22 | 全为 0 |
| 基线 | RISC-V | 27 分 02 秒 | 22 | 全为 0 |
| 候选 | LoongArch | 23 分 54 秒 | 22 | 全为 0 |
| 候选 | RISC-V | 24 分 06 秒 | 22 | 全为 0 |

每个架构独立计时。两轮四份原始串口均有结束标记，QEMU 成功退出，未见内核 panic、看门狗超时或 QEMU 被信号终止。

| 环境（基线 → 候选） | libctest 的 FAIL 行 | 其中子用例超时 | cyclictest 高精度定时器警告次数 |
|---|---|---|---|
| glibc-la | 43 → 40 | 5 → 2 | 4 → 4 |
| glibc-rv | 45 → 42 | 5 → 2 | 4 → 4 |
| musl-la | 0 → 0 | 0 → 0 | 4 → 4 |
| musl-rv | 0 → 0 | 0 → 0 | 4 → 4 |

| 版本 | 环境 | UnixBench 具名指标 | 脚本实耗 | 退出码 | sort.src 打开失败次数 | 其他异常行¹ | 缺少指标 |
|---|---|---|---|---|---|---|---|
| 基线 | glibc-la | 27/27 | 8 分 15 秒 | 0 | 128 | 0 | — |
| 基线 | musl-la | 27/27 | 8 分 10 秒 | 0 | 199 | 0 | — |
| 基线 | glibc-rv | 27/27 | 8 分 10 秒 | 0 | 133 | 0 | — |
| 基线 | musl-rv | 27/27 | 8 分 06 秒 | 0 | 252 | 0 | — |
| 候选 | glibc-la | 27/27 | 8 分 04 秒 | 0 | 335 | 0 | — |
| 候选 | musl-la | 27/27 | 8 分 02 秒 | 0 | 515 | 0 | — |
| 候选 | glibc-rv | 27/27 | 8 分 05 秒 | 0 | 361 | 0 | — |
| 候选 | musl-rv | 27/27 | 8 分 01 秒 | 0 | 594 | 0 | — |

UnixBench 每组期望 27 种数值输出。脚本退出和指标输出完整也可能伴随内部错误。其中 SHELL1、SHELL8、SHELL16 运行的 tst.sh 如无法打开 sort.src，其吞吐结果应剔除。¹ 在 UnixBench 组内逐行匹配错误、超时、拒绝访问和故障等关键字，与 sort.src 行分开统计。

本地共配置 12 个测试大项。跳过 LTP 后，每个架构运行 11 项 × 2 种 libc，共 22 组。QEMU 每架构时限 3600 秒，UnixBench 每种 libc 的客户机脚本时限 600 秒。

### 整轮读数说明

两种架构各开一台独立 QEMU，RISC-V 固定在宿主 CPU 2，LoongArch 固定在 CPU 4。上一轮同样使用这两个核。上轮 LoongArch glibc 的 netperf 完成 4/5，本轮完成 5/5。单轮结果只能确认本次运行成功，服务刚启动时偶发首项失败的原因尚未证实。

下面是串口里可以直接读出的部分网络数据，列内为上轮 → 本轮。收发双方均在客户机内。平台这几项的当前性能加分还缺对应基准。

| 指标 | glibc-la | glibc-rv | musl-la | musl-rv |
|---|---:|---:|---:|---:|
| iperf BASIC_TCP 发送吞吐量（Mbit/s） | 578 → 407 | 858 → 881 | 849 → 812 | 862 → 881 |
| netperf TCP_STREAM（Mbit/s） | 247.10 → 250.53 | 238.78 → 237.44 | 284.39 → 269.77 | 214.96 → 257.06 |
| netperf TCP_RR（事务/s） | 4,699 → 4,370 | 2,880 → 2,289 | 3,662 → 4,584 | 2,976 → 3,072 |

对 LoongArch glibc 的 BASIC_TCP 再做了八次固定宿主核的交错启动。每次先运行随盘的 BASIC_UDP，然后执行四次原 BASIC_TCP 命令。旧版与整合内核各有 16 个发送端结果，中位数 872.5 → 854.0 Mbit/s（−2.1%）。每次开机的首次测试为 872.5 → 826.5（−5.3%），同次开机后续测试为 870.5 → 858.0（−1.4%）。专项仍观察到小幅下降，整轮那一次约 30% 的降幅未能复现。

另做了两组独立对照，每组内按旧、新、新、旧启动。仅修改 TCP_INFO 时发送中位数为 889.5 → 902 Mbit/s，仅修改清零时为 915 → 905.5 Mbit/s。清零组排除每次首次测量后，两版均为 905.5 Mbit/s。两组样本区间重叠，目前无法将整轮降幅定位到其中一处。

RISC-V 和 LoongArch 均通过 `make all` 与 `make check`。五个修改的内核 Rust 文件通过项目 rustfmt 检查。最终内核在各自架构再次执行内存边界、futex 期限、五类时钟、TCP 状态和受控重传回归。

<a id="previous-round"></a>

## 2026-12-02　TCP 短连接和 LoongArch 进程切换

本轮以 `9da09950` 为基线，发布源码为 `b3161397`。短连接反复申请和清零收发缓冲，开销发生在每次建连和拆连。LoongArch 的另一处开销发生在进程切换后，多个进程访问同一份内核页表，却要为各自的地址空间重新填充相同的 TLB 条目。排查中还修正了一个导致内核页表根可能被写错的寄存器约束。[TCP 短连接 d22dabe4](https://github.com/zihaojf/StarryOS/commit/d22dabe4) · [CSR 寄存器 5879db18](https://github.com/zihaojf/StarryOS/commit/5879db18) · [页表与回归 b3161397](https://github.com/zihaojf/StarryOS/commit/b3161397)

### TCP 短连接逐文件记录

| 文件 | 改了什么 | 为什么这样改、如何验证 |
|---|---|---|
| [axnet-ng/src/tcp.rs](../vendor/axnet-ng-0.3.0-preview.2/src/tcp.rs) | `new_tcp_socket` 优先取一对已经清空的收发缓冲，未命中时各分配 64 KiB。`remove_tcp_socket` 先从 `SOCKET_SET` 取走整个连接，再取出空缓冲归还。`TcpSocket::drop` 仍执行关闭和协议栈轮询。 | 全局最多保留两对，合计 256 KiB。并发连接多于两对时按需分配。取缓冲时先释放缓存锁再分配，回收时先释放 socket 集合锁再接触缓存。空 socket 的创建加关闭与真正握手的短连接分别测量。 |
| [axnet-ng/src/listen_table.rs](../vendor/axnet-ng-0.3.0-preview.2/src/listen_table.rs) | 到达监听端口的 SYN 也走 `new_tcp_socket`。`accept` 从队列取走 handle 后释放队列锁，已重置的连接交给 `remove_tcp_socket` 回收。`unlisten` 先摘除监听项，随后析构等待队列中的连接。 | 客户端、服务端都能复用缓冲。已从等待队列摘下的重置连接有明确的回收者，释放缓冲时缩短了监听队列锁的占用时间。验证覆盖正常接入、带未读数据关闭、半关闭和 EOF。 |
| [starry-smoltcp/src/socket/tcp.rs](../vendor/starry-smoltcp-0.12.1-preview.1/src/socket/tcp.rs) | 新增 `Socket::into_empty_buffers(self)`，消费旧连接，对接收环和发送环分别调用 `clear()` 后交还存储。新连接仍经 `Socket::new` 初始化。 | 清空环的读位置和有效长度。连接序号、FIN 状态、重组状态、选项、计时器和唤醒器随旧连接销毁。回归检查新连接在对端发数据前读到 `EAGAIN`，收到的数据属于当前连接，`TCP_NODELAY` 回到默认值。 |
| [tests/tcp_buffer_reuse.c](../tests/tcp_buffer_reuse.c) | 新增用户态回归。先做五组各 400 次空 socket 创建和关闭，再建立 160 条真实回环连接。偶数轮发送完整数据并半关闭，奇数轮仅读走 7 字节就关闭。 | 检查本轮的 1024 字节、半关闭后的 EOF 和下轮的初始选项，覆盖旧数据残留和状态跨连接的风险。退出状态为 0 且输出 `PASS fresh TCP state and unread stream isolation` 表示完成。 |

四种环境运行镜像自带的 `netperf TCP_CRR`，一次事务包含建连、请求、响应和拆连，单位为事务/秒。对照按基线、候选、候选、基线的顺序启动，每版本两次取均值。第一轮基线与编译重叠，LoongArch 第一轮与后三轮的宿主绑核不同，故另列缩短监听锁范围后的最终网络版本专项实测。

| TCP_CRR | glibc-la | glibc-rv | musl-la | musl-rv |
|---|---:|---:|---:|---:|
| 基线，两次均值 | 723.84 | 648.86 | 831.61 | 782.08 |
| 缓冲复用，两次均值 | 1472.30 | 1405.49 | 1293.97 | 1130.97 |
| 最终网络版本，单轮 | 1520.77 | 1347.14 | 1413.56 | 1318.82 |
| 整轮基线，单轮 | 915.55 | 820.15 | 887.10 | 780.28 |
| 整轮发布版，单轮 | 1396.57 | 1066.40 | 1387.71 | 1183.33 |

整轮中四个环境的同项吞吐依次增加 52.5%、30.0%、56.4%、51.7%。两个版本各使用每台 1 个 vCPU 的镜像快照。基线 RISC‑V/LoongArch 绑宿主逻辑核 12/14，发布版绑 2/4，均在同一台宿主上。整轮只有一对样本，专项交错复测给出了第二组对照。

RISC‑V 空 socket 创建和关闭的中位耗时从 170.10 降至 10.18 µs，LoongArch 从 193.51 降至 10.67 µs。已建立的长连接不会反复创建缓冲。单独固定核运行 RISC‑V musl 的 64 字节 `TCP_RR`，每次开机先预热，再取三次 3 秒测量，两版本各六个样本的中位数为 2939.39 和 2902.73 事务/秒（−1.25%）。短连接收益不能外推到整组网络分。

合并后的发布内核每架构另启动三次 QEMU。两边均通过连续 160 条连接的复用回归、回环 TCP/UDP、宿主双向各 196686 字节的 TCP 回包、非阻塞和限时部分写，以及延迟到包唤醒。

### LoongArch 地址转换逐文件记录

| 文件 | 改了什么 | 为什么这样改、如何验证 |
|---|---|---|
| [axcpu/src/loongarch64/trap.S](../vendor/axcpu-0.3.0-preview.8/src/loongarch64/trap.S) | 在 `handle_tlb_refill` 填写 TLB 前读取出错地址 `TLBRBADV`。对使用共享内核根 `PGDH` 的高半区，将成对的 `TLBRELO0/1` 全局位均置一。低半区用户地址仍用当前进程的 ASID 标记。 | 切换进程后仍可命中相同的内核翻译。只改全局位，权限和有效位继续来自原页表。用多进程同址不同数据、写时复制和地址复用验证隔离。 |
| [axcpu/src/loongarch64/asm.rs](../vendor/axcpu-0.3.0-preview.8/src/loongarch64/asm.rs) | CPU 层 `flush_tlb(Some(va))` 在尚未启用用户 ASID 时，改用 `dbar 0` 后接 `invtlb 0x06`，覆盖该虚拟地址的全局翻译和 ASID 0 翻译。 | 旧的 `0x05` 只清掉匹配 ASID 的非全局条目。独立诊断内核在启用 ASID 前后，各将同一内核虚拟地址在两张不同物理页之间映射四次，每次都读回预期字节。 |
| [page_table_multiarch/src/arch/loongarch64.rs](../vendor/page_table_multiarch-0.6.1/src/arch/loongarch64.rs) | 页表操作走的 `LA64MetaData::flush_tlb` 同步更新无用户 ASID 时的单地址失效指令。已启用 ASID 的用户页按所属页表清理，高半区更新沿用全刷。 | 映射、解除映射可从页表库发起，也可由 CPU 层发起，两条入口都要覆盖新全局条目。复核了内核页表根切换调用点后的全刷。运行时专项直接覆盖高半区单地址改映。 |
| [loongArch64/src/register/macros.rs](../vendor/loongArch64-0.2.5/src/register/macros.rs) | 将 `write_csr_loong!` 中 `CSRWR` 的通用寄存器操作数从 `in(reg)` 改为 `inout(reg) ... => _`。`CSRWR` 写入新值时还会把旧 CSR 值写回同一个通用寄存器，原约束让编译器误以为输入值仍在。 | 原基线和仅启用全局 TLB 的版本均可复现。来回切换两张内核页表时，其中一次应读 `0x92` 却读到旧页的 `0x31`。修正约束后，启用 ASID 前后各完成三轮切换，全部读回正确字节。 |
| [tests/loongarch/kernel_tlb.rs](../tests/loongarch/kernel_tlb.rs) | 新增只在独立诊断构建中引入的内核态回归。先在同一页表把虚拟地址交替映射到 A/B 页，再让两张内核页表把同一虚拟地址映射到各自的物理页，切换根、刷新并读回。文件头给出接入步骤。 | 分别验证页内改映和整张根表切换。启用 ASID 前后均须输出 `PGDH_ROOT_SWITCH_OK` 和 `PGDH_REMAP_OK`。正式启动脚本照常运行比赛程序。 |

专项固定宿主核，旧版和新版交错各四轮。下表为两版本各自的中位数，单位 µs/次，数值越小越好。每一列是参与管道接力的进程数。

| 环境 | 8 个进程 | 16 个进程 | 24 个进程 | 32 个进程 |
|---|---:|---:|---:|---:|
| LoongArch glibc | 45.56 → 24.66 | 73.61 → 37.03 | 76.99 → 37.33 | 80.27 → 39.54 |
| LoongArch musl | 45.44 → 30.77 | 78.35 → 34.50 | 82.26 → 37.98 | 84.06 → 43.42 |

按区域赛基准，这八格在只改 TLB 的专项中合计从 8.00 到 9.44。最终发布内核加上 CSR 修复后，在同一宿主核重跑两次分别得 9.90 和 9.81 分。16 个单次读数有 15 个好于相应的旧版中位数。glibc 32 进程两次读数为 37.66 和 112.55 µs，说明单项仍有较大波动。只改 TLB 时另跑一次完整 LoongArch lmbench，两种 libc 合计 105.31 → 105.44。八格专项增量不能直接加进整组总分。

发布内核使用仓库已有的地址空间回归和文件增长回归，并检查稀疏映射 fork。覆盖两轮各 144 个子进程、父子私有页隔离、`mprotect`、同址解除后重映及关机后的文件系统检查。[地址空间回归](../tests/lmbench_address_space.c) · [文件增长回归](../tests/lmbench_file_growth.c) · [LoongArch 架构手册](https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#_invtlb)

### 离线源码校验

`make prepare` 会用各 crate 的可见清单恢复隐藏清单。以下两份清单均只更新表中源码的 SHA-256，构建时验证与实测源码一致。

| 离线依赖 | 同步的文件 | 摘要对应源码 |
|---|---|---|
| axnet-ng | [cargo-checksum.json](../vendor/axnet-ng-0.3.0-preview.2/cargo-checksum.json)、[.cargo-checksum.json](../vendor/axnet-ng-0.3.0-preview.2/.cargo-checksum.json) | `src/tcp.rs`、`src/listen_table.rs` |
| starry-smoltcp | [cargo-checksum.json](../vendor/starry-smoltcp-0.12.1-preview.1/cargo-checksum.json)、[.cargo-checksum.json](../vendor/starry-smoltcp-0.12.1-preview.1/.cargo-checksum.json) | `src/socket/tcp.rs` |
| axcpu | [cargo-checksum.json](../vendor/axcpu-0.3.0-preview.8/cargo-checksum.json)、[.cargo-checksum.json](../vendor/axcpu-0.3.0-preview.8/.cargo-checksum.json) | `src/loongarch64/trap.S`、`src/loongarch64/asm.rs` |
| page_table_multiarch | [cargo-checksum.json](../vendor/page_table_multiarch-0.6.1/cargo-checksum.json)、[.cargo-checksum.json](../vendor/page_table_multiarch-0.6.1/.cargo-checksum.json) | `src/arch/loongarch64.rs` |
| loongArch64 | [cargo-checksum.json](../vendor/loongArch64-0.2.5/cargo-checksum.json)、[.cargo-checksum.json](../vendor/loongArch64-0.2.5/.cargo-checksum.json) | `src/register/macros.rs` |

<a id="round4-scores"></a>

### 整轮结果

使用仓库指定的 Rust `nightly-2025-05-20` 离线运行 `make all` 和 `make check`，两架构均通过。RISC‑V 发布 ELF 的 SHA-256 为 `af3d0ca16cd4cbb06dcd4f1ac0730faa63b5a0f8451315a4bba12f696e1700c6`，LoongArch 为 `cb7d9d60950242607aac84f4698168940ff61e25368f7cbce146a7d5dcf28014`。本地评分器在临时内核副本中选择全部非 LTP 测试，每台使用独立的竞赛盘快照。

| 组成 | 同轮基线 | 本轮候选 | 净增量 |
|---|---|---|---|
| 本地可折算小计（含功能项） | 1454.89 | 1458.83 | +3.94 |
| 历史参考项小计 | 177.78 | 172.32 | -5.46 |
| LTP 对总分的贡献 | 1000 | 1000 | +0.00 |
| **区域赛口径估计总分** | 2632.67 | 未齐 | 未齐 |

**候选版本四环境得分**

| 测试 | glibc-la | glibc-rv | musl-la | musl-rv | 合计 |
|---|---|---|---|---|---|
| basic | 102 | 102 | 102 | 102 | 408 |
| busybox | 54 | 54 | 54 | 54 | 216 |
| cyclictest | ~4 | ~4.77 | ~4 | ~4 | ~16.77 |
| iozone | 37.87 | 37.02 | 37.90 | 37.48 | 150.28 |
| iperf | ~6 | ~6 | ~6 | ~6 | ~24 |
| libcbench | ~30.19 | ~28.83 | ~28.97 | ~27 | ~114.99 |
| libctest | — | — | 217 | 217 | 434 |
| lmbench | 53.54 | 53.12 | 54.31 | 53.58 | 214.55 |
| ltp | 未跑 | 未跑 | 未跑 | 未跑 | 1000（假定） |
| lua | 9 | 9 | 9 | 9 | 36 |
| netperf | 缺基准 | ~5.76 | ~5 | ~5.80 | 未齐 |

带 ~ 的数值引用历史线上成绩。当前四组缺少完整的平台性能基准，因此这些行的变化无法计入本轮净增量。分差按未舍入的数值计算，表内显示至小数点后两位。

按约定跳过 LTP，1000 分只计入整轮估算。四列均无本轮通过数。

本轮尚待取得区域赛结果的格为 netperf/glibc-la。

**本地原始计数（基线 → 候选）**

| 指标 | glibc-la | glibc-rv | musl-la | musl-rv |
|---|---|---|---|---|
| libcbench（有耗时输出的项目） | 27 → 27 | 27 → 27 | 27 → 27 | 27 → 27 |
| netperf（成功用例） | 5 → 4 | 5 → 5 | 5 → 5 | 5 → 5 |
| iperf（成功用例） | 6 → 6 | 6 → 6 | 6 → 6 | 6 → 6 |
| cyclictest（达到本地延迟阈值的用例） | 0 → 0 | 0 → 0 | 0 → 0 | 0 → 0 |
| libctest（本地通过数） | 174 → 174 | 172 → 172 | 217 → 217 | 217 → 217 |
| unixbench（具名指标输出数） | 27 → 27 | 27 → 27 | 27 → 27 | 27 → 27 |

原始计数反映用例覆盖或本地达标情况。glibc 的 libctest 和整个 UnixBench 仅作本地核验。

**整轮耗时与串口**

| 版本 | 架构 | QEMU 实耗 | 完整结束的测试组 | 脚本退出码 |
|---|---|---|---|---|
| 基线 | LoongArch | 26 分 32 秒 | 22 | 全为 0 |
| 基线 | RISC-V | 24 分 44 秒 | 22 | 全为 0 |
| 候选 | LoongArch | 25 分 01 秒 | 22 | 全为 0 |
| 候选 | RISC-V | 27 分 02 秒 | 22 | 全为 0 |

每个架构独立计时。两轮四份原始串口均有结束标记，QEMU 成功退出，未见内核 panic、看门狗超时或 QEMU 被信号终止。

| 环境（基线 → 候选） | libctest 的 FAIL 行 | 其中子用例超时 | cyclictest 高精度定时器警告次数 |
|---|---|---|---|
| glibc-la | 43 → 43 | 6 → 5 | 4 → 4 |
| glibc-rv | 45 → 45 | 5 → 5 | 4 → 4 |
| musl-la | 0 → 0 | 0 → 0 | 4 → 4 |
| musl-rv | 0 → 0 | 0 → 0 | 4 → 4 |

| 版本 | 环境 | UnixBench 具名指标 | 脚本实耗 | 退出码 | sort.src 打开失败次数 | 其他异常行¹ | 缺少指标 |
|---|---|---|---|---|---|---|---|
| 基线 | glibc-la | 27/27 | 8 分 18 秒 | 0 | 84 | 0 | — |
| 基线 | musl-la | 27/27 | 8 分 07 秒 | 0 | 156 | 0 | — |
| 基线 | glibc-rv | 27/27 | 8 分 21 秒 | 0 | 118 | 0 | — |
| 基线 | musl-rv | 27/27 | 8 分 08 秒 | 0 | 196 | 0 | — |
| 候选 | glibc-la | 27/27 | 8 分 15 秒 | 0 | 128 | 0 | — |
| 候选 | musl-la | 27/27 | 8 分 10 秒 | 0 | 199 | 0 | — |
| 候选 | glibc-rv | 27/27 | 8 分 10 秒 | 0 | 133 | 0 | — |
| 候选 | musl-rv | 27/27 | 8 分 06 秒 | 0 | 252 | 0 | — |

UnixBench 每组期望 27 种数值输出。脚本退出和指标输出完整也可能伴随内部错误。其中 SHELL1、SHELL8、SHELL16 运行的 tst.sh 如无法打开 sort.src，其吞吐结果应剔除。¹ 在 UnixBench 组内逐行匹配错误、超时、拒绝访问和故障等关键字，与 sort.src 行分开统计。

本地共配置 12 个测试大项。跳过 LTP 后，每个架构运行 11 项 × 2 种 libc，共 22 组。QEMU 每架构时限 3600 秒，UnixBench 每种 libc 的客户机脚本时限 600 秒。

LoongArch glibc 首个 `netperf UDP_STREAM` 在建立到 127.0.0.1:12865 的 TCP 控制连接时失败，未进入 UDP 吞吐测量。紧接着串口打印服务启动，后四项成功。竞赛盘中的脚本把 `netserver` 放到后台，随后立即启动第一个客户端，中间没有等待端口就绪。整轮如实记为该格 4/5。评分器只对用例齐全的环境引用该项历史分，因此将这格留空。四个环境的 `TCP_CRR` 均实际完成。

在同一 LoongArch 竞赛盘上单独重跑原始 netperf 脚本，基线和发布版各独立启动三次。两个版本都是每次 glibc 5/5、musl 5/5，各累计 30/30。整轮失败与客户端抢在服务就绪前运行的解释吻合。六次专项没有重现，尚不能据此估算发生概率。计分表保留原整轮数据。

按本轮实测可以折算 1458.83 分，再计约定的 LTP 1000 分和其余可引用的历史成绩 172.32 分，得到 **2631.15 + 本轮 glibc-la 的 netperf 分**。若单独假设这一格仍等于之前线上 5.46 分，则对照值为 **2636.61**。该条件值单列，正式整轮表保留缺项。`+3.94` 衡量的是本地可折算项目与同日基线的差额。

整轮 lmbench 的增量主要来自 LoongArch，glibc 增加 1.07 分，musl 增加 1.39 分。RISC‑V 两格分别变化 −0.15 和 −0.10 分。将四环境各自的子项分差相加，8、16、24、32 进程接力分别贡献约 +0.78、+0.38、+0.29、+0.48 分，合计约 +1.93 分。这与固定核专项看到的改善方向一致。

iozone 四格合计从 148.55 到 150.28 分，其中 `pwritev/preadv` 的四进程初始写入子项贡献约 +1.25 分。本轮源码集中在 TCP 和 LoongArch 地址转换，且两次整轮没有绑定相同宿主核，因此没有把 iozone 的单轮差额归因为文件系统优化。

LoongArch glibc 的 `pthread_robust_detach` 两版都失败，在这对日志里从超时变成 `SIGABRT`。其余已记录的 glibc 失败名和失败类型相同。两组 musl-libctest 均跑出 217 项通过。

只读核对两张原始竞赛盘，`/glibc/sort.src` 和 `/musl/sort.src` 在两张盘里都缺失。UnixBench 的 `multi.sh` 会把 `./sort.src` 作为参数传给 `tst.sh`，因此三个 SHELL 子项虽然打印了数值，排序工作负载却缺了输入。这个现象在基线就存在。

使用队伍当前的本地评分器复跑时，先在 StarryOS 仓库离线执行 `make all`，再进入旁边的 `starry-eval` 目录执行以下命令。默认运行两架构的全部非 LTP 测试，四列合并表随第二个架构的报告输出。该参考文件来自此前线上 21095 个 LTP 通过子项的那次评测。

```bash
python3 -u starry_eval.py run --arch all --timeout 3600 --strict --format md \
  --regional-reference regional_reference_21095.json
```

### 排查后舍弃的改动及本地评分说明

- 试过让通用阻塞 I/O 减少一次轮询。固定核交错复测中，RISC‑V musl 的单流 TCP 正向和反向吞吐分别降到原来的 64.7% 和 68.3%，因此保留原有阻塞路径。
- LoongArch 试过增加 ASID 缓存相联度。32 进程接力时两个版本的标签未命中次数都约为 57。这项改动没有解释切换开销，发布版本保留原有标签分配方案。
- 竞赛 `libcbench` 中两个串行线程创建子项在 RISC‑V 二进制里各循环 2500 次，在 LoongArch 二进制里各循环 10 次，glibc 和 musl 一致。独立程序统一为 2500 个实际运行的线程、1 MiB 栈后，RISC‑V/LoongArch 的 glibc 用时 863/594 ms，musl 为 551/560 ms。跨架构整项耗时需先校对工作量。
- 在独立的本地评分器中，`starry_eval/scoring/network.py` 读取 iperf 并行流的 `[SUM]` 汇总行。`tests/test_parsers.py` 新增发送端、接收端和重传数回归，防止误取第一条流的带宽。这个修正影响本地报告的原始吞吐。线上性能基准仍缺少四组，估分表会逐项标出历史引用。

OpenAI Codex 协助实现、复核源码与离线校验、运行双架构回归和整理本记录。

<a id="round3"></a>

## 2026-12-02　线程唤醒、稀疏内存与 RISC-V 网卡

### 上轮逐文件变更

上轮的三项内核修改位于 `0f7d3e12..58c666cc`，双架构整轮测试使用 `58c666cc`。随后由 `9da09950` 记录结果并更新设计文档。

#### 私有 futex 的归属和空唤醒（`9946e647`）

原先，系统调用即使带 `FUTEX_PRIVATE_FLAG` 也先查地址映射，并且每次执行 WAKE 都会主动交出 CPU。父子进程共享虚拟地址空间时，创建进程的代码还会给子进程新建一张私有等待表。这次修改把等待表的归属、查找键和唤醒策略一起对齐。

| 文件 | 函数或类型 | 具体变更及影响 |
|---|---|---|
| [kernel/src/syscall/sync/futex.rs](../kernel/src/syscall/sync/futex.rs) | `sys_futex` | WAIT、WAKE 和 REQUEUE 各分支按需取等待键。带 PRIVATE 标志的调用使用当前地址空间的私有表和用户虚拟地址。普通调用继续解析映射。REQUEUE 的源、目的地址遵守同一标志。WAKE 返回的实际唤醒数大于零时才调用 `yield_now()`。 |
| [kernel/src/task/mod.rs](../kernel/src/task/mod.rs) | `ProcessData`、`ProcessData::new` | 构造函数增加 `Arc<FutexTable>` 参数，由创建者传入等待表。这样多个进程对象可以持有同一个地址空间对应的等待表。 |
| [kernel/src/entry.rs](../kernel/src/entry.rs) | 初始用户进程的创建 | 首个用户进程调用 `ProcessData::new` 时显式传入新建的空表，建立后续克隆进程的起点。 |
| [kernel/src/syscall/task/clone.rs](../kernel/src/syscall/task/clone.rs) | 进程克隆路径 | 带 `CLONE_VM` 的新进程克隆父进程等待表的 `Arc`。有独立地址空间的子进程获得空表。共享地址空间、不同 PID 的任务由此能够正确互相唤醒。 |
| [kernel/src/task/futex.rs](../kernel/src/task/futex.rs) | `FutexTable`、`FutexGuard::drop` | 回收前先锁住表，再同时确认队列为空且只剩表和当前 guard 两个引用，随后移除该键。查表线程和回收线程对同一个条目的判断受同一把锁保护。 |
| [kernel/src/task/ops.rs](../kernel/src/task/ops.rs) | 线程退出的 `clear_child_tid` 路径 | 先判断线程是否登记了非空地址，已登记时才写零并查找等待者。普通进程退出省去一次对空指针的用户内存写入尝试。 |
| [tests/futex_private.c](../tests/futex_private.c) | `main`、`waiter`、`wake_one` | 新增两组回归。第一组检查独立进程对共享内存的私有唤醒返回 0，普通唤醒能叫醒子进程。第二组用 `CLONE_VM` 创建独立 PID，检查私有唤醒能够成功。 |

在另有一个可运行任务、无人等待当前 futex 的条件下，空唤醒在 RISC‑V 从 29.73 降至 1.74 µs，在 LoongArch 从 17.93 降至 1.49 µs。这个数字衡量一次空唤醒的开销。

#### 稀疏地址空间的 fork 与 munmap（`f001ea3a`）

| 文件 | 函数或类型 | 具体变更及影响 |
|---|---|---|
| [vendor/page_table_multiarch-0.6.1/src/bits64.rs](../vendor/page_table_multiarch-0.6.1/src/bits64.rs) | `next_occupied_run` | 新增页表遍历接口。上层没有子页表时直接跳到它覆盖区间的末尾。到了叶表就返回一段连续非空条目。大页、叶表末尾和调用者指定的区间末尾都是边界。暂时失去访问权限但仍占用的条目继续参与遍历。 |
| [kernel/src/mm/aspace/backend/cow.rs](../kernel/src/mm/aspace/backend/cow.rs) | `CowBackend::visit_allocated`、`clone_map`、`unmap` | 原先按虚拟区间逐页查询。现在 fork 只为已占用页建立子进程映射，munmap 也只为这些页解除映射并释放引用。fork 中途失败时，继续撤销已经安装的子映射。 |
| [vendor/page_table_multiarch-0.6.1/cargo-checksum.json](../vendor/page_table_multiarch-0.6.1/cargo-checksum.json)、[.cargo-checksum.json](../vendor/page_table_multiarch-0.6.1/.cargo-checksum.json) | `files["src/bits64.rs"]` | 同步更新离线依赖的源文件摘要。仓库的构建准备步骤会从前一份恢复后一份。 |

专项按 256 MiB 虚拟空间、实际写入 17 页测量，RISC‑V 的 fork、子进程写入退出并被父进程回收合计从 2540 降至 1179 µs，LoongArch 从 3816 降至 1403 µs。常规 LoongArch musl fork 的 20 次独立对照中位数为 2843.08 和 2839.18 µs，两种工作负载的收益差异明显。

#### RISC‑V VirtIO MMIO 网卡中断（`58c666cc`）

| 文件 | 函数或类型 | 具体变更及影响 |
|---|---|---|
| [vendor/axdriver-0.3.0-preview.2/src/virtio.rs](../vendor/axdriver-0.3.0-preview.2/src/virtio.rs) | `mmio_irq`、MMIO 设备探测 | 此前探测驱动时传入 `None` 作为 IRQ。新增辅助函数用设备寄存器基址匹配 `virtio,mmio` 设备树节点，检查中断父节点是受支持的 PLIC，并读取一个非零中断源号，再交给 `D::try_new`。缺失或无法解析的描述走原有的无 IRQ 路径。 |
| [vendor/axdriver-0.3.0-preview.2/cargo-checksum.json](../vendor/axdriver-0.3.0-preview.2/cargo-checksum.json)、[.cargo-checksum.json](../vendor/axdriver-0.3.0-preview.2/.cargo-checksum.json) | `files["src/virtio.rs"]` | 更新驱动源码校验值，保证从竞赛离线依赖构建的内容与所测代码一致。 |

双向发送和接收宿主 TCP 数据的 RISC‑V 回归从 0/5 到 5/5，更换网卡插槽后 2/2 完成。这个测试经过虚拟网卡。竞赛 iperf、netperf 使用本机回环，因此两条路径各自验证。

#### 设计说明与索引（`9da09950`）

| 文件 | 同步内容 |
|---|---|
| [docs/README.md](README.md)、[docs/frontier-changelog.md](frontier-changelog.md) | 文档入口新增 Frontier 记录，汇总专项对照、完整跑分以及区域赛估分的依据。 |
| [entry.rs.md](design/kernel/src/entry.rs.md)、[task/mod.rs.md](design/kernel/src/task/mod.rs.md)、[task/clone.rs.md](design/kernel/src/syscall/task/clone.rs.md) | 分别记录初始进程建立等待表、进程数据持有等待表、克隆按地址空间选择表这三个环节。 |
| [syscall/sync/futex.rs.md](design/kernel/src/syscall/sync/futex.rs.md)、[task/futex.rs.md](design/kernel/src/task/futex.rs.md)、[task/ops.rs.md](design/kernel/src/task/ops.rs.md) | 分别记录 PRIVATE 键与有条件让出 CPU、等待队列的加锁回收以及线程退出时的地址检查。 |
| [mm/aspace/backend/cow.rs.md](design/kernel/src/mm/aspace/backend/cow.rs.md) | 说明 fork 和解除映射如何遍历已占用的页表区间，并保留写时复制及回滚语义。 |

### 同机专项对照

| 操作（中位耗时） | RISC-V，修改前 → 修改后 | LoongArch，修改前 → 修改后 |
| --- | ---: | ---: |
| 无等待者的私有 futex 唤醒，另有一个可运行进程 | 29.73 → 1.74 µs | 17.93 → 1.49 µs |
| 稀疏映射下，从 `fork` 到子进程写入、退出且父进程等到退出 | 2540 → 1179 µs | 3816 → 1403 µs |
| 父进程释放同一稀疏映射 | 793 → 98 µs | 811 → 133 µs |

稀疏测试申请 256 MiB、写入其中 17 页，每组重复 9 次。常规 `lmbench` 对页表改动做单独对照时，四组总分为 213.55 → 211.90。LoongArch musl 的普通 `fork` 每版复测 20 次，中位耗时为 2843.08 → 2839.18 µs。明确的收益集中在大量虚拟内存尚未实际分配的进程。

### 完整测试

使用竞赛盘快照、每台虚拟机 1 个 vCPU。RISC-V 完成 22 组，用时 25 分 20 秒。LoongArch 完成 22 组，用时 28 分 16 秒。两个架构均正常关机。

| 本地测试点 | glibc-la | glibc-rv | musl-la | musl-rv | 合计 |
| --- | ---: | ---: | ---: | ---: | ---: |
| basic | 102 | 102 | 102 | 102 | 408 |
| busybox | 54 | 54 | 54 | 54 | 216 |
| cyclictest（本地延迟达标数） | 0 | 0 | 0 | 0 | 0 |
| iozone | 37.90 | 37.52 | 37.93 | 36.48 | 149.83 |
| iperf（成功用例数） | 6 | 6 | 6 | 6 | 24 |
| libcbench（有结果的项目数） | 27 | 27 | 27 | 27 | 108 |
| libctest | 174 | 172 | 217 | 217 | 780 |
| lmbench | 52.44 | 53.58 | 52.21 | 54.13 | 212.36 |
| LTP（标准汇总中的通过子项数） | 5314 | 5308 | 5230 | 5263 | 21115 |
| lua | 9 | 9 | 9 | 9 | 36 |
| netperf（成功用例数） | 5 | 5 | 5 | 5 | 20 |

按已核对的区域赛口径，可折算小计为 **2456.18 分**。其中 `libctest` 计 musl 的 434 分，LTP 按历次榜单拟合公式计 glibc 和 musl 各 500 分。`cyclictest`、`iperf`、`libcbench` 和 `netperf` 缺少完整的线上性能基准。如果这四项沿用上次线上成绩的 177.78 分，总分估算为 **2633.96 分**。线上实分以本版本实际提交后的评测为准。

两项 ext4 实验改善了连续小块追加的专项耗时，但整组 `iozone` 的得分变化落在同一基线的重复测量波动内，本轮保留基线中的文件系统实现。

### AI 辅助开发

OpenAI Codex（GPT-6）协助定位和实现上述三个内核改动、编写回归用例、执行本地双架构测试并整理记录。三个实现提交的日志包含相应的 AI 辅助说明。

<a id="earlier-rounds"></a>

## Frontier 早期提交的文件索引

从 LTP 分支基线 `0ac07e2a` 到 `0f7d3e12`，六个提交建立了后续性能实验使用的内核。下面列出每次提交的实现文件和回归入口，便于按路径定位。每个受修改的 vendored crate 同步更新目录根下的 `cargo-checksum.json` 与 `.cargo-checksum.json`。

| 提交 | 文件 | 该文件承担的改动 |
|---|---|---|
| `b1862e59` | [ext4/block_cache.rs](../vendor/axfs-ng-0.3.0-preview.2/src/fs/ext4/block_cache.rs) | 新增按 4 KiB 页、2048 个槽组织的块设备读缓存。数据页按需分配，支持按范围读、更新和失效。 |
| | [ext4/mod.rs](../vendor/axfs-ng-0.3.0-preview.2/src/fs/ext4/mod.rs) | `Ext4Disk` 持有设备和缓存。命中缓存直接读出，未命中才读设备。设备写成功后更新缓存，写失败时使对应范围失效。 |
| | [ext4/fs.rs](../vendor/axfs-ng-0.3.0-preview.2/src/fs/ext4/fs.rs) | 挂载时通过 `Ext4Disk::new` 为该文件系统实例建立设备缓存。 |
| | [inode/file.rs](../vendor/lwext4_rust-0.2.0/src/inode/file.rs) | 扩展已有的部分文件块时，先读取不超过 1024 字节的待清零范围。如果已经全零就省去写入，读取失败或范围更大则照常清零。 |
| | [tests/lmbench_file_growth.c](../tests/lmbench_file_growth.c) | 新增 `verify_partial_writes`，在页内及跨页位置写入单字节，验证同步、关闭、重新打开之后，原数据得以保留，空洞仍读出零。 |
| `087c74ee` | [interface/udp.rs](../vendor/starry-smoltcp-0.12.1-preview.1/src/iface/interface/udp.rs) | 对源和目的均为回环地址的数据报，检测接收队列由低水位跨过一半容量的时刻。 |
| | [interface/mod.rs](../vendor/starry-smoltcp-0.12.1-preview.1/src/iface/interface/mod.rs) | 增加一次性读取并清除的接收压力标记。 |
| | [axnet-ng/src/lib.rs](../vendor/axnet-ng-0.3.0-preview.2/src/lib.rs) | 将协议栈轮询收敛为 `poll_interfaces_inner`，向关心回环 UDP 的调用者传回上述标记。 |
| | [axnet-ng/src/udp.rs](../vendor/axnet-ng-0.3.0-preview.2/src/udp.rs) | 回环发送者在看到接收压力时让出 CPU，使接收进程有机会排空队列。 |
| `a86ceba9` | [backend/cow.rs](../kernel/src/mm/aspace/backend/cow.rs) | 私有页以一个映射为初始所有者，fork 额外共享时登记引用。恢复写权限时判断该页是否仍被共享，保证父子进程写入隔离。 |
| | [backend/mod.rs](../kernel/src/mm/aspace/backend/mod.rs) | 为内存后端增加 `protect` 入口，使写时复制映射可以自行处理保护位更新。 |
| | [aspace/mod.rs](../kernel/src/mm/aspace/mod.rs) | 无地址提示的 mmap 优先从上次找到的空闲区间查起，尾部空间不足时回头搜索。解除映射时把搜索起点移到较低的空洞，清空地址空间后恢复到底部。 |
| | [syscall/mm/mmap.rs](../kernel/src/syscall/mm/mmap.rs) | 把普通 mmap 的空闲区间选择交给 `find_mmap_area`。 |
| | [tests/lmbench_address_space.c](../tests/lmbench_address_space.c) | 新增 `verify_protection_after_fork`。子进程先把私有页改成只读，再恢复可写并写入新值，父进程等待子进程结束后检查自己仍读到原值。 |
| `b0dc7c1b` | [axtask/src/run_queue.rs](../vendor/axtask-0.3.0-preview.2/src/run_queue.rs) | `RtReadyQueue` 按实时优先级保存 FIFO 队列，以位图标记非空队列。任务加入、取出或移除时更新位图，调度时可直接查最高就绪优先级。 |
| `d2299e78` | [tty/terminal/ldisc.rs](../kernel/src/pseudofs/dev/tty/terminal/ldisc.rs) | 给 `TtyWrite` 增加供任务上下文调用的 `write_from_task` 接口，默认委托普通写入。 |
| | [tty/ntty.rs](../kernel/src/pseudofs/dev/tty/ntty.rs) | 系统控制台用可睡眠的互斥锁串行化任务写入。中断和输入回显仍可走普通写入接口。 |
| | [tty/mod.rs](../kernel/src/pseudofs/dev/tty/mod.rs) | 将 TTY 设备的用户写系统调用接到上述任务接口，避免多个任务输出时相互穿插。 |
| `0f7d3e12` | [axnet-ng/src/consts.rs](../vendor/axnet-ng-0.3.0-preview.2/src/consts.rs)、[device/loopback.rs](../vendor/axnet-ng-0.3.0-preview.2/src/device/loopback.rs) | 定义 4 KiB 回环 MTU 并调整队列容量。下游缓冲为空时，回环设备直接交换整批队列。 |
| | [device/mod.rs](../vendor/axnet-ng-0.3.0-preview.2/src/device/mod.rs)、[device/ethernet.rs](../vendor/axnet-ng-0.3.0-preview.2/src/device/ethernet.rs) | 把 `Device::recv` 的参数明确为 `&mut PacketBuffer<'static, ()>`，使回环设备可与路由器交换队列。以太网实现同步调整了参数类型。 |
| | [axnet-ng/src/router.rs](../vendor/axnet-ng-0.3.0-preview.2/src/router.rs)、[smoltcp/phy/mod.rs](../vendor/starry-smoltcp-0.12.1-preview.1/src/phy/mod.rs) | 路由器的收发队列按回环 MTU 分配容量，并通过新增的 `loopback_ip_mtu` 字段报告 4096 字节的回环 MTU。普通路径继续使用 1500 字节。 |
| | [interface/mod.rs](../vendor/starry-smoltcp-0.12.1-preview.1/src/iface/interface/mod.rs)、[interface/ipv4.rs](../vendor/starry-smoltcp-0.12.1-preview.1/src/iface/interface/ipv4.rs) | 按目的地址选择路径 MTU，并以它计算完整包和 IPv4 分片的长度及对齐。 |
| | [smoltcp/socket/tcp.rs](../vendor/starry-smoltcp-0.12.1-preview.1/src/socket/tcp.rs) | 在握手、收发阶段按路径 MTU 限制最大报文段，向上层提供当前连接协商的 MSS。 |
| | [axnet-ng/src/tcp.rs](../vendor/axnet-ng-0.3.0-preview.2/src/tcp.rs) | TCP 写入在发送环还有空间时继续消费用户数据。中途阻塞或失败时优先返回已写字节数。查询 TCP 最大报文段时读取当前连接。 |
| | [axnet-ng/src/general.rs](../vendor/axnet-ng-0.3.0-preview.2/src/general.rs) | 无收发超时的套接字走 `blocking_io`，有超时时使用计时等待路径。 |
| | [wire/ip.rs](../vendor/starry-smoltcp-0.12.1-preview.1/src/wire/ip.rs) | IP 校验和把对齐的主体按 32 位字分批累加，单独处理首尾、字节序和进位。 |
