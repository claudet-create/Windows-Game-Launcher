// Finds text and menus: sharp things that stay exactly where they are while the picture moves.
Texture2D<float4> a : register(t0);
Texture2D<float4> b : register(t1);
Texture2D<float2> before : register(t2);
Texture2D<float2> cut : register(t3);       // y: how fast the whole picture moves
SamplerState samp : register(s0);
RWTexture2D<unorm float2> guard : register(u0); // x: for how many pairs it stayed (8 is 1), y: take it from a real frame

cbuffer C : register(b0) { int2 size; };

static const float SAME = 0.03;
static const float SHARP = 0.25;
static const float LONG_ENOUGH = 0.49; // 4 pairs
// Slower than this, something crossing a still background matters more than text does.
static const float MOVING = 1.0;

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (any(int2(id.xy) >= size)) return;
    float2 at = float2(id.xy) / size; // the corner between this pixel and the one before it
    static const int2 OFFSETS[4] = { int2(0, 0), int2(2, 0), int2(0, 2), int2(2, 2) };
    float low = 1, high = 0;
    bool near = false;
    for (int i = 0; i < 4; i++) {
        float4 old = a.GatherGreen(samp, at + OFFSETS[i] / float2(size)), now = b.GatherGreen(samp, at + OFFSETS[i] / float2(size));
        float4 stayed = before.GatherRed(samp, at + OFFSETS[i] / float2(size));
        low = min(low, min(min(now.x, now.y), min(now.z, now.w)));
        high = max(high, max(max(now.x, now.y), max(now.z, now.w)));
        near = near || any(stayed > LONG_ENOUGH && abs(old - now) < SAME);
    }
    bool still = high - low > SHARP && all(abs(a[id.xy].rgb - b[id.xy].rgb) < SAME);
    guard[id.xy] = float2(still ? min(before[id.xy].x + 0.125, 1) : 0, near && cut[uint2(0, 0)].y > MOVING);
}
