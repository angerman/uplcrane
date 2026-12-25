// cpp_stress.cpp — C++17 stress guest for uplccxx / wasm2uplc.
//
// One TU, two builds:
//   wasm32 (via uplccxx): exports doom_guest_init/tick/fb_ptr/gametic
//     (the wasm2uplc host protocol; see doom/ README).
//   native (tests/cpp_stress_main.cpp): same exports driven by main(),
//     the deterministic oracle for the checksum asserted in Rust.
//
// Coverage: classes/encapsulation, ctors/dtors (RAII), single +
// multiple inheritance, virtuals/vtables (call_indirect, virtual
// destructor, MI this-adjustment), templates (FixedVec<T,N>, Span<T>),
// Fixed16 fixed-point (Red-Alert-style 16.16 math), operator
// overloading, references, constexpr, capturing/non-capturing
// lambdas, new/delete/new[]/delete[] (+sized delete), static global
// constructors (__wasm_call_ctors via uplcxx_run_ctors), function-local
// statics, and a 100-tic deterministic RTS movement + 320x200 palette
// blit benchmark. All checksum math is integer/FNV — bit-identical
// native vs wasm32 by construction.
#include "uplcxx_rt.hpp"

// ---------------------------------------------------------------- checksum
static uint32_t g_checksum;
static void mix(int32_t v) {
    g_checksum = g_checksum * 2654435761u ^ (uint32_t)v;
}
static void mix_u(uint32_t v) {
    g_checksum = g_checksum * 2654435761u ^ v;
}

// ------------------------------------------------------------------ Fixed16
// 16.16 fixed point, mimicking Red Alert engine math (there: 256-scale
// Fixed; here: full signed 16.16 for a wider stress surface).
class Fixed16 {
    int32_t raw_;

  public:
    constexpr Fixed16() : raw_(0) {}
    constexpr explicit Fixed16(int32_t raw) : raw_(raw) {}
    static constexpr Fixed16 from_int(int32_t v) { return Fixed16(v << 16); }
    static constexpr Fixed16 from_raw(int32_t r) { return Fixed16(r); }
    constexpr int32_t raw() const { return raw_; }
    constexpr int32_t to_int() const { return raw_ >> 16; }

    constexpr Fixed16 operator+(Fixed16 o) const { return Fixed16(raw_ + o.raw_); }
    constexpr Fixed16 operator-(Fixed16 o) const { return Fixed16(raw_ - o.raw_); }
    constexpr Fixed16 operator-() const { return Fixed16(-raw_); }
    constexpr Fixed16 operator*(Fixed16 o) const {
        return Fixed16((int32_t)(((int64_t)raw_ * o.raw_) >> 16));
    }
    constexpr Fixed16 operator/(Fixed16 o) const {
        return Fixed16((int32_t)(((int64_t)raw_ << 16) / o.raw_));
    }
    constexpr bool operator==(Fixed16 o) const { return raw_ == o.raw_; }
    constexpr bool operator!=(Fixed16 o) const { return raw_ != o.raw_; }
    constexpr bool operator<(Fixed16 o) const { return raw_ < o.raw_; }
    constexpr bool operator>(Fixed16 o) const { return raw_ > o.raw_; }
    Fixed16 &operator+=(Fixed16 o) {
        raw_ += o.raw_;
        return *this;
    }
};

static_assert(Fixed16::from_int(3).raw() == (3 << 16), "from_int");
static_assert((Fixed16::from_int(2) * Fixed16::from_int(3)).to_int() == 6, "mul");
static_assert((Fixed16::from_int(7) / Fixed16::from_int(2)).raw() ==
                  ((7 << 16) / 2),
              "div");
constexpr Fixed16 kGravity = Fixed16::from_raw(0x30000); // 3.0 in 16.16

struct Vec2 {
    Fixed16 x, y;
    constexpr Vec2() : x(), y() {}
    constexpr Vec2(Fixed16 x_, Fixed16 y_) : x(x_), y(y_) {}
    Vec2 operator+(const Vec2 &o) const { return Vec2(x + o.x, y + o.y); }
    bool operator==(const Vec2 &o) const { return x == o.x && y == o.y; }
};

