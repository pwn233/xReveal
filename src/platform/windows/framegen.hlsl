// PROTOTYPE (xReveal#258), throwaway, never merged: frame generation on the live video thread.
//
// Per real frame (compute): the frame, already turned into RGB at source size by the normal video
// shader, gives a half-res luma pyramid (4 levels); global stats of the previous and new frame
// (cut / fade / global motion); and, in Flow mode, a block-matching motion field (8x8 blocks,
// coarse to fine, bilateral: A at x - v/2 against B at x + v/2), then a 3x3 median.
// Per refresh (pixel): the in-between picture at phase t between A (previous) and B (newest).
//
// Design after the AMD FidelityFX Optical Flow family (MIT), written from scratch; no LSFG code.

SamplerState bilinear : register(s0);

// ---------------------------------------------------------------- per refresh: the in-between picture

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

Texture2D<float4> rgb_a : register(t0);
Texture2D<float4> rgb_b : register(t1);
Texture2D<float4> flow : register(t2);
Texture2D<float4> global_stats : register(t3);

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

float4 weights(float t) {
    float t2 = t * t, t3 = t2 * t;
    return 0.5 * float4(-t3 + 2.0 * t2 - t, 3.0 * t3 - 5.0 * t2 + 2.0, -3.0 * t3 + 4.0 * t2 + t, t3 - t2);
}

// The video shader's 5-fetch Catmull-Rom, on the RGB texture.
float3 catmull_rom_5(Texture2D<float4> plane, float2 position, float2 size) {
    float2 lp = position * size - 0.5;
    float2 li = floor(lp);
    float4 wx = weights(lp.x - li.x), wy = weights(lp.y - li.y);
    float3 sx = float3(wx.x, wx.y + wx.z, wx.w), sy = float3(wy.x, wy.y + wy.z, wy.w);
    float3 px = li.x + 0.5 + float3(-1.0, wx.z / sx.y, 2.0);
    float3 py = li.y + 0.5 + float3(-1.0, wy.z / sy.y, 2.0);
    float4 sum = sx.y * (sy.x * plane.SampleLevel(bilinear, float2(px.y, py.x) / size, 0) + sy.y * plane.SampleLevel(bilinear, float2(px.y, py.y) / size, 0)
                         + sy.z * plane.SampleLevel(bilinear, float2(px.y, py.z) / size, 0))
               + sy.y * (sx.x * plane.SampleLevel(bilinear, float2(px.x, py.y) / size, 0) + sx.z * plane.SampleLevel(bilinear, float2(px.z, py.y) / size, 0));
    return saturate(sum.rgb / (sx.y + sy.y - sx.y * sy.y));
}

float luma(float3 c) { return dot(c, float3(0.2126, 0.7152, 0.0722)); }

// Thresholds, in luma 0..1 (gamma-encoded). Tuned by eye on the PS5.
static const float CUT = 0.16;          // mean |A - B| at 1/16 res: a scene cut
static const float MOTION = 0.045;      // Blend: mean |A - B| above this shows the nearest real frame
static const float FADE = 0.012;        // |mean A - mean B|: a fade, where flow is unreliable

