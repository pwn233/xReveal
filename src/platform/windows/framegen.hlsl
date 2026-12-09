// PROTOTYPE (xReveal#258), throwaway, never merged: frame generation on the live video thread.
//
// Per real frame (compute): the frame, already turned into RGB at source size by the normal video
// shader, gives a half-res luma pyramid (4 levels); global stats of the previous and new frame
// (cut / fade / global motion); and, in Flow mode, a block-matching motion field (8x8 blocks,
// coarse to fine, bilateral: A at x - v/2 against B at x + v/2, with last pair's field as a
// candidate), a 3x3 median, then a per-pixel choice among the nearby block vectors (half res).
// Per refresh (pixel): the in-between picture at phase t between A (previous) and B (newest).
// Score (XREVEAL_FRAMEGEN_SCORE=1): N-2 and N interpolated at t = 0.5 against the real N-1.
//
// Design after the AMD FidelityFX Optical Flow family (MIT), written from scratch; no LSFG code.

SamplerState bilinear : register(s0);

// ---------------------------------------------------------------- shared

cbuffer Params : register(b0) { // the video shader's own uniforms (only mapping / smart used here)
    float4 colour[3];
    float4 mapping;
    float4 smart;
    float4 sizes;
    float4 misc;
};

cbuffer Gen : register(b1) {
    float4 gen;  // x phase t (0 = A, 1 = B), y mode (1 blend, 2 flow), zw RGB texture size
    float4 gen2; // x show vectors, y flow valid for this pair
};

cbuffer Cs : register(b2) {
    float4 cs_size;   // xy output size, zw input size (texels)
    float4 cs_search; // x radius (texels of this level), y coarsest (1/0), z lambda, w zero-vector bias
    float4 cs_extra;  // x half-texel refine (1/0), y history scale, z history on (1/0)
    float4 cs_more;   // xy level-0 luma size
};

Texture2D<float4> rgb_a : register(t0);
Texture2D<float4> rgb_b : register(t1);
Texture2D<float4> flow : register(t2);       // per-pixel field at half res (v in UV, z match cost)
Texture2D<float4> global_stats : register(t3);

float luma(float3 c) { return dot(c, float3(0.2126, 0.7152, 0.0722)); }

float4 weights(float t) {
    float t2 = t * t, t3 = t2 * t;
    return 0.5 * float4(-t3 + 2.0 * t2 - t, 3.0 * t3 - 5.0 * t2 + 2.0, -3.0 * t3 + 4.0 * t2 + t, t3 - t2);
}

// The video shader's 5-fetch Catmull-Rom, on any plane.
float4 cr5(Texture2D<float4> plane, float2 position, float2 size) {
    float2 lp = position * size - 0.5;
    float2 li = floor(lp);
    float4 wx = weights(lp.x - li.x), wy = weights(lp.y - li.y);
    float3 sx = float3(wx.x, wx.y + wx.z, wx.w), sy = float3(wy.x, wy.y + wy.z, wy.w);
    float3 px = li.x + 0.5 + float3(-1.0, wx.z / sx.y, 2.0);
    float3 py = li.y + 0.5 + float3(-1.0, wy.z / sy.y, 2.0);
    float4 sum = sx.y * (sy.x * plane.SampleLevel(bilinear, float2(px.y, py.x) / size, 0) + sy.y * plane.SampleLevel(bilinear, float2(px.y, py.y) / size, 0)
                         + sy.z * plane.SampleLevel(bilinear, float2(px.y, py.z) / size, 0))
               + sy.y * (sx.x * plane.SampleLevel(bilinear, float2(px.x, py.y) / size, 0) + sx.z * plane.SampleLevel(bilinear, float2(px.z, py.y) / size, 0));
    return sum / (sx.y + sy.y - sx.y * sy.y);
}

float3 catmull_rom_5(Texture2D<float4> plane, float2 position, float2 size) {
    return saturate(cr5(plane, position, size).rgb);
}

