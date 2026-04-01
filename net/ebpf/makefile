# Makefile для компиляции eBPF программы
CLANG = clang
BPFTOOL = bpftool
CFLAGS = -O2 -g -target bpf -I/usr/include/x86_64-linux-gnu
IFACE = wlan0

all: xdp tc

xdp: filter-xdp.c
	$(CLANG) $(CFLAGS) -c $< -o filter-xdp.o

tc: filter-tc.c
	$(CLANG) $(CFLAGS) -c $< -o filter-tc.o

clean:
	rm -f filter*.o

.PHONY: clean all
