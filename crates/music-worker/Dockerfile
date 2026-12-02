FROM rust:1.100-trixie@sha256:e84068000361bf3d4a5ba2b7647f62893528b1eb9f847d7a23b493f5ce8ea254 AS builder
RUN apt-get update && apt-get install -y --no-install-recommends cmake
WORKDIR /app
COPY . .
RUN CARGO_PROFILE_RELEASE_STRIP=none cargo build --release --locked -p music-worker

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:e792ab3d241a468a4fd7519ddbbebe66b49b5f365771716ea688ad40b6c6f1c2
USER 65532:65532
COPY --from=builder /app/target/release/music-worker /music-worker
EXPOSE 8080
ENTRYPOINT ["/music-worker"]
