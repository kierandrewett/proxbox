#!/usr/bin/env bash
# Boots a throwaway Proxmox VE 9 node under QEMU/KVM on a Debian host, for
# e2e/run.sh and e2e/cluster.sh. Nothing on the host changes outside
# TEST_NODE_DIR.
#
# Usage:
#   e2e/test-node.sh up        create, boot and install Proxmox VE (about 10 minutes)
#   e2e/test-node.sh ssh ...   run a command on the node as root
#   e2e/test-node.sh join      join this node to node 1's cluster, creating it
#                              if needed (node 2 and up); runs `link` on both
#   e2e/test-node.sh link      give this node its cluster link address
#   e2e/test-node.sh down      stop the node and delete its disk
#
# TEST_NODE=N picks the node (default 1). Node N is named pveN, keeps its
# files in TEST_NODE_DIR (node 1) or TEST_NODE_DIR-N, and gets the address
# 192.168.77.1N on a link the nodes on this host share, for the cluster.
#
# Needs on the host: /dev/kvm, qemu-system-x86, qemu-utils, cloud-image-utils
# (or genisoimage), openssh-client, curl.
# Host ports, bound to 127.0.0.1, for node N: ssh 2221+N, Proxmox API
# 8006+100(N-1), proxbox 8009+100(N-1). Node 1: 2222, 8006, 8009.
set -euo pipefail
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

N="${TEST_NODE:-1}"
case "$N" in [1-9]) ;; *) echo "TEST_NODE must be 1 to 9" >&2; exit 2 ;; esac
BASE="${TEST_NODE_DIR:-$HOME/.cache/proxbox-test-node}"
DIR="$BASE"
[ "$N" = 1 ] || DIR="$BASE-$N"
IMAGE_URL="https://cloud.debian.org/images/cloud/trixie/latest/debian-13-genericcloud-amd64.qcow2"
MEM="${TEST_NODE_MEM:-6144}"
CPUS="${TEST_NODE_CPUS:-4}"
DISK="${TEST_NODE_DISK:-30G}"
# A second disk holds an LVM thin pool, storage `local-lvm`, as on a
# standard Proxmox VE install: box disks there can be snapshotted and
# cloned, which directory storage cannot.
DATA_DISK="${TEST_NODE_DATA_DISK:-40G}"
NODE_NAME="pve$N"
GUEST_IP="10.0.2.15"
SSH_PORT=$((2221 + N))
API_PORT=$((8006 + 100 * (N - 1)))
PROXBOX_PORT=$((8009 + 100 * (N - 1)))
# The cluster link: a QEMU multicast socket every node on this host joins.
LINK_IP="192.168.77.1$N"
LINK_MAC="52:54:00:77:00:1$N"
FIRST_LINK_IP="192.168.77.11"
# One root key for every node: joining a cluster replaces a node's
# authorized_keys with the cluster's shared file, which has node 1's keys.
KEY="$BASE/id_ed25519"

log() { printf '[test-node %s] %s\n' "$NODE_NAME" "$*" >&2; }

node_ssh() {
    ssh -p "$SSH_PORT" -i "$KEY" -o BatchMode=yes -o StrictHostKeyChecking=no \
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
    local fwd="hostfwd=tcp:127.0.0.1:$SSH_PORT-:22,hostfwd=tcp:127.0.0.1:$API_PORT-:8006"
    fwd="$fwd,hostfwd=tcp:127.0.0.1:$PROXBOX_PORT-:8009"
    qemu-system-x86_64 -enable-kvm -cpu host -smp "$CPUS" -m "$MEM" \
        -drive file="$DIR/disk.qcow2",if=none,id=root \
        -device virtio-blk-pci,drive=root,bootindex=0 \
        -drive file="$DIR/seed.iso",if=virtio,format=raw \
        -drive file="$DIR/data.qcow2",if=none,id=data \
        -device virtio-blk-pci,drive=data,serial=proxbox-data \
        -netdev user,id=n0,"$fwd" \
        -device virtio-net-pci,netdev=n0 \
        -netdev socket,id=n1,mcast=230.0.0.1:1234,localaddr=127.0.0.1 \
        -device virtio-net-pci,netdev=n1,mac="$LINK_MAC" \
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
    rm -f "$DIR/disk.qcow2" "$DIR/data.qcow2"
    qemu-img create -q -f qcow2 -b "$DIR/base.qcow2" -F qcow2 "$DIR/disk.qcow2" "$DISK"
    qemu-img create -q -f qcow2 "$DIR/data.qcow2" "$DATA_DISK"
    mkdir -p "$BASE"
    [ -f "$KEY" ] || ssh-keygen -q -t ed25519 -N '' -f "$KEY"
    cat > "$DIR/user-data" <<EOF
#cloud-config
hostname: $NODE_NAME
manage_etc_hosts: false
disable_root: false
ssh_pwauth: false
users:
  - name: root
    ssh_authorized_keys:
      - $(cat "$KEY.pub")
EOF
    if command -v cloud-localds >/dev/null; then
        cloud-localds "$DIR/seed.iso" "$DIR/user-data"
    else
        # Hosts without cloud-image-utils (Fedora): the same NoCloud seed.
        printf 'instance-id: %s\nlocal-hostname: %s\n' "$NODE_NAME-$(date +%s)" "$NODE_NAME" > "$DIR/meta-data"
        genisoimage -quiet -output "$DIR/seed.iso" -volid cidata -joliet -rock "$DIR/user-data" "$DIR/meta-data"
    fi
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
    log "making LVM thin storage local-lvm on the data disk"
    node_ssh bash -s <<'EOF'
set -euo pipefail
disk=/dev/disk/by-id/virtio-proxbox-data
pvcreate -q "$disk"
vgcreate -q pve-data "$disk"
lvcreate -q -l 95%FREE --thinpool data pve-data
pvesm add lvmthin local-lvm --vgname pve-data --thinpool data --content rootdir,images
EOF
    node_ssh 'pveversion; pvesm status'
    log "ready: ssh with 'TEST_NODE=$N $0 ssh', Proxmox API on https://127.0.0.1:$API_PORT"
}

