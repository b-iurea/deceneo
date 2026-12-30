#!/usr/bin/env bash
# Makes the files of a release, in target/package/: the archive with the programs,
# deploy/ and the licences, install.sh, and their checksums. From the same commit
# it makes the same archive, wherever it runs.
#
#   scripts/package.sh [--tag vX.Y.Z]
#
# --tag: the tag that is being released. It has to be the version of Cargo.toml.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

die() {
    echo "error: $*" >&2
    exit 1
}

version="$(awk '/^\[/ { inside = $0 == "[workspace.package]" }
    inside && /^version = / { gsub(/"/, "", $3); print $3 }' Cargo.toml)"
[[ -n $version ]] || die "there is no version in Cargo.toml"
if (($#)); then
    [[ $# == 2 && $1 == --tag ]] || die "usage: scripts/package.sh [--tag vX.Y.Z]"
    [[ $2 == "v$version" ]] || die "the tag is $2, and the version in Cargo.toml is $version"
fi
# The two places that a new version has to change by hand.
grep --quiet --line-regexp --fixed-strings "    local released=$version" deploy/setup/install.sh ||
    die "deploy/setup/install.sh is not for version $version: change \`released\` there"
# All that is in deploy/ goes into the archive, also what git does not know.
unknown="$(git status --porcelain --ignored deploy)"
[[ -z $unknown ]] || die "deploy/ is not as in the last commit. Commit, or take away:"$'\n'"$unknown"

scripts/build-release.sh
name=deceneo-$version-x86_64-linux
out=target/package
rm -rf -- "$out"
mkdir -p "$out/$name/bin"
for program in deceneo-gateway deceneo-agent deceneo-ctl deceneo-dashboard; do
    install -m 755 "target/x86_64-unknown-linux-musl/release/$program" "$out/$name/bin/"
done
cp -R deploy LICENSE NOTICE "$out/$name/"
echo "$version" >"$out/$name/VERSION"
scripts/licences.sh "$out/$name/THIRD-PARTY-LICENSES"
# Whatever the umask of whoever runs this.
chmod -R u=rwX,go=rX "$out/$name"

made="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}"
tar --create --directory "$out" --sort=name --format=ustar --mtime="@$made" \
    --owner=0 --group=0 --numeric-owner "$name" | gzip --no-name --best >"$out/$name.tar.gz"
rm -rf -- "${out:?}/$name"
install -m 755 deploy/setup/install.sh "$out/"
(cd "$out" && sha256sum "$name.tar.gz" install.sh >SHA256SUMS)
echo
(cd "$out" && ls -l && cat SHA256SUMS)
