<div align="center">
  <img src="assets/icon.png" alt="cam_adb Logo" width="128" height="128" />
  <h1>cam_adb</h1>
  <p>
    <strong>Lightweight Windows virtual webcam utility written in Rust</strong><br />
    Stream your Android camera over USB ADB using native WMF + DXVA/D3D11 hardware decoding and a custom DirectShow virtual camera driver.
  </p>

  <p>
    <a href="https://github.com/reii5/cam_adbrust/releases/latest">
      <img src="https://img.shields.io/github/v/release/reii5/cam_adbrust?style=flat-square&color=blue" alt="Latest Release" />
    </a>
    <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11-0078D6?style=flat-square&logo=windows" alt="Platform Windows" />
    <img src="https://img.shields.io/badge/Built%20with-Rust-B7410E?style=flat-square&logo=rust" alt="Built with Rust" />
    <img src="https://img.shields.io/badge/Driver-CamAdbFilter-success?style=flat-square" alt="Custom Driver" />
    <img src="https://img.shields.io/github/downloads/reii5/cam_adbrust/total?style=flat-square&color=orange" alt="Downloads" />
    <img src="https://img.shields.io/github/license/reii5/cam_adbrust?style=flat-square" alt="License" />
  </p>
</div>

---

## Features

- **Hardware-Accelerated Decoding:** Native Windows Media Foundation (WMF) with **DXVA/D3D11** for low-latency video streaming and minimal CPU usage.
- **Custom DirectShow Driver (`CamAdbFilter`):** Rebuilt from source with unique CLSID/GUID, friendly name **`cam_adb Camera`**, and `CamAdb_` shared memory/mutex prefix—preventing conflicts with default `UnityCapture` installations.
- **Clean Windows Installer:** Packaged with Inno Setup (`cam_adb_setup.exe`), automatically registering 32-bit and 64-bit filters while cleaning up legacy `UnityCaptureFilter*.dll` files.
- **Publisher Metadata:** Embedded Windows version resource (`reii5`) via `build.rs`, clearly visible in Task Manager and file properties.

## Requirements

- **OS:** Windows 10 / 11 (64-bit)
- **Device:** Android smartphone with **USB Debugging** enabled
- **Connection:** USB cable (recommended for lowest latency)

## Installation

1. Download **`cam_adb_setup.exe`** from the [latest release (v1.1.0)](https://github.com/reii5/cam_adbrust/releases/latest).
2. Close any browser or video conferencing apps that might be locking the virtual camera driver.
3. Run `cam_adb_setup.exe` as **Administrator**.
4. Connect your Android device via USB and approve the **USB Debugging** prompt.
5. Launch **`cam_adb`** from the Start Menu.
6. Select **`cam_adb Camera`** in your browser, Zoom, Discord, OBS, or any other webcam app.

> **Note:** Because this project is open-source and not commercially code-signed, Windows may show an *"Unknown Publisher"* warning when running `cam_adb_setup.exe`. You can inspect the full source code in this repository or verify the file hash before installing.

## Project Structure

## Project Structure

```text
cam_adbrust/
├── assets/             # Application icons (icon.ico, icon.png)
├── installer/          # Inno Setup script (setup.iss)
├── src/                # Rust source code (main.rs, mf_decoder.rs)
├── build.rs            # Windows version resource & icon embedding
├── build_installer.ps1 # Automated installer build script
├── Cargo.toml
├── LICENSE
└── README.md
```

## License

This project is licensed under the [MIT License](LICENSE).
