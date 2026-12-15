/* Build with <arch>-linux-musl-gcc -O2 -static. Run under a guest timeout. */
#define _GNU_SOURCE
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

enum {
    page = 4096, pair = 2 * page, stride = 2 * 1024 * 1024,
    slots = 12, workers = 12, epochs = 8, passes = 16,
    anon = MAP_PRIVATE | MAP_ANONYMOUS, rw = PROT_READ | PROT_WRITE
};

/* The code and all data pairs have identical VA[20:13]. Force instruction
   fetches and volatile data reads and writes in both halves of each pair.
   Change the visitation order each pass. The last pass leaves exactly 'to'. */
__attribute__((noinline, aligned(8192)))
static int churn(unsigned char *first, uint32_t from, uint32_t to) {
    for (unsigned t = 0; t < passes; ++t) {
        uint32_t tag = to ^ ((passes - t - 1) << 8);
        for (unsigned i = 0; i < slots; ++i) {
            unsigned n = (5 * i + t) % slots;
            unsigned char *p = first + n * stride;
            volatile uint32_t *lo = (volatile uint32_t *)p;
            volatile uint32_t *hi = (volatile uint32_t *)(p + page);
            uint32_t prev = from + n, next = tag + n;
            if (*lo != prev || *hi != ~prev) return 0;
            *hi = ~next;
            *lo = next;
            if (*hi != ~next || *lo != next) return 0;
        }
        from = tag;
    }
    return 1;
}

/* Call through the exact code address used to place the data mappings. */
static int (*volatile run)(unsigned char *, uint32_t, uint32_t) = churn;

static void populate(unsigned char *first, uint32_t tag) {
    for (unsigned i = 0; i < slots; ++i) {
        unsigned char *p = first + i * stride;
        assert(mmap(p, pair, rw, anon | MAP_FIXED, -1, 0) == p);
        volatile uint32_t *lo = (volatile uint32_t *)p;
        volatile uint32_t *hi = (volatile uint32_t *)(p + page);
        assert(*lo == 0 && *hi == 0);
        *lo = tag + i;
        *hi = ~(tag + i);
    }
}

struct peer { pid_t pid; int start, done; };

int main(void) {
    size_t len = (slots + 1) * stride;
    unsigned char *area = mmap(NULL, len, PROT_NONE, anon, -1, 0);
    assert(area != MAP_FAILED);
    uintptr_t code = (uintptr_t)run;
    /* Linker relaxation may move a function within its 8 KiB pair. */
    code &= ~(uintptr_t)(pair - 1);
    unsigned char *first = area + ((code - (uintptr_t)area) & (stride - 1));
    assert(((uintptr_t)first ^ code) % stride == 0);
    populate(first, 0x11000000u);
    const uint32_t initial = 0x22000000u;
    assert(run(first, 0x11000000u, initial));

    /* First turn breaks COW. Subsequent turns re-enter the same virtual
       addresses under distinct ASIDs with independently changing values. */
    struct peer peer[workers];
    for (unsigned w = 0; w < workers; ++w) {
        int go[2], ack[2];
        assert(pipe(go) == 0 && pipe(ack) == 0);
        pid_t pid = fork();
        assert(pid >= 0);
        if (!pid) {
            close(go[1]);
            close(ack[0]);
            for (unsigned j = 0; j < w; ++j) {
                close(peer[j].start);
                close(peer[j].done);
            }
            uint32_t tag = initial;
            for (unsigned step = 0; step < epochs; ++step) {
                unsigned char token;
                if (read(go[0], &token, 1) != 1 || token != step) _exit(11);
                uint32_t next = ((w + 1) << 24) | ((step + 1) << 16);
                if (!run(first, tag, next)) _exit(12);
                tag = next;
                if (write(ack[1], &token, 1) != 1) _exit(13);
            }
            _exit(0);
        }
        close(go[0]);
        close(ack[1]);
        peer[w] = (struct peer){pid, go[1], ack[0]};
    }
    for (unsigned step = 0; step < epochs; ++step) {
        for (unsigned w = 0; w < workers; ++w) {
            unsigned char token = (unsigned char)step, reply;
            assert(write(peer[w].start, &token, 1) == 1);
            assert(read(peer[w].done, &reply, 1) == 1 && reply == token);
        }
        assert(run(first, initial, initial));
    }
    for (unsigned w = 0; w < workers; ++w) {
        int st;
        close(peer[w].start);
        close(peer[w].done);
        assert(waitpid(peer[w].pid, &st, 0) == peer[w].pid);
        assert(WIFEXITED(st) && WEXITSTATUS(st) == 0);
    }
    populate(first, 0x33000000u);
    assert(run(first, 0x33000000u, 0x44000000u));
    assert(munmap(area, len) == 0);
    puts("PASS STLB same-set instruction fetch, paired reads/writes, ASID rotation and remap");
    return 0;
}