// The frames A, B (and the score's held-out middle). NV12: the upload planes themselves, kept as
// history, turned into colour here as the video shader does. Otherwise: RGB at source size.
#ifdef NV12
Texture2D<float4> a_y : register(t12);
Texture2D<float4> a_c : register(t13);
Texture2D<float4> b_y : register(t14);
Texture2D<float4> b_c : register(t15);
Texture2D<float4> m_y : register(t16);
Texture2D<float4> m_c : register(t17);
float3 nv12_rgb(Texture2D<float4> y, Texture2D<float4> c, float2 uv) {
    float4 ycc = float4(cr5(y, uv, sizes.xy).r, cr5(c, uv, sizes.zw).rg, 1.0);
    float3 rgb = saturate(float3(dot(colour[0], ycc), dot(colour[1], ycc), dot(colour[2], ycc)));
    return pow(rgb, misc.xxx);
}
float3 fetch_a(float2 uv, float2 size) { return nv12_rgb(a_y, a_c, uv); }
float3 fetch_b(float2 uv, float2 size) { return nv12_rgb(b_y, b_c, uv); }
float3 fetch_mid(int2 p, float2 size) { return nv12_rgb(m_y, m_c, (float2(p) + 0.5) / size); }
#else
float3 fetch_a(float2 uv, float2 size) { return catmull_rom_5(rgb_a, uv, size); }
float3 fetch_b(float2 uv, float2 size) { return catmull_rom_5(rgb_b, uv, size); }
float3 fetch_mid(int2 p, float2 size);
#endif

// Thresholds, in luma 0..1 (gamma-encoded). Tuned by eye on the PS5.
static const float CUT = 0.16;          // mean |A - B| at 1/16 res: a scene cut (no motion field)
static const float CUT_MC = 0.07;       // mean block residual after motion compensation: a cut
static const float MOTION = 0.045;      // Blend: mean |A - B| above this shows the nearest real frame
static const float FADE = 0.012;        // |mean A - mean B|: a fade, where flow is unreliable

// The picture at phase t between rgb_a and rgb_b at source UV `src`. `field` holds A → B motion
// in UV; `fscale` maps source UV onto it (1 for the per-pixel field).
// `guards`: 1 match confidence, 2 still pixels (HUD), 4 cut and fade, 8 occlusion (warps disagree).
float3 interpolate(Texture2D<float4> field, float2 fscale, float2 src, float t, float2 size, int mode, bool flow_ok, float4 g, bool vectors, uint guards = 15) {
    float3 a0 = fetch_a(src, size);
    float3 b0 = fetch_b(src, size);
    float3 nearest = t < 0.5 ? a0 : b0;
    if (t <= 0.0) return a0;
    if (t >= 1.0) return b0;
    // g.w: mean block residual after motion compensation (-1 without a field). A cut leaves a large
    // residual even at the best vectors; a fast pan doesn't.
    bool cut = g.w >= 0.0 ? (g.w > CUT_MC && g.z > CUT * 0.5) : g.z > CUT;
    if (cut && ((guards & 4) || mode == 1)) return nearest;
    float3 blend = lerp(a0, b0, t);
    if (mode == 1 || !flow_ok) {
        return g.z > MOTION ? nearest : blend;
    }
    float4 f = field.SampleLevel(bilinear, src * fscale, 0);
    float2 v = f.xy;
    float conf = (guards & 1) ? 1.0 - saturate((f.z - 0.02) / 0.06) : 1.0;
    // A fade: the brightness moves and motion compensation doesn't explain the change (a pan from
    // sky to shade moves the brightness too, but its residual drops at the right vectors).
    float unexplained = g.w >= 0.0 ? saturate((g.w / max(g.z, 1e-4) - 0.4) / 0.3) : 1.0;
    if (guards & 4) conf *= 1.0 - saturate((abs(g.x - g.y) - FADE) / FADE) * unexplained;
    // A pixel that didn't change (HUD, text over a moving world): no warp.
    float still = (guards & 2) ? 1.0 - saturate((abs(luma(a0) - luma(b0)) - 0.012) / 0.03) : 0.0;
    float w = conf * (1.0 - still);
    float2 vpx = v * size;
    float3 o = blend;
    // Most of a picture doesn't move: fetch the warped samples only where they count.
    [branch] if (w > 0.002 && dot(vpx, vpx) > 0.01) {
        float3 a = fetch_a(src - t * v, size);
        float3 b = fetch_b(src + (1.0 - t) * v, size);
        // The two warps disagree (occlusion, wrong vector): trust the nearer real frame's warp.
        float disagree = (guards & 8) ? saturate((abs(luma(a) - luma(b)) - 0.06) / 0.08) : 0.0;
        float3 warped = lerp(lerp(a, b, t), t < 0.5 ? a : b, disagree);
        o = lerp(blend, warped, w);
    }
    if (vectors) {
        float2 px = v * size;
        o = lerp(o, float3(saturate(0.5 + px / 40.0), 1.0 - conf), 0.6);
    }
    return o;
}

