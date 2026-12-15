#define _GNU_SOURCE
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

enum { page = 4096, regions = 128, rw = PROT_READ | PROT_WRITE };

// Keep all lower 30 address bits equal between regions. The two banks
// differ only in bit 37. Each mapping straddles a 2 MiB leaf-table boundary.
static void *address(unsigned i) {
    uintptr_t gib = 32 + (i & 63) + (i >> 6) * 128;
    return (void *)((gib << 30) + (2 << 20) - page);
}

static volatile uint64_t *word(unsigned i, unsigned side) {
    return (volatile uint64_t *)((uintptr_t)address(i) + side * page);
}

static uint64_t tag(unsigned generation, unsigned i, unsigned side) {
    return ((uint64_t)generation << 32) | ((uint64_t)(i + 1) << 8) | side;
}

static void map_fresh(unsigned i, unsigned generation) {
    void *base = address(i);
    int flags = MAP_FIXED_NOREPLACE | MAP_ANONYMOUS | MAP_PRIVATE;
    assert(mmap(base, 2 * page, rw, flags, -1, 0) == base);
    for (unsigned side = 0; side < 2; ++side) {
        assert(*word(i, side) == 0);
        *word(i, side) = tag(generation, i, side);
    }
}

static void verify(unsigned generation) {
    // Alternate high aliases and vary the order to displace cached walks.
    for (unsigned pass = 0; pass < 4; ++pass) {
        for (unsigned j = 0; j < regions; ++j) {
            unsigned i = ((j / 2 * 17 + pass) & 63) + (j & 1) * 64;
            for (unsigned k = 0; k < 2; ++k) {
                unsigned side = k ^ (pass & 1);
                assert(*word(i, side) == tag(generation, i, side));
            }
        }
    }
}

static void populate(unsigned generation) {
    for (unsigned i = 0; i < regions; ++i) map_fresh(i, generation);
    verify(generation);
}

static void release_all(void) {
    for (unsigned i = 0; i < regions; ++i)
        assert(munmap(address(i), 2 * page) == 0);
}

static void child_run(unsigned generation) {
    verify(1);
    for (unsigned i = 0; i < regions; ++i) {
        unsigned side = (i ^ generation) & 1;
        // Break COW on one side, then replace just its neighbor.
        *word(i, side) = tag(generation, i, side);
        unsigned other = side ^ 1;
        void *p = (void *)word(i, other);
        assert(mprotect(p, page, PROT_READ) == 0);
        assert(*word(i, other) == tag(1, i, other));
        assert(munmap(p, page) == 0);
        assert(mmap(p, page, rw, MAP_ANONYMOUS | MAP_PRIVATE | MAP_FIXED_NOREPLACE,
                    -1, 0) == p);
        assert(*word(i, other) == 0);
        *word(i, other) = tag(generation, i, other);
    }
    verify(generation);
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--after-exec") == 0) {
        // The old mm had these exact addresses and different contents.
        populate(100);
        release_all();
        return 0;
    }
    populate(1);
    // Successive short-lived children encourage page-table root reuse.
    for (unsigned gen = 2; gen < 10; ++gen) {
        pid_t pid = fork();
        assert(pid >= 0);
        if (pid == 0) {
            child_run(gen);
            if (gen == 2) {
                char *args[] = { argv[0], "--after-exec", NULL };
                execv(argv[0], args);
                _exit(127);
            }
            _exit(0);
        }
        int status;
        assert(waitpid(pid, &status, 0) == pid);
        assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        verify(1);
    }
    release_all();
    populate(11);
    release_all();
    puts("PASS walk cache aliases, remap, fork and exec");
    return 0;
}
