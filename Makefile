# glyph3d-cli — single-binary build
#
# Build:
#   make              Build for current platform and install into $(G3D_BIN_DIR): glyph3d-cli, plus
#                     g3d-termd and g3d beside it on Linux and macOS
#   make termd        Build and install only the terminal daemon and its client (crates/, Rust)
#   make all          Build for Linux, macOS, Windows (amd64 + arm64)
#   make deploy       Build linux-amd64 + show scp command
#   make release      Publish dist/ as a GitHub release (build first: make all)
#   make publish      Publish @glyph3d/core + @glyph3d/r3f to npm (key-touch auth)
#   make clean        Remove build artifacts (not the installed binaries)
#
# Run:
#   glyph3d-cli serve                      Browse current directory
#   glyph3d-cli serve ~/project            Browse a project
#   glyph3d-cli serve --local              IDE dev (app from disk)

BINARY   := glyph3d-cli
CLI_DIR  := cli
WEB_DIR  := $(CLI_DIR)/web
OUT_DIR  := dist
APP_DIR  := app

# The ONE place the binaries live: `make` installs glyph3d-cli, g3d-termd and g3d here; tools/dev.sh
# and the tools (tools/lib/bins.mjs) run them from here, and the checkout keeps no copy. A worktree
# that must not replace the installed build sets its own: G3D_BIN_DIR=$PWD/bin make.
G3D_BIN_DIR ?= $(HOME)/.local/bin
BIN_DIR     := $(abspath $(G3D_BIN_DIR))

# Version info — override with: make VERSION=v1.2.3
VERSION    ?= $(shell git describe --tags --always --dirty 2>/dev/null || echo "dev")
BUILD_DATE := $(shell date -u +%Y-%m-%dT%H:%M:%SZ)

# Platform for default build (current machine)
HOST_PLATFORM := $(shell go env GOOS)-$(shell go env GOARCH)

# Go build flags — static, stripped, version-stamped
LDFLAGS := -s -w \
	-X main.Version=$(VERSION) \
	-X main.BuildDate=$(BUILD_DATE) \
	-X main.Platform=$(HOST_PLATFORM)
GOFLAGS := -trimpath -ldflags='$(LDFLAGS)'

.PHONY: all build termd clean prep bake-core strip-runtime-wasm prep-wasm prep-tree-sitter deploy deploy-ide release publish publish-core publish-r3f linux-amd64 linux-arm64 darwin-amd64 darwin-arm64 windows-amd64 dev dev-vite dev-relay dev-status dev-stop

# --- Default: build for current platform ---

build: prep
	@mkdir -p $(BIN_DIR)
	# Build beside, then rename over: a running relay keeps its inode, the next start gets the new.
	cd $(CLI_DIR) && go build $(GOFLAGS) -o $(BIN_DIR)/$(BINARY).new . && mv -f $(BIN_DIR)/$(BINARY).new $(BIN_DIR)/$(BINARY)
	@echo "Installed $(BIN_DIR)/$(BINARY) ($$(du -h $(BIN_DIR)/$(BINARY) | cut -f1)) — $(VERSION)"

# --- The terminal daemon (Rust workspace, crates/): g3d-termd + g3d, installed beside the Go binary ---
# The relay finds g3d-termd next to its own executable. Release builds have no test hooks (the
# `test-hooks` feature is the tests' alone). libghostty-vt builds from vendor/ (gitignored), which
# tools/termd-vendor.sh fills before every build: the first fetches and verifies libghostty-vt's
# release tarballs and Zig into the per-user cache, the rest return at once. Linux and macOS hosts
# build their own platform natively; `make linux-arm64` cross-builds with cargo-zigbuild when it is
# installed. darwin-amd64 needs an Intel Mac or rustup's x86_64-apple-darwin target
# (docs/termd/MACOS.md).
CARGO_OUT := $(or $(CARGO_TARGET_DIR),target)
HOST_OS   := $(shell go env GOOS)

termd:
	@echo "glyph3d-js is archived: its termd (crates/) is unmaintained. Build g3d-termd from https://github.com/tikimcfee/g3d-termd instead."; exit 1