float4 ps_gen(VertexOut i) : SV_Target {
    float t = gen.x;
    int mode = int(gen.y + 0.5);
    float2 size = gen.zw;
    float2 src = source_uv(i.uv);
    float3 a0 = catmull_rom_5(rgb_a, src, size);
    float3 b0 = catmull_rom_5(rgb_b, src, size);
    float3 nearest = t < 0.5 ? a0 : b0;
    float4 g = global_stats.Load(int3(0, 0, 0)); // mean A, mean B, mean |A - B|
    if (t <= 0.0) return float4(a0, 1.0);
    if (t >= 1.0) return float4(b0, 1.0);
    if (g.z > CUT) return float4(nearest, 1.0);
    float3 blend = lerp(a0, b0, t);
    if (mode == 1 || gen2.y < 0.5) {
        return float4(g.z > MOTION ? nearest : blend, 1.0);
    }

    float4 f = flow.SampleLevel(bilinear, src, 0);
    float2 v = f.xy; // A → B motion, in source UV
    // How well the block matched (mean |A - B| per texel at the best vector).
    float conf = 1.0 - saturate((f.z - 0.02) / 0.06);
    conf *= 1.0 - saturate((abs(g.x - g.y) - FADE) / FADE);
    float3 a = catmull_rom_5(rgb_a, src - t * v, size);
    float3 b = catmull_rom_5(rgb_b, src + (1.0 - t) * v, size);
    // The two warps disagree (occlusion, wrong vector): trust the nearer real frame's warp.
    float disagree = saturate((abs(luma(a) - luma(b)) - 0.06) / 0.08);
    float3 warped = lerp(lerp(a, b, t), t < 0.5 ? a : b, disagree);
    // A pixel that didn't change (HUD, text over a moving world): no warp.
    float still = 1.0 - saturate((abs(luma(a0) - luma(b0)) - 0.012) / 0.03);
    float3 o = lerp(blend, warped, conf * (1.0 - still));
    if (gen2.x > 0.5) {
        // F9: the motion field over the picture (red/green = x/y, blue = low confidence).
        float2 px = v * size;
        o = lerp(o, float3(saturate(0.5 + px / 40.0), 1.0 - conf), 0.6);
    }
    return float4(o, 1.0);
}

// ---------------------------------------------------------------- per real frame: compute

cbuffer Cs : register(b2) {
    float4 cs_size;   // xy output size, zw input size (texels)
    float4 cs_search; // x radius (texels of this level), y coarsest (1/0), z lambda, w zero-vector bias
    float4 cs_extra;  // x half-texel refine (1/0)
};

Texture2D<float4> cs_rgb : register(t4);
Texture2D<float> lum_a : register(t5);
Texture2D<float> lum_b : register(t6);
Texture2D<float4> parent : register(t7);
RWTexture2D<unorm float> out_lum : register(u0);
RWTexture2D<float4> out_flow : register(u1);
RWTexture2D<float4> out_global : register(u2);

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

// Mean A, mean B and mean |A - B| over the coarsest level, in one group.
groupshared float3 gs_sum[256];
[numthreads(256, 1, 1)]
void cs_global(uint3 tid : SV_GroupThreadID) {
    uint w = uint(cs_size.z), h = uint(cs_size.w), n = w * h;
    float3 s = 0.0;
    for (uint i = tid.x; i < n; i += 256) {
        int3 p = int3(i % w, i / w, 0);
        float a = lum_a.Load(p), b = lum_b.Load(p);
        s += float3(a, b, abs(a - b));
    }
    gs_sum[tid.x] = s;
    GroupMemoryBarrierWithGroupSync();
    [unroll] for (uint k = 128; k > 0; k >>= 1) {
        if (tid.x < k) gs_sum[tid.x] += gs_sum[tid.x + k];
        GroupMemoryBarrierWithGroupSync();
    }
    if (tid.x == 0) out_global[uint2(0, 0)] = float4(gs_sum[0] / float(n), 0.0);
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

[numthreads(64, 1, 1)]
void cs_motion(uint3 gid : SV_GroupID, uint tid : SV_GroupIndex) {
    float2 texel = 1.0 / cs_size.zw;
    float2 origin = (float2(gid.xy) * 8.0 + 0.5) * texel;
    float2 centre = (float2(gid.xy) * 8.0 + 4.0) * texel;
    float lambda = cs_search.z;
    float cost = 1e9, sad = 1e9;
    float2 best = 0.0;
    float2 pred = 0.0;

    if (cs_search.y > 0.5) {
        // Coarsest: an exhaustive search around zero, radius r, the zero vector biased.
        int r = int(cs_search.x);
        int side = 2 * r + 1;
        for (int c = int(tid); c < side * side; c += 64) {
            float2 v = float2(c % side - r, c / side - r) * texel;
            float s = block_sad(origin, v, texel);
            float k = (c == side * side / 2) ? s * cs_search.w : s + lambda * length(v / texel);
            if (k < cost) { cost = k; sad = s; best = v; }
        }
    } else {
        // Candidates from the coarser level (this block's parent and 4 neighbours), and zero.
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
    // Partial selection sort: the 5th smallest.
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
    out_flow[id.xy] = float4(median9(xs), median9(ys), median9(ss), parent.Load(int3(id.xy, 0)).w);
}
