#!/usr/bin/env bash
# Cut a railgate release locally.
#
#   scripts/release.sh <version>
#
# Sets the version in the Cargo workspace, the Railway plugin and the npm
# packages, refreshes Cargo.lock, commits `release: v<version>` and tags
# `v<version>`. It never pushes; the push command is printed at the end.
set -euo pipefail

die() {
  printf 'release: %s\n' "$*" >&2
  exit 1
}

usage() {
  printf 'usage: %s <version>\n\nExample: %s 0.7.0-alpha.2\n' "$0" "$0"
}

if [[ $# -ne 1 ]]; then
  usage >&2
  exit 2
fi

version="${1#v}"
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z][0-9A-Za-z.-]*)?$ ]]; then
  die "invalid semver: $1"
fi

root="$(git rev-parse --show-toplevel 2>/dev/null)" || die "not inside a git repository"
cd "$root"

for file in Cargo.toml Cargo.lock plugins/railway/package.json packaging/npm/package.json; do
  [[ -f "$file" ]] || die "missing required file: $file"
done

if [[ -n "$(git status --porcelain)" ]]; then
  die "working tree is not clean; commit or stash changes first"
fi

if git rev-parse -q --verify "refs/tags/v$version" >/dev/null; then
  die "tag v$version already exists"
fi

python3 - "$version" <<'PY'
import json
import pathlib
import re
import sys

version = sys.argv[1]
root = pathlib.Path(".")

# Cargo.toml: only the version inside [workspace.package].
cargo = root / "Cargo.toml"
text = cargo.read_text()
new_text, count = re.subn(
    r'(?ms)^\[workspace\.package\]\s*\n(?:[^\[].*\n)*?version\s*=\s*"[^"]*"',
    lambda match: re.sub(r'version\s*=\s*"[^"]*"', f'version = "{version}"', match.group(0)),
    text,
    count=1,
)
if count != 1:
    raise SystemExit("release: could not find [workspace.package] version in Cargo.toml")
cargo.write_text(new_text)

def stamp(path: pathlib.Path, optional_deps: bool = False) -> None:
    data = json.loads(path.read_text())
    data["version"] = version
    if optional_deps:
        for name in data.get("optionalDependencies", {}):
            data["optionalDependencies"][name] = version
    path.write_text(json.dumps(data, indent=2) + "\n")

stamp(root / "plugins/railway/package.json")
stamp(root / "packaging/npm/package.json", optional_deps=True)
for path in sorted((root / "packaging/npm/platforms").glob("*/package.json")):
    stamp(path)
PY

# Refresh Cargo.lock for the new workspace version. `cargo metadata` validates
# the workspace; `cargo update --workspace` rewrites the lockfile entries for
# the workspace members without moving external dependencies.
cargo metadata --format-version 1 --no-deps >/dev/null
cargo update --workspace

# Re-releasing the version already in the workspace leaves Cargo.lock
# unchanged, so check its content rather than whether it moved.
if ! grep -A1 '^name = "railgate"$' Cargo.lock | grep -qx "version = \"$version\""; then
  die "Cargo.lock does not record railgate $version; workspace version update failed"
fi

git add Cargo.toml Cargo.lock plugins/railway/package.json packaging/npm
git commit -q -m "release: v$version"

if ! git rev-parse -q --verify "refs/tags/v$version" >/dev/null; then
  git tag -a "v$version" -m "v$version"
fi

branch="$(git symbolic-ref --quiet --short HEAD || true)"
printf '\nrelease: committed and tagged v%s\n' "$version"
printf 'Nothing was pushed. To publish:\n'
if [[ -n "$branch" ]]; then
  printf '  git push origin %s\n' "$branch"
else
  printf '  git push origin HEAD\n'
fi
printf '  git push origin v%s\n' "$version"
