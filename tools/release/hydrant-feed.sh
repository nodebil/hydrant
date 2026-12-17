#!/usr/bin/env bash
# Writes latest.yml and latest.yml.sig beside a release zip, for Hydrant's updater:
#   hydrant-feed.sh <zip> <version> <url of the release's files> <key.pem>
set -euo pipefail
zip="$1" version="$2" url="$3" key="$4"
feed="$(dirname "$zip")/latest.yml"
cat > "$feed" <<YML
version: $version
files:
  - url: $url/$(basename "$zip")
    sha512: $(openssl dgst -sha512 -binary "$zip" | base64 -w 0)
    size: $(stat -c %s "$zip")
YML
"$(command -v python3 || command -v python)" "$(dirname "$0")/manifest.py" sign "$feed" --key "$key"
