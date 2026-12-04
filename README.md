# yubi-mm: adversarial market-making agent

Work in progress. Build spec: `YUBI_MM_SPEC.md`. Full README after milestone 10.

## Run

```
make run        # docker build (pinned images, --locked) + bench, results in ./out
make test       # cargo test --locked
make run-local  # same bench without Docker
make validate   # load and validate every config
```

## Build timing (re-measured at the M2 review)

"Cold" means both pinned base images removed (`docker rmi` by image id) and
`docker builder prune -af`. The runtime stage is pinned to the exact
`debian:trixie-slim` the rust builder image was built FROM. Both have the same
single rootfs layer (`sha256:41d65051…`), so after the builder pull the runtime
pull fetches only a manifest and config.

**CI (`.github/workflows/ci.yml`, ubuntu-latest, fresh runner):** the last step
times a cold `make run` and fails above 180 s. *Pending: no CI run yet (the repo
has no remote); record the job-summary number here after the first push.*

**Local, M1 Mac, Docker 29.2 (12-CPU VM), link ≈ 0.5 MB/s, 2026-12-04:**

| Step | Time |
|---|---|
| `docker pull` rust:1.98.0-slim-trixie (pinned digest) | 330 s |
| `docker pull` debian:trixie-20260824-slim (pinned digest, after rust) | 9.6 s (was 48 s with an unrelated debian digest) |
| **Pull total** | **≈ 340 s** |
| `make run` with images present, no build cache (build + run) | **21–34 s** (two runs) |
| of which `cargo build --release --locked` in the container | 16–23 s |
| **Fully cold `make run` (pull + build + run)** | **≈ 360–375 s** |

On this link the rust pull alone exceeds the 3-minute budget; build+run uses
about 12–19% of it. The rust pull has varied between 330 s and 427 s across
runs, depending on the link.

`cargo test --locked`: 49 tests, about 3.4 s warm, 13 s from an empty target directory.
