# The Hyprland plugin: `make`, then `hyprctl plugin load $(pwd)/cavawall.so`,
# or through hyprpm with hyprpm.toml. `make lint` runs clang-tidy with the
# checks in .clang-tidy; `make compile_flags.txt` points clangd at Hyprland
CXXFLAGS ?= -O2
DEPS = pixman-1 libdrm hyprland
all: cavawall.so

cavawall.so: cavawall.cpp protocol.hpp
	$(CXX) -shared -fPIC --no-gnu-unique -std=c++2c $(CXXFLAGS) cavawall.cpp -o $@ `pkg-config --cflags $(DEPS)`

# Hyprland's headers as system headers: only this plugin's code is checked
lint:
	clang-tidy --quiet cavawall.cpp -- -std=c++2c `pkg-config --cflags-only-other $(DEPS)` `pkg-config --cflags-only-I $(DEPS) | sed 's/-I/-isystem /g'`

# Paths on this machine, so it is not tracked
compile_flags.txt:
	{ echo -std=c++2c; pkg-config --cflags $(DEPS) | tr ' ' '\n' | sed '/^$$/d'; } > $@

clean:
	rm -f cavawall.so compile_flags.txt

.PHONY: all lint clean
