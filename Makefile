# StarryOS build entry point for the OS kernel competition.
#
# The evaluation system executes `make all` in the project root and expects the
# ELF kernels `kernel-rv` and `kernel-la` to be produced.  Everything is built
# from vendored sources, so no network access is required.
#
# Useful targets:
#   make all      build both kernels (default)
#   make rv       build only kernel-rv
#   make la       build only kernel-la
#   make check    clippy for both archs (same env as the build)
#   make clean    remove build artifacts
#   make run-rv   boot kernel-rv with the riscv64 test image (for local testing)
#   make run-la   boot kernel-la with the loongarch64 test image (for local testing)

.DEFAULT_GOAL := all

# Rust nightly toolchain used by this repository.  Override with
# `make TOOLCHAIN=...` if the evaluation image provides a different one.
TOOLCHAIN ?= nightly-2025-05-20
export RUSTUP_TOOLCHAIN := $(TOOLCHAIN)

# Cross compilers used to build the lwext4 C sources.
export PATH := /opt/riscv64-linux-musl-cross/bin:/opt/loongarch64-linux-musl-cross/bin:$(PATH)

CARGO ?= cargo
TARGET_DIR ?= target

# Optional bounded loop translation for uniprocessor guests.
DBO ?= 0
ifeq ($(DBO),1)
DBO_FEATURE := ,dbo
endif

# Experimental UP LoongArch walk cache. Use make LA_WALK_CACHE=1 la-profile
# to cross-check every hit, or make LA_WALK_CACHE=1 la for release timings.
LA_WALK_CACHE ?= 0
ifeq ($(LA_WALK_CACHE),1)
LA_WALK_FEATURE := ,la-walk-cache
endif

# Let LLVM inline across the I/O and scheduling layers during full LTO.
LTO_INLINE := -C llvm-args=-inline-threshold=600

# Allow the linker to replace in-range AUIPC/JALR pairs with direct jumps.
RV_RELAX := -C target-feature=+relax -C link-arg=--relax
RV_TARGET := riscv64gc-unknown-none-elf
LA_TARGET := loongarch64-unknown-none-softfloat

RV_CONFIG := configs/riscv64-qemu-virt.toml
LA_CONFIG := configs/loongarch64-qemu-virt.toml

RV_PLATFORM := riscv64-qemu-virt
LA_PLATFORM := loongarch64-qemu-virt

RV_ELF := $(TARGET_DIR)/$(RV_TARGET)/release/starryos
LA_ELF := $(TARGET_DIR)/$(LA_TARGET)/release/starryos

MKPHYSELF := $(TARGET_DIR)/mkphyself
CARGO_CONFIG := .cargo/config.toml

COMMON_ENV := \
	AX_LOG=error \
	AX_IP=10.0.2.15 \
	AX_GW=10.0.2.2 \
	AX_MODE=release

.PHONY: all rv la rv-profile la-profile prepare clean run-rv run-la kernel-rv kernel-la check check-rv check-la

all: rv la

kernel-rv: rv
kernel-la: la

# Verification runs for make all (including the default goal). Individual
# development targets keep working while vendored code is being edited.
.PHONY: vendor-snapshot verify-vendor
vendor-snapshot:
	@python3 scripts/vendor_recovery.py snapshot

verify-vendor:
	@python3 scripts/vendor_recovery.py verify

ifneq ($(filter all,$(or $(MAKECMDGOALS),all)),)
prepare: verify-vendor
endif

# The submission process drops hidden files/directories, so `.cargo/config.toml`
# and the `.cargo-checksum.json` files of the vendored crates are recreated here
# from their visible copies.
prepare:
	@mkdir -p .cargo
	@cp -f config.toml.temp .cargo/config.toml
	@find vendor -type f -name cargo-checksum.json -exec sh -c \
		 'for f; do cp -f "$$f" "$$(dirname "$$f")/.cargo-checksum.json"; done' sh {} +

# Convert the high-half linked kernel image into an ELF that QEMU can load at
# its physical address.
$(MKPHYSELF): scripts/mkphyself.rs
	@mkdir -p $(TARGET_DIR)
	@rustc --edition 2021 -O $< -o $@

rv: prepare $(MKPHYSELF)
	@echo "==> Building kernel-rv ($(RV_TARGET))"
	@AX_CONFIG_PATH=$(CURDIR)/$(RV_CONFIG) \
	 AX_ARCH=riscv64 \
	 AX_PLATFORM=$(RV_PLATFORM) \
	 AX_TARGET=$(RV_TARGET) \
	 $(COMMON_ENV) \
	 RUSTFLAGS="$(LTO_INLINE) $(RV_RELAX) -C link-arg=-T$(CURDIR)/$(TARGET_DIR)/$(RV_TARGET)/release/linker_$(RV_PLATFORM).lds -C link-arg=-no-pie -C link-arg=-znostart-stop-gc" \
	 $(CARGO) build --release --offline --target $(RV_TARGET) --target-dir $(TARGET_DIR) \
		--features "release-log-error,qemu,axfeat/bus-mmio$(DBO_FEATURE)"
	@$(MKPHYSELF) $(RV_ELF) kernel-rv 0xffff_ffc0_0000_0000 0x8020_0000
	@echo "==> kernel-rv is ready"

