# `kernel/src/task/futex.rs`

> 对应源码：`kernel/src/task/futex.rs`
> 所属子系统：同步原语（futex）
> 依赖：`axsync::Mutex`、`kspin::SpinNoIrq`、`hashbrown`、`axtask::future`
> 被依赖：`task/mod.rs`（重导出）、`task/ops.rs`、`syscall/sync/futex.rs`、`mm/aspace/backend/{shared,file}.rs`（`FutexKey`）

## 1. 文件职责

实现 Linux futex 的内核侧等待队列与键空间：

- `WaitQueue`：等待者集合（弱事件引用 + bitset），支持 `wait_if`/`wake`/`requeue`；
- `FutexKey`：区分**地址空间私有**的虚拟地址与**共享**区域（`SharedPages` 或文件映射）；
- `FutexEntry`/`FutexTable`：地址 → 等待队列；
- `futex_table_for(key)`：私有键查当前地址空间的表，共享键查按底层对象索引的全局表。

## 2. 关键类型

```rust
pub struct WaitQueue { queue: SpinNoIrq<VecDeque<(Weak<Event>, u32)>> }
pub enum FutexKey {
    Private { address: usize },
    Shared  { offset: usize, region: Result<Weak<SharedPages>, Weak<()>> },
}
pub struct FutexEntry { pub wq: WaitQueue, pub owner_dead: AtomicBool }
pub struct FutexTable(Mutex<HashMap<usize, Arc<FutexEntry>>>);
struct FutexTables { map: BTreeMap<usize, Arc<FutexTable>>, operations: usize }
static SHARED_FUTEX_TABLES: Mutex<FutexTables>;
```

## 3. 关键流程

### 3.1 `WaitQueue::wait_if(bitset, deadline, cond)`

持队列锁重读用户字。值已改变时立即返回 `Ok(false)`。值匹配时先建立事件监听器，再把弱事件引用和位掩码加入队列，随后释放锁。这样即使唤醒先于首次轮询到达，监听器也能收到通知。

注册后的等待可被信号打断。`future::timeout_at` 接收调用方算好的墙钟绝对期限，`None` 表示无限期等待。排队耗时也计入超时预算。

### 3.2 `wake(count, mask)`

持队列锁跳过掩码不匹配的等待者，并移除已失效的弱引用。对命中的存活事件执行 `notify(1)`，返回实际唤醒数，最多为 `count`。

### 3.3 `requeue(count, target)`

把队首 `count` 个（`count = min(count, len)`）搬到 `target.queue`，返回搬运数。

### 3.4 `FutexKey::new(aspace, address)`

```text
找 vaddr 所属 VMA：
  Backend::Shared(backend) → Shared{ offset: address - area.start, region: Ok(Weak<SharedPages>) }
  Backend::File(file)      → Shared{ offset: addr-area.start, region: Err(file.futex_handle()) }
  其他                     → Private{ address }
```

### 3.5 `futex_table_for(key)`

- `Private` → `current().as_thread().proc_data.futex_table`。以 `CLONE_VM` 共享地址空间的进程也共享此表。
- `Shared` → 用 `Weak::as_ptr` 作为稳定标识（`SharedPages` 或文件句柄），在 `SHARED_FUTEX_TABLES` 中取/建表。
- `FutexTables::get_or_insert` 每 100 次操作清理一次无人引用且为空的表（`operations` 计数）。

### 3.6 `FutexGuard`

`get` 与 `get_or_insert` 在表锁内取得表项引用。`FutexGuard::drop` 在同一把锁内检查队列和引用数。队列为空且仅剩表与当前守卫两个强引用时才删除表项，避免并发查找在同一个键下取得两个不同队列。

## 4. 不变量与约束

- **id 稳定性**：共享 futex 表以 `Weak::as_ptr` 为键，必须在底层对象存活期间保持唯一；`SHARED_FUTEX_TABLES` 用 `Arc<FutexTable>` 保活表本身，但不保活 key 对象。
- **锁顺序**：`SHARED_FUTEX_TABLES` → `FutexTable.0` → `WaitQueue.queue`；`FutexGuard::drop` 内再取 `FutexTable.0`，调用方必须**先释放外层锁**（`drop_frame` 同理）。
- `owner_dead` 由 robust list 置位，`sys_futex` 在 `wait` 返回后 `swap(false)` 并返回 `EOWNERDEAD`。

## 5. 与其他模块的关系

| 模块 | 关系 |
|---|---|
| `syscall/sync/futex.rs` | 唯一调用者：`WAIT/WAKE/REQUEUE/CMP_REQUEUE` |
| `task/ops.rs` | `FutexKey::new_current` + `futex_table_for` 处理 robust list |
| `syscall/task/ops`（`do_exit`） | `clear_child_tid` 的唤醒 |
| `mm/aspace/backend/shared.rs` | `SharedPages` 作为共享 futex 的身份 |
| `mm/aspace/backend/file.rs` | `FileBackend::futex_handle()` 提供共享身份 |
| `mm/aspace/mod.rs` | `AddrSpace::find_area`（`FutexKey::new` 使用） |

## 6. 已知局限 / TODO

- 不支持 `FUTEX_WAIT_REQUEUE_PI`/`FUTEX_LOCK_PI`/`FUTEX_UNLOCK_PI`（`sys_futex` 返回 `Unsupported`）。
- 共享表的键是裸指针地址，对象释放后若同一地址被复用可能串表（概率低，`operations` 清理缓解）。
- `requeue` 不检查 `target` 是否同表/是否会造成重复等待者。
- 超时/可中断由调用方（`sys_futex` 的 `wait_if`）组合，本文件不感知信号。

## 7. 变更影响面

改本文件 → `syscall/sync/futex.rs.md`、`task/mod.rs.md`、`task/ops.rs.md`、`mm/aspace/backend/{shared,file}.rs.md`、`ARCHITECTURE.md#11`。

## 变更记录

- 9946e647 · 记录私有表共享边界和守卫回收表项时的加锁条件。
