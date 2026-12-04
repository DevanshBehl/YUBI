IMAGE ?= yubi-mm:local
OUT   ?= $(CURDIR)/out

.PHONY: run test bench-full run-local validate build clean

# MUST: builds the image from scratch and runs the default bench end to end.
run:
	docker build $(DOCKER_BUILD_FLAGS) -t $(IMAGE) .
	mkdir -p $(OUT)
	docker run --rm -v $(OUT):/app/out $(IMAGE)

test:
	cargo test --locked

bench-full:
	cargo run --release --locked -- bench --config-dir configs --out out-full --full --fees-report docs/RESULTS_FEES.md

run-local:
	cargo run --release --locked -- bench --config-dir configs --out out

validate:
	cargo run --release --locked -- validate --config-dir configs

build:
	cargo build --release --locked

clean:
	cargo clean
	rm -rf out
