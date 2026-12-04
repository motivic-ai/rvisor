# The guest's side of the root-disk lifecycle workload. Run as: sh -c "$(cat probe.sh)" probe COMMAND [ARG...]
# In the guest the only tool is a static busybox at /bin/busybox; PROBE_ROOT and host tools are for the tests.
R=${PROBE_ROOT:-}
if [ -x /bin/busybox ] && [ -z "${PROBE_ROOT:-}" ]; then bb() { /bin/busybox "$@"; }; else bb() { "$@"; }; fi

# One tab-separated line per path, so a name may hold spaces:
# F path sha256 "mode uid gid size nlink mtime inode" | L path target sha256-read-through-it (- when it leads
# to no regular file) | M path (missing) | O path (other)
state() {
  f=$R$1
  if [ -L "$f" ]; then
    through=-
    if [ -f "$f" ]; then sum=$(bb sha256sum "$f") || exit 4; through=${sum%% *}; fi
    printf 'L\t%s\t%s\t%s\n' "$1" "$(bb readlink "$f")" "$through"
  elif [ -f "$f" ]; then
    sum=$(bb sha256sum "$f") || exit 4
    printf 'F\t%s\t%s\t%s\n' "$1" "${sum%% *}" "$(bb stat -c '%a %u %g %s %h %Y %i' "$f")"
  elif [ -e "$f" ]; then printf 'O\t%s\n' "$1"
  else printf 'M\t%s\n' "$1"
  fi
}

cmd=$1
shift
case $cmd in
ping)
  echo pong
  ;;
mounts)
  bb cat /proc/mounts
  ;;
state)
  for p; do state "$p"; done
  ;;
write-check)
  # Create, write, flush, reopen for append, read back. A read-only root fails at the first step.
  f=$R${1%/}/.write-check.$$
  printf 'first\n' > "$f" || { echo "write_check=create_failed"; exit 3; }
  if bb fsync "$f" 2> /dev/null; then flush=fsync; else bb sync && flush=sync; fi
  printf 'second\n' >> "$f" || { echo "write_check=append_failed"; exit 3; }
  [ "$(bb cat "$f" | bb sha256sum)" = "$(printf 'first\nsecond\n' | bb sha256sum)" ] || { echo "write_check=readback_differs"; exit 3; }
  bb rm "$f" || { echo "write_check=unlink_failed"; exit 3; }
  echo "write_check=ok flush=$flush"
  ;;
mutate)
  # TAG NEW UNLINK RENAME OVERWRITE LINK CHMOD: the changes a clone must carry and a sibling must not see.
  tag=$1
  set -e
  printf 'new %s\n' "$tag" > "$R$2"
  bb rm "$R$3"
  bb mv "$R$4" "$R$4.renamed"
  # The tag goes over bytes 2..n+1. The client cannot compute the new digest (it has no file
  # content), so the bytes on both sides of the tag are checked here and the digest is reported.
  f=$R$5
  n=${#tag}
  first=$(bb head -c 1 "$f" | bb sha256sum)
  rest=$(bb tail -c +$((n + 2)) "$f" | bb sha256sum)
  printf '%s' "$tag" | bb dd of="$f" bs=1 seek=1 conv=notrunc 2> /dev/null
  [ "$(bb head -c 1 "$f" | bb sha256sum)" = "$first" ] \
    && [ "$(bb tail -c +$((n + 2)) "$f" | bb sha256sum)" = "$rest" ] \
    && [ "$(bb head -c $((n + 1)) "$f" | bb tail -c "$n")" = "$tag" ] \
    || { echo "mutate=overwrite_wrong"; exit 3; }
  bb ln "$R$6" "$R$6.link"
  bb chmod 640 "$R$7"
  bb touch -d @1600000000 "$R$7"
  bb sync
  sum=$(bb sha256sum "$f")
  echo "mutate=ok overwritten=${sum%% *}"
  ;;
*)
  echo "unknown probe command: $cmd" >&2
  exit 2
  ;;
esac
