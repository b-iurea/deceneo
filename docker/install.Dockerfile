# The machines scripts/check-install.sh installs Deceneo on: BASE as a server has
# it, started by systemd, with a user who may use sudo and a llama-swap of theirs.
# Packages and llama-swap come now, while the image is built: the machines have a
# network of their own and reach nothing else.
ARG BASE
FROM $BASE

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl dbus dbus-user-session ethtool iproute2 libpam-systemd openssl \
        procps python3 sudo systemd systemd-sysv \
    && rm -rf /var/lib/apt/lists/*

# Python is for the tests. Deceneo does not need it, and here it would not find it.
RUN mkdir /opt/tests && ln -s "$(readlink -f /usr/bin/python3)" /opt/tests/python3 \
    && rm -f /usr/bin/python3

ADD https://github.com/mostlygeek/llama-swap/releases/download/v286/llama-swap_286_linux_amd64.tar.gz /opt/llama-swap.tar.gz
RUN echo 'b92b461f4b2603f894e916acddfb6199b47a742407bcfde4354c130b0c237d1a  /opt/llama-swap.tar.gz' | sha256sum --check \
    && tar --extract --gzip --file /opt/llama-swap.tar.gz --directory /usr/local/bin llama-swap \
    && rm /opt/llama-swap.tar.gz

RUN useradd --create-home --shell /bin/bash user \
    && echo 'user ALL=(ALL) NOPASSWD: ALL' >/etc/sudoers.d/user && chmod 440 /etc/sudoers.d/user \
    && systemctl mask systemd-networkd.service systemd-resolved.service systemd-timesyncd.service \
        systemd-udevd.service systemd-udevd-control.socket systemd-udevd-kernel.socket \
        apt-daily.timer apt-daily-upgrade.timer

STOPSIGNAL SIGRTMIN+3
# The files of the groups are read-only in a container, and systemd writes there. A
# real machine has its mounts shared: without it the credentials of a service, which
# systemd mounts in a process of its own, are not seen by the service.
CMD ["sh", "-c", "mount -o remount,rw /sys/fs/cgroup && mount --make-rshared / && exec /sbin/init"]
