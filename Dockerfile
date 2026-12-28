# syntax=docker/dockerfile:1
#
# Default: compile inside Docker (docker build .).
# CI: pass --build-arg SRC=prebuilt with static binaries in bin/linux-<arch>/xdatabase-proxy
# (cross-compiled on the runner with a warm cache, much faster than compiling here).
ARG SRC=build

FROM rust:1.100-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    cargo build --release --locked && install -D target/release/xdatabase-proxy /out/xdatabase-proxy

FROM scratch AS prebuilt
ARG TARGETARCH
COPY bin/linux-${TARGETARCH}/xdatabase-proxy /out/xdatabase-proxy

FROM ${SRC} AS bin

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=bin /out/xdatabase-proxy /xdatabase-proxy
EXPOSE 5432 8080
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s CMD ["/xdatabase-proxy", "-healthcheck"]
ENTRYPOINT ["/xdatabase-proxy"]
