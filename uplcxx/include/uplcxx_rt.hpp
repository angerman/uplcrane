// uplcxx_rt.hpp — freestanding C++17/20 runtime for wasm32 guests.
//
// Zero libc/libstdc++ dependencies: deterministic bump + free-list
// allocator (same block layout as doom/c/doom_guest.c), global
// operator new/delete (incl. C++14 sized delete), __cxa_pure_virtual,
// __cxa_atexit no-op, and memcpy/memset/memmove/memcmp on wasm32.
// Compile guests with:
//   -fno-exceptions -fno-rtti -fno-threadsafe-statics -nostdlib
//
// Standard-name freestanding headers (<new>, <cstdint>, <cstring>,
// <algorithm>, uplcxx_fixed.hpp, uplcxx_fb.hpp, ...) live alongside
// this header in uplcxx/include and are usable via -I uplcxx/include.
#pragma once

// <new> provides std::nothrow_t / std::nothrow / std::align_val_t and
// the global operator new/delete declarations (ours via -I, else the
// host's — both spell the same types/signatures).
#include <new>

typedef __SIZE_TYPE__ size_t;
typedef __UINTPTR_TYPE__ uintptr_t;
typedef __UINT32_TYPE__ uint32_t;
typedef __INT32_TYPE__ int32_t;
typedef __UINT64_TYPE__ uint64_t;
typedef __INT64_TYPE__ int64_t;
typedef __UINT8_TYPE__ uint8_t;
typedef __INT8_TYPE__ int8_t;

namespace std {
typedef ::size_t size_t;
} // namespace std

namespace uplcxx {

// Deterministic allocator (wasm heap: [0x100000, 0xF00000); native: a
// static array with identical block layout/sizes).
void *malloc(size_t n);
void free(void *p) noexcept;
void *calloc(size_t n, size_t sz);
void *memalign(size_t alignment, size_t n);
// Reset bump pointer + free list. Call from guest init before any
// allocation (global constructors must not allocate, or allocate only
// after this runs — see run_constructors ordering note in the .cpp).
void heap_reset() noexcept;

// Run wasm global constructors (__wasm_call_ctors) exactly once.
// wasm2uplc ignores the wasm start section, so the guest init entry
// point must call this explicitly. No-op on native builds, where the
// host C runtime has already run static constructors before main.
void run_constructors() noexcept;

} // namespace uplcxx

// C-linkage aliases matching the doom_guest.c naming.
extern "C" {
void *uplcxx_malloc(size_t n);
void uplcxx_free(void *p) noexcept;
void uplcxx_heap_reset() noexcept;
void uplcxx_run_ctors() noexcept;
}
