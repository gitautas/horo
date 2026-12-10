#!/usr/bin/env bash
# Have Xcode make (or renew) the development provisioning profile for
# lt.uwu.uwum, which `build.sh device` signs with.
#
#   apps/ios/ios/profile.sh [device-udid]
#
# horo has no Xcode project, and Xcode only makes profiles for one: this
# generates a stub app with the same bundle id and builds it once with
# automatic signing, which registers the bundle id and the connected iPhone
# with the team and writes the profile to
# ~/Library/Developer/Xcode/UserData/Provisioning Profiles. Xcode must be
# signed in to the team's Apple account (Settings → Apple Accounts), and the
# iPhone connected and in Developer Mode. A free personal team's profiles
# last 7 days; run this again when installing fails with an expired profile.
#
# HORO_IOS_TEAM picks the team; it defaults to the one in the Apple
# Development certificate in the keychain.
set -euo pipefail

udid="${1:-$(xcrun devicectl list devices 2>/dev/null | awk '/physical/ && /available/ { for (i = 1; i <= NF; i++) if ($i ~ /^[0-9A-F]{8}-[0-9A-F]{16}$/) { print $i; exit } }')}"
: "${udid:?no iPhone connected: pass its UDID}"
team="${HORO_IOS_TEAM:-$(security find-certificate -c "Apple Development" -p | openssl x509 -noout -subject -nameopt multiline | sed -n 's/^ *organizationalUnitName *= *//p' | head -1)}"
: "${team:?no Apple Development certificate: set HORO_IOS_TEAM}"

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT
mkdir -p "$stub/Stub"
echo 'import SwiftUI
@main struct Stub: App { var body: some Scene { WindowGroup { Text("horo") } } }' > "$stub/Stub/Stub.swift"
cat > "$stub/project.yml" <<YML
name: Stub
options: { bundleIdPrefix: lt.uwu }
targets:
  Stub:
    type: application
    platform: iOS
    deploymentTarget: "15.0"
    sources: [Stub]
    settings:
      PRODUCT_BUNDLE_IDENTIFIER: lt.uwu.uwum
      DEVELOPMENT_TEAM: $team
      CODE_SIGN_STYLE: Automatic
      GENERATE_INFOPLIST_FILE: YES
YML
(cd "$stub" && xcodegen generate --quiet)
xcodebuild -project "$stub/Stub.xcodeproj" -scheme Stub -destination "id=$udid" \
  -derivedDataPath "$stub/build" -allowProvisioningUpdates -allowProvisioningDeviceRegistration \
  build -quiet
echo "profile for lt.uwu.uwum (team $team) is ready"
