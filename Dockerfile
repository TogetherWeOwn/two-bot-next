# two-bot-next: single always-on Cloudflare Container (ADR 0001).
# Multi-stage: the builder needs the full Rust toolchain; the runtime image
# carries the release binary on distroless/base-nossl (glibc, CA trust data)
# plus official Trixie libgcc-s1/gcc-14-base from the builder. No zlib, shell,
# package manager or OpenSSL CLI. rustls uses platform/webpki
# roots, not OpenSSL. PID 1 receives the Container SIGTERM via the exec form.
#
# Multi-platform manifest digests keep tag names readable for Dependabot while
# making both stages immutable. The builder and distroless runtime are both
# Debian 13 (trixie), so the binary links against the same glibc it runs on.
FROM rust:1.100-trixie@sha256:e84068000361bf3d4a5ba2b7647f62893528b1eb9f847d7a23b493f5ce8ea254 AS builder

WORKDIR /app

# Dependency layer first: manifests alone maximise cache hits.
COPY Cargo.toml Cargo.lock ./
COPY crates/core/Cargo.toml crates/core/
COPY crates/discord/Cargo.toml crates/discord/
COPY crates/bot/Cargo.toml crates/bot/
COPY crates/cutover/Cargo.toml crates/cutover/
COPY crates/store/Cargo.toml crates/store/
COPY crates/testsupport/Cargo.toml crates/testsupport/
COPY crates/voice-probe/Cargo.toml crates/voice-probe/
COPY crates/music-core/Cargo.toml crates/music-core/
COPY crates/music-audio/Cargo.toml crates/music-audio/
COPY crates/music-nntune/Cargo.toml crates/music-nntune/
COPY crates/music-worker/Cargo.toml crates/music-worker/
COPY crates/music-worker-dave/Cargo.toml crates/music-worker-dave/
COPY crates/sqlx/Cargo.toml crates/sqlx/
RUN mkdir -p src crates/core/src crates/discord/src crates/bot/src crates/cutover/src crates/store/src crates/testsupport/src crates/voice-probe/src crates/music-core/src crates/music-audio/src crates/music-nntune/src crates/music-worker/src crates/music-worker-dave/src crates/sqlx/src \
    && echo '' > src/lib.rs \
    && echo 'fn main(){}' > crates/bot/src/main.rs \
    && echo '' > crates/core/src/lib.rs \
    && echo '' > crates/discord/src/lib.rs \
    && echo '' > crates/cutover/src/lib.rs \
    && echo '' > crates/store/src/lib.rs \
    && echo '' > crates/testsupport/src/lib.rs \
    && echo '' > crates/music-core/src/lib.rs \
    && echo '' > crates/voice-probe/src/lib.rs \
    && echo 'fn main(){}' > crates/voice-probe/src/main.rs \
    && echo '' > crates/music-audio/src/lib.rs \
    && echo '' > crates/music-nntune/src/lib.rs \
    && echo '' > crates/music-worker/src/lib.rs \
    && echo '' > crates/music-worker-dave/src/lib.rs \
    && echo '' > crates/sqlx/src/lib.rs \
    && cargo fetch --locked

# Real sources; release profile (opt-level=z, lto, strip) fits `lite` 256 MiB (ADR 0001).
COPY . .
ENV AWS_LC_SYS_USE_SYSTEM=0
# Non-secret build provenance, compiled into readiness (not a runtime override).
ARG BOT_BUILD_REVISION=unknown
ARG BOT_BUILD_ID=unknown
ARG BOT_DEPLOY_ID=unknown
# Pack relative ELF relocations in the shipped executable. Both stages use
# Trixie glibc, whose dynamic loader supports DT_RELR.
RUN cargo rustc --release --locked --package two-bot --bin two-bot -- -C link-arg=-Wl,-z,pack-relative-relocs

# Compose only the GCC runtime needed by the binary, from the immutable
# official Trixie builder. Keep native package/source/version metadata for
# scanners, with native checksums for only the copied files; no package is
# installed, modified or relabelled.
RUN . /etc/os-release && test "$VERSION_CODENAME" = trixie \
    && mkdir -p /runtime-root/var/lib/dpkg/status.d \
    && for package in libgcc-s1 gcc-14-base; do \
         test "$(dpkg-query -W -f='${Status}' "$package")" = 'install ok installed' \
         && test "$(dpkg-query -W -f='${source:Package}' "$package")" = gcc-14 \
         && dpkg-query -s "$package" > "/runtime-root/var/lib/dpkg/status.d/$package" \
         && cp -L --parents "/usr/share/doc/$package/copyright" /runtime-root/ \
         || exit 1; \
       done \
    && libgcc="$(dpkg-query -L libgcc-s1 | grep '/libgcc_s.so.1$')" \
    && test -f "$libgcc" \
    && cp -L --parents "$libgcc" /runtime-root/ \
    && for package in libgcc-s1 gcc-14-base; do \
         dpkg-query --control-show "$package" md5sums > "/runtime-$package.md5sums" \
         && while read -r checksum path; do \
              if test -f "/runtime-root/$path"; then printf '%s  %s\n' "$checksum" "$path"; fi; \
            done < "/runtime-$package.md5sums" > "/runtime-root/var/lib/dpkg/status.d/$package.md5sums" \
         && test -s "/runtime-root/var/lib/dpkg/status.d/$package.md5sums" \
         || exit 1; \
       done \
    && (cd /runtime-root && md5sum -c var/lib/dpkg/status.d/*.md5sums)

# The base provides glibc, CA trust data and uid/gid 65532. Add only the
# official libgcc library, copyright files and truthful status.d records.
FROM gcr.io/distroless/base-nossl-debian13:nonroot@sha256:4006ac92504be607b70de01d1f64f38288c69fcd8faa820f6d3aed266ea32ac5 AS runtime

# Non-secret build provenance (main #137/#156), recorded as image labels.
ARG BOT_BUILD_REVISION=unknown
ARG BOT_BUILD_ID=unknown
ARG BOT_DEPLOY_ID=unknown
LABEL org.opencontainers.image.revision=$BOT_BUILD_REVISION \
      com.togetherweown.build-id=$BOT_BUILD_ID \
      com.togetherweown.deploy-id=$BOT_DEPLOY_ID

# Non-root user: the bot never needs container root.
USER 65532:65532
WORKDIR /home/nonroot

COPY --from=builder /runtime-root/ /
COPY --from=builder --chown=65532:65532 /app/target/release/two-bot ./two-bot

# Liveness + readiness (also the DO keepalive targets, see wrangler/).
EXPOSE 8080
ENV LISTEN_ADDR=0.0.0.0:8080 LOG_FORMAT=json

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/home/nonroot/two-bot", "--healthcheck"]

ENTRYPOINT ["/home/nonroot/two-bot"]
