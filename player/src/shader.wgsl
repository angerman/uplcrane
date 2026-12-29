// Guest framebuffer presenter for uplcrane-player.
// One fullscreen triangle is scissored host-side to the central
// viewport. All geometry is in physical surface pixels: the
// fitted (aspect-preserved, pixel-rounded) game rect sits on a
// matte letterbox with a thin frame line just outside it.
// Texels are fetched with `textureLoad` at exact integer
// coordinates, so Pixel mode is nearest-neighbour with zero
// filtering at any HiDPI scale. CRT mode adds gentle barrel
// curvature, scanlines locked to the source row grid, a faint
// aperture grille, and a corner vignette, then divides out the
// mean scanline/grille loss so both modes read equally bright.

struct Uniforms {
    mode: u32,
    // Frame line width in physical pixels (0 disables it).
    frame_px: f32,
    fb_size: vec2<u32>,
    // Fitted game rect: x, y, w, h in physical pixels.
    fitted_rect: vec4<f32>,
    matte_color: vec4<f32>,
    frame_color: vec4<f32>,
}

@group(0) @binding(0) var fb_tex: texture_2d<f32>;
@group(0) @binding(2) var<uniform> u: Uniforms;

const PI: f32 = 3.14159265;
// Barrel pull at the corners (fraction of the half-diagonal).
const CRT_CURVE: f32 = 0.03;
// Scanline depth at the boundary between two source rows.
const CRT_SCAN: f32 = 0.18;
// Aperture grille attenuation of the two off-phase channels.
const CRT_GRILLE: f32 = 0.05;
// Corner darkening.
const CRT_VIGNETTE: f32 = 0.10;

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    // (-1,-1), (3,-1), (-1,3): covers the whole surface.
    let x = f32((vi << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(vi & 2u) * 2.0 - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

fn fetch(texel: vec2<f32>) -> vec3<f32> {
    let last = vec2<i32>(u.fb_size) - vec2<i32>(1, 1);
    let t = clamp(vec2<i32>(texel), vec2<i32>(0, 0), last);
    return textureLoad(fb_tex, t, 0).rgb;
}

fn crt(uv_in: vec2<f32>, frag: vec2<f32>, fb: vec2<f32>, size: vec2<f32>) -> vec3<f32> {
    // Barrel: r2 is 0 at the centre and 1 at the corners.
    let d = uv_in - vec2<f32>(0.5, 0.5);
    let r2 = dot(d, d) * 2.0;
    let uv = vec2<f32>(0.5, 0.5) + d * (1.0 + CRT_CURVE * r2);
    // Coverage of the curved screen edge in output pixels:
    // an anti-aliased dark mask instead of smeared edge texels.
    let edge = min(uv, vec2<f32>(1.0, 1.0) - uv) * size;
    let cover = clamp(min(edge.x, edge.y) + 0.5, 0.0, 1.0);
    if cover <= 0.0 {
        return u.matte_color.rgb;
    }
    let src = uv * fb;
    let color = fetch(floor(src));

    // Scanlines follow source rows (fb height, not window
    // height); fade them out when a row spans too few output
    // pixels to resolve without moire.
    let row_px = size.y / fb.y;
    let scan_amp = CRT_SCAN * smoothstep(2.0, 4.0, row_px);
    let row = 0.5 - 0.5 * cos(2.0 * PI * fract(src.y));
    let scan = 1.0 - scan_amp * (1.0 - row);

    // Aperture grille: fixed RGB triad over output columns.
    let col = u32(frag.x) % 3u;
    let lo = 1.0 - CRT_GRILLE;
    let grille = vec3<f32>(
        select(lo, 1.0, col == 0u),
        select(lo, 1.0, col == 1u),
        select(lo, 1.0, col == 2u),
    );

    let vig = 1.0 - CRT_VIGNETTE * smoothstep(0.2, 1.0, r2);

    // Divide out the mean scanline and grille loss; the
    // vignette stays as intended falloff.
    let gain = 1.0 / ((1.0 - 0.5 * scan_amp) * (1.0 - CRT_GRILLE * 2.0 / 3.0));
    let lit = min(color * grille * (scan * vig * gain), vec3<f32>(1.0, 1.0, 1.0));
    return mix(u.matte_color.rgb, lit, cover);
}

@fragment
fn fs(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let rect = u.fitted_rect;
    // Fragment centres sit at +0.5; the rect is pixel-rounded.
    let local = frag.xy - rect.xy;
    let size = rect.zw;
    if any(local < vec2<f32>(0.0, 0.0)) || any(local >= size) {
        let f = vec2<f32>(u.frame_px, u.frame_px);
        let on_frame = all(local >= -f) && all(local < size + f);
        return select(u.matte_color, u.frame_color, on_frame);
    }
    let fb = vec2<f32>(f32(u.fb_size.x), f32(u.fb_size.y));
    let uv = local / size;
    if u.mode == 0u {
        return vec4<f32>(fetch(floor(uv * fb)), 1.0);
    }
    return vec4<f32>(crt(uv, frag.xy, fb, size), 1.0);
}
