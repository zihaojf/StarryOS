/* Link with the lwext4 CRC object built for the target architecture. */
#include <assert.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

extern uint32_t ext4_crc32c(uint32_t, const void *, uint32_t);
extern uint32_t ext4_crc32c_bit_delta(uint32_t);

static uint32_t reference(uint32_t crc, const unsigned char *p, size_t n) {
    while (n--) {
        crc ^= *p++;
        for (int i = 0; i < 8; ++i)
            crc = (crc >> 1) ^ ((0u - (crc & 1)) & 0x82f63b78u);
    }
    return crc;
}

static unsigned char pattern(unsigned kind, unsigned i) {
    switch (kind) {
    case 0: return 0;
    case 1: return 255;
    case 2: return (i & 128) ? 255 : 0;
    case 3: return i * 17;
    default: return i * i + i / 3;
    }
}

int main(void) {
    static unsigned char buf[4112];
    const unsigned lengths[] = {0, 1, 4, 7, 8, 9, 31, 63, 64, 65, 127, 255,
                                511, 512, 513, 4084, 4096};
    assert(~ext4_crc32c(~0u, "123456789", 9) == 0xe3069283);
    for (unsigned kind = 0; kind < 5; ++kind) {
        for (unsigned i = 0; i < sizeof(buf); ++i)
            buf[i] = pattern(kind, i);
        for (unsigned off = 0; off < 8; ++off)
            for (unsigned j = 0; j < sizeof(lengths) / sizeof(lengths[0]); ++j) {
                uint32_t seed = 0x3849ac67u * off + j;
                assert(reference(seed, buf + off, lengths[j]) ==
                       ext4_crc32c(seed, buf + off, lengths[j]));
            }
    }
    uint32_t delta = 0x82f63b78u;
    for (unsigned i = 0; i < 65536; ++i) {
        assert(ext4_crc32c_bit_delta(i) == delta);
        delta = (delta >> 1) ^ (0x82f63b78u & (0u - (delta & 1)));
    }
    puts("CRC-PASS");
    return 0;
}
