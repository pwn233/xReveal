// The video shader (docs/spec/v1.md §3.4). One pass: map the screen pixel back onto the Source
// through the Fill mode, sample the YUV planes with Catmull-Rom bicubic filtering, then apply the
// colour matrix (OS level fix-up, Colour range, Colour space, Picture adjustments) and gamma.
//
// Every number comes from `video::picture::plan` on the CPU, and this file mirrors
// `video::picture::reference::shade` line for line; `video.metal` is its twin. GPU tests compare
// both against that reference.

cbuffer Params : register(b0) {
    float4 colour[3]; // RGB = row · (Y, Cb, Cr, 1)
    float4 mapping;   // xy offset, zw scale: source UV = offset + UV × scale
    float4 smart;     // k, t, p, enabled
    float4 sizes;     // luma size (texels), chroma size (texels)
    float4 misc;      // 1 / gamma, layout (0 NV12, 1 YUY2, 2 Y-Cb-Cr 4:4:4)
};

Texture2D<float4> first : register(t0);  // NV12: luma (R8). YUY2: packed (Y0, Cb, Y1, Cr). 4:4:4: R8, 3 texels per pixel.
Texture2D<float4> second : register(t1); // NV12: CbCr (R8G8). YUY2: unused.
SamplerState bilinear : register(s0);    // Linear filtering, clamped at the edges.

