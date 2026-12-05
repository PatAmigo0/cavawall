# The Hyprland plugin: `make`, then `hyprctl plugin load $(pwd)/cavawall.so`,
# or through hyprpm with hyprpm.toml
CXXFLAGS ?= -O2
all: cavawall.so

cavawall.so: cavawall.cpp protocol.hpp
	$(CXX) -shared -fPIC --no-gnu-unique -std=c++2c $(CXXFLAGS) cavawall.cpp -o $@ `pkg-config --cflags pixman-1 libdrm hyprland`

clean:
	rm -f cavawall.so
