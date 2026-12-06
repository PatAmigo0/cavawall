#version 430 core
// Same unit quad, same one-float-per-bar payload as the linear mode; only the
// mapping from gl_InstanceID to position differs. corner.x picks a side of the
// bar, corner.y its base or its tip
layout(location = 0) in vec2 corner;
// Normalised by the vertex fetch: cava's u16 arrives as 0..1, which is the
// amplitude this stage wants
layout(location = 1) in float height;
// 2pi / bar count. Folded on the CPU so this is one multiply, not a divide
uniform float AngleStep;
// Half a bar's angular width, radians. Gap is already taken out of it
uniform float AngularHalf;
// Where a bar starts and how far a full-volume one reaches, both NDC radii
uniform float InnerRadius;
uniform float RadialSpan;
// 0 at the inner edge, 1 at the rim a full-volume bar reaches. The fragment
// stage indexes the gradient by this instead of gl_FragCoord.y
out float vRadial;
#ifdef GRADIENT_ROW
// As the fragment stage declares it, which linking requires
layout(std430, binding = 0) readonly buffer GradientColors {
    int gradient_colors_size;
    float stop_span;
    int last_pair;
    vec4 gradient_colors[];
};
uniform float InvCount;
// The palette position in stops: 0 at twelve o'clock, the last stop all the
// way round
out float vStop;
#endif
#ifdef REVEAL_PULSE
uniform float RevealMix;
// The image's share, by the bar's height
flat out float vReveal;
#endif
void main() {
    float theta = fma(AngleStep, float(gl_InstanceID), fma(corner.x, 2.0, -1.0) * AngularHalf);
    vRadial = corner.y * height;
    float r = fma(vRadial, RadialSpan, InnerRadius);
    // sin/cos swapped against the usual convention so bar 0 points up: the
    // spectrum then reads clockwise from twelve o'clock
    gl_Position = vec4(r * sin(theta), r * cos(theta), 0.0, 1.0);
#ifdef GRADIENT_ROW
    vStop = (float(gl_InstanceID) + corner.x) * InvCount * stop_span;
#endif
#ifdef REVEAL_PULSE
    vReveal = RevealMix * smoothstep(0.1, 0.8, height);
#endif
}
