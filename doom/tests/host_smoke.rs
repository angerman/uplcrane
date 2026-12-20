//! Smoke test for the `doom-host` runner: loads the lowered guest
//! (skipped when the gitignored `.flat`/`.wad` artifacts are absent,
//! mirroring the `wasm2uplc` doom gate), runs 3 tics, and checks the
//! framebuffer pointer/gametic plumbing. Full 2,000-tic bit-identical
//! parity is the `doom-host --tics 2000 --verify-ref` CLI gate.

use std::path::PathBuf;

fn asset(p: &str) -> Option<PathBuf> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(p);
    path.exists().then_some(path)
}

// One test (one heavy Host init) on purpose: parallel inits contend
// and blow the startup bound below. Keyboard injection is folded in:
// on a keyboard-capable (5-field) flat, key-down/key-up must post
// (`Ok(true)`); on a legacy 3-field flat it is a graceful no-op
// (`Ok(false)`). Either way the guest keeps ticking.
#[test]
fn doom_host_smoke_3_tics_and_keyboard() {
    let (Some(flat), Some(wad)) = (
        asset("build/doom_guest.flat"),
        asset("assets/freedoom1.wad"),
    ) else {
        eprintln!("skipping doom-host smoke: artifacts absent (see doom/README.md)");
        return;
    };
    let mut host = doom_host::Host::new(&flat, &wad).expect("host init");
    // Startup gate: 2 s in release (measured ~1.0 s here); debug
    // builds run the lowering unoptimized and vary much more.
    let bound = if cfg!(debug_assertions) { 6000.0 } else { 2000.0 };
    assert!(host.startup_ms > 0.0 && host.startup_ms < bound, "startup {} ms (bound {bound} ms)", host.startup_ms);

    let down = host
        .key_down(doom_host::doom_key::UP_ARROW)
        .expect("key_down");
    let up = host
        .key_up(doom_host::doom_key::UP_ARROW)
        .expect("key_up");
    assert_eq!(down, up, "key_down/key_up agreement");
    assert_eq!(down, host.has_keyboard(), "posted iff guest exports keys");

    host.run_to(3).expect("3 tics");
    let (fb_ptr, gametic, sha, _blake) = host.framebuffer_digest().expect("fb_info");
    assert_eq!(gametic, 3, "gametic after 3 tics");
    assert!(fb_ptr > 0 && fb_ptr + doom_host::FB_LEN <= doom_host::MEM_BYTES, "fb_ptr {fb_ptr}");
    assert_eq!(sha.len(), 64);
    assert_ne!(sha, "0".repeat(64), "framebuffer must not be all-zero");
}
