// Frame generation's motion pre-pass (docs/spec/v1.md §3.4, ADR 0003; method from #258). Runs once
// per new game frame, in compute, into xReveal-owned textures:
//
// 1. A half-res luma pyramid (5 levels) straight from the frame's own upload planes.
// 2. A block-matching motion field (8x8 blocks, coarse to fine, two-way: A at x - v/2 against B at
//    x + v/2), with the last pair's field as a candidate. The finest level's block size is a
//    parameter (`cs_more.z`): 4x4 blocks with a full 8x8 SAD patch is the Fine motion tier
//    (#298), 8x8 is today's Flow.
// 3. A 3x3 median of the finest field.
// 4. Per half-res pixel, the smoothed block vector, its match cost and the in-place change.
// 5. Global stats for the guards: mean A, mean B, mean |A - B| on the coarsest level and the mean
//    block residual at the best vectors. Fine motion adds a per-pixel verification mask
//    (`cs_verify`): how well the field agrees with itself across the pair.
//
// The per-refresh warp and blend is the video pass's blend mode (`video.hlsl`, `ps_blend`).
// Designed after the AMD FidelityFX Optical Flow family (MIT), written from scratch.

SamplerState bilinear : register(s0);

cbuffer Cs : register(b0) {
    float4 cs_size;   // xy output size, zw input size (texels)
    float4 cs_search; // x radius (texels of this level), y coarsest (1/0), z lambda, w zero-vector bias
    float4 cs_extra;  // x sub-texel refine / residual wanted (1/0), y history scale, z history on (1/0), w layout
    float4 cs_more;   // xy level-0 luma size, z this level's block size (texels: 8, or 4 on Fine motion's finest), w an extra quarter-texel refine ring (1/0)
};

Texture2D<float4> plane : register(t0);   // the frame's first upload plane
Texture2D<float> lum_a : register(t1);
Texture2D<float> lum_b : register(t2);
Texture2D<float4> parent : register(t3);  // a coarser or finer block field, by pass
Texture2D<float4> history : register(t4); // last pair's block field (after the median)
RWTexture2D<unorm float> out_lum : register(u0);
RWTexture2D<float4> out_flow : register(u1);
RWTexture2D<float4> out_global : register(u2);

// One pixel's luma from the first upload plane, by layout (0 NV12, 1 YUY2, 2 decoded 4:4:4).
float plane_luma(int2 p, int layout) {
    if (layout == 2) return plane.Load(int3(p.x * 3, p.y, 0)).r;
    if (layout == 1) {
        float4 texel = plane.Load(int3(p.x / 2, p.y, 0));
        return (p.x & 1) ? texel.b : texel.r;
    }
    return plane.Load(int3(p, 0)).r;
}

// Full-size luma -> half-size (2x2 box: also takes the edge off the card's compression noise).
[numthreads(8, 8, 1)]
void cs_luma(uint3 id : SV_DispatchThreadID) {
    if (any(id.xy >= uint2(cs_size.xy))) return;
    int2 p = int2(id.xy) * 2;
    int2 m = int2(cs_size.zw) - 1;
    int layout = int(cs_extra.w + 0.5);
    float l = plane_luma(min(p, m), layout) + plane_luma(min(p + int2(1, 0), m), layout)
            + plane_luma(min(p + int2(0, 1), m), layout) + plane_luma(min(p + int2(1, 1), m), layout);
    out_lum[id.xy] = l * 0.25;
}

// One pyramid level -> the next (2x2 box), from lum_b.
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
    return history.SampleLevel(bilinear, centre * cs_more.xy / cs_more.z / float2(hw, hh), 0).xy * cs_extra.y;
}

