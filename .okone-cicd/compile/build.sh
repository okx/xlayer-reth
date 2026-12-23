#!/usr/bin/env bash
# Use a Rust compile image with rustup and the native build dependencies.
# Initialize deps/optimism before compiling. Publish build/ to the image stage.
# For private SDK access, set GIT_TOKEN or allow this project to use CI_JOB_TOKEN.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
root=$PWD
profile=${BUILD_PROFILE:-release}
features=${FEATURES:-kms}
sdk=deps/optimism/rust/xlayer-kms/stubs/ok-kms-rust

mkdir -p build target
rm -f build/op-reth
if [[ ! -f deps/optimism/rust/xlayer-kms/Cargo.toml ]]; then
    echo 'Initialize the deps/optimism submodule before building.' >&2
    exit 1
fi
# aws-lc-sys rejects the runner's default cc in its memcmp self-test.
# Some images only expose a versioned Clang driver.
find_clang() {
    local driver
    for driver in clang clang-{22..10} /usr/lib/llvm-*/bin/clang; do
        if command -v "$driver" >/dev/null && "$driver" --version >/dev/null 2>&1; then
            command -v "$driver"
            return
        fi
    done
    return 1
}

if [[ -r /etc/os-release ]]; then
    grep '^PRETTY_NAME=' /etc/os-release || true
fi
native_deps_ready() {
    find_clang >/dev/null || return 1
    command -v pkg-config >/dev/null || return 1
    if command -v dpkg-query >/dev/null; then
        dpkg-query -W -f='${Status}' libclang-dev 2>/dev/null | grep -q 'install ok installed'
    elif command -v rpm >/dev/null; then
        rpm -q clang-devel >/dev/null
    fi
}

if ! native_deps_ready; then
    if command -v apt-get >/dev/null; then
        apt-get update
        apt-get install -y clang libclang-dev pkg-config
    elif command -v dnf >/dev/null; then
        dnf install -y clang clang-devel pkgconf-pkg-config
    elif command -v microdnf >/dev/null; then
        microdnf install -y clang clang-devel pkgconf-pkg-config
    elif command -v yum >/dev/null; then
        yum install -y clang clang-devel pkgconfig
    fi
fi
if ! CC=$(find_clang); then
    echo 'No working Clang driver found. Use a compile image with clang, libclang and pkg-config.' >&2
    exit 1
fi
export CC
"$CC" --version
pkg-config --version
rustup show

# Isolate the private SDK and lockfile from the checkout.
work=$(mktemp -d "$root/target/okone.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work"/{.cargo,src}
cat > "$work/.cargo/config.toml" <<'TOML'
[source.crates-io]
replace-with = "security-gateway"

[source.security-gateway]
registry = "sparse+https://test-securitygateway.okg.com/cargo/ok-rust-registry/index/"

[net]
git-fetch-with-cli = true
TOML

tar --exclude=target --exclude="$sdk" -cf - Cargo.toml Cargo.lock rust-toolchain.toml \
    bin crates deps/libp2p-yamux deps/optimism/rust | tar -xf - -C "$work/src"
cd "$work/src"
# Read the job token only when Git requests credentials. Keep it out of URLs.
GIT_TOKEN="${GIT_TOKEN:-${CI_JOB_TOKEN:-}}" GIT_TERMINAL_PROMPT=0 \
    git -c credential.helper= \
        -c 'credential.https://gitlab.okg.com.helper=!f() { if [ "$1" = get ]; then printf "username=gitlab-ci-token\npassword=%s\n" "$GIT_TOKEN"; fi; }; f' \
        clone --depth 1 --branch "${KMS_CRATE_TAG:-v1.0.0}" \
        https://gitlab.okg.com/okcoin-commons/ok-kms-rust.git "$sdk"
rm -rf "$sdk/.git"

# Keep Cargo artifacts outside the temporary SDK checkout so cleanup preserves them.
export CARGO_TARGET_DIR="$root/target"
cargo build --profile "$profile" --features "$features" \
    --manifest-path bin/node/Cargo.toml --bin xlayer-reth-node

case "$profile" in
    dev|test) profile=debug ;;
    bench) profile=release ;;
esac
binary="$CARGO_TARGET_DIR/$profile/xlayer-reth-node"
if grep -aF OK_KMS_STUB "$binary" >/dev/null; then
    echo 'ERROR: xlayer-reth-node linked against the ok-kms-rust stub' >&2
    exit 1
else
    [[ $? == 1 ]] || exit 1
fi
cp "$root"/LICENSE* "$root/build/"
install -m 755 "$binary" "$root/build/op-reth"
