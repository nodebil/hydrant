#!/usr/bin/env bash
# Writes the update file and its .sig beside a release file, for Hydrant's updater
# (latest.yml for the Windows zip, latest-linux.yml for the AppImage):
#   hydrant-feed.sh <file> <version> <url of the release's files> <key.pem>
set -euo pipefail
file="$1" version="$2" url="$3" key="$4"
name=latest.yml
[[ "$file" != *.AppImage ]] || name=latest-linux.yml
feed="$(dirname "$file")/$name"
cat > "$feed" <<YML
version: $version
files:
  - url: $url/$(basename "$file")
    sha512: $(openssl dgst -sha512 -binary "$file" | base64 -w 0)
    size: $(stat -c %s "$file")
YML
"$(command -v python3 || command -v python)" "$(dirname "$0")/manifest.py" sign "$feed" --key "$key"
