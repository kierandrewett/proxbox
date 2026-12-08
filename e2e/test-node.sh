#!/usr/bin/env bash
# Boots a throwaway Proxmox VE 9 node under QEMU/KVM on a Debian host, for
# e2e/run.sh. Nothing on the host changes outside TEST_NODE_DIR.
#
# Usage:
#   e2e/test-node.sh up        create, boot and install Proxmox VE (about 10 minutes)
#   e2e/test-node.sh ssh ...   run a command on the node as root
#   e2e/test-node.sh down      stop the node and delete its disk
#
# Needs on the host: /dev/kvm, qemu-system-x86, qemu-utils, cloud-image-utils,
# openssh-client, curl.
# Host ports, bound to 127.0.0.1: 2222 ssh, 8006 Proxmox API, 8009 proxbox.
set -euo pipefail
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

DIR="${TEST_NODE_DIR:-$HOME/.cache/proxbox-test-node}"
IMAGE_URL="https://cloud.debian.org/images/cloud/trixie/latest/debian-13-genericcloud-amd64.qcow2"
MEM="${TEST_NODE_MEM:-6144}"
CPUS="${TEST_NODE_CPUS:-4}"
DISK="${TEST_NODE_DISK:-30G}"
NODE_NAME="pve1"
GUEST_IP="10.0.2.15"

log() { printf '[test-node] %s\n' "$*" >&2; }

node_ssh() {
    ssh -p 2222 -i "$DIR/id_ed25519" -o BatchMode=yes -o StrictHostKeyChecking=no \
        -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=5 root@127.0.0.1 "$@"
}

wait_ssh() {
    for _ in $(seq 1 120); do
        node_ssh true 2>/dev/null && return 0
        sleep 5
    done
    log "the node did not answer on ssh; see $DIR/console.log"
    return 1
}

boot() {
    qemu-system-x86_64 -enable-kvm -cpu host -smp "$CPUS" -m "$MEM" \
        -drive file="$DIR/disk.qcow2",if=virtio \
        -drive file="$DIR/seed.iso",if=virtio,format=raw \
        -netdev user,id=n0,hostfwd=tcp:127.0.0.1:2222-:22,hostfwd=tcp:127.0.0.1:8006-:8006,hostfwd=tcp:127.0.0.1:8009-:8009 \
        -device virtio-net-pci,netdev=n0 \
        -display none -serial file:"$DIR/console.log" -daemonize -pidfile "$DIR/qemu.pid"
}

# Reboots and waits for the new boot. Shutdown can take longer than a fixed
# sleep, so wait until the boot ID changes, not just until ssh answers.
reboot_node() {
    local before
    before="$(node_ssh cat /proc/sys/kernel/random/boot_id)"
    node_ssh 'systemctl reboot' || true
    for _ in $(seq 1 120); do
        sleep 5
        local now
        now="$(node_ssh cat /proc/sys/kernel/random/boot_id 2>/dev/null || true)"
        [ -n "$now" ] && [ "$now" != "$before" ] && return 0
    done
    log "the node did not come back from reboot; see $DIR/console.log"
    return 1
}

up() {
    mkdir -p "$DIR"
    if [ -f "$DIR/qemu.pid" ] && kill -0 "$(cat "$DIR/qemu.pid")" 2>/dev/null; then
        log "already running"
        return 0
    fi
    [ -f "$DIR/base.qcow2" ] || curl -fsSL "$IMAGE_URL" -o "$DIR/base.qcow2"
    rm -f "$DIR/disk.qcow2"
    qemu-img create -q -f qcow2 -b "$DIR/base.qcow2" -F qcow2 "$DIR/disk.qcow2" "$DISK"
    [ -f "$DIR/id_ed25519" ] || ssh-keygen -q -t ed25519 -N '' -f "$DIR/id_ed25519"
    cat > "$DIR/user-data" <<EOF
#cloud-config
hostname: $NODE_NAME
manage_etc_hosts: false
disable_root: false
ssh_pwauth: false
users:
  - name: root
    ssh_authorized_keys:
      - $(cat "$DIR/id_ed25519.pub")
EOF
    cloud-localds "$DIR/seed.iso" "$DIR/user-data"
    log "booting Debian 13"
    boot
    wait_ssh

    log "installing the Proxmox VE kernel"
    node_ssh bash -s <<EOF
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
# The cloud image boots with grub-pc; answer its boot-device question.
echo 'grub-pc grub-pc/install_devices multiselect /dev/vda' | debconf-set-selections
dpkg --configure -a
hostnamectl set-hostname $NODE_NAME
printf '127.0.0.1 localhost\n$GUEST_IP $NODE_NAME.test.internal $NODE_NAME\n' > /etc/hosts
curl -fsSL https://enterprise.proxmox.com/debian/proxmox-archive-keyring-trixie.gpg \
    -o /usr/share/keyrings/proxmox-archive-keyring.gpg
cat > /etc/apt/sources.list.d/pve.sources <<'SRC'
Types: deb
URIs: http://download.proxmox.com/debian/pve
Suites: trixie
Components: pve-no-subscription
Signed-By: /usr/share/keyrings/proxmox-archive-keyring.gpg
SRC
apt-get update -q
apt-get full-upgrade -y -q
apt-get install -y -q proxmox-default-kernel
EOF
    reboot_node

    log "installing Proxmox VE"
    node_ssh bash -s <<'EOF'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
echo 'postfix postfix/main_mailer_type select No configuration' | debconf-set-selections
apt-get install -y -q proxmox-ve postfix open-iscsi chrony skopeo dnsmasq
systemctl disable --now dnsmasq
# Boxes reach the internet through NAT, which needs IPv4 forwarding.
echo net.ipv4.ip_forward=1 > /etc/sysctl.d/90-proxbox.conf
apt-get remove -y -q 'linux-image-amd64' 'linux-image-6.*' os-prober || true
update-grub
# No LVM here: put box disks on the local directory storage.
pvesm set local --content iso,vztmpl,backup,rootdir,images
# The proxmox-ve package adds the subscription-only enterprise repository;
# without a subscription `apt update` fails on it.
for f in /etc/apt/sources.list.d/pve-enterprise.sources /etc/apt/sources.list.d/ceph.sources; do
    if [ -f "$f" ] && ! grep -q '^Enabled:' "$f"; then
        printf 'Enabled: no\n' >> "$f"
    fi
done
EOF
    reboot_node
    # Proxmox rewrites /etc/network/interfaces on boot from its own pending
    # copy, so add the SDN include after the last reboot. A normal Proxmox VE
    # install already has it; Proxmox keeps `source` lines from then on.
    node_ssh "grep -q '^source /etc/network/interfaces.d/' /etc/network/interfaces \
        || printf '\nsource /etc/network/interfaces.d/*\n' >> /etc/network/interfaces"
    node_ssh 'pveversion; pvesm status'
    log "ready: ssh with '$0 ssh', Proxmox API on https://127.0.0.1:8006"
}

down() {
    if [ -f "$DIR/qemu.pid" ]; then
        kill "$(cat "$DIR/qemu.pid")" 2>/dev/null || true
        rm -f "$DIR/qemu.pid"
    fi
    rm -f "$DIR/disk.qcow2" "$DIR/seed.iso"
    log "stopped"
}

case "${1:-}" in
    up) up ;;
    down) down ;;
    ssh) shift; node_ssh "$@" ;;
    *) echo "usage: $0 up|ssh CMD...|down" >&2; exit 2 ;;
esac
