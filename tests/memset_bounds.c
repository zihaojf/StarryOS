/*
 * Build from the repository root with its RISC-V musl cross toolchain.
 * Set target=loongarch64-linux-musl for LoongArch.
 *
 * target=riscv64-linux-musl
 * ext4=vendor/lwext4_rust-0.2.0/c/lwext4
 * obj=$(mktemp)
 * "$target-gcc" -O2 -ffreestanding -ffunction-sections -fdata-sections \
 *     -DCONFIG_USE_DEFAULT_CFG=1 -DLWEXT4_ULIBC -Dmemset=candidate_fill \
 *     -I"$ext4/include" -c "$ext4/src/ulibc.c" -o "$obj"
 * "$target-objcopy" --keep-global-symbol=candidate_fill "$obj"
 * "$target-gcc" -O2 -static -Wl,--gc-sections tests/memset_bounds.c \
 *     "$obj" -o "/tmp/memset-bounds-$target"
 * rm "$obj"
 *
 * Run the resulting executable on the matching architecture. Renaming the
 * tested symbol keeps libc initialization and the reference byte comparisons
 * independent from the kernel routine.
 */
#include <stddef.h>
#include <stdio.h>
#include <sys/mman.h>
#include <unistd.h>

extern void *candidate_fill(void *dest, int value, size_t size);

static int check_fill(unsigned char *base, size_t capacity, size_t offset,
                      size_t size, int value)
{
    const unsigned char byte = (unsigned char)value;
    const unsigned char marker = byte ^ 0xff;
    const size_t start = offset > 16 ? offset - 16 : 0;
    const size_t end = offset + size + 16 < capacity ? offset + size + 16 : capacity;

    for (size_t i = start; i < end; ++i)
        base[i] = marker;
    if (candidate_fill(base + offset, value, size) != base + offset)
        return 1;
    for (size_t i = start; i < end; ++i) {
        const unsigned char expected = i >= offset && i < offset + size ? byte : marker;
        if (base[i] != expected)
            return 1;
    }
    return 0;
}

int main(void)
{
    static const size_t large[] = {
        127, 128, 129, 255, 256, 257, 511, 512, 513,
        1023, 2047, 4095, 4096, 4097, 8191, 8192
    };
    static const int values[] = { 0, 1, 0x55, 0xaa, 0xff, 0x100, -127, 0x12345 };
    const size_t page = (size_t)sysconf(_SC_PAGESIZE);
    const size_t capacity = 3 * page;
    unsigned char *mapping = mmap(NULL, 5 * page, PROT_NONE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (mapping == MAP_FAILED)
        return 1;
    unsigned char *base = mapping + page;
    if (mprotect(base, capacity, PROT_READ | PROT_WRITE))
        return 1;

    // A zero-length request at the guard boundary must not access the guard.
    if (candidate_fill(base + capacity, 0x81, 0) != base + capacity)
        return 1;

    unsigned tests = 0;
    for (size_t i = 0; i < 97 + sizeof(large) / sizeof(large[0]); ++i) {
        const size_t size = i < 97 ? i : large[i - 97];
        if (size + 32 > capacity)
            continue;
        for (size_t align = 0; align < 16; ++align) {
            const size_t offsets[] = { align, capacity - size - align, page - 16 + align };
            for (size_t j = 0; j < sizeof(offsets) / sizeof(offsets[0]); ++j) {
                if (offsets[j] + size > capacity)
                    continue;
                for (size_t v = 0; v < sizeof(values) / sizeof(values[0]); ++v) {
                    if (check_fill(base, capacity, offsets[j], size, values[v])) {
                        fprintf(stderr, "fill mismatch at offset %zu, size %zu, value %d\n",
                                offsets[j], size, values[v]);
                        return 1;
                    }
                    ++tests;
                }
            }
        }
    }
    if (munmap(mapping, 5 * page))
        return 1;
    printf("MEMSET_BOUNDS_OK %u checks\n", tests);
    return 0;
}
