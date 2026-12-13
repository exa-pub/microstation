/* MBEDTLS_POLY1305_ALT (station-mbedtls.h): the context of crates/chachapoly (src/alt.rs), the
 * layout of MbedTLS's own. */
#ifndef STATION_POLY1305_ALT_H
#define STATION_POLY1305_ALT_H
#include <stddef.h>
#include <stdint.h>
typedef struct mbedtls_poly1305_context {
    uint32_t MBEDTLS_PRIVATE(r)[4];
    uint32_t MBEDTLS_PRIVATE(s)[4];
    uint32_t MBEDTLS_PRIVATE(acc)[5];            /* in 26-bit limbs */
    uint8_t MBEDTLS_PRIVATE(queue)[16];
    size_t MBEDTLS_PRIVATE(queue_len);
} mbedtls_poly1305_context;
#endif
