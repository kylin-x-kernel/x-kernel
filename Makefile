# SPDX-License-Identifier: Apache-2.0
#
# This Makefile is a thin wrapper around `xkmake` (see xtask/xkmake). Every
# target below delegates to a single Rust binary that reads `.config` (via
# xconfig) as the source of truth for platform, arch, cargo features, etc.
#
# Available make variables (all optional):
#
# * General:
#     - TARGET_DIR          Artifact / cargo output directory
#     - UNITTEST            Build the unittest entry and run it under QEMU (y/n)
#     - UNITTEST_CRATE      Limit unittest to crate(s), comma-separated
#     - DYLINT_DRIVER_PATH  Directory for the Dylint driver cache
#     - FACTS_OUT           `make dylint` also exports code facts and packs them
#                           into this directory (see tools/lints/README.md)
#     - FACTS_DEPS          With FACTS_OUT, export dependency crates too (y/n)
#
# * QEMU / runtime — `make run`, `make justrun`, `make debug`:
#     - DISK_IMG            virtio-blk backing disk image (see RAMDISK_IMG below)
#     - NET / BLK / VSOCK   Enable virtio-net / virtio-blk / vhost-vsock (y/n)
#     - ACCEL               Enable KVM (linux) / HVF (macOS) acceleration for
#                           non-VMM kernels (y/n; default: n on macOS, y
#                           elsewhere). KFEAT_VMM=y forces QEMU TCG because CI
#                           hosts normally do not support nested virtualization.
#     - GRAPHIC             Enable graphical output + virtio-gpu (y/n). A
#                           graphical run also gets a display backend and the
#                           virtio keyboard/mouse devices unless QEMU_ARGS
#                           already overrides them.
#     - GPU_XRES/GPU_YRES   Resolution advertised by virtio-gpu (default: 1920x1080)
#     - UEFI                Boot x86_64 via OVMF `.uefi.img` instead of LinuxBoot (y/n)
#     - MEM                 Guest memory size (default 1g)
#     - SMP                 Number of vCPUs (default: configured NR_CPUS)
#     - HOSTFWD_PORT        Preferred host port forwarded to guest :5555 (default 61005;
#                           when busy, candidates 10 ports apart up to 62005 are tried)
#     - VSOCK_CID           Preferred guest CID for vhost-vsock (default 103; must be >= 3;
#                           when busy, the next free CID up to 203 is picked)
#     - QEMU_ARGS           Extra QEMU args, appended verbatim after `--`
#     - LOG                 Kernel command-line log level for `make run` /
#                           `make justrun` / `make debug`; shorthand for
#                           `QEMU_ARGS="-append loglevel=<LOG>"`, e.g.
#                           `make run LOG=4` (0-5 in off/error/warn/info/
#                           debug/trace order, or a level name). Takes effect
#                           at boot without a rebuild; ignored on the UEFI
#                           boot path. (Note: `make symbolize LOG=<file>`
#                           reuses this variable as the panic log file path.)
#     - XKMAKE_ARGS         Extra flags forwarded to every xkmake invocation
#
# * Test harness — `make ci-test`:
#     - CI_TEST_DIR         Where to clone the Starry test harness
#     - CI_TEST_REPO        Harness Git URL
#     - CI_TEST_BRANCH      Harness branch
#     - CI_TEST_ARCH        Limit to one arch (e.g. aarch64)
#     - CI_TEST_CASES       Limit to specific test cases
#     - CI_TEST_JOBS        Parallel harness jobs
#
# * RAM disk (embedded into the kernel when KFEAT_DRIVER_RAMDISK_STATIC=y;
#   distinct from DISK_IMG, the virtio-blk backing file):
#     - RAMDISK_IMG         Path to the embedded ramdisk image
#     - RAMDISK_IMG_SIZE    Ramdisk size in MiB
#     - RAMDISK_IMG_FS      Ramdisk filesystem: ext4 | fat
#     - RAMDISK_ROOTFS      Source image to inject a minimal /bin/sh + musl
#                           runtime from (default DISK_IMG; empty = empty ramdisk)
#
# * Root filesystem download (`make rootfs`):
#     - ROOTFS_URL          Base URL for prebuilt rootfs images
#     - ROOTFS_VARIANT      Rootfs variant (default debian-openrc;
#                           also supports alpine-busybox, debian-busybox,
#                           and debian-systemd)
#
# * xreview intent kit — `make intent <<'EOF' … EOF`, `make intent-show`
#   (scripts/xreview.py; docs/ai/skills/pr-ci-review/SKILL.md, "Intent kit"):
#     - REASON              Why the task changed, for a revision

