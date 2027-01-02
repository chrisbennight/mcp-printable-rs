# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183

ARG SOURCE_REVISION=unknown

# Builder: compile printable-server against the pinned toolchain. Every
# workspace member is copied because cargo must parse each one to build one
# crate, along with the files outside crates/ that the sources embed. Nothing
# else enters this stage, so add-on, worker-script and documentation edits
# reuse the compiled binaries. manifold3d compiles its C++ library from source
# on first build, so the builder needs cmake + a C++ toolchain + git (the same
# deps the CI installs).
FROM rust:1.97-trixie@sha256:b1b3c9c0d921d7fa0a6d1f9ec7e4eab87f8c8ec97644c3d791450f131dec813f AS rust-tools
WORKDIR /app
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake g++ git curl xz-utils \
 && rm -rf /var/lib/apt/lists/*
# cargo-auditable 0.7.7, pinned by release tag and checksum.
RUN curl --fail --location --proto '=https' --tlsv1.2 \
      --retry 8 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 600 \
      --output /tmp/cargo-auditable.tar.xz \
      https://github.com/rust-secure-code/cargo-auditable/releases/download/v0.7.7/cargo-auditable-x86_64-unknown-linux-gnu.tar.xz \
 && echo '4c8d3b08c3c34e9f2333367224dbbfb4aab68067698b43de59fe19aded3416dd  /tmp/cargo-auditable.tar.xz' | sha256sum --check --strict \
 && tar -xJf /tmp/cargo-auditable.tar.xz --strip-components=1 -C /usr/local/bin \
      cargo-auditable-x86_64-unknown-linux-gnu/cargo-auditable \
 && rm /tmp/cargo-auditable.tar.xz
# cargo-chef reduces the workspace manifests to a recipe, so dependencies
# compile in their own layer and stay reusable while only workspace sources
# change. Version 0.1.78 is pinned by release tag and checksum.
RUN curl --fail --location --proto '=https' --tlsv1.2 \
      --retry 8 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 600 \
      --output /tmp/cargo-chef.tar.xz \
      https://github.com/LukeMathWalker/cargo-chef/releases/download/v0.1.78/cargo-chef-x86_64-unknown-linux-gnu.tar.xz \
 && echo '70ef940ef90d04d122f0176fdb8d6c39069191b484a1eaa29b327370c2e1c3c0  /tmp/cargo-chef.tar.xz' | sha256sum --check --strict \
 && tar -xJf /tmp/cargo-chef.tar.xz --strip-components=1 -C /usr/local/bin \
      cargo-chef-x86_64-unknown-linux-gnu/cargo-chef \
 && rm /tmp/cargo-chef.tar.xz

FROM rust-tools AS recipe
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN cargo chef prepare --recipe-path recipe.json

FROM rust-tools AS build

# Where crates come from. Cargo reads no environment variable for a mirror, so
# unlike pip or npm it cannot simply be told: the redirect has to be a config
# file, written below from this value. The name stays outside cargo's own
# CARGO_ namespace deliberately - cargo maps CARGO_REGISTRY_INDEX onto its
# removed registry.index key and aborts every invocation, and an ARG reaches
# RUN as an environment variable, so that spelling would break the build it was
# meant to route.
#
# Left unsupplied it stays unset, no file is written, and cargo resolves from
# crates.io. That fallback is what keeps this image buildable away from the
# network the proxy lives on.
ARG CRATES_INDEX_URL

# Source replacement rather than an additional registry: it redirects the
# existing crates.io source instead of introducing a second one, so Cargo.lock
# goes on naming crates-io and stays resolvable from the public index. Written
# before dependencies are fetched; the copied paths never include .cargo.
RUN if [ -n "${CRATES_INDEX_URL}" ]; then \
      mkdir -p .cargo && \
      printf '\n[source.crates-io]\nreplace-with = "mirror"\n\n[source.mirror]\nregistry = "%s"\n' \
        "${CRATES_INDEX_URL}" >> .cargo/config.toml; \
    fi
COPY --from=recipe /app/recipe.json recipe.json
RUN cargo chef cook --release --locked --recipe-path recipe.json --bin printable-server --bin printable-geometry-worker --bin printable-cad-worker --bin printable-slicer-worker --bin printable-recon-worker

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
COPY skills skills
COPY acceptance/products acceptance/products
COPY smoke/expected-tools.txt smoke/expected-tools.txt
RUN cargo auditable build --release --locked --bin printable-server --bin printable-geometry-worker --bin printable-cad-worker --bin printable-slicer-worker --bin printable-recon-worker
RUN strip target/release/printable-server target/release/printable-geometry-worker || true

# CI exports the MCP smoke driver from the same Trixie build environment as
# the runtime image. It is never copied into the production stage.
FROM build AS smoke-build
RUN cargo build --release --locked --bin printable-smoke
RUN strip target/release/printable-smoke || true

FROM scratch AS smoke-export
COPY --from=smoke-build /app/target/release/printable-smoke /printable-smoke

# Keep the same CPython ABI as Orca's embedded interpreter.
FROM python:3.12.16-slim-trixie@sha256:c0f2c86bffc717a7b42cb53ff6022ff5f51f25f355ef496fca4b06b316e78fcd AS slicer-python
RUN install -D /usr/local/bin/python3.12 /orca-python/bin/python3.12 \
 && install -D /usr/local/lib/libpython3.12.so.1.0 /orca-python/lib/libpython3.12.so.1.0 \
 && install -m 0644 /usr/local/lib/libpython3.so /orca-python/lib/libpython3.so \
 && ln -s python3.12 /orca-python/bin/python3 \
 && ln -s libpython3.12.so.1.0 /orca-python/lib/libpython3.12.so \
 && cp -a /usr/local/lib/python3.12 /orca-python/lib/ \
 && rm -rf /orca-python/lib/python3.12/ensurepip /orca-python/lib/python3.12/site-packages \
 && rm -f /orca-python/lib/python3.12/lib-dynload/_tkinter*.so \
 && test -s /orca-python/lib/python3.12/LICENSE.txt

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS slicer-runtime
RUN apt-get update && apt-get upgrade -y \
 && apt-get install -y --no-install-recommends curl ca-certificates locales tini libopengl0 libglu1-mesa libgtk-3-0 libgstreamer1.0-0 libgstreamer-plugins-base1.0-0 libwebkit2gtk-4.1-0 libsecret-1-0 libmspack0 libsm6 xvfb xauth libgl1-mesa-dri \
      libbz2-1.0 libcrypt1 libdb5.3t64 libffi8 libgdbm6t64 liblzma5 libncursesw6 libreadline8t64 libsqlite3-0 libssl3t64 libuuid1 libzstd1 zlib1g \
 && localedef -i en_US -f UTF-8 en_US.UTF-8 \
 && rm -rf /var/lib/apt/lists/*
# Extracted modes depend on the AppImage runtime embedded in each build, so the
# bundle is made readable and traversable for the unprivileged worker explicitly.
# OrcaSlicer local-2.5.4-79d61e4.
RUN curl --fail --location --proto '=https' --tlsv1.2 \
      --retry 8 --retry-all-errors --connect-timeout 15 --max-time 600 --retry-max-time 1200 \
      --output /tmp/orca.AppImage https://github.com/chrisbennight/OrcaSlicer/releases/download/local-2.5.4-79d61e4/OrcaSlicer_Linux_AppImage_Ubuntu2404_local-2.5.4-79d61e4.AppImage \
 && echo '8b6629e621cd36b6c570bba0d59a2518e4886133f6be9f6bf6f2488db9c17447  /tmp/orca.AppImage' | sha256sum --check --strict \
 && chmod 0755 /tmp/orca.AppImage && cd /opt && /tmp/orca.AppImage --appimage-extract >/dev/null \
 && mv squashfs-root orca && rm /tmp/orca.AppImage \
 && rm -rf /opt/orca/resources/web /opt/orca/lib/python \
 && rm /opt/orca/lib/orca-runtime/libpython3.12.so.1.0 \
 && chmod -R u=rwX,go=rX /opt/orca \
 && useradd --uid 10001 --create-home --shell /usr/sbin/nologin app
COPY --from=slicer-python /orca-python /opt/orca/lib/python
RUN ln -s ../python/lib/libpython3.12.so.1.0 /opt/orca/lib/orca-runtime/libpython3.12.so.1.0 \
 && /opt/orca/lib/python/bin/python3.12 -Es -c 'import bz2, ctypes, lzma, sqlite3, ssl, sys, zlib; assert sys.version_info[:3] == (3, 12, 16)'
# Orca loads its bundled OPC caches. The worker resolves overrides against the
# JSON presets from the same source revision in a separate directory.
RUN orca_source=79d61e47701cf6517c4b1437a6a229a4140a6722 \
 && curl --fail --location --proto '=https' --tlsv1.2 \
      --retry 8 --retry-all-errors --connect-timeout 15 --max-time 600 --retry-max-time 1200 \
      --output /tmp/orca-source.tar.gz "https://github.com/chrisbennight/OrcaSlicer/archive/${orca_source}.tar.gz" \
 && echo 'c626a8615218a0f33c1078e8224216c6fab98180e1a4d335526f2778d8fc37bc  /tmp/orca-source.tar.gz' | sha256sum --check --strict \
 && install -d /opt/orca-worker-profiles \
 && tar -xzf /tmp/orca-source.tar.gz -C /opt/orca-worker-profiles --strip-components=3 \
      "OrcaSlicer-${orca_source}/resources/profiles/BBL" \
      "OrcaSlicer-${orca_source}/resources/profiles/BBL.json" \
      "OrcaSlicer-${orca_source}/resources/flush/flush_data_dual_standard.txt" \
      "OrcaSlicer-${orca_source}/resources/profiles/OrcaFilamentLibrary" \
 && rm /tmp/orca-source.tar.gz
COPY --from=build /app/target/release/printable-slicer-worker /usr/local/bin/printable-slicer-worker
COPY --from=build /app/target/release/printable-geometry-worker /usr/local/bin/printable-geometry-worker
COPY release/notices/orca /opt/orca/licenses
COPY --chmod=0755 scripts/orca-headless /usr/local/bin/orca-headless
ENV PRINTABLE_SLICER_BIN=/usr/local/bin/orca-headless
COPY LICENSE /usr/share/doc/printable/LICENSE
# Declared here so the per-commit revision leaves earlier layers cacheable.
ARG SOURCE_REVISION
ARG SOURCE_REPOSITORY=https://github.com/chrisbennight/mcp-printable-rs
LABEL org.opencontainers.image.source="${SOURCE_REPOSITORY}" \
      org.opencontainers.image.revision="${SOURCE_REVISION}" \
      org.printable.role="slicer-worker"
USER 10001
EXPOSE 8003
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/printable-slicer-worker", "--healthcheck"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/printable-slicer-worker"]

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS cad-runtime
RUN apt-get update && apt-get upgrade -y \
 && apt-get install -y --no-install-recommends python3-venv libgl1 libxrender1 libglib2.0-0 libgomp1 tini ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && python3 -m venv /opt/cad
COPY cad/requirements.txt /opt/printable/cad/requirements.txt
RUN /opt/cad/bin/pip install --no-cache-dir -r /opt/printable/cad/requirements.txt
COPY cad/build.py cad/step.py cad/inspection.py cad/model.py cad/questions.py cad/delivery.py /opt/printable/cad/
COPY --from=build /app/target/release/printable-cad-worker /usr/local/bin/printable-cad-worker
COPY LICENSE /usr/share/doc/printable/LICENSE
RUN useradd --uid 10001 --create-home --shell /usr/sbin/nologin app
# Declared here so the per-commit revision leaves earlier layers cacheable.
ARG SOURCE_REVISION
ARG SOURCE_REPOSITORY=https://github.com/chrisbennight/mcp-printable-rs
LABEL org.opencontainers.image.source="${SOURCE_REPOSITORY}" \
      org.opencontainers.image.revision="${SOURCE_REVISION}" \
      org.printable.role="cad-worker"
USER 10001
EXPOSE 8001
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/printable-cad-worker", "--healthcheck"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/printable-cad-worker"]

# Photograph jobs: FLAME reconstruction with PyTorch, the network definitions
# and MediaPipe's face landmarker, Marigold V2 depth estimation with the
# diffusers model definitions, and Pixal3D object generation with its network
# definitions, DINOv3 from transformers and BiRefNet's pinned network code.
# Network checkpoints, the converted Marigold V2 model and the Pixal3D model
# directory are operator-supplied on mounted volumes.
# The default PyTorch index serves CUDA 13.0 builds for NVIDIA hosts. They
# also run on the processor, which is how CI tests the image it publishes.
# OpenCV for the reconstruction worker, built from the hash-pinned
# opencv-python source with core and image processing only. Published OpenCV
# wheels bundle FFmpeg and other media libraries the worker never uses.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS recon-opencv
ARG OPENCV_SOURCE_URL=https://files.pythonhosted.org/packages/1d/99/76b7c80252aa83c1af16393454aafd125a0287101afe8deb0a6821af0e30/opencv_python_headless-5.0.0.93.tar.gz
ARG OPENCV_SOURCE_SHA256=b82f9831daab90b725c7c1ee1b36cb5732c367096ac76d119e64e14eb70d5f3c
RUN apt-get update && apt-get upgrade -y \
 && apt-get install -y --no-install-recommends build-essential cmake ninja-build python3-dev python3-venv ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && python3 -m venv /opt/build
COPY recon/requirements.txt /tmp/recon-requirements.txt
RUN /opt/build/bin/pip install --no-cache-dir --no-deps "$(grep '^numpy==' /tmp/recon-requirements.txt)"
RUN curl --fail --location \
      --retry 8 --retry-all-errors --connect-timeout 15 --max-time 600 --retry-max-time 1200 \
      --output /tmp/opencv.tar.gz "${OPENCV_SOURCE_URL}" \
 && echo "${OPENCV_SOURCE_SHA256}  /tmp/opencv.tar.gz" | sha256sum --check \
 && mkdir /tmp/opencv \
 && tar -xzf /tmp/opencv.tar.gz -C /tmp/opencv --strip-components=1 \
 && cmake -S /tmp/opencv/opencv -B /tmp/opencv-build -G Ninja \
      -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/opt/opencv \
      -DBUILD_LIST=core,imgproc,python3 -DBUILD_SHARED_LIBS=OFF \
      -DBUILD_TESTS=OFF -DBUILD_PERF_TESTS=OFF -DBUILD_DOCS=OFF -DBUILD_EXAMPLES=OFF -DBUILD_opencv_apps=OFF \
      -DWITH_FFMPEG=OFF -DWITH_GSTREAMER=OFF -DWITH_V4L=OFF -DWITH_1394=OFF \
      -DWITH_GTK=OFF -DWITH_QT=OFF -DWITH_OPENGL=OFF -DWITH_VTK=OFF \
      -DWITH_IPP=OFF -DWITH_OPENCL=OFF -DWITH_ADE=OFF -DWITH_PROTOBUF=OFF -DWITH_EIGEN=OFF \
      -DWITH_LAPACK=OFF -DWITH_ITT=OFF -DWITH_OPENEXR=OFF -DWITH_JPEG=OFF -DWITH_PNG=OFF \
      -DWITH_TIFF=OFF -DWITH_WEBP=OFF -DWITH_OPENJPEG=OFF -DWITH_JASPER=OFF -DWITH_AVIF=OFF \
      -DPYTHON3_EXECUTABLE=/opt/build/bin/python -DPYTHON3_LIMITED_API=ON \
      -DOPENCV_PYTHON3_INSTALL_PATH=/opt/opencv-python \
 && cmake --build /tmp/opencv-build \
 && cmake --install /tmp/opencv-build \
 && install -m 0644 /tmp/opencv/opencv/LICENSE /opt/opencv-python/LICENSE-OpenCV

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS recon-base
ARG TORCH_INDEX_URL=https://download.pytorch.org/whl/cu130
RUN apt-get update && apt-get upgrade -y \
 && apt-get install -y --no-install-recommends python3-venv libegl1 libgles2 libglib2.0-0 libgomp1 tini ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && python3 -m venv /opt/recon
RUN /opt/recon/bin/pip install --no-cache-dir --index-url "${TORCH_INDEX_URL}" torch==2.14.1 torchvision==0.29.1
COPY recon/requirements.txt /opt/printable/recon/requirements.txt
RUN /opt/recon/bin/pip install --no-cache-dir --no-deps -r /opt/printable/recon/requirements.txt
RUN curl --fail --location \
      --retry 8 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 600 \
      --output /opt/printable/recon/face_landmarker.task \
      https://storage.googleapis.com/mediapipe-models/face_landmarker/face_landmarker/float16/1/face_landmarker.task \
 && echo '64184e229b263107bc2b804c6625db1341ff2bb731874b0bcc2fe6544e0bc9ff  /opt/printable/recon/face_landmarker.task' | sha256sum --check \
 && curl --fail --location \
      --retry 8 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 600 \
      --output /opt/printable/recon/selfie_multiclass_256x256.tflite \
      https://storage.googleapis.com/mediapipe-models/image_segmenter/selfie_multiclass_256x256/float32/1/selfie_multiclass_256x256.tflite \
 && echo 'c6748b1253a99067ef71f7e26ca71096cd449baefa8f101900ea23016507e0e0  /opt/printable/recon/selfie_multiclass_256x256.tflite' | sha256sum --check
# BiRefNet's network definition (MIT), for background removal, pinned to a
# revision of its published model repository. The worker imports it as plain
# code; its weights are operator-supplied.
ARG BIREFNET_REVISION=e2bf8e4460fc8fa32bba5ea4d94b3233d367b0e4
RUN mkdir -p /opt/printable/recon/vendor/birefnet \
 && curl --fail --location \
      --retry 8 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 600 \
      --output /opt/printable/recon/vendor/birefnet/birefnet.py \
      "https://huggingface.co/ZhengPeng7/BiRefNet/resolve/${BIREFNET_REVISION}/birefnet.py" \
 && echo '208771ae626f653d64128fbf2d6ac9f8e645c5cc5e286258a73ec3322bbfe5ef  /opt/printable/recon/vendor/birefnet/birefnet.py' | sha256sum --check \
 && curl --fail --location \
      --retry 8 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 600 \
      --output /opt/printable/recon/vendor/birefnet/BiRefNet_config.py \
      "https://huggingface.co/ZhengPeng7/BiRefNet/resolve/${BIREFNET_REVISION}/BiRefNet_config.py" \
 && echo 'e7b8c2a74f6cea6a59553d517f71d47f2c1d90e670a13416af17c25fe2f3dc52  /opt/printable/recon/vendor/birefnet/BiRefNet_config.py' | sha256sum --check \
 && touch /opt/printable/recon/vendor/birefnet/__init__.py

# Compile extensions against the same Python, PyTorch and C++ ABI as the worker.
# The CUDA toolkit and extension build tools stay in this intermediate stage. PTX covers newer
# NVIDIA architectures; Ada also has a native binary for the low-memory profile.
FROM nvidia/cuda:13.0.2-devel-ubuntu24.04@sha256:0eee3094c71518ad31d011a594ae6ed6de72959ee07e318cb31cffe71690e90c AS recon-cuda
FROM recon-base AS recon-trellis-build
COPY --from=recon-cuda /usr/local/cuda-13.0 /usr/local/cuda
ENV CUDA_HOME=/usr/local/cuda \
    PATH=/usr/local/cuda/bin:${PATH} \
    TORCH_CUDA_ARCH_LIST="8.0+PTX;8.9" \
    MAX_JOBS=2
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential python3-dev git ninja-build \
 && rm -rf /var/lib/apt/lists/*
ARG TRELLIS_REVISION=75fbf0183001ed9876c8dbb35de6b68552ee08bd
ARG FLEXGEMM_REVISION=6dd94a859c26ee8246888502eada3dd8ad85532e
RUN mkdir -p /src /wheels \
 && git clone https://github.com/microsoft/TRELLIS.2.git /src/trellis2 \
 && git -C /src/trellis2 checkout "${TRELLIS_REVISION}" \
 && test "$(git -C /src/trellis2 rev-parse HEAD)" = "${TRELLIS_REVISION}" \
 && git -C /src/trellis2 submodule update --init o-voxel/third_party/eigen \
 && git clone https://github.com/JeffreyXiang/FlexGEMM.git /src/flexgemm \
 && git -C /src/flexgemm checkout "${FLEXGEMM_REVISION}" \
 && test "$(git -C /src/flexgemm rev-parse HEAD)" = "${FLEXGEMM_REVISION}"
COPY recon/trellis-low-memory.patch /tmp/trellis-low-memory.patch
RUN git -C /src/trellis2 apply --check /tmp/trellis-low-memory.patch \
 && git -C /src/trellis2 apply /tmp/trellis-low-memory.patch
COPY recon/build_trellis.py /tmp/build_trellis.py
RUN /opt/recon/bin/python /tmp/build_trellis.py /src
RUN mkdir /notices \
 && cp /src/trellis2/LICENSE /notices/TRELLIS2-MIT.txt \
 && cp /src/flexgemm/LICENSE /notices/FlexGEMM-MIT.txt \
 && cp /src/trellis2/o-voxel/third_party/eigen/COPYING.* /notices/

# Photograph geometry model code at the revisions the depth benchmark measured
# (evidence/depth-benchmark.md). The worker imports it as plain code from
# /opt/printable/recon/vendor; weights are prepared at run time. MoGe-3 needs a
# newer, Triton-only FlexGEMM than TRELLIS.2, so that copy has its own directory.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS recon-geometry-code
RUN apt-get update \
 && apt-get install -y --no-install-recommends git ca-certificates \
 && rm -rf /var/lib/apt/lists/*
ARG MOGE_REVISION=74fbce054ebed49800de42d0ad0e83495065719a
ARG UTILS3D_MOGE_REVISION=62f09d58509485564e24d5d9f6aac9ee9ebc0c37
ARG MOGE_FLEXGEMM_REVISION=b2fadb29d41846c7981ade6801ffc689fae119cf
ARG DEPTH_PRO_2_REVISION=aa389cbb0b74341664ed663a0966c859905cd6c0
ARG DEPTH_ANYTHING_3_REVISION=3d835ec1a5802d64a8b8b15f817a1ab54809bfe4
COPY recon/depth-pro-2-optional-imports.patch /tmp/depth-pro-2-optional-imports.patch
RUN set -e; fetch() { git init -q "$1" && git -C "$1" fetch -q --depth 1 "$2" "$3" \
      && git -C "$1" checkout -q FETCH_HEAD && test "$(git -C "$1" rev-parse HEAD)" = "$3"; } \
 && mkdir /src && cd /src \
 && fetch moge https://github.com/microsoft/MoGe "${MOGE_REVISION}" \
 && fetch utils3d-moge https://github.com/EasternJournalist/utils3d-moge "${UTILS3D_MOGE_REVISION}" \
 && fetch flexgemm https://github.com/JeffreyXiang/FlexGEMM "${MOGE_FLEXGEMM_REVISION}" \
 && fetch depth-pro-2 https://github.com/apple-aiml-research/ml-depth-pro-2 "${DEPTH_PRO_2_REVISION}" \
 && fetch depth-anything-3 https://github.com/ByteDance-Seed/Depth-Anything-3 "${DEPTH_ANYTHING_3_REVISION}" \
 && git -C depth-pro-2 apply /tmp/depth-pro-2-optional-imports.patch \
 && mkdir -p /vendor/moge /vendor/moge-flex-gemm /vendor/depth-pro-2 /vendor/depth-anything-3 /notices \
 && cp -r moge/moge utils3d-moge/utils3d_moge /vendor/moge/ \
 && cp -r flexgemm/flex_gemm /vendor/moge-flex-gemm/ \
 && cp -r depth-pro-2/src/depth_pro_2 /vendor/depth-pro-2/ \
 && cp -r depth-anything-3/src/depth_anything_3 /vendor/depth-anything-3/ \
 && cp moge/LICENSE /notices/MoGe-MIT.txt \
 && cp utils3d-moge/LICENSE /notices/utils3d-moge-MIT.txt \
 && cp flexgemm/LICENSE /notices/FlexGEMM-MoGe-MIT.txt \
 && cp depth-pro-2/LICENSE /notices/DepthPro2-code.txt \
 && cp depth-pro-2/LICENSE_MODEL /notices/DepthPro2-model.txt \
 && cp depth-anything-3/LICENSE /notices/DepthAnything3-Apache-2.0.txt

FROM recon-base AS recon-runtime
# Triton compiles its pinned kernel launchers for the installed GPU at first use.
RUN apt-get update \
 && apt-get install -y --no-install-recommends gcc libc6-dev python3-dev \
 && rm -rf /var/lib/apt/lists/*
COPY --from=recon-opencv /opt/opencv-python /opt/opencv-python
# The worker installs nothing at run time, so pip leaves the environment.
RUN --mount=type=bind,from=recon-trellis-build,source=/wheels,target=/wheels \
    site="$(/opt/recon/bin/python -c 'import sysconfig; print(sysconfig.get_paths()["purelib"])')" \
 && echo /opt/opencv-python > "${site}/printable-opencv.pth" \
 && echo /opt/printable/recon/vendor/trellis2 > "${site}/printable-trellis.pth" \
 && /opt/recon/bin/python -c 'import cv2; assert not hasattr(cv2, "VideoCapture")' \
 && /opt/recon/bin/python -m pip install --no-deps --no-index -r /wheels/requirements.txt \
 && /opt/recon/bin/python -m pip uninstall --yes pip
COPY --from=recon-trellis-build /src/trellis2/trellis2 /opt/printable/recon/vendor/trellis2/trellis2
COPY --from=recon-trellis-build /src/flexgemm/autotune_cache.json /opt/printable/recon/vendor/flex-gemm-autotune.json
COPY --from=recon-trellis-build /notices /usr/share/doc/printable/trellis
COPY recon/licenses /usr/share/doc/printable/trellis
COPY --from=recon-geometry-code /vendor /opt/printable/recon/vendor
COPY --from=recon-geometry-code /notices /usr/share/doc/printable/geometry
COPY recon/reconstruct.py recon/estimate_depth.py recon/estimate_geometry.py recon/analyze_photo.py recon/compare_photo.py recon/prepare_geometry.py recon/convert_marigold.py recon/generate_object.py recon/generate_trellis.py /opt/printable/recon/
# The depth benchmark's scores, so photo compare reports the benchmark's own numbers.
COPY scripts/depth_benchmark/scoring.py /opt/printable/recon/scoring.py
COPY recon/models /opt/printable/recon/models
COPY recon/printable_recon /opt/printable/recon/printable_recon
COPY recon/run_image_to_3d.py /opt/printable/recon/
COPY recon/image_to_3d /opt/printable/recon/image_to_3d
# Build the editable project from exactly the profiles the slicer uses.
RUN --mount=from=slicer-runtime,source=/opt/orca-worker-profiles,target=/profiles \
    --mount=type=bind,source=recon/build_image_profiles.py,target=/build_image_profiles.py \
    /opt/recon/bin/python -I /build_image_profiles.py /profiles /opt/printable/recon/image_to_3d/profiles
# Every geometry model's code imports with the packages installed above.
# MoGe-3's FlexGEMM reads the GPU when imported, so only its source is
# compiled here; it runs only on CUDA.
RUN cd /opt/printable/recon/vendor && /opt/recon/bin/python -I -c "import sys; \
sys.path[:0] = ['moge', 'depth-pro-2', 'depth-anything-3']; \
import moge.model.v2, depth_pro_2, depth_anything_3.cfg, depth_anything_3.model, \
depth_anything_3.utils.io.input_processor, depth_anything_3.utils.io.output_processor" \
 && /opt/recon/bin/python -I -m compileall -q moge/moge/model/v3.py moge-flex-gemm/flex_gemm
COPY --from=build /app/target/release/printable-recon-worker /usr/local/bin/printable-recon-worker
# Generated objects are rebuilt as printable solids in the isolated geometry worker.
COPY --from=build /app/target/release/printable-geometry-worker /usr/local/bin/printable-geometry-worker
COPY LICENSE /usr/share/doc/printable/LICENSE
COPY recon/NOTICE /usr/share/doc/printable/NOTICE-recon
COPY release/notices/orca/LICENSE-OrcaSlicer.txt /usr/share/doc/printable/LICENSE-OrcaSlicer.txt
RUN useradd --uid 10001 --create-home --shell /usr/sbin/nologin app \
 && install -d -o 10001 -g 10001 -m 0700 /models/trellis2 /models/geometry /scratch/trellis2 /cache/compile
# Declared here so the per-commit revision leaves earlier layers cacheable.
ARG SOURCE_REVISION
ARG SOURCE_REPOSITORY=https://github.com/chrisbennight/mcp-printable-rs
LABEL org.opencontainers.image.source="${SOURCE_REPOSITORY}" \
      org.opencontainers.image.revision="${SOURCE_REVISION}" \
      org.printable.role="recon-worker"
USER 10001
EXPOSE 8004
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/printable-recon-worker", "--healthcheck"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/printable-recon-worker"]

# Runtime: debian-slim (not distroless — OpenSCAD, Xvfb, and FFmpeg need apt).
# OpenSCAD renders under a virtual framebuffer via the openscad-headless
# wrapper; tini reaps the xvfb-run/Xvfb grandchildren OpenSCAD spawns.
# libstdc++ (for the manifold3d code linked into the binary) arrives
# transitively with openscad.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS runtime
RUN apt-get update \
 && apt-get upgrade -y \
 && apt-get install -y --no-install-recommends \
      ca-certificates \
      ffmpeg \
      fonts-dejavu-core \
      openscad \
      tini \
      xvfb \
      xauth \
 && rm -rf /var/lib/apt/lists/*

# /var/lib/printable-library is the optional model-library state directory and
# /var/lib/printable-index the optional project search index directory. A new
# named volume mounted on either takes this owner-only directory's ownership.
RUN useradd --uid 10001 --create-home --shell /usr/sbin/nologin app \
 && mkdir -p /tmp/printable \
 && chown 10001:10001 /tmp/printable \
 && install -d -o 10001 -g 10001 -m 0700 /var/lib/printable-library /var/lib/printable-index

COPY --from=build /app/target/release/printable-server /usr/local/bin/printable-server
COPY --from=build /app/target/release/printable-geometry-worker /usr/local/bin/printable-geometry-worker
COPY scripts/openscad-headless /usr/local/bin/openscad-headless
COPY LICENSE /usr/share/doc/printable/LICENSE
COPY crates/printable-imaging/assets/LICENSE-Fira-OFL.txt /usr/share/doc/printable/LICENSE-Fira-OFL.txt
RUN chmod 0755 /usr/local/bin/openscad-headless

ARG SOURCE_REVISION
ARG SOURCE_REPOSITORY=https://github.com/chrisbennight/mcp-printable-rs
LABEL org.opencontainers.image.source="${SOURCE_REPOSITORY}" \
      org.opencontainers.image.revision="${SOURCE_REVISION}" \
      org.printable.role="server"

USER 10001

# Safe image defaults; the deployment sets the workspace root, Blender host, and
# the DNS-rebinding Host allowlist (see DEPLOYMENT.md). HOME is writable by uid
# 10001 so xvfb-run/OpenSCAD have a home.
ENV PRINTABLE_HTTP_HOST=0.0.0.0 \
    PRINTABLE_HTTP_PORT=8000 \
    PRINTABLE_GEOMETRY_WORKER_MEMORY_MIB=1024 \
    FFMPEG_BIN=/usr/bin/ffmpeg \
    OPENSCAD_BIN=/usr/local/bin/openscad-headless \
    HOME=/tmp/printable
# 8080 is the port the documentation uses for the optional library web page,
# which listens only when PRINTABLE_WEB_LISTEN is set.
EXPOSE 8000 8080

# Exec form: the binary's own --healthcheck hits loopback /healthz and exits 0/1
# (no shell or curl needed in the runtime path). Deployment gates use /readyz;
# container health remains process liveness so healthy queued work is not killed.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/printable-server", "--healthcheck"]

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/printable-server", \
            "--transport", "streamable-http"]
