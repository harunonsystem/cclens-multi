#!/usr/bin/env bash
# Check every commit about to leave the machine. Rebased or cherry-picked
# commits skip pre-commit and keep their original author. Reads git's pre-push
# stdin: <local ref> <local sha> <remote ref> <remote sha> per pushed ref.
set -euo pipefail

zero=0000000000000000000000000000000000000000
upstream=refs/remotes/upstream/main
script_dir=$(unset CDPATH; cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(unset CDPATH; cd -- "$script_dir/../.." && pwd)

# PATH can contain a newer incompatible betterleaks before this repository's
# pinned one. The repository declares its scanner in mise.toml, so prefer that
# exact resolution and fail closed when it is unavailable. Resolve it lazily so
# a deletion-only push does not need a scanner at all.
betterleaks_bin=''
resolve_betterleaks() {
  [[ -n $betterleaks_bin ]] && return
  if command -v mise >/dev/null 2>&1; then
    if ! betterleaks_bin=$(mise -C "$repo_root" which betterleaks); then
      echo "privacy: mise could not resolve the repository's declared betterleaks" >&2
      exit 1
    fi
  else
    if command -v betterleaks >/dev/null; then
      betterleaks_bin=$(command -v betterleaks)
    fi
  fi
  if [[ -z $betterleaks_bin || $betterleaks_bin == *$'\n'* || ! -x $betterleaks_bin ]]; then
    echo "privacy: no executable betterleaks found for this repository" >&2
    exit 1
  fi
}
while read -r _ local _ remote; do
  [[ $local == "$zero" ]] && continue # branch deletion
  resolve_betterleaks
  range=()
  # Upstream commits are already public and not ours to fix.
  git rev-parse -q --verify "$upstream" >/dev/null && range=("^$upstream")
  if [[ $remote == "$zero" ]]; then
    range+=("$local" --not --remotes)
  else
    range+=("$remote..$local")
  fi
  bash scripts/check-identity.sh "${range[@]}"
  "$betterleaks_bin" git --log-opts="${range[*]}" --include=commit-messages \
    --config .betterleaks.toml --redact --no-banner
done