// ----------------------------------------------------------------- templates
template <typename T, size_t N> class FixedVec {
    T data_[N];
    size_t len_ = 0;

  public:
    bool push_back(const T &v) {
        if (len_ >= N)
            return false;
        data_[len_++] = v;
        return true;
    }
    T &operator[](size_t i) { return data_[i]; }
    const T &operator[](size_t i) const { return data_[i]; }
    size_t size() const { return len_; }
    T sum() const {
        T s{};
        for (size_t i = 0; i < len_; i++)
            s = s + data_[i];
        return s;
    }
};

template <typename T> class Span {
    const T *p_;
    size_t n_;

  public:
    constexpr Span(const T *p, size_t n) : p_(p), n_(n) {}
    constexpr const T *begin() const { return p_; }
    constexpr const T *end() const { return p_ + n_; }
    constexpr size_t size() const { return n_; }
    const T &operator[](size_t i) const { return p_[i]; }
};

template <typename T> static int32_t span_sum_i(Span<T> s) {
    int32_t acc = 0;
    for (const T *p = s.begin(); p != s.end(); ++p)
        acc += (int32_t)*p;
    return acc;
}

// ------------------------------------------------------- RAII helper objects
static int32_t g_alive_units;
static int32_t g_guard_live;

class ScopeGuard {
  public:
    ScopeGuard() { g_guard_live++; }
    ~ScopeGuard() { g_guard_live--; }
    ScopeGuard(const ScopeGuard &) = delete;
    ScopeGuard &operator=(const ScopeGuard &) = delete;
};

// Owns a heap buffer; destructor frees it (delete[] path).
class Owner {
    uint8_t *p_;
    size_t n_;

  public:
    explicit Owner(size_t n) : p_(new uint8_t[n]), n_(n) {
        for (size_t i = 0; i < n_; i++)
            p_[i] = 0;
    }
    ~Owner() { delete[] p_; }
    Owner(const Owner &) = delete;
    Owner &operator=(const Owner &) = delete;
    uint8_t *data() { return p_; }
    const uint8_t *data() const { return p_; }
    size_t size() const { return n_; }
};

// ------------------------------------------------------------ unit hierarchy
class Unit {
    int32_t hp_; // private: encapsulation exercised via accessors below

  protected:
    int32_t id_;
    Fixed16 x_, y_, vx_, vy_;

  public:
    Unit(int32_t id, Fixed16 x, Fixed16 y, Fixed16 vx, Fixed16 vy, int32_t hp)
        : hp_(hp), id_(id), x_(x), y_(y), vx_(vx), vy_(vy) {
        g_alive_units++;
    }
    virtual ~Unit() { g_alive_units--; }

    virtual int32_t score() const = 0;
    virtual int32_t palette() const = 0;
    virtual int32_t kind() const = 0;

    int32_t hp() const { return hp_; }
    void damage(int32_t d) { hp_ -= d; }
    Fixed16 x() const { return x_; }
    Fixed16 y() const { return y_; }
    int32_t id() const { return id_; }
    bool operator<(const Unit &o) const { return id_ < o.id_; }

    // One deterministic move on the 320x200 field with wall bounce.
    void move() {
        x_ += vx_;
        y_ += vy_;
        if (x_ < Fixed16::from_raw(0)) {
            x_ = -x_;
            vx_ = -vx_;
        }
        if (x_ > Fixed16::from_int(320)) {
            x_ = Fixed16::from_int(640) - x_;
            vx_ = -vx_;
        }
        if (y_ < Fixed16::from_raw(0)) {
            y_ = -y_;
            vy_ = -vy_;
        }
        if (y_ > Fixed16::from_int(200)) {
            y_ = Fixed16::from_int(400) - y_;
            vy_ = -vy_;
        }
    }
};

class Infantry : public Unit {
  public:
    Infantry(int32_t id, Fixed16 x, Fixed16 y, Fixed16 vx, Fixed16 vy, int32_t hp)
        : Unit(id, x, y, vx, vy, hp) {}
    int32_t score() const override { return hp() * 3 + id_ * 7; }
    int32_t palette() const override { return 32; }
    int32_t kind() const override { return 1; }
};

