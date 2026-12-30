# Where scripts/check-deploy.sh runs: the system of the machines, with what the
# files in deploy/ need. Packages come now, while the image is built; the check
# has no network.
FROM ubuntu:26.04

RUN apt-get update \
    && apt-get install -y --no-install-recommends curl iproute2 nftables openssl python3 shellcheck systemd \
    && rm -rf /var/lib/apt/lists/*
