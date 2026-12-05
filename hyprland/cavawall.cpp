// cavawall's bars drawn inside Hyprland's own frame. cavawall keeps the audio,
// the analysis and the placement; this runs the program it sends over the
// wallpaper, so a frame costs cavawall no surface, no swap and no GPU
// submission of its own

#include <hyprland/src/plugins/PluginAPI.hpp>
#include <hyprland/src/Compositor.hpp>
#include <hyprland/src/render/Renderer.hpp>
#include <hyprland/src/render/Context.hpp>
#include <hyprland/src/render/pass/PassElement.hpp>
#include <hyprland/src/event/EventBus.hpp>
#include <hyprland/src/output/Monitor.hpp>
#include <hyprland/src/state/MonitorState.hpp>

#include <GLES3/gl32.h>
#include <atomic>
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

    struct SClient {
        int                   socket = -1, frames = -1;
        wl_event_source*      socketSource = nullptr;
        wl_event_source*      framesSource = nullptr;
        const uint8_t*        shm          = nullptr;
        size_t                shmSize      = 0;
        cava::SSetup          setup        = {};
        std::string           monitor;
        bool                  hidden = false;
        // GL objects, made on the first draw after a setup, when the context is current
        bool                  built   = false;
        GLuint                program = 0, vao = 0, heights = 0, quad = 0;
        // The shader's `FlipY`: the framebuffer's row 0 is the top, where
        // cavawall's own surface has it at the bottom
        GLint                 flip = -1;
        // The shader's `FragMap`: the framebuffer's pixel back to the surface's
        GLint                 fragMap = -1;
        std::vector<GLuint>   buffers, textures;
        std::vector<uint16_t> scratch;
    };

    int                 g_listen       = -1;
    wl_event_source*    g_listenSource = nullptr;
    std::string         g_path;
    SClient             g_client;
    // Counts connections, so a close queued for one never reaches the next
    uintptr_t           g_generation = 0;
    // GL objects of a client that left, deleted on the next draw
    std::vector<GLuint> g_deadPrograms, g_deadBuffers, g_deadTextures, g_deadVaos;
    CHyprSignalListener g_render;

    template <typename T>
    const T* at(uint32_t offset, size_t count = 1) {
        if (!g_client.shm || offset + sizeof(T) * count > g_client.shmSize)
            return nullptr;
        return reinterpret_cast<const T*>(g_client.shm + offset);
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

    // Everything the setup points at lies inside the memory and is as large as
    // GL will read, so a bad setup is refused before a draw reads past it
    bool sane(const cava::SSetup& s) {
        const auto& h = s.heights;
        if (h.slots == 0 || h.bars == 0 || h.sequence % alignof(uint64_t) != 0 || !at<uint64_t>(h.sequence) ||
            !at<uint16_t>(h.offset, size_t(h.slots) * h.bars))
            return false;
        if (!fits(s.monitor) || !fits(s.vertex) || !fits(s.fragment))
            return false;
        const auto* uniforms = at<cava::SUniform>(s.uniformsAt, s.uniforms);
        const auto* buffers  = at<cava::SBuffer>(s.buffersAt, s.buffers);
        const auto* textures = at<cava::STexture>(s.texturesAt, s.textures);
        if ((s.uniforms && !uniforms) || (s.buffers && !buffers) || (s.textures && !textures))
            return false;
        for (uint32_t i = 0; i < s.uniforms; i++)
            if (!fits(uniforms[i].name) || !at<uint32_t>(uniforms[i].values.offset, uniforms[i].count))
                return false;
        for (uint32_t i = 0; i < s.buffers; i++)
            if (!fits(buffers[i].data))
                return false;
        for (uint32_t i = 0; i < s.textures; i++) {
            const auto&  t     = textures[i];
            const size_t texel = texelBytes(t.format);
            if (texel == 0 || !fits(t.data) || t.data.length < size_t(t.width) * t.height * texel)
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
        if (c.program)
            g_deadPrograms.push_back(c.program);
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

    void disconnect() {
        auto& c = g_client;
        damage();
        retire();
        if (c.framesSource)
            wl_event_source_remove(c.framesSource);
        if (c.socketSource)
            wl_event_source_remove(c.socketSource);
        if (c.frames >= 0)
            close(c.frames);
        if (c.socket >= 0)
            close(c.socket);
        if (c.shm)
            munmap(const_cast<uint8_t*>(c.shm), c.shmSize);
        c = SClient{};
    }

    int onFrame(int fd, uint32_t, void*) {
        uint64_t n = 0;
        while (read(fd, &n, sizeof n) == sizeof n) {}
        g_client.hidden = false;
        damage();
        return 0;
    }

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
            Log::logger->log(Log::ERR, std::format("[cavawall] shader: {}", log));
            glDeleteShader(s);
            return 0;
        }
        return s;
    }

    // Everything the setup describes, as GL objects. False when it cannot be drawn
    bool build() {
        auto&        c  = g_client;
        const auto&  s  = c.setup;
        const GLuint vs = compile(GL_VERTEX_SHADER, text(s.vertex));
        const GLuint fs = compile(GL_FRAGMENT_SHADER, text(s.fragment));
        if (!vs || !fs)
            return false;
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
            Log::logger->log(Log::ERR, std::format("[cavawall] link: {}", log));
            return false;
        }
        GLint prevProgram = 0;
        glGetIntegerv(GL_CURRENT_PROGRAM, &prevProgram);
        glUseProgram(c.program);
        const auto* uniforms = at<cava::SUniform>(s.uniformsAt, s.uniforms);
        for (uint32_t i = 0; uniforms && i < s.uniforms; i++) {
            const auto& u   = uniforms[i];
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
        c.flip    = glGetUniformLocation(c.program, "FlipY");
        c.fragMap = glGetUniformLocation(c.program, "FragMap");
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
        glBufferData(GL_ARRAY_BUFFER, s.heights.bars * sizeof(uint16_t), nullptr, GL_DYNAMIC_DRAW);
        // One normalised height per instance, at location 1 as cavawall's shaders read it
        glEnableVertexAttribArray(1);
        glVertexAttribPointer(1, 1, GL_UNSIGNED_SHORT, GL_TRUE, 0, nullptr);
        glVertexAttribDivisor(1, 1);
        glBindVertexArray(prevVao);
        glBindBuffer(GL_ARRAY_BUFFER, prevArray);

        GLint prevStorage = 0;
        glGetIntegerv(GL_SHADER_STORAGE_BUFFER_BINDING, &prevStorage);
        const auto* buffers = at<cava::SBuffer>(s.buffersAt, s.buffers);
        for (uint32_t i = 0; buffers && i < s.buffers; i++) {
            GLuint b = 0;
            glGenBuffers(1, &b);
            glBindBuffer(GL_SHADER_STORAGE_BUFFER, b);
            glBufferData(GL_SHADER_STORAGE_BUFFER, buffers[i].data.length, at<uint8_t>(buffers[i].data.offset, buffers[i].data.length), GL_STATIC_DRAW);
            c.buffers.push_back(b);
        }
        glBindBuffer(GL_SHADER_STORAGE_BUFFER, prevStorage);

        GLint prevUnit = 0;
        glGetIntegerv(GL_ACTIVE_TEXTURE, &prevUnit);
        const auto* textures = at<cava::STexture>(s.texturesAt, s.textures);
        for (uint32_t i = 0; textures && i < s.textures; i++) {
            const auto& t = textures[i];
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
        c.scratch.resize(s.heights.bars);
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

    void drawBars(const PHLMONITOR& m) {
        auto&       c = g_client;
        const auto& s = c.setup;
        if (!c.built) {
            c.built = true;
            if (!build()) {
                retire();
                c.built = true; // a setup that does not build is not tried every frame
                Log::logger->log(Log::ERR, "[cavawall] the scene did not build; cavawall draws on its own surface");
                // Not mid-frame: the close damages and removes event sources
                wl_event_loop_add_idle(
                    g_pCompositor->m_wlEventLoop,
                    [](void* generation) {
                        if (reinterpret_cast<uintptr_t>(generation) == g_generation && g_client.socket >= 0)
                            disconnect();
                    },
                    reinterpret_cast<void*>(g_generation)); // NOLINT(performance-no-int-to-ptr): a number, never dereferenced
                return;
            }
        }
        if (!c.program)
            return;
        // The newest heights: the slot whose number is in `sequence`
        const auto* seq = at<std::atomic<uint64_t>>(s.heights.sequence);
        if (!seq)
            return;
        const uint64_t newest = seq->load(std::memory_order_acquire);
        const auto*    slot   = at<uint16_t>(s.heights.offset + (newest % s.heights.slots) * s.heights.bars * sizeof(uint16_t), s.heights.bars);
        if (!slot)
            return;
        std::memcpy(c.scratch.data(), slot, s.heights.bars * sizeof(uint16_t));

        GLint prev[16] = {};
        GLint viewport[4], scissor[4];
        glGetIntegerv(GL_CURRENT_PROGRAM, &prev[0]);
        glGetIntegerv(GL_VERTEX_ARRAY_BINDING, &prev[1]);
        glGetIntegerv(GL_ARRAY_BUFFER_BINDING, &prev[2]);
        glGetIntegerv(GL_ACTIVE_TEXTURE, &prev[3]);
        glGetIntegerv(GL_BLEND_SRC_RGB, &prev[4]);
        glGetIntegerv(GL_BLEND_DST_RGB, &prev[5]);
        glGetIntegerv(GL_BLEND_SRC_ALPHA, &prev[6]);
        glGetIntegerv(GL_BLEND_DST_ALPHA, &prev[7]);
        const GLboolean blend = glIsEnabled(GL_BLEND), scissored = glIsEnabled(GL_SCISSOR_TEST);
        glGetIntegerv(GL_VIEWPORT, viewport);
        glGetIntegerv(GL_SCISSOR_BOX, scissor);

        // The framebuffer is the monitor in pixels, row 0 at the top
        const auto px = [&](double v) { return int(std::lround(v * m->m_scale)); };
        const int  x = px(s.x), y = px(s.y), w = px(s.x + s.w) - x, h = px(s.y + s.h) - y;
        glViewport(x, y, w, h);
        glEnable(GL_SCISSOR_TEST);
        glScissor(x, y, w, h);
        glEnable(GL_BLEND);
        glBlendFuncSeparate(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA, GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
        glUseProgram(c.program);
        if (c.flip >= 0)
            glUniform1f(c.flip, -1.F);
        // Surface pixels count up from its bottom left at its own scale
        if (c.fragMap >= 0)
            glUniform4f(c.fragMap, float(x), float(y + h), float(1.0 / m->m_scale), float(-1.0 / m->m_scale));
        glBindVertexArray(c.vao);
        glBindBuffer(GL_ARRAY_BUFFER, c.heights);
        glBufferSubData(GL_ARRAY_BUFFER, 0, s.heights.bars * sizeof(uint16_t), c.scratch.data());
        const auto* buffers = at<cava::SBuffer>(s.buffersAt, s.buffers);
        for (size_t i = 0; buffers && i < c.buffers.size(); i++)
            glBindBufferBase(GL_SHADER_STORAGE_BUFFER, buffers[i].binding, c.buffers[i]);
        const auto* textures = at<cava::STexture>(s.texturesAt, s.textures);
        std::vector<GLint> prevTex(c.textures.size());
        for (size_t i = 0; textures && i < c.textures.size(); i++) {
            glActiveTexture(GL_TEXTURE0 + textures[i].unit);
            glGetIntegerv(GL_TEXTURE_BINDING_2D, &prevTex[i]);
            glBindTexture(GL_TEXTURE_2D, c.textures[i]);
        }
        glDrawArraysInstanced(GL_TRIANGLE_STRIP, 0, 4, s.heights.bars);
        for (size_t i = 0; textures && i < c.textures.size(); i++) {
            glActiveTexture(GL_TEXTURE0 + textures[i].unit);
            glBindTexture(GL_TEXTURE_2D, prevTex[i]);
        }

        glUseProgram(prev[0]);
        glBindVertexArray(prev[1]);
        glBindBuffer(GL_ARRAY_BUFFER, prev[2]);
        glActiveTexture(prev[3]);
        glBlendFuncSeparate(prev[4], prev[5], prev[6], prev[7]);
        if (!blend)
            glDisable(GL_BLEND);
        if (!scissored)
            glDisable(GL_SCISSOR_TEST);
        glScissor(scissor[0], scissor[1], scissor[2], scissor[3]);
        glViewport(viewport[0], viewport[1], viewport[2], viewport[3]);
    }

    class CCavaPass : public IPassElement {
      public:
        explicit CCavaPass(const PHLMONITOR& m) : m_monitor(m) {}
        ~CCavaPass() override = default;

        std::vector<UP<IPassElement>> draw(Render::CRenderContext&) override {
            sweep();
            if (const auto m = m_monitor.lock())
                drawBars(m);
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

    void onSetup(const uint8_t* msg, size_t len, const std::vector<int>& fds) {
        auto& c = g_client;
        if (len < 1 + sizeof(cava::SSetup) || fds.size() < 2) {
            for (const int fd : fds)
                close(fd);
            return;
        }
        damage();
        retire();
        if (c.framesSource)
            wl_event_source_remove(c.framesSource);
        if (c.frames >= 0)
            close(c.frames);
        if (c.shm)
            munmap(const_cast<uint8_t*>(c.shm), c.shmSize);
        c.shm = nullptr;
        std::memcpy(&c.setup, msg + 1, sizeof(cava::SSetup));
        struct stat st    = {};
        const bool  sized = fstat(fds[0], &st) == 0 && st.st_size > 0;
        const void* map   = sized ? mmap(nullptr, st.st_size, PROT_READ, MAP_SHARED, fds[0], 0) : MAP_FAILED;
        close(fds[0]);
        c.frames = fds[1];
        for (size_t i = 2; i < fds.size(); i++)
            close(fds[i]);
        if (map != MAP_FAILED) {
            c.shm     = static_cast<const uint8_t*>(map);
            c.shmSize = st.st_size;
        }
        if (map == MAP_FAILED || c.setup.version != cava::VERSION || !sane(c.setup)) {
            Log::logger->log(Log::ERR,
                             std::format("[cavawall] setup refused: version {}, unmapped memory or a part outside it; cavawall draws on its own surface", c.setup.version));
            // Closing is how cavawall hears no: it goes back to its surface
            disconnect();
            return;
        }
        c.monitor = text(c.setup.monitor);
        c.hidden  = false;
        c.framesSource = wl_event_loop_add_fd(g_pCompositor->m_wlEventLoop, c.frames, WL_EVENT_READABLE, onFrame, nullptr);
        damage();
    }

    int onClient(int fd, uint32_t mask, void*) {
        if (mask & (WL_EVENT_HANGUP | WL_EVENT_ERROR)) {
            disconnect();
            return 0;
        }
        uint8_t       buf[512];
        char          control[CMSG_SPACE(sizeof(int) * 8)] = {};
        iovec         iov = {.iov_base = buf, .iov_len = sizeof buf};
        msghdr        msg = {};
        msg.msg_iov        = &iov;
        msg.msg_iovlen     = 1;
        msg.msg_control    = control;
        msg.msg_controllen = sizeof control;
        const ssize_t n    = recvmsg(fd, &msg, MSG_CMSG_CLOEXEC);
        if (n <= 0) {
            disconnect();
            return 0;
        }
        std::vector<int> fds;
        for (cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c))
            if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS)
                for (size_t i = 0; i < (c->cmsg_len - CMSG_LEN(0)) / sizeof(int); i++)
                    fds.push_back(reinterpret_cast<int*>(CMSG_DATA(c))[i]);
        switch (buf[0]) {
            case cava::MSG_SETUP: onSetup(buf, n, fds); break;
            case cava::MSG_HIDE:
                g_client.hidden = true;
                damage();
                break;
            default:
                for (const int f : fds)
                    close(f);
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
        g_generation++;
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
        if (e.stage != RENDER_POST_WALLPAPER || !e.context || !g_client.shm || g_client.hidden || !e.monitor || e.monitor->m_name != g_client.monitor)
            return;
        Render::IHyprRenderer::addPassElement(e.context->get(), makeUnique<CCavaPass>(e.monitor));
    });

    return {.name = "cavawall", .description = "Draws cavawall's bars inside the compositor's own frame", .author = "cavawall", .version = "0.1"};
}

APICALL EXPORT void PLUGIN_EXIT() {
    g_render.reset();
    if (g_client.socket >= 0)
        disconnect();
    if (g_listenSource)
        wl_event_source_remove(g_listenSource);
    if (g_listen >= 0)
        close(g_listen);
    unlink(g_path.c_str());
}
