// The video shader (docs/spec/v1.md §3.4). One pass: map the screen pixel back onto the Source
// through the Fill mode, sample the YUV planes with Catmull-Rom bicubic filtering, then apply the
// colour matrix (OS level fix-up, Colour range, Colour space, Picture adjustments) and gamma.
//
// Every number comes from `video::picture::plan` on the CPU, and this file mirrors
// `video::picture::reference::shade` line for line; `video.hlsl` is its twin. GPU tests compare
// both against that reference.
#include <metal_stdlib>
using namespace metal;

struct Params {
    float4 colour[3]; // RGB = row · (Y, Cb, Cr, 1)
    float4 mapping;   // xy offset, zw scale: source UV = offset + UV × scale
    float4 smart;     // k, t, p, enabled
    float4 sizes;     // luma size (texels), chroma size (texels)
    float4 misc;      // 1 / gamma, layout (0 NV12, 1 YUY2, 2 Y-Cb-Cr 4:4:4)
};

struct VertexOut {
    float4 position [[position]];
    float2 uv;
};

// One triangle that covers the viewport; no vertex buffer needed.
vertex VertexOut fullscreen_vertex(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VertexOut out;
    out.position = float4(p * 2.0 - 1.0, 0.0, 1.0);
    out.uv = float2(p.x, 1.0 - p.y);
    return out;
}

static float2 source_uv(constant Params& p, float2 uv) {
    float u = p.mapping.x + uv.x * p.mapping.z;
    float v = p.mapping.y + uv.y * p.mapping.w;
    if (p.smart.w > 0.5) {
        float k = p.smart.x, t = p.smart.y, e = p.smart.z;
        float s = uv.x * 2.0 - 1.0;
        float a = abs(s);
        float g = (1.0 - t) * a + t * (k * a - (k - 1.0) * pow(a, e));
        u = 0.5 + 0.5 * (s < 0.0 ? -1.0 : 1.0) * g;
    }
    return float2(u, v);
}

static float4 weights(float t) {
    float t2 = t * t, t3 = t2 * t;
    return 0.5 * float4(-t3 + 2.0 * t2 - t, 3.0 * t3 - 5.0 * t2 + 2.0, -3.0 * t3 + 4.0 * t2 + t, t3 - t2);
}

static float fetch_luma(texture2d<float> first, int x, int y, int layout) {
    if (layout == 2) {
        return first.read(uint2(x * 3, y)).r;
    }
    if (layout == 1) {
        float4 texel = first.read(uint2(x / 2, y));
        return (x & 1) ? texel.b : texel.r;
    }
    return first.read(uint2(x, y)).r;
}

static float2 fetch_chroma(texture2d<float> first, texture2d<float> second, int x, int y, int layout) {
    if (layout == 2) {
        return float2(first.read(uint2(x * 3 + 1, y)).r, first.read(uint2(x * 3 + 2, y)).r);
    }
    if (layout == 1) {
        return first.read(uint2(x, y)).ga;
    }
    return second.read(uint2(x, y)).rg;
}

// Hardware bilinear filtering in texel coordinates, clamped at the edges like the reads above.
constexpr sampler bilinear(coord::pixel, filter::linear, address::clamp_to_edge);

// Catmull-Rom in 5 filtered fetches (#56, #118). The middle two taps of each axis have positive
// weights, so one bilinear fetch between them gives both, weighted: 4×4 taps become 3×3 fetches.
// The four corner fetches carry the smallest weights (products of the negative outer lobes), so
// they're left out and the other five are renormalised: a third less GPU time, and `reference`
// does the same on the CPU.
static float4 catmull_rom_5(texture2d<float> plane, float2 position, float2 size) {
    float2 lp = position * size - 0.5;
    float2 li = floor(lp);
    float4 wx = weights(lp.x - li.x), wy = weights(lp.y - li.y);
    float3 sx = float3(wx.x, wx.y + wx.z, wx.w), sy = float3(wy.x, wy.y + wy.z, wy.w);
    // Texel centres (+0.5) of the outer taps, and the weighted point between the middle two.
    float3 px = li.x + 0.5 + float3(-1.0, wx.z / sx.y, 2.0);
    float3 py = li.y + 0.5 + float3(-1.0, wy.z / sy.y, 2.0);
    // The middle column (top, centre, bottom) and the middle row's two ends.
    float4 sum = sx.y * (sy.x * plane.sample(bilinear, float2(px.y, py.x)) + sy.y * plane.sample(bilinear, float2(px.y, py.y))
                         + sy.z * plane.sample(bilinear, float2(px.y, py.z)))
               + sy.y * (sx.x * plane.sample(bilinear, float2(px.x, py.y)) + sx.z * plane.sample(bilinear, float2(px.z, py.y)));
    return sum / (sx.y + sy.y - sx.y * sy.y);
}

