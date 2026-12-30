# syntax=docker/dockerfile:1
FROM rust:alpine AS builder
RUN apk add --no-cache musl-dev gcc
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --bin seshao-garbagio \
    && mkdir -p /out \
    && cp /src/target/release/seshao-garbagio /out/seshao-garbagio

FROM scratch
COPY --from=builder /out/seshao-garbagio /seshao-garbagio
ENTRYPOINT ["/seshao-garbagio"]