la: prepare $(MKPHYSELF)
	@echo "==> Building kernel-la ($(LA_TARGET))"
	@AX_CONFIG_PATH=$(CURDIR)/$(LA_CONFIG) \
	 AX_ARCH=loongarch64 \
	 AX_PLATFORM=$(LA_PLATFORM) \
	 AX_TARGET=$(LA_TARGET) \
	 $(COMMON_ENV) \
	 RUSTFLAGS="$(LTO_INLINE) -C link-arg=-T$(CURDIR)/$(TARGET_DIR)/$(LA_TARGET)/release/linker_$(LA_PLATFORM).lds -C link-arg=-no-pie -C link-arg=-znostart-stop-gc" \
	 $(CARGO) build --release --offline --target $(LA_TARGET) --target-dir $(TARGET_DIR) \
		--features "release-log-error,qemu$(LA_WALK_FEATURE)$(DBO_FEATURE)"
	@$(MKPHYSELF) $(LA_ELF) kernel-la 0xffff_8000_0000_0000 0x0020_0040
	@echo "==> kernel-la is ready"

rv-profile: prepare $(MKPHYSELF)
	@echo "==> Building kernel-rv-profile ($(RV_TARGET))"
	@AX_CONFIG_PATH=$(CURDIR)/$(RV_CONFIG) \
	 AX_ARCH=riscv64 \
	 AX_PLATFORM=$(RV_PLATFORM) \
	 AX_TARGET=$(RV_TARGET) \
	 $(COMMON_ENV) \
	 RUSTFLAGS="$(LTO_INLINE) $(RV_RELAX) -C link-arg=-T$(CURDIR)/$(TARGET_DIR)/$(RV_TARGET)/release/linker_$(RV_PLATFORM).lds -C link-arg=-no-pie -C link-arg=-znostart-stop-gc" \
	 $(CARGO) build --release --offline --target $(RV_TARGET) --target-dir $(TARGET_DIR) \
		--features "release-log-error,qemu,axfeat/bus-mmio,profile"
	@$(MKPHYSELF) $(RV_ELF) kernel-rv-profile 0xffff_ffc0_0000_0000 0x8020_0000
	@echo "==> kernel-rv-profile is ready"

la-profile: prepare $(MKPHYSELF)
	@echo "==> Building kernel-la-profile ($(LA_TARGET))"
	@AX_CONFIG_PATH=$(CURDIR)/$(LA_CONFIG) \
	 AX_ARCH=loongarch64 \
	 AX_PLATFORM=$(LA_PLATFORM) \
	 AX_TARGET=$(LA_TARGET) \
	 $(COMMON_ENV) \
	 RUSTFLAGS="$(LTO_INLINE) -C link-arg=-T$(CURDIR)/$(TARGET_DIR)/$(LA_TARGET)/release/linker_$(LA_PLATFORM).lds -C link-arg=-no-pie -C link-arg=-znostart-stop-gc" \
	 $(CARGO) build --release --offline --target $(LA_TARGET) --target-dir $(TARGET_DIR) \
		--features "release-log-error,qemu,profile$(LA_WALK_FEATURE)"
	@$(MKPHYSELF) $(LA_ELF) kernel-la-profile 0xffff_8000_0000_0000 0x0020_0040
	@echo "==> kernel-la-profile is ready"

# Lint with the same environment as the real build.  axconfig reads
# AX_CONFIG_PATH at compile time (vendored axconfig_macros falls back to a
# non-existent axconfig.toml), so a bare `cargo clippy` aborts -- even though
# `make rv` succeeds.
# `-A clippy::uninlined_format_args` is intentional: the kernel still writes
# `warn!("... {:?}", x)` instead of `warn!("... {x:?}")` in ~16 log macros, so
# the style lint fires on every build. It is a pure formatting lint with no
# behavioural meaning; re-enable it (drop the -A) once those call sites are
# inlined -- see ../clippy-inline-format.patch.
CLIPPY_ARGS ?= -- -D warnings -A unused -A clippy::uninlined_format_args

check-rv: prepare
	@AX_CONFIG_PATH=$(CURDIR)/$(RV_CONFIG) \
	 AX_ARCH=riscv64 \
	 AX_PLATFORM=$(RV_PLATFORM) \
	 AX_TARGET=$(RV_TARGET) \
	 $(COMMON_ENV) \
	 $(CARGO) clippy --offline --target $(RV_TARGET) --target-dir $(TARGET_DIR) \
		--features "release-log-error,qemu,axfeat/bus-mmio$(DBO_FEATURE)" $(CLIPPY_ARGS)

check-la: prepare
	@AX_CONFIG_PATH=$(CURDIR)/$(LA_CONFIG) \
	 AX_ARCH=loongarch64 \
	 AX_PLATFORM=$(LA_PLATFORM) \
	 AX_TARGET=$(LA_TARGET) \
	 $(COMMON_ENV) \
	 $(CARGO) clippy --offline --target $(LA_TARGET) --target-dir $(TARGET_DIR) \
		--features "release-log-error,qemu$(LA_WALK_FEATURE)$(DBO_FEATURE)" $(CLIPPY_ARGS)

check: check-rv check-la

# Local testing helpers.  The test images are not part of the submission.
run-rv: kernel-rv
	@qemu-system-riscv64 -machine virt -kernel kernel-rv -m 1G -nographic -smp 1 \
		-bios default -drive file=sdcard-rv.img,if=none,format=raw,id=x0 \
		-device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot \
		-device virtio-net-device,netdev=net -netdev user,id=net \
		-icount shift=3,align=off,sleep=off -rtc base=utc,clock=vm

run-la: kernel-la
	@qemu-system-loongarch64 -kernel kernel-la -m 1G -nographic -smp 1 \
		-drive file=sdcard-la.img,if=none,format=raw,id=x0 \
		-device virtio-blk-pci,drive=x0 -no-reboot \
		-device virtio-net-pci,netdev=net0 -netdev user,id=net0 \
		-icount shift=3,align=off,sleep=off -rtc base=utc,clock=vm

clean:
	@rm -rf kernel-rv kernel-la $(TARGET_DIR) .cargo
