#!/usr/bin/env bash
# OKOne compile image: office-registry-vpc.cn-hongkong.cr.aliyuncs.com/inner-public/cargo-chef/latest-rust-1.92/cargo-chef:latest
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
if [[ ! -d deps/optimism/superchain-registry/superchain ]]; then
    echo 'Initialize deps/optimism/superchain-registry with git submodule update --init --recursive deps/optimism.' >&2
    exit 1
fi

apt-get update
apt-get -y upgrade
apt-get install -y libclang-dev pkg-config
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

# op-reth's chainspec build script resolves superchain-registry next to rust/.
tar --exclude=target --exclude=.git --exclude="$sdk" -cf - Cargo.toml Cargo.lock rust-toolchain.toml \
    bin crates deps/libp2p-yamux deps/optimism/rust deps/optimism/superchain-registry \
    | tar -xf - -C "$work/src"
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
