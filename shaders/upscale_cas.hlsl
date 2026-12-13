// LowSpecForge Spatial Upscaler + Contrast-Adaptive Sharpening (CAS-style HLSL)
// Upscales a low-resolution render target to native display resolution with crisp edges.

cbuffer UpscaleConstants : register(b0)
{
    float2 texelSize;     // 1.0 / internal_width, 1.0 / internal_height
    float sharpness;      // 0.0 (bilinear) .. 1.0 (maximum adaptive sharpen)
    float enableSharpen;  // 1.0 = CAS sharpen on, 0.0 = plain pass-through
};

Texture2D lowResTex : register(t0);
SamplerState linearSampler : register(s0);

struct VSOutput
{
    float4 pos : SV_POSITION;
    float2 uv : TEXCOORD0;
};

VSOutput vs_main(uint vertexId : SV_VertexID)
{
    VSOutput output;
    // Fullscreen triangle without a vertex buffer
    float2 uv = float2((vertexId << 1) & 2, vertexId & 2);
    output.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    output.uv = uv;
    return output;
}

float luma(float3 c)
{
    return dot(c, float3(0.299, 0.587, 0.114));
}

float4 ps_main(VSOutput input) : SV_TARGET
{
    float3 center = lowResTex.Sample(linearSampler, input.uv).rgb;
    if (enableSharpen < 0.5)
    {
        return float4(center, 1.0);
    }

    float3 n = lowResTex.Sample(linearSampler, input.uv + float2(0.0, -texelSize.y)).rgb;
    float3 s = lowResTex.Sample(linearSampler, input.uv + float2(0.0, texelSize.y)).rgb;
    float3 w = lowResTex.Sample(linearSampler, input.uv + float2(-texelSize.x, 0.0)).rgb;
    float3 e = lowResTex.Sample(linearSampler, input.uv + float2(texelSize.x, 0.0)).rgb;

    float minL = min(luma(center), min(min(luma(n), luma(s)), min(luma(w), luma(e))));
    float maxL = max(luma(center), max(max(luma(n), luma(s)), max(luma(w), luma(e))));

    // Adaptive sharpening weight avoids ringing on high-contrast edges
    float contrast = saturate(maxL - minL);
    float weight = -lerp(0.08, 0.22, sharpness) * (1.0 - contrast * 0.5);

    float3 sharpened = (center + (n + s + w + e) * weight) / (1.0 + 4.0 * weight);
    return float4(saturate(sharpened), 1.0);
}
