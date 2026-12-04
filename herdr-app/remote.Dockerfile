# syntax=docker/dockerfile:1.7
# Native Linux builds, including ARM64 through buildx/QEMU or a native node.
FROM rust:1-bookworm AS build
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY examples ./examples
COPY herdr-app/keys.json ./herdr-app/keys.json
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,id=herdr-nvim-remote-${TARGETARCH},target=/src/target \
    CARGO_PROFILE_RELEASE_LTO=false cargo build --locked --release --bin herdr-nvim \
    && mkdir -p /out/$(uname -m)-unknown-linux-gnu \
    && cp target/release/herdr-nvim /out/$(uname -m)-unknown-linux-gnu/
FROM scratch
COPY --from=build /out/ /
