// uplcxx_rt.hpp — freestanding C++17/20 runtime for wasm32 guests.
//
// Zero libc/libstdc++ dependencies: deterministic bump + free-list
// allocator (same block layout as doom/c/doom_guest.c), global
// operator new/delete (incl. C++14 sized delete), __cxa_pure_virtual,
// __cxa_atexit no-op, and memcpy/memset/memmove/memcmp on wasm32.
// Compile guests with:
//   -fno-exceptions -fno-rtti -fno-threadsafe-statics -nostdlib
#pragma once

// Compiler-provided types only: no libc/libstdc++ headers exist in the
// wasm32 -nostdlib build (same reason doom_guest.c avoids includes).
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
struct nothrow_t {
    explicit nothrow_t() = default;
};
inline constexpr nothrow_t nothrow{};
#if defined(__cpp_aligned_new) && __cpp_aligned_new >= 201606L
enum class align_val_t : size_t {};
#endif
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

// Global allocation functions (declared here so -nostdlib guests see
// them without <new> from libstdc++).
void *operator new(size_t n);
void *operator new[](size_t n);
void *operator new(size_t n, const std::nothrow_t &) noexcept;
void *operator new[](size_t n, const std::nothrow_t &) noexcept;
void operator delete(void *p) noexcept;
void operator delete[](void *p) noexcept;
void operator delete(void *p, size_t) noexcept;   // C++14 sized delete
void operator delete[](void *p, size_t) noexcept; // C++14 sized delete

#if defined(__cpp_aligned_new) && __cpp_aligned_new >= 201606L
void *operator new(size_t n, std::align_val_t a);
void *operator new[](size_t n, std::align_val_t a);
void operator delete(void *p, std::align_val_t) noexcept;
void operator delete[](void *p, std::align_val_t) noexcept;
#endif
