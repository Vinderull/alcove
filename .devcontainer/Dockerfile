FROM mcr.microsoft.com/devcontainers/rust:trixie@sha256:b7d424781c0e8b5b2897f0c57cb69a15675cc2bbd260be24dce6e0672914830e

# `just` runs the CI recipes; the musl target is the release target for alcove.
RUN export DEBIAN_FRONTEND=noninteractive \
  && apt-get update \
  && apt-get install -y --no-install-recommends just \
  && rm -rf /var/lib/apt/lists/* \
  && rustup target add x86_64-unknown-linux-musl

# `cargo audit` backs the ci-audit recipe; pin it like the other tool pins.
RUN cargo install --locked cargo-audit --version 0.22.2