class Vehicle : public Unit {
  protected:
    Vehicle(int32_t id, Fixed16 x, Fixed16 y, Fixed16 vx, Fixed16 vy, int32_t hp)
        : Unit(id, x, y, vx, vy, hp) {}

  public:
    int32_t speed_score() const { return vx_.to_int() * 11 + vy_.to_int() * 13; }
};

class Tank : public Vehicle {
  public:
    Tank(int32_t id, Fixed16 x, Fixed16 y, Fixed16 vx, Fixed16 vy, int32_t hp)
        : Vehicle(id, x, y, vx, vy, hp) {}
    int32_t score() const override { return hp() * 5 + speed_score() + id_; }
    int32_t palette() const override { return 96; }
    int32_t kind() const override { return 2; }
};

class Boat : public Unit {
  public:
    Boat(int32_t id, Fixed16 x, Fixed16 y, Fixed16 vx, Fixed16 vy, int32_t hp)
        : Unit(id, x, y, vx, vy, hp) {}
    int32_t score() const override { return hp() * 4 + hull() + id_ * 2; }
    int32_t palette() const override { return 160; }
    int32_t kind() const override { return 3; }

  private:
    int32_t hull() const { return 42; }
};

// Multiple inheritance: Tank (Vehicle->Unit) + Boat (Unit) — two Unit
// subobjects, MI this-adjustment thunks in both vtables.
class Amphibious : public Tank, public Boat {
  public:
    Amphibious(int32_t id, Fixed16 x, Fixed16 y, Fixed16 vx, Fixed16 vy, int32_t hp)
        : Tank(id, x, y, vx, vy, hp), Boat(id + 1000, x, y, vx, vy, hp / 2) {}
    int32_t score() const override { return Tank::score() + Boat::score(); }
    int32_t palette() const override { return 200; }
    int32_t kind() const override { return 4; }
};

// ------------------------------------------- static global constructors
// These run via __wasm_call_ctors (wasm) / host CRT (native) before
// guest init; the checksum proves they ran exactly once.
struct GlobalRegistry {
    int32_t magic;
    int32_t constructed;
    GlobalRegistry() : magic(0x43505031), constructed(1) { magic += 7; }
};
static GlobalRegistry g_registry;

struct Seeder {
    FixedVec<int32_t, 4> v;
    Seeder() {
        v.push_back(11);
        v.push_back(22);
        v.push_back(33);
        v.push_back(44);
    }
};
static Seeder g_seeder;

// Function-local static (magic static; -fno-threadsafe-statics: no guard).
static int32_t local_static_probe() {
    static Fixed16 acc = Fixed16::from_int(5);
    acc += Fixed16::from_int(1);
    return acc.to_int();
}

// --------------------------------------------------------------------- world
static const int32_t kFieldW = 320;
static const int32_t kFieldH = 200;
static const int32_t kTics = 100;

struct World {
    Owner fb;
    Unit *units[24];
    int32_t n;
    int32_t tic;

    World() : fb((size_t)kFieldW * kFieldH), n(0), tic(0) {
        for (int32_t i = 0; i < 24; i++)
            units[i] = nullptr;
    }
    ~World() {
        for (int32_t i = 0; i < n; i++)
            delete units[i]; // virtual dtor via Unit*
    }
    World(const World &) = delete;
    World &operator=(const World &) = delete;

    void add(Unit *u) { units[n++] = u; }

    void step() {
        tic++;
        uint8_t *f = fb.data();
        // Palette sky gradient.
        for (int32_t y = 0; y < kFieldH; y++)
            for (int32_t x = 0; x < kFieldW; x++)
                f[y * kFieldW + x] = (uint8_t)(((x * 3 + y * 7) & 31) + 16);
        // Move + virtual score/palette dispatch per unit.
        for (int32_t i = 0; i < n; i++) {
            Unit *u = units[i];
            u->move();
            mix(u->score());
            mix(u->palette() * 1000 + u->kind());
            int32_t px = u->x().to_int();
            int32_t py = u->y().to_int();
            uint8_t pal = (uint8_t)u->palette();
            for (int32_t dy = 0; dy < 4; dy++)
                for (int32_t dx = 0; dx < 4; dx++) {
                    int32_t xx = px + dx, yy = py + dy;
                    if (xx >= 0 && xx < kFieldW && yy >= 0 && yy < kFieldH)
                        f[yy * kFieldW + xx] = pal;
                }
        }
        // FNV-1a over the framebuffer.
        uint32_t h = 2166136261u;
        size_t total = fb.size();
        for (size_t i = 0; i < total; i++) {
            h ^= f[i];
            h *= 16777619u;
        }
        mix_u(h);
        mix(tic);
    }
};

