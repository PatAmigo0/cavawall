// cavawall's bars drawn inside Hyprland's own frame. cavawall keeps the audio,
// the analysis and the placement; this runs the program it sends over the
// wallpaper, so a frame costs cavawall no surface, no swap and no GPU
// submission of its own

#include <hyprland/src/plugins/PluginAPI.hpp>
#include <hyprland/src/Compositor.hpp>
#include <hyprland/src/render/Renderer.hpp>
#include <hyprland/src/render/Context.hpp>
#include <hyprland/src/render/OpenGL.hpp>
#include <hyprland/src/render/pass/PassElement.hpp>
#include <hyprland/src/event/EventBus.hpp>
#include <hyprland/src/output/Monitor.hpp>
#include <hyprland/src/state/MonitorState.hpp>

#include <GLES3/gl32.h>
#include <algorithm>
#include <array>
#include <cerrno>
#include <cmath>
#include <cstring>
#include <format>
#include <fcntl.h>
#include <memory>
#include <string>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>
#include <vector>

#include "protocol.hpp"

namespace {
    HANDLE PHANDLE = nullptr;

    // What a setup may ask for: far past what cavawall sends, and small enough
    // that no size worked out from them can overflow
    constexpr uint32_t MAX_SLOTS = 16, MAX_BARS = 1 << 14, MAX_SIDE = 1 << 14, MAX_VALUES = 1024, MAX_RECTS = 64;
    constexpr uint32_t MAX_UNIFORMS = 256, MAX_BUFFERS = 16, MAX_TEXTURES = 16;
    // Programs kept from clients that left or set up again, for the next with
    // the same sources: a theme change compiles nothing
    constexpr size_t KEPT = 4;

    // One connection: one monitor's scene
    struct SClient {
        uint64_t                    id = 0;
        pid_t                       pid = 0;
        int                         socket = -1, frames = -1;
        wl_event_source*            socketSource = nullptr;
        wl_event_source*            framesSource = nullptr;
        // A refusal queued for after the frame; an unload must cancel it, or
        // the loop would call into the unmapped plugin
        wl_event_source*            idleSource = nullptr;
        std::string                 refusing;
        // The scene, mapped until its GL objects are built, and the heights,
        // mapped for as long as the setup lasts
        const uint8_t*              shm      = nullptr;
        size_t                      shmSize  = 0;
        const uint8_t*              ring     = nullptr;
        size_t                      ringSize = 0;
        cava::SSetup                setup   = {};
        // The setup's lists, copied out once checked: cavawall can still write
        // the memory they came from
        std::vector<cava::SUniform> uniformDescs;
        std::vector<cava::SBuffer>  bufferDescs;
        std::vector<cava::STexture> textureDescs;
        std::string                 monitor;
        bool                        hidden = false;
        // GL objects, made on the first draw after a setup, when the context is current
        bool                        built   = false;
        GLuint                      program = 0, vao = 0, heights = 0, quad = 0;
        std::vector<GLuint>         buffers, textures;
        // The shader's `FragMap`, the framebuffer's pixel back to the surface's,
        // and what it was last set to
        GLint                       fragMap = -1;
        std::array<float, 4>        fragMapSet = {};
        // The heights slot last sent to GL, so a frame of other damage sends none
        uint64_t                    uploaded = UINT64_MAX;
        // The newest frame Hyprland has been told the damage of, which the draw shows
        uint64_t                    damaged = 0;
        // This frame's damage inside the bars' box: x, y, w, h
        std::vector<std::array<GLint, 4>> clips;
        // The monitor going dark or lighting up, told to cavawall
        CHyprSignalListener               power;
        // The sources the program was built from, to keep it by
        std::string                       vertexSrc, fragmentSrc;
    };

    int                                  g_listen       = -1;
    wl_event_source*                     g_listenSource = nullptr;
    std::string                          g_path;
    std::vector<std::unique_ptr<SClient>> g_clients;
    uint64_t                             g_nextId = 1;
    // GL objects of clients that left, deleted on the next draw
    std::vector<GLuint>                  g_deadPrograms, g_deadBuffers, g_deadTextures, g_deadVaos;
    CHyprSignalListener                  g_render;
    struct SKept {
        std::string vertex, fragment;
        GLuint      program = 0;
    };
    std::vector<SKept> g_kept;

    SClient* byId(uint64_t id) {
        for (const auto& c : g_clients)
            if (c->id == id)
                return c.get();
        return nullptr;
    }

    // `count` Ts at `offset` in `size` bytes from `base`, or null where they
    // would not fit or would sit misaligned
    template <typename T>
    const T* inside(const uint8_t* base, size_t size, size_t offset, size_t count) {
        if (!base || offset % alignof(T) != 0 || offset > size || count > (size - offset) / sizeof(T))
            return nullptr;
        return reinterpret_cast<const T*>(base + offset);
    }

    // In the scene's memory
    template <typename T>
    const T* at(const SClient& c, size_t offset, size_t count = 1) {
        return inside<T>(c.shm, c.shmSize, offset, count);
    }

    // In the heights' memory
    template <typename T>
    const T* ringAt(const SClient& c, size_t offset, size_t count = 1) {
        return inside<T>(c.ring, c.ringSize, offset, count);
    }

    std::string text(const SClient& c, const cava::SBlob& b) {
        const char* p = at<char>(c, b.offset, b.length);
        return p ? std::string(p, b.length) : std::string();
    }

    bool fits(const SClient& c, const cava::SBlob& b) {
        return at<uint8_t>(c, b.offset, b.length) != nullptr;
    }

