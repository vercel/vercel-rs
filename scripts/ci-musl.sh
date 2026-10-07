#!/usr/bin/env sh
# Portability gate (see lat.md/portability.md#Verification In CI):
#   1. build + test the workspace for linux-musl in rust:<pinned>-alpine
#   2. assert the test binaries are statically linked
#   3. run TLS tests inside an empty `scratch` image (no libc, no CA files)
# Used by CI and runnable locally: ./scripts/ci-musl.sh
set -eu
cd "$(dirname "$0")/.."

RUST_VERSION=$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)
TARGET_DIR=target/musl
IMAGE=vercel-rs-scratch-test

echo "==> cargo test (rust:$RUST_VERSION-alpine)"
docker run --rm --user "$(id -u):$(id -g)" \
  -v "$PWD:/src" -w /src \
  -e CARGO_HOME=/src/.cargo-musl \
  -e CARGO_TARGET_DIR="/src/$TARGET_DIR" \
  -e RUSTUP_TOOLCHAIN="$RUST_VERSION" \
  "rust:$RUST_VERSION-alpine" \
  sh -c 'cargo test --workspace --locked --profile ci &&
         cargo test -p vercel-core --locked --profile ci --test live_tls --no-run'

newest() { ls -t "$TARGET_DIR"/ci/deps/"$1"-* | grep -v '\.d$' | head -n 1; }
CUSTOM_CA=$(newest custom_ca)
LIVE_TLS=$(newest live_tls)

echo "==> static linking"
for bin in "$CUSTOM_CA" "$LIVE_TLS"; do
  file "$bin"
  # x86_64 Alpine produces "static-pie linked", aarch64 "statically linked".
  file "$bin" | grep -Eq "statically linked|static-pie linked" || { echo "not static: $bin"; exit 1; }
done

echo "==> scratch image"
CONTEXT=$(mktemp -d)
trap 'rm -rf "$CONTEXT"; docker rmi -f "$IMAGE" >/dev/null 2>&1 || true' EXIT
cp "$CUSTOM_CA" "$CONTEXT/custom_ca"
cp "$LIVE_TLS" "$CONTEXT/live_tls"
printf 'FROM scratch\nCOPY custom_ca live_tls /\n' | docker build -q -t "$IMAGE" -f - "$CONTEXT" >/dev/null
docker run --rm "$IMAGE" /custom_ca --exact rejects_untrusted_private_ca trusts_extra_corporate_root negotiates_post_quantum_key_exchange
docker run --rm "$IMAGE" /live_tls --ignored
echo "==> musl + scratch: OK"
