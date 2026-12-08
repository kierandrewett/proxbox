set shell := ["bash", "-euo", "pipefail", "-c"]

# Format check and lints, warnings as errors.
check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings

# Unit tests.
test:
    cargo test --workspace

# Build the Debian package into target/debian/.
deb:
    cargo build --release --locked -p proxbox
    cargo deb --locked --no-build -p proxbox

# Live end-to-end run against a Proxmox VE node; see the header of e2e/run.sh.
e2e:
    e2e/run.sh

# Live end-to-end run against a two-node cluster; see the header of e2e/cluster.sh.
e2e-cluster:
    e2e/cluster.sh
