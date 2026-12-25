#!/usr/bin/env bash
# Build the package for Fedora and openSUSE into
# packaging/rpm/out/unpakt-<version>-1.<x86_64|aarch64>.rpm.
# Used by .github/workflows/packages.yml; run it from the repository root on
# Ubuntu 24.04 with a Rust toolchain on PATH. That has the oldest glibc, GTK and
# libadwaita that unpakt supports, so one package runs on every newer system.
#
#   packaging/rpm/build.sh
#
# Needs: build-essential, libgtk-4-dev, libadwaita-1-dev, rpm, file.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out="$here/out"
cd "$root"

version=$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version *= *"\(.*\)"/\1/p}' Cargo.toml)
if [[ -z $version ]]; then
    echo "Could not read the workspace version from Cargo.toml" >&2
    exit 1
fi

arch=$(uname -m)

# Reproducible timestamps, see the macros below.
if [[ -z ${SOURCE_DATE_EPOCH:-} ]]; then
    SOURCE_DATE_EPOCH=$(git log -1 --format=%ct 2>/dev/null || date +%s)
fi
export SOURCE_DATE_EPOCH

cargo build --release --locked -p unpakt-cli -p unpakt-gui
target=${CARGO_TARGET_DIR:-target}/release

rm -rf "$out"
stage="$out/stage"
share="$stage/usr/share"
install -Dm755 -s "$target/unpakt" "$target/unpakt-gui" -t "$stage/usr/bin/"
install -Dm644 data/io.github.krotrn.Unpakt.desktop -t "$share/applications/"
install -Dm644 data/io.github.krotrn.Unpakt.metainfo.xml -t "$share/metainfo/"
install -Dm644 data/icons/hicolor/scalable/apps/io.github.krotrn.Unpakt.svg \
    -t "$share/icons/hicolor/scalable/apps/"
install -Dm644 LICENSE-MIT LICENSE-APACHE -t "$share/licenses/unpakt/"
install -Dm644 CHANGELOG.md README.md -t "$share/doc/unpakt/"
"$target/unpakt" completion bash |
    install -Dm644 /dev/stdin "$share/bash-completion/completions/unpakt"
"$target/unpakt" completion zsh |
    install -Dm644 /dev/stdin "$share/zsh/site-functions/_unpakt"
"$target/unpakt" completion fish |
    install -Dm644 /dev/stdin "$share/fish/vendor_completions.d/unpakt.fish"

sed -e "s|@VERSION@|$version|" -e "s|@STAGE@|$stage|" "$here/unpakt.spec.in" > "$out/unpakt.spec"

# Ubuntu's rpmbuild would strip and compress the files its own way, and record
# this machine's name and clock.
rpmbuild -bb --quiet --target "$arch" \
    --define "_topdir $out/rpmbuild" \
    --define "_rpmdir $out" \
    --define "_rpmfilename %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm" \
    --define "_buildhost unpakt" \
    --define "use_source_date_epoch_as_buildtime 1" \
    --define "clamp_mtime_to_source_date_epoch 1" \
    --define "_binary_payload w19.zstdio" \
    --define "__os_install_post %{nil}" \
    --define "_build_id_links none" \
    --define "debug_package %{nil}" \
    "$out/unpakt.spec"

rpm="$out/unpakt-$version-1.$arch.rpm"
if ! rpm -qp --requires "$rpm" | grep -q '^libgtk-4\.so'; then
    echo "rpmbuild found no library dependencies" >&2
    exit 1
fi
rm -rf "$stage" "$out/rpmbuild" "$out/unpakt.spec"
ls -1 "$rpm"