    size_t texelBytes(cava::eTexture format) {
        switch (format) {
            case cava::T_R8UI: return 1;
            case cava::T_R16UI: return 2;
            case cava::T_RGBA8: return 4;
        }
        return 0;
    }

    // Everything the setup points at lies inside the memory, within bounds and
    // as large as GL will read, so a bad setup is refused before a draw reads past it
    bool sane(const SClient& c, const cava::SSetup& s) {
        const auto& h = s.heights;
        if (h.slots == 0 || h.slots > MAX_SLOTS || h.bars == 0 || h.bars > MAX_BARS || !ringAt<uint64_t>(c, h.sequence) ||
            !ringAt<uint16_t>(c, h.offset, size_t(h.slots) * h.bars))
            return false;
        if (h.slots < 2 || h.rects > MAX_RECTS || !ringAt<uint32_t>(c, h.damage, size_t(h.slots) * (2 + 4 * size_t(h.rects))))
            return false;
        if (s.w <= 0 || s.h <= 0 || s.pixelW == 0 || s.pixelW > MAX_SIDE || s.pixelH == 0 || s.pixelH > MAX_SIDE || !fits(c, s.monitor) ||
            !fits(c, s.vertex) || !fits(c, s.fragment))
            return false;
        if (s.uniforms > MAX_UNIFORMS || s.buffers > MAX_BUFFERS || s.textures > MAX_TEXTURES)
            return false;
        const auto* uniforms = at<cava::SUniform>(c, s.uniformsAt, s.uniforms);
        const auto* buffers  = at<cava::SBuffer>(c, s.buffersAt, s.buffers);
        const auto* textures = at<cava::STexture>(c, s.texturesAt, s.textures);
        if ((s.uniforms && !uniforms) || (s.buffers && !buffers) || (s.textures && !textures))
            return false;
        for (uint32_t i = 0; i < s.uniforms; i++)
            if (!fits(c, uniforms[i].name) || uniforms[i].count > MAX_VALUES || !at<uint32_t>(c, uniforms[i].values.offset, uniforms[i].count))
                return false;
        for (uint32_t i = 0; i < s.buffers; i++)
            if (buffers[i].binding >= MAX_BUFFERS || !fits(c, buffers[i].data))
                return false;
        for (uint32_t i = 0; i < s.textures; i++) {
            const auto&  t     = textures[i];
            const size_t texel = texelBytes(t.format);
            if (texel == 0 || t.unit >= MAX_TEXTURES || t.width == 0 || t.width > MAX_SIDE || t.height == 0 || t.height > MAX_SIDE || !fits(c, t.data) ||
                t.data.length < size_t(t.width) * t.height * texel)
                return false;
        }
        return true;
    }

    PHLMONITOR target(const SClient& c) {
        for (const auto& m : State::monitorState()->monitors())
            if (m && m->m_name == c.monitor)
                return m;
        return nullptr;
    }

    // The region in global logical coordinates, which damage takes
    CBox globalBox(const SClient& c, const PHLMONITOR& m) {
        const auto& s = c.setup;
        return CBox{m->m_position.x + s.x, m->m_position.y + s.y, double(s.w), double(s.h)};
    }

    void damage(const SClient& c) {
        if (const auto m = target(c))
            g_pHyprRenderer->damageBox(globalBox(c, m));
    }

    // One box of a frame's damage, from the region's pixels to global logical
    // coordinates, rounded outward
    CBox pixelBox(const SClient& c, const PHLMONITOR& m, const int32_t* r) {
        const auto&  s  = c.setup;
        const double sx = double(s.w) / s.pixelW, sy = double(s.h) / s.pixelH;
        const double x0 = std::floor(r[0] * sx), y0 = std::floor(r[1] * sy);
        const double x1 = std::ceil((r[0] + r[2]) * sx), y1 = std::ceil((r[1] + r[3]) * sy);
        return CBox{m->m_position.x + s.x + x0, m->m_position.y + s.y + y0, x1 - x0, y1 - y0};
    }

    // Tell Hyprland what every frame since the last changed: each slot's own
    // boxes, or the whole region when a slot says so, the client was hidden,
    // or more frames came than the ring still holds
    void absorb(SClient& c, bool wasHidden) {
        const auto  m   = target(c);
        const auto& h   = c.setup.heights;
        const auto* seq = ringAt<uint64_t>(c, h.sequence);
        if (!m || !seq)
            return;
        const uint64_t newest = __atomic_load_n(seq, __ATOMIC_ACQUIRE);
        const size_t   record = 2 + 4 * size_t(h.rects);
        bool           whole  = wasHidden || c.damaged == 0 || newest - c.damaged >= h.slots;
        for (uint64_t f = c.damaged + 1; !whole && f <= newest; ++f) {
            const auto* r = ringAt<uint32_t>(c, size_t(h.damage) + size_t(f % h.slots) * record * sizeof(uint32_t), record);
            whole         = !r || r[0] > h.rects;
            for (uint32_t i = 0; !whole && i < r[0]; ++i)
                g_pHyprRenderer->damageBox(pixelBox(c, m, reinterpret_cast<const int32_t*>(r + 2 + 4 * size_t(i))));
        }
        if (whole)
            g_pHyprRenderer->damageBox(globalBox(c, m));
        c.damaged = newest;
    }

