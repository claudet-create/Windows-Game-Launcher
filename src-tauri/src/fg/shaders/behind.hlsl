// For each block, how what is behind moved. Two frames can't tell whether something that came into
// view belongs to the thing in front or to what is behind. Things come out from behind far more
// often, and behind is what most of the surroundings move like.
Texture2D<float4> forward : register(t0);  // where blocks of a went in b
RWTexture2D<float4> behind : register(u0); // xy: how far it moved, z: 1 if known

static const int SPREAD = 3;
// A block whose best match differs less than this really went there.
static const float SURE = 0.02;

bool went(int2 at, out float2 d) {
    uint w, h;
    forward.GetDimensions(w, h);
    float4 f = forward[clamp(at, 0, int2(w, h) - 1)];
    d = f.xy;
    return f.w == 0 && f.z < SURE;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint w, h;
    forward.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    int2 cell = id.xy;
    float2 around[25];
    int n = 0;
    for (int i = 0; i < 25; i++) {
        float2 d;
        if (went(cell + (int2(i % 5, i / 5) - 2) * SPREAD, d)) around[n++] = d;
    }
    float2 common = 0;
    int most = 0;
    for (int j = 0; j < n; j++) {
        int like = 0;
        for (int k = 0; k < n; k++) like += all(abs(around[j] - around[k]) < 3);
        if (like > most) { most = like; common = around[j]; }
    }
    // The nearest block moving that way knows best how far it went here.
    float2 best = common;
    float least = 1e9;
    for (int m = 0; m < 49; m++) {
        int2 step = int2(m % 7, m / 7) - 3;
        float2 d;
        if (went(cell + step, d) && all(abs(d - common) < 3) && dot(step, step) < least) { least = dot(step, step); best = d; }
    }
    behind[id.xy] = float4(best, most >= 5, 0);
}
