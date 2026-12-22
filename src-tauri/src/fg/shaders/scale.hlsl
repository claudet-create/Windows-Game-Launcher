// Bilinear scale of a source rectangle into the destination rectangle.
Texture2D<float4> src : register(t0);
SamplerState samp : register(s0);
RWTexture2D<unorm float4> dst : register(u0);

cbuffer C : register(b0) {
    int2 dstOff;
    uint2 dstSize;
    float2 uv0;      // top-left of the source rectangle, in UV
    float2 uvScale;  // its size, in UV
    float2 uvMin;    // half a texel inside it, so nothing outside the rectangle bleeds in
    float2 uvMax;
};

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= dstSize.x || id.y >= dstSize.y) return;
    float2 t = (float2(id.xy) + 0.5) / float2(dstSize);
    float2 uv = clamp(uv0 + t * uvScale, uvMin, uvMax);
    dst[int2(id.xy) + dstOff] = float4(src.SampleLevel(samp, uv, 0).rgb, 1);
}
