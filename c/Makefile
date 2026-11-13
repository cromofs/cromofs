# VFFS C port. Plain C99 (no compiler extensions) plus POSIX.
#
#   make            build build/libvffs.a
#   make check      unit tests, and the smoke example against the C port
#   make asan       unit tests, workload, crash recovery and corrupt images
#                   under AddressSanitizer + UndefinedBehaviorSanitizer
#   make diff       differential test against the Rust library (needs cargo):
#                   byte-identical images and clips, incl. after power cuts

CC      ?= cc
AR      ?= ar
CFLAGS  ?= -O2 -g
WARN    := -std=c99 -pedantic-errors -Wall -Wextra -Werror -Wshadow -Wstrict-prototypes \
           -Wmissing-prototypes -Wconversion -Wno-sign-conversion
INC     := -I../crates/vffs-capi/include -Isrc
LIBS    := -lpthread -lm

SRC     := src/util.c src/format.c src/dev.c src/volume.c src/writer.c src/reader.c \
           src/index.c src/mp4.c src/clip.c src/api.c
OBJ     := $(SRC:src/%.c=build/%.o)

all: build/libvffs.a

build/%.o: src/%.c src/vffs_int.h ../crates/vffs-capi/include/vffs.h
	@mkdir -p build
	$(CC) $(WARN) $(CFLAGS) $(INC) -c $< -o $@

build/libvffs.a: $(OBJ)
	$(AR) rcs $@ $^

TOOL    = $(CC) -std=c99 -O2 -g -I../crates/vffs-capi/include -Isrc -Itests

build/unit: tests/unit.c build/libvffs.a
	$(TOOL) $(WARN) $< build/libvffs.a $(LIBS) -o $@

build/smoke: ../crates/vffs-capi/examples/smoke.c build/libvffs.a
	$(TOOL) $< build/libvffs.a $(LIBS) -o $@

build/work: tests/work.c tests/workload.h build/libvffs.a
	$(TOOL) $< build/libvffs.a $(LIBS) -o $@

build/crashgen: tests/crashgen.c tests/sim.h tests/workload.h build/libvffs.a
	$(TOOL) $< build/libvffs.a $(LIBS) -o $@

build/mangle: tests/mangle.c build/libvffs.a
	$(TOOL) $< build/libvffs.a $(LIBS) -o $@

check: build/unit build/smoke build/work
	./build/unit
	rm -f build/smoke.img && truncate -s 64m build/smoke.img
	./build/work mkfs build/smoke.img 1024 3
	./build/smoke build/smoke.img build/smoke.mp4

diff: build/libvffs.a
	sh tests/diff.sh $(SEEDS) $(STEPS)

# Sanitized build of everything, in build/asan.
SAN     := -fsanitize=address,undefined -fno-sanitize-recover=all -fno-omit-frame-pointer
ASAN_OBJ := $(SRC:src/%.c=build/asan/%.o)

build/asan/%.o: src/%.c src/vffs_int.h ../crates/vffs-capi/include/vffs.h
	@mkdir -p build/asan
	$(CC) $(WARN) -O1 -g $(SAN) $(INC) -c $< -o $@

build/asan/%: tests/%.c $(ASAN_OBJ) tests/workload.h tests/sim.h
	$(CC) -std=c99 -O1 -g $(SAN) $(INC) -Itests $< $(ASAN_OBJ) $(LIBS) -o $@

asan: build/asan/unit build/asan/work build/asan/crashgen build/mangle
	sh tests/asan.sh

clean:
	rm -rf build

.PHONY: all clean check diff asan
