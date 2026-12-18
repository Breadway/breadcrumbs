#!/usr/bin/env bash
# Publish debug symbols for release binaries to the breadbug symbol store.
#
# Delegates to bread-ecosystem's scripts/publish-symbols.sh at the commit
# pinned in ci/bread-ecosystem.rev. The checkout is private to this invocation
# under BREAD_CI_TMP (default /tmp) from BREAD_ECOSYSTEM_URL, and fails closed
# if the pinned revision or scripts/publish-symbols.sh cannot be checked out
# or executed.
#
# Usage: ci/publish-symbols.sh <unstripped-binary>...
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REV="$(cat "${ROOT}/ci/bread-ecosystem.rev")"
ECOSYSTEM_URL="${BREAD_ECOSYSTEM_URL:-https://git.breadway.dev/Breadway/bread-ecosystem.git}"
TMP_BASE="${BREAD_CI_TMP:-/tmp}"
WORK="$(mktemp -d "${TMP_BASE%/}/bread-ecosystem-publish-XXXXXX")"
cleanup() {
    rm -rf -- "$WORK"
}
trap cleanup EXIT

if ! git clone --quiet "$ECOSYSTEM_URL" "$WORK"; then
    echo "::error::publish-symbols: could not clone bread-ecosystem from ${ECOSYSTEM_URL}" >&2
    exit 1
fi
if ! git -C "$WORK" checkout --quiet "$REV"; then
    echo "::error::publish-symbols: could not check out pinned bread-ecosystem rev ${REV}" >&2
    exit 1
fi
if [ "$(git -C "$WORK" rev-parse HEAD)" != "$REV" ]; then
    echo "::error::publish-symbols: bread-ecosystem checkout is not at pinned rev ${REV}" >&2
    exit 1
fi

SCRIPT="${WORK}/scripts/publish-symbols.sh"
if [ ! -f "$SCRIPT" ] || [ ! -x "$SCRIPT" ]; then
    echo "::error::publish-symbols: pinned bread-ecosystem rev ${REV} does not provide an executable scripts/publish-symbols.sh" >&2
    exit 1
fi

status=0
bash "$SCRIPT" "$@" || status=$?
exit "$status"
