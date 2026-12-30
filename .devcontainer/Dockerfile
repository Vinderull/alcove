FROM mcr.microsoft.com/devcontainers/rust:trixie@sha256:b7d424781c0e8b5b2897f0c57cb69a15675cc2bbd260be24dce6e0672914830e

# Static musl builds are the release target for alcove.
RUN rustup target add x86_64-unknown-linux-musl
