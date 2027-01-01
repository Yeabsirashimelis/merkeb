#!/usr/bin/env bash
# Runs scripts/system-test.sh against a virtual machine booted from a cloud
# image: a whole system with its own kernel, which is what it takes to test
# a server with SELinux enforcing.
#
#   MERKEB_SYSTEM_TEST=yes BIN=target/x86_64-unknown-linux-musl/release \
#       MERKEB=target/release/merkeb scripts/system-test-vm.sh \
#       https://repo.almalinux.org/almalinux/9/cloud/x86_64/images/AlmaLinux-9-GenericCloud-latest.x86_64.qcow2
#
# Needs Linux with KVM, qemu-system-x86_64, qemu-img and cloud-localds.
# EXPECT_SELINUX=Enforcing fails the run unless the machine is in that mode.
set -euo pipefail

image="${1:?address of a cloud image (qcow2)}"
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
# The address of this computer the machine's API is reached at. One that a
# second machine reaches too, when the test is given one (API_ADDRESS).
api="${API_ADDRESS:-127.0.0.1}"
# A second machine also reaches the databases of this one, on the port
# servers ask each other on, and asks it over plain HTTP what a
# certificate authority asked.
more=""
[ -z "${API_ADDRESS:-}" ] || more=",hostfwd=tcp:$api:443-:443,hostfwd=tcp:$api:80-:80"

finish() {
    [ ! -f "$work/pid" ] || kill "$(cat "$work/pid")" 2>/dev/null || true
    rm -rf "$work"
}
trap finish EXIT

echo "Downloading $image"
curl -fsSL --retry 3 -o "$work/base.qcow2" "$image"
qemu-img create -q -f qcow2 -b "$work/base.qcow2" -F qcow2 "$work/disk.qcow2" 30G

ssh-keygen -q -t ed25519 -N '' -f "$work/key"
# An ordinary user with sudo, as hosting providers hand out.
cat > "$work/user-data" <<CLOUD
#cloud-config
users:
  - name: tester
    sudo: ALL=(ALL) NOPASSWD:ALL
    shell: /bin/bash
    ssh_authorized_keys:
      - $(cat "$work/key.pub")
CLOUD
printf 'instance-id: merkeb-system-test\nlocal-hostname: merkeb-test\n' > "$work/meta-data"
cloud-localds "$work/seed.iso" "$work/user-data" "$work/meta-data"

qemu-system-x86_64 -enable-kvm -cpu host -m 3072 -smp 2 -display none \
    -drive "file=$work/disk.qcow2,if=virtio" \
    -drive "file=$work/seed.iso,if=virtio,format=raw" \
    -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:2222-:22,hostfwd=tcp:$api:8443-:8443$more" \
    -device virtio-net-pci,netdev=net0 \
    -serial "file:$work/console.log" -pidfile "$work/pid" -daemonize

mkdir -p ~/.ssh && chmod 700 ~/.ssh
ssh-keygen -R "[127.0.0.1]:2222" >/dev/null 2>&1 || true
on_vm() { ssh -o BatchMode=yes -o ConnectTimeout=10 -p 2222 -i "$work/key" tester@127.0.0.1 "$@"; }
ready=no
for _ in $(seq 1 90); do
    if ssh-keyscan -p 2222 127.0.0.1 2>/dev/null > "$work/hostkey" && [ -s "$work/hostkey" ]; then
        ssh-keygen -R "[127.0.0.1]:2222" >/dev/null 2>&1 || true
        cat "$work/hostkey" >> ~/.ssh/known_hosts
        if on_vm 'cloud-init status --wait >/dev/null 2>&1; true' 2>/dev/null; then
            ready=yes
            break
        fi
    fi
    sleep 4
done
if [ "$ready" != "yes" ]; then
    tail -n 40 "$work/console.log" || true
    echo "the virtual machine did not take SSH connections" >&2
    exit 1
fi

mode="$(on_vm 'getenforce 2>/dev/null || echo none')"
on_vm '. /etc/os-release && echo "Testing on $PRETTY_NAME"'
echo "SELinux: $mode"
if [ -n "${EXPECT_SELINUX:-}" ] && [ "$mode" != "$EXPECT_SELINUX" ]; then
    echo "SELinux is '$mode' on this machine, and the test is for '$EXPECT_SELINUX'" >&2
    exit 1
fi

status=0
TARGET=tester@127.0.0.1 SSH_PORT=2222 IDENTITY="$work/key" ADDRESS="$api" \
    bash "$here/system-test.sh" || status=$?
echo "── what SELinux refused during the test"
on_vm 'sudo ausearch -m avc -ts boot 2>/dev/null | grep -c "^type=AVC" || true' || true
if [ "$status" != 0 ]; then
    on_vm 'sudo ausearch -m avc -ts boot 2>/dev/null | grep "^type=AVC" | cut -c1-400 | tail -n 25' || true
    echo "── what the services on the machine wrote"
    on_vm 'sudo journalctl --no-pager -n 60 -u merkebd -u merkeb-agent -u caddy 2>&1 | cut -c1-300' || true
fi
ssh-keygen -R "[127.0.0.1]:2222" >/dev/null 2>&1 || true
exit "$status"
