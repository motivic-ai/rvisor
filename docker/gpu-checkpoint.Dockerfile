# Pinned GLIBC 2.28 build container for `rvisor-gpu-checkpoint` (Issue #1779).
#
# Built and invoked automatically by `cargo xtask gpu-checkpoint`.
# AlmaLinux 8 provides GNU libc 2.28 on both x86_64 and arm64, matching the
# oldest supported guest glibc floor. A static `libgcc_s.so` linker script
# eliminates `libgcc_s.so.1` from `DT_NEEDED` when paired with `-C panic=abort`
# and `-Wl,--as-needed`.
FROM almalinux:8@sha256:768bedc30fe0a536adb0a65d2eddb7caad364e514fbddd0ae9e026975f590342

ARG RUST_TOOLCHAIN=1.100.0

ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    RUSTUP_TOOLCHAIN=${RUST_TOOLCHAIN} \
    PATH=/usr/local/cargo/bin:$PATH

RUN dnf install -y --setopt=install_weak_deps=0 \
        gcc \
        binutils \
        ca-certificates \
    && dnf clean all \
    && rm -rf /var/cache/dnf \
    && ldd --version | head -n 1 | grep -q '2\.28'

RUN curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs \
        | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "${RUST_TOOLCHAIN}" \
    && rustc --version \
    && cargo --version

RUN GCC_DIR="$(dirname "$(gcc -print-libgcc-file-name)")" \
    && mkdir -p /usr/local/lib/rvisor-static-libgcc \
    && printf 'GROUP ( %s/libgcc_eh.a %s/libgcc.a )\n' "$GCC_DIR" "$GCC_DIR" \
        > /usr/local/lib/rvisor-static-libgcc/libgcc_s.so \
    && chmod -R a+rX /usr/local/rustup /usr/local/cargo /usr/local/lib/rvisor-static-libgcc

WORKDIR /work
