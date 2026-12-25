/* limits.h — freestanding numeric limits for wasm32 guests.
 *
 * short/int are 16/32-bit on every supported target; long follows
 * __LONG_WIDTH__ (32 on wasm32, 64 on native LP64) and long long is
 * always 64-bit. Usable from both C and C++ translation units.
 */
#ifndef UPLCXX_LIMITS_H
#define UPLCXX_LIMITS_H

#ifndef CHAR_BIT
#define CHAR_BIT 8
#endif
#ifdef __CHAR_UNSIGNED__
#ifndef CHAR_MIN
#define CHAR_MIN 0
#endif
#ifndef CHAR_MAX
#define CHAR_MAX 255
#endif
#else
#ifndef CHAR_MIN
#define CHAR_MIN (-128)
#endif
#ifndef CHAR_MAX
#define CHAR_MAX 127
#endif
#endif
#ifndef SCHAR_MIN
#define SCHAR_MIN (-128)
#endif
#ifndef SCHAR_MAX
#define SCHAR_MAX 127
#endif
#ifndef UCHAR_MAX
#define UCHAR_MAX 255
#endif
#ifndef SHRT_MIN
#define SHRT_MIN (-32768)
#endif
#ifndef SHRT_MAX
#define SHRT_MAX 32767
#endif
#ifndef USHRT_MAX
#define USHRT_MAX 65535
#endif
#ifndef INT_MIN
#define INT_MIN (-2147483647 - 1)
#endif
#ifndef INT_MAX
#define INT_MAX 2147483647
#endif
#ifndef UINT_MAX
#define UINT_MAX 4294967295U
#endif
#if defined(__LONG_WIDTH__) && __LONG_WIDTH__ == 64
#ifndef LONG_MIN
#define LONG_MIN (-9223372036854775807L - 1L)
#endif
#ifndef LONG_MAX
#define LONG_MAX 9223372036854775807L
#endif
#ifndef ULONG_MAX
#define ULONG_MAX 18446744073709551615UL
#endif
#else
#ifndef LONG_MIN
#define LONG_MIN (-2147483647L - 1L)
#endif
#ifndef LONG_MAX
#define LONG_MAX 2147483647L
#endif
#ifndef ULONG_MAX
#define ULONG_MAX 4294967295UL
#endif
#endif
#ifndef LLONG_MIN
#define LLONG_MIN (-9223372036854775807LL - 1LL)
#endif
#ifndef LLONG_MAX
#define LLONG_MAX 9223372036854775807LL
#endif
#ifndef ULLONG_MAX
#define ULLONG_MAX 18446744073709551615ULL
#endif
#ifndef MB_LEN_MAX
#define MB_LEN_MAX 16
#endif

#endif /* UPLCXX_LIMITS_H */
