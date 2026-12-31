#!/usr/bin/env bash
# Runs scripts/system-test.sh against another Linux distribution than the
# one this computer has: a container that boots systemd and takes SSH
# connections, the way a server does.
#
#   MERKEB_SYSTEM_TEST=yes BIN=target/x86_64-unknown-linux-musl/release \
#       MERKEB=target/release/merkeb scripts/system-test-container.sh fedora
#
# The first argument is debian, fedora, arch, or ubuntu-24.04 and the like.
# Needs Docker, on Linux.
set -euo pipefail

distro="${1:?which distribution: debian, fedora or arch}"
here="$(cd "$(dirname "$0")" && pwd)"
name="merkeb-system-test-$distro"
work="$(mktemp -d)"

# What a rented server has and a container image leaves out: an init
# system and an SSH server. python3 is for the app the test deploys.
case "$distro" in
    debian)
        from="debian:stable"
        prepare="apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends systemd systemd-sysv dbus openssh-server sudo curl ca-certificates procps iproute2 python3 && systemctl enable ssh"
        ;;
    fedora)
        from="fedora:latest"
        prepare="dnf install -y systemd openssh-server sudo curl procps-ng iproute hostname util-linux python3 && systemctl enable sshd"
        ;;
    ubuntu-*)
        from="ubuntu:${distro#ubuntu-}"
        prepare="apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends systemd systemd-sysv dbus openssh-server sudo curl ca-certificates procps iproute2 python3 && systemctl enable ssh"
        ;;
    arch)
        from="archlinux:latest"
        prepare="pacman -Syu --noconfirm systemd openssh sudo curl procps-ng iproute2 python && systemctl enable sshd"
        ;;
    *)
        echo "unknown distribution '$distro': debian, fedora, arch, or ubuntu-24.04 and the like" >&2
        exit 2
        ;;
esac

cat > "$work/Dockerfile" <<DOCKERFILE
FROM $from
RUN $prepare && ssh-keygen -A && rm -f /run/nologin /etc/nologin
ENV container=docker
STOPSIGNAL SIGRTMIN+3
CMD ["/usr/lib/systemd/systemd"]
DOCKERFILE

finish() {
    docker rm -f -v "$name" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap finish EXIT

docker build -q -t "$name" "$work" >/dev/null
docker rm -f "$name" >/dev/null 2>&1 || true
docker run -d --name "$name" --privileged --cgroupns=host \
    -v /sys/fs/cgroup:/sys/fs/cgroup:rw --tmpfs /run --tmpfs /run/lock --tmpfs /tmp:exec \
    -v /var/tmp "$name" >/dev/null
# The machine is reached at its own address on Docker's network, by this
# computer and by a second machine alike, as a server is at its own.
address="$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$name")"
[ -n "$address" ] || { echo "the $distro container has no address" >&2; exit 1; }

ssh-keygen -q -t ed25519 -N '' -f "$work/key"
docker exec "$name" mkdir -p /root/.ssh
docker cp -q "$work/key.pub" "$name:/root/.ssh/authorized_keys"
docker exec "$name" sh -c 'chown root:root /root/.ssh/authorized_keys && chmod 700 /root/.ssh && chmod 600 /root/.ssh/authorized_keys'

mkdir -p ~/.ssh && chmod 700 ~/.ssh
ssh-keygen -R "$address" >/dev/null 2>&1 || true
ready=no
for _ in $(seq 1 60); do
    if ssh-keyscan "$address" 2>/dev/null >> ~/.ssh/known_hosts \
        && ssh -o BatchMode=yes -i "$work/key" "root@$address" true 2>/dev/null; then
        ready=yes
        break
    fi
    sleep 2
done
if [ "$ready" != "yes" ]; then
    docker logs "$name" 2>&1 | tail -n 30
    echo "the $distro container did not take SSH connections" >&2
    exit 1
fi
docker exec "$name" sh -c '. /etc/os-release && echo "Testing on $PRETTY_NAME"'

status=0
TARGET="root@$address" IDENTITY="$work/key" ADDRESS="$address" \
    bash "$here/system-test.sh" || status=$?
if [ "$status" != 0 ]; then
    echo "── what the services on the $distro machine wrote"
    docker exec "$name" journalctl --no-pager -n 60 -u merkebd -u merkeb-agent -u caddy 2>&1 | cut -c1-300 || true
fi
ssh-keygen -R "$address" >/dev/null 2>&1 || true
exit "$status"
