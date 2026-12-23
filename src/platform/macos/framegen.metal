// Frame generation's motion pre-pass (docs/spec/v1.md §3.4, ADR 0003; method from #258). Runs once
// per new game frame, into xReveal-owned textures. Each kernel is a tile dispatch in a render pass
// of its own, not compute: the first compute or blit encoder costs Metal ~40 MB of GPU-owned memory
// (#265). Each threadgroup is one 16x16 tile with the HLSL's `numthreads`, and its threadgroup
// memory is passed in, as tile functions require:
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
// The per-refresh warp and blend is the video pass's blend mode (`video.metal`, `blend_fragment`).
// Designed after the AMD FidelityFX Optical Flow family (MIT), written from scratch. Mirrors
// `framegen.hlsl` line for line: same kernels, maths, constants and candidate order.
#include <metal_stdlib>
using namespace metal;

// Every SampleLevel in the HLSL is a normalized-coordinate linear fetch, clamped at the edges.
constexpr sampler bilinear(coord::normalized, filter::linear, address::clamp_to_edge);

struct Cs {
    float4 cs_size;   // xy output size, zw input size (texels)
    float4 cs_search; // x radius (texels of this level), y coarsest (1/0), z lambda, w zero-vector bias
    float4 cs_extra;  // x sub-texel refine / residual wanted (1/0), y history scale, z history on (1/0), w layout
    float4 cs_more;   // xy level-0 luma size, z this level's block size (texels: 8, or 4 on Fine motion's finest), w an extra quarter-texel refine ring (1/0)
};

// Bindings, by kernel: uniforms buffer(0); textures 0 plane (the frame's first upload plane),
// 1 lum_a, 2 lum_b, 3 parent (a coarser or finer block field, by pass), 4 history (last pair's
// block field, after the median); outputs 5 out_lum, 6 out_flow, 7 out_global.

// One pixel's luma from the first upload plane, by layout (0 NV12, 1 YUY2, 2 decoded 4:4:4).
static float plane_luma(texture2d<float> plane, int2 p, int layout) {
    if (layout == 2) return plane.read(uint2(p.x * 3, p.y)).r;
    if (layout == 1) {
        float4 texel = plane.read(uint2(p.x / 2, p.y));
        return (p.x & 1) ? texel.b : texel.r;
    }
    return plane.read(uint2(p)).r;
}

// Full-size luma -> half-size (2x2 box: also takes the edge off the card's compression noise).
kernel void cs_luma(constant Cs& u [[buffer(0)]],
                    texture2d<float> plane [[texture(0)]],
                    texture2d<float, access::write> out_lum [[texture(5)]],
                    ushort2 tg [[threadgroup_position_in_grid]],
                    ushort2 tl [[thread_position_in_threadgroup]]) {
    uint3 id = uint3(uint2(tg) * 8 + uint2(tl), 0);
    if (any(id.xy >= uint2(u.cs_size.xy))) return;
    int2 p = int2(id.xy) * 2;
    int2 m = int2(u.cs_size.zw) - 1;
    int layout = int(u.cs_extra.w + 0.5);
    float l = plane_luma(plane, min(p, m), layout) + plane_luma(plane, min(p + int2(1, 0), m), layout)
            + plane_luma(plane, min(p + int2(0, 1), m), layout) + plane_luma(plane, min(p + int2(1, 1), m), layout);
    out_lum.write(float4(l * 0.25), id.xy);
}