.DEFAULT_GOAL := build

HOST_TARGET := $(shell rustc -vV | sed -n 's/^host: //p')
TARGET_DIR ?= $(CURDIR)/target
XKMAKE_TARGET_DIR ?= $(TARGET_DIR)/tools/xkmake
XCONFIG_TARGET_DIR ?= $(TARGET_DIR)/tools/xconfig
UAPP_TARGET_DIR ?= $(TARGET_DIR)/tools/uapp
XTASK_TARGET_DIR ?= $(CURDIR)/xtask/target

XKMAKE := env \
	CARGO_BUILD_TARGET=$(HOST_TARGET) \
	RUSTFLAGS= \
	CARGO_ENCODED_RUSTFLAGS= \
	cargo run \
		--target-dir $(XKMAKE_TARGET_DIR) \
		--manifest-path xtask/Cargo.toml \
		-p xkmake --
XCONFIG := env \
	CARGO_BUILD_TARGET=$(HOST_TARGET) \
	RUSTFLAGS= \
	CARGO_ENCODED_RUSTFLAGS= \
	cargo run \
		--target-dir $(XCONFIG_TARGET_DIR) \
		--manifest-path xtask/Cargo.toml \
		-p xconfig --bin xconf --
UAPP_TOOL := env \
	CARGO_BUILD_TARGET=$(HOST_TARGET) \
	RUSTFLAGS= \
	CARGO_ENCODED_RUSTFLAGS= \
	cargo run \
		--target-dir $(UAPP_TARGET_DIR) \
		--manifest-path xtask/Cargo.toml \
		-p uapp --

# QEMU virtio-blk backing file. Distinct from RAMDISK_IMG (embedded into the
# kernel at build time when KFEAT_DRIVER_RAMDISK_STATIC=y).
DISK_IMG ?= $(CURDIR)/disk.img
RAMDISK_IMG ?= $(CURDIR)/ramdisk.img
RAMDISK_IMG_SIZE ?= 8
RAMDISK_IMG_FS ?= ext4
RAMDISK_ROOTFS ?= $(DISK_IMG)
# Extra host files baked into the ramdisk, as space-separated "hostpath:/guest/path"
# pairs. Used to carry test programs onto a board whose kernel has no storage
# driver yet: make ramdisk_img RAMDISK_EXTRA="/path/dmatest:/usr/bin/dmatest"
RAMDISK_EXTRA ?=
ROOTFS_URL ?= https://gitee.com/openkylin/x-kernel-image/releases/download/rootfs
ROOTFS_VARIANT ?= debian-openrc

UNITTEST ?= n
UNITTEST_CRATE ?=
NET ?= y
BLK ?= y
VSOCK ?= y
# HVF acceleration on macOS is often unstable, so it's disabled by default.
ifeq ($(shell uname -s),Darwin)
ACCEL ?= n
else
ACCEL ?= y
endif
UEFI ?= n
GRAPHIC ?= n
GPU_XRES ?= 1920
GPU_YRES ?= 1080
MEM ?=
SMP ?=
QEMU_ARGS ?=

