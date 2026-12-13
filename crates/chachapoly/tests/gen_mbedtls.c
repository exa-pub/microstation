/* Reference outputs of MbedTLS's own ChaCha20, Poly1305 and ChaCha20-Poly1305 on pseudo-random
 * inputs, for the host tests (`mbedtls.txt`). The inputs come from a xorshift32 generator that
 * src/tests.rs repeats; each line has what the test compares.
 *
 *   ./gen_mbedtls.sh > mbedtls.txt   (MbedTLS 3.6 sources of the mbedtls-rs-sys crate)
 */
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include "mbedtls/chacha20.h"
#include "mbedtls/poly1305.h"
#include "mbedtls/chachapoly.h"

static uint32_t x = 0x12345678;
static uint32_t rnd(void) { x ^= x << 13; x ^= x >> 17; x ^= x << 5; return x; }
static void fill(uint8_t *b, size_t n) { for (size_t i = 0; i < n; i++) b[i] = (uint8_t) rnd(); }
static uint64_t fnv(const uint8_t *b, size_t n) {
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < n; i++) { h ^= b[i]; h *= 0x100000001b3ULL; }
    return h;
}
static void hex(const uint8_t *b, size_t n) { for (size_t i = 0; i < n; i++) printf("%02x", b[i]); }

static uint8_t pt[20000], ct[20000];

int main(void) {
    static const size_t big[] = {255, 256, 257, 511, 1000, 1500, 4093, 16384, 16400};
    uint8_t key[32], nonce[12], aad[32], tag[16];
    /* AEAD: A len aad_len tag fnv(ct) */
    for (int i = 0; i < 160 + 9; i++) {
        size_t len = i < 160 ? (size_t) i : big[i - 160];
        size_t alen = rnd() % 24;
        fill(key, 32); fill(nonce, 12); fill(aad, alen); fill(pt, len);
        mbedtls_chachapoly_context c;
        mbedtls_chachapoly_init(&c);
        mbedtls_chachapoly_setkey(&c, key);
        mbedtls_chachapoly_encrypt_and_tag(&c, len, nonce, aad, alen, pt, ct, tag);
        mbedtls_chachapoly_free(&c);
        printf("A %zu %zu ", len, alen); hex(tag, 16); printf(" %016llx\n", (unsigned long long) fnv(ct, len));
    }
    /* Poly1305 with keys whose r has every bit the clamp allows: P len pattern tag */
    for (int i = 0; i < 120; i++) {
        size_t len = (size_t) (rnd() % 300);
        int pattern = i % 3; /* 0 random, 1 all ones, 2 random data of all-ones bytes */
        fill(key, 32);
        if (pattern == 1) memset(key, 0xff, 32);
        fill(pt, len);
        if (pattern == 2) memset(pt, 0xff, len);
        mbedtls_poly1305_mac(key, pt, len, tag);
        printf("P %zu %d ", len, pattern); hex(tag, 16); printf("\n");
    }
    /* ChaCha20 alone, counters near the wrap: C len counter fnv(ct) */
    for (int i = 0; i < 40; i++) {
        size_t len = (size_t) (rnd() % 700);
        uint32_t counter = i % 2 ? 0xfffffffeu - (rnd() % 4) : rnd();
        fill(key, 32); fill(nonce, 12); fill(pt, len);
        mbedtls_chacha20_crypt(key, nonce, counter, len, pt, ct);
        printf("C %zu %u %016llx\n", len, counter, (unsigned long long) fnv(ct, len));
    }
    return 0;
}
