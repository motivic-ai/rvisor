// What the AT_HWCAP bits a guest is shown buy it. Each row runs the routine software picks when
// the bit is set and the one it falls back to when it is not, and says which one this process's
// auxv selects. Build: cc -O2 -static -moutline-atomics. Runs natively and under rvisor-warden --run.
#include <arm_acle.h>
#include <arm_neon.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <time.h>

extern _Bool __aarch64_have_lse_atomics;

static double now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1e9 + ts.tv_nsec;
}

static uint8_t buf[1 << 16], dst[1 << 16];

static uint64_t counter;
static double atomics(_Bool lse, long n) {
    __aarch64_have_lse_atomics = lse;
    double t = now_ns();
    for (long i = 0; i < n; i++) __atomic_fetch_add(&counter, 1, __ATOMIC_SEQ_CST);
    return (now_ns() - t) / n;
}

static uint32_t crc_table[256];
static uint32_t crc32c_sw(uint32_t c, const uint8_t *p, size_t n) {
    c = ~c;
    while (n--) c = crc_table[(c ^ *p++) & 0xff] ^ (c >> 8);
    return ~c;
}
__attribute__((target("+crc"))) static uint32_t crc32c_hw(uint32_t c, const uint8_t *p, size_t n) {
    c = ~c;
    for (; n >= 8; n -= 8, p += 8) {
        uint64_t v;
        memcpy(&v, p, 8);
        c = __crc32cd(c, v);
    }
    while (n--) c = __crc32cb(c, *p++);
    return ~c;
}

static const uint32_t K[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
};

#define ROR(x, n) (((x) >> (n)) | ((x) << (32 - (n))))
static void sha256_sw(uint32_t s[8], const uint8_t *p, size_t blocks) {
    for (; blocks--; p += 64) {
        uint32_t w[64], a = s[0], b = s[1], c = s[2], d = s[3], e = s[4], f = s[5], g = s[6], h = s[7];
        for (int i = 0; i < 16; i++)
            w[i] = (uint32_t)p[4 * i] << 24 | p[4 * i + 1] << 16 | p[4 * i + 2] << 8 | p[4 * i + 3];
        for (int i = 16; i < 64; i++)
            w[i] = w[i - 16] + (ROR(w[i - 15], 7) ^ ROR(w[i - 15], 18) ^ (w[i - 15] >> 3)) + w[i - 7] +
                   (ROR(w[i - 2], 17) ^ ROR(w[i - 2], 19) ^ (w[i - 2] >> 10));
        for (int i = 0; i < 64; i++) {
            uint32_t t1 = h + (ROR(e, 6) ^ ROR(e, 11) ^ ROR(e, 25)) + ((e & f) ^ (~e & g)) + K[i] + w[i];
            uint32_t t2 = (ROR(a, 2) ^ ROR(a, 13) ^ ROR(a, 22)) + ((a & b) ^ (a & c) ^ (b & c));
            h = g, g = f, f = e, e = d + t1, d = c, c = b, b = a, a = t1 + t2;
        }
        s[0] += a, s[1] += b, s[2] += c, s[3] += d, s[4] += e, s[5] += f, s[6] += g, s[7] += h;
    }
}
__attribute__((target("+crypto"))) static void sha256_hw(uint32_t s[8], const uint8_t *p, size_t blocks) {
    uint32x4_t s0 = vld1q_u32(s), s1 = vld1q_u32(s + 4);
    for (; blocks--; p += 64) {
        uint32x4_t a0 = s0, a1 = s1, m[4];
        for (int i = 0; i < 4; i++) m[i] = vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(p + 16 * i)));
        for (int i = 0; i < 16; i++) {
            uint32x4_t wk = vaddq_u32(m[i & 3], vld1q_u32(K + 4 * i)), t = s0;
            s0 = vsha256hq_u32(s0, s1, wk);
            s1 = vsha256h2q_u32(s1, t, wk);
            if (i < 12)
                m[i & 3] = vsha256su1q_u32(vsha256su0q_u32(m[i & 3], m[(i + 1) & 3]), m[(i + 2) & 3],
                                           m[(i + 3) & 3]);
        }
        s0 = vaddq_u32(s0, a0), s1 = vaddq_u32(s1, a1);
    }
    vst1q_u32(s, s0), vst1q_u32(s + 4, s1);
}

