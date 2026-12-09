# Makefile for vDSO libc test
# 
# Requires musl-gcc (or gcc with -static and proper sysroot)
# 
# Usage:
#   make                    # Build with freestanding gcc
#   make help-qemu          # Print QEMU testing instructions
#   make clean              # Clean build artifacts

CC = gcc
CFLAGS = -static -nostdlib -nostartfiles -ffreestanding -Os -Wall -Wextra
LDFLAGS = -T vdso_test.ld
TARGET = vdso_libc_test
SRC = vdso_libc.c vdso_libc_test.c

all: $(TARGET)

$(TARGET): $(SRC) vdso_libc.h
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ $^

help-qemu: $(TARGET)
	@echo "To test in QEMU:"
	@echo "  1. Copy $(TARGET) to ramdisk/initrd"
	@echo "  2. Boot kernel with initrd containing $(TARGET) as /bin/init"
	@echo "  3. Or run manually in QEMU shell: ./$(TARGET)"

clean:
	rm -f $(TARGET)

.PHONY: all help-qemu clean