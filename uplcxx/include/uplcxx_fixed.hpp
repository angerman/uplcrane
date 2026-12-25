// uplcxx_fixed.hpp — deterministic signed 16.16 fixed-point math.
//
// Fixed16 wraps a raw int32 in Q16.16 format (1.0 == 65536). Every
// operation is integer-only and bit-identical on native and wasm32
// builds, and mul/div match UPLCrane's FixedMul16/FixedDiv16
// builtins exactly (src/runtime.rs, src/jit.rs, src/wasm_backend.rs):
//
//   FixedMul16: (int32)(((int64)a * b) >> 16)         (arithmetic shift)
//   FixedDiv16: if ((|a| >> 14) >= |b|) saturate to INT32_MIN/MAX by
//               sign(a^b), else (int32)(((int64)a << 16) / b)
//
// The saturating division branch means div never traps — not even
// for a zero divisor (x/0 saturates by the sign of x; 0/0 yields
// INT32_MAX, matching the builtin). add/sub/neg wrap modulo 2^32 via
// unsigned arithmetic (defined behavior, identical everywhere).
#pragma once

#include <cstdint>
#include <cstddef>

namespace uplcxx {

struct Fixed16 {
    int32_t raw_;

    constexpr Fixed16() : raw_(0) {}
    constexpr explicit Fixed16(int32_t raw) : raw_(raw) {}

    static constexpr Fixed16 from_raw(int32_t r) { return Fixed16(r); }
    static constexpr Fixed16 from_int(int32_t v) {
        return Fixed16((int32_t)((uint32_t)v << 16));
    }
    constexpr int32_t raw() const { return raw_; }
    constexpr int32_t to_int() const { return raw_ >> 16; }

    static constexpr uint32_t abs_u(int32_t v) {
        return v < 0 ? (uint32_t)(-(int64_t)v) : (uint32_t)v;
    }

    static constexpr Fixed16 add(Fixed16 a, Fixed16 b) {
        return Fixed16((int32_t)((uint32_t)a.raw_ + (uint32_t)b.raw_));
    }
    static constexpr Fixed16 sub(Fixed16 a, Fixed16 b) {
        return Fixed16((int32_t)((uint32_t)a.raw_ - (uint32_t)b.raw_));
    }
    static constexpr Fixed16 mul(Fixed16 a, Fixed16 b) {
        int64_t p = (int64_t)a.raw_ * (int64_t)b.raw_;
        return Fixed16((int32_t)(uint32_t)(p >> 16));
    }
    static constexpr Fixed16 div(Fixed16 a, Fixed16 b) {
        int32_t x = a.raw_;
        int32_t y = b.raw_;
        if ((abs_u(x) >> 14) >= abs_u(y)) {
            return Fixed16((x ^ y) < 0 ? INT32_MIN : INT32_MAX);
        }
        return Fixed16((int32_t)(uint32_t)(((int64_t)x << 16) / (int64_t)y));
    }
    // Saturating absolute value: |INT32_MIN| == INT32_MAX.
    static constexpr Fixed16 abs(Fixed16 a) {
        if (a.raw_ == INT32_MIN)
            return Fixed16(INT32_MAX);
        return a.raw_ < 0 ? Fixed16(-a.raw_) : a;
    }
    static constexpr Fixed16 min(Fixed16 a, Fixed16 b) {
        return b.raw_ < a.raw_ ? b : a;
    }
    static constexpr Fixed16 max(Fixed16 a, Fixed16 b) {
        return a.raw_ < b.raw_ ? b : a;
    }
    // Linear interpolation: a + (b - a) * t (t typically in [0, 1]).
    static constexpr Fixed16 lerp(Fixed16 a, Fixed16 b, Fixed16 t) {
        return add(a, mul(sub(b, a), t));
    }

    constexpr Fixed16 operator+(Fixed16 o) const { return add(*this, o); }
    constexpr Fixed16 operator-(Fixed16 o) const { return sub(*this, o); }
    constexpr Fixed16 operator*(Fixed16 o) const { return mul(*this, o); }
    constexpr Fixed16 operator/(Fixed16 o) const { return div(*this, o); }
    constexpr Fixed16 operator-() const {
        return Fixed16((int32_t)(0u - (uint32_t)raw_));
    }
    constexpr bool operator==(Fixed16 o) const { return raw_ == o.raw_; }
    constexpr bool operator!=(Fixed16 o) const { return raw_ != o.raw_; }
    constexpr bool operator<(Fixed16 o) const { return raw_ < o.raw_; }
    constexpr bool operator<=(Fixed16 o) const { return raw_ <= o.raw_; }
    constexpr bool operator>(Fixed16 o) const { return raw_ > o.raw_; }
    constexpr bool operator>=(Fixed16 o) const { return raw_ >= o.raw_; }
    Fixed16 &operator+=(Fixed16 o) {
        *this = add(*this, o);
        return *this;
    }
    Fixed16 &operator-=(Fixed16 o) {
        *this = sub(*this, o);
        return *this;
    }
    Fixed16 &operator*=(Fixed16 o) {
        *this = mul(*this, o);
        return *this;
    }
    Fixed16 &operator/=(Fixed16 o) {
        *this = div(*this, o);
        return *this;
    }
};

} // namespace uplcxx

// Convenience alias so guests may spell the type ::Fixed16 as well.
using uplcxx::Fixed16;
