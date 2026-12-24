# Microsoft Store build

Vuoom ships two Windows editions from one code base:

| | GitHub (installer) | Microsoft Store |
| --- | --- | --- |
| Package | NSIS / MSI, signed for the updater | MSIX, signed by the Store |
| Updates | Vuoom's own updater | the Store |
| App id | `dev.vuoom.desktop` | `dev.vuoom.store` |
| Recovery folder | `%TEMP%\vuoom-recovery` | `%TEMP%\vuoom-store-recovery` |

The two can be installed side by side. They keep separate settings, logs and unsaved takes.

Vuoom has been in the Store since 2026-12-24:
<https://apps.microsoft.com/detail/9P3LZBNTXNVW>. A GitHub release does not update it: each
version needs its own package and its own submission (**Start update** in Partner Center).

## What the Store edition changes

`cargo` feature `store` (in `src-tauri/Cargo.toml`) and the build variable `VUOOM_STORE=1`
(read by `vite.config.ts` as `__STORE_BUILD__`) go together:

- the updater plugin is not registered, Vuoom never looks for an update, and Settings > About
  has no update button;
- Vuoom asks Windows 11 for permission to record without the yellow border
  (`vuoom_capture::ask_for_borderless`). If the user says no, recordings work and the border
  shows on screen;
- "Open logs folder" opens the folder where Windows really keeps a packaged app's files
  (`%LOCALAPPDATA%\Packages\<family>\LocalCache\Local\dev.vuoom.store\logs`).

## Set up once (Partner Center)

1. Register as a developer at <https://storedeveloper.microsoft.com>.
2. In [Partner Center](https://partner.microsoft.com/dashboard), create an app and reserve the
   name.
3. Open **Product management > Product identity** and copy the three values into this
   repository's Actions variables (**Settings > Secrets and variables > Actions > Variables**):

   | Variable | Partner Center field |
   | --- | --- |
   | `STORE_IDENTITY_NAME` | Package/Identity/Name |
   | `STORE_PUBLISHER` | Package/Identity/Publisher (starts with `CN=`) |
   | `STORE_PUBLISHER_DISPLAY_NAME` | Package/Properties/PublisherDisplayName |

They are not secret: every installed package shows them. Until they are set, the workflow
builds a test package with a made-up identity, which the Store refuses.

## Make a package

Run **Actions > Microsoft Store package > Run workflow** (`.github/workflows/store.yml`). It:

1. builds the Store variant;
2. checks that it needs no Visual C++ runtime (`packaging/check-runtime.ps1`) and packs it with `packaging/msix/build.ps1` (manifest: `packaging/msix/AppxManifest.xml`);
3. installs a self-signed copy on the runner, starts it and checks that it stays up
   (`packaging/msix/smoke-test.ps1`);
4. attaches `vuoom-store-msix` to the run. The package is unsigned on purpose: the Store signs
   it.

Upload that `.msix` under **Packages** in the submission. Its version comes from
`tauri.conf.json`, with a fourth number the Store requires to be 0. Every upload needs a higher
version than the last.

## The submission form

The listing text, in English and Chinese, is in `packaging/msix/listing.md`. The rest of the form:

- **Restricted capability `runFullTrust`.** Partner Center asks why. For example: "Vuoom is a
  Win32 desktop screen recorder. It needs full trust to capture the screen, follow global
  mouse and keyboard input for automatic zooms and shortcuts, and use the hardware video
  encoder."
- **`graphicsCaptureWithoutBorder` / `graphicsCaptureProgrammatic`.** The user picks what to
  record in Vuoom's own window, and the border would be in the way on the recorded screen.
- **Privacy policy.** Required, because Vuoom can use the microphone and camera:
  <https://razee4315.github.io/Vuoom/privacy/>.
- **Notes for certification.** Say that recording starts from Record on the home screen, that
  `Ctrl+Shift+X` stops it, and that no account is needed.
- **System requirements.** Windows 10 2004 (build 19041) or later, x64. The interface needs the
  WebView2 runtime, which Windows 11 has and Windows 10 gets through Edge.
- **Store logos.** The Store shows the 1:1 box art and the 9:16 poster as the app's icon, in its
  install window for one. Both must be the app's own mark, large and centred, not a wordmark or a
  picture: at that size anything else is unreadable.
