/* stddef.h — freestanding size_t/ptrdiff_t/nullptr_t/offsetof.
 *
 * Types come from compiler builtins, so this header works with
 * -nostdlib and on native builds alike. Usable from C and C++.
 */
#ifndef UPLCXX_STDDEF_H
#define UPLCXX_STDDEF_H

typedef __SIZE_TYPE__ size_t;
typedef __PTRDIFF_TYPE__ ptrdiff_t;

#ifdef __cplusplus
typedef decltype(nullptr) nullptr_t;
#endif

#ifndef NULL
#ifdef __cplusplus
#define NULL __null
#else
#define NULL ((void *)0)
#endif
#endif

#ifndef offsetof
#define offsetof(type, member) __builtin_offsetof(type, member)
#endif

#endif /* UPLCXX_STDDEF_H */
