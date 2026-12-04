# Both stages are pinned by tag AND digest. The builder's Rust version matches
# rust-toolchain.toml; the runtime is the builder's own Debian base (see below),
# so the glibc the binary links against is present.

FROM rust:1.98.0-slim-trixie@sha256:17d1ba895198f9934c6314ec5346a0d5115372f3243390c3d731e242f35c2f27 AS build
WORKDIR /src
# Use the image's own (tag+digest pinned) toolchain instead of letting rustup
# act on rust-toolchain.toml, which would download clippy/rustfmt (~15 s) on
# every cold build. The guard fails the build if the two ever disagree.
ENV RUSTUP_TOOLCHAIN=1.98.0
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
RUN want="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)" \
 && have="$(rustc --version | cut -d' ' -f2)" \
 && [ "$want" = "$have" ] || { echo "toolchain mismatch: rust-toolchain.toml=$want image=$have"; exit 1; }
COPY src ./src
RUN cargo build --release --locked --bin yubi-mm

# Runtime = the exact debian:trixie-slim the builder image was built FROM
# (rust index annotation org.opencontainers.image.base.digest: amd64
# sha256:abc9cb88…, arm64 sha256:7215f78f…, both in this index). Its only rootfs
# layer (sha256:41d65051…) is the builder's base layer, so once the builder is
# pulled the runtime pull costs only a manifest and config.
FROM debian:trixie-20260824-slim@sha256:d7e12182ce18b85b93007c1dedf31f2d29e01ccf3182cc4017c709b6259bc132
WORKDIR /app
COPY --from=build /src/target/release/yubi-mm /usr/local/bin/yubi-mm
COPY configs ./configs
ENTRYPOINT ["yubi-mm"]
CMD ["bench", "--config-dir", "configs", "--out", "out"]