# A graphical run needs a display backend and the virtio input devices the
# compositor reads. Both are part of the `--graphic` contract, so GRAPHIC=y is
# enough; an explicit -display/-device in QEMU_ARGS still wins.
ifeq ($(filter y,$(GRAPHIC)),y)
ifeq ($(findstring -display,$(QEMU_ARGS)),)
override QEMU_ARGS += -display gtk,gl=on,zoom-to-fit=on
endif
ifeq ($(findstring -device virtio-keyboard,$(QEMU_ARGS)),)
override QEMU_ARGS += -device virtio-keyboard-pci
endif
ifeq ($(findstring -device virtio-mouse,$(QEMU_ARGS)),)
override QEMU_ARGS += -device virtio-mouse-pci
endif
endif

UAPPS ?= all
UAPP_DIR ?= $(CURDIR)/uapps
UAPP_AUTOSTART_TARGET ?= /etc/profile.d/99-autostart.sh

OBJDUMP ?= rust-objdump -d --print-imm-hex --x86-asm-syntax=intel
GDB ?= gdb

# Starry test harness (make ci-test)
CI_TEST_DIR ?= $(CURDIR)/ci-test
CI_TEST_REPO ?= https://gitee.com/openkylin/starry-test-harness
CI_TEST_BRANCH ?= master
CI_TEST_ARCH ?=
CI_TEST_CASES ?=
CI_TEST_JOBS ?=

XKMAKE_BUILD_ARGS := \
	--target-dir "$(TARGET_DIR)" \
	$(if $(filter y,$(UNITTEST)),--unittest) \
	$(if $(and $(filter y,$(UNITTEST)),$(strip $(UNITTEST_CRATE))),--unittest-crate "$(UNITTEST_CRATE)")
XKMAKE_RUN_ARGS := \
	--disk-image "$(DISK_IMG)" \
	$(if $(strip $(HOSTFWD_PORT)),--hostfwd-port "$(HOSTFWD_PORT)") \
	$(if $(strip $(VSOCK_CID)),--vsock-cid "$(VSOCK_CID)") \
	$(if $(filter y,$(UEFI)),--boot uefi) \
	$(if $(strip $(OVMF_CODE)),--ovmf-code "$(OVMF_CODE)") \
	$(if $(strip $(OVMF_VARS_TEMPLATE)),--ovmf-vars-template "$(OVMF_VARS_TEMPLATE)") \
	$(if $(filter n,$(NET)),--no-net) \
	$(if $(filter n,$(BLK)),--no-block) \
	$(if $(filter n,$(VSOCK)),--no-vsock) \
	$(if $(filter n,$(ACCEL)),--no-accel) \
	$(if $(filter y,$(GRAPHIC)),--graphic) \
	$(if $(strip $(GPU_XRES)),--gpu-xres "$(GPU_XRES)") \
	$(if $(strip $(GPU_YRES)),--gpu-yres "$(GPU_YRES)") \
	$(if $(strip $(MEM)),--memory "$(MEM)") \
	$(if $(strip $(SMP)),--smp "$(SMP)")

# core.hooksPath is shared by every worktree of a clone. A relative path makes
# each worktree run the hooks of its own checkout; an absolute one pins all of
# them to whichever checkout set it. Older versions of this bootstrap wrote
# <worktree>/.githooks; such a value (a worktree of this clone, or a directory
# that no longer has a pre-commit) moves to the relative form. Any other hooks
# directory with a pre-commit is the developer's and stays.
_HOOKS_BOOTSTRAP := $(shell \
	top=$$(git rev-parse --show-toplevel 2>/dev/null); \
	if [ -n "$$top" ] && [ -x "$$top/.githooks/pre-commit" ]; then \
		cur=$$(git config --type=path --get core.hooksPath 2>/dev/null); \
		case "$$cur" in \
		(.githooks) ;; \
		(*/.githooks) \
			ours=$$(cd "$$(git rev-parse --git-common-dir)" 2>/dev/null && pwd -P); \
			theirs=$$(cd "$${cur%/.githooks}" 2>/dev/null && \
				g=$$(git rev-parse --git-common-dir 2>/dev/null) && cd "$$g" && pwd -P); \
			if [ ! -x "$$cur/pre-commit" ] || [ "$$theirs" = "$$ours" ]; then \
				git config core.hooksPath .githooks; \
			fi ;; \
		(*) if [ -z "$$cur" ] || [ ! -x "$$cur/pre-commit" ]; then \
			git config core.hooksPath .githooks; \
		fi ;; \
		esac; \
	fi)

