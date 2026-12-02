# Installing Iris releases

Download installers and archives only from the [official GitHub Releases page](https://github.com/t-koba/iris/releases). Before opening a file, compare its SHA-256 with the matching `.sha256` file. A match confirms equality with the checksum published alongside that release; it does not authenticate the publisher or prove that the file is safe or approved by the operating system.

## Trust status

Check the title and notes of the release you download. Releases are **unsigned by default**: the macOS app has an ad-hoc signature that does not identify the publisher, the PKG is unsigned, neither is notarized, and Windows setup has no Authenticode signature. In the optional signed tag mode, the macOS app and PKG are signed with Developer ID and notarized, and Windows setup is Authenticode-signed and timestamped. The Windows ZIP’s `Iris.exe` and Linux packages remain unsigned in both modes.

First-open prompts on a normally browser-downloaded copy of Iris have not been observed. OS version, download provenance, and device policy can change the result.

If an OS or antivirus product identifies Iris as malware, reports that it is damaged, or blocks it under a security policy, stop. Do not disable system-wide protections to install Iris.

## macOS

Iris requires macOS 14 or later. If you downloaded an unsigned release, prefer `Iris-macos.zip`: extract `Iris.app` and try to open the app. Depending on macOS version and policy, Gatekeeper may display **“Iris” cannot be opened because the developer cannot be verified** or **“Iris” cannot be opened because Apple cannot check it for malicious software**. These are examples of macOS warning wording, not prompts observed on a normally downloaded Iris copy.

Only after confirming the official download and its SHA-256, and only for an unidentified-developer / unverified-app warning (not a malware or damage warning), you may choose Apple's documented per-app approval flow:

1. Try opening `Iris.app` once.
2. Open Apple menu → **System Settings** → **Privacy & Security**, then find **Security**.
3. Select **Open Anyway** for Iris, authenticate if requested, and confirm the final prompt.
4. Open Iris again.

Apple says **Open Anyway** is available for about one hour after you first try to open the app. This is a security exception, not evidence that Apple signed, notarized, or approved Iris. Apple's instructions describe opening an app; they do not establish that the same flow applies when Gatekeeper blocks the `.pkg` installer itself. If the package is blocked, do not use a command-line or system-wide bypass: use the ZIP and apply the app flow only if macOS offers it for `Iris.app`, or stop.

See Apple's [instructions for opening an app by overriding security settings](https://support.apple.com/guide/mac-help/open-an-app-by-overriding-security-settings-mh40617/mac) and [Safely open apps on your Mac](https://support.apple.com/en-us/102445).

## Linux

The official Linux artifacts are built and smoke-tested on Ubuntu 24.04 LTS (amd64).
This is the minimum tested environment; other distributions and releases are unverified.

On Debian or Ubuntu, install the downloaded `.deb` with `sudo apt install ./iris_<version>_<arch>.deb`; APT installs its declared runtime dependencies, including `libxkbcommon-x11-0`, which Iris loads for X11 keyboard input. Remove it with `sudo apt remove iris`.

`Iris-linux-appdir.tar.gz` is a host-dependent AppDir archive, not an AppImage. Its host shared-library requirements are listed in `Iris.AppDir/usr/share/doc/iris/system-dependencies.txt`; Debian/Ubuntu X11 hosts need `libxkbcommon-x11-0` before running `Iris.AppDir/AppRun`; install it with `sudo apt install libxkbcommon-x11-0`. PDFium is included with both Linux artifacts.

## Windows

Both `Iris-windows.zip` and `Iris-windows-setup.exe` require the Microsoft-supported **Visual C++ Redistributable for Visual Studio 2015–2022 (x64)**. Iris does not bundle or download it. Setup refuses to install if any required runtime DLL is missing. See Microsoft's [redistribution guidance](https://learn.microsoft.com/en-us/cpp/windows/redistributing-visual-cpp-files?view=msvc-170) and [latest supported package](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist?view=msvc-170).

Download `Iris-windows.zip` or `Iris-windows-setup.exe` from the official release and compare its hash with the matching `.sha256` file. For unsigned downloads (the ZIP in both modes and setup in unsigned mode), SmartScreen may show **Windows protected your PC** or another unrecognized-app warning. If that specific SmartScreen dialog offers **More info** → **Run anyway**, consider it only after verifying the source and hash; the option may be unavailable on your device.

Windows 11 Smart App Control can block unsigned apps and does not provide a per-app bypass. If it blocks Iris, leave Smart App Control and other system protections enabled and do not run Iris on that device. Never turn off Smart App Control, SmartScreen, Defender, or an organizational security policy to install Iris.

Read Microsoft's [Smart App Control FAQ](https://support.microsoft.com/en-us/windows/security/threat-malware-protection/smart-app-control-frequently-asked-questions) and [App & browser control guide](https://support.microsoft.com/en-us/windows/security/windows-security/app-browser-control-in-the-windows-security-app). These pages may change; Iris's warning on a normally downloaded copy has not been independently verified.