// ---------------------------------------------------------------- per refresh: the in-between picture

struct VertexOut {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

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

float4 ps_gen(VertexOut i) : SV_Target {
    float4 g = global_stats.Load(int3(0, 0, 0)); // mean A, mean B, mean |A - B|
    float3 o = interpolate(flow, 1.0, source_uv(i.uv), gen.x, gen.zw, int(gen.y + 0.5), gen2.y > 0.5, g, gen2.x > 0.5, uint(gen2.z + 0.5));
    return float4(o, 1.0);
}

// ---------------------------------------------------------------- per real frame: compute

Texture2D<float4> cs_rgb : register(t4);
Texture2D<float> lum_a : register(t5);
Texture2D<float> lum_b : register(t6);
Texture2D<float4> parent : register(t7);
Texture2D<float4> history : register(t8);   // last pair's block field (median'd)
Texture2D<float4> rgb_mid : register(t10);  // score: the real N-1 (RGB path)
#ifndef NV12
float3 fetch_mid(int2 p, float2 size) { return rgb_mid.Load(int3(p, 0)).rgb; }
#endif
Texture2D<float4> flow_old : register(t11); // score: the first prototype's block field
RWTexture2D<unorm float> out_lum : register(u0);
RWTexture2D<float4> out_flow : register(u1);
RWTexture2D<float4> out_global : register(u2);
RWByteAddressBuffer score_out : register(u3);

// Full-size RGB → half-size luma (2x2 box: also takes the edge off MJPEG noise).
[numthreads(8, 8, 1)]
void cs_luma_rgb(uint3 id : SV_DispatchThreadID) {
    if (any(id.xy >= uint2(cs_size.xy))) return;
    int2 p = int2(id.xy) * 2;
    int2 m = int2(cs_size.zw) - 1;
    float l = 0.0;
    [unroll] for (int j = 0; j < 2; j++) {
        [unroll] for (int i = 0; i < 2; i++) {
            l += luma(cs_rgb.Load(int3(min(p + int2(i, j), m), 0)).rgb);
        }
    }
    out_lum[id.xy] = l * 0.25;
}

// Full-size Y plane → half-size luma (NV12 path).
[numthreads(8, 8, 1)]
void cs_luma_y(uint3 id : SV_DispatchThreadID) {
    if (any(id.xy >= uint2(cs_size.xy))) return;
    int2 p = int2(id.xy) * 2;
    int2 m = int2(cs_size.zw) - 1;
    float l = cs_rgb.Load(int3(min(p, m), 0)).r + cs_rgb.Load(int3(min(p + int2(1, 0), m), 0)).r
            + cs_rgb.Load(int3(min(p + int2(0, 1), m), 0)).r + cs_rgb.Load(int3(min(p + int2(1, 1), m), 0)).r;
    out_lum[id.xy] = l * 0.25;
}

// One pyramid level → the next (2x2 box), from lum_b.
[numthreads(8, 8, 1)]
void cs_luma_down(uint3 id : SV_DispatchThreadID) {
    if (any(id.xy >= uint2(cs_size.xy))) return;
    int2 p = int2(id.xy) * 2;
    int2 m = int2(cs_size.zw) - 1;
    float l = lum_b.Load(int3(min(p, m), 0)) + lum_b.Load(int3(min(p + int2(1, 0), m), 0))
            + lum_b.Load(int3(min(p + int2(0, 1), m), 0)) + lum_b.Load(int3(min(p + int2(1, 1), m), 0));
    out_lum[id.xy] = l * 0.25;
}

// Mean A, mean B and mean |A - B| over the coarsest level, in one group; and, when a block field
// is bound (cs_extra.x), its mean best-match residual (else -1).
groupshared float4 gs_sum[256];
[numthreads(256, 1, 1)]
void cs_global(uint3 tid : SV_GroupThreadID) {
    uint w = uint(cs_size.z), h = uint(cs_size.w), n = w * h;
    float4 s = 0.0;
    for (uint i = tid.x; i < n; i += 256) {
        int3 p = int3(i % w, i / w, 0);
        float a = lum_a.Load(p), b = lum_b.Load(p);
        s.xyz += float3(a, b, abs(a - b));
    }
    uint fw = 1, fh = 1;
    if (cs_extra.x > 0.5) {
        parent.GetDimensions(fw, fh);
        for (uint j = tid.x; j < fw * fh; j += 256) {
            s.w += parent.Load(int3(j % fw, j / fw, 0)).z;
        }
    }
    gs_sum[tid.x] = s;
    GroupMemoryBarrierWithGroupSync();
    [unroll] for (uint k = 128; k > 0; k >>= 1) {
        if (tid.x < k) gs_sum[tid.x] += gs_sum[tid.x + k];
        GroupMemoryBarrierWithGroupSync();
    }
    if (tid.x == 0) out_global[uint2(0, 0)] = float4(gs_sum[0].xyz / float(n), cs_extra.x > 0.5 ? gs_sum[0].w / float(fw * fh) : -1.0);
}

// Mean |A(x - v/2) - B(x + v/2)| over one 8x8 block whose first texel centre is `origin` (UV).
float block_sad(float2 origin, float2 v, float2 texel) {
    float s = 0.0;
    float2 h = 0.5 * v;
    [unroll] for (int j = 0; j < 8; j++) {
        [unroll] for (int i = 0; i < 8; i++) {
            float2 x = origin + float2(i, j) * texel;
            s += abs(lum_a.SampleLevel(bilinear, x - h, 0) - lum_b.SampleLevel(bilinear, x + h, 0));
        }
    }
    return s / 64.0;
}

// One level of the motion search: a 64-thread group per 8x8 block, candidates spread over the
// threads, then an argmin in group memory. Vectors are in UV (the same at every level).
groupshared float gs_cost[64];
groupshared float gs_sad[64];
groupshared float2 gs_v[64];

void keep(inout float cost, inout float sad, inout float2 best, float2 v, float2 origin, float2 texel, float2 pred, float lambda) {
    float s = block_sad(origin, v, texel);
    float c = s + lambda * length((v - pred) / texel);
    if (c < cost) { cost = c; sad = s; best = v; }
}

void argmin(uint tid, float cost, float sad, float2 v) {
    gs_cost[tid] = cost; gs_sad[tid] = sad; gs_v[tid] = v;
    GroupMemoryBarrierWithGroupSync();
    [unroll] for (uint k = 32; k > 0; k >>= 1) {
        if (tid < k && gs_cost[tid + k] < gs_cost[tid]) {
            gs_cost[tid] = gs_cost[tid + k]; gs_sad[tid] = gs_sad[tid + k]; gs_v[tid] = gs_v[tid + k];
        }
        GroupMemoryBarrierWithGroupSync();
    }
}

// Last pair's vector for the block centred at `centre` (UV), scaled to this pair's span.
float2 from_history(float2 centre) {
    uint hw, hh;
    history.GetDimensions(hw, hh);
    return history.SampleLevel(bilinear, centre * cs_more.xy / 8.0 / float2(hw, hh), 0).xy * cs_extra.y;
}

[numthreads(64, 1, 1)]
void cs_motion(uint3 gid : SV_GroupID, uint tid : SV_GroupIndex) {
    float2 texel = 1.0 / cs_size.zw;
    float2 origin = (float2(gid.xy) * 8.0 + 0.5) * texel;
    float2 centre = (float2(gid.xy) * 8.0 + 4.0) * texel;
    float lambda = cs_search.z;
    bool use_history = cs_extra.z > 0.5;
    float cost = 1e9, sad = 1e9;
    float2 best = 0.0;
    float2 pred = 0.0;

    if (cs_search.y > 0.5) {
        // Coarsest: an exhaustive search around zero, radius r, the zero vector biased; plus
        // last pair's vector, which reaches past the radius on fast pans.
        int r = int(cs_search.x);
        int side = 2 * r + 1;
        for (int c = int(tid); c < side * side; c += 64) {
            float2 v = float2(c % side - r, c / side - r) * texel;
            float s = block_sad(origin, v, texel);
            float k = (c == side * side / 2) ? s * cs_search.w : s + lambda * length(v / texel);
            if (k < cost) { cost = k; sad = s; best = v; }
        }
        if (use_history && tid == 0) {
            float2 v = from_history(centre);
            float s = block_sad(origin, v, texel);
            if (s < cost) { cost = s; sad = s; best = v; }
        }
    } else {
        // Candidates from the coarser level (this block's parent and 4 neighbours), zero, and
        // last pair's vector.
        uint pw, ph;
        parent.GetDimensions(pw, ph);
        int2 pc = clamp(int2(floor(centre * cs_size.zw * 0.5 / 8.0)), int2(0, 0), int2(pw, ph) - 1);
        pred = parent.Load(int3(pc, 0)).xy;
        if (tid < 5) {
            int2 offs[5] = { int2(0, 0), int2(1, 0), int2(-1, 0), int2(0, 1), int2(0, -1) };
            int2 q = clamp(pc + offs[tid], int2(0, 0), int2(pw, ph) - 1);
            keep(cost, sad, best, parent.Load(int3(q, 0)).xy, origin, texel, pred, lambda);
        } else if (tid == 5) {
            float s = block_sad(origin, 0.0, texel);
            cost = s * cs_search.w + lambda * length(pred / texel); sad = s; best = 0.0;
        } else if (tid == 6 && use_history) {
            keep(cost, sad, best, from_history(centre), origin, texel, pred, lambda);
        }
        argmin(tid, cost, sad, best);
        float2 around = gs_v[0];
        cost = gs_cost[0]; sad = gs_sad[0]; best = around;
        GroupMemoryBarrierWithGroupSync();
        // Refine: radius r around the best so far, one candidate per thread.
        int r = int(cs_search.x);
        int side = 2 * r + 1;
        if (int(tid) < side * side) {
            keep(cost, sad, best, around + float2(int(tid) % side - r, int(tid) / side - r) * texel, origin, texel, pred, lambda);
        }
    }
    argmin(tid, cost, sad, best);
    if (cs_extra.x > 0.5) {
        // Half-texel refine on the finest level.
        float2 around = gs_v[0];
        cost = gs_cost[0]; sad = gs_sad[0]; best = around;
        GroupMemoryBarrierWithGroupSync();
        if (tid < 9 && tid != 4) {
            keep(cost, sad, best, around + float2(int(tid) % 3 - 1, int(tid) / 3 - 1) * texel * 0.5, origin, texel, pred, lambda);
        }
        argmin(tid, cost, sad, best);
    }
    if (tid == 0) {
        out_flow[gid.xy] = float4(gs_v[0], gs_sad[0], 0.0);
    }
}

// 3x3 median of the finest field (per component), from `parent`.
float median9(float v[9]) {
    [unroll] for (int i = 0; i < 5; i++) {
        [unroll] for (int j = i + 1; j < 9; j++) {
            float lo = min(v[i], v[j]), hi = max(v[i], v[j]);
            v[i] = lo; v[j] = hi;
        }
    }
    return v[4];
}

[numthreads(8, 8, 1)]
void cs_median(uint3 id : SV_DispatchThreadID) {
    if (any(id.xy >= uint2(cs_size.xy))) return;
    int2 m = int2(cs_size.xy) - 1;
    float xs[9], ys[9], ss[9];
    int k = 0;
    [unroll] for (int j = -1; j <= 1; j++) {
        [unroll] for (int i = -1; i <= 1; i++) {
            float4 f = parent.Load(int3(clamp(int2(id.xy) + int2(i, j), int2(0, 0), m), 0));
            xs[k] = f.x; ys[k] = f.y; ss[k] = f.z;
            k++;
        }
    }
    out_flow[id.xy] = float4(median9(xs), median9(ys), median9(ss), 0.0);
}

// Mean |A(x - v/2) - B(x + v/2)| over the 3x3 texels around x (UV), at half res.
float pixel_cost(float2 x, float2 v, float2 texel) {
    float2 h = 0.5 * v;
    float s = 0.0;
    [unroll] for (int j = -1; j <= 1; j++) {
        [unroll] for (int i = -1; i <= 1; i++) {
            float2 o = float2(i, j) * texel;
            s += abs(lum_a.SampleLevel(bilinear, x - h + o, 0) - lum_b.SampleLevel(bilinear, x + h + o, 0));
        }
    }
    return s / 9.0;
}

// Per half-res pixel: the best of the smoothed block vector, the 3x3 nearby block vectors and
// zero, so a moving edge doesn't drag its 16x16 block's background along with it. A group is one
// 8x8 block, so the 9 neighbour vectors and zero are the same for all its threads: each one's
// shifted 10x10 patches of A and B are loaded once into group memory.
groupshared float tile_a[10][10];
groupshared float tile_b[10][10];
[numthreads(8, 8, 1)]
void cs_select(uint3 gid : SV_GroupID, uint3 gt : SV_GroupThreadID, uint gi : SV_GroupIndex) {
    int2 pix = int2(gid.xy) * 8 + int2(gt.xy);
    float2 texel = 1.0 / cs_size.xy;
    float2 x = (float2(pix) + 0.5) * texel;
    uint fw, fh;
    parent.GetDimensions(fw, fh);
    float2 vb = parent.SampleLevel(bilinear, (float2(pix) + 0.5) / 8.0 / float2(fw, fh), 0).xy;
    const float lambda = 0.001;
    float s = pixel_cost(x, vb, texel);
    float cost = s, sad = s;
    float2 best = vb;
    int2 bc = int2(gid.xy);
    for (int c = 0; c < 10; c++) {
        float2 v = c < 9 ? parent.Load(int3(clamp(bc + int2(c % 3 - 1, c / 3 - 1), int2(0, 0), int2(fw, fh) - 1), 0)).xy : float2(0.0, 0.0);
        float2 h = 0.5 * v;
        GroupMemoryBarrierWithGroupSync();
        for (int i = int(gi); i < 100; i += 64) {
            float2 u = (float2(bc * 8 + int2(i % 10, i / 10) - 1) + 0.5) * texel;
            tile_a[i / 10][i % 10] = lum_a.SampleLevel(bilinear, u - h, 0);
            tile_b[i / 10][i % 10] = lum_b.SampleLevel(bilinear, u + h, 0);
        }
        GroupMemoryBarrierWithGroupSync();
        float e = 0.0;
        [unroll] for (int j = 0; j < 3; j++) {
            [unroll] for (int k = 0; k < 3; k++) {
                e += abs(tile_a[gt.y + j][gt.x + k] - tile_b[gt.y + j][gt.x + k]);
            }
        }
        e /= 9.0;
        float total = c < 9 ? e + lambda * length((v - vb) / texel) : e * 0.95 + lambda * length(vb / texel);
        if (total < cost) { cost = total; sad = e; best = v; }
    }
    if (all(pix < int2(cs_size.xy))) {
        out_flow[pix] = float4(best, sad, 0.0);
    }
}

// Score: N-2 (rgb_a) and N (rgb_b) interpolated at t = 0.5, against the real N-1, on every other
// pixel in each direction, for 8 variants: repeat, Blend, Flow (all guards), Flow with no guards,
// then Flow without one guard each: confidence, still pixels, cut and fade, occlusion. Sums:
// [0..8) |error| x 1000, [8..16) pixels more than 20/255 off, [16..24) |error| x 1000 on moving
// pixels only (|N-2 - N| > 10/255), [24] moving samples, [25] samples.
groupshared uint gs_acc[26];
[numthreads(8, 8, 1)]
void cs_score(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi < 26) gs_acc[gi] = 0;
    GroupMemoryBarrierWithGroupSync();
    float2 size = cs_size.zw;
    int2 p = int2(id.xy) * 2;
    if (all(p < int2(size))) {
        float2 src = (float2(p) + 0.5) / size;
        float real = luma(fetch_mid(p, size));
        float4 g = global_stats.Load(int3(0, 0, 0));
        float3 ra = fetch_a(src, size), rb = fetch_b(src, size);
        bool moving = abs(luma(ra) - luma(rb)) > 0.04;
        float e[8];
        e[0] = abs(luma(ra) - real);
        e[1] = abs(luma(interpolate(flow, 1.0, src, 0.5, size, 1, false, g, false)) - real);
        const uint masks[6] = { 15, 0, 14, 13, 11, 7 };
        [unroll] for (int v = 0; v < 6; v++) {
            e[2 + v] = abs(luma(interpolate(flow, 1.0, src, 0.5, size, 2, true, g, false, masks[v])) - real);
        }
        [unroll] for (int k = 0; k < 8; k++) {
            uint q = uint(e[k] * 1000.0 + 0.5);
            InterlockedAdd(gs_acc[k], q);
            InterlockedAdd(gs_acc[8 + k], e[k] > 0.08 ? 1u : 0u);
            if (moving) InterlockedAdd(gs_acc[16 + k], q);
        }
        if (moving) InterlockedAdd(gs_acc[24], 1u);
        InterlockedAdd(gs_acc[25], 1u);
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi < 26) {
        uint ignored;
        score_out.InterlockedAdd(gi * 4, gs_acc[gi], ignored);
    }
}
