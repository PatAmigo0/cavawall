// What cavawall sends this plugin, on one sequenced-packet connection per
// monitor. A setup message carries two memfds, sealed against shrinking, and
// an eventfd: the scene, which the plugin unmaps once its GL objects hold it,
// and the heights, which cavawall writes each frame and this only reads. A
// connection from another process replaces every one the last process had
#pragma once
#include <cstdint>

namespace cava {
    constexpr uint32_t VERSION = 7;

    // Offsets are bytes from the start of the scene's memfd, but for the
    // heights, which count from the start of theirs
    struct SBlob {
        uint32_t offset;
        uint32_t length;
    };

    enum eUniform : uint32_t {
        U_FLOAT = 1, // count floats
        U_VEC2,
        U_VEC3,
        U_VEC4,
        U_INT, // count ints
        U_UINT,
    };

    struct SUniform {
        SBlob    name;
        eUniform type;
        uint32_t count;
        SBlob    values;
    };

    struct SBuffer {
        uint32_t binding; // shader storage binding point
        SBlob    data;
    };

    enum eTexture : uint32_t {
        T_R16UI = 1,
        T_RGBA8,
        T_R8UI, // the occluder mask of up to eight occluders
    };

    struct STexture {
        uint32_t unit;
        eTexture format;
        uint32_t width, height;
        SBlob    data;
    };

    // Where each frame's heights land: a ring of `slots`, each `bars` u16,
    // and the sequence number of the newest, written last. Each slot's damage
    // sits from `damage` on: a u32 count, a u32 of padding and `rects` boxes of
    // x, y, w, h in the region's pixels from its top left; DAMAGE_ALL is all of it
    struct SHeights {
        uint32_t offset;
        uint32_t slots;
        uint32_t bars;
        uint32_t sequence; // offset of a u64 the newest slot's number sits in
        uint32_t damage;
        uint32_t rects;
    };
    constexpr uint32_t DAMAGE_ALL = 0xffffffff;

    struct SSetup {
        uint32_t version;
        // The monitor to draw on, and where on it in logical pixels from its
        // top left; drawn at the monitor's own resolution
        SBlob    monitor;
        int32_t  x, y, w, h;
        uint32_t pixelW, pixelH; // the region in the pixels the shaders count in
        SBlob    vertex, fragment; // GLSL ES 3.20 sources
        SHeights heights;
        uint32_t uniforms, buffers, textures; // counts
        uint32_t uniformsAt, buffersAt, texturesAt; // offsets of the arrays
    };

    // Messages, by their first byte
    constexpr uint8_t MSG_SETUP = 'S'; // then an SSetup, with [scene, heights, eventfd] attached
    constexpr uint8_t MSG_HIDE  = 'H'; // stop drawing until the next frame
    // The other way, plugin to cavawall: why it turns a setup down, as text,
    // just before it closes. Hyprland's log is off by default
    constexpr uint8_t MSG_REFUSED = 'R';
    // Whether the monitor shows anything, one byte, 1 or 0: after each setup
    // and on every change, so capture can wait while it is off
    constexpr uint8_t MSG_MONITOR = 'M';
}
