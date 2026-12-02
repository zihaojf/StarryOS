# `kernel/src/mm/aspace/backend/cow.rs`

> 对应源码：`kernel/src/mm/aspace/backend/cow.rs`
> 所属子系统：写时复制后端（MAP_PRIVATE / ELF / 栈 / 堆）
> 依赖：`axhal::paging::{PageTableCursor, PagingError}`、`kspin::SpinNoIrq`、`alloc::collections::BTreeMap`、`axfs::FileBackend`
> 被依赖：`backend/mod.rs`、`mm/loader.rs`（ELF 段、栈/堆）、`syscall/mm/mmap.rs`（`MAP_PRIVATE`）、`syscall/mm/brk.rs`

## 1. 文件职责

实现 `MAP_PRIVATE` 的按需分配与写时复制。首次缺页时分配私有帧；fork 后父子可共享已有帧，写入时再分离。

```rust
static EXTRA_REFS: SpinNoIrq<BTreeMap<PhysAddr, u32>>; // 同一帧除首个映射外的引用数

#[derive(Clone)]
pub struct CowBackend {
    start: VirtAddr,
    size: PageSize,
    file: Option<(FileBackend, u64, Option<u64>)>,  // 初始内容来源（ELF 段）
}
```

## 2. 关键流程

### 2.1 `map()` —— 空实现

`populate` 之前不建立任何映射；VMA 只是登记。

### 2.2 `populate(range, flags, access_flags, pt)`

```text
for addr in pages_in(range, size):
  pt.query(addr):
    Ok((paddr, page_flags, page_size)):
        access 需要写 && 页不可写 → handle_cow_fault(addr, paddr, flags, pt); pages += 1
        page_flags 已含 access → pages += 1
    Err(NotMapped) → alloc_new_at(addr, flags, pt); pages += 1     // 首次访问/匿名
    Err(其他) → BadAddress
```

### 2.3 `alloc_new_at`

- `alloc_frame(true, self.size)` 分配清零的独占帧；
- 若有 `file`：按 `vaddr - self.start` 计算文件偏移，`file.read_at` 填充（处理非对齐映射的 gap 与 `file_end` 截断）；
- `pt.map(vaddr, frame, size, flags)`。

### 2.4 `handle_cow_fault`

```text
EXTRA_REFS 中没有该帧 → 当前映射独占，pt.protect(vaddr, flags) 恢复写权限
否则 → 分配新帧、复制整页、pt.remap 替换映射，成功后 release_frame 释放对旧帧的引用
```

### 2.5 `unmap`

`unmap` 和 `clone_map` 共用 `visit_allocated`。它先用 `pages_in` 验证范围两端按后端页大小对齐，再用 `next_occupied_run` 查找 `[start, end)` 内连续的非空叶项。缺少下级页表时直接越过该分支覆盖的地址范围；遇到叶表或大页边界时结束当前段。已撤销访问权限但尚未清除的页表项仍会被访问。

`unmap` 在这些段内按后端页大小调用 `pt.unmap`。只有成功取回物理帧时才调用 `release_frame`。

### 2.6 `clone_map`（fork）

```text
child_flags = flags - WRITE
visit_allocated(range, old_pt) 对每个候选页调用 share_page:
  父页查询返回 NotMapped → 跳过，子进程仍可按需缺页
  父页可写 → old_pt.protect 去掉写权限
  share_frame 登记额外引用，new_pt.map 将同一帧按 child_flags 映射给子进程
```

若子页映射失败，先撤回该帧的额外引用。若本区间的克隆中途失败，撤销子页表中该区间已安装的映射，再返回错误。

## 3. 不变量与约束

- **C9（帧生命周期）**：持有当前地址空间锁时，该映射的帧保持有效。`share_frame` 用 `checked_add` 增加额外引用，溢出返回 `NoMemory`。`release_frame` 将额外引用减至零时摘表，此时还有一个映射持有帧；最后一个映射释放时才在表锁外调用 `dealloc_frame`。
- `alloc_new_at` 中 `assert!(start < self.size as _)`：非对齐映射最多错开一页。
- 文件内容只在 `alloc_new_at` 时读取一次；后续写不回写（`MAP_PRIVATE` 语义）。
- `populate` 的 `flags` 是 VMA 权限，`access_flags` 是本次访问需要；COW 只处理"需要写但页只读"的情况。
- `CowBackend::clone()`（`derive(Clone)`）只是复制 `(start,size,file)` 描述，**不**增加任何帧引用；`clone_map` 才增加引用。

## 4. 与其他模块的关系

| 模块 | 关系 |
|---|---|
| `mm/loader.rs` | ELF 段（带 file）、栈/堆（无 file，`new_alloc`） |
| `syscall/mm/mmap.rs` | `MAP_PRIVATE` 匿名/文件 |
| `syscall/mm/brk.rs` | 堆扩张用 `new_alloc` |
| `mm/aspace/mod.rs` | `populate`/`clone_map` 调用方 |
| `mm/aspace/backend/file.rs` | 提供 `FileBackend`（作为 `file` 字段） |
| `backend/mod.rs` | 提供 `pages_in`、`alloc_frame` 和 `dealloc_frame` |

## 5. 已知局限 / TODO

- 密集映射仍需逐页处理写保护、子页表映射和引用计数。
- `clone_map` 只处理已映射页；未映射页在子进程首次访问时由 `populate` 分配（正确）。
- 文件内容读取在 `populate` 时同步进行（可能阻塞在 I/O，但不在 aspace 锁外——`populate` 被 `handle_page_fault` 在持锁下调用的，**这是潜在阻塞点**，见 C8 的例外讨论）。
- `unmap` 对 `pt.unmap` 返回的错误除 NotMapped 外未处理（`Ok((frame,..))` 分支才 drop）。

## 6. 变更影响面

改本文件 → `backend/mod.rs.md`、`mm/aspace/mod.rs.md`、`mm/loader.rs.md`、`syscall/mm/mmap.rs.md`、`syscall/mm/brk.rs.md`、`CONSTRAINTS.md` C9/C8。

## 变更记录

- 2026-12-02：同步 fork 与 unmap 对稀疏页表的遍历、失败回滚及共享帧引用规则。