.PHONY: all build run justrun debug disasm clippy dylint dylint_test doc doc_check_missing
.PHONY: unittest unittest_no_fail_fast
.PHONY: defconfig oldconfig olddefconfig menuconfig saveconfig savedefconfig gen-const
.PHONY: rootfs uapps rootfs-uapps teefs disk_img ramdisk_img
.PHONY: install-tools check_deps deps check_header header check_lints check_test_layout check_host_tests fmt hooks intent intent-show clean distclean symbolize
.PHONY: ci-test

all: build

build:
	@echo "Building x-kernel..."
	@$(XKMAKE) build $(XKMAKE_BUILD_ARGS) $(XKMAKE_ARGS)

# Extra QEMU args for the run targets: `LOG` is sugar for `-append
# loglevel=<LOG>` (the kernel command line on `-kernel` boot paths).
# QEMU honors only the last `-append`, so a `QEMU_ARGS` that also passes
# `-append` would silently swallow `LOG`; warn and drop `LOG` instead.
ifneq (,$(and $(strip $(LOG)),$(filter -append%,$(QEMU_ARGS))))
$(warning LOG="$(LOG)" is ignored: QEMU_ARGS already passes -append, and QEMU keeps only the last one)
override LOG :=
endif
RUN_QEMU_ARGS = $(strip $(if $(strip $(LOG)),-append loglevel=$(LOG)) $(QEMU_ARGS))

run:
	@echo "Running x-kernel..."
	@$(XKMAKE) run $(XKMAKE_BUILD_ARGS) $(XKMAKE_RUN_ARGS) $(XKMAKE_ARGS) $(if $(strip $(RUN_QEMU_ARGS)),-- $(RUN_QEMU_ARGS))

justrun:
	@$(XKMAKE) run --no-build $(XKMAKE_BUILD_ARGS) $(XKMAKE_RUN_ARGS) $(XKMAKE_ARGS) $(if $(strip $(RUN_QEMU_ARGS)),-- $(RUN_QEMU_ARGS))

debug: build
	@set -eu; \
	elf="$$($(XKMAKE) config bundle-debug-elf --target-dir "$(TARGET_DIR)")"; \
	$(XKMAKE) run --no-build $(XKMAKE_BUILD_ARGS) $(XKMAKE_RUN_ARGS) $(XKMAKE_ARGS) -- $(RUN_QEMU_ARGS) -s -S & \
	qemu_pid=$$!; \
	trap 'kill $$qemu_pid 2>/dev/null || true' EXIT INT TERM; \
	$(GDB) "$$elf" \
		-ex 'target remote localhost:1234' \
		-ex 'b __kplat_main' \
		-ex 'continue' \
		-ex 'disp /16i $$pc'

disasm:
	@set -eu; \
	elf="$$($(XKMAKE) config bundle-debug-elf --target-dir "$(TARGET_DIR)")"; \
	test -f "$$elf" || { echo "kernel bundle not found: $$elf; run 'make build' first"; exit 1; }; \
	$(OBJDUMP) "$$elf" | less

# Symbolicate raw backtrace addresses from LOG (or stdin) against the
# unstripped kernel.debug.elf. Example: make symbolize LOG=panic.log
symbolize:
	@$(XKMAKE) symbolize $(XKMAKE_BUILD_ARGS) $(XKMAKE_ARGS) $(if $(strip $(LOG)),--log $(LOG))