# Gives this node its address on the cluster link and maps its name to that
# address: Proxmox takes a node's cluster address from its name. Proxmox
# lists the link interface as `inet manual`; that stanza becomes static.
link() {
    node_ssh bash -s <<EOF
set -euo pipefail
ifname=\$(ip -o link | awk -F': ' '/$LINK_MAC/ {print \$2}')
[ -n "\$ifname" ] || { echo "no interface with MAC $LINK_MAC" >&2; exit 1; }
if ! grep -q "^iface \$ifname inet static" /etc/network/interfaces; then
    sed -i "/^iface \$ifname inet manual\$/d" /etc/network/interfaces
    printf '\nauto %s\niface %s inet static\n    address %s/24\n' "\$ifname" "\$ifname" $LINK_IP >> /etc/network/interfaces
fi
ifreload -a
printf '127.0.0.1 localhost\n$LINK_IP $NODE_NAME.test.internal $NODE_NAME\n' > /etc/hosts
systemctl restart pve-cluster
pvecm updatecerts --force
systemctl restart pveproxy
if [ -f /etc/corosync/corosync.conf ]; then systemctl restart corosync; fi
ip -br addr show "\$ifname"
EOF
}

# Joins this node to the cluster of node 1, over the shared link, and creates
# that cluster first if node 1 is not in one. Uses ssh between the nodes, as
# `pvecm add --use_ssh` does: this node gets node 1's test key.
join() {
    if [ "$N" = 1 ]; then
        log "node 1 holds the cluster; run join for node 2 and up"
        exit 2
    fi
    TEST_NODE=1 "$0" link
    link
    node_ssh "ping -c 3 -W 2 $FIRST_LINK_IP >/dev/null" || { log "node 1 does not answer on the link"; exit 1; }
    TEST_NODE=1 "$0" ssh "pvecm status >/dev/null 2>&1 || pvecm create proxbox-test --link0 $FIRST_LINK_IP"
    node_ssh 'install -d -m 700 /root/.ssh && cat > /root/.ssh/id_ed25519 && chmod 600 /root/.ssh/id_ed25519' \
        < "$KEY"
    node_ssh "ssh-keyscan -H $FIRST_LINK_IP >> /root/.ssh/known_hosts 2>/dev/null
        pvecm status >/dev/null 2>&1 || pvecm add $FIRST_LINK_IP --link0 $LINK_IP --use_ssh"
    node_ssh 'pvecm nodes'
}

down() {
    if [ -f "$DIR/qemu.pid" ]; then
        kill "$(cat "$DIR/qemu.pid")" 2>/dev/null || true
        rm -f "$DIR/qemu.pid"
    fi
    rm -f "$DIR/disk.qcow2" "$DIR/data.qcow2" "$DIR/seed.iso"
    log "stopped"
}

case "${1:-}" in
    up) up ;;
    join) join ;;
    link) link ;;
    down) down ;;
    ssh) shift; node_ssh "$@" ;;
    *) echo "usage: [TEST_NODE=N] $0 up|join|link|ssh CMD...|down" >&2; exit 2 ;;
esac