static World *g_world;

// Deterministic LCG (no libc rand).
static uint32_t g_lcg = 12345;
static uint32_t lcg_next() {
    g_lcg = g_lcg * 1664525u + 1013904223u;
    return g_lcg >> 8;
}

static Unit *make_unit(int32_t slot) {
    int32_t id = 100 + slot;
    Fixed16 x = Fixed16::from_int(10 + (int32_t)(lcg_next() % 300));
    Fixed16 y = Fixed16::from_int(10 + (int32_t)(lcg_next() % 180));
    Fixed16 vx = Fixed16::from_raw(((int32_t)(lcg_next() % 161) - 80) * 257);
    Fixed16 vy = Fixed16::from_raw(((int32_t)(lcg_next() % 161) - 80) * 257);
    int32_t hp = 50 + (int32_t)(lcg_next() % 100);
    switch (slot % 4) {
    case 0:
        return new Infantry(id, x, y, vx, vy, hp);
    case 1:
        return new Tank(id, x, y, vx, vy, hp);
    case 2:
        return new Boat(id, x, y, vx, vy, hp);
    default: {
        // Amphibious -> Unit is ambiguous (two Unit bases); go via the
        // primary Tank base, which converts unambiguously.
        Tank *t = new Amphibious(id, x, y, vx, vy, hp);
        return t;
    }
    }
}

