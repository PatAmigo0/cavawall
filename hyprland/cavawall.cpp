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
    constexpr uint32_t MAX_SLOTS = 16, MAX_BARS = 1 << 14, MAX_SIDE = 1 << 14, MAX_VALUES = 1024;
    constexpr uint32_t MAX_UNIFORMS = 256, MAX_BUFFERS = 16, MAX_TEXTURES = 16;

    struct SClient {
        int                         socket = -1, frames = -1;
        wl_event_source*            socketSource = nullptr;
        wl_event_source*            framesSource = nullptr;
        // A refusal queued for after the frame; an unload must cancel it, or
        // the loop would call into the unmapped plugin
        wl_event_source*            idleSource = nullptr;
        const uint8_t*              shm          = nullptr;
        size_t                      shmSize      = 0;
        cava::SSetup                setup        = {};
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
        // This frame's damage inside the bars' box: x, y, w, h
        std::vector<std::array<GLint, 4>> clips;
        // The monitor going dark or lighting up, told to cavawall
        CHyprSignalListener               power;
        // The sources the program was built from, to keep it by
        std::string                       vertexSrc, fragmentSrc;
    };

    int                 g_listen       = -1;
    wl_event_source*    g_listenSource = nullptr;
    std::string         g_path;
    SClient             g_client;
    // GL objects of a client that left, deleted on the next draw
    std::vector<GLuint> g_deadPrograms, g_deadBuffers, g_deadTextures, g_deadVaos;
    CHyprSignalListener g_render;
    // The last client's program and the sources it came from: a setup with
    // the same sources, as a theme change sends, takes it instead of
    // compiling again inside Hyprland's frame
    struct SKept {
        std::string vertex, fragment;
        GLuint      program = 0;
    } g_kept;

    // `count` Ts at `offset` in the memory, or null where they would not fit
    // or would sit misaligned
    template <typename T>
    const T* at(size_t offset, size_t count = 1) {
        const auto& c = g_client;
        if (!c.shm || offset % alignof(T) != 0 || offset > c.shmSize || count > (c.shmSize - offset) / sizeof(T))
            return nullptr;
        return reinterpret_cast<const T*>(c.shm + offset);
    }

    std::string text(const cava::SBlob& b) {
        const char* p = at<char>(b.offset, b.length);
        return p ? std::string(p, b.length) : std::string();
    }

    bool fits(const cava::SBlob& b) {
        return at<uint8_t>(b.offset, b.length) != nullptr;
    }

    size_t texelBytes(cava::eTexture format) {
        switch (format) {
            case cava::T_R16UI: return 2;
            case cava::T_RGBA8: return 4;
        }
        return 0;
    }

    // Everything the setup points at lies inside the memory, within bounds and
    // as large as GL will read, so a bad setup is refused before a draw reads past it
    bool sane(const cava::SSetup& s) {
        const auto& h = s.heights;
        if (h.slots == 0 || h.slots > MAX_SLOTS || h.bars == 0 || h.bars > MAX_BARS || !at<uint64_t>(h.sequence) ||
            !at<uint16_t>(h.offset, size_t(h.slots) * h.bars))
            return false;
        if (s.w <= 0 || s.h <= 0 || s.pixelW == 0 || s.pixelW > MAX_SIDE || s.pixelH == 0 || s.pixelH > MAX_SIDE || !fits(s.monitor) ||
            !fits(s.vertex) || !fits(s.fragment))
            return false;
        if (s.uniforms > MAX_UNIFORMS || s.buffers > MAX_BUFFERS || s.textures > MAX_TEXTURES)
            return false;
        const auto* uniforms = at<cava::SUniform>(s.uniformsAt, s.uniforms);
        const auto* buffers  = at<cava::SBuffer>(s.buffersAt, s.buffers);
        const auto* textures = at<cava::STexture>(s.texturesAt, s.textures);
        if ((s.uniforms && !uniforms) || (s.buffers && !buffers) || (s.textures && !textures))
            return false;
        for (uint32_t i = 0; i < s.uniforms; i++)
            if (!fits(uniforms[i].name) || uniforms[i].count > MAX_VALUES || !at<uint32_t>(uniforms[i].values.offset, uniforms[i].count))
                return false;
        for (uint32_t i = 0; i < s.buffers; i++)
            if (buffers[i].binding >= MAX_BUFFERS || !fits(buffers[i].data))
                return false;
        for (uint32_t i = 0; i < s.textures; i++) {
            const auto&  t     = textures[i];
            const size_t texel = texelBytes(t.format);
            if (texel == 0 || t.unit >= MAX_TEXTURES || t.width == 0 || t.width > MAX_SIDE || t.height == 0 || t.height > MAX_SIDE || !fits(t.data) ||
                t.data.length < size_t(t.width) * t.height * texel)
                return false;
        }
        return true;
    }

    PHLMONITOR target() {
        for (const auto& m : State::monitorState()->monitors())
            if (m && m->m_name == g_client.monitor)
                return m;
        return nullptr;
    }

    // The region in global logical coordinates, which damage takes
    CBox globalBox(const PHLMONITOR& m) {
        const auto& s = g_client.setup;
        return CBox{m->m_position.x + s.x, m->m_position.y + s.y, double(s.w), double(s.h)};
    }

    void damage() {
        if (const auto m = target())
            g_pHyprRenderer->damageBox(globalBox(m));
    }

    void retire() {
        auto& c = g_client;
        if (c.program && !c.vertexSrc.empty()) {
            if (g_kept.program)
                g_deadPrograms.push_back(g_kept.program);
            g_kept = {.vertex = std::move(c.vertexSrc), .fragment = std::move(c.fragmentSrc), .program = c.program};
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

    void disconnect();

    // Whether the monitor shows anything, to cavawall: capture waits while it
    // does not. A monitor not found counts as showing, so nothing waits on it
    void tellPower() {
        const auto m       = target();
        const char msg[2] = {char(cava::MSG_MONITOR), char(!m || m->m_dpmsStatus ? 1 : 0)};
        if (g_client.socket >= 0)
            send(g_client.socket, msg, sizeof msg, MSG_DONTWAIT | MSG_NOSIGNAL);
    }

    // Turn the client down: it hears why, then the close sends it back to its surface
    void refuse(const std::string& why) {
        Log::logger->log(Log::ERR, std::format("[cavawall] setup refused: {}; cavawall draws on its own surface", why));
        const std::string msg = char(cava::MSG_REFUSED) + why;
        if (g_client.socket >= 0)
            send(g_client.socket, msg.data(), msg.size(), MSG_DONTWAIT | MSG_NOSIGNAL);
        disconnect();
    }

    void disconnect() {
        auto& c = g_client;
        damage();
        retire();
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
        c = SClient{};
    }

    // Why the client is turned down once the frame being drawn is done
    std::string g_refusing;

    // Turn the client down after this frame: a close mid-frame would damage
    // and remove event sources inside Hyprland's render
    void refuseSoon(std::string why) {
        auto& c = g_client;
        if (c.idleSource || c.socket < 0)
            return;
        g_refusing    = std::move(why);
        c.idleSource = wl_event_loop_add_idle(
            g_pCompositor->m_wlEventLoop,
            [](void*) {
                // libwayland removes this source once the call returns, so
                // the disconnect in refuse must not remove it again
                g_client.idleSource = nullptr;
                refuse(g_refusing);
            },
            nullptr);
    }

    int onFrame(int fd, uint32_t mask, void*) {
        if (mask & (WL_EVENT_HANGUP | WL_EVENT_ERROR)) {
            disconnect();
            return 0;
        }
        // Non-blocking since the setup, so this drains and stops
        uint64_t n = 0;
        while (read(fd, &n, sizeof n) == sizeof n) {}
        g_client.hidden = false;
        damage();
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

    // The setup's program: the kept one when the sources match, else compiled
    // and linked. False when it does not build
    bool program() {
        auto&             c = g_client;
        const std::string vsrc = text(c.setup.vertex), fsrc = text(c.setup.fragment);
        if (g_kept.program && g_kept.vertex == vsrc && g_kept.fragment == fsrc) {
            c.program = std::exchange(g_kept.program, 0);
            c.vertexSrc = vsrc;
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
    bool build() {
        auto&       c = g_client;
        const auto& s = c.setup;
        if (!program())
            return false;
        GLint prevProgram = 0;
        glGetIntegerv(GL_CURRENT_PROGRAM, &prevProgram);
        glUseProgram(c.program);
        for (const auto& u : c.uniformDescs) {
            const GLint loc = glGetUniformLocation(c.program, text(u.name).c_str());
            if (loc < 0)
                continue;
            const auto* f = at<GLfloat>(u.values.offset, u.count);
            const auto* n = at<GLint>(u.values.offset, u.count);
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
            glBufferData(GL_SHADER_STORAGE_BUFFER, d.data.length, at<uint8_t>(d.data.offset, d.data.length), GL_STATIC_DRAW);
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
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, t.format == cava::T_R16UI ? GL_NEAREST : GL_LINEAR);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, t.format == cava::T_R16UI ? GL_NEAREST : GL_LINEAR);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            const void* px = at<uint8_t>(t.data.offset, t.data.length);
            glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
            if (t.format == cava::T_R16UI)
                glTexImage2D(GL_TEXTURE_2D, 0, GL_R16UI, t.width, t.height, 0, GL_RED_INTEGER, GL_UNSIGNED_SHORT, px);
            else
                glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, t.width, t.height, 0, GL_RGBA, GL_UNSIGNED_BYTE, px);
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
        GLint     program = 0, vao = 0, array = 0, unit = 0;
        GLint     blendFunc[4] = {}, viewport[4] = {}, scissor[4] = {};
        GLboolean blend, scissored, culled, depth;

        SSavedState() :
            blend(glIsEnabled(GL_BLEND)), scissored(glIsEnabled(GL_SCISSOR_TEST)), culled(glIsEnabled(GL_CULL_FACE)), depth(glIsEnabled(GL_DEPTH_TEST)) {
            glGetIntegerv(GL_CURRENT_PROGRAM, &program);
            glGetIntegerv(GL_VERTEX_ARRAY_BINDING, &vao);
            glGetIntegerv(GL_ARRAY_BUFFER_BINDING, &array);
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

    // The GL objects for the setup, made on its first draw. False while there are none
    bool ready() {
        auto& c = g_client;
        if (c.built)
            return c.program != 0;
        c.built = true;
        if (build())
            return true;
        retire();
        c.built = true; // a setup that does not build is not tried every frame
        refuseSoon("the scene did not build: " + g_buildError);
        return false;
    }

    // The newest heights into the buffer the draw reads, when a frame came since the last
    void upload(uint64_t newest) {
        auto&       c = g_client;
        const auto& h = c.setup.heights;
        if (newest == c.uploaded)
            return;
        const size_t bytes = h.bars * sizeof(uint16_t);
        if (const auto* slot = at<uint16_t>(size_t(h.offset) + size_t(newest % h.slots) * bytes, h.bars)) {
            // A whole new store: GL need not wait for a draw still reading the last
            glBufferData(GL_ARRAY_BUFFER, bytes, slot, GL_STREAM_DRAW);
            c.uploaded = newest;
        }
    }

    void drawBars(const PHLMONITOR& m, const CRegion& frameDamage) {
        auto&       c = g_client;
        const auto& s = c.setup;
        // Placed as if upright: a rotated or flipped monitor goes back to
        // cavawall's own surface, which Hyprland turns itself
        if (m->m_transform != WL_OUTPUT_TRANSFORM_NORMAL) {
            refuseSoon("the monitor is rotated or flipped, which the plugin does not draw yet");
            return;
        }
        if (!ready())
            return;

        // The framebuffer is the monitor in pixels, row 0 at the top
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
        const auto* seq = at<uint64_t>(s.heights.sequence);
        if (c.clips.empty() || !seq)
            return;
        const uint64_t    newest = __atomic_load_n(seq, __ATOMIC_ACQUIRE);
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
        upload(newest);
        for (size_t i = 0; i < c.buffers.size(); i++)
            glBindBufferBase(GL_SHADER_STORAGE_BUFFER, c.bufferDescs[i].binding, c.buffers[i]);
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
        // Backwards, so a unit named twice gets back what it had first
        for (size_t i = c.textures.size(); i-- > 0;) {
            glActiveTexture(GL_TEXTURE0 + c.textureDescs[i].unit);
            glBindTexture(GL_TEXTURE_2D, prevTex[i]);
        }
    }

    class CCavaPass : public IPassElement {
      public:
        // With no monitor it only deletes what a client that left had in GL
        explicit CCavaPass(const PHLMONITOR& m) : m_monitor(m) {}
        ~CCavaPass() override = default;

        std::vector<UP<IPassElement>> draw(Render::CRenderContext& ctx) override {
            sweep();
            if (const auto m = m_monitor.lock())
                drawBars(m, ctx.m_data.damage);
            return {};
        }
        bool needsLiveBlur(Render::CRenderContext&) override {
            return false;
        }
        bool needsPrecomputeBlur(Render::CRenderContext&) override {
            return false;
        }
        std::optional<CBox> boundingBox(Render::CRenderContext&) override {
            const auto m = m_monitor.lock();
            if (!m)
                return std::nullopt;
            const auto& s = g_client.setup;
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
    };

    // Why a mapped setup cannot be drawn, or empty when it can
    std::string_view refusal(int memfd, const cava::SSetup& s) {
        // A read past the end of memory that shrank under the mapping is a SIGBUS in the compositor
        const int seals = fcntl(memfd, F_GET_SEALS);
        if (seals < 0 || !(seals & F_SEAL_SHRINK))
            return "the memory is not sealed against shrinking";
        if (!sane(s))
            return "a part of it lies outside the memory or out of bounds";
        return {};
    }

    void onSetup(const uint8_t* msg, size_t len, const std::vector<int>& fds) {
        auto& c = g_client;
        // Read before the length: another version's setup is another size
        uint32_t version = 0;
        if (len >= 1 + sizeof version)
            std::memcpy(&version, msg + 1, sizeof version);
        std::string unfit;
        if (version != cava::VERSION)
            unfit = std::format("protocol version {}, this plugin speaks {}", version, cava::VERSION);
        else if (len < 1 + sizeof(cava::SSetup) || fds.size() < 2)
            unfit = "the setup is cut short or came without its memory and eventfd";
        if (!unfit.empty()) {
            for (const int fd : fds)
                close(fd);
            refuse(unfit);
            return;
        }
        damage();
        retire();
        // The old box is damaged; nothing damages by the new one until it is checked
        c.monitor.clear();
        if (c.framesSource)
            wl_event_source_remove(c.framesSource);
        c.framesSource = nullptr;
        if (c.frames >= 0)
            close(c.frames);
        if (c.shm)
            munmap(const_cast<uint8_t*>(c.shm), c.shmSize);
        c.shm = nullptr;
        cava::SSetup next = {};
        std::memcpy(&next, msg + 1, sizeof next);
        struct stat st    = {};
        const bool  sized = fstat(fds[0], &st) == 0 && st.st_size > 0;
        const void* map   = sized ? mmap(nullptr, st.st_size, PROT_READ, MAP_SHARED, fds[0], 0) : MAP_FAILED;
        c.frames          = fds[1];
        for (size_t i = 2; i < fds.size(); i++)
            close(fds[i]);
        if (map != MAP_FAILED) {
            c.shm     = static_cast<const uint8_t*>(map);
            c.shmSize = st.st_size;
        }
        // The frames are drained in a loop, which must never block the compositor
        const int   flags = fcntl(c.frames, F_GETFL);
        std::string why;
        if (map == MAP_FAILED)
            why = "the memory did not map";
        else if (flags < 0 || fcntl(c.frames, F_SETFL, flags | O_NONBLOCK) < 0)
            why = "the frame descriptor cannot be made non-blocking";
        else
            why = refusal(fds[0], next);
        close(fds[0]);
        if (!why.empty()) {
            refuse(why);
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
        copy(at<cava::SUniform>(s.uniformsAt, s.uniforms), s.uniforms, c.uniformDescs);
        copy(at<cava::SBuffer>(s.buffersAt, s.buffers), s.buffers, c.bufferDescs);
        copy(at<cava::STexture>(s.texturesAt, s.textures), s.textures, c.textureDescs);
        c.monitor = text(s.monitor);
        if (const auto m = target(); m && m->m_transform != WL_OUTPUT_TRANSFORM_NORMAL) {
            refuse("the monitor is rotated or flipped, which the plugin does not draw yet");
            return;
        }
        c.hidden       = false;
        c.framesSource = wl_event_loop_add_fd(g_pCompositor->m_wlEventLoop, c.frames, WL_EVENT_READABLE, onFrame, nullptr);
        c.power.reset();
        if (const auto m = target())
            c.power = m->m_events.dpmsChanged.listen([] { tellPower(); });
        tellPower();
        damage();
    }

    int onClient(int fd, uint32_t mask, void*) {
        if (mask & (WL_EVENT_HANGUP | WL_EVENT_ERROR)) {
            disconnect();
            return 0;
        }
        uint8_t       buf[512];
        // Aligned as the headers inside it must be
        alignas(cmsghdr) char control[CMSG_SPACE(sizeof(int) * 8)] = {};
        iovec         iov = {.iov_base = buf, .iov_len = sizeof buf};
        msghdr        msg = {};
        msg.msg_iov        = &iov;
        msg.msg_iovlen     = 1;
        msg.msg_control    = control;
        msg.msg_controllen = sizeof control;
        const ssize_t n    = recvmsg(fd, &msg, MSG_CMSG_CLOEXEC);
        if (n < 0 && (errno == EAGAIN || errno == EINTR))
            return 0;
        if (n <= 0) {
            disconnect();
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
            refuse("a message too long, or carrying too many descriptors");
            return 0;
        }
        if (buf[0] == cava::MSG_SETUP) {
            onSetup(buf, n, fds);
            return 0;
        }
        for (const int f : fds)
            close(f);
        if (buf[0] == cava::MSG_HIDE) {
            g_client.hidden = true;
            damage();
        }
        return 0;
    }

    int onListen(int fd, uint32_t, void*) {
        const int client = accept4(fd, nullptr, nullptr, SOCK_CLOEXEC | SOCK_NONBLOCK);
        if (client < 0)
            return 0;
        // One cavawall at a time: a new one replaces the old
        if (g_client.socket >= 0)
            disconnect();
        g_client.socket       = client;
        g_client.socketSource = wl_event_loop_add_fd(g_pCompositor->m_wlEventLoop, client, WL_EVENT_READABLE, onClient, nullptr);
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
    if (g_listen < 0 || bind(g_listen, reinterpret_cast<sockaddr*>(&addr), sizeof addr) < 0 || listen(g_listen, 2) < 0)
        refuseLoad("cannot listen on " + g_path);
    chmod(g_path.c_str(), 0600);
    g_listenSource = wl_event_loop_add_fd(g_pCompositor->m_wlEventLoop, g_listen, WL_EVENT_READABLE, onListen, nullptr);

    g_render = Event::bus()->m_events.render.stage.listen([](const Event::SRenderStageEvent& e) {
        if (e.stage != RENDER_POST_WALLPAPER || !e.context)
            return;
        const bool ours = g_client.shm && !g_client.hidden && e.monitor && e.monitor->m_name == g_client.monitor;
        // A client that left has GL objects to delete, and only a draw has the context
        if (ours || leftovers())
            Render::IHyprRenderer::addPassElement(e.context->get(), makeUnique<CCavaPass>(ours ? e.monitor : nullptr));
    });

    return {.name = "cavawall", .description = "Draws cavawall's bars inside the compositor's own frame", .author = "cavawall", .version = "0.1"};
}

APICALL EXPORT void PLUGIN_EXIT() {
    g_render.reset();
    if (g_client.socket >= 0)
        disconnect();
    // No frame draws after this to delete them in
    if (g_kept.program)
        g_deadPrograms.push_back(std::exchange(g_kept.program, 0));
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