struct VertexOut {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

// One triangle that covers the viewport; no vertex buffer needed.
VertexOut vs_main(uint id : SV_VertexID) {
    float2 p = float2((id << 1) & 2, id & 2);
    VertexOut o;
    o.position = float4(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = float2(p.x, 1.0 - p.y);
    return o;
}

float2 source_uv(float2 uv) {
    float u = mapping.x + uv.x * mapping.z;
    float v = mapping.y + uv.y * mapping.w;
    if (smart.w > 0.5) {
        float k = smart.x, t = smart.y, e = smart.z;
        float s = uv.x * 2.0 - 1.0;
        float a = abs(s);
        float g = (1.0 - t) * a + t * (k * a - (k - 1.0) * pow(a, e));
        u = 0.5 + 0.5 * (s < 0.0 ? -1.0 : 1.0) * g;
    }
    return float2(u, v);
}

float4 weights(float t) {
    float t2 = t * t, t3 = t2 * t;
    return 0.5 * float4(-t3 + 2.0 * t2 - t, 3.0 * t3 - 5.0 * t2 + 2.0, -3.0 * t3 + 4.0 * t2 + t, t3 - t2);
}

float fetch_luma(Texture2D<float4> first, int x, int y, int layout) {
    if (layout == 2) {
        return first.Load(int3(x * 3, y, 0)).r;
    }
    if (layout == 1) {
        float4 texel = first.Load(int3(x / 2, y, 0));
        return (x & 1) ? texel.b : texel.r;
    }
    return first.Load(int3(x, y, 0)).r;
}

float2 fetch_chroma(Texture2D<float4> first, Texture2D<float4> second, int x, int y, int layout) {
    if (layout == 2) {
        return float2(first.Load(int3(x * 3 + 1, y, 0)).r, first.Load(int3(x * 3 + 2, y, 0)).r);
    }
    if (layout == 1) {
        return first.Load(int3(x, y, 0)).ga;
    }
    return second.Load(int3(x, y, 0)).rg;
}

// Catmull-Rom in 5 filtered fetches (#56, #118). The middle two taps of each axis have positive
// weights, so one bilinear fetch between them gives both, weighted: 4×4 taps become 3×3 fetches.
// The four corner fetches carry the smallest weights (products of the negative outer lobes), so
// they're left out and the other five are renormalised. Mirrors `catmull_rom_5` in `video.metal`.
float4 catmull_rom_5(Texture2D<float4> plane, float2 position, float2 size) {
    float2 lp = position * size - 0.5;
    float2 li = floor(lp);
    float4 wx = weights(lp.x - li.x), wy = weights(lp.y - li.y);
    float3 sx = float3(wx.x, wx.y + wx.z, wx.w), sy = float3(wy.x, wy.y + wy.z, wy.w);
    // Texel centres (+0.5) of the outer taps, and the weighted point between the middle two.
    float3 px = li.x + 0.5 + float3(-1.0, wx.z / sx.y, 2.0);
    float3 py = li.y + 0.5 + float3(-1.0, wy.z / sy.y, 2.0);
    // The middle column (top, centre, bottom) and the middle row's two ends.
    float4 sum = sx.y * (sy.x * plane.SampleLevel(bilinear, float2(px.y, py.x) / size, 0) + sy.y * plane.SampleLevel(bilinear, float2(px.y, py.y) / size, 0)
                         + sy.z * plane.SampleLevel(bilinear, float2(px.y, py.z) / size, 0))
               + sy.y * (sx.x * plane.SampleLevel(bilinear, float2(px.x, py.y) / size, 0) + sx.z * plane.SampleLevel(bilinear, float2(px.z, py.y) / size, 0));
    return sum / (sx.y + sy.y - sx.y * sy.y);
}

// One picture's colour at source UV `src`, from its planes (`first`, `second`).
float3 shade(Texture2D<float4> first, Texture2D<float4> second, float2 src, int layout) {
    // NV12: each plane is its own texture, so the hardware can filter.
    if (layout == 0) {
        float4 ycc = float4(catmull_rom_5(first, src, sizes.xy).r, catmull_rom_5(second, src, sizes.zw).rg, 1.0);
        float3 rgb = saturate(float3(dot(colour[0], ycc), dot(colour[1], ycc), dot(colour[2], ycc)));
        return pow(rgb, misc.xxx);
    }

    // Luma: 4×4 Catmull-Rom taps, clamped at the edges.
    float2 lp = src * sizes.xy - 0.5;
    float2 li = floor(lp);
    float4 lwx = weights(lp.x - li.x), lwy = weights(lp.y - li.y);
    int2 lmax = int2(sizes.xy) - 1;
    float luma = 0.0;
    [unroll] for (int j = 0; j < 4; j++) {
        int y = clamp(int(li.y) + j - 1, 0, lmax.y);
        float row = 0.0;
        [unroll] for (int k = 0; k < 4; k++) {
            int x = clamp(int(li.x) + k - 1, 0, lmax.x);
            row += lwx[k] * fetch_luma(first, x, y, layout);
        }
        luma += lwy[j] * row;
    }

    // Chroma: the same on the (smaller) chroma grid.
    float2 cp = src * sizes.zw - 0.5;
    float2 ci = floor(cp);
    float4 cwx = weights(cp.x - ci.x), cwy = weights(cp.y - ci.y);
    int2 cmax = int2(sizes.zw) - 1;
    float2 chroma = 0.0;
    [unroll] for (int m = 0; m < 4; m++) {
        int y = clamp(int(ci.y) + m - 1, 0, cmax.y);
        float2 row = 0.0;
        [unroll] for (int n = 0; n < 4; n++) {
            int x = clamp(int(ci.x) + n - 1, 0, cmax.x);
            row += cwx[n] * fetch_chroma(first, second, x, y, layout);
        }
        chroma += cwy[m] * row;
    }

    float4 ycc = float4(luma, chroma, 1.0);
    float3 rgb = saturate(float3(dot(colour[0], ycc), dot(colour[1], ycc), dot(colour[2], ycc)));
    return pow(rgb, misc.xxx);
}

float4 ps_main(VertexOut i) : SV_Target {
    return float4(shade(first, second, source_uv(i.uv), int(misc.y + 0.5)), 1.0);
}

// ---------------------------------------------------------------- Frame generation's blend mode
//
// While Frame generation is On (docs/spec/v1.md §3.3, §3.4; ADR 0003), each refresh runs this
// second mode of the same pass: the picture at the refresh's phase between the new frames A and B,
// sampled along the motion field the pre-pass (`framegen.hlsl`) wrote, then the steps above.
// Guards: a scene cut shows A, then B; a fade the vectors don't explain and low-confidence pixels
// fall back to a blend; still pixels (HUD, text) keep a zero vector; where the two warps disagree
// (occlusion) the nearer frame's warp counts. The warped samples are fetched only where a pixel
// moves. A and B stay in their own planes (B in t0/t1, as in `ps_main`; A in t2/t3).

cbuffer Gen : register(b1) {
    float4 gen; // x phase (0 = A, 1 = B), y the field is this pair's (1/0), z the verification mask is live (1/0)
};

Texture2D<float4> a_first : register(t2);
Texture2D<float4> a_second : register(t3);
Texture2D<float4> flow : register(t4);         // per half-res pixel: A → B motion in UV, z match cost
Texture2D<float4> global_stats : register(t5); // mean A, mean B, mean |A − B|, mean block residual
Texture2D<float> verify : register(t6);        // Fine motion's per-half-res-pixel warp reliability (1 = warp freely)

// Thresholds, in luma 0..1 (gamma-encoded). Tuned by eye on the PS5 (#258); tuned again in the
// hands-on checks.
static const float CUT = 0.16;    // mean |A − B| at 1/16 res: a scene cut (without a field)
static const float CUT_MC = 0.07; // mean block residual at the best vectors: a scene cut
static const float FADE = 0.012;  // |mean A − mean B|: a fade, where motion is unreliable

float luma_of(float3 c) { return dot(c, float3(0.2126, 0.7152, 0.0722)); }

float4 ps_blend(VertexOut i) : SV_Target {
    int layout = int(misc.y + 0.5);
    float2 src = source_uv(i.uv);
    float t = gen.x;
    float3 b0 = shade(first, second, src, layout);
    if (t >= 1.0) return float4(b0, 1.0);
    float3 a0 = shade(a_first, a_second, src, layout);
    if (t <= 0.0) return float4(a0, 1.0);
    float4 g = global_stats.Load(int3(0, 0, 0));
    // A cut leaves a large residual even at the best vectors; a fast pan doesn't.
    bool cut = g.w >= 0.0 ? (g.w > CUT_MC && g.z > CUT * 0.5) : g.z > CUT;
    if (cut) return float4(t < 0.5 ? a0 : b0, 1.0);
    float3 blend = lerp(a0, b0, t);
    if (gen.y < 0.5) return float4(blend, 1.0);
    float4 f = flow.SampleLevel(bilinear, src, 0);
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
    float2 step = 6.0 * 2.0 / sizes.xy;
    float spread = 0.0;
    [unroll] for (int n = 0; n < 4; n++) {
        float2 o = n == 0 ? float2(step.x, 0) : n == 1 ? float2(-step.x, 0) : n == 2 ? float2(0, step.y) : float2(0, -step.y);
        spread = max(spread, length((flow.SampleLevel(bilinear, src + o, 0).xy - v) * sizes.xy));
    }
    float consistent = 1.0 - saturate((spread - 4.0) / 12.0);
    float w = conf * (1.0 - still) * consistent;
    // Fine motion's verification mask (#298): a measured reliability at occlusion edges and
    // wrong vectors, where the field doesn't agree with itself across the pair. Off, this is a
    // texture of ones and the weight is today's.
    if (gen.z > 0.5) {
        w *= verify.SampleLevel(bilinear, src, 0);
    }
    float2 vpx = v * sizes.xy;
    float3 o = blend;
    [branch] if (w > 0.002 && dot(vpx, vpx) > 0.01) {
        float3 a = shade(a_first, a_second, src - t * v, layout);
        float3 b = shade(first, second, src + (1.0 - t) * v, layout);
        // The two warps disagree (occlusion, a wrong vector): trust the nearer frame's warp.
        float disagree = saturate((abs(luma_of(a) - luma_of(b)) - 0.06) / 0.08);
        float3 warped = lerp(lerp(a, b, t), t < 0.5 ? a : b, disagree);
        o = lerp(blend, warped, w);
    }
    return float4(o, 1.0);
}