// ------------------------------------------------------------ feature checks
// Everything here mixes into g_checksum; every allocation is freed so
// the World built afterwards starts from a clean bump pointer.
static void feature_checks() {
    // Static global constructors ran (exactly once).
    mix(g_registry.magic);
    mix(g_registry.constructed);
    mix(g_seeder.v.sum());      // 11+22+33+44
    mix((int32_t)g_seeder.v.size());

    // Fixed16 arithmetic + constexpr + Vec2 operators + references.
    Fixed16 a = Fixed16::from_int(7) / Fixed16::from_int(2); // 3.5
    Fixed16 b = a * Fixed16::from_int(4);                    // 14
    mix(b.raw());
    mix((Fixed16::from_int(3) + kGravity).raw());
    mix(-Fixed16::from_int(2) == Fixed16::from_int(-2) ? 777 : -777);
    Vec2 v1(Fixed16::from_int(1), Fixed16::from_int(2));
    Vec2 v2(Fixed16::from_int(3), Fixed16::from_int(4));
    Vec2 v3 = v1 + v2;
    mix(v3.x.raw() + v3.y.raw());
    mix(v3 == Vec2(Fixed16::from_int(4), Fixed16::from_int(6)) ? 555 : -555);
    Fixed16 &aref = a;
    aref += Fixed16::from_int(1);
    mix(a.raw());

    // IEEE float sanity (bit patterns are cross-platform stable).
    float f = 1.5f * 2.0f + 0.25f;
    union {
        float f;
        uint32_t u;
    } fu;
    fu.f = f;
    mix_u(fu.u >> 8);
    double d = 2.5 * 4.0 - 1.0;
    union {
        double d;
        uint64_t u;
    } du;
    du.d = d;
    mix_u((uint32_t)(du.u >> 20));

    // Templates: FixedVec (int + Fixed16 instantiations), Span.
    FixedVec<int32_t, 16> iv;
    for (int32_t i = 0; i < 10; i++)
        iv.push_back(i * i);
    mix(iv.sum()); // 285
    FixedVec<Fixed16, 8> fv;
    fv.push_back(Fixed16::from_int(1));
    fv.push_back(Fixed16::from_raw(0x8000)); // 0.5
    fv.push_back(Fixed16::from_int(2));
    mix(fv.sum().raw());
    const int32_t table[5] = {4, 8, 15, 16, 23};
    Span<int32_t> sp(table, 5);
    mix(span_sum_i<int32_t>(sp)); // 66
    mix(sp[2]);

    // Lambdas: capturing accumulates, non-capturing converts to fn ptr.
    int32_t acc = 100;
    auto add_cap = [&acc](int32_t v) { acc += v; };
    add_cap(1);
    add_cap(2);
    add_cap(3); // acc = 106
    mix(acc);
    auto sq = [](int32_t v) { return v * v; };
    mix(sq(9)); // 81
    int32_t (*fp)(int32_t) = [](int32_t v) { return v + 3; };
    mix(fp(39)); // 42

    // RAII scope guards.
    int32_t before = g_guard_live;
    {
        ScopeGuard g1;
        mix(g_guard_live - before); // 1
        {
            ScopeGuard g2;
            mix(g_guard_live - before); // 2
        }
        mix(g_guard_live - before); // 1 again
    }
    mix(g_guard_live - before); // 0

    // Heap: scalar new/delete, array new[]/delete[], sized delete path.
    int32_t *scalar = new int32_t(1234);
    mix(*scalar);
    delete scalar;
    Fixed16 *one = new Fixed16(Fixed16::from_int(9));
    mix(one->raw());
    delete one;
    int32_t *arr = new int32_t[13];
    int32_t arr_sum = 0;
    for (int32_t i = 0; i < 13; i++) {
        arr[i] = i * 7 - 3;
        arr_sum += arr[i];
    }
    mix(arr_sum);
    delete[] arr;
    Owner small(64);
    small.data()[63] = 0xAB;
    mix(small.data()[63]);

    // Virtual dispatch + virtual destructor through base pointers,
    // incl. multiple inheritance (Amphibious via Tank base).
    int32_t alive0 = g_alive_units;
    Unit *u1 = new Infantry(1, Fixed16::from_int(1), Fixed16::from_int(2),
                            Fixed16::from_raw(1), Fixed16::from_raw(2), 10);
    Unit *u2 = new Tank(2, Fixed16::from_int(3), Fixed16::from_int(4),
                        Fixed16::from_int(5), Fixed16::from_int(6), 20);
    Tank *u3t = new Amphibious(3, Fixed16::from_int(7), Fixed16::from_int(8),
                               Fixed16::from_int(1), Fixed16::from_int(1), 30);
    Unit *u3 = u3t;
    mix(u1->score());
    mix(u2->score());
    mix(u3->score());
    mix(u1->kind() * 100 + u2->kind() * 10 + u3->kind());
    mix(u1->palette() + u2->palette() + u3->palette());
    mix(u1 < u2 ? 111 : -111); // operator< by id
    mix(g_alive_units - alive0); // 1 + 1 + 2 Unit subobjects = 4
    delete u1;
    delete u2;
    delete u3t; // Tank* delete: virtual dtor, MI cleanup
    mix(g_alive_units - alive0); // 0

    // Encapsulation: damage through public API only.
    Infantry grunt(9, Fixed16::from_int(0), Fixed16::from_int(0),
                   Fixed16::from_raw(0), Fixed16::from_raw(0), 100);
    grunt.damage(37);
    mix(grunt.hp()); // 63

    // Function-local static counter.
    mix(local_static_probe()); // 6
    mix(local_static_probe()); // 7
}

// ------------------------------------------------------------------- exports
extern "C" void doom_guest_init(const void * /*wad_ptr*/, int /*wad_len*/) {
    uplcxx::run_constructors(); // __wasm_call_ctors on wasm32
    uplcxx::heap_reset();
    g_checksum = 2166136261u;
    g_alive_units = 0;
    g_guard_live = 0;
    g_lcg = 12345;
    feature_checks();
    g_world = new World();
    for (int32_t i = 0; i < 24; i++)
        g_world->add(make_unit(i));
    mix(g_alive_units); // 18 single-base + 6 amphibious x2 = 30
}

extern "C" int doom_guest_tick(int /*tic_num*/) {
    if (!g_world)
        return 0;
    g_world->step();
    return (int32_t)g_checksum;
}

extern "C" void *doom_guest_fb_ptr() {
    return g_world ? (void *)g_world->fb.data() : nullptr;
}

extern "C" int doom_guest_gametic() { return g_world ? g_world->tic : 0; }
