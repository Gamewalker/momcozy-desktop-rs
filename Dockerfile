# syntax=docker/dockerfile:1
# Headless camera bridge: no app window, no setup assistant, no VLC.
# Build: docker build -t momcozy-bridge .
# Run:   see docs/DOCKER.md

ARG RUST_VERSION=1
FROM rust:${RUST_VERSION}-slim-bookworm AS build
WORKDIR /src
COPY . .
# Cache mounts keep crates and incremental artifacts between builds; the
# binary is copied out because the target cache is not part of the image.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p momcozy-desktop --no-default-features \
 && cp target/release/momcozy-desktop /momcozy-desktop

# glibc, libgcc and CA certificates only; runs as uid 65532.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /momcozy-desktop /momcozy-desktop
ENV MOMCOZY_DATA_DIR=/data
# Any --user works: the default home of the nonroot user is private to it.
WORKDIR /
VOLUME /data
ENTRYPOINT ["/momcozy-desktop"]
CMD ["desktop", "--no-player"]