    void retire(SClient& c) {
        if (c.program && !c.vertexSrc.empty()) {
            g_kept.push_back({.vertex = std::move(c.vertexSrc), .fragment = std::move(c.fragmentSrc), .program = c.program});
            if (g_kept.size() > KEPT) {
                g_deadPrograms.push_back(g_kept.front().program);
                g_kept.erase(g_kept.begin());
            }
        } else if (c.program) {
            g_deadPrograms.push_back(c.program);
        }
        c.vertexSrc.clear();
        c.fragmentSrc.clear();
        if (c.vao)
            g_deadVaos.push_back(c.vao);
        if (c.heights)
            g_deadBuffers.push_back(c.heights);
        if (c.quad)
            g_deadBuffers.push_back(c.quad);
        g_deadBuffers.insert(g_deadBuffers.end(), c.buffers.begin(), c.buffers.end());
        g_deadTextures.insert(g_deadTextures.end(), c.textures.begin(), c.textures.end());
        c.program = c.vao = c.heights = c.quad = 0;
        c.buffers.clear();
        c.textures.clear();
        c.built = false;
    }

    bool leftovers() {
        return !g_deadPrograms.empty() || !g_deadBuffers.empty() || !g_deadTextures.empty() || !g_deadVaos.empty();
    }

    // Whether the monitor shows anything, to cavawall: capture waits while
    // none of its monitors does. One not found counts as showing
    void tellPower(const SClient& c) {
        const auto m       = target(c);
        const char msg[2] = {char(cava::MSG_MONITOR), char(!m || m->m_dpmsStatus ? 1 : 0)};
        if (c.socket >= 0)
            send(c.socket, msg, sizeof msg, MSG_DONTWAIT | MSG_NOSIGNAL);
    }

    // Close the connection and forget the client: `c` is gone after this
    void disconnect(SClient& c) {
        damage(c);
        retire(c);
        if (c.framesSource)
            wl_event_source_remove(c.framesSource);
        if (c.socketSource)
            wl_event_source_remove(c.socketSource);
        if (c.idleSource)
            wl_event_source_remove(c.idleSource);
        if (c.frames >= 0)
            close(c.frames);
        if (c.socket >= 0)
            close(c.socket);
        if (c.shm)
            munmap(const_cast<uint8_t*>(c.shm), c.shmSize);
        if (c.ring)
            munmap(const_cast<uint8_t*>(c.ring), c.ringSize);
        std::erase_if(g_clients, [&](const auto& p) { return p.get() == &c; });
    }

    // Turn the client down: it hears why, then the close sends it back to its surface
    void refuse(SClient& c, const std::string& why) {
        Log::logger->log(Log::ERR, std::format("[cavawall] setup refused: {}; cavawall draws on its own surface", why));
        const std::string msg = char(cava::MSG_REFUSED) + why;
        if (c.socket >= 0)
            send(c.socket, msg.data(), msg.size(), MSG_DONTWAIT | MSG_NOSIGNAL);
        disconnect(c);
    }

    // Turn the client down after this frame: a close mid-frame would damage
    // and remove event sources inside Hyprland's render
    void refuseSoon(SClient& c, std::string why) {
        if (c.idleSource || c.socket < 0)
            return;
        c.refusing   = std::move(why);
        c.idleSource = wl_event_loop_add_idle(
            g_pCompositor->m_wlEventLoop,
            [](void* data) {
                auto* c = static_cast<SClient*>(data);
                // libwayland removes this source once the call returns, so
                // the disconnect in refuse must not remove it again
                c->idleSource = nullptr;
                refuse(*c, c->refusing);
            },
            &c);
    }

    int onFrame(int fd, uint32_t mask, void* data) {
        auto* c = static_cast<SClient*>(data);
        if (mask & (WL_EVENT_HANGUP | WL_EVENT_ERROR)) {
            disconnect(*c);
            return 0;
        }
        // Non-blocking since the setup, so this drains and stops
        uint64_t n = 0;
        while (read(fd, &n, sizeof n) == sizeof n) {}
        const bool wasHidden = c->hidden;
        c->hidden            = false;
        absorb(*c, wasHidden);
        return 0;
    }

    // Why the last build failed, for the client to hear
    std::string g_buildError;

    GLuint compile(GLenum kind, const std::string& src) {
        const GLuint s   = glCreateShader(kind);
        const char*  ptr = src.c_str();
        glShaderSource(s, 1, &ptr, nullptr);
        glCompileShader(s);
        GLint ok = 0;
        glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
        if (!ok) {
            char log[2048] = {};
            glGetShaderInfoLog(s, sizeof log, nullptr, log);
            g_buildError = std::format("{} shader: {}", kind == GL_VERTEX_SHADER ? "vertex" : "fragment", log);
            glDeleteShader(s);
            return 0;
        }
        return s;
    }

    // The setup's program: a kept one when the sources match, else compiled
    // and linked. False when it does not build
    bool program(SClient& c) {
        const std::string vsrc = text(c, c.setup.vertex), fsrc = text(c, c.setup.fragment);
        if (const auto kept = std::ranges::find_if(g_kept, [&](const SKept& k) { return k.vertex == vsrc && k.fragment == fsrc; }); kept != g_kept.end()) {
            c.program = kept->program;
            g_kept.erase(kept);
            c.vertexSrc   = vsrc;
            c.fragmentSrc = fsrc;
            return true;
        }
        const GLuint vs = compile(GL_VERTEX_SHADER, vsrc);
        const GLuint fs = compile(GL_FRAGMENT_SHADER, fsrc);
        if (!vs || !fs) {
            // Either may have compiled; deleting 0 does nothing
            glDeleteShader(vs);
            glDeleteShader(fs);
            return false;
        }
        c.program = glCreateProgram();
        glAttachShader(c.program, vs);
        glAttachShader(c.program, fs);
        glLinkProgram(c.program);
        glDeleteShader(vs);
        glDeleteShader(fs);
        GLint linked = 0;
        glGetProgramiv(c.program, GL_LINK_STATUS, &linked);
        if (!linked) {
            char log[2048] = {};
            glGetProgramInfoLog(c.program, sizeof log, nullptr, log);
            g_buildError = std::format("link: {}", log);
            return false;
        }
        c.vertexSrc   = vsrc;
        c.fragmentSrc = fsrc;
        return true;
    }