clippy:
	@$(MAKE) --no-print-directory check_test_layout check_deps check_header check_lints
	@$(XKMAKE) clippy $(XKMAKE_BUILD_ARGS) $(XKMAKE_ARGS)

dylint:
	@$(MAKE) --no-print-directory check_test_layout check_deps check_header check_lints
	@$(XKMAKE) dylint $(XKMAKE_BUILD_ARGS) $(if $(strip $(FACTS_OUT)),--facts-out "$(FACTS_OUT)" $(if $(filter y,$(FACTS_DEPS)),--facts-deps)) $(XKMAKE_ARGS)

dylint_test:
	@$(MAKE) --no-print-directory check_test_layout check_deps check_header check_lints
	@$(XKMAKE) dylint --self-test $(XKMAKE_BUILD_ARGS) $(XKMAKE_ARGS)

doc:
	@$(XKMAKE) doc --target-dir "$(TARGET_DIR)" $(XKMAKE_ARGS)

doc_check_missing:
	@$(XKMAKE) doc --target-dir "$(TARGET_DIR)" --check-missing $(XKMAKE_ARGS)

# Kernel unit tests: build the unittest entry and run it under QEMU.
unittest:
	@$(MAKE) --no-print-directory run UNITTEST=y

unittest_no_fail_fast: unittest

defconfig:
	@test -f .config || { echo "error: copy a platform defconfig to .config first"; exit 1; }
	@$(XCONFIG) defconfig .config --kconfig Kconfig --srctree .

oldconfig:
	@test -f .config || { echo "error: .config not found; run 'make defconfig' first"; exit 1; }
	@$(XCONFIG) oldconfig --config .config --kconfig Kconfig --srctree .

olddefconfig:
	@test -f .config || { echo "error: .config not found; run 'make defconfig' first"; exit 1; }
	@$(XCONFIG) olddefconfig --config .config --kconfig Kconfig --srctree .

menuconfig:
	@$(XCONFIG) menuconfig --kconfig Kconfig --srctree .

saveconfig:
	@test -f .config || { echo "error: .config not found; run 'make defconfig' first"; exit 1; }
	@$(XCONFIG) saveconfig --output .config --kconfig Kconfig --srctree .

savedefconfig:
	@test -f .config || { echo "error: .config not found; run 'make defconfig' first"; exit 1; }
	@$(XCONFIG) savedefconfig --config .config --output defconfig --kconfig Kconfig --srctree .
	@echo "saved defconfig to ./defconfig"

gen-const:
	@platform="$$($(XKMAKE) config platform)"; \
	$(XCONFIG) gen-const --config .config \
		--output-dir "$(TARGET_DIR)/kbuild/$$platform" \
		--kconfig Kconfig --srctree .

rootfs:
	@set -eu; \
	arch="$$($(XKMAKE) config arch)"; \
	image="x-kernel-$(ROOTFS_VARIANT)-$$arch.img"; \
	if [ ! -f "$$image" ]; then \
		echo "Image not found, downloading $$image..."; \
		curl -f -L "$(ROOTFS_URL)/$$image.xz" -o "$$image.xz"; \
		xz -df "$$image.xz"; \
	fi; \
	cp "$$image" "$(DISK_IMG)"

uapps:
	@test -f "$(DISK_IMG)" || { echo "disk image not found: $(DISK_IMG); run 'make rootfs' first"; exit 1; }
	@set -eu; \
	arch="$$($(XKMAKE) config arch)"; \
	target="$$($(XKMAKE) config target)"; \
	platform="$$($(XKMAKE) config platform)"; \
	cross_compile="$$($(XKMAKE) config cross-compile)"; \
	$(UAPP_TOOL) install \
		$(UAPP_ARGS) \
		--uapps-dir "$(UAPP_DIR)" \
		--disk-img "$(DISK_IMG)" \
		--select "$(UAPPS)" \
		--autostart-target "$(UAPP_AUTOSTART_TARGET)" \
		--repo-root "$(CURDIR)" \
		--build-dir "$(TARGET_DIR)/uapps" \
		--arch "$$arch" \
		--target "$$target" \
		--plat-name "$$platform" \
		--cross-compile "$$cross_compile"

