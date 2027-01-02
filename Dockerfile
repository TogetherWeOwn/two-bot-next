FROM rust:1.100-trixie@sha256:e84068000361bf3d4a5ba2b7647f62893528b1eb9f847d7a23b493f5ce8ea254 AS builder

WORKDIR /app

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

COPY . .
ENV AWS_LC_SYS_USE_SYSTEM=0
ARG BOT_BUILD_REVISION=unknown
ARG BOT_BUILD_ID=unknown
ARG BOT_DEPLOY_ID=unknown
# Pack relative ELF relocations and enable linker string-tail merging in the
# shipped executable. Both stages use Trixie glibc, whose dynamic loader
# supports DT_RELR. Keep the crate, version and file in diagnostics without
# embedding the builder's registry directory and index hash in dependency paths.
# Tell LLD which addresses matter so it can fold identical functions
# without merging functions that need distinct addresses.
RUN set -- "$CARGO_HOME"/registry/src/index.crates.io-* \
    && test "$#" -eq 1 && test -d "$1" \
    && RUSTFLAGS="--remap-path-prefix=$1=dep --remap-path-prefix=/app=." \
       cargo rustc --release --locked --package two-bot --bin two-bot -- \
         -C link-arg=-Wl,-z,pack-relative-relocs -C link-arg=-Wl,-O2 \
         -C llvm-args=-addrsig -C link-arg=-Wl,--icf=safe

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

FROM gcr.io/distroless/base-nossl-debian13:nonroot@sha256:4006ac92504be607b70de01d1f64f38288c69fcd8faa820f6d3aed266ea32ac5 AS base

# Keep only the base files the bot opens at run time. glibc loads libnss_compat because
# nsswitch.conf names it, so ldd does not list it. Fixed timestamps keep this
# layer's digest the same across builds, so a deploy can reuse it.
FROM builder AS runtime-files
COPY --from=base / /base/
RUN cd /base && lib=usr/lib/x86_64-linux-gnu \
    && cp -a --parents lib lib64 usr/lib64/ld-linux-x86-64.so.2 "$lib/ld-linux-x86-64.so.2" \
         "$lib/libc.so.6" "$lib/libm.so.6" "$lib/libnss_compat.so.2" \
         etc/debian_version etc/group etc/host.conf etc/nsswitch.conf etc/os-release etc/passwd \
         etc/ssl/certs/ca-certificates.crt usr/lib/os-release home/nonroot root run tmp var/tmp /runtime-root/ \
    && for package in base-files ca-certificates libc6; do \
         cp -a --parents "usr/share/doc/$package/copyright" "var/lib/dpkg/status.d/$package" /runtime-root/ \
         && while read -r checksum path; do \
              if test -f "/runtime-root/$path"; then printf '%s  %s\n' "$checksum" "$path"; fi; \
            done < "var/lib/dpkg/status.d/$package.md5sums" > "/runtime-root/var/lib/dpkg/status.d/$package.md5sums" \
         || exit 1; \
       done \
    && grep -oh 'usr/share/common-licenses/[A-Za-z0-9.-]*[A-Za-z0-9]' /runtime-root/usr/share/doc/*/copyright \
         | sort -u | xargs cp -a --parents -t /runtime-root \
    && find /runtime-root -exec touch --no-dereference --date=@0 {} +

FROM scratch AS runtime

ARG BOT_BUILD_REVISION=unknown
ARG BOT_BUILD_ID=unknown
ARG BOT_DEPLOY_ID=unknown
LABEL org.opencontainers.image.revision=$BOT_BUILD_REVISION \
      com.togetherweown.build-id=$BOT_BUILD_ID \
      com.togetherweown.deploy-id=$BOT_DEPLOY_ID

USER 65532:65532
ENV PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt

COPY --from=runtime-files /runtime-root/ /
WORKDIR /home/nonroot
COPY --from=builder --chown=65532:65532 /app/target/release/two-bot ./two-bot

EXPOSE 8080
ENV LISTEN_ADDR=0.0.0.0:8080 LOG_FORMAT=json

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/home/nonroot/two-bot", "--healthcheck"]

# PID 1 receives the Container SIGTERM via the exec form.
ENTRYPOINT ["/home/nonroot/two-bot"]
