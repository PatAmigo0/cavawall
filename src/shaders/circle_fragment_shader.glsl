#version 430 core
// This surface's own pixel; the compositor's plugin maps its framebuffer onto it
#ifndef SURFACE_PX
#define SURFACE_PX gl_FragCoord.xy
#endif
// readonly: nothing here writes the palette
layout(std430, binding = 0) readonly buffer GradientColors {
    int gradient_colors_size;
    // count - 1 and count - 2, written by the CPU once per palette
    float stop_span;
    int last_pair;
    vec4 gradient_colors[];
};
// 0 at the inner edge, 1 at the rim. Stop 1 is therefore the centre and the
// last stop the rim, where the linear mode runs bottom to top
in float vRadial;
uniform float InnerAlpha;
uniform float OuterAlpha;
// A matte finish: every bar mixed toward one flat tone, so the gradient stops
// reading as a lit ramp. The tone is the palette's own mean, computed on the
// CPU, so matte = 1 is the palette flattened rather than an arbitrary grey
uniform vec3 MatteColor;
uniform float Matte;
// One multiplier over whatever alpha the stops already carry
uniform float Opacity;
#ifdef REVEAL
// The x-ray image, and the map from this fragment to its texel, composed on
// the CPU from where the surface sits and how the image crops onto the output
uniform sampler2D Reveal;
uniform vec4 RevealMap;
uniform float RevealMix;
#endif
#ifdef GRADIENT_ROW
in float vAlong;
#endif
#ifdef BLOCKS
// Segments a full bar is split into
uniform float Blocks;
#endif
#ifdef REVEAL_PULSE
flat in float vPeak;
#endif
out vec4 fragColor;
void main() {
    float t = clamp(vRadial, 0.0, 1.0);
#ifdef BLOCKS
    // A quarter of every segment is the gap below the next one; held under
    // 1, where fract would wrap the top gap back to drawn
    if (fract(min(t, 0.99999) * Blocks) > 0.75) {
        discard;
    }
#endif
#ifdef GRADIENT_ROW
    float findex = vAlong * stop_span;
#else
    float findex = t * stop_span;
#endif
    // Clamped before the fraction is taken, as in the linear shader. Safe with
    // no lower bound only because gradient_buffer uploads a lone configured
    // stop twice - do not "optimise" that duplication away
    int index = min(int(findex), last_pair);
    vec4 c = mix(gradient_colors[index], gradient_colors[index + 1], findex - float(index));
    // Radial alpha ramp, applied on top of whatever alpha the stop carries
#ifdef RAMP
    c.a *= mix(InnerAlpha, OuterAlpha, t);
#endif
#ifdef REVEAL
#ifdef REVEAL_PULSE
    float reveal = RevealMix * smoothstep(0.1, 0.8, vPeak);
#else
    float reveal = RevealMix;
#endif
    c.rgb = mix(c.rgb, texture(Reveal, fma(SURFACE_PX, RevealMap.xy, RevealMap.zw)).rgb, reveal);
#endif
#ifdef MATTE
    c.rgb = mix(c.rgb, MatteColor, Matte);
#endif
#ifdef OPACITY
    c.a *= Opacity;
#endif
    fragColor = c;
}
