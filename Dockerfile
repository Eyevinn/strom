# Dockerfile for Strom - Ubuntu 26.04 LTS (Resolute)-based multi-stage build with Zig cross-compilation

# Stage 1: Frontend builder - Build WASM frontend on native platform
# IMPORTANT: Always build on native platform - WASM output is platform-independent!
FROM --platform=$BUILDPLATFORM ubuntu:26.04 AS frontend-builder
WORKDIR /app

# Get native build platform architecture
ARG BUILDARCH

# Install Rust and dependencies
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y \
    curl \
    build-essential \
    && rm -rf /var/lib/apt/lists/* \
    && curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
ENV PATH="/root/.cargo/bin:${PATH}"

# Install trunk for native platform and add WASM target
RUN TRUNK_ARCH=$(case ${BUILDARCH} in \
      amd64) echo "x86_64-unknown-linux-gnu" ;; \
      arm64) echo "aarch64-unknown-linux-gnu" ;; \
      *) echo "x86_64-unknown-linux-gnu" ;; \
    esac) && \
    curl -L https://github.com/trunk-rs/trunk/releases/download/v0.21.14/trunk-${TRUNK_ARCH}.tar.gz | \
    tar -xz -C /usr/local/bin && \
    rustup target add wasm32-unknown-unknown

# Install sccache (compiler cache backed by the self-hosted MinIO S3 bucket).
# It only activates when AWS credentials are mounted as build secrets (see the
# build step below); a plain `docker build` without secrets compiles normally.
ARG SCCACHE_VERSION=0.15.0
RUN ARCH="$(uname -m)" && \
    curl -fsSL "https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/sccache-v${SCCACHE_VERSION}-${ARCH}-unknown-linux-musl.tar.gz" \
      | tar -xz -C /tmp && \
    install -m0755 "/tmp/sccache-v${SCCACHE_VERSION}-${ARCH}-unknown-linux-musl/sccache" /usr/local/bin/sccache && \
    rm -rf /tmp/sccache-*
ENV SCCACHE_BUCKET=sccache \
    SCCACHE_ENDPOINT=https://olivedev-rustcache.minio-minio.auto.prod-se.osaas.io \
    SCCACHE_REGION=us-east-1 \
    SCCACHE_S3_USE_SSL=true

# Copy workspace
COPY . .

# Build frontend (WASM is platform-independent).
# sccache is enabled only when the credential secrets are present AND the cache
# backend is reachable. sccache validates its bucket on server start (fast
# non-zero exit if the bucket is missing or the endpoint is unreachable), so we
# probe with `sccache --start-server` and wrap rustc only on success. A broken
# cache degrades to an uncached build instead of failing the image build.
RUN --mount=type=secret,id=aws_access_key_id \
    --mount=type=secret,id=aws_secret_access_key \
    if [ -s /run/secrets/aws_access_key_id ]; then \
        export AWS_ACCESS_KEY_ID="$(cat /run/secrets/aws_access_key_id)" && \
        export AWS_SECRET_ACCESS_KEY="$(cat /run/secrets/aws_secret_access_key)" && \
        if timeout 30 sccache --start-server >/dev/null 2>&1; then \
            export RUSTC_WRAPPER=sccache; \
        else \
            echo "==> sccache backend unreachable - building without compile cache"; \
        fi; \
    fi && \
    cd frontend && trunk build --release && \
    { command -v sccache >/dev/null && [ -n "$RUSTC_WRAPPER" ] && sccache --show-stats || true; }

# Stage 2: Backend builder - Build backend with Zig cross-compilation support
# IMPORTANT: Must run on BUILD platform for cross-compilation tools (Zig) to work
FROM --platform=$BUILDPLATFORM ubuntu:26.04 AS backend-builder
WORKDIR /app

# Get build and target platform info for cross-compilation detection
ARG BUILDPLATFORM
ARG TARGETPLATFORM
ARG BUILDARCH
ARG TARGETARCH

# Install Rust and base dependencies
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y \
    pkg-config \
    cmake \
    libclang-dev \
    curl \
    xz-utils \
    build-essential \
    && rm -rf /var/lib/apt/lists/* \
    && curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
ENV PATH="/root/.cargo/bin:${PATH}"

# Install sccache (compiler cache backed by the self-hosted MinIO S3 bucket).
# Activates only when AWS credentials are mounted as build secrets in the build
# step below; a plain `docker build` without secrets compiles normally.
# When cross-compiling, this stage runs on the native BUILDPLATFORM, so the
# host-arch sccache binary is the correct one for the rustc that actually runs.
ARG SCCACHE_VERSION=0.15.0
RUN ARCH="$(uname -m)" && \
    curl -fsSL "https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/sccache-v${SCCACHE_VERSION}-${ARCH}-unknown-linux-musl.tar.gz" \
      | tar -xz -C /tmp && \
    install -m0755 "/tmp/sccache-v${SCCACHE_VERSION}-${ARCH}-unknown-linux-musl/sccache" /usr/local/bin/sccache && \
    rm -rf /tmp/sccache-*
ENV SCCACHE_BUCKET=sccache \
    SCCACHE_ENDPOINT=https://olivedev-rustcache.minio-minio.auto.prod-se.osaas.io \
    SCCACHE_REGION=us-east-1 \
    SCCACHE_S3_USE_SSL=true

# Cross-compilation setup: Install Zig and ARM64 libraries when cross-compiling
# Uses Ubuntu ports.ubuntu.com for ARM64 packages (matching local setup)
RUN if [ "$BUILDPLATFORM" != "$TARGETPLATFORM" ] && [ "$TARGETARCH" = "arm64" ]; then \
    echo "==> Cross-compiling from $BUILDPLATFORM to $TARGETPLATFORM - Setting up Zig"; \
    # Install Zig for cross-compilation
    ZIG_VERSION="0.13.0" && \
    ZIG_ARCH=$(case ${BUILDARCH} in amd64) echo "x86_64" ;; arm64) echo "aarch64" ;; esac) && \
    ZIG_SHA256=$(case ${ZIG_ARCH} in \
        x86_64) echo "d45312e61ebcc48032b77bc4cf7fd6915c11fa16e4aad116b66c9468211230ea" ;; \
        aarch64) echo "041ac42323837eb5624068acd8b00cd5777dac4cf91179e8dad7a7e90dd0c556" ;; \
    esac) && \
    CZB_VERSION="0.23.4" && \
    CZB_SHA256=$(case ${ZIG_ARCH} in \
        x86_64) echo "6b69963040818ca1ef573d8135a95aa902e17cf7f873c32c6426642dadfe7f59" ;; \
        aarch64) echo "25cf2cdc6cde848b33a761ff2cf46d1efe6ba7e1adfc4b6f3ee2d570cacb5419" ;; \
    esac) && \
    ZIG_TARBALL="zig-linux-${ZIG_ARCH}-${ZIG_VERSION}.tar.xz" && \
    # Prefer community mirror (faster, not throttled); fall back to upstream
    (curl -L --fail --retry 3 --retry-all-errors --retry-delay 2 \
        "https://zigmirror.hryx.net/zig/${ZIG_TARBALL}" \
        -o "/tmp/${ZIG_TARBALL}" || \
     curl -L --fail --retry 5 --retry-all-errors --retry-delay 3 \
        "https://ziglang.org/download/${ZIG_VERSION}/${ZIG_TARBALL}" \
        -o "/tmp/${ZIG_TARBALL}") && \
    echo "${ZIG_SHA256}  /tmp/${ZIG_TARBALL}" | sha256sum -c && \
    tar -xf "/tmp/${ZIG_TARBALL}" -C /usr/local && \
    mv /usr/local/zig-linux-${ZIG_ARCH}-${ZIG_VERSION} /usr/local/zig && \
    ln -s /usr/local/zig/zig /usr/local/bin/zig && \
    rm "/tmp/${ZIG_TARBALL}" && \
    # Install cargo-zigbuild from prebuilt binary (avoids ~10 min compile)
    CZB_TARGET="${ZIG_ARCH}-unknown-linux-gnu" && \
    curl -L --fail --retry 5 --retry-all-errors --retry-delay 3 \
        "https://github.com/rust-cross/cargo-zigbuild/releases/download/v${CZB_VERSION}/cargo-zigbuild-${CZB_TARGET}.tar.xz" \
        -o "/tmp/cargo-zigbuild.tar.xz" && \
    echo "${CZB_SHA256}  /tmp/cargo-zigbuild.tar.xz" | sha256sum -c && \
    tar -xf /tmp/cargo-zigbuild.tar.xz -C /tmp && \
    install -m 0755 "/tmp/cargo-zigbuild-${CZB_TARGET}/cargo-zigbuild" /root/.cargo/bin/cargo-zigbuild && \
    rm -rf /tmp/cargo-zigbuild.tar.xz "/tmp/cargo-zigbuild-${CZB_TARGET}" && \
    # Add Rust ARM64 target
    rustup target add aarch64-unknown-linux-gnu && \
    # Setup multi-arch for ARM64 (matching setup-arm64-cross.sh)
    dpkg --add-architecture arm64 && \
    # Update ubuntu.sources to specify amd64 architecture (archive.ubuntu.com doesn't have arm64)
    sed -i '/^Types: deb$/a Architectures: amd64' /etc/apt/sources.list.d/ubuntu.sources && \
    # Block ARM64 Python packages (critical - prevents apt from removing amd64 Python!)
    mkdir -p /etc/apt/preferences.d && \
    printf 'Package: python3*:arm64\nPin: release *\nPin-Priority: -1\n' > /etc/apt/preferences.d/block-arm64-python && \
    # Add ARM64 package sources from Ubuntu ports (resolute = 26.04)
    echo "deb [arch=arm64] http://ports.ubuntu.com/ubuntu-ports resolute main universe" > /etc/apt/sources.list.d/arm64-cross.list && \
    echo "deb [arch=arm64] http://ports.ubuntu.com/ubuntu-ports resolute-updates main universe" >> /etc/apt/sources.list.d/arm64-cross.list && \
    echo "deb [arch=arm64] http://ports.ubuntu.com/ubuntu-ports resolute-security main universe" >> /etc/apt/sources.list.d/arm64-cross.list && \
    apt-get update && \
    # Install ARM64 GStreamer development libraries
    apt-get install -y --no-install-recommends \
        libssl-dev:arm64 \
        libcairo2-dev:arm64 \
        libglib2.0-dev:arm64 \
        libgstreamer1.0-dev:arm64 \
        libgstreamer-plugins-base1.0-dev:arm64 \
        libgstreamer-plugins-bad1.0-dev:arm64 \
        cmake \
        libclang-dev && \
    rm -rf /var/lib/apt/lists/*; \
else \
    echo "==> Native build for $TARGETPLATFORM - Installing native GStreamer libs"; \
    apt-get update && apt-get install -y \
        libssl-dev \
        libcairo2-dev \
        libgstreamer1.0-dev \
        libgstreamer-plugins-base1.0-dev \
        libgstreamer-plugins-bad1.0-dev \
        cmake \
        libclang-dev && \
    rm -rf /var/lib/apt/lists/*; \
fi

# Copy entire project source
COPY . .

# Copy the built frontend dist from frontend-builder
# Note: Trunk.toml puts output in ../backend/dist relative to frontend/
COPY --from=frontend-builder /app/backend/dist backend/dist

# Build the backend (headless - no native GUI needed in Docker)
ENV RUST_BACKTRACE=1

# Git provenance for /api/version and --version-info. The build context has no .git/
# (see .dockerignore), so build.rs cannot shell out to git here and takes these instead.
# Declared immediately before the build so an earlier layer is not invalidated per commit.
ARG GIT_HASH
ARG GIT_TAG
ARG GIT_BRANCH
ENV GIT_HASH=${GIT_HASH} \
    GIT_TAG=${GIT_TAG} \
    GIT_BRANCH=${GIT_BRANCH}

# Cross-compilation: Use cargo-zigbuild with glibc 2.36 targeting (Raspberry Pi compatible)
# Native compilation: Use regular cargo build
# sccache: see the frontend stage — probe the backend and only wrap rustc when
# the cache is healthy, so a broken cache never fails the build.
RUN --mount=type=secret,id=aws_access_key_id \
    --mount=type=secret,id=aws_secret_access_key \
    if [ -s /run/secrets/aws_access_key_id ]; then \
        export AWS_ACCESS_KEY_ID="$(cat /run/secrets/aws_access_key_id)" && \
        export AWS_SECRET_ACCESS_KEY="$(cat /run/secrets/aws_secret_access_key)" && \
        if timeout 30 sccache --start-server >/dev/null 2>&1; then \
            export RUSTC_WRAPPER=sccache; \
        else \
            echo "==> sccache backend unreachable - building without compile cache"; \
        fi; \
    fi && \
    if [ "$BUILDPLATFORM" != "$TARGETPLATFORM" ] && [ "$TARGETARCH" = "arm64" ]; then \
    echo "==> Cross-compiling backend with Zig (targeting glibc 2.36)"; \
    export PKG_CONFIG_ALLOW_CROSS=1 && \
    export PKG_CONFIG_PATH=/usr/lib/aarch64-linux-gnu/pkgconfig && \
    export AARCH64_UNKNOWN_LINUX_GNU_OPENSSL_LIB_DIR=/usr/lib/aarch64-linux-gnu && \
    # Use C17 standard to avoid glibc 2.38+ C23 symbols (__isoc23_sscanf, __isoc23_strtol) \
    # that aws-lc-sys would otherwise use when built on Ubuntu 26.04 \
    # CFLAGS/CXXFLAGS for regular builds, CMAKE_C_FLAGS/CMAKE_CXX_FLAGS for CMake (aws-lc-sys) \
    export CFLAGS="-std=gnu17 -I/usr/include -I/usr/include/aarch64-linux-gnu" && \
    export CXXFLAGS="-std=gnu++17" && \
    export CMAKE_C_FLAGS="-std=gnu17" && \
    export CMAKE_CXX_FLAGS="-std=gnu++17" && \
    export RUSTFLAGS="-L /usr/lib/aarch64-linux-gnu" && \
    cargo zigbuild --release --package strom --no-default-features --features no-gui,efp,voice-isolation --target aarch64-unknown-linux-gnu.2.36 && \
    # Move the binary to expected location (cargo-zigbuild puts it in target/aarch64-unknown-linux-gnu/release)
    mkdir -p target/release && \
    cp target/aarch64-unknown-linux-gnu/release/strom target/release/strom; \
else \
    echo "==> Native build for $TARGETPLATFORM"; \
    cargo build --release --package strom --features no-gui,efp; \
fi && \
    { command -v sccache >/dev/null && [ -n "$RUSTC_WRAPPER" ] && sccache --show-stats || true; }

# Stage 3: Runtime - Minimal runtime image with Ubuntu 26.04 LTS (resolute) for GStreamer 1.28
FROM ubuntu:26.04 AS runtime
WORKDIR /app

# TARGETARCH is set automatically by docker buildx (e.g. amd64, arm64).
# We use it to fetch the right architecture of our patched GStreamer plugins.
ARG TARGETARCH

# Install GStreamer runtime dependencies
# Note: Ubuntu Plucky (25.04) reached EOL before the nvcodec fix (Bug #2109413) was released.
# Ubuntu Questing (25.10) was the first release with the fix (gstreamer1.0-plugins-bad 1.26.3+);
# Ubuntu 26.04 ships plugins-bad 1.28, which includes it.
#
# IMPORTANT: gstreamer1.0-gl and EGL/GBM libraries are required for CUDA-GL interop:
# - gstreamer1.0-gl: GL plugins (glupload, gldownload, glcolorconvert)
# - libegl1, libegl-mesa0, libgbm1: Headless EGL/GBM rendering (no X11 required)
# - libgles2: libGLESv2.so.2, where GStreamer GL looks up GL functions on EGL.
#   Without it glupload fails with "glGetString not defined" and GPU flows
#   that go through GL fail. Ubuntu 25.10 pulled it in as a dependency;
#   26.04 does not.
# - libgl1-mesa-dri: Mesa DRI drivers for software fallback
# The nvidia-container-toolkit mounts NVIDIA GL libraries at runtime via --gpus all
#
# gsettings-desktop-schemas: souphttpsrc asks GIO for the system proxy, and
# GIO aborts the process when the org.gnome.system.proxy schema is missing.
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y \
        libgstreamer1.0-0 \
        libgstreamer-plugins-base1.0-0 \
        gstreamer1.0-plugins-base \
        gstreamer1.0-plugins-good \
        gsettings-desktop-schemas \
        libgstreamer-plugins-bad1.0-0 \
        gstreamer1.0-plugins-bad \
        gstreamer1.0-plugins-ugly \
        gstreamer1.0-libav \
        gstreamer1.0-nice \
        gstreamer1.0-tools \
        gstreamer1.0-gl \
        libegl1 \
        libegl-mesa0 \
        libgbm1 \
        libgles2 \
        libgl1-mesa-dri \
        graphviz \
        ca-certificates \
        dbus \
        avahi-daemon \
    && rm -rf /var/lib/apt/lists/*

# Override the distro-shipped decklink plugin with our patched build, which
# adds the `capture-group` property to decklinkvideosrc for synchronized
# capture group support (see tools/patched-gstreamer-plugins/README.md).
# The patched .so is forward-ABI-compatible with the runtime gstreamer 1.28
# in this image because it was built against the 1.22 ABI.
ARG PATCHED_PLUGINS_TAG=patched-plugins-v1.0-gst1.22.12
ARG PATCHED_PLUGINS_REPO=Eyevinn/strom
# Pin each artifact by digest. A GitHub release asset can be replaced in place,
# so fetching by tag alone means a substituted .so would be written straight
# into a system library path and loaded into the strom process, with nothing in
# the build failing. Download to a temporary path, verify, then install.
ARG PATCHED_DECKLINK_SHA256_AMD64=ffdcb4f89e3fd91deb1926bbca57adf02d67e89a8db1c265a62f5d4885a69e5b
ARG PATCHED_DECKLINK_SHA256_ARM64=75309b22382e834f3caa25b9e177120f56826bdde231a00d66dd54866d3a090b
RUN apt-get update && apt-get install -y --no-install-recommends curl \
    && case "${TARGETARCH}" in \
         amd64) expected="${PATCHED_DECKLINK_SHA256_AMD64}" ;; \
         arm64) expected="${PATCHED_DECKLINK_SHA256_ARM64}" ;; \
         *) echo "No pinned libgstdecklink digest for TARGETARCH=${TARGETARCH}" >&2; exit 1 ;; \
       esac \
    && curl -fsSL \
        "https://github.com/${PATCHED_PLUGINS_REPO}/releases/download/${PATCHED_PLUGINS_TAG}/libgstdecklink-linux-${TARGETARCH}.so" \
        -o /tmp/libgstdecklink.so \
    && echo "${expected}  /tmp/libgstdecklink.so" | sha256sum -c - \
    && install -m 0644 /tmp/libgstdecklink.so \
        "/usr/lib/$(uname -m)-linux-gnu/gstreamer-1.0/libgstdecklink.so" \
    && rm -f /tmp/libgstdecklink.so \
    && apt-get remove -y curl \
    && apt-get autoremove -y \
    && rm -rf /var/lib/apt/lists/*

# Override the distro-shipped mpegtsdemux plugin with 1.28.2 plus upstream
# a972093b ("Improve PTS rollover handling in ignore-pcr mode", in 1.28.5+).
# Without it, tsdemux in ignore-pcr mode (as hlsdemux2 runs it) puts every
# timestamp after a 33-bit PTS wrap 26.5 h ahead, and a live MPEG-TS HLS
# Media Player freezes once per 26.5 h with no error. Drop this step once the
# distro ships 1.28.5 or later; the check below keeps passing either way.
ARG PATCHED_MPEGTSDEMUX_TAG=patched-plugins-mpegtsdemux-v1.0-gst1.28.2
ARG PATCHED_MPEGTSDEMUX_SHA256_AMD64=e8f601a330b3b93e96a29b74ecfc359eb44d013706e2a69d4af8aa7608334846
ARG PATCHED_MPEGTSDEMUX_SHA256_ARM64=56777824177152388db9c15a6caf76bb511b8385a481b56fbfa02b757a2ed682
RUN apt-get update && apt-get install -y --no-install-recommends curl \
    && case "${TARGETARCH}" in \
         amd64) expected="${PATCHED_MPEGTSDEMUX_SHA256_AMD64}" ;; \
         arm64) expected="${PATCHED_MPEGTSDEMUX_SHA256_ARM64}" ;; \
         *) echo "No pinned libgstmpegtsdemux digest for TARGETARCH=${TARGETARCH}" >&2; exit 1 ;; \
       esac \
    && curl -fsSL \
        "https://github.com/${PATCHED_PLUGINS_REPO}/releases/download/${PATCHED_MPEGTSDEMUX_TAG}/libgstmpegtsdemux-linux-${TARGETARCH}.so" \
        -o /tmp/libgstmpegtsdemux.so \
    && echo "${expected}  /tmp/libgstmpegtsdemux.so" | sha256sum -c - \
    && install -m 0644 /tmp/libgstmpegtsdemux.so \
        "/usr/lib/$(uname -m)-linux-gnu/gstreamer-1.0/libgstmpegtsdemux.so" \
    && rm -f /tmp/libgstmpegtsdemux.so \
    && apt-get remove -y curl \
    && apt-get autoremove -y \
    && rm -rf /var/lib/apt/lists/*

# Fail the image build if tsdemux still jumps an epoch at a PTS wrap. The
# file is upstream's test for a972093b: 2 s of H.264 + AAC across the wrap.
# tsparse timestamps the input, which puts tsdemux on its ignore-pcr path.
# Unfixed (1.28.2) the largest step between buffers is ~95443 s; fixed, ~33 ms.
# The plugin registry goes to a tmpfs that is not kept in the image: a registry
# written here, on a build host without a GPU, records nvcodec with no
# elements, and GStreamer does not rescan an unchanged plugin at runtime.
RUN --mount=type=bind,source=tools/patched-gstreamer-plugins/testdata/test_pcr_rollover.ts,target=/tmp/test_pcr_rollover.ts \
    --mount=type=tmpfs,target=/tmp/gst-registry \
    GST_REGISTRY=/tmp/gst-registry/registry.bin \
    gst-launch-1.0 -v filesrc location=/tmp/test_pcr_rollover.ts \
        ! tsparse set-timestamps=true ! tsdemux ignore-pcr=true \
        ! fakesink silent=false sync=false 2>&1 \
    | grep -o 'pts: [0-9:.]*' \
    | awk '{ split($2, a, ":"); t = a[1] * 3600 + a[2] * 60 + a[3]; \
             if (n++) { d = t - p; if (d < 0) d = -d; if (d > m) m = d }; p = t } \
           END { printf "tsdemux PTS wrap check: %d buffers, largest step %.3f s\n", n, m; \
                 if (n < 30 || m > 0.1) { print "tsdemux does not handle the PTS wrap in ignore-pcr mode" > "/dev/stderr"; exit 1 } }' \
    && if [ -e /root/.cache/gstreamer-1.0 ]; then \
         echo "A GStreamer registry was baked into the image; GPU plugins would stay unregistered at runtime" >&2; exit 1; \
       fi

# Copy the compiled binary from backend-builder to /app
COPY --from=backend-builder /app/target/release/strom /app/strom

# Copy setup scripts for optional host/container configuration (NDI, NVIDIA, etc.)
COPY scripts/setup /app/scripts/setup

# Set environment variables
ENV RUST_LOG=info
ENV STROM_PORT=8080
ENV STROM_DATA_DIR=/data

# Enable all NVIDIA driver capabilities (needed for NVENC/NVDEC video encoding/decoding)
ENV NVIDIA_DRIVER_CAPABILITIES=all

# Kubernetes device plugins that run without the NVIDIA container toolkit
# mount the whole driver at /usr/local/nvidia (lib64/, bin/) and expect the
# image to search there, as NVIDIA's CUDA images do. The directory is mounted
# at runtime, so an ld.so.conf.d entry would not help: the ldconfig cache is
# built when the image is, with the directory empty. With the toolkit the
# driver lands in the standard directories and /usr/local/nvidia does not
# exist; the dynamic linker and the shell skip a missing directory.
# No trailing ":$LD_LIBRARY_PATH": the base image sets none, and an empty
# element means the current directory. strom-full prepends its CEF dir.
# The bin dir is appended, not prepended: nvidia-smi exists nowhere else in
# the image, and a host mount must not shadow the image's own tools.
ENV LD_LIBRARY_PATH=/usr/local/nvidia/lib64
ENV PATH=$PATH:/usr/local/nvidia/bin
# Guard: fail the build if LD_LIBRARY_PATH gains an empty element (the
# current directory) or loses the device plugin's driver dir (#1267).
RUN case ":$LD_LIBRARY_PATH:" in *::*) echo "LD_LIBRARY_PATH has an empty element: $LD_LIBRARY_PATH" >&2; exit 1;; esac \
    && case ":$LD_LIBRARY_PATH:" in *:/usr/local/nvidia/lib64:*) ;; *) echo "LD_LIBRARY_PATH lacks /usr/local/nvidia/lib64: $LD_LIBRARY_PATH" >&2; exit 1;; esac

# Headless GStreamer GL configuration for CUDA-GL interop
# GST_GL_WINDOW=egl-device: Use EGL device extension - direct GPU access without display server
# GST_GL_PLATFORM=egl: Use EGL platform (not GLX which requires X11)
# This enables true zero-copy CUDA-GL interop for glupload/gldownload/glcolorconvert
# The nvidia-container-toolkit mounts NVIDIA's EGL libraries at runtime via --gpus all
ENV GST_GL_WINDOW=egl-device
ENV GST_GL_PLATFORM=egl

# Add NVIDIA EGL vendor config (nvidia-container-toolkit mounts libEGL_nvidia.so but not the ICD file)
# This tells libglvnd to use NVIDIA's EGL implementation for CUDA-GL interop
RUN mkdir -p /usr/share/glvnd/egl_vendor.d && \
    echo '{"file_format_version":"1.0.0","ICD":{"library_path":"libEGL_nvidia.so.0"}}' \
    > /usr/share/glvnd/egl_vendor.d/10_nvidia.json

# Create data directory for persistent storage
RUN mkdir -p /data

# Copy entrypoint script that starts dbus/avahi for NDI discovery
COPY docker/strom/entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh

# Expose the server port
EXPOSE 8080

ENTRYPOINT ["/entrypoint.sh"]
CMD ["/app/strom"]

# Stage 4: full - the runtime image plus HTML rendering (gstcefsrc/CEF, Xvfb).
# Published as eyevinntechnology/strom-full; `--target runtime` above is
# published as eyevinntechnology/strom.
#
# This stage is deliberately LAST: a build without --target gives the full
# image. CI can reuse an already published base instead of compiling it with
# --build-context runtime=docker-image://eyevinntechnology/strom:<version>.
FROM runtime AS full

# gstcefsrc build: the CEF version, plus the suffix of Strom's patched build
# (docker/gstcefsrc: popup-close, isolated-context and strict-network). Each
# archive is pinned
# by sha256, so a rebuild published under this name cannot reach an image
# unnoticed. Changing the version means changing both hashes with it; the
# build workflow prints them, and the release lists them as asset digests.
ARG GSTCEFSRC_VERSION=144.0.21-strom5
ARG GSTCEFSRC_SHA256_AMD64=f369134420ad51c6e85c6b3a75818f3eb004bb8c2002f1f1e830ee774c275bbc
ARG GSTCEFSRC_SHA256_ARM64=d97c0f19bc6a7ebcd5b3a3dc009366c29a20e264937780deab62de3b412b051b
ARG TARGETARCH

ENV DEBIAN_FRONTEND=noninteractive

# Install xvfb for headless X11 and download gstcefsrc
RUN --mount=type=bind,source=docker/strom-full/install-gstcefsrc.sh,target=/tmp/install-gstcefsrc.sh \
    apt-get update && apt-get install -y \
    curl \
    xvfb \
    && case "${TARGETARCH}" in \
         amd64) GSTCEFSRC_SHA256="${GSTCEFSRC_SHA256_AMD64}" ;; \
         arm64) GSTCEFSRC_SHA256="${GSTCEFSRC_SHA256_ARM64}" ;; \
         *) echo "No gstcefsrc build for ${TARGETARCH}" >&2; exit 1 ;; \
       esac \
    && GSTCEFSRC_VERSION="${GSTCEFSRC_VERSION}" GSTCEFSRC_SHA256="${GSTCEFSRC_SHA256}" \
       TARGETARCH="${TARGETARCH}" sh /tmp/install-gstcefsrc.sh \
    && apt-get remove -y curl \
    && apt-get autoremove -y \
    && rm -rf /var/lib/apt/lists/*

# CEF environment variables
# Prepend to the base image's value with ${VAR:+:$VAR}, never "dir:$VAR":
# with VAR unset that leaves a trailing empty element, which means the
# current directory. The strom image puts /usr/local/nvidia/lib64 (where
# Kubernetes device plugins without the NVIDIA container toolkit mount the
# driver) on LD_LIBRARY_PATH; the guard below fails the build if it is lost.
ENV GST_PLUGIN_PATH=/usr/local/lib/gstreamer-1.0${GST_PLUGIN_PATH:+:${GST_PLUGIN_PATH}}
ENV LD_LIBRARY_PATH=/usr/local/lib/cef${LD_LIBRARY_PATH:+:${LD_LIBRARY_PATH}}
RUN case ":$LD_LIBRARY_PATH:" in *::*) echo "LD_LIBRARY_PATH has an empty element: $LD_LIBRARY_PATH" >&2; exit 1;; esac \
    && case ":$LD_LIBRARY_PATH:" in *:/usr/local/nvidia/lib64:*) ;; *) echo "LD_LIBRARY_PATH lacks /usr/local/nvidia/lib64 (strom base image too old?): $LD_LIBRARY_PATH" >&2; exit 1;; esac
ENV GST_CEF_SUBPROCESS_PATH=/usr/local/lib/gstreamer-1.0/gstcefsubprocess

# Copy entrypoint script that auto-starts Xvfb for headless CEF rendering, and
# the CEF runtime settings it shares with CI
COPY docker/strom-full/cef-env.sh /usr/local/lib/strom/cef-env.sh
COPY docker/strom-full/entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh

ENTRYPOINT ["/entrypoint.sh"]
CMD ["/app/strom"]
