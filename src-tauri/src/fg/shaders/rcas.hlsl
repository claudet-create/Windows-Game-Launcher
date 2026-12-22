// FSR 1 RCAS: sharpens a same-size rectangle into the destination rectangle.
// gpu.rs puts ffx_a.h in place of FFX_A and ffx_fsr1.h in place of FFX_FSR1.
#define A_GPU 1
#define A_HLSL 1
#define FSR_RCAS_F 1
//@FFX_A

Texture2D<float4> src : register(t0);
RWTexture2D<unorm float4> dst : register(u0);

cbuffer C : register(b0) {
    uint4 con;
    int2 srcOff;  // where the rectangle starts in src
    int2 dstOff;
    uint2 size;
    uint2 pad;
};

// Clamped to the rectangle, so its edges don't sharpen against what lies outside it.
AF4 FsrRcasLoadF(ASU2 p) { return src.Load(int3(clamp(p, int2(0, 0), int2(size) - 1) + srcOff, 0)); }
void FsrRcasInputF(inout AF1 r, inout AF1 g, inout AF1 b) {}

//@FFX_FSR1

void Rcas(AU2 p) {
    if (any(p >= size)) return;
    AF3 c;
    FsrRcasF(c.r, c.g, c.b, p, con);
    dst[ASU2(p) + dstOff] = AF4(c, 1);
}

[numthreads(64, 1, 1)]
void main(uint3 lid : SV_GroupThreadID, uint3 gid : SV_GroupID) {
    AU2 p = ARmp8x8(lid.x) + AU2(gid.x << 4u, gid.y << 4u);
    Rcas(p);
    p.x += 8u;
    Rcas(p);
    p.y += 8u;
    Rcas(p);
    p.x -= 8u;
    Rcas(p);
}
