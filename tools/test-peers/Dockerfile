ARG PYTHON=python:3.13.13-slim-bookworm
FROM ${PYTHON} AS builder
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential cmake git curl ca-certificates libarchive-tools pkg-config \
    patch openssl libssl-dev libpcap-dev libicu72 libgssapi-krb5-2 zlib1g \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY common.py build.py peers.toml ./

FROM builder AS native
COPY recipes/native.py recipes/
COPY fixtures/modbus fixtures/modbus
COPY fixtures/s7 fixtures/s7
COPY fixtures/dnp3 fixtures/dnp3
COPY fixtures/iec104 fixtures/iec104
RUN python -B build.py --image --output /opt/peers modbus s7 dnp3 iec104

FROM builder AS managed
COPY recipes/mc.py recipes/ethernet_ip.py recipes/
COPY locks locks
COPY fixtures/mc fixtures/mc
COPY fixtures/ethernet-ip fixtures/ethernet-ip
RUN python -B build.py --image --output /opt/peers mc ethernet-ip \
    && cd /opt/peers/ethernet-ip/sdk \
    && rm -rf sdk sdk-manifests packs templates metadata \
    && chmod -R a+rX /opt/peers

FROM builder AS events
COPY recipes/events.py recipes/
COPY fixtures/iec61850 fixtures/iec61850
COPY fixtures/opcua fixtures/opcua
RUN python -B build.py --image --output /opt/peers iec61850 opcua

FROM ${PYTHON}
RUN apt-get update && apt-get install -y --no-install-recommends \
    libstdc++6 libicu72 libssl3 libgssapi-krb5-2 zlib1g openssl libpcap0.8 socat \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /opt/peers
COPY --from=native /opt/peers/ ./
COPY --from=managed /opt/peers/ ./
COPY --from=events /opt/peers/ ./
COPY serve.py fixtures/iec61850/generate-pki.sh ./
ENV HOME=/tmp DOTNET_CLI_HOME=/tmp
USER 65534:65534
ENTRYPOINT ["python", "-B", "-u", "serve.py"]