termd-archived:
ifneq ($(filter linux darwin,$(HOST_OS)),)
	@tools/termd-vendor.sh
	CARGO_BUILD_JOBS=$${CARGO_BUILD_JOBS:-8} cargo build --release -p g3d-termd -p g3d
	# Copy, then rename over: a running daemon holds g3d-termd ("text file busy" for a cp onto it),
	# and a rename leaves its inode running while the next start (or `g3d upgrade`) gets the new.
	@mkdir -p $(BIN_DIR)
	cp $(CARGO_OUT)/release/g3d-termd $(BIN_DIR)/g3d-termd.new && mv -f $(BIN_DIR)/g3d-termd.new $(BIN_DIR)/g3d-termd
	cp $(CARGO_OUT)/release/g3d $(BIN_DIR)/g3d.new && mv -f $(BIN_DIR)/g3d.new $(BIN_DIR)/g3d
	@echo "Installed $(BIN_DIR)/g3d-termd $(BIN_DIR)/g3d"
else
	@echo "g3d-termd: not built on $(HOST_OS) (no PTYs; see docs/termd/DESIGN.md) — this relay will have no terminals"
endif

# --- Prep: build the app (Vite) and stage it into cli/web/ for go:embed ---
# The app is a self-contained production build — it bundles @glyph3d/core + the
# r3f bindings + three + react, and emits fonts/WASM as hashed assets. Served at
# the web root: / → index.html, /assets/... → the bundle. No importmap, no raw
# /packages/ source served. Prerequisite: deps installed (`bun install` at root).

