// Finds where each 8×8 block of picture a is in picture b.
Texture2D<float> a : register(t0);
Texture2D<float> b : register(t1);
Texture2D<float4> parent : register(t2);  // the same at half this size
Texture2D<float2> before : register(t3);  // the last pair: what motion couldn't explain, and the speed
SamplerState samp : register(s0);
RWTexture2D<float4> field : register(u0);  // xy: how far it moved, z: what still differs, w: too plain to tell

cbuffer C : register(b0) {
    int2 size;       // of the picture being made (halve, interp) or searched (match)
    int hasParent;   // match: start from the coarser level's result
    int radius;      // match: how far to search
    float3 weights;  // halve: how much each channel counts
    int finest;      // match: finish with quarter-pixel steps
    float moment;    // interp: 0 is the older frame, 1 the newer
    int extra;       // match: search further when things move fast
    int grain;       // interp: how many pixels wide the squares are that share one motion
    int focus;       // match: only search the middle, the rest keeps the coarser level's result
};

float differs(int2 origin, int2 d) {
    float sum = 0;
    for (int y = 0; y < 8; y++)
        for (int x = 0; x < 8; x++) {
            int2 p = origin + int2(x, y);
            sum += abs(a[min(p, size - 1)] - b[clamp(p + d, 0, size - 1)]);
        }
    return sum / 64;
}

// A plain block matches plain areas anywhere, so it can't tell where it went.
bool plain(int2 origin) {
    float low = 1, high = 0;
    for (int y = 0; y < 8; y++)
        for (int x = 0; x < 8; x++) {
            float v = a[min(origin + int2(x, y), size - 1)];
            low = min(low, v);
            high = max(high, v);
        }
    return high - low < 0.02;
}

float differsBetweenPixels(int2 origin, float2 d) {
    float sum = 0;
    for (int y = 0; y < 8; y++)
        for (int x = 0; x < 8; x++) {
            float2 p = origin + int2(x, y) + 0.5;
            sum += abs(a.SampleLevel(samp, p / size, 0) - b.SampleLevel(samp, (p + d) / size, 0));
        }
    return sum / 64;
}

static const float FAST = 8.0;  // half-size pixels, like the speed
static const float LOST = 0.04;
static const float SLOW = 1.0;
static const int2 AROUND[5] = { int2(0, 0), int2(-1, 0), int2(1, 0), int2(0, -1), int2(0, 1) };

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (any(int2(id.xy) >= (size + 7) / 8)) return;
    int2 origin = id.xy * 8;
    // Not moving wins ties, so flat areas and still pictures stay still.
    int2 best = 0;
    float least = differs(origin, best);
    if (hasParent) {
        uint w, h;
        parent.GetDimensions(w, h);
        for (int i = 0; i < 5; i++) {
            int2 d = int2(round(parent[clamp(int2(id.xy / 2) + AROUND[i], 0, int2(w, h) - 1)].xy * 2));
            float c = differs(origin, d) + 0.0005;
            if (c < least) { least = c; best = d; }
        }
    }
    // The start decides how far a move can be found, and is cheap; the rest only corrects it.
    int reach = radius;
    if (extra) {
        float2 last = before[uint2(0, 0)];
        bool fast = last.y > FAST || last.x > LOST;
        if (fast) reach = hasParent ? 3 : 10;
        else if (hasParent && last.y < SLOW) reach = 1;
    }
    bool edge = focus && any(abs((origin + 4.0) / size - 0.5) > 0.3);
    if (edge) reach = 0;
    int2 centre = best;
    for (int y = -reach; y <= reach; y++)
        for (int x = -reach; x <= reach; x++) {
            float c = differs(origin, centre + int2(x, y)) + 0.0005 * length(float2(x, y));
            if (c < least) { least = c; best = centre + int2(x, y); }
        }
    float2 fine = best;
    if (finest && !edge) {
        for (float s = 0.5; s >= 0.25; s /= 2) {
            float2 from = fine;
            for (int i = 0; i < 9; i++) {
                float2 d = from + s * float2(i % 3 - 1, i / 3 - 1);
                float c = differsBetweenPixels(origin, d) + 0.0005;
                if (c < least) { least = c; fine = d; }
            }
        }
    }
    bool blank = plain(origin);
    field[id.xy] = float4(blank ? 0 : fine, least, blank);
}
