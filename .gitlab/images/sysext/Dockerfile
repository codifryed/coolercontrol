FROM ubuntu:jammy

LABEL maintainer=codifryed
# Image for building the systemd-sysext images. Jammy sets the glibc floor of the images.
# Multi-arch: arm64 builds the daemon image only, so it has no Qt.

ENV DEBIAN_FRONTEND=noninteractive
ENV LC_ALL=C.UTF-8
ENV LANG=C.UTF-8
ENV CI=true
ENV PIP_DISABLE_PIP_VERSION_CHECK=on \
    PIP_DEFAULT_TIMEOUT=100
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH \
    RUST_VERSION=1.96.0
ENV NODE_MAJOR=24

# The interpreter bundled into the daemon image. Baked in because upstream replaces release
# assets when a new patch version comes out.
ARG PYTHON_VERSION=3.14.9
ARG PYTHON_SHA256_AMD64=4b41368bce1f49c08817ef96fe480e99e38bd34fe5c98fbaaa72b09680453f01
ARG PYTHON_SHA256_ARM64=e8c16d1cfbfa4ecf89b264d3c9d347fb4d00ebe89fdb2d768a3ac366c543df7e
# Jammy has 4.5; labels need xattr pseudo definitions from 4.6.
ARG SQUASHFS_VERSION=4.6.1
ARG SQUASHFS_SHA256=9c4974e07c61547dae14af4ed1f358b7d04618ae194e54d6be72ee126f0d2f53
# Qt 6.12 needs CMake 3.25; jammy has 3.22.
ARG CMAKE_VERSION=3.31.6

RUN apt update && apt install -y --no-install-recommends \
    curl \
    ca-certificates \
    gnupg \
    git \
    # also compiles liquidctl's smbus dependency, which has no wheel:
    build-essential \
    # daemon
    libdrm-dev \
    # squashfs-tools
    zlib1g-dev \
    libzstd-dev \
    # official Qt archives, cmake
    p7zip-full \
    python3-pip \
    # desktop app build; linking resolves the Qt libraries' own dependencies
    patchelf \
    libgl-dev \
    libegl-dev \
    libasound2-dev \
    libnss3 \
    libglib2.0-0 \
    libcups2 \
    libdbus-1-3 \
    libfontconfig1 \
    libxkbcommon0 \
    libxkbcommon-x11-0 \
    libxcb-cursor0 \
    libxcb-icccm4 \
    libxcb-image0 \
    libxcb-keysyms1 \
    libxcb-randr0 \
    libxcb-render-util0 \
    libxcb-shape0 \
    libxcb-xinerama0 \
    libxcb-xkb1 \
    libxcomposite1 \
    libxdamage1 \
    libxrandr2 \
    libxtst6 \
    libxkbfile1 \
    libgbm1 \
    libwayland-client0 \
    libwayland-cursor0 \
    libwayland-egl1

# rust toolchain
RUN curl https://sh.rustup.rs -sSf | sh -s -- -y --no-modify-path --profile minimal --default-toolchain $RUST_VERSION && \
    chmod -R a+w $RUSTUP_HOME $CARGO_HOME

RUN mkdir -p /etc/apt/keyrings && \
    curl -fsSL https://deb.nodesource.com/gpgkey/nodesource-repo.gpg.key | gpg --dearmor -o /etc/apt/keyrings/nodesource.gpg && \
    echo "deb [signed-by=/etc/apt/keyrings/nodesource.gpg] https://deb.nodesource.com/node_$NODE_MAJOR.x nodistro main" | tee /etc/apt/sources.list.d/nodesource.list && \
    apt-get update && apt-get install -y --no-install-recommends nodejs

RUN curl -fsSL -o /tmp/squashfs.tar.gz https://github.com/plougher/squashfs-tools/archive/refs/tags/$SQUASHFS_VERSION.tar.gz && \
    echo "$SQUASHFS_SHA256  /tmp/squashfs.tar.gz" | sha256sum -c && \
    tar -xzf /tmp/squashfs.tar.gz -C /tmp && \
    make -C /tmp/squashfs-tools-$SQUASHFS_VERSION/squashfs-tools ZSTD_SUPPORT=1 mksquashfs unsquashfs && \
    install -m 755 /tmp/squashfs-tools-$SQUASHFS_VERSION/squashfs-tools/mksquashfs \
        /tmp/squashfs-tools-$SQUASHFS_VERSION/squashfs-tools/unsquashfs /usr/local/bin/ && \
    rm -rf /tmp/squashfs*

ARG TARGETARCH
RUN case "$TARGETARCH" in \
        amd64) arch=x86_64 sum=$PYTHON_SHA256_AMD64 ;; \
        arm64) arch=aarch64 sum=$PYTHON_SHA256_ARM64 ;; \
        *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac && \
    mkdir -p /opt/sysext && \
    curl -fsSL -o /opt/sysext/python.AppImage https://github.com/niess/python-appimage/releases/download/python${PYTHON_VERSION%.*}/python$PYTHON_VERSION-cp314-cp314-manylinux2014_$arch.AppImage && \
    echo "$sum  /opt/sysext/python.AppImage" | sha256sum -c && \
    chmod 755 /opt/sysext/python.AppImage

RUN pip3 install --no-cache-dir cmake==$CMAKE_VERSION

# Official Qt with the WebEngine extension. Jammy's Qt 6.2 ships Chromium 90.
ENV QT_ROOT=/opt/qt
COPY .gitlab/images/sysext/qt.sha256 /tmp/qt.sha256
RUN if [ "$TARGETARCH" != amd64 ]; then rm /tmp/qt.sha256; exit 0; fi && \
    cd /tmp && \
    while read -r sum path; do \
        f=${path##*/} && \
        curl -fsSL -o "$f" "https://download.qt.io/online/qtsdkrepository/linux_x64/$path" && \
        echo "$sum  $f" | sha256sum -c && \
        # The installer puts ICU into lib.
        case "$f" in *icu*) dest=$QT_ROOT/lib ;; *) dest=$QT_ROOT ;; esac && \
        7z x -y -bd -o"$dest" "$f" >/dev/null && \
        rm "$f" || exit 1; \
    done < /tmp/qt.sha256 && \
    rm /tmp/qt.sha256 && \
    $QT_ROOT/bin/qmake -query QT_VERSION

RUN apt-get -y autoclean