prep: bake-core strip-runtime-wasm
	@rm -rf $(WEB_DIR)
	@mkdir -p $(WEB_DIR)
	@echo "Building app (vite)…"
	@cd $(APP_DIR) && bun run build
	@bun tools/strip-wasm-sourcemap.mjs --check $(APP_DIR)/dist/assets/*.wasm
	@cp -r $(APP_DIR)/dist/. $(WEB_DIR)/
	@echo "Prepared $(WEB_DIR)/ (built app) for embedding"

# --- Strip the dangling sourceMappingURL from the tree-sitter runtime wasm ---
# Two copies feed the build: our checked-in vendor copy (loaded at runtime via
# TreeSitterEngine's locateFile) and node_modules' copy (bundled because
# web-tree-sitter's own glue self-references its wasm). Both upstream-built copies
# embed a sourceMappingURL custom section pointing at a .wasm.map sidecar we don't
# ship — Firefox devtools then emits a noisy "URL constructor: is not a valid url"
# source-map warning every load. Stripping BOTH to identical bytes also lets Vite
# dedupe them into a SINGLE clean asset instead of a clean + dead-weight pair.
# Idempotent: a no-op (no rewrite) once a copy is already clean.
strip-runtime-wasm:
	@bun tools/strip-wasm-sourcemap.mjs node_modules/web-tree-sitter/web-tree-sitter.wasm $(TS_VENDOR)/web-tree-sitter.wasm

# --- Bake the prebaked slug-core static asset (app/public/slug-core/<key>.bin) ---
# Headless HarfBuzz encode of the LARGE_CORE for the app's font chain. Vite copies
# app/public/ into the build, so the asset ships with both the web app and (via prep
# → cli/web) the binary; at runtime a fresh device hydrates from it instead of
# encoding. Gitignored + regenerated here so it can never go stale vs the code.
# Non-fatal: a bake failure just means the runtime live-encodes (the ladder fallback),
# so the build still succeeds.
bake-core:
	@echo "Baking slug-core asset…"
	@bun tools/bake-slug-core.mjs || echo "  ⚠ slug-core bake failed — app will live-encode at runtime"

# --- Vendor HarfBuzz WASM from node_modules ---
# Run after npm install to refresh vendored harfbuzzjs files.
# The vendored files in src/shaping/vendor/ are checked into git,
# so this only needs to run when upgrading harfbuzzjs.

VENDOR := packages/glyph3d-core/src/shaping/vendor
prep-wasm:
	@echo "Vendoring harfbuzzjs files..."
	@cp node_modules/harfbuzzjs/hb.wasm $(VENDOR)/hb.wasm
	@cp node_modules/harfbuzzjs/hb.js $(VENDOR)/hb.js
	@echo 'export default createHarfBuzz;' >> $(VENDOR)/hb.js
	@cp node_modules/harfbuzzjs/hbjs.js $(VENDOR)/hbjs.js
	@echo 'export default hbjs;' >> $(VENDOR)/hbjs.js
	@echo "Vendored hb.wasm ($$(du -h $(VENDOR)/hb.wasm | cut -f1)), hb.js, hbjs.js → $(VENDOR)/"

# --- Vendor tree-sitter WASM (runtime + grammars) from node_modules ---
# Run after upgrading web-tree-sitter or a grammar package. Vendored files in
# src/parsing/vendor/ are checked into git and bundled by Vite as hashed assets,
# so they ship inside the single binary; grammars are lazy-loaded at runtime.
# Grammar wasms come from the individual tree-sitter-<lang> packages — NOT
# tree-sitter-wasms, whose prebuilts are an older ABI the 0.26 runtime can't load
# (dylink metadata mismatch). The tsx grammar ships inside tree-sitter-typescript.
TS_VENDOR := packages/glyph3d-core/src/parsing/vendor
prep-tree-sitter:
	@echo "Vendoring tree-sitter runtime + grammars..."
	@cp node_modules/web-tree-sitter/web-tree-sitter.wasm $(TS_VENDOR)/
	@# The upstream runtime wasm embeds a sourceMappingURL custom section pointing
	@# at a .wasm.map sidecar we don't ship; the dangling ref makes devtools emit a
	@# noisy "URL constructor: is not a valid url" source-map warning every load.
	@bun tools/strip-wasm-sourcemap.mjs $(TS_VENDOR)/web-tree-sitter.wasm
	@cp node_modules/tree-sitter-javascript/tree-sitter-javascript.wasm $(TS_VENDOR)/
	@cp node_modules/tree-sitter-typescript/tree-sitter-typescript.wasm $(TS_VENDOR)/
	@cp node_modules/tree-sitter-typescript/tree-sitter-tsx.wasm $(TS_VENDOR)/
	@cp node_modules/tree-sitter-go/tree-sitter-go.wasm $(TS_VENDOR)/
	@cp node_modules/tree-sitter-python/tree-sitter-python.wasm $(TS_VENDOR)/
	@cp node_modules/tree-sitter-json/tree-sitter-json.wasm $(TS_VENDOR)/
	@echo "Vendored web-tree-sitter.wasm + 6 grammars ($$(du -sh $(TS_VENDOR) | cut -f1)) → $(TS_VENDOR)/"

# --- Cross-compilation ---
# Each target sets Platform via LDFLAGS override.

all: linux-amd64 linux-arm64 darwin-amd64 darwin-arm64 windows-amd64
	@echo "All platforms built in $(OUT_DIR)/ — $(VERSION)"

linux-amd64: prep
	@mkdir -p $(OUT_DIR)
	cd $(CLI_DIR) && CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -trimpath \
		-ldflags='-s -w -X main.Version=$(VERSION) -X main.BuildDate=$(BUILD_DATE) -X main.Platform=linux-amd64' \
		-o ../$(OUT_DIR)/$(BINARY)-linux-amd64 .
	@echo "  → $(OUT_DIR)/$(BINARY)-linux-amd64"
ifeq ($(HOST_PLATFORM),linux-amd64)
	$(MAKE) termd
	cp $(CARGO_OUT)/release/g3d-termd $(OUT_DIR)/g3d-termd-linux-amd64
	cp $(CARGO_OUT)/release/g3d $(OUT_DIR)/g3d-linux-amd64
	@echo "  → $(OUT_DIR)/g3d-termd-linux-amd64 $(OUT_DIR)/g3d-linux-amd64"
endif

linux-arm64: prep
	@mkdir -p $(OUT_DIR)
	cd $(CLI_DIR) && CGO_ENABLED=0 GOOS=linux GOARCH=arm64 go build -trimpath \
		-ldflags='-s -w -X main.Version=$(VERSION) -X main.BuildDate=$(BUILD_DATE) -X main.Platform=linux-arm64' \
		-o ../$(OUT_DIR)/$(BINARY)-linux-arm64 .
	@echo "  → $(OUT_DIR)/$(BINARY)-linux-arm64"
ifeq ($(HOST_OS),linux)
	@# g3d-termd + g3d for arm64: a static musl build through cargo-zigbuild and the vendored Zig.
	@if command -v cargo-zigbuild >/dev/null 2>&1; then \
		tools/termd-vendor.sh && \
		PATH="$(CURDIR)/vendor/zig:$$PATH" CARGO_BUILD_JOBS=$${CARGO_BUILD_JOBS:-8} \
			cargo zigbuild --release -p g3d-termd -p g3d --target aarch64-unknown-linux-musl && \
		cp $(CARGO_OUT)/aarch64-unknown-linux-musl/release/g3d-termd $(OUT_DIR)/g3d-termd-linux-arm64 && \
		cp $(CARGO_OUT)/aarch64-unknown-linux-musl/release/g3d $(OUT_DIR)/g3d-linux-arm64 && \
		echo "  → $(OUT_DIR)/g3d-termd-linux-arm64 $(OUT_DIR)/g3d-linux-arm64"; \
	else echo "  g3d-termd-linux-arm64: skipped (needs cargo-zigbuild and the aarch64-unknown-linux-musl rustup target)"; fi
endif

# g3d-termd-darwin-* and g3d-darwin-* are built natively, beside the CLI, on a Mac of that
# architecture (the termd target above); no other host builds them (docs/termd/MACOS.md).
darwin-amd64: prep
	@mkdir -p $(OUT_DIR)
	cd $(CLI_DIR) && CGO_ENABLED=0 GOOS=darwin GOARCH=amd64 go build -trimpath \
		-ldflags='-s -w -X main.Version=$(VERSION) -X main.BuildDate=$(BUILD_DATE) -X main.Platform=darwin-amd64' \
		-o ../$(OUT_DIR)/$(BINARY)-darwin-amd64 .
	@echo "  → $(OUT_DIR)/$(BINARY)-darwin-amd64"
ifeq ($(HOST_PLATFORM),darwin-amd64)
	$(MAKE) termd
	cp $(CARGO_OUT)/release/g3d-termd $(OUT_DIR)/g3d-termd-darwin-amd64
	cp $(CARGO_OUT)/release/g3d $(OUT_DIR)/g3d-darwin-amd64
	@echo "  → $(OUT_DIR)/g3d-termd-darwin-amd64 $(OUT_DIR)/g3d-darwin-amd64"
endif

darwin-arm64: prep
	@mkdir -p $(OUT_DIR)
	cd $(CLI_DIR) && CGO_ENABLED=0 GOOS=darwin GOARCH=arm64 go build -trimpath \
		-ldflags='-s -w -X main.Version=$(VERSION) -X main.BuildDate=$(BUILD_DATE) -X main.Platform=darwin-arm64' \
		-o ../$(OUT_DIR)/$(BINARY)-darwin-arm64 .
	@echo "  → $(OUT_DIR)/$(BINARY)-darwin-arm64"
ifeq ($(HOST_PLATFORM),darwin-arm64)
	$(MAKE) termd
	cp $(CARGO_OUT)/release/g3d-termd $(OUT_DIR)/g3d-termd-darwin-arm64
	cp $(CARGO_OUT)/release/g3d $(OUT_DIR)/g3d-darwin-arm64
	@echo "  → $(OUT_DIR)/g3d-termd-darwin-arm64 $(OUT_DIR)/g3d-darwin-arm64"
endif

windows-amd64: prep
	@mkdir -p $(OUT_DIR)
	cd $(CLI_DIR) && CGO_ENABLED=0 GOOS=windows GOARCH=amd64 go build -trimpath \
		-ldflags='-s -w -X main.Version=$(VERSION) -X main.BuildDate=$(BUILD_DATE) -X main.Platform=windows-amd64' \
		-o ../$(OUT_DIR)/$(BINARY)-windows-amd64.exe .
	@echo "  → $(OUT_DIR)/$(BINARY)-windows-amd64.exe"

# --- GitHub Release ---
# Two phases, same shape as the npm flow: build, then publish.
#   build:    make all VERSION=v0.2.0    (every platform → dist/)
#   publish:  make release VERSION=v0.2.0 (gh release from dist/, guarded)
# One shot: make all release VERSION=v0.2.0. With HEAD tagged, VERSION
# defaults to the tag via git describe. The guard refuses missing binaries
# and a dist/ whose version stamp doesn't match VERSION — publish ships
# exactly what was built and inspected, or nothing.

# The terminal daemon ships for linux-amd64 always, linux-arm64 when it was built (cargo-zigbuild),
# and darwin-arm64 / darwin-amd64 when a Mac of that architecture built them into dist/.
TERMD_DIST = $(OUT_DIR)/g3d-termd-linux-amd64 $(OUT_DIR)/g3d-linux-amd64 \
	$(wildcard $(OUT_DIR)/g3d-termd-linux-arm64 $(OUT_DIR)/g3d-linux-arm64) \
	$(wildcard $(OUT_DIR)/g3d-termd-darwin-arm64 $(OUT_DIR)/g3d-darwin-arm64) \
	$(wildcard $(OUT_DIR)/g3d-termd-darwin-amd64 $(OUT_DIR)/g3d-darwin-amd64)

release:
	@for p in linux-amd64 linux-arm64 darwin-amd64 darwin-arm64 windows-amd64.exe; do \
		test -f $(OUT_DIR)/$(BINARY)-$$p || { echo "missing $(OUT_DIR)/$(BINARY)-$$p — run: make all VERSION=$(VERSION)"; exit 1; }; \
	done
	@for f in $(OUT_DIR)/g3d-termd-linux-amd64 $(OUT_DIR)/g3d-linux-amd64; do \
		test -f $$f || { echo "missing $$f — run make all on a linux-amd64 host"; exit 1; }; \
	done
	@test -f $(OUT_DIR)/g3d-termd-linux-arm64 || echo "note: no g3d-termd-linux-arm64 (needs cargo-zigbuild); releasing without it"
	@for p in darwin-arm64 darwin-amd64; do \
		test -f $(OUT_DIR)/g3d-termd-$$p || echo "note: no g3d-termd-$$p (built only on a Mac of that architecture); releasing without it"; \
	done
	@got=$$($(OUT_DIR)/$(BINARY)-$(HOST_PLATFORM) version | head -1 | awk '{print $$2}'); \
	test "$$got" = "$(VERSION)" || { echo "dist/ is stale: built $$got, releasing $(VERSION) — run: make all VERSION=$(VERSION)"; exit 1; }
	@echo ""
	@echo "Creating GitHub release $(VERSION)..."
	gh release create $(VERSION) \
		$(OUT_DIR)/$(BINARY)-linux-amd64 \
		$(OUT_DIR)/$(BINARY)-linux-arm64 \
		$(OUT_DIR)/$(BINARY)-darwin-amd64 \
		$(OUT_DIR)/$(BINARY)-darwin-arm64 \
		$(OUT_DIR)/$(BINARY)-windows-amd64.exe \
		$(TERMD_DIST) \
		--title "$(BINARY) $(VERSION)" \
		--notes-file RELEASE_NOTES.md
	@echo ""
	@echo "Release created: https://github.com/$$(gh repo view --json nameWithOwner -q .nameWithOwner)/releases/tag/$(VERSION)"

# --- npm publish ---
# Publish the packages: core FIRST (r3f depends on @glyph3d/core ^version).
# 2FA is a security key: npm pops a browser auth page per package — touch the
# key there and the publish continues (or fails closed if you decline).
#
# Usage:
#   make publish

publish: publish-core publish-r3f

publish-core publish-r3f: publish-%:
	@npm whoami >/dev/null 2>&1 || { echo "not logged in — run: npm login"; exit 1; }
	cd packages/glyph3d-$* && npm publish

# --- Deploy helper ---
# Build for production target and show the deploy command.
# Set your target host:  make deploy DEPLOY_HOST=user@host

DEPLOY_HOST ?= your-server

deploy: linux-amd64
	@echo ""
	@echo "Deploy to $(DEPLOY_HOST):"
	@echo "  scp $(OUT_DIR)/$(BINARY)-linux-amd64 $(DEPLOY_HOST):/usr/local/bin/$(BINARY)"
	@echo "  ssh $(DEPLOY_HOST) '$(BINARY) serve --port 8080'"

# Promote the IDE to the hosted demo at glyph3d.dev/ide (static, GitHub-only mode).
# Builds with the /ide/ mount point and syncs to the web root.
# Set your target at call time:  make deploy-ide IDE_DEPLOY_HOST=user@host
IDE_DEPLOY_HOST ?= your-server
IDE_DEPLOY_ROOT ?= /srv/www/glyph3d-ide

deploy-ide: bake-core strip-runtime-wasm
	cd app && GLYPH_BASE=/ide/ bun run build
	@bun tools/strip-wasm-sourcemap.mjs --check app/dist/assets/*.wasm
	rsync -az --delete app/dist/ $(IDE_DEPLOY_HOST):$(IDE_DEPLOY_ROOT)/
	@echo "Deployed → https://glyph3d.dev/ide/"

# --- Cleanup ---

clean:
	rm -rf $(WEB_DIR) $(OUT_DIR)
	@echo "Cleaned build artifacts (the installed binaries in $(BIN_DIR) stay)"

# --- Dev loop: thin aliases over tools/dev.sh (manages Vite :5173 + relay :8080) ---
# `make dev` = rebuild relay + clear Vite cache + restart both, then hard-reload
# the browser. `make dev-vite` is the common one: clears the stale-cache trap that
# bites CommandProvider / handler / router edits.

dev:
	@tools/dev.sh refresh
dev-vite:
	@tools/dev.sh vite
dev-relay:
	@tools/dev.sh relay
dev-status:
	@tools/dev.sh status
dev-stop:
	@tools/dev.sh stop