    // Everything the setup describes, as GL objects. False when it cannot be drawn
    bool build(SClient& c) {
        const auto& s = c.setup;
        if (!program(c))
            return false;
        GLint prevProgram = 0;
        glGetIntegerv(GL_CURRENT_PROGRAM, &prevProgram);
        glUseProgram(c.program);
        for (const auto& u : c.uniformDescs) {
            const GLint loc = glGetUniformLocation(c.program, text(c, u.name).c_str());
            if (loc < 0)
                continue;
            const auto* f = at<GLfloat>(c, u.values.offset, u.count);
            const auto* n = at<GLint>(c, u.values.offset, u.count);
            switch (u.type) {
                case cava::U_FLOAT: glUniform1fv(loc, u.count, f); break;
                case cava::U_VEC2: glUniform2fv(loc, u.count / 2, f); break;
                case cava::U_VEC3: glUniform3fv(loc, u.count / 3, f); break;
                case cava::U_VEC4: glUniform4fv(loc, u.count / 4, f); break;
                case cava::U_INT: glUniform1iv(loc, u.count, n); break;
                case cava::U_UINT: glUniform1uiv(loc, u.count, reinterpret_cast<const GLuint*>(n)); break;
            }
        }
        // The framebuffer's row 0 is the top, where cavawall's own surface has it at the bottom
        if (const GLint flip = glGetUniformLocation(c.program, "FlipY"); flip >= 0)
            glUniform1f(flip, -1.F);
        c.fragMap    = glGetUniformLocation(c.program, "FragMap");
        c.fragMapSet = {};
        glUseProgram(prevProgram);

        GLint prevVao = 0, prevArray = 0;
        glGetIntegerv(GL_VERTEX_ARRAY_BINDING, &prevVao);
        glGetIntegerv(GL_ARRAY_BUFFER_BINDING, &prevArray);
        glGenVertexArrays(1, &c.vao);
        glBindVertexArray(c.vao);
        // Attribute 0: the unit quad every bar is drawn from, as cavawall's
        // shaders read it
        static constexpr GLfloat UNIT_QUAD[8] = {0.F, 1.F, 1.F, 1.F, 0.F, 0.F, 1.F, 0.F};
        glGenBuffers(1, &c.quad);
        glBindBuffer(GL_ARRAY_BUFFER, c.quad);
        glBufferData(GL_ARRAY_BUFFER, sizeof UNIT_QUAD, UNIT_QUAD, GL_STATIC_DRAW);
        glEnableVertexAttribArray(0);
        glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, nullptr);
        glGenBuffers(1, &c.heights);
        glBindBuffer(GL_ARRAY_BUFFER, c.heights);
        glBufferData(GL_ARRAY_BUFFER, s.heights.bars * sizeof(uint16_t), nullptr, GL_STREAM_DRAW);
        // One normalised height per instance, at location 1 as cavawall's shaders read it
        glEnableVertexAttribArray(1);
        glVertexAttribPointer(1, 1, GL_UNSIGNED_SHORT, GL_TRUE, 0, nullptr);
        glVertexAttribDivisor(1, 1);
        glBindVertexArray(prevVao);
        glBindBuffer(GL_ARRAY_BUFFER, prevArray);
        c.uploaded = UINT64_MAX;

        GLint prevStorage = 0;
        glGetIntegerv(GL_SHADER_STORAGE_BUFFER_BINDING, &prevStorage);
        for (const auto& d : c.bufferDescs) {
            GLuint b = 0;
            glGenBuffers(1, &b);
            glBindBuffer(GL_SHADER_STORAGE_BUFFER, b);
            glBufferData(GL_SHADER_STORAGE_BUFFER, d.data.length, at<uint8_t>(c, d.data.offset, d.data.length), GL_STATIC_DRAW);
            c.buffers.push_back(b);
        }
        glBindBuffer(GL_SHADER_STORAGE_BUFFER, prevStorage);