// One pyramid level -> the next (2x2 box), from lum_b.
kernel void cs_luma_down(constant Cs& u [[buffer(0)]],
                         texture2d<float> lum_b [[texture(2)]],
                         texture2d<float, access::write> out_lum [[texture(5)]],
                         ushort2 tg [[threadgroup_position_in_grid]],
                         ushort2 tl [[thread_position_in_threadgroup]]) {
    uint3 id = uint3(uint2(tg) * 8 + uint2(tl), 0);
    if (any(id.xy >= uint2(u.cs_size.xy))) return;
    int2 p = int2(id.xy) * 2;
    int2 m = int2(u.cs_size.zw) - 1;
    float l = lum_b.read(uint2(min(p, m))).r + lum_b.read(uint2(min(p + int2(1, 0), m))).r
            + lum_b.read(uint2(min(p + int2(0, 1), m))).r + lum_b.read(uint2(min(p + int2(1, 1), m))).r;
    out_lum.write(float4(l * 0.25), id.xy);
}

// Mean A, mean B and mean |A - B| over the coarsest level, in one group; and, when a block field
// is bound (cs_extra.x), its mean best-match residual (else -1).
// Every thread reaches every barrier: nothing returns early.
kernel void cs_global(constant Cs& u [[buffer(0)]],
                      texture2d<float> lum_a [[texture(1)]],
                      texture2d<float> lum_b [[texture(2)]],
                      texture2d<float> parent [[texture(3)]],
                      texture2d<float, access::write> out_global [[texture(7)]],
                      ushort2 tl [[thread_position_in_threadgroup]],
                      threadgroup float4* gs_sum [[threadgroup(0)]]) {
    uint tid = uint(tl.y) * 16 + uint(tl.x);
    uint w = uint(u.cs_size.z), h = uint(u.cs_size.w), n = w * h;
    float4 s = 0.0;
    for (uint i = tid; i < n; i += 256) {
        uint2 p = uint2(i % w, i / w);
        float a = lum_a.read(p).r, b = lum_b.read(p).r;
        s.xyz += float3(a, b, abs(a - b));
    }
    uint fw = 1, fh = 1;
    if (u.cs_extra.x > 0.5) {
        fw = parent.get_width();
        fh = parent.get_height();
        for (uint j = tid; j < fw * fh; j += 256) {
            s.w += parent.read(uint2(j % fw, j / fw)).z;
        }
    }
    gs_sum[tid] = s;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint k = 128; k > 0; k >>= 1) {
        if (tid < k) gs_sum[tid] += gs_sum[tid + k];
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
    if (tid == 0) out_global.write(float4(gs_sum[0].xyz / float(n), u.cs_extra.x > 0.5 ? gs_sum[0].w / float(fw * fh) : -1.0), uint2(0, 0));
}

// Mean |A(x - v/2) - B(x + v/2)| over one 8x8 block whose first texel centre is `origin` (UV).
static float block_sad(texture2d<float> lum_a, texture2d<float> lum_b, float2 origin, float2 v, float2 texel) {
    float s = 0.0;
    float2 h = 0.5 * v;
    for (int j = 0; j < 8; j++) {
        for (int i = 0; i < 8; i++) {
            float2 x = origin + float2(i, j) * texel;
            s += abs(lum_a.sample(bilinear, x - h, level(0)).r - lum_b.sample(bilinear, x + h, level(0)).r);
        }
    }
    return s / 64.0;
}

// One level of the motion search: a 64-thread group per 8x8 block, candidates spread over the
// threads, then an argmin in group memory (`gs_cost`, `gs_sad`, `gs_v`, declared in the kernel).
// Vectors are in UV (the same at every level).

static void keep(thread float& cost, thread float& sad, thread float2& best, float2 v, float2 origin, float2 texel, float2 pred, float lambda,
                 texture2d<float> lum_a, texture2d<float> lum_b) {
    float s = block_sad(lum_a, lum_b, origin, v, texel);
    float c = s + lambda * length((v - pred) / texel);
    if (c < cost) { cost = c; sad = s; best = v; }
}