typedef void sha_fn(uint32_t[8], const uint8_t *, size_t);
static double sha(sha_fn *fn, int reps, uint32_t out[8]) {
    static const uint32_t iv[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                                   0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
    double t = now_ns();
    for (int r = 0; r < reps; r++) {
        memcpy(out, iv, 32);
        fn(out, buf, sizeof buf / 64);
    }
    return (now_ns() - t) / reps / sizeof buf;
}

typedef uint32_t crc_fn(uint32_t, const uint8_t *, size_t);
static double crc(crc_fn *fn, int reps, uint32_t *out) {
    double t = now_ns();
    uint32_t c = 0;
    for (int r = 0; r < reps; r++) c = fn(c, buf, sizeof buf);
    *out = c;
    return (now_ns() - t) / reps / sizeof buf;
}

int main(void) {
    unsigned long hw = getauxval(AT_HWCAP);
    uint64_t isar0;
    __asm__("mrs %0, id_aa64isar0_el1" : "=r"(isar0));
    int has_lse = ((isar0 >> 20) & 0xf) >= 2, has_crc = ((isar0 >> 16) & 0xf) >= 1,
        has_sha2 = ((isar0 >> 12) & 0xf) >= 1;
    for (size_t i = 0; i < sizeof buf; i++) buf[i] = (uint8_t)(i * 131 + 7);
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++) c = c & 1 ? (c >> 1) ^ 0x82f63b78 : c >> 1;
        crc_table[i] = c;
    }
    printf("auxv AT_HWCAP=%#lx (atomics %d, crc32 %d, sha2 %d, sve %d); hardware lse %d crc %d sha2 %d\n",
           hw, !!(hw & HWCAP_ATOMICS), !!(hw & HWCAP_CRC32), !!(hw & HWCAP_SHA2), !!(hw & HWCAP_SVE),
           has_lse, has_crc, has_sha2);
    printf("row               selected   with-bit      without-bit\n");

    _Bool auxv_lse = __aarch64_have_lse_atomics;
    long n = 20000000;
    double a_lse = has_lse ? atomics(1, n) : 0, a_llsc = atomics(0, n);
    __aarch64_have_lse_atomics = auxv_lse;
    printf("atomic_fetch_add  %-9s  %7.2f ns/op  %7.2f ns/op\n", auxv_lse ? "lse" : "ll/sc", a_lse, a_llsc);

    uint32_t c_hw = 0, c_sw = 0;
    double ch = has_crc ? crc(crc32c_hw, 2000, &c_hw) : 0, cs = crc(crc32c_sw, 200, &c_sw);
    if (has_crc) c_hw = crc32c_hw(0, buf, sizeof buf), c_sw = crc32c_sw(0, buf, sizeof buf);
    printf("crc32c 64KiB      %-9s  %7.3f ns/B   %7.3f ns/B   %s\n", hw & HWCAP_CRC32 ? "crc32cx" : "table",
           ch, cs, !has_crc || c_hw == c_sw ? "same" : "MISMATCH");

    uint32_t d_hw[8] = {0}, d_sw[8];
    double sh = has_sha2 ? sha(sha256_hw, 400, d_hw) : 0, ss = sha(sha256_sw, 100, d_sw);
    printf("sha256 64KiB      %-9s  %7.3f ns/B   %7.3f ns/B   %s\n", hw & HWCAP_SHA2 ? "sha256h" : "c",
           sh, ss, !has_sha2 || !memcmp(d_hw, d_sw, 32) ? "same" : "MISMATCH");

    void *(*volatile copy)(void *, const void *, size_t) = memcpy;
    int reps = 20000;
    double t = now_ns();
    for (int r = 0; r < reps; r++) copy(dst, buf, sizeof buf);
    printf("memcpy 64KiB      glibc      %7.3f ns/B   (one routine, chosen by glibc)\n",
           (now_ns() - t) / reps / sizeof buf);
    return 0;
}