        GLint prevUnit = 0;
        glGetIntegerv(GL_ACTIVE_TEXTURE, &prevUnit);
        for (const auto& t : c.textureDescs) {
            glActiveTexture(GL_TEXTURE0 + t.unit);
            GLint prevTex = 0;
            glGetIntegerv(GL_TEXTURE_BINDING_2D, &prevTex);
            GLuint tex = 0;
            glGenTextures(1, &tex);
            glBindTexture(GL_TEXTURE_2D, tex);
            // Integer textures cannot be filtered, and a filtered one is incomplete
            const GLint filter = t.format == cava::T_RGBA8 ? GL_LINEAR : GL_NEAREST;
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filter);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            const void* px = at<uint8_t>(c, t.data.offset, t.data.length);
            glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
            switch (t.format) {
                case cava::T_R8UI: glTexImage2D(GL_TEXTURE_2D, 0, GL_R8UI, t.width, t.height, 0, GL_RED_INTEGER, GL_UNSIGNED_BYTE, px); break;
                case cava::T_R16UI: glTexImage2D(GL_TEXTURE_2D, 0, GL_R16UI, t.width, t.height, 0, GL_RED_INTEGER, GL_UNSIGNED_SHORT, px); break;
                case cava::T_RGBA8: glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, t.width, t.height, 0, GL_RGBA, GL_UNSIGNED_BYTE, px); break;
            }
            glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
            glBindTexture(GL_TEXTURE_2D, prevTex);
            c.textures.push_back(tex);
        }
        glActiveTexture(prevUnit);
        return true;
    }

    void sweep() {
        for (const GLuint p : g_deadPrograms)
            glDeleteProgram(p);
        if (!g_deadBuffers.empty())
            glDeleteBuffers(g_deadBuffers.size(), g_deadBuffers.data());
        if (!g_deadTextures.empty())
            glDeleteTextures(g_deadTextures.size(), g_deadTextures.data());
        if (!g_deadVaos.empty())
            glDeleteVertexArrays(g_deadVaos.size(), g_deadVaos.data());
        g_deadPrograms.clear();
        g_deadBuffers.clear();
        g_deadTextures.clear();
        g_deadVaos.clear();
    }

    // Hyprland's GL state as found, put back when this goes out of scope
    struct SSavedState {
        GLint     program = 0, vao = 0, array = 0, unit = 0, storage = 0;
        GLint     blendFunc[4] = {}, viewport[4] = {}, scissor[4] = {};
        GLboolean blend, scissored, culled, depth;

        SSavedState() :
            blend(glIsEnabled(GL_BLEND)), scissored(glIsEnabled(GL_SCISSOR_TEST)), culled(glIsEnabled(GL_CULL_FACE)), depth(glIsEnabled(GL_DEPTH_TEST)) {
            glGetIntegerv(GL_CURRENT_PROGRAM, &program);
            glGetIntegerv(GL_VERTEX_ARRAY_BINDING, &vao);
            glGetIntegerv(GL_ARRAY_BUFFER_BINDING, &array);
            glGetIntegerv(GL_SHADER_STORAGE_BUFFER_BINDING, &storage);
            glGetIntegerv(GL_ACTIVE_TEXTURE, &unit);
            glGetIntegerv(GL_BLEND_SRC_RGB, &blendFunc[0]);
            glGetIntegerv(GL_BLEND_DST_RGB, &blendFunc[1]);
            glGetIntegerv(GL_BLEND_SRC_ALPHA, &blendFunc[2]);
            glGetIntegerv(GL_BLEND_DST_ALPHA, &blendFunc[3]);
            glGetIntegerv(GL_VIEWPORT, viewport);
            glGetIntegerv(GL_SCISSOR_BOX, scissor);
        }
        SSavedState(const SSavedState&)            = delete;
        SSavedState& operator=(const SSavedState&) = delete;
        SSavedState(SSavedState&&)                 = delete;
        SSavedState& operator=(SSavedState&&)      = delete;
        ~SSavedState() {
            glUseProgram(program);
            glBindVertexArray(vao);
            glBindBuffer(GL_ARRAY_BUFFER, array);
            // After the indexed bindings drawBars puts back, which move it too
            glBindBuffer(GL_SHADER_STORAGE_BUFFER, storage);
            glActiveTexture(unit);
            glBlendFuncSeparate(blendFunc[0], blendFunc[1], blendFunc[2], blendFunc[3]);
            const auto cap = [](GLenum what, GLboolean on) { on ? glEnable(what) : glDisable(what); };
            cap(GL_BLEND, blend);
            cap(GL_SCISSOR_TEST, scissored);
            cap(GL_CULL_FACE, culled);
            cap(GL_DEPTH_TEST, depth);
            glScissor(scissor[0], scissor[1], scissor[2], scissor[3]);
            glViewport(viewport[0], viewport[1], viewport[2], viewport[3]);
        }
    };

    // The scene's memory goes once GL has what it holds: textures and buffers
    // live on the GPU then, and only the heights are read again
    void releaseScene(SClient& c) {
        if (c.shm)
            munmap(const_cast<uint8_t*>(c.shm), c.shmSize);
        c.shm     = nullptr;
        c.shmSize = 0;
    }

    // The GL objects for the setup, made on its first draw. False while there are none
    bool ready(SClient& c) {
        if (c.built)
            return c.program != 0;
        c.built     = true;
        const bool built = build(c);
        releaseScene(c);
        if (built)
            return true;
        retire(c);
        c.built = true; // a setup that does not build is not tried every frame
        refuseSoon(c, "the scene did not build: " + g_buildError);
        return false;
    }

    // The newest heights into the buffer the draw reads, when a frame came since the last
    void upload(SClient& c, uint64_t newest) {
        const auto& h = c.setup.heights;
        if (newest == c.uploaded)
            return;
        const size_t bytes = h.bars * sizeof(uint16_t);
        if (const auto* slot = ringAt<uint16_t>(c, size_t(h.offset) + size_t(newest % h.slots) * bytes, h.bars)) {
            // A whole new store: GL need not wait for a draw still reading the last
            glBufferData(GL_ARRAY_BUFFER, bytes, slot, GL_STREAM_DRAW);
            c.uploaded = newest;
        }
    }

    void drawBars(SClient& c, const PHLMONITOR& m, const CRegion& frameDamage) {
        const auto& s = c.setup;
        if (!ready(c))
            return;

        // The framebuffer is the monitor in pixels as it is seen, whatever its
        // transform, which Hyprland applies after; row 0 at the top
        const auto px = [&](double v) { return int(std::lround(v * m->m_scale)); };
        const int  x = px(s.x), y = px(s.y), w = px(s.x + s.w) - x, h = px(s.y + s.h) - y;
        if (w <= 0 || h <= 0)
            return;
        // Only the frame's damage is redrawn: bars drawn past it would land on
        // what stays from the last frame, windows above them included
        c.clips.clear();
        frameDamage.forEachRect([&](const pixman_box32_t& r) {
            const int x0 = std::max<int>(r.x1, x), y0 = std::max<int>(r.y1, y);
            const int x1 = std::min<int>(r.x2, x + w), y1 = std::min<int>(r.y2, y + h);
            if (x0 < x1 && y0 < y1)
                c.clips.push_back({x0, y0, x1 - x0, y1 - y0});
        });
        // The newest heights: the slot whose number is in `sequence`
        const auto* seq = ringAt<uint64_t>(c, s.heights.sequence);
        if (c.clips.empty() || !seq)
            return;
        const uint64_t    newest = __atomic_load_n(seq, __ATOMIC_ACQUIRE);
        // The frame whose damage this draw repaints. One the ring may be
        // overwriting is not read: the newest instead, with everything damaged
        // again so no part keeps an older frame
        uint64_t shown = c.damaged;
        if (newest != 0 && (shown == 0 || newest - shown > s.heights.slots - 2)) {
            shown     = newest;
            c.damaged = newest;
            damage(c);
        }
        const SSavedState saved;

        glViewport(x, y, w, h);
        // Off while drawing, whatever another pass left: FlipY reverses the
        // quad's winding, which culling would throw away
        glDisable(GL_CULL_FACE);
        glDisable(GL_DEPTH_TEST);
        glEnable(GL_BLEND);
        glBlendFuncSeparate(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA, GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
        glUseProgram(c.program);
        // Surface pixels count up from its bottom left. The box's own size in
        // each, not a scale: rounded at a fractional scale, those differ
        const std::array<float, 4> fragMap = {float(x), float(y + h), float(double(s.pixelW) / std::max(w, 1)), float(-double(s.pixelH) / std::max(h, 1))};
        if (c.fragMap >= 0 && fragMap != c.fragMapSet) {
            glUniform4f(c.fragMap, fragMap[0], fragMap[1], fragMap[2], fragMap[3]);
            c.fragMapSet = fragMap;
        }
        glBindVertexArray(c.vao);
        glBindBuffer(GL_ARRAY_BUFFER, c.heights);
        upload(c, shown);
        // Each storage binding as found, a range included, to hand back
        struct SBinding {
            GLint     buffer = 0;
            GLint64   start = 0, size = 0;
        };
        std::array<SBinding, MAX_BUFFERS> prevStorage = {};
        for (size_t i = 0; i < c.buffers.size(); i++) {
            const GLuint at = c.bufferDescs[i].binding;
            glGetIntegeri_v(GL_SHADER_STORAGE_BUFFER_BINDING, at, &prevStorage[i].buffer);
            glGetInteger64i_v(GL_SHADER_STORAGE_BUFFER_START, at, &prevStorage[i].start);
            glGetInteger64i_v(GL_SHADER_STORAGE_BUFFER_SIZE, at, &prevStorage[i].size);
            glBindBufferBase(GL_SHADER_STORAGE_BUFFER, at, c.buffers[i]);
        }
        std::array<GLint, MAX_TEXTURES> prevTex = {};
        for (size_t i = 0; i < c.textures.size(); i++) {
            glActiveTexture(GL_TEXTURE0 + c.textureDescs[i].unit);
            glGetIntegerv(GL_TEXTURE_BINDING_2D, &prevTex[i]);
            glBindTexture(GL_TEXTURE_2D, c.textures[i]);
        }
        glEnable(GL_SCISSOR_TEST);
        for (const auto& r : c.clips) {
            glScissor(r[0], r[1], r[2], r[3]);
            glDrawArraysInstanced(GL_TRIANGLE_STRIP, 0, 4, s.heights.bars);
        }
        // Backwards, so a unit or binding named twice gets back what it had first
        for (size_t i = c.textures.size(); i-- > 0;) {
            glActiveTexture(GL_TEXTURE0 + c.textureDescs[i].unit);
            glBindTexture(GL_TEXTURE_2D, prevTex[i]);
        }
        for (size_t i = c.buffers.size(); i-- > 0;) {
            const auto& b = prevStorage[i];
            if (b.size > 0)
                glBindBufferRange(GL_SHADER_STORAGE_BUFFER, c.bufferDescs[i].binding, b.buffer, b.start, b.size);
            else
                glBindBufferBase(GL_SHADER_STORAGE_BUFFER, c.bufferDescs[i].binding, b.buffer);
        }
    }

    class CCavaPass : public IPassElement {
      public:
        // With no client it only deletes what clients that left had in GL
        CCavaPass(const PHLMONITOR& m, uint64_t client) : m_monitor(m), m_client(client) {}
        ~CCavaPass() override = default;

        std::vector<UP<IPassElement>> draw(Render::CRenderContext& ctx) override {
            sweep();
            const auto m = m_monitor.lock();
            if (auto* c = byId(m_client); c && m)
                drawBars(*c, m, ctx.m_data.damage);
            return {};
        }
        bool needsLiveBlur(Render::CRenderContext&) override {
            return false;
        }
        bool needsPrecomputeBlur(Render::CRenderContext&) override {
            return false;
        }
        std::optional<CBox> boundingBox(Render::CRenderContext&) override {
            const auto* c = byId(m_client);
            if (!m_monitor.lock() || !c)
                return std::nullopt;
            const auto& s = c->setup;
            return CBox{double(s.x), double(s.y), double(s.w), double(s.h)};
        }
        const char* passName() override {
            return "CCavaPass";
        }
        ePassElementType type() override {
            return EK_CUSTOM;
        }

      private:
        PHLMONITORREF m_monitor;
        uint64_t      m_client;
    };

    // Why a mapped setup cannot be drawn, or empty when it can
    std::string_view refusal(const SClient& c, std::array<int, 2> memfds, const cava::SSetup& s) {
        // A read past the end of memory that shrank under the mapping is a SIGBUS in the compositor
        for (const int fd : memfds)
            if (const int seals = fcntl(fd, F_GET_SEALS); seals < 0 || !(seals & F_SEAL_SHRINK))
                return "the memory is not sealed against shrinking";
        if (!sane(c, s))
            return "a part of it lies outside the memory or out of bounds";
        return {};
    }

    // Tell the client its monitor's power now and on every change
    void watchPower(SClient& c) {
        c.power.reset();
        if (const auto m = target(c))
            c.power = m->m_events.dpmsChanged.listen([client = c.id] {
                if (const auto* c = byId(client))
                    tellPower(*c);
            });
        tellPower(c);
    }

    // One cavawall at a time, with a connection per monitor: `c`'s setup has
    // checked out, so it replaces every connection of another process and an
    // older one of its own on the same monitor. A connection that never sends
    // a usable setup replaces nothing
    void replaceOthers(const SClient& c) {
        std::vector<SClient*> old;
        for (const auto& o : g_clients)
            if (o.get() != &c && (o->pid != c.pid || o->monitor == c.monitor))
                old.push_back(o.get());
        for (auto* o : old)
            disconnect(*o);
    }

    void onSetup(SClient& c, const uint8_t* msg, size_t len, const std::vector<int>& fds) {
        // Read before the length: another version's setup is another size
        uint32_t version = 0;
        if (len >= 1 + sizeof version)
            std::memcpy(&version, msg + 1, sizeof version);
        std::string unfit;
        if (version != cava::VERSION)
            unfit = std::format("protocol version {}, this plugin speaks {}", version, cava::VERSION);
        else if (len < 1 + sizeof(cava::SSetup) || fds.size() < 3)
            unfit = "the setup is cut short or came without its memory and eventfd";
        if (!unfit.empty()) {
            for (const int fd : fds)
                close(fd);
            refuse(c, unfit);
            return;
        }
        damage(c);
        retire(c);
        // The old box is damaged; nothing damages by the new one until it is checked
        c.monitor.clear();
        if (c.framesSource)
            wl_event_source_remove(c.framesSource);
        c.framesSource = nullptr;
        if (c.frames >= 0)
            close(c.frames);
        releaseScene(c);
        if (c.ring)
            munmap(const_cast<uint8_t*>(c.ring), c.ringSize);
        c.ring            = nullptr;
        cava::SSetup next = {};
        std::memcpy(&next, msg + 1, sizeof next);
        // The whole of a memfd, read-only
        const auto map = [](int fd) -> std::pair<const uint8_t*, size_t> {
            struct stat st = {};
            if (fstat(fd, &st) != 0 || st.st_size <= 0)
                return {nullptr, 0};
            const void* p = mmap(nullptr, st.st_size, PROT_READ, MAP_SHARED, fd, 0);
            return p == MAP_FAILED ? std::pair<const uint8_t*, size_t>{nullptr, 0} : std::pair{static_cast<const uint8_t*>(p), size_t(st.st_size)};
        };
        std::tie(c.shm, c.shmSize)   = map(fds[0]);
        std::tie(c.ring, c.ringSize) = map(fds[1]);
        c.frames                     = fds[2];
        for (size_t i = 3; i < fds.size(); i++)
            close(fds[i]);
        // The frames are drained in a loop, which must never block the compositor
        const int   flags = fcntl(c.frames, F_GETFL);
        std::string why;
        if (!c.shm || !c.ring)
            why = "the memory did not map";
        else if (flags < 0 || fcntl(c.frames, F_SETFL, flags | O_NONBLOCK) < 0)
            why = "the frame descriptor cannot be made non-blocking";
        else
            why = refusal(c, {fds[0], fds[1]}, next);
        close(fds[0]);
        close(fds[1]);
        if (!why.empty()) {
            refuse(c, why);
            return;
        }
        c.setup         = next;
        const auto& s   = c.setup;
        const auto copy = [](const auto* from, uint32_t n, auto& into) {
            if (n)
                into.assign(from, from + n);
            else
                into.clear();
        };
        copy(at<cava::SUniform>(c, s.uniformsAt, s.uniforms), s.uniforms, c.uniformDescs);
        copy(at<cava::SBuffer>(c, s.buffersAt, s.buffers), s.buffers, c.bufferDescs);
        copy(at<cava::STexture>(c, s.texturesAt, s.textures), s.textures, c.textureDescs);
        c.monitor      = text(c, s.monitor);
        c.hidden       = false;
        c.damaged      = 0;
        c.framesSource = wl_event_loop_add_fd(g_pCompositor->m_wlEventLoop, c.frames, WL_EVENT_READABLE, onFrame, &c);
        watchPower(c);
        damage(c);
        replaceOthers(c);
    }

    int onClient(int fd, uint32_t mask, void* data) {
        auto& client = *static_cast<SClient*>(data);
        if (mask & (WL_EVENT_HANGUP | WL_EVENT_ERROR)) {
            disconnect(client);
            return 0;
        }
        uint8_t buf[512];
        // Aligned as the headers inside it must be
        alignas(cmsghdr) char control[CMSG_SPACE(sizeof(int) * 8)] = {};
        iovec                 iov = {.iov_base = buf, .iov_len = sizeof buf};
        msghdr                msg = {};
        msg.msg_iov               = &iov;
        msg.msg_iovlen            = 1;
        msg.msg_control           = control;
        msg.msg_controllen        = sizeof control;
        const ssize_t n           = recvmsg(fd, &msg, MSG_CMSG_CLOEXEC);
        if (n < 0 && (errno == EAGAIN || errno == EINTR))
            return 0;
        if (n <= 0) {
            disconnect(client);
            return 0;
        }
        std::vector<int> fds;
        for (cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
            if (c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_RIGHTS || c->cmsg_len < CMSG_LEN(0))
                continue;
            for (size_t i = 0; i < (c->cmsg_len - CMSG_LEN(0)) / sizeof(int); i++) {
                int got = -1;
                std::memcpy(&got, CMSG_DATA(c) + (i * sizeof(int)), sizeof got);
                fds.push_back(got);
            }
        }
        // Longer than a message holds, or with more descriptors than fit: a
        // client that sends that is not one to keep
        if (msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC)) {
            for (const int f : fds)
                close(f);
            refuse(client, "a message too long, or carrying too many descriptors");
            return 0;
        }
        if (buf[0] == cava::MSG_SETUP) {
            onSetup(client, buf, n, fds);
            return 0;
        }
        for (const int f : fds)
            close(f);
        if (buf[0] == cava::MSG_HIDE) {
            client.hidden = true;
            damage(client);
        }
        return 0;
    }

    int onListen(int fd, uint32_t, void*) {
        const int socket = accept4(fd, nullptr, nullptr, SOCK_CLOEXEC | SOCK_NONBLOCK);
        if (socket < 0)
            return 0;
        // Who connected; what it replaces waits for a setup that checks out
        ucred     cred = {};
        socklen_t len  = sizeof cred;
        getsockopt(socket, SOL_SOCKET, SO_PEERCRED, &cred, &len);
        auto& c        = *g_clients.emplace_back(std::make_unique<SClient>());
        c.id           = g_nextId++;
        c.pid          = cred.pid;
        c.socket       = socket;
        c.socketSource = wl_event_loop_add_fd(g_pCompositor->m_wlEventLoop, socket, WL_EVENT_READABLE, onClient, &c);
        return 0;
    }
}

