# Run inside the checkout so rustup selects the CI toolchain.
configure_ci_linker() {
  local tmp ld_ver sysroot host gcc_ld_dir key value
  tmp=$(mktemp)
  ld_ver=$(echo 'fn main(){}' | rustc - -C link-arg=-Wl,--version -o "$tmp" 2>&1 || true)
  rm -f "$tmp"
  head -n 5 <<< "$ld_ver"
  if grep -qi lld <<< "$ld_ver"; then
    echo "Default host linker is already lld"
    return
  fi
  sysroot=$(rustc --print sysroot)
  host=$(rustc -vV | awk '/^host:/ { print $2 }')
  gcc_ld_dir="$sysroot/lib/rustlib/$host/bin/gcc-ld"
  key="CARGO_TARGET_$(tr 'a-z-' 'A-Z_' <<< "$host")_RUSTFLAGS"
  if [[ -x "$gcc_ld_dir/ld.lld" ]]; then
    value="-C link-arg=-B$gcc_ld_dir -C link-arg=-fuse-ld=lld"
  elif command -v ld.lld >/dev/null 2>&1; then
    value="-C link-arg=-fuse-ld=lld"
  else
    key=CARGO_BUILD_JOBS
    value=1
  fi
  echo "Setting $key=$value"
  export "$key=$value"
  if [[ -n ${GITHUB_ENV:-} ]]; then
    echo "$key=$value" >> "$GITHUB_ENV"
  fi
}
