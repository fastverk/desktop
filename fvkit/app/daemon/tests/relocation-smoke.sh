#!/usr/bin/env bash
# Exercise the public CLI without connecting to any installed daemon.
set -euo pipefail
fvd=$(cd "$(dirname "$1")" && pwd -P)/$(basename "$1")
cli=$(cd "$(dirname "$2")" && pwd -P)/$(basename "$2")
tmp=$(mktemp -d /tmp/fvr-smoke.XXXXXXXX)
tmp=$(cd "$tmp" && pwd -P)
umask 077
daemon=
cleanup() {
  if [[ -n "$daemon" ]]; then
    kill "$daemon" 2>/dev/null || true
    wait "$daemon" 2>/dev/null || true
  fi
}
trap cleanup EXIT
mkdir -p "$tmp/config" "$tmp/home" "$tmp/volume/legacy/box"
cat > "$tmp/config/config.toml" <<TOML
repos_root = "$tmp/volume"
meta_repo = "$tmp/volume"
output_user_root = "$tmp/output"
disk_cache = "$tmp/cache"
sources = []
TOML
export FASTVERK_CONFIG_DIR="$tmp/config" FASTVERK_SOCKET="$tmp/fvd.sock"
export FASTVERK_MAINTAIN_INTERVAL_SECS=0 HOME="$tmp/home"
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_TERMINAL_PROMPT=0
"$fvd" > "$tmp/daemon.log" 2>&1 & daemon=$!
for i in {1..60}; do
  [[ -S "$FASTVERK_SOCKET" ]] && break
  kill -0 "$daemon"
  sleep .25
done
[[ -S "$FASTVERK_SOCKET" ]]
repo="$tmp/volume/legacy/box"
destination="$tmp/volume/repos/github.com/example/box"
git -C "$repo" init -qb main
git -C "$repo" config user.email fixture@example.invalid
git -C "$repo" config user.name Fixture
git -C "$repo" remote add origin https://github.com/example/box.git
printf 'synthetic fixture\n' > "$repo/README"
git -C "$repo" add README
git -C "$repo" commit -qm fixture
oid=$(git -C "$repo" rev-parse HEAD)
"$cli" register reg-box box github.com example box "$repo" > "$tmp/register.log"
"$cli" project project-demo demo 0 86400 box > "$tmp/project.log"
if "$cli" relocate wrong-head box "$repo" 0000000000000000000000000000000000000000 > "$tmp/invalid.log" 2>&1; then
  echo 'stale HEAD unexpectedly succeeded' >&2
  exit 12
fi
grep -q 'repository HEAD changed' "$tmp/invalid.log"
[[ -d "$repo/.git" && ! -e "$destination" ]]
linked="$tmp/volume/worktrees/linked-task"
git -C "$repo" worktree add --detach "$linked" "$oid"
printf 'staged fixture\n' > "$linked/README"
git -C "$linked" add README
printf 'unstaged fixture\n' > "$linked/README"
printf 'untracked fixture\n' > "$linked/local"
cp "$repo/.git/worktrees/linked-task/index" "$tmp/index-before"
"$cli" relocate move-box box "$repo" "$oid" > "$tmp/move.log"
"$cli" relocate move-box box "$repo" "$oid" > "$tmp/retry.log"
cmp "$tmp/move.log" "$tmp/retry.log"
[[ ! -e "$repo" && "$(git -C "$destination" rev-parse HEAD)" == "$oid" ]]
cmp "$tmp/index-before" "$destination/.git/worktrees/linked-task/index"
[[ "$(git -C "$linked" rev-parse HEAD)" == "$oid" ]]
[[ "$(git -C "$linked" show :README)" == "staged fixture" ]]
[[ "$(cat "$linked/README")" == "unstaged fixture" ]]
[[ "$(cat "$linked/local")" == "untracked fixture" ]]
"$cli" snapshot > "$tmp/snapshot.log"
grep -Fq "path: \"$destination\"" "$tmp/snapshot.log"
"$cli" provision provision-demo fixture-task demo box=main > "$tmp/provision.log"
[[ "$(git -C "$tmp/volume/workspaces/fixture-task/src/github.com/example/box" rev-parse HEAD)" == "$oid" ]]
printf 'PASS: stale HEAD rejected; relocation and exact retry succeeded; provisioning used the new repository path.\n'