// Called by every thread of the group (it holds barriers).
static void argmin(uint tid, float cost, float sad, float2 v, threadgroup float* gs_cost, threadgroup float* gs_sad, threadgroup float2* gs_v) {
    gs_cost[tid] = cost; gs_sad[tid] = sad; gs_v[tid] = v;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint k = 32; k > 0; k >>= 1) {
        if (tid < k && gs_cost[tid + k] < gs_cost[tid]) {
            gs_cost[tid] = gs_cost[tid + k]; gs_sad[tid] = gs_sad[tid + k]; gs_v[tid] = gs_v[tid + k];
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
}

// Last pair's vector for the block centred at `centre` (UV), scaled to this pair's span.
static float2 from_history(texture2d<float> history, constant Cs& u, float2 centre) {
    uint hw = history.get_width(), hh = history.get_height();
    return history.sample(bilinear, centre * u.cs_more.xy / u.cs_more.z / float2(hw, hh), level(0)).xy * u.cs_extra.y;
}

kernel void cs_motion(constant Cs& u [[buffer(0)]],
                      texture2d<float> lum_a [[texture(1)]],
                      texture2d<float> lum_b [[texture(2)]],
                      texture2d<float> parent [[texture(3)]],
                      texture2d<float> history [[texture(4)]],
                      texture2d<float, access::write> out_flow [[texture(6)]],
                      ushort2 tg [[threadgroup_position_in_grid]],
                      ushort2 tl [[thread_position_in_threadgroup]],
                      threadgroup float* gs_cost [[threadgroup(0)]],
                      threadgroup float* gs_sad [[threadgroup(1)]],
                      threadgroup float2* gs_v [[threadgroup(2)]]) {
    uint2 gid = uint2(tg);
    uint tid = uint(tl.y) * 8 + uint(tl.x);

    float2 texel = 1.0 / u.cs_size.zw;
    float block = u.cs_more.z;
    float2 origin = (float2(gid) * block + 0.5) * texel;
    float2 centre = origin + (block - 1.0) * 0.5 * texel;
    float lambda = u.cs_search.z;
    bool use_history = u.cs_extra.z > 0.5;
    float cost = 1e9, sad = 1e9;
    float2 best = 0.0;
    float2 pred = 0.0;

    if (u.cs_search.y > 0.5) {
        // Coarsest: an exhaustive search around zero, the zero vector biased; plus last pair's
        // vector, which reaches past the radius on fast pans.
        int r = int(u.cs_search.x);
        int side = 2 * r + 1;
        for (int c = int(tid); c < side * side; c += 64) {
            float2 v = float2(c % side - r, c / side - r) * texel;
            float s = block_sad(lum_a, lum_b, origin, v, texel);
            float k = (c == side * side / 2) ? s * u.cs_search.w : s + lambda * length(v / texel);
            if (k < cost) { cost = k; sad = s; best = v; }
        }
        if (use_history && tid == 0) {
            float2 v = from_history(history, u, centre);
            float s = block_sad(lum_a, lum_b, origin, v, texel);
            if (s < cost) { cost = s; sad = s; best = v; }
        }
    } else {
        // Candidates: the coarser level's vectors for this block and its 4 neighbours, zero, and
        // last pair's vector.
        uint pw = parent.get_width(), ph = parent.get_height();
        int2 pc = clamp(int2(floor(centre * u.cs_size.zw * 0.5 / 8.0)), int2(0, 0), int2(pw, ph) - 1);
        pred = parent.read(uint2(pc)).xy;
        if (tid < 5) {
            const int2 offs[5] = { int2(0, 0), int2(1, 0), int2(-1, 0), int2(0, 1), int2(0, -1) };
            int2 q = clamp(pc + offs[tid], int2(0, 0), int2(pw, ph) - 1);
            keep(cost, sad, best, parent.read(uint2(q)).xy, origin, texel, pred, lambda, lum_a, lum_b);
        } else if (tid == 5) {
            float s = block_sad(lum_a, lum_b, origin, 0.0, texel);
            cost = s * u.cs_search.w + lambda * length(pred / texel); sad = s; best = 0.0;
        } else if (tid == 6 && use_history) {
            keep(cost, sad, best, from_history(history, u, centre), origin, texel, pred, lambda, lum_a, lum_b);
        }
        argmin(tid, cost, sad, best, gs_cost, gs_sad, gs_v);
        float2 around = gs_v[0];
        cost = gs_cost[0]; sad = gs_sad[0]; best = around;
        threadgroup_barrier(mem_flags::mem_threadgroup);
        // Refine: a small radius around the best so far, one candidate per thread.
        int r = int(u.cs_search.x);
        int side = 2 * r + 1;
        if (int(tid) < side * side) {
            keep(cost, sad, best, around + float2(int(tid) % side - r, int(tid) / side - r) * texel, origin, texel, pred, lambda, lum_a, lum_b);
        }
    }
    argmin(tid, cost, sad, best, gs_cost, gs_sad, gs_v);
    if (u.cs_extra.x > 0.5) {
        // Sub-texel refine on the finest level: today's half-texel ring. Fine motion (cs_more.w)
        // adds a quarter-texel ring before it (#298): scrolling text, slow pans and particles get
        // their own sub-texel vectors.
        float2 around = gs_v[0];
        cost = gs_cost[0]; sad = gs_sad[0]; best = around;
        threadgroup_barrier(mem_flags::mem_threadgroup);
        if (u.cs_more.w > 0.5) {
            constexpr float2 ring[8] = { float2(1, 0), float2(1, 1), float2(0, 1), float2(-1, 1), float2(-1, 0), float2(-1, -1), float2(0, -1), float2(1, -1) };
            if (tid < 8) {
                keep(cost, sad, best, around + ring[tid] * texel * 0.25, origin, texel, pred, lambda, lum_a, lum_b);
            }
            argmin(tid, cost, sad, best, gs_cost, gs_sad, gs_v);
            around = gs_v[0];
            cost = gs_cost[0]; sad = gs_sad[0]; best = around;
            threadgroup_barrier(mem_flags::mem_threadgroup);
        }
        if (tid < 9 && tid != 4) {
            keep(cost, sad, best, around + float2(int(tid) % 3 - 1, int(tid) / 3 - 1) * texel * 0.5, origin, texel, pred, lambda, lum_a, lum_b);
        }
        argmin(tid, cost, sad, best, gs_cost, gs_sad, gs_v);
    }
    if (tid == 0) {
        out_flow.write(float4(gs_v[0], gs_sad[0], 0.0), gid);
    }
}

// 3x3 median of the finest field (per component), from `parent`.
static float median9(thread float* v) {
    for (int i = 0; i < 5; i++) {
        for (int j = i + 1; j < 9; j++) {
            float lo = min(v[i], v[j]), hi = max(v[i], v[j]);
            v[i] = lo; v[j] = hi;
        }
    }
    return v[4];
}

kernel void cs_median(constant Cs& u [[buffer(0)]],
                      texture2d<float> parent [[texture(3)]],
                      texture2d<float, access::write> out_flow [[texture(6)]],
                      ushort2 tg [[threadgroup_position_in_grid]],
                      ushort2 tl [[thread_position_in_threadgroup]]) {
    uint3 id = uint3(uint2(tg) * 8 + uint2(tl), 0);
    if (any(id.xy >= uint2(u.cs_size.xy))) return;
    int2 m = int2(u.cs_size.xy) - 1;
    float xs[9], ys[9], ss[9];
    int k = 0;
    for (int j = -1; j <= 1; j++) {
        for (int i = -1; i <= 1; i++) {
            float4 f = parent.read(uint2(clamp(int2(id.xy) + int2(i, j), int2(0, 0), m)));
            xs[k] = f.x; ys[k] = f.y; ss[k] = f.z;
            k++;
        }
    }
    out_flow.write(float4(median9(xs), median9(ys), median9(ss), 0.0), id.xy);
}

// Mean |A(x - v/2) - B(x + v/2)| over the 3x3 texels around x (UV), at half res.
static float pixel_cost(texture2d<float> lum_a, texture2d<float> lum_b, float2 x, float2 v, float2 texel) {
    float2 h = 0.5 * v;
    float s = 0.0;
    for (int j = -1; j <= 1; j++) {
        for (int i = -1; i <= 1; i++) {
            float2 o = float2(i, j) * texel;
            s += abs(lum_a.sample(bilinear, x - h + o, level(0)).r - lum_b.sample(bilinear, x + h + o, level(0)).r);
        }
    }
    return s / 9.0;
}

// Per half-res pixel: the smoothed block vector, its match cost, and how much the 3x3 patch
// around it changed in place (for the blend's still test). Choosing among nearby vectors per
// pixel tore moving edges into fragments (#265): a smooth field keeps them whole, and where it
// breaks at an object's edge the blend cross-fades instead.
kernel void cs_select(constant Cs& u [[buffer(0)]],
                      texture2d<float> lum_a [[texture(1)]],
                      texture2d<float> lum_b [[texture(2)]],
                      texture2d<float> parent [[texture(3)]],
                      texture2d<float, access::write> out_flow [[texture(6)]],
                      ushort2 tg [[threadgroup_position_in_grid]],
                      ushort2 tl [[thread_position_in_threadgroup]]) {
    uint3 id = uint3(uint2(tg) * 8 + uint2(tl), 0);
    int2 pix = int2(id.xy);
    if (any(pix >= int2(u.cs_size.xy))) return;
    float2 texel = 1.0 / u.cs_size.xy;
    float2 x = (float2(pix) + 0.5) * texel;
    uint fw = parent.get_width(), fh = parent.get_height();
    float2 v = parent.sample(bilinear, (float2(pix) + 0.5) / u.cs_more.z / float2(fw, fh), level(0)).xy;
    out_flow.write(float4(v, pixel_cost(lum_a, lum_b, x, v, texel), pixel_cost(lum_a, lum_b, x, 0.0, texel)), uint2(pix));
}

// Fine motion's verification mask (#298): per half-res pixel, how well the field agrees with
// itself across the pair — the cheap stand-in for the forward-backward check (Sundaram, Brox,
// Keutzer, ECCV 2010) that one field allows. Motion is locally rigid, so the vector at a pixel's
// landing site x + v must agree with the pixel's own; where it doesn't (an occlusion edge, or a
// wrong vector), the blend's warp weight drops. Two texels of disagreement still count as
// consistent; twelve, and the pixel doesn't warp.
kernel void cs_verify(constant Cs& u [[buffer(0)]],
                      texture2d<float> parent [[texture(3)]],
                      texture2d<float, access::write> out_lum [[texture(5)]],
                      ushort2 tg [[threadgroup_position_in_grid]],
                      ushort2 tl [[thread_position_in_threadgroup]]) {
    uint3 id = uint3(uint2(tg) * 8 + uint2(tl), 0);
    if (any(id.xy >= uint2(u.cs_size.xy))) return;
    float2 texel = 1.0 / u.cs_size.xy;
    float2 v = parent.read(id.xy).xy;
    int2 q = clamp(int2((float2(id.xy) + 0.5) + v * u.cs_size.xy), int2(0, 0), int2(u.cs_size.xy) - 1);
    float err = length((v - parent.read(uint2(q)).xy) / texel);
    out_lum.write(float4(1.0 - saturate((err - 2.0) / 10.0)), id.xy);
}

// A new game frame's planes into xReveal's own copies, texel for texel. A render pass rather than a
// blit: the first blit or compute encoder costs Metal ~40 MB of GPU-owned memory for good (#265).
struct CopyOut {
    float4 position [[position]];
};

vertex CopyOut copy_vertex(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    CopyOut out;
    out.position = float4(p * 2.0 - 1.0, 0.0, 1.0);
    return out;
}

fragment float4 copy_fragment(CopyOut in [[stage_in]], texture2d<float> from [[texture(0)]]) {
    return from.read(uint2(in.position.xy));
}
