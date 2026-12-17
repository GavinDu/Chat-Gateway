# CI pulls the same official image through Google's Docker Hub mirror so a
# Docker Hub auth outage cannot fail the build (#1953).
ARG RUST_IMAGE=rust:1.99.1
FROM ${RUST_IMAGE} AS builder
WORKDIR /app
# Keep system libraries and Rust dependencies independent of source edits.
RUN apt-get update && apt-get install -y --no-install-recommends build-essential cmake clang lld libclang-dev llvm-dev \
    && rm -rf /var/lib/apt/lists/*
# btls-sys compiles BoringSSL's very large FIPS C++ module. Docker's available
# memory may be far below its reported CPU count, so the default Cargo and
# CMake parallelism can trigger an OOM-killed cc1plus (exit code 101).
# Serialize the native build by default; larger builders may override Cargo
# parallelism with --build-arg CARGO_BUILD_JOBS=2 after ensuring enough RAM.
ARG CARGO_BUILD_JOBS=1
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS} \
    CMAKE_BUILD_PARALLEL_LEVEL=1 \
    RUSTFLAGS="-C linker=clang -C link-arg=-fuse-ld=lld -C link-arg=-Wl,--threads=1"
COPY Cargo.toml Cargo.lock ./
COPY vendor ./vendor
# Compile the *same pinned dependency graph* with a dummy binary. BuildKit
# can reuse this layer when only application sources change. Keep the bench
# target present because it is explicitly declared in Cargo.toml.
RUN mkdir -p src benches \
    && printf 'fn main() {}\n' > src/main.rs \
    && printf 'fn main() {}\n' > benches/memory_sqlite.rs
RUN cargo build --locked --release --features render,stealth
# RUSTFLAGS above also apply to dependency build scripts: the Obscura/V8
# build-script link can exhaust small builders before the final app is reached.
# Build the actual application using the already compiled dependency artifacts.
COPY build.rs ./
COPY provider-dom ./provider-dom
COPY src ./src
COPY benches ./benches
# Only the final application compilation sees immutable build provenance; the
# cached dependency layer above is independent of checkout and timestamp.
ARG CHAT_GATEWAY_SOURCE_SHA=unknown
ARG CHAT_GATEWAY_BUILD_TIMESTAMP=unknown
ENV CHAT_GATEWAY_SOURCE_SHA=${CHAT_GATEWAY_SOURCE_SHA} \
    CHAT_GATEWAY_BUILD_TIMESTAMP=${CHAT_GATEWAY_BUILD_TIMESTAMP}
# Force an application rebuild even if the cached layer contains a dummy main.
# CI reuses this exact command for the tighter final-link memory regression.
COPY scripts/docker-release-link.sh /usr/local/bin/chat-gateway-release-link
RUN bash /usr/local/bin/chat-gateway-release-link
RUN mkdir -p /app/data /app/sessions && chown -R 65532:65532 /app/data /app/sessions

FROM gcr.io/distroless/cc:nonroot
ARG CHAT_GATEWAY_SOURCE_SHA=unknown
ARG CHAT_GATEWAY_BUILD_TIMESTAMP=unknown
LABEL org.opencontainers.image.revision=${CHAT_GATEWAY_SOURCE_SHA} \
      org.opencontainers.image.created=${CHAT_GATEWAY_BUILD_TIMESTAMP}
WORKDIR /app
# This native-only image supports the extension relay, not embedded Chromium.
# See browser-login/README.md for the separately supported Replit-native runtime.
# Browser admission also checks for worker assets; overriding this cannot enable
# an incomplete runtime.
ENV CHAT_GATEWAY_EMBEDDED_BROWSER=disabled
# Provider pages are rendered to drive chats, never shown: draw CSS animations
# at their resting state so they never trigger restyles (#1918). Set `live` to
# advance them with document time instead.
ENV CHAT_GATEWAY_RENDER_ANIMATIONS=settled
COPY --from=builder --chown=nonroot:nonroot /app/target/release/chat-gateway-rs /usr/local/bin/chat-gateway-rs
COPY --from=builder --chown=nonroot:nonroot /app/data /app/data
COPY --from=builder --chown=nonroot:nonroot /app/sessions /app/sessions
COPY --chown=nonroot:nonroot config.example.yaml /config.example.yaml
VOLUME ["/app/data", "/app/sessions"]
EXPOSE 8080
# Mount a real config at /config.yaml and pass --config /config.yaml.
# On Linux, use --network host to preserve the gateway's loopback-only bind.
ENTRYPOINT ["/usr/local/bin/chat-gateway-rs"]
