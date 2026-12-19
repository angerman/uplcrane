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

#[test]
fn doom_host_smoke_3_tics() {
    let (Some(flat), Some(wad)) = (
        asset("build/doom_guest.flat"),
        asset("assets/freedoom1.wad"),
    ) else {
        eprintln!("skipping doom-host smoke: artifacts absent (see doom/README.md)");
        return;
    };
    let mut host = doom_host::Host::new(&flat, &wad).expect("host init");
    assert!(host.startup_ms > 0.0 && host.startup_ms < 2000.0, "startup {} ms", host.startup_ms);
    host.run_to(3).expect("3 tics");
    let (fb_ptr, gametic, sha, _blake) = host.framebuffer_digest().expect("fb_info");
    assert_eq!(gametic, 3, "gametic after 3 tics");
    assert!(fb_ptr > 0 && fb_ptr + doom_host::FB_LEN <= doom_host::MEM_BYTES, "fb_ptr {fb_ptr}");
    assert_eq!(sha.len(), 64);
    assert_ne!(sha, "0".repeat(64), "framebuffer must not be all-zero");
}
