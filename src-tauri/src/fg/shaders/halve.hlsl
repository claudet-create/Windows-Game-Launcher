// Halves a picture to one brightness channel.
Texture2D<float4> src : register(t0);
RWTexture2D<float> dst : register(u0);

cbuffer C : register(b0) {
    int2 size;       // of the picture being made (halve, interp) or searched (match)
    int hasParent;   // match: start from the coarser level's result
    int radius;      // match: how far to search
    float3 weights;  // halve: how much each channel counts
    int finest;      // match: finish with quarter-pixel steps
    float moment;    // interp: 0 is the older frame, 1 the newer
    float3 pad;
};

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    int2 p = id.xy;
    if (any(p >= size)) return;
    uint w, h;
    src.GetDimensions(w, h);
    int2 last = int2(w, h) - 1;
    float3 sum = 0;
    for (int i = 0; i < 4; i++) sum += src[min(p * 2 + int2(i & 1, i >> 1), last)].rgb;
    dst[p] = dot(sum, weights) / 4;
}
