# Prepare a disposable runner's compiler artifacts from public, trusted main.
set -euo pipefail
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_BUILD_JOBS=8
repo=$1
project=${repo#*/}
workspace="$HOME/actions/_work/$project/$project"
mkdir -p "$(dirname "$workspace")"
git init -q "$workspace"
cd "$workspace"
git remote add origin "https://github.com/$repo"
git fetch -q --depth 1 --no-tags origin "$2"
git checkout -q --detach FETCH_HEAD
configure_ci_linker
export CARGO_TARGET_DIR="$workspace/target"
# Clippy and the test profile can invalidate each other's workspace fingerprints.
CARGO_TARGET_DIR="$HOME/rvisor-ci-checks" cargo xtask check
cargo nextest run --workspace --no-run
# checkout@v4 cleans the worktree. Hide target until checkout has finished.
mv target "$HOME/rvisor-ci-target"
git rev-parse HEAD > "$HOME/rvisor-ci-base"
