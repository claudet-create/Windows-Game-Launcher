// Draws the picture at one moment between two frames. Each pixel (each 2×2 of them in a 4K picture)
// tries "not moving" and the motion of the four nearest blocks of both frames, and keeps whichever
// makes the frames agree best there.
Texture2D<float4> a : register(t0);
Texture2D<float4> b : register(t1);
Texture2D<float4> forward : register(t2);   // where blocks of a went in b
Texture2D<float4> backward : register(t3);  // where blocks of b were in a
Texture2D<float2> cut : register(t4);
Texture2D<float4> behind : register(t5);   // how what is behind moved, z: known
Texture2D<float2> guard : register(t6);    // y: text, which is never made up
SamplerState samp : register(s0);
RWTexture2D<unorm float4> dst : register(u0);

cbuffer C : register(b0) {
    int2 size;       // of the picture being made (halve, interp) or searched (match)
    int hasParent;   // match: start from the coarser level's result
    int radius;      // match: how far to search
    float3 weights;  // halve: how much each channel counts
    int finest;      // match: finish with quarter-pixel steps
    float moment;    // interp: 0 is the older frame, 1 the newer
    int extra;       // match: search further when things move fast
    int grain;       // interp: how many pixels wide the squares are that share one motion
    float pad;
};

static const float SCENE_CUT = 0.10;
// Out of 15 (5 taps × 3 channels): about 7% off on average. Above it nothing matched here.
static const float NO_MATCH = 1.0;
// Above this, one of the frames may not show what belongs here.
static const float DOUBTFUL = 0.3;
static const float MARGIN = 0.2;
static const float2 TAPS[5] = { float2(0, 0), float2(-2, 0), float2(2, 0), float2(0, -2), float2(0, 2) };

float3 older(float2 p) { return a.SampleLevel(samp, p / size, 0).rgb; }
float3 newer(float2 p) { return b.SampleLevel(samp, p / size, 0).rgb; }

// How far to look back and forward along d, half of the whole move.
static const float BACK = 2 * moment;
static const float ON = 2 * (1 - moment);

float differs(float2 p, float2 d) {
    float sum = 0;
    for (int i = 0; i < 5; i++) sum += dot(abs(older(p + TAPS[i] * grain - BACK * d) - newer(p + TAPS[i] * grain + ON * d)), 1);
    return sum;
}

// How well what frame a (or b) shows at p is found in the other frame by following its own motion.
// Low means it is seen in both, so it can't be what the other frame hides.
float follows(bool inB, float2 p) {
    uint w, h;
    forward.GetDimensions(w, h);
    int2 cell = int2(floor(p / (16 * grain) - 0.5));
    float least = 1e9;
    for (int i = 0; i < 4; i++) {
        int2 at = clamp(cell + int2(i & 1, i >> 1), 0, int2(w, h) - 1);
        float2 whole = 2 * grain * (inB ? backward[at] : forward[at]).xy;
        float sum = 0;
        for (int t = 0; t < 5; t++) sum += dot(abs(inB ? newer(p + TAPS[t] * grain) - older(p + TAPS[t] * grain + whole) : older(p + TAPS[t] * grain) - newer(p + TAPS[t] * grain + whole)), 1);
        least = min(least, sum);
    }
    return least;
}

// What to draw.
static const int BOTH = 0, OLDER = 1, NEWER = 2, NEW_FRAME = 3;

// Something seen in only one of the frames, because the other hides it: which frame has it, and how it
// moved. BOTH if there is no such thing.
int revealed(float2 p, out float2 d) {
    uint w, h;
    behind.GetDimensions(w, h);
    float4 back = behind[min(uint2(p / (16 * grain)), uint2(w, h) - 1)];
    d = back.xy * grain;
    if (back.z == 0) return BOTH;
    // The frame whose picture there is seen moving some other way is the one hiding it.
    float inA = follows(false, p - BACK * d), inB = follows(true, p + ON * d);
    if (min(inA, inB) > DOUBTFUL || abs(inA - inB) < MARGIN) return BOTH;
    return inA > inB ? OLDER : NEWER;
}

int choose(float2 p, out float2 best) {
    uint w, h;
    forward.GetDimensions(w, h);
    int2 cell = int2(floor(p / (16 * grain) - 0.5));  // a block covers 16×16 pixels here, or more
    // On a tie the moving picture wins: something passing over a plain background matches as well
    // as the background itself, and must not vanish.
    best = 0;
    float least = differs(p, best) + 0.01;
    // Neighbouring blocks mostly moved together: each motion is tried once.
    float2 tried[8];
    int tries = 0;
    for (int i = 0; i < 8; i++) {
        int2 at = clamp(cell + int2(i & 1, (i >> 1) & 1), 0, int2(w, h) - 1);
        // Half the way, in full-size pixels: the fields are in half-size ones (or smaller, by grain),
        // so the same number.
        float2 d = (i < 4 ? forward[at].xy : -backward[at].xy) * grain;
        bool again = all(d == 0);
        for (int j = 0; j < tries; j++) again = again || all(abs(d - tried[j]) < 0.2);
        if (again) continue;
        tried[tries++] = d;
        float c = differs(p, d);
        if (c < least) { least = c; best = d; }
    }
    if (least > DOUBTFUL) {
        float2 d;
        int only = revealed(p, d);
        if (only != BOTH) { best = d; return only; }
    }
    // Something appeared or vanished here (a menu, a dark scene cut): show the new frame rather than
    // a see-through mix of both.
    return least > NO_MATCH ? NEW_FRAME : BOTH;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    int2 corner = id.xy * grain;
    if (any(corner >= size)) return;
    bool sceneCut = cut[uint2(0, 0)].x > SCENE_CUT, allText = true;
    int i;
    for (i = 0; i < grain * grain; i++) allText = allText && guard[corner + int2(i % grain, i / grain)].y > 0.5;
    float2 d = 0;
    int from = sceneCut || allText ? NEW_FRAME : choose(corner + 0.5 * grain, d);
    for (i = 0; i < grain * grain; i++) {
        int2 at = corner + int2(i % grain, i / grain);
        float2 p = at + 0.5;
        float3 c;
        if (!sceneCut && guard[at].y > 0.5) c = moment < 0.5 ? a[at].rgb : b[at].rgb;
        else if (from == NEW_FRAME) c = b[at].rgb;
        else if (from == OLDER) c = older(p - BACK * d);
        else if (from == NEWER) c = newer(p + ON * d);
        else c = lerp(older(p - BACK * d), newer(p + ON * d), moment);
        dst[at] = float4(c, 1);
    }
}
