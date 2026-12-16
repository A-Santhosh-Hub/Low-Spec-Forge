// LowSpecForge in-game upscaler (runs inside the d3d11.dll proxy, once per frame).
//
// The game renders at a reduced resolution into a back buffer the proxy owns. This pass
// reconstructs the full-resolution image:
//   1. 9-tap Catmull-Rom bicubic (5 bilinear fetches less than a naive 16-tap bicubic)
//   2. De-ringing clamp to the 2x2 source neighbourhood (same idea as FSR1 EASU)
//   3. Contrast-adaptive sharpening (CAS) to restore edge contrast lost to upscaling
// Cost on a GTX 1650 at 1920x1080 output: ~0.15 ms, versus the many ms saved by rendering
// fewer pixels.

cbuffer UpscaleConstants : register(b0)
{
    float2 srcSize;      // game buffer size in pixels
    float2 invSrcSize;   // 1 / srcSize
    float  sharpness;    // 0 = soft .. 1 = max
    float  isLinear;     // 1 when the buffer stores linear (float) data: skip saturate
    float2 pad;
};

Texture2D<float4> src : register(t0);
SamplerState linearClamp : register(s0);

struct VSOut
{
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint id : SV_VertexID)
{
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}

float3 Fetch(float2 uv)
{
    return src.SampleLevel(linearClamp, uv, 0).rgb;
}

float3 CatmullRom9(float2 uv)
{
    float2 samplePos = uv * srcSize;
    float2 tc1 = floor(samplePos - 0.5) + 0.5;
    float2 f = samplePos - tc1;

    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);

    float2 w12 = w1 + w2;
    float2 tc0  = (tc1 - 1.0) * invSrcSize;
    float2 tc3  = (tc1 + 2.0) * invSrcSize;
    float2 tc12 = (tc1 + w2 / w12) * invSrcSize;

    float3 r = 0.0;
    r += Fetch(float2(tc0.x,  tc0.y))  * (w0.x  * w0.y);
    r += Fetch(float2(tc12.x, tc0.y))  * (w12.x * w0.y);
    r += Fetch(float2(tc3.x,  tc0.y))  * (w3.x  * w0.y);
    r += Fetch(float2(tc0.x,  tc12.y)) * (w0.x  * w12.y);
    r += Fetch(float2(tc12.x, tc12.y)) * (w12.x * w12.y);
    r += Fetch(float2(tc3.x,  tc12.y)) * (w3.x  * w12.y);
    r += Fetch(float2(tc0.x,  tc3.y))  * (w0.x  * w3.y);
    r += Fetch(float2(tc12.x, tc3.y))  * (w12.x * w3.y);
    r += Fetch(float2(tc3.x,  tc3.y))  * (w3.x  * w3.y);
    return r;
}

float4 ps_main(VSOut i) : SV_TARGET
{
    // 2x2 nearest source texels -> de-ringing bounds
    float2 p = i.uv * srcSize - 0.5;
    int2 ip = int2(floor(p));
    int2 maxI = int2(srcSize) - 1;
    float3 a = src.Load(int3(clamp(ip,               int2(0, 0), maxI), 0)).rgb;
    float3 b = src.Load(int3(clamp(ip + int2(1, 0),  int2(0, 0), maxI), 0)).rgb;
    float3 c = src.Load(int3(clamp(ip + int2(0, 1),  int2(0, 0), maxI), 0)).rgb;
    float3 d = src.Load(int3(clamp(ip + int2(1, 1),  int2(0, 0), maxI), 0)).rgb;
    float3 lo = min(min(a, b), min(c, d));
    float3 hi = max(max(a, b), max(c, d));

    float3 col = clamp(CatmullRom9(i.uv), lo, hi);

    if (sharpness > 0.001)
    {
        // CAS: sharpen less where local contrast is already high (no halos), more in flat detail.
        float3 n = Fetch(i.uv + float2(0.0, -invSrcSize.y));
        float3 s = Fetch(i.uv + float2(0.0,  invSrcSize.y));
        float3 w = Fetch(i.uv + float2(-invSrcSize.x, 0.0));
        float3 e = Fetch(i.uv + float2( invSrcSize.x, 0.0));
        float3 mn = min(col, min(min(n, s), min(w, e)));
        float3 mx = max(col, max(max(n, s), max(w, e)));
        float3 amp = sqrt(saturate(min(mn, 1.0 - mx) / max(mx, 1e-4)));
        float3 wgt = amp * (-1.0 / lerp(8.0, 5.0, sharpness));
        col = (col + (n + s + w + e) * wgt) / (1.0 + 4.0 * wgt);
    }

    if (isLinear < 0.5)
        col = saturate(col);
    return float4(col, 1.0);
}
