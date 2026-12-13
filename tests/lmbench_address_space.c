#define _GNU_SOURCE
#include <assert.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

enum { children = 144 };

static void wave(unsigned generation) {
    int ready[2], gate[2];
    pid_t child[children];
    volatile uint32_t *word = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                                   MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    assert(word != MAP_FAILED);
    *word = generation;
    assert(pipe(ready) == 0 && pipe(gate) == 0);
    for (unsigned i = 0; i < children; i++) {
        child[i] = fork();
        assert(child[i] >= 0);
        if (child[i] == 0) {
            const uint32_t expected = generation + i + 1;
            char token = 'R';
            close(gate[1]);
            close(ready[0]);
            assert(*word == generation);
            *word = expected;
            assert(mprotect((void *)word, 4096, PROT_READ) == 0);
            assert(write(ready[1], &token, 1) == 1);
            assert(read(gate[0], &token, 1) == 0);
            assert(*word == expected);
            assert(mprotect((void *)word, 4096, PROT_READ | PROT_WRITE) == 0);
            *word += 1;
            void *old = (void *)word;
            assert(munmap(old, 4096) == 0);
            word = mmap(old, 4096, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
            assert((void *)word == old && *word == 0);
            _exit(0);
        }
    }
    close(ready[1]);
    close(gate[0]);
    for (unsigned i = 0; i < children; i++) {
        char token;
        assert(read(ready[0], &token, 1) == 1 && token == 'R');
    }
    close(gate[1]);
    for (unsigned i = 0; i < children; i++) {
        int status;
        assert(waitpid(child[i], &status, 0) == child[i]);
        assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    }
    assert(*word == generation);
    close(ready[0]);
    assert(munmap((void *)word, 4096) == 0);
}

static void verify_protection_after_fork(void) {
    volatile uint32_t *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(page != MAP_FAILED);
    *page = 11;
    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        assert(mprotect((void *)page, 4096, PROT_READ) == 0);
        assert(mprotect((void *)page, 4096, PROT_READ | PROT_WRITE) == 0);
        *page = 22;
        _exit(0);
    }
    int status;
    assert(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    assert(*page == 11);
    assert(munmap((void *)page, 4096) == 0);
}

// A dense prefix crosses a leaf-table boundary regardless of placement.
// Also exercise holes and a shared zero page within the same mapping.
static void verify_fork_runs(void) {
    enum { page_size = 4096, dense = 520, pages = 640 };
    size_t len = pages * page_size;
    volatile unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                                      MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    assert(p != MAP_FAILED);
    for (int i = 0; i < dense; ++i)
        p[i * page_size] = (unsigned char)(i + 1);
    assert(p[560 * page_size] == 0);
    p[len - 1] = 73;
    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        for (int i = 0; i < dense; ++i) {
            assert(p[i * page_size] == (unsigned char)(i + 1));
            p[i * page_size] ^= 0xff;
        }
        assert(p[560 * page_size] == 0 && p[600 * page_size] == 0);
        assert(p[len - 1] == 73);
        p[560 * page_size] = p[600 * page_size] = p[len - 1] = 42;
        _exit(0);
    }
    int status;
    assert(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    for (int i = 0; i < dense; ++i)
        assert(p[i * page_size] == (unsigned char)(i + 1));
    assert(p[560 * page_size] == 0 && p[600 * page_size] == 0 && p[len - 1] == 73);
    assert(munmap((void *)p, len) == 0);
}

// More populated leaf tables than fit in the short page-table list,
// with untouched 2 MiB holes between them. Run in a child so wave() still
// exercises short-lived address spaces with a small number of tables.
static void verify_sparse_tables(void) {
    enum { stride = 4 * 1024 * 1024, count = 32 };
    const size_t len = (size_t)count * stride;
    pid_t owner = fork();
    assert(owner >= 0);
    int status;
    if (!owner) {
        volatile unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        assert(p != MAP_FAILED);
        for (int i = 0; i < count; ++i)
            p[i * stride] = (unsigned char)(i + 1);
        pid_t child = fork();
        assert(child >= 0);
        if (!child) {
            for (int i = 0; i < count; ++i) {
                assert(p[i * stride] == i + 1);
                p[i * stride] = 0xff;
            }
            assert(munmap((void *)p, len) == 0);
            _exit(0);
        }
        assert(waitpid(child, &status, 0) == child && status == 0);
        for (int i = 0; i < count; ++i)
            assert(p[i * stride] == i + 1);
        _exit(0);
    }
    assert(waitpid(owner, &status, 0) == owner && status == 0);
}

// Exercise recycling beyond a page-cache overflow, checking every byte
// before reuse and both halves of a partially unmapped translation pair.
static void verify_page_reuse(void) {
    const size_t len = 10 * 1024 * 1024;
    volatile unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    for (size_t i = 0; i < len; i += 4096)
        p[i] = 0x5a;
    assert(munmap((void *)p, len) == 0);
    assert(mmap((void *)p, len, PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == (void *)p);
    for (size_t i = 0; i < len; i += 4096) {
        p[i + 4095] = 1;
        for (size_t j = 0; j < 4095; ++j)
            assert(p[i + j] == 0);
    }
    assert(munmap((void *)(p + 4096), 8192) == 0);
    assert(p[4095] == 1 && p[4 * 4096 - 1] == 1);
    assert(munmap((void *)p, len) == 0);
}

static void expect_write_fault(volatile unsigned char *addr) {
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        *addr = 1;
        _exit(1);
    }
    int status;
    assert(waitpid(pid, &status, 0) == pid);
    assert(WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV);
}

// First-touch pages out of order on both sides of a 32 KiB translation
// boundary. A grouped allocation must respect guard pages and COW splits.
static void verify_grouped_faults(size_t pages) {
    enum { page = 4096, pair = 8 * page, rw = PROT_READ | PROT_WRITE };
    const int anon = MAP_ANONYMOUS | MAP_PRIVATE;
    const size_t len = pages * page;
    const size_t span = len + pair + page;
    unsigned char *area = mmap(NULL, span, PROT_NONE, anon, -1, 0);
    assert(area != MAP_FAILED);
    size_t offset = pair - ((uintptr_t)area % pair);
    volatile unsigned char *p = area + offset;
    assert(mmap((void *)p, len, rw, anon | MAP_FIXED, -1, 0) == p);
    const unsigned order[] = {7, 2, 11, 13, 4, 0, 3, 5, 6, 1, 9, 14, 8, 12, 15, 10};
    for (unsigned i = 0; i < 16; ++i)
        p[order[i] * page] = 11 + order[i];
    p[len - 1] = 141;
    for (size_t i = 16; i < pages; ++i)
        assert(p[i * page] == 0);
    expect_write_fault(area + offset - 1);
    expect_write_fault(area + offset + len);
    assert(mprotect((void *)(p + 5 * page), page, PROT_READ) == 0);
    expect_write_fault(p + 5 * page);

    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        assert(mprotect((void *)(p + 5 * page), page, rw) == 0);
        for (size_t i = 0; i < pages; ++i)
            p[i * page] = 0x39;
        _exit(0);
    }
    int status;
    assert(waitpid(pid, &status, 0) == pid && status == 0);
    for (size_t i = 0; i < pages; ++i)
        assert(p[i * page] == (i < 16 ? 11 + i : 0));
    assert(p[len - 1] == 141);
    void *split = (void *)(p + 7 * page);
    assert(munmap(split, 2 * page) == 0);
    assert(mmap(split, 2 * page, rw, anon | MAP_FIXED, -1, 0) == split);
    for (size_t i = 7 * page; i < 9 * page; ++i)
        assert(p[i] == 0);
    assert(p[6 * page] == 17 && p[9 * page] == 20);
    assert(munmap(area, span) == 0);
}

