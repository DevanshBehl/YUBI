# yubi-mm: adversarial market-making agent

Work in progress. Build spec: `YUBI_MM_SPEC.md`. Full README after milestone 10.

## Run

```
make run        # docker build (pinned images, --locked) + bench, results in ./out
make test       # cargo test --locked
make run-local  # same bench without Docker
make validate   # load and validate every config
```

## Build timing (day-1 check, re-measured at the M1 review)

Measured 2026-12-04 on an M1 Mac, Docker 29.2 with a 12-CPU VM. "Cold" means
both pinned base images removed (`docker rmi`) and `docker builder prune -af`.

| Measurement | Time |
|---|---|
| `docker pull` rust:1.98.0-slim-trixie (pinned digest) | 427 s |
| `docker pull` debian:trixie-slim (pinned digest) | 48 s |
| Fully cold `make run` (pulls included) | 562 s |
| `make run`, base images present, no build cache | **22 s** |
| of which `cargo build --release --locked` in the container | 18.7 s |
| Local `cargo build --release --locked -j2` (2-core proxy, M1) | 16.4 s |

Pull time depends on the host's link, not on this repo; on this link (~0.5 MB/s)
it alone exceeds the 3-minute budget. The build itself uses about 12% of it.
Re-measure at M10 with the real bench on 2 vCPUs.
