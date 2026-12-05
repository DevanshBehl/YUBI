IMAGE ?= yubi-mm:local
OUT   ?= $(CURDIR)/out

.PHONY: run test bench-full run-local validate build clean replay-check

# MUST: builds the image from scratch and runs the default bench end to end.
run:
	docker build $(DOCKER_BUILD_FLAGS) -t $(IMAGE) .
	mkdir -p $(OUT)
	docker run --rm -v $(OUT):/app/out $(IMAGE)

test:
	cargo test --locked

bench-full:
	cargo run --release --locked -- bench --config-dir configs --out out-full --full --fees-report docs/RESULTS_FEES.md --competition-report docs/RESULTS_COMPETITION.md
	mkdir -p docs/img
	cp out-full/report.html docs/report.html
	cp out-full/img/jump.svg out-full/img/results.svg docs/img/

run-local:
	cargo run --release --locked -- bench --config-dir configs --out out

# Spec §9: record one session's command stream, rebuild a fresh engine from it
# and check the events are identical.
replay-check:
	cargo run --release --locked -- run --config-dir configs --regime toxic --seed 1000 --record --out out
	cargo run --release --locked -- replay out/run_1000.cmds

validate:
	cargo run --release --locked -- validate --config-dir configs

build:
	cargo build --release --locked

clean:
	cargo clean
	rm -rf out
