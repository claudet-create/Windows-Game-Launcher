// x: the average of what motion couldn't explain. High means the scene changed. y: the average
// speed, in half-size pixels.
Texture2D<float4> field : register(t0);
RWTexture2D<float2> average : register(u0);

cbuffer C : register(b0) {
    int4 unused[2];
    int3 more;
    int focus;  // only the middle was searched well enough to tell
};

groupshared uint total;
groupshared uint speed;
groupshared uint counted;

[numthreads(256, 1, 1)]
void main(uint id : SV_GroupIndex) {
    uint w, h, sum = 0, moved = 0, n = 0;
    field.GetDimensions(w, h);
    if (id == 0) { total = 0; speed = 0; counted = 0; }
    GroupMemoryBarrierWithGroupSync();
    for (uint i = id; i < w * h; i += 256) {
        uint2 p = uint2(i % w, i / w);
        if (focus && any(abs((p + 0.5) / float2(w, h) - 0.5) > 0.28)) continue;
        float4 f = field[p];
        n++;
        sum += uint(f.z * 4096);
        moved += uint(min(length(f.xy), 1000) * 16);
    }
    InterlockedAdd(total, sum);
    InterlockedAdd(speed, moved);
    InterlockedAdd(counted, n);
    GroupMemoryBarrierWithGroupSync();
    if (id == 0) average[uint2(0, 0)] = float2(total / 4096.0, speed / 16.0) / max(counted, 1);
}
