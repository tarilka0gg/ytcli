# yt-gpu: optional, for yt on Linux with an Intel (or AMD) GPU. `make install`
# puts it beside yt.
PREFIX = $(HOME)/.local
CFLAGS = -O2 -Wall
PKGS = vulkan libavformat libavfilter libavcodec libavutil

yt-gpu: yt-gpu.c letters.inc
	$(CC) $(CFLAGS) `pkg-config --cflags $(PKGS)` -o $@ yt-gpu.c `pkg-config --libs $(PKGS)` -lm

# (kept in the repository: only a change of the shader needs glslc)
letters.inc: letters.comp
	glslc -O --target-env=vulkan1.2 -mfmt=c -o $@ letters.comp

install: yt-gpu
	install -Dm755 yt-gpu $(DESTDIR)$(PREFIX)/bin/yt-gpu

clean:
	rm -f yt-gpu

.PHONY: install clean