[numthreads(64, 1, 1)]
void cs_motion(uint3 gid : SV_GroupID, uint tid : SV_GroupIndex) {
    float2 texel = 1.0 / cs_size.zw;
    float block = cs_more.z;
    float2 origin = (float2(gid.xy) * block + 0.5) * texel;
    float2 centre = origin + (block - 1.0) * 0.5 * texel;
    float lambda = cs_search.z;
    bool use_history = cs_extra.z > 0.5;
    float cost = 1e9, sad = 1e9;
    float2 best = 0.0;
    float2 pred = 0.0;

    if (cs_search.y > 0.5) {
        // Coarsest: an exhaustive search around zero, the zero vector biased; plus last pair's
        // vector, which reaches past the radius on fast pans.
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
        // Candidates: the coarser level's vectors for this block and its 4 neighbours, zero, and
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
        // Refine: a small radius around the best so far, one candidate per thread.
        int r = int(cs_search.x);
        int side = 2 * r + 1;
        if (int(tid) < side * side) {
            keep(cost, sad, best, around + float2(int(tid) % side - r, int(tid) / side - r) * texel, origin, texel, pred, lambda);
        }
    }
    argmin(tid, cost, sad, best);
    if (cs_extra.x > 0.5) {
        // Sub-texel refine on the finest level: today's half-texel ring. Fine motion (cs_more.w)
        // adds a quarter-texel ring before it (#298): scrolling text, slow pans and particles get
        // their own sub-texel vectors.
        float2 around = gs_v[0];
        cost = gs_cost[0]; sad = gs_sad[0]; best = around;
        GroupMemoryBarrierWithGroupSync();
        if (cs_more.w > 0.5) {
            static const float2 ring[8] = { float2(1, 0), float2(1, 1), float2(0, 1), float2(-1, 1), float2(-1, 0), float2(-1, -1), float2(0, -1), float2(1, -1) };
            if (tid < 8) {
                keep(cost, sad, best, around + ring[tid] * texel * 0.25, origin, texel, pred, lambda);
            }
            argmin(tid, cost, sad, best);
            around = gs_v[0];
            cost = gs_cost[0]; sad = gs_sad[0]; best = around;
            GroupMemoryBarrierWithGroupSync();
        }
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

// Per half-res pixel: the smoothed block vector, its match cost, and how much the 3x3 patch
// around it changed in place (for the blend's still test). Choosing among nearby vectors per
// pixel tore moving edges into fragments (#265): a smooth field keeps them whole, and where it
// breaks at an object's edge the blend cross-fades instead.
[numthreads(8, 8, 1)]
void cs_select(uint3 id : SV_DispatchThreadID) {
    int2 pix = int2(id.xy);
    if (any(pix >= int2(cs_size.xy))) return;
    float2 texel = 1.0 / cs_size.xy;
    float2 x = (float2(pix) + 0.5) * texel;
    uint fw, fh;
    parent.GetDimensions(fw, fh);
    float2 v = parent.SampleLevel(bilinear, (float2(pix) + 0.5) / cs_more.z / float2(fw, fh), 0).xy;
    out_flow[pix] = float4(v, pixel_cost(x, v, texel), pixel_cost(x, 0.0, texel));
}

// Fine motion's verification mask (#298): per half-res pixel, how well the field agrees with
// itself across the pair — the cheap stand-in for the forward-backward check (Sundaram, Brox,
// Keutzer, ECCV 2010) that one field allows. Motion is locally rigid, so the vector at a pixel's
// landing site x + v must agree with the pixel's own; where it doesn't (an occlusion edge, or a
// wrong vector), the blend's warp weight drops. Two texels of disagreement still count as
// consistent; twelve, and the pixel doesn't warp.
[numthreads(8, 8, 1)]
void cs_verify(uint3 id : SV_DispatchThreadID) {
    if (any(id.xy >= uint2(cs_size.xy))) return;
    float2 texel = 1.0 / cs_size.xy;
    float2 v = parent.Load(int3(id.xy, 0)).xy;
    int2 q = clamp(int2((float2(id.xy) + 0.5) + v * cs_size.xy), int2(0, 0), int2(cs_size.xy) - 1);
    float err = length((v - parent.Load(int3(q, 0)).xy) / texel);
    out_lum[id.xy] = 1.0 - saturate((err - 2.0) / 10.0);
}
