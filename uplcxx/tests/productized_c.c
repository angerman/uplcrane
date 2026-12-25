/* productized_c.c — pure-C99 TU for the mixed C/C++ uplccxx test.
 *
 * Compiled by uplccxx with clang -std=c11 (or natively with the host
 * C compiler path inside clang++) against the freestanding headers
 * in uplcxx/include. Exercises <stdint.h>, <stddef.h>, <string.h>
 * from C. Deterministic integer results only.
 */
#include <stddef.h>
#include <stdint.h>
#include <string.h>

int uplc_c_probe(int seed) {
    char buf[32];
    memset(buf, 0, sizeof(buf));
    memcpy(buf, "uplc-c99", 8);
    buf[8] = '\0';

    int32_t acc = (int32_t)seed;
    acc += (int32_t)strlen(buf); /* 8 */
    acc += strcmp(buf, "uplc-c99") == 0 ? 1000 : -1000;
    acc += strncmp(buf, "uplc", 4) == 0 ? 100 : 0;
    acc += strncmp(buf, "uplc-c99x", 9) < 0 ? 7 : -7;

    const char *dash = strchr(buf, '-');
    acc += dash != NULL ? (int32_t)(dash - buf) : -1; /* 4 */
    acc += strchr(buf, '\0') == buf + 8 ? 5 : -5;

    char dst[16];
    memset(dst, 0, sizeof(dst));
    strcpy(dst, "ok");
    acc += dst[0] == 'o' && dst[1] == 'k' ? 10 : -10;
    strncpy(dst + 2, "xy", 2);
    acc += dst[2] == 'x' && dst[3] == 'y' ? 1 : -1;
    strncpy(dst + 4, "z", 4); /* zero-padded: dst[5..7] == 0 */
    acc += dst[4] == 'z' && dst[5] == 0 && dst[7] == 0 ? 3 : -3;

    acc += memcmp("abcd", "abce", 4) < 0 ? 50 : -50;
    acc += memcmp(buf, "uplc-c99", 8) == 0 ? 60 : -60;

    /* memmove with overlap: "abcd" -> shift right by 2. */
    char mv[8];
    memcpy(mv, "abcd", 4);
    memmove(mv + 2, mv, 4);
    acc += mv[2] == 'a' && mv[5] == 'd' ? 70 : -70;

    uint32_t u = (uint32_t)acc;
    u ^= 0x9e3779b9u;
    u *= 2654435761u;
    return (int)(int32_t)u;
}
