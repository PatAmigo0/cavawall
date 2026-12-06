#version 430 core
// Same unit quad and same one-float-per-bar payload as the other two modes.
// The path is a static buffer rebuilt on configure, so a curve costs two
// lookups per vertex and nothing per frame
layout(location = 0) in vec2 corner;
// Normalised by the vertex fetch: cava's u16 arrives as 0..1, which is the
// amplitude this stage wants
layout(location = 1) in float height;
// One vec4 per bar: xy = base in the OUTPUT's NDC, zw = the unit normal the
// bar grows along. The vector itself, so no vertex turns an angle back into one
layout(std430, binding = 1) readonly buffer PathSamples {
    vec4 path[];
};
// Per bar, because paths differ and the shader has no idea paths exist:
// x = width, y = reach, z = the occluder mask, exact in a float up to 2^24
layout(std430, binding = 3) readonly buffer BarGeometry {
    vec4 geom[];
};
// The surface is the path's bounding box, not the output, so everything here
// is computed in the OUTPUT's NDC and mapped in at the end. One affine map
// covers positions, reach and width alike; identity when the surface is the
// whole output
uniform vec2 PathScale;
uniform vec2 PathOffset;
// Output width over height. The normal is unit length in PIXELS, which NDC
// stretches by this in x, so both vectors are mapped back before scaling:
// otherwise a leaning bar tilts further than its normal and shears
uniform vec2 Aspect;
// 0 at the base, 1 at the tip; the gradient and the alpha ramp run along it
out float vRadial;
flat out uint vMask;
#ifdef GRADIENT_ROW
uniform float InvCount;
// The palette position in stops: 0 at the first bar, the last stop at the last
out float vStop;
#endif
#ifdef PATH_PALETTES
// Paths with palettes of their own. Per bar: x = its palette's first stop,
// y = that palette's stop count less one, z = where the bar starts along the
// bars sharing the palette and w = how far it runs, both 0..1
layout(std430, binding = 4) readonly buffer BarPalettes {
    vec4 bar_palette[];
};
flat out int vFirst;
flat out float vSpan;
flat out int vLast;
#ifdef MATTE
// Every palette's mean follows its last stop
flat out vec3 vMatte;
#endif
#endif
#if defined(GRADIENT_ROW) || (defined(PATH_PALETTES) && defined(MATTE))
layout(std430, binding = 0) readonly buffer GradientColors {
    int gradient_colors_size;
    float stop_span;
    int last_pair;
    vec4 gradient_colors[];
};
#endif
#ifdef REVEAL_PULSE
uniform float RevealMix;
// The image's share, by the bar's height
flat out float vReveal;
#endif
#ifdef ROUND
// The output in pixels, which width and reach are fractions of
uniform vec2 OutputPx;
out vec2 vLocal;
flat out vec2 vSize;
#endif
void main() {
    vec4 s = path[gl_InstanceID];
    vec2 n = s.zw;
    // Tangent is the normal turned a quarter turn; no second lookup needed
    vec2 t = vec2(-n.y, n.x);
    // Width is a fraction of output width and reach of output height, both
    // carrying the point's scale already
    vec4 g = geom[gl_InstanceID];
    vMask = uint(g.z);
#ifdef MIRROR
    // Both ways from the path. Signed, so it interpolates across the path;
    // the fragment stage takes abs
    float side = fma(corner.y, 2.0, -1.0);
#else
    float side = corner.y;
#endif
    vRadial = side * height;
    vec2 across = vec2(t.x, t.y * Aspect.x) * g.x;
    vec2 along = vec2(n.x * Aspect.y, n.y) * g.y;
    vec2 p = fma(along, vec2(vRadial), fma(across, vec2(corner.x - 0.5), s.xy));
    gl_Position = vec4(fma(p, PathScale, PathOffset), 0.0, 1.0);
#ifdef ROUND
    vSize = vec2(g.x * 0.5 * OutputPx.x, height * g.y * 0.5 * OutputPx.y);
    vLocal = vec2((corner.x - 0.5) * vSize.x, side * vSize.y);
#endif
#ifdef PATH_PALETTES
    vec4 pal = bar_palette[gl_InstanceID];
    vFirst = int(pal.x);
    vSpan = pal.y;
    vLast = int(pal.y) - 1;
#ifdef MATTE
    vMatte = gradient_colors[vFirst + vLast + 2].rgb;
#endif
#endif
#ifdef GRADIENT_ROW
#ifdef PATH_PALETTES
    vStop = fma(corner.x, pal.w, pal.z) * pal.y;
#else
    vStop = (float(gl_InstanceID) + corner.x) * InvCount * stop_span;
#endif
#endif
#ifdef REVEAL_PULSE
    vReveal = RevealMix * smoothstep(0.1, 0.8, height);
#endif
}
