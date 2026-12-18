FROM rust AS daemon-builder

ENV DEBIAN_FRONTEND=noninteractive
ENV LC_ALL=C.UTF-8
ENV LANG=C.UTF-8
ENV CI=true

ENV NODE_MAJOR=24

WORKDIR /usr/src/coolercontrol

RUN apt update && apt install -y --no-install-recommends \
    # coolercontrold
    build-essential \
    libdrm-dev \
    # nodesource:
    curl \
    ca-certificates \
    gnupg

RUN mkdir -p /etc/apt/keyrings && \
    curl -fsSL https://deb.nodesource.com/gpgkey/nodesource-repo.gpg.key | gpg --dearmor -o /etc/apt/keyrings/nodesource.gpg && \
    echo "deb [signed-by=/etc/apt/keyrings/nodesource.gpg] https://deb.nodesource.com/node_$NODE_MAJOR.x nodistro main" | tee /etc/apt/sources.list.d/nodesource.list && \
    apt-get update && apt-get install -y --no-install-recommends nodejs

COPY ../../../../coolercontrol-ui ./coolercontrol-ui/
COPY ../../../../coolercontrold ./coolercontrold/
COPY ../../../../Makefile .

RUN make build-daemon


FROM python:3.13 AS liquidctl-builder

ENV DEBIAN_FRONTEND=noninteractive
ENV LC_ALL=C.UTF-8
ENV LANG=C.UTF-8
ENV CI=true

RUN apt update && apt install -y --no-install-recommends \
    build-essential \
    gcc \
    python3-dev \
    libusb-1.0-0

RUN pip install --upgrade --user liquidctl


FROM python:3.13-slim

ENV PATH=/usr/local/bin:$PATH
ENV CC_PORT=11987
ENV CC_HOST_IP4=0.0.0.0
ENV CC_HOST_IP6=::
ENV CC_DEVICE_EVENTS=OFF
ENV CC_TLS=OFF
ENV CC_DATA_DIR=/etc/coolercontrol

RUN apt update && apt install -y --no-install-recommends \
    libusb-1.0-0 \
    libdrm-amdgpu1 \
    pci.ids \
    tini \
    openrc \
    kmod && \
    sed -i 's/#rc_sys=""/rc_sys="docker"/' /etc/rc.conf && \
    sed -i 's/#rc_depend_strict="YES"/rc_depend_strict="NO"/' /etc/rc.conf && \
    rm -rf /var/cache/apt/archives /var/lib/apt/lists/*

COPY --from=daemon-builder /usr/src/coolercontrol/coolercontrold/target/release/coolercontrold /usr/local/bin/coolercontrold
COPY --from=liquidctl-builder /root/.local /root/.local
COPY .gitlab/images/dockerhub/entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh

RUN coolercontrold --version

EXPOSE 11987
EXPOSE 11988

# supervise-daemon orphans reparent to PID 1, which has to reap them, or a plugin stop waits
# on a zombie supervisor. -s keeps reaping when docker --init already runs as PID 1.
ENTRYPOINT ["/usr/bin/tini", "-s", "--", "/entrypoint.sh"]

