/* string.h — freestanding string/memory functions for wasm32 guests.
 *
 * Implementations live in uplcxx/src/uplcxx_rt.cpp (wasm32 builds;
 * native builds use the host libc symbols with identical
 * prototypes). Usable from both C and C++ translation units.
 */
#ifndef UPLCXX_STRING_H
#define UPLCXX_STRING_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

void *memcpy(void *dst, const void *src, size_t n);
void *memset(void *dst, int v, size_t n);
void *memmove(void *dst, const void *src, size_t n);
int memcmp(const void *a, const void *b, size_t n);
size_t strlen(const char *s);
int strcmp(const char *a, const char *b);
int strncmp(const char *a, const char *b, size_t n);
char *strcpy(char *dst, const char *src);
char *strncpy(char *dst, const char *src, size_t n);
char *strchr(const char *s, int c);

#ifdef __cplusplus
}
#endif

#endif /* UPLCXX_STRING_H */
