<div align="center">
  <img src="gui/src-tauri/icons/icon.png" width="128" height="128" alt="ZeroG Logo" />
  <h1>ZeroG</h1>
  <p><strong>One mouse and keyboard. Every computer.</strong></p>
</div>

ZeroG lets you seamlessly share your mouse and keyboard across multiple computers on your local network. Move your cursor past the edge of one screen to instantly take control of the computer beside it.

Free, open-source, and runs entirely on your local network.

---

## Downloads

Download the latest version for your platform from the [GitHub Releases](https://github.com/reggiesoft-labs/zerog/releases/latest) page or the [official website](https://reggiesoft.com/zerog). See the [Code signing policy](#code-signing-policy) and [Privacy](#privacy) sections below.

| Platform | Installer | Notes |
| :--- | :--- | :--- |
| **Windows** | [ZeroG Setup (.exe)](https://github.com/reggiesoft-labs/zerog/releases/latest/download/ZeroG_1.2.1_x64-setup.exe) | Windows 10 / 11 (64-bit) |
| **macOS** | [ZeroG Universal (.dmg)](https://github.com/reggiesoft-labs/zerog/releases/latest/download/ZeroG_1.2.1_universal.dmg) | Apple Silicon & Intel (macOS 12+) |
| **Linux (Debian/Ubuntu)** | [ZeroG (.deb)](https://github.com/reggiesoft-labs/zerog/releases/latest/download/ZeroG_1.2.1_amd64.deb) | Ubuntu, Debian, Pop!_OS |
| **Linux (Fedora/RHEL)** | [ZeroG (.rpm)](https://github.com/reggiesoft-labs/zerog/releases/latest/download/ZeroG-1.2.1-1.x86_64.rpm) | Fedora, openSUSE, RHEL |
| **Linux (Universal)** | [ZeroG (.AppImage)](https://github.com/reggiesoft-labs/zerog/releases/latest/download/ZeroG_1.2.1_amd64.AppImage) | Standalone portable bundle |

### macOS (Homebrew)

ZeroG ships as a cask from a third-party tap, which must be added first:

```bash
brew tap reggiesoft-labs/tap
brew install --cask reggiesoft-labs/tap/zerog
```


---

## Features

* **Instant Edge Crossing**: Move smoothly between laptops, desktops, and secondary workstations.
* **Visual Display Arrangement**: Drag and drop screens in the app to align your monitors exactly as they sit on your desk.
* **Encrypted with QUIC**: All mouse, keyboard, and clipboard events are securely encrypted peer-to-peer over QUIC.
* **Local & Private**: Communication stays 100% on your local network. No accounts, no tracking, and no external servers.
* **Low Latency**: Lightweight peer-to-peer engine written in Rust for minimal input lag.
* **Broad OS Support**: Native support for macOS, Windows, and Linux (both Wayland and X11).

---

## Platform Permissions

* **macOS**:
  * **First Launch**: If blocked by Gatekeeper on first open, go to *System Settings → Privacy & Security*, scroll down to Security, and click **Open Anyway**.
  * **Permissions**: Requires granting **Accessibility** permissions under *System Settings → Privacy & Security → Accessibility* so ZeroG can capture and move your cursor across edges.
* **Windows**: Works out of the box with standard user privileges.
* **Linux**: Automatically selects native Wayland portal input or X11 depending on your desktop environment.

---

## Building from Source & Advanced Development

### Prerequisites

* Rust toolchain (stable)
* Node.js 20+ & npm

### Build the Desktop Application

```bash
# Clone the repository
git clone https://github.com/reggiesoft-labs/zerog.git
cd zerog

# Install frontend dependencies and run dev server
cd gui
npm install
npm run tauri dev
```

### Production Bundles

```bash
cd gui
npm run tauri build
```

---

## Privacy

ZeroG sends mouse, keyboard, and clipboard events only to the computers you pair it with on your local network. It has no accounts, telemetry, or analytics.

The one exception is update checks. When ZeroG starts, and when you click to check for updates, it downloads a small version file from `downloads.reggiesoft.com` or GitHub Releases. Those servers see your IP address and the request, like any web download. No other information is sent.

---

## Code signing policy

Windows releases are signed through SignPath. Free code signing provided by [SignPath.io](https://about.signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

* **Committers and reviewers**: [polson](https://github.com/polson)
* **Approvers**: [polson](https://github.com/polson)

Every signed release is built by GitHub Actions from the source code in this repository.

---

## License

ZeroG is free and open-source software by [ReggieSoft](https://reggiesoft.com/), released under the [MIT License](LICENSE).
