#!/usr/bin/env bash
# Copy the licence texts and notices a release archive must carry into DEST,
# under the names the archives list.
#   scripts/stage-licences.sh cli|bridge DEST
# Both binaries are GPL-3.0-or-later (LICENSES/binary-{cli,bridge}.txt), so
# both ship the GPL-3.0 text, plus the Apache-2.0 and LGPL-2.1 texts of the
# sources they are built from. `bridge` adds libopus's BSD notice, which the
# IAMF bridge links in on Windows and macOS, and iamf-rs's licence and notice,
# which it always links in.
set -euo pipefail
kind="${1:?usage: stage-licences.sh cli|bridge DEST}"
dest="${2:?usage: stage-licences.sh cli|bridge DEST}"
repo="$(cd "$(dirname "$0")/.." && pwd)"

cp "$repo/LICENSE" "$dest/LICENSE.GPL-3.0"
cp "$repo/LICENSES/Apache-2.0.txt" "$dest/LICENSE.Apache-2.0"
cp "$repo/dca/LICENSE" "$dest/LICENSE.LGPL-2.1"
cp "$repo/dca/NOTICE" "$dest/NOTICE.dca"
case "$kind" in
  cli)
    cp "$repo/LICENSES/binary-cli.txt" "$dest/LICENSES.txt"
    ;;
  bridge)
    cp "$repo/LICENSES/binary-bridge.txt" "$dest/LICENSES.txt"
    cp "$repo/LICENSES/Opus.txt" "$dest/LICENSE.Opus"
    cp "$repo/LICENSES/iamf-rs.txt" "$dest/LICENSE.iamf-rs"
    ;;
  *)
    echo "unknown kind: $kind" >&2
    exit 64
    ;;
esac