// Interleave two complete blocks with an unrelated single-page fault and
// a short tail. Neither the holes nor a remapped half may inherit data.
static void verify_interleaved_faults(void) {
    enum { page = 4096, pair = 8 * page, rw = PROT_READ | PROT_WRITE };
    const int anon = MAP_PRIVATE | MAP_ANONYMOUS;
    const size_t span = 4 * pair;
    unsigned char *area = mmap(NULL, span, PROT_NONE, anon, -1, 0);
    assert(area != MAP_FAILED);
    unsigned char *base = area + pair - ((uintptr_t)area % pair);
    volatile unsigned char *p = base;
    unsigned char *side = base + 2 * pair;
    volatile unsigned char *other = side;
    assert(mmap(base, 9 * page, rw, anon | MAP_FIXED, -1, 0) == base);
    assert(mmap(side, page, rw, anon | MAP_FIXED, -1, 0) == side);
    p[0] = 11;
    *other = 22;
    p[8 * page] = 33;
    p[5 * page] = 44;
    assert(p[4 * page] == 0 && p[7 * page] == 0);
    expect_write_fault(base + 9 * page);
    expect_write_fault(side - 1);
    assert(munmap(base + 4 * page, 4 * page) == 0);
    assert(mmap(base + 4 * page, 4 * page, rw, anon | MAP_FIXED, -1, 0)
           == base + 4 * page);
    assert(p[5 * page] == 0 && p[0] == 11 && *other == 22 && p[8 * page] == 33);
    assert(munmap(area, span) == 0);
}