// One picture's colour at source UV `src`, from its planes (`first`, `second`).
static float3 shade(texture2d<float> first, texture2d<float> second, constant Params& p, float2 src, int layout) {
    // NV12 (what macOS cards send): each plane is its own texture, so the hardware can filter.
    if (layout == 0) {
        float luma = catmull_rom_5(first, src, p.sizes.xy).r;
        float2 chroma = catmull_rom_5(second, src, p.sizes.zw).rg;
        float4 ycc = float4(luma, chroma, 1.0);
        float3 rgb = saturate(float3(dot(p.colour[0], ycc), dot(p.colour[1], ycc), dot(p.colour[2], ycc)));
        return pow(rgb, float3(p.misc.x));
    }

    // Luma: 4×4 Catmull-Rom taps, clamped at the edges.
    float2 lp = src * p.sizes.xy - 0.5;
    float2 li = floor(lp);
    float4 lwx = weights(lp.x - li.x), lwy = weights(lp.y - li.y);
    int2 lmax = int2(p.sizes.xy) - 1;
    float luma = 0.0;
    for (int j = 0; j < 4; j++) {
        int y = clamp(int(li.y) + j - 1, 0, lmax.y);
        float row = 0.0;
        for (int i = 0; i < 4; i++) {
            int x = clamp(int(li.x) + i - 1, 0, lmax.x);
            row += lwx[i] * fetch_luma(first, x, y, layout);
        }
        luma += lwy[j] * row;
    }

    // Chroma: the same on the (smaller) chroma grid.
    float2 cp = src * p.sizes.zw - 0.5;
    float2 ci = floor(cp);
    float4 cwx = weights(cp.x - ci.x), cwy = weights(cp.y - ci.y);
    int2 cmax = int2(p.sizes.zw) - 1;
    float2 chroma = 0.0;
    for (int j = 0; j < 4; j++) {
        int y = clamp(int(ci.y) + j - 1, 0, cmax.y);
        float2 row = 0.0;
        for (int i = 0; i < 4; i++) {
            int x = clamp(int(ci.x) + i - 1, 0, cmax.x);
            row += cwx[i] * fetch_chroma(first, second, x, y, layout);
        }
        chroma += cwy[j] * row;
    }

    float4 ycc = float4(luma, chroma, 1.0);
    float3 rgb = saturate(float3(dot(p.colour[0], ycc), dot(p.colour[1], ycc), dot(p.colour[2], ycc)));
    return pow(rgb, float3(p.misc.x));
}

fragment float4 video_fragment(VertexOut in [[stage_in]],
                               texture2d<float> first [[texture(0)]],
                               texture2d<float> second [[texture(1)]],
                               constant Params& p [[buffer(0)]]) {
    return float4(shade(first, second, p, source_uv(p, in.uv), int(p.misc.y + 0.5)), 1.0);
}

// The engine's picture (MetalFX's path, ADR 0004): an already-decoded, already-interpolated
// colour frame — the video pass's own decode of the pair's planes, or the engine's intermediate
// — sampled where the plan maps it. The vendor engine shows this instead of the blend mode's
// planes; the geometry stays the video pass's.
fragment float4 passthrough_fragment(VertexOut in [[stage_in]],
                                     texture2d<float> picture [[texture(0)]],
                                     constant Params& p [[buffer(0)]]) {
    constexpr sampler bilinear(coord::normalized, filter::linear, address::clamp_to_edge);
    return float4(picture.sample(bilinear, source_uv(p, in.uv)).rgb, 1.0);
}

// ---------------------------------------------------------------- Frame generation's blend mode
//
// While Frame generation is On (docs/spec/v1.md §3.3, §3.4; ADR 0003), each refresh runs this
// second mode of the same pass: the picture at the refresh's phase between the new frames A and B,
// sampled along the motion field the pre-pass (`framegen.metal`) wrote, then the steps above.
// Guards: a scene cut shows A, then B; a fade the vectors don't explain and low-confidence pixels
// fall back to a blend; still pixels (HUD, text) keep a zero vector; where the two warps disagree
// (occlusion) the nearer frame's warp counts. The warped samples are fetched only where a pixel
// moves. A and B stay in their own planes (B in textures 0/1, as in `video_fragment`; A in 2/3).
// Mirrors `ps_blend` in `video.hlsl` line for line.

// The flow field is looked up by UV (the planes above are sampled in texels).
constexpr sampler bilinear_uv(coord::normalized, filter::linear, address::clamp_to_edge);

// Thresholds, in luma 0..1 (gamma-encoded). Tuned by eye on the PS5 (#258); tuned again in the
// hands-on checks.
constant float CUT = 0.16;    // mean |A − B| at 1/16 res: a scene cut (without a field)
constant float CUT_MC = 0.07; // mean block residual at the best vectors: a scene cut
constant float FADE = 0.012;  // |mean A − mean B|: a fade, where motion is unreliable

