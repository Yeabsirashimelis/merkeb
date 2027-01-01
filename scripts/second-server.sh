#!/usr/bin/env bash
# Starts a second machine for scripts/system-test.sh to add as a server:
# a Debian container that boots systemd and takes SSH connections, on
# Docker's own network, where this computer and it reach each other by
# address.
#
#   scripts/second-server.sh DIR
#
# Writes DIR/key, the SSH key to log in with as root, and DIR/address,
# the address of the machine. Run the test with
#
#   SECOND=root@$(cat DIR/address) SECOND_IDENTITY=DIR/key
#
# and with the first machine at an address the container reaches. With
# PUBLISH set, as in 127.0.0.1:443:443, a port of the machine is opened
# on this computer as well, for a first machine that reaches it there;
# several are separated by spaces.
# `scripts/second-server.sh DIR stop` removes the machine again.
# Needs Docker, on Linux.
set -euo pipefail

dir="${1:?where to write the key and the address}"
name="merkeb-system-test-second"
if [ "${2:-}" = "stop" ]; then
    docker rm -f -v "$name" >/dev/null 2>&1 || true
    exit 0
fi
mkdir -p "$dir"

# What a rented server has and a container image leaves out: an init
# system and an SSH server. python3 is for the app the test deploys.
cat > "$dir/Dockerfile" <<'DOCKERFILE'
FROM debian:stable
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends systemd systemd-sysv dbus openssh-server sudo curl ca-certificates procps iproute2 python3 && systemctl enable ssh && ssh-keygen -A && rm -f /run/nologin /etc/nologin
ENV container=docker
STOPSIGNAL SIGRTMIN+3
CMD ["/usr/lib/systemd/systemd"]
DOCKERFILE
docker build -q -t "$name" "$dir" >/dev/null
docker rm -f "$name" >/dev/null 2>&1 || true
publish=()
for port in ${PUBLISH:-}; do
    publish+=(-p "$port")
done
docker run -d --name "$name" --hostname st-second-machine --privileged --cgroupns=host \
    -v /sys/fs/cgroup:/sys/fs/cgroup:rw --tmpfs /run --tmpfs /run/lock --tmpfs /tmp:exec \
    -v /var/tmp "${publish[@]}" "$name" >/dev/null

rm -f "$dir/key" "$dir/key.pub"
ssh-keygen -q -t ed25519 -N '' -f "$dir/key"
docker exec "$name" mkdir -p /root/.ssh
docker cp -q "$dir/key.pub" "$name:/root/.ssh/authorized_keys"
docker exec "$name" sh -c 'chown root:root /root/.ssh/authorized_keys && chmod 700 /root/.ssh && chmod 600 /root/.ssh/authorized_keys'
address="$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$name")"
[ -n "$address" ] || { echo "the second machine has no address" >&2; exit 1; }

mkdir -p ~/.ssh && chmod 700 ~/.ssh
ssh-keygen -R "$address" >/dev/null 2>&1 || true
ready=no
for _ in $(seq 1 60); do
    if ssh-keyscan "$address" 2>/dev/null >> ~/.ssh/known_hosts \
        && ssh -o BatchMode=yes -i "$dir/key" "root@$address" true 2>/dev/null; then
        ready=yes
        break
    fi
    sleep 2
done
if [ "$ready" != "yes" ]; then
    docker logs "$name" 2>&1 | tail -n 30
    echo "the second machine did not take SSH connections" >&2
    exit 1
fi
printf '%s\n' "$address" > "$dir/address"
echo "A second machine is up at $address"
