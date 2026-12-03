# syntax=docker/dockerfile:1

FROM rust:1-alpine AS build
RUN apk add --no-cache build-base
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# Build the dependencies first so this layer is reused when only src/ changes.
RUN mkdir src \
    && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/.fingerprint/schedox-* target/release/deps/schedox-*
COPY src ./src
RUN cargo build --release --locked

FROM alpine:3.24
RUN apk add --no-cache ca-certificates tzdata \
    && addgroup -g 65532 -S schedox \
    && adduser -u 65532 -S -G schedox schedox
COPY --from=build --chown=schedox:schedox /src/target/release/schedox /usr/local/bin/schedox
USER schedox
ENTRYPOINT ["schedox"]
