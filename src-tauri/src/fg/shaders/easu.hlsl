// FSR 1 EASU: upscales a source rectangle into the destination rectangle.
// gpu.rs puts ffx_a.h in place of FFX_A and ffx_fsr1.h in place of FFX_FSR1.
#define A_GPU 1
#define A_HLSL 1
#define FSR_EASU_F 1
//@FFX_A

Texture2D<float4> src : register(t0);
SamplerState samp : register(s0);
RWTexture2D<unorm float4> dst : register(u0);

cbuffer C : register(b0) {
    uint4 con0;
    uint4 con1;
    uint4 con2;
    uint4 con3;
    int2 dstOff;
    uint2 outSize;
    float2 pMin;  // gather positions are kept here, so the 2×2 taps never leave the source
    float2 pMax;  // rectangle (no title bar bleeding into the picture's edge)
};

AF4 FsrEasuRF(AF2 p) { return src.GatherRed(samp, clamp(p, pMin, pMax)); }
AF4 FsrEasuGF(AF2 p) { return src.GatherGreen(samp, clamp(p, pMin, pMax)); }
AF4 FsrEasuBF(AF2 p) { return src.GatherBlue(samp, clamp(p, pMin, pMax)); }

//@FFX_FSR1

void Easu(AU2 p) {
    if (any(p >= outSize)) return;
    AF3 c;
    FsrEasuF(c, p, con0, con1, con2, con3);
    dst[ASU2(p) + dstOff] = AF4(c, 1);
}

// 64 threads cover a 16×16 tile, as in AMD's sample.
[numthreads(64, 1, 1)]
void main(uint3 lid : SV_GroupThreadID, uint3 gid : SV_GroupID) {
    AU2 p = ARmp8x8(lid.x) + AU2(gid.x << 4u, gid.y << 4u);
    Easu(p);
    p.x += 8u;
    Easu(p);
    p.y += 8u;
    Easu(p);
    p.x -= 8u;
    Easu(p);
}
