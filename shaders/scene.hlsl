// LowSpecForge 3D Scene Shader (DX11 Vertex & Pixel Shader)
// Supports High-Spec heavy shading vs Low-Spec compressed shading.

cbuffer SceneConstants : register(b0)
{
    row_major float4x4 mvp;
    row_major float4x4 model;
    float4 lightDir;
    float time;
    float qualityMode; // 0.0 = High-Spec (heavy multi-tap), 1.0 = Low-Spec (compressed fast path)
    float resolutionScale;
    float pad;
};

Texture2D albedoTex : register(t0);
SamplerState mainSampler : register(s0);

struct VSInput
{
    float3 pos : POSITION;
    float3 normal : NORMAL;
    float2 uv : TEXCOORD0;
};

struct PSInput
{
    float4 pos : SV_POSITION;
    float3 worldNormal : TEXCOORD0;
    float2 uv : TEXCOORD1;
    float3 worldPos : TEXCOORD2;
};

PSInput vs_main(VSInput input)
{
    PSInput output;
    output.pos = mul(float4(input.pos, 1.0), mvp);
    output.worldNormal = normalize(mul(float4(input.normal, 0.0), model).xyz);
    output.uv = input.uv;
    output.worldPos = mul(float4(input.pos, 1.0), model).xyz;
    return output;
}

float4 ps_main(PSInput input) : SV_TARGET
{
    float3 N = normalize(input.worldNormal);
    float3 L = normalize(-lightDir.xyz);
    float3 V = normalize(float3(0.0, 2.5, -5.0) - input.worldPos);

    float3 baseColor = albedoTex.Sample(mainSampler, input.uv).rgb;
    float ndotl = max(dot(N, L), 0.0);

    if (qualityMode > 0.5)
    {
        // Compressed Low-Spec Fast Path: skips multi-tap shadow/AO & heavy specular loops
        float3 ambient = baseColor * 0.28;
        float3 diffuse = baseColor * ndotl * 0.85;
        return float4(ambient + diffuse, 1.0);
    }

    // High-Spec Heavy Path: simulates multi-sample PCF shadow/AO + Blinn-Phong + rim/bloom pass
    float3 H = normalize(L + V);
    float spec = pow(max(dot(N, H), 0.0), 48.0) * 0.65;

    float ao = 0.0;
    [unroll]
    for (int y = -2; y <= 2; y++)
    {
        [unroll]
        for (int x = -2; x <= 2; x++)
        {
            float2 offset = float2((float)x, (float)y) * 0.004;
            float3 sampleCol = albedoTex.Sample(mainSampler, input.uv + offset).rgb;
            ao += dot(sampleCol, float3(0.299, 0.587, 0.114));
        }
    }
    ao = lerp(0.7, 1.15, ao / 25.0);

    float rim = pow(1.0 - max(dot(N, V), 0.0), 3.0) * 0.25;
    float3 color = baseColor * (0.22 + ndotl * 0.88) * ao + float3(spec, spec, spec) + float3(0.15, 0.45, 0.95) * rim;
    return float4(saturate(color), 1.0);
}
