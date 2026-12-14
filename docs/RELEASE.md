# Releasing bahia

## Design

- **macOS (`Bahia-macos.dmg`, `Bahia-CLI-macos.dmg`)** is built, signed with Developer ID Application (Hardened Runtime, zero exception entitlements), notarized with Apple Notary service, and stapled **locally** so Apple signing credentials never touch GitHub Actions.
- **Linux (`bahia-linux-x86_64.tar.gz`)** is built on `ubuntu-22.04` (glibc 2.35 floor) by `.github/workflows/release.yml`, with `contents: read` on the build job and `contents: write` restricted to the publish job.

## Release checklist

1. Bump versions in `Cargo.toml`, `desktop/Cargo.toml`, and `desktop/tauri.conf.json`, update `CHANGELOG.md`, and run all gates (`scripts/verify.sh` + `desktop/` fmt, clippy, test).
2. Tag and push the release commit:
   ```bash
   git tag -a vX.Y.Z -m "bahia vX.Y.Z"
   git push origin main vX.Y.Z
   ```
3. Build, sign, notarize, and verify the universal macOS DMGs locally (copy `.env.signing.example` to `.env.signing` once):
   ```bash
   scripts/build_mac_release.sh
   scripts/verify_mac.sh
   ```
4. Create the GitHub Release and upload the macOS artifacts:
   ```bash
   gh release create vX.Y.Z \
     --title "bahia vX.Y.Z" \
     --generate-notes \
     release/Bahia-macos.dmg \
     release/Bahia-CLI-macos.dmg \
     release/SHA256SUMS-macos.txt
   ```
5. Trigger the Linux release workflow to attach `bahia-linux-x86_64.tar.gz` and `SHA256SUMS-linux.txt` to the same release:
   ```bash
   gh workflow run release.yml -f tag_name=vX.Y.Z
   ```
