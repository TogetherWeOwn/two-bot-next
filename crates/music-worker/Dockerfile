FROM rust:1.100-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86 AS native-builder
# Build aws-lc-sys from its bundled, lockfile-pinned sources, never a system AWS-LC.
ENV AWS_LC_SYS_USE_SYSTEM=0
WORKDIR /native
# Keep the signed package indexes at the snapshot that contains these versions.
RUN sed -Ei 's@http://deb.debian.org/(debian[^ ]*)@https://snapshot.debian.org/archive/\1/20261202T000000Z@' /etc/apt/sources.list.d/debian.sources \
    && apt-get -o Acquire::Check-Valid-Until=false update \
    && apt-get install -y --no-install-recommends cmake=3.25.1-1 libssl-dev=3.0.22-1~deb12u2 nlohmann-json3-dev=3.11.2-2 \
    && apt-get download libssl3=3.0.22-1~deb12u2 \
    && dpkg-deb --extract libssl3_*.deb /openssl-runtime \
    && mkdir -p /openssl-runtime/var/lib/dpkg/status.d \
    && dpkg-query -s libssl3 > /openssl-runtime/var/lib/dpkg/status.d/libssl3
# Discord libdave v1.3.0/cpp and the MLS++ revision in its OpenSSL 3 overlay.
ADD --checksum=sha256:7e1e3950e3b87bec716db21a7ded4521674988b97319e8a192045127e4d601a3 https://codeload.github.com/discord/libdave/tar.gz/b5463c443df74db75a713c775b09a847621e6d62 libdave.tar.gz
ADD --checksum=sha256:7a9d6318627e548903bc65c3dc5a4de4a90290983efea9a49af8561ed3f999f5 https://codeload.github.com/cisco/mlspp/tar.gz/1cc50a124a3bc4e143a787ec934280dc70c1034d mlspp.tar.gz
# One 256 KiB voice gateway message can cost far more than its size to decode. The MLS++
# patch refuses a tree past 8191 nodes, every non-basic credential (#3019), a Commit past
# 4096 proposals (#3331) and malformed unmerged leaves, which are quadratic to validate.
# The libdave patch checks each proposal before it decodes the next (#3669). The second
# MLS++ patch lets a member who joined in a leaf that someone else left apply the next
# commit (#3726). The tests after the build prove all of this.
COPY crates/music-worker/native/*.patch /native-patches/
RUN mkdir mlspp libdave \
    && tar -xf mlspp.tar.gz --strip-components=1 -C mlspp \
    && tar -xf libdave.tar.gz --strip-components=1 -C libdave \
    && patch -p1 --fuzz=0 -d mlspp < /native-patches/mlspp-ratchet-tree-limit.patch \
    && patch -p1 --fuzz=0 -d mlspp < /native-patches/mlspp-unmerged-leaf-decap.patch \
    && patch -p1 --fuzz=0 -d libdave < /native-patches/libdave-proposal-list-limit.patch \
    && sed -i '/^add_subdirectory(mls_\(ds\|vectors\))$/d' mlspp/lib/CMakeLists.txt \
    && cmake -S mlspp -B mls-build -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/opt/dave \
        -DCMAKE_POSITION_INDEPENDENT_CODE=ON -DDISABLE_GREASE=ON -DMLS_CXX_NAMESPACE=mlspp \
    && cmake --build mls-build --parallel 2 && cmake --install mls-build \
    && cmake -S libdave/cpp -B dave-build -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/opt/dave \
        -DCMAKE_PREFIX_PATH=/opt/dave -DBUILD_SHARED_LIBS=ON -DPERSISTENT_KEYS=OFF \
    && cmake --build dave-build --parallel 2 && cmake --install dave-build \
    && cp mlspp/LICENSE /opt/dave/licenses/mlspp \
    && cp /usr/share/doc/nlohmann-json3-dev/copyright /opt/dave/licenses/nlohmann-json
COPY crates/music-worker/native/ratchet_tree_limit_test.cc /native-patches/
RUN g++ -std=c++17 -I/opt/dave/include/mlspp /native-patches/ratchet_tree_limit_test.cc -o ratchet-tree-limit-test \
        -L/opt/dave/lib -L/opt/dave/lib64 -lmlspp -lbytes -lhpke -ltls_syntax -lssl -lcrypto \
    && ./ratchet-tree-limit-test
COPY crates/music-worker/native/dave_proposal_list_test.cc /native-patches/
RUN g++ -std=c++17 -I/opt/dave/include -I/opt/dave/include/mlspp /native-patches/dave_proposal_list_test.cc -o dave-proposal-list-test \
        -L/opt/dave/lib -L/opt/dave/lib64 -ldave -lmlspp -lbytes -lhpke -ltls_syntax -lssl -lcrypto \
    && LD_LIBRARY_PATH=/opt/dave/lib ./dave-proposal-list-test
COPY crates/music-worker/native/dave_vacated_leaf_test.cc /native-patches/
RUN g++ -std=c++17 -I/opt/dave/include -I/opt/dave/include/mlspp /native-patches/dave_vacated_leaf_test.cc -o dave-vacated-leaf-test \
        -L/opt/dave/lib -L/opt/dave/lib64 -ldave -lmlspp -lbytes -lhpke -ltls_syntax -lssl -lcrypto \
    && LD_LIBRARY_PATH=/opt/dave/lib ./dave-vacated-leaf-test

FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f AS base

# Keep only the base files the worker opens at run time. glibc loads libnss_compat because
# nsswitch.conf names it, so ldd does not list it. Fixed timestamps keep this
# layer's digest the same across builds, so a deploy can reuse it.
FROM native-builder AS native-files
COPY --from=base / /base/
RUN mkdir /runtime-root && cd /base && lib=lib/x86_64-linux-gnu \
    && cp -a --parents lib64 "$lib/ld-linux-x86-64.so.2" "$lib/libc.so.6" "$lib/libm.so.6" \
         "$lib/libgcc_s.so.1" "$lib/libnss_compat.so.2" \
         "usr/$lib/libstdc++.so.6" "$(realpath --relative-to=. "usr/$lib/libstdc++.so.6")" \
         etc/debian_version etc/group etc/host.conf etc/nsswitch.conf etc/os-release etc/passwd \
         etc/ssl/certs/ca-certificates.crt usr/lib/os-release home/nonroot root run tmp var/tmp /runtime-root/ \
    && cp -a --parents usr/share/doc/gcc-12-base/copyright usr/share/doc/libgcc-s1 'usr/share/doc/libstdc++6' /runtime-root/ \
    && for package in base-files ca-certificates gcc-12-base libc6 libgcc-s1 'libstdc++6'; do \
         cp -a --parents "usr/share/doc/$package/copyright" "var/lib/dpkg/status.d/$package" /runtime-root/ \
         && while read -r checksum path; do \
              if test -f "/runtime-root/$path"; then printf '%s  %s\n' "$checksum" "$path"; fi; \
            done < "var/lib/dpkg/status.d/$package.md5sums" > "/runtime-root/var/lib/dpkg/status.d/$package.md5sums" \
         || exit 1; \
       done \
    && (cd /openssl-runtime && cp -a --parents "usr/$lib/libcrypto.so.3" usr/share/doc/libssl3/copyright \
         var/lib/dpkg/status.d/libssl3 /runtime-root/) \
    && (cd / && cp -a --parents opt/dave/lib/libdave.so opt/dave/licenses /runtime-root/) \
    && strip --strip-unneeded /runtime-root/opt/dave/lib/libdave.so \
    && grep -oh 'usr/share/common-licenses/[A-Za-z0-9.-]*[A-Za-z0-9]' /runtime-root/usr/share/doc/*/copyright \
         | sort -u | xargs cp -a --parents -t /runtime-root \
    && find /runtime-root -exec touch --no-dereference --date=@0 {} +

FROM scratch AS native-runtime
USER 65532:65532
ENV PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
COPY --from=native-files /runtime-root/ /
WORKDIR /home/nonroot

FROM native-builder AS worker-builder
WORKDIR /app
COPY . .
RUN cargo build --release --locked -p music-worker

FROM native-runtime
COPY --from=worker-builder /app/target/release/music-worker /music-worker
EXPOSE 8080
ENTRYPOINT ["/music-worker"]
