// cpp_stress_main.cpp — native oracle driver for cpp_stress.cpp.
//
// Built with the host clang++ (same flags minus --target=wasm32):
//   clang++ -O2 -std=c++17 -fno-exceptions -fno-rtti \
//       -fno-threadsafe-statics -fno-builtin -w \
//       -I uplcxx/include uplcxx/tests/cpp_stress.cpp \
//       uplcxx/tests/cpp_stress_main.cpp uplcxx/src/uplcxx_rt.cpp \
//       -o uplcxx/build/cpp_stress_ref
// Prints the final checksum (tick return after 100 tics) and an
// FNV-1a hash of the 320x200 palette framebuffer. The UPLCrane run
// must reproduce both exactly (asserted in
// doom/wasm2uplc/tests/cpp_guest.rs and tests/run_stress.sh).
#include <cstdint>
#include <cstdio>

extern "C" void doom_guest_init(const void *wad_ptr, int wad_len);
extern "C" int doom_guest_tick(int tic_num);
extern "C" void *doom_guest_fb_ptr();
extern "C" int doom_guest_gametic();

int main() {
    doom_guest_init(nullptr, 0);
    int32_t checksum = 0;
    for (int tic = 1; tic <= 100; tic++)
        checksum = doom_guest_tick(tic);
    const unsigned char *fb =
        (const unsigned char *)doom_guest_fb_ptr();
    uint32_t h = 2166136261u;
    for (int i = 0; i < 320 * 200; i++) {
        h ^= fb[i];
        h *= 16777619u;
    }
    std::printf("gametic=%d checksum=%d fb_fnv=%u\n",
                doom_guest_gametic(), checksum, h);
    return 0;
}
