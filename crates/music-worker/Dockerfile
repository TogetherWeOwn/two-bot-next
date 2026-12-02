FROM rust:1.100-trixie@sha256:e84068000361bf3d4a5ba2b7647f62893528b1eb9f847d7a23b493f5ce8ea254 AS builder
RUN apt-get update && apt-get install -y --no-install-recommends cmake \
    libssl-dev=3.5.9-1~deb13u1 nlohmann-json3-dev=3.11.3-2.1
WORKDIR /native
# Discord libdave v1.3.0/cpp and the MLS++ revision in its OpenSSL 3 overlay.
ADD --checksum=sha256:7e1e3950e3b87bec716db21a7ded4521674988b97319e8a192045127e4d601a3 https://codeload.github.com/discord/libdave/tar.gz/b5463c443df74db75a713c775b09a847621e6d62 libdave.tar.gz
ADD --checksum=sha256:7a9d6318627e548903bc65c3dc5a4de4a90290983efea9a49af8561ed3f999f5 https://codeload.github.com/cisco/mlspp/tar.gz/1cc50a124a3bc4e143a787ec934280dc70c1034d mlspp.tar.gz
RUN mkdir mlspp libdave \
    && tar -xf mlspp.tar.gz --strip-components=1 -C mlspp \
    && tar -xf libdave.tar.gz --strip-components=1 -C libdave \
    && sed -i '/^add_subdirectory(mls_\(ds\|vectors\))$/d' mlspp/lib/CMakeLists.txt \
    && cmake -S mlspp -B mls-build -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/opt/dave \
        -DCMAKE_POSITION_INDEPENDENT_CODE=ON -DDISABLE_GREASE=ON -DMLS_CXX_NAMESPACE=mlspp \
    && cmake --build mls-build --parallel 2 && cmake --install mls-build \
    && cmake -S libdave/cpp -B dave-build -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/opt/dave \
        -DCMAKE_PREFIX_PATH=/opt/dave -DBUILD_SHARED_LIBS=ON -DPERSISTENT_KEYS=OFF \
    && cmake --build dave-build --parallel 2 && cmake --install dave-build \
    && cp mlspp/LICENSE /opt/dave/licenses/mlspp \
    && cp /usr/share/doc/nlohmann-json3-dev/copyright /opt/dave/licenses/nlohmann-json
WORKDIR /app
COPY . .
RUN CARGO_PROFILE_RELEASE_STRIP=none cargo build --release --locked -p music-worker

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:e792ab3d241a468a4fd7519ddbbebe66b49b5f365771716ea688ad40b6c6f1c2
USER 65532:65532
COPY --from=builder /opt/dave/lib/libdave.so /opt/dave/lib/libdave.so
COPY --from=builder /opt/dave/licenses /opt/dave/licenses
COPY --from=builder /app/target/release/music-worker /music-worker
EXPOSE 8080
ENTRYPOINT ["/music-worker"]
