# RIPS — Cross-platform build for Rust engine + Go coordination service

ifeq ($(OS),Windows_NT)
    EXE := .exe
else
    EXE :=
endif

RUST_TARGET ?=
RUST_TARGET_FLAG := $(if $(RUST_TARGET),--target $(RUST_TARGET),)

RUST_FEATURES ?=
RUST_FEATURES_FLAG := $(if $(RUST_FEATURES),--features $(RUST_FEATURES),)

OUT := target

.PHONY: all engine worker server prune fmt fmt-go lint test test-gpu-smoke clean ledger-gate audit-workbook-gate

all: engine worker server prune

engine:
	cargo build --release --bin rips-engine $(RUST_TARGET_FLAG) $(RUST_FEATURES_FLAG)

worker:
	cd rips-server && CGO_ENABLED=0 go build -o ../$(OUT)/rips-worker$(EXE) ./cmd/worker/

server:
	cd rips-server && CGO_ENABLED=0 go build -o ../$(OUT)/rips-server$(EXE) ./cmd/server/

prune:
	cd rips-server && CGO_ENABLED=0 go build -o ../$(OUT)/rips-prune$(EXE) ./cmd/rips-prune/

fmt-go:
	@cd rips-server && out=$$(gofmt -l .); \
	if [ -n "$$out" ]; then \
		echo "gofmt: the following files need formatting:"; \
		echo "$$out" | sed 's/^/  /'; \
		echo "run: cd rips-server && gofmt -w ."; \
		exit 1; \
	fi

fmt: fmt-go
	cargo fmt -- --check

lint: fmt-go
	cargo clippy --workspace --all-features --all-targets -- -D warnings
	cd rips-server && go vet ./...

test:
	cargo test --workspace
	cd rips-server && go test ./...
	cargo test -p actuarial-math --features gpu --lib

test-gpu-smoke:
	RIPS_ALLOW_SOFTWARE_GPU=1 cargo test -p actuarial-math --features gpu --lib gpu_ci_shader_execution_smoke -- --ignored --nocapture
	RIPS_ALLOW_SOFTWARE_GPU=1 cargo test --features gpu --test engine_integration gpu_ci_nested_production_shape -- --ignored --nocapture

clean:
	cargo clean
	rm -f $(OUT)/rips-worker$(EXE) $(OUT)/rips-server$(EXE) $(OUT)/rips-prune$(EXE)

ledger-gate:
	scripts/alm_ledger_gate.sh

audit-workbook-gate:
	scripts/audit_workbook_gate.sh
