# Both stages are pinned by tag AND digest. The builder's Rust version matches
# rust-toolchain.toml; the runtime Debian release matches the builder's (trixie)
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

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
WORKDIR /app
COPY --from=build /src/target/release/yubi-mm /usr/local/bin/yubi-mm
COPY configs ./configs
ENTRYPOINT ["yubi-mm"]
CMD ["bench", "--config-dir", "configs", "--out", "out"]