static float luma_of(float3 c) { return dot(c, float3(0.2126, 0.7152, 0.0722)); }

fragment float4 blend_fragment(VertexOut in [[stage_in]],
                               texture2d<float> first [[texture(0)]],
                               texture2d<float> second [[texture(1)]],
                               texture2d<float> a_first [[texture(2)]],
                               texture2d<float> a_second [[texture(3)]],
                               texture2d<float> flow [[texture(4)]],         // per half-res pixel: A → B motion in UV, z match cost
                               texture2d<float> global_stats [[texture(5)]], // mean A, mean B, mean |A − B|, mean block residual
                               texture2d<float> verify [[texture(6)]],       // Fine motion's per-half-res-pixel warp reliability (1 = warp freely)
                               constant Params& p [[buffer(0)]],
                               constant float4& gen [[buffer(1)]]) {        // x phase (0 = A, 1 = B), y the field is this pair's (1/0), z the verification mask is live (1/0)
    int layout = int(p.misc.y + 0.5);
    float2 src = source_uv(p, in.uv);
    float t = gen.x;
    float3 b0 = shade(first, second, p, src, layout);
    if (t >= 1.0) return float4(b0, 1.0);
    float3 a0 = shade(a_first, a_second, p, src, layout);
    if (t <= 0.0) return float4(a0, 1.0);
    float4 g = global_stats.read(uint2(0));
    // A cut leaves a large residual even at the best vectors; a fast pan doesn't.
    bool cut = g.w >= 0.0 ? (g.w > CUT_MC && g.z > CUT * 0.5) : g.z > CUT;
    if (cut) return float4(t < 0.5 ? a0 : b0, 1.0);
    float3 blend = mix(a0, b0, t);
    if (gen.y < 0.5) return float4(blend, 1.0);
    float4 f = flow.sample(bilinear_uv, src, level(0));
    float2 v = f.xy;
    // Low confidence: a poor best match.
    float conf = 1.0 - saturate((f.z - 0.02) / 0.06);
    // A fade: the brightness moves and motion compensation doesn't explain the change (a pan
    // from sky to shade moves the brightness too, but its residual drops at the right vectors).
    float unexplained = g.w >= 0.0 ? saturate((g.w / max(g.z, 1e-4) - 0.4) / 0.3) : 1.0;
    conf *= 1.0 - saturate((abs(g.x - g.y) - FADE) / FADE) * unexplained;
    // A patch that didn't change (HUD, text over a moving world): no warp. Judged on the 3x3
    // half-res patch around it, not the pixel alone: on a moving texture a single pixel's luma
    // often matches by chance, and those islands of no warp tore the picture. And only where
    // standing still explains it better than the motion does: a flat wall matches itself in
    // place too, and leaving it unwarped in a fast pan cut holes in what moved over it.
    float still = (1.0 - saturate((f.w - 0.012) / 0.03)) * saturate((f.z - f.w) / 0.02);
    // Where the field breaks (an object's edge moving against its background), the vectors
    // around a pixel disagree and any one of them tears the edge: cross-fade there instead.
    float2 step = 6.0 * 2.0 / p.sizes.xy;
    float spread = 0.0;
    for (int n = 0; n < 4; n++) {
        float2 o = n == 0 ? float2(step.x, 0) : n == 1 ? float2(-step.x, 0) : n == 2 ? float2(0, step.y) : float2(0, -step.y);
        spread = max(spread, length((flow.sample(bilinear_uv, src + o, level(0)).xy - v) * p.sizes.xy));
    }
    float consistent = 1.0 - saturate((spread - 4.0) / 12.0);
    float w = conf * (1.0 - still) * consistent;
    // Fine motion's verification mask (#298): a measured reliability at occlusion edges and
    // wrong vectors, where the field doesn't agree with itself across the pair. Off, this is a
    // texture of ones and the weight is today's.
    if (gen.z > 0.5) {
        w *= verify.sample(bilinear_uv, src, level(0)).r;
    }
    float2 vpx = v * p.sizes.xy;
    float3 o = blend;
    if (w > 0.002 && dot(vpx, vpx) > 0.01) {
        float3 a = shade(a_first, a_second, p, src - t * v, layout);
        float3 b = shade(first, second, p, src + (1.0 - t) * v, layout);
        // The two warps disagree (occlusion, a wrong vector): trust the nearer frame's warp.
        float disagree = saturate((abs(luma_of(a) - luma_of(b)) - 0.06) / 0.08);
        float3 warped = mix(mix(a, b, t), t < 0.5 ? a : b, disagree);
        o = mix(blend, warped, w);
    }
    return float4(o, 1.0);
}