// NOLINTNEXTLINE(modernize-use-string-view): the signature Hyprland loads
APICALL EXPORT std::string PLUGIN_API_VERSION() {
    return HYPRLAND_API_VERSION;
}

namespace {
    // Load fails with no socket left open behind it
    [[noreturn]] void refuseLoad(const std::string& why) {
        if (g_listen >= 0)
            close(g_listen);
        g_listen = -1;
        throw std::runtime_error("[cavawall] " + why);
    }
}

APICALL EXPORT PLUGIN_DESCRIPTION_INFO PLUGIN_INIT(HANDLE handle) {
    PHANDLE = handle;
    if (std::string(__hyprland_api_get_hash()) != __hyprland_api_get_client_hash())
        throw std::runtime_error("[cavawall] built for another Hyprland; rebuild it");

    const char* runtime = getenv("XDG_RUNTIME_DIR");
    const char* sig     = getenv("HYPRLAND_INSTANCE_SIGNATURE");
    if (!runtime || !sig)
        throw std::runtime_error("[cavawall] no XDG_RUNTIME_DIR or HYPRLAND_INSTANCE_SIGNATURE");
    g_path           = std::string(runtime) + "/hypr/" + sig + "/.cavawall.sock";
    sockaddr_un addr = {};
    if (g_path.size() >= sizeof addr.sun_path)
        refuseLoad("the socket path is too long: " + g_path);
    addr.sun_family = AF_UNIX;
    std::memcpy(addr.sun_path, g_path.c_str(), g_path.size() + 1);
    g_listen = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    unlink(g_path.c_str());
    if (g_listen < 0 || bind(g_listen, reinterpret_cast<sockaddr*>(&addr), sizeof addr) < 0 || listen(g_listen, 8) < 0)
        refuseLoad("cannot listen on " + g_path);
    chmod(g_path.c_str(), 0600);
    g_listenSource = wl_event_loop_add_fd(g_pCompositor->m_wlEventLoop, g_listen, WL_EVENT_READABLE, onListen, nullptr);

    g_render = Event::bus()->m_events.render.stage.listen([](const Event::SRenderStageEvent& e) {
        if (e.stage != RENDER_POST_WALLPAPER || !e.context || !e.monitor)
            return;
        bool drew = false;
        for (const auto& c : g_clients) {
            if (c->ring && !c->hidden && e.monitor->m_name == c->monitor) {
                Render::IHyprRenderer::addPassElement(e.context->get(), makeUnique<CCavaPass>(e.monitor, c->id));
                drew = true;
            }
        }
        // Clients that left have GL objects to delete, and only a draw has the context
        if (!drew && leftovers())
            Render::IHyprRenderer::addPassElement(e.context->get(), makeUnique<CCavaPass>(nullptr, 0));
    });

    return {.name = "cavawall", .description = "Draws cavawall's bars inside the compositor's own frame", .author = "cavawall", .version = "0.2"};
}

APICALL EXPORT void PLUGIN_EXIT() {
    g_render.reset();
    while (!g_clients.empty())
        disconnect(*g_clients.back());
    // No frame draws after this to delete them in
    for (const auto& k : g_kept)
        g_deadPrograms.push_back(k.program);
    g_kept.clear();
    if (Render::GL::g_pHyprOpenGL) {
        Render::GL::g_pHyprOpenGL->makeEGLCurrent();
        sweep();
    }
    if (g_listenSource)
        wl_event_source_remove(g_listenSource);
    if (g_listen >= 0)
        close(g_listen);
    unlink(g_path.c_str());
}