// A short tail between the two halves must not defeat sparse-write
// backoff. Measure residency before reading any untouched pages.
static void verify_sparse_group_limit(size_t pages) {
    enum { page = 4096, pair = 8 * page, count = 64 };
    const int anon = MAP_ANONYMOUS | MAP_PRIVATE;
    const size_t stride = (pages / 8 + 1) * pair;
    const size_t span = count * stride + pair;
    unsigned char *area = mmap(NULL, span, PROT_NONE, anon, -1, 0);
    assert(area != MAP_FAILED);
    unsigned char *base = area + pair - ((uintptr_t)area % pair);
    for (size_t i = 0; i < count; ++i) {
        unsigned char *p = base + i * stride;
        assert(mmap(p, pages * page, PROT_READ | PROT_WRITE, anon | MAP_FIXED, -1, 0) == p);
    }
    for (size_t i = 0; i < count; ++i) {
        volatile unsigned char *p = base + i * stride;
        p[0] = 11;
        p[(pages - 1) * page] = 22;
        p[4 * page] = 33;
    }
    size_t resident = 0;
    for (size_t i = 0; i < count; ++i) {
        unsigned char status[65];
        unsigned char *p = base + i * stride;
        assert(pages <= sizeof(status) && mincore(p, pages * page, status) == 0);
        assert((status[0] & status[4] & status[pages - 1] & 1) != 0);
        for (size_t j = 0; j < pages; ++j)
            resident += status[j] & 1;
        assert(p[0] == 11 && p[(pages - 1) * page] == 22 && p[4 * page] == 33);
    }
    // Allow initial speculation on two mappings, independent of count.
    assert(resident <= 3 * count + 2 * 6);
    assert(munmap(area, span) == 0);
}

int main(void) {
    verify_sparse_group_limit(9);
    verify_sparse_group_limit(65);
    verify_interleaved_faults();
    const size_t sizes[] = {17, 32, 63, 64, 65, 513};
    for (size_t i = 0; i < sizeof(sizes) / sizeof(sizes[0]); ++i)
        verify_grouped_faults(sizes[i]);
    verify_sparse_tables();
    verify_page_reuse();
    verify_fork_runs();
    verify_protection_after_fork();
    wave(1000);
    wave(2000);
    puts("PASS address-space reuse, COW, mprotect and remap");
    return 0;
}
