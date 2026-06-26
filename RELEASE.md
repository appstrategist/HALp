# Releasing HALp

HALp ships as a **notarized DMG** built by [`.github/workflows/release.yml`](.github/workflows/release.yml).
Pushing a `v*` tag builds a universal app, signs it with your Apple **Developer ID**,
notarizes it with Apple, and attaches `HALp-<version>.dmg` to a GitHub Release.

A notarized build matters for two reasons:

- **No Gatekeeper wall.** New users open the app normally — no "Apple cannot
  check it for malware" dialog, no right-click → Open dance.
- **Permissions survive updates.** macOS ties Input Monitoring / Accessibility /
  Microphone grants to the signing identity. As long as **every release is signed
  with the same Developer ID certificate**, users keep their grants across
  updates instead of re-running the onboarding wizard each time.

The Whisper model is **not** in the build — the app downloads it on first launch
(see `download_model_with_ui` in [`src/main.rs`](src/main.rs)), so the DMG stays small.

---

## One-time setup

You need an **Apple Developer Program** membership ($99/yr). Everything below is
done once; after that, releases are just `git tag` + `git push`.

### 1. Create a "Developer ID Application" certificate

Easiest path (Xcode):

1. Xcode → **Settings → Accounts** → select your team → **Manage Certificates…**
2. Click **+** → **Developer ID Application** → Done.

Then export it as a `.p12` (this bundles the cert **and** its private key):

1. Open **Keychain Access** → **login** keychain → **My Certificates**.
2. Right-click **Developer ID Application: …** → **Export…** → save as `cert.p12`.
3. Set an export password — you'll store it as `P12_PASSWORD`.

> ⚠️ Keep this `.p12` safe and reuse it for **all** future releases. Regenerating
> it produces a new identity, which resets every user's permission grants.

Base64-encode it for GitHub:

```bash
base64 -i cert.p12 | pbcopy   # now paste into the BUILD_CERTIFICATE_BASE64 secret
```

### 2. Create an App Store Connect API key (for notarization)

1. Go to [App Store Connect → Users and Access → Integrations → App Store Connect API](https://appstoreconnect.apple.com/access/integrations/api).
2. Create a key with the **Developer** role. Download the `.p8` (**one time only**).
3. Note the **Key ID** and the **Issuer ID** shown on that page.

Base64-encode the key:

```bash
base64 -i AuthKey_XXXXXXXXXX.p8 | pbcopy   # paste into AC_API_KEY_BASE64
```

### 3. Add the GitHub repository secrets

Repo → **Settings → Secrets and variables → Actions → New repository secret**:

| Secret | Value |
|--------|-------|
| `BUILD_CERTIFICATE_BASE64` | base64 of `cert.p12` (step 1) |
| `P12_PASSWORD` | the password you set exporting the `.p12` |
| `KEYCHAIN_PASSWORD` | any random string (a throwaway CI keychain password) |
| `AC_API_KEY_ID` | App Store Connect API **Key ID** |
| `AC_API_ISSUER_ID` | App Store Connect API **Issuer ID** |
| `AC_API_KEY_BASE64` | base64 of the `.p8` key (step 2) |

---

## Cutting a release

1. Bump `version` in [`Cargo.toml`](Cargo.toml) and `CFBundleVersion` /
   `CFBundleShortVersionString` in [`Info.plist`](Info.plist) to match.
2. Commit, then tag and push:

   ```bash
   git tag v0.5.1
   git push origin v0.5.1
   ```

3. Watch the **Release** workflow in the Actions tab. Each `notarytool submit
   --wait` typically takes 1–3 minutes.
4. When it's green, the release has `HALp-0.5.1.dmg` attached.

### Verify on a clean Mac

Download the DMG (via a browser, so it gets the quarantine bit), then:

```bash
spctl -a -t open --context context:primary-signature -vv ~/Downloads/HALp-0.5.1.dmg
# expect: source=Notarized Developer ID  →  accepted
```

Open it, drag **HALp** to Applications, launch. You should see: no Gatekeeper
warning → the model-download window → the permissions wizard.

---

## Notes & troubleshooting

- **Local dev builds** still use [`build-app.sh`](build-app.sh), which self-signs
  for your machine only. That build is **not** notarized and is not for
  distribution — use the tagged CI release for that.
- **x86_64 cross-build fails?** The workflow builds both arches on the arm64
  runner via `lipo`. If the Intel C/C++ build of whisper.cpp ever breaks, split
  the build into a matrix with a `macos-13` (Intel) runner for the x64 slice and
  `lipo` the two artifacts together.
- **`No 'Developer ID Application' identity found`** means the `.p12` you exported
  was the wrong cert (e.g. "Apple Development" instead of "Developer ID
  Application") or didn't include its private key. Re-export from **My
  Certificates** with the disclosure triangle showing the key.
- **Notarization rejected?** Run `xcrun notarytool log <submission-id> --key …`
  locally to see the per-file reasons (usually a missing hardened runtime or an
  unsigned nested binary).
