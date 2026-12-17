# device-hub-logi: battery tray + self-update + README

Repo: ~/projects/gitwork/device-hub-logi (branch main). Do NOT touch untracked files
(DETAILED_CHANGES.md etc.). UI text, README, comments in Japanese. Instructions here in English.

## Task 1: README rewrite (Japanese only)
Rewrite README.md in Japanese only, same style as other public forks of this owner:
- State this is a fork of pity-zxcv/device-hub, and list fork differences:
  Logicool (Logitech) HID++ support (ERGO K860 / MX Ergo: key/button remapping,
  F-lock handling, battery), preset overwrite, profile apply by device selection,
  process automation, plus the new features from tasks 2-3 below.
- State clearly it is NOT an official Logicool product.
- Keep useful upstream feature description, translated to Japanese. Keep screenshot link.
- Install/update section: GitHub Releases, auto-update after first manual install.

## Task 2: Battery tray display incl. Xbox controller
- Existing tray code: crates/device-hub/src/tray.rs + app.rs on_tray_event/tray_tick.
  Existing battery data: HID++ (K860/MX Ergo) via devhub-hid hidpp.rs, other devices too.
- Add Xbox controller battery via Windows.Gaming.Input (windows crate):
  adapter / USB / Bluetooth, real percentage. Clean-room implementation only;
  do NOT copy BatteryHub code (GPLv3). Spec reference: refresh ~60s, red below 15%.
- Tray: tooltip and/or menu showing each device battery (name, %, charging mark),
  low-battery indication (icon color change or menu marker). Keep it simple and robust:
  no crash when no controller, handle disconnect.
- Setting toggle to enable/disable battery tray display if the prefs system allows easily.
- Windows-only code must be cfg-gated so Linux `cargo check` still passes if it did before.

## Task 3: Self-update via GitHub Releases + minisign (Arke style)
Reference implementation: /mnt/ssd4tb/muse-projects/arke-scope/crates/app/src/update_sig.rs
and its .github/workflows/release.yml (read them; adapt, do not copy blindly).
- Fork minisign public key (bake into app): RWTGUARYNH//0jsig7zR8A2XB3A2VnsZ56HJ4ht+EHRfHml7jDMjyxlt
- App checks https://api.github.com/repos/TobuHituzi/device-hub-logi/releases/latest
  (repo is being made public), compares version with Cargo.toml version (currently 0.3.0;
  bump to 0.4.0 for this release), downloads asset, verifies minisign signature
  (trusted comment must be exactly `file:<asset> version:<version>`), then replaces
  the exe (rename running exe to .old, move new into place) and restarts, or if
  in-place replace is too risky, downloads + verifies + prompts and opens the folder.
  Prefer real in-place update with .old cleanup on next start.
- Asset naming: device-hub-<version>-windows-x64.zip (containing exe etc. as
  scripts/package-windows.ps1 stages) plus .minisig and .sha256.
  NOTE: updating from a zip needs extraction; alternatively ship device-hub-<version>.exe
  single file for update + zip for manual install. Choose the simpler robust design
  and document it in the report. Check what package-windows.ps1 produces (devhub_obs.dll
  companion?) — if the dll must update too, zip extraction approach is required.
- Update check UI: settings/about area or tray menu item "更新を確認", plus
  automatic check on startup (quiet, only notify when new version exists).
  Setting toggle for auto check if easy.
- New workflow .github/workflows/release.yml: on tag v*.*.* push, windows-latest,
  cargo build --release, package, sign assets with minisign using GitHub secret
  MINISIGN_SECRET_KEY (legacy -l format, trusted comment as above), verify signature
  in workflow, publish GitHub Release with gh CLI. Third-party actions SHA-pinned
  (match existing ci.yml style; note ci.yml uses actions/checkout@v4 unpinned —
  pin in the new file at least). Keep existing ci.yml latest-build flow working.
- Version source: tag must match Cargo.toml version; workflow should fail if mismatch.

## Verification
- cargo check --workspace, cargo test --workspace, cargo clippy (fix warnings you introduce).
- Unit tests for version comparison and signature verification where feasible.
- Commit with a Japanese commit message. Do NOT push, do NOT tag (supervisor does that
  after GitHub secret registration). Write report to device-hub-battery-report.md (untracked):
  design choices, changed files, test results, how update flow works, what remains manual.