rootfs-uapps: rootfs uapps

teefs:
	@arch="$$($(XKMAKE) config arch)"; \
	$(MAKE) -C tee_apps ARCH="$$arch" DISK_IMG="$(DISK_IMG)" TARGET_DIR="$(TARGET_DIR)"

disk_img:
	@if [ -e "$(DISK_IMG)" ]; then \
		echo "warning: disk image already exists: $(DISK_IMG)"; \
	else \
		echo "Creating FAT32 disk image $(DISK_IMG)..."; \
		dd if=/dev/zero of="$(DISK_IMG)" bs=1M count=64; \
		mkfs.fat -F 32 "$(DISK_IMG)"; \
	fi

ramdisk_img:
	@set -eu; \
	if [ -e "$(RAMDISK_IMG)" ]; then \
		echo "warning: ramdisk image already exists: $(RAMDISK_IMG)"; \
		exit 0; \
	fi; \
	arch="$$($(XKMAKE) config arch)"; \
	staging=""; \
	if [ "$(RAMDISK_IMG_FS)" = ext4 ] && [ -f "$(RAMDISK_ROOTFS)" ]; then \
		staging="$(TARGET_DIR)/ramdisk-staging"; \
		rm -rf "$$staging"; \
		mkdir -p "$$staging/bin" "$$staging/sbin" "$$staging/usr/bin" "$$staging/lib" \
			"$$staging/root" "$$staging/tmp" "$$staging/proc" "$$staging/sys" \
			"$$staging/dev" "$$staging/etc"; \
		loader="ld-musl-$$arch.so.1"; \
		debugfs -R "dump /bin/busybox $$staging/bin/busybox" "$(RAMDISK_ROOTFS)" >/dev/null 2>&1; \
		chmod 0755 "$$staging/bin/busybox"; \
		ln -s busybox "$$staging/bin/sh"; \
		for app in env ls cat mount umount mkdir rmdir uname ps dmesg cp mv rm echo pwd; do \
			ln -s busybox "$$staging/bin/$$app"; \
		done; \
		debugfs -R "dump /lib/$$loader $$staging/lib/$$loader" "$(RAMDISK_ROOTFS)" >/dev/null 2>&1 || true; \
		if [ -f "$$staging/lib/$$loader" ]; then \
			chmod 0755 "$$staging/lib/$$loader"; \
			ln -s "$$loader" "$$staging/lib/libc.musl-$$arch.so.1"; \
		else \
			rm -f "$$staging/lib/$$loader"; \
			echo "ramdisk: busybox is static — no loader needed"; \
		fi; \
		for spec in $(RAMDISK_EXTRA); do \
			src=$${spec%%:*}; dst=$${spec#*:}; \
			case "$$dst" in /*) ;; *) echo "RAMDISK_EXTRA dest must be absolute: $$spec" >&2; exit 1;; esac; \
			mkdir -p "$$staging$$(dirname $$dst)"; \
			cp "$$src" "$$staging$$dst"; \
			chmod 0755 "$$staging$$dst"; \
			echo "ramdisk: +$$dst"; \
		done; \
	fi; \
	dd if=/dev/zero of="$(RAMDISK_IMG)" bs=1M count="$(RAMDISK_IMG_SIZE)" >/dev/null 2>&1; \
	if [ "$(RAMDISK_IMG_FS)" = fat32 ]; then \
		mkfs.fat -F 32 "$(RAMDISK_IMG)" >/dev/null; \
	elif [ "$(RAMDISK_IMG_FS)" = ext4 ]; then \
		mkfs.ext4 -q -F -b 4096 -O ^metadata_csum,^64bit $${staging:+-d "$$staging"} "$(RAMDISK_IMG)"; \
	else \
		echo "unsupported RAMDISK_IMG_FS: $(RAMDISK_IMG_FS)"; \
		rm -f "$(RAMDISK_IMG)"; \
		exit 1; \
	fi; \
	rm -rf "$$staging"

install-tools:
	@$(XKMAKE) hygiene install-tools

check_deps:
	@$(XKMAKE) hygiene deps

deps:
	@$(XKMAKE) hygiene deps --fix

check_header:
	@$(XKMAKE) hygiene header

header:
	@$(XKMAKE) hygiene header --fix

check_lints: check_hooks
	@$(XKMAKE) hygiene lints

.PHONY: check_hooks
check_hooks:
	@bash .githooks/tests/pre-commit.sh
	@bash .githooks/tests/pre-push.sh
	@bash .githooks/tests/commit-msg.sh
	@bash .githooks/tests/post-checkout.sh
	@python3 -m unittest discover -s scripts/tests -p 'test_xreview_cli.py'

check_test_layout:
	@$(XKMAKE) hygiene test-layout

# Compile every host test target without running it (`--tests --no-run`). CI runs
# this as a blocking step ahead of `host-tests`, because no other gate builds
# `cfg(test)` code: `make clippy` and the unittest lane both skip it, so a suite
# that does not compile is invisible everywhere else.
check_host_tests:
	@$(XKMAKE) hygiene host-tests

# Execute the workspace host `#[test]` suites. Unlike check_host_tests (which
# only compiles them), this runs Cargo lib/integration tests for every member
# that carries a host test plus nested test sub-crates. Needs a generated
# kconfig; the script bootstraps `make gen-const` when absent. Both this target
# and check_host_tests are blocking in CI; a crate that cannot build or link on
# the host is exempted per crate in the SKIP table of the script below.
.PHONY: host-tests
host-tests:
	@bash scripts/ci/run_host_tests.sh

# x86-only dependency regression; CI runs this on its native x86_64 leg.
.PHONY: check_x2apic
check_x2apic:
	@cargo test --manifest-path vendor/x2apic/Cargo.toml --target x86_64-unknown-linux-gnu --target-dir $(TARGET_DIR)/vendor-x2apic-host --lib --locked

.PHONY: check_uart
check_uart:
	@cargo test --manifest-path vendor/arm_pl011/Cargo.toml --target x86_64-unknown-linux-gnu --target-dir $(TARGET_DIR)/vendor-uart-host --lib --locked
	@cargo test --manifest-path vendor/uart_16550/Cargo.toml --target x86_64-unknown-linux-gnu --target-dir $(TARGET_DIR)/vendor-uart-host --lib --locked

# The repository's one list base is a locally maintained vendor import (see
# vendor/README.md): the upstream regression suite runs against the vendored tree
# so a local patch cannot quietly break the crates that depend on it. The crate is
# outside the workspace, so it needs its own manifest and target directory, and
# inherited kernel rustflags are cleared for the same reason as check_acpi.
.PHONY: check_intrusive_collections
check_intrusive_collections:
	@RUSTFLAGS='' CARGO_ENCODED_RUSTFLAGS='' cargo test --manifest-path vendor/intrusive-collections/Cargo.toml --target x86_64-unknown-linux-gnu --target-dir $(TARGET_DIR)/vendor-intrusive-collections-host --lib --locked

# The AML fixture reads and writes a PCI-config OperationRegion through _CRS
# and _SRS; it must observe the region base, not offset 0.
.PHONY: check_acpi
check_acpi:
	@RUSTC_BOOTSTRAP=1 RUSTFLAGS='' CARGO_ENCODED_RUSTFLAGS='' cargo test --manifest-path vendor/acpi/Cargo.toml --target x86_64-unknown-linux-gnu --target-dir $(TARGET_DIR)/vendor-acpi-host --lib --locked

# Host tests for the read-only VirtIO MMIO identification path. The crate is
# outside the workspace, so it needs its own manifest and target directory.
# Unlike the other vendored crates, its upstream .gitignore excludes Cargo.lock
# (library convention), so cargo resolves the host-test graph on first use; the
# kernel build still uses the workspace lock for the same crate.
.PHONY: check_virtio
check_virtio:
	@cargo test --manifest-path vendor/kvirtiodrivers/Cargo.toml --target x86_64-unknown-linux-gnu --target-dir $(TARGET_DIR)/vendor-virtio-host --lib

# GICv3 is compiled only on AArch64 in the pinned upstream release.
GIC_TEST_TARGET ?= aarch64-unknown-linux-gnu
.PHONY: check_gic
check_gic:
	@RUSTFLAGS='' CARGO_ENCODED_RUSTFLAGS='' cargo test --manifest-path vendor/arm-gic-driver/Cargo.toml --target $(GIC_TEST_TARGET) --target-dir $(TARGET_DIR)/vendor-gic-host --lib --locked

fmt:
	@cargo +nightly-2026-03-08 fmt --all

hooks:
	@git config core.hooksPath .githooks
	@echo "x-kernel: git hooks enabled -> .githooks of each worktree"

# Record the task request on stdin as the branch's xreview intent kit.
intent:
	@python3 scripts/xreview.py intent $${REASON:+--reason "$$REASON"}

intent-show:
	@python3 scripts/xreview.py intent --show


ci-test: build
	@set -eu; \
	if [ ! -d "$(CI_TEST_DIR)/.git" ]; then \
		test ! -e "$(CI_TEST_DIR)" || { \
			echo "error: $(CI_TEST_DIR) exists but is not a Git repository" >&2; exit 1; \
		}; \
		echo "Cloning Starry test harness into $(CI_TEST_DIR)..."; \
		git clone --branch "$(CI_TEST_BRANCH)" -- "$(CI_TEST_REPO)" "$(CI_TEST_DIR)"; \
	else \
		git -C "$(CI_TEST_DIR)" diff --quiet || { \
			echo "error: $(CI_TEST_DIR) has uncommitted changes" >&2; exit 1; \
		}; \
		echo "Updating Starry test harness..."; \
		git -C "$(CI_TEST_DIR)" fetch --prune origin "$(CI_TEST_BRANCH)"; \
		git -C "$(CI_TEST_DIR)" checkout -q "$(CI_TEST_BRANCH)"; \
		git -C "$(CI_TEST_DIR)" pull --ff-only origin "$(CI_TEST_BRANCH)"; \
	fi; \
	$(MAKE) --no-print-directory -C "$(CI_TEST_DIR)" ci-test run \
		XKERNEL_REMOTE="$(CURDIR)" \
		$(if $(strip $(CI_TEST_ARCH)),ARCH="$(CI_TEST_ARCH)") \
		$(if $(strip $(CI_TEST_CASES)),CASES="$(CI_TEST_CASES)") \
		$(if $(strip $(CI_TEST_JOBS)),JOBS="$(CI_TEST_JOBS)")

clean:
	@rm -f "$(CURDIR)"/xkernel_*.bin "$(CURDIR)"/xkernel_*.elf
	@rm -f "$(CURDIR)"/xkernel_*.bzimg "$(CURDIR)"/xkernel_*.uefi.img
	@cargo clean --target-dir "$(TARGET_DIR)"
	@cargo clean --target-dir "$(XTASK_TARGET_DIR)"
	@rm -rf "$(TARGET_DIR)/kbuild"

distclean: clean
	@rm -f .config .config.old .config.prepared auto.conf autoconf.h
	@echo "Removed all generated configuration files"
