#!/usr/bin/env bash
# Documents the workspace in the current directory the way docs.rs would, into
# ${CARGO_TARGET_DIR:-target}/doc, and writes its `cargo metadata` to $1.
#
# Mirrors docs.rs: nightly, each crate's docs.rs features and rustdoc-args
# (`--cfg docsrs` for the feature badges), and -Zrustdoc-map so dependency links
# point at docs.rs. One cargo doc per crate, since each has its own feature set;
# they share one doc directory, so links between workspace crates stay relative.
set -euo pipefail

metadata=$1
doc=${CARGO_TARGET_DIR:-target}/doc

# A cached target directory can hold pages for items that no longer exist.
rm -rf "$doc"
cargo metadata --no-deps --format-version 1 --locked > "$metadata"
# rustdoc detects local dependency docs by directory existence at build time,
# so reserve every crate's destination before documenting any.
jq -r '.packages[].targets[] | select(.kind | index("lib")) | .name' "$metadata" |
while IFS= read -r lib; do mkdir -p "$doc/$lib"; done
jq -r '.packages[] | (.metadata.docs.rs // {}) as $d | [
    .name,
    ([if $d["all-features"] then "--all-features" else "--features=\(($d.features // []) | join(","))" end]
      + if $d["no-default-features"] then ["--no-default-features"] else [] end | join(" ")),
    (($d["rustdoc-args"] // []) | join(" "))
  ] | @tsv' "$metadata" |
while IFS=$'\t' read -r name flags args; do
  # shellcheck disable=SC2086
  RUSTDOCFLAGS="$args -Zunstable-options --enable-index-page" \
    cargo +nightly doc -p "$name" $flags --no-deps --locked -Zrustdoc-map
done
