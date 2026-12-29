<p align="center"><img src="crates/shell/res/sss_logo.png" width="96" alt="SuperBar Liquid Prism SSS logo"></p>
<h1 align="center">SuperBar</h1>
<p align="center">A lightweight native Rust glass taskbar shell for Windows 10 (19041+) & Windows 11 with built-in wireless device battery monitoring (BatteryHub Pro).</p>

---

## Tiếng Việt

**SuperBar** là bản tùy biến native viết 100% bằng **Rust** (DirectComposition + Direct2D, không Electron/WebView, 1 file `.exe` duy nhất ~5,5 MB, tiêu thụ ~35–40 MB RAM), tối ưu chuyên sâu cho **Windows 10 (bao gồm LTSC 19044)** và **Windows 11**.

### Điểm nổi bật của SuperBar
* **Tích hợp trọn bộ BatteryHub Pro bên trong 1 file `superbar.exe` duy nhất:**
  * Tự đọc trực tiếp pin chuột dongle 2,4 GHz, loa Bluetooth, tai nghe chụp tai, tai nghe TWS (hiển thị Trái/Phải/Hộp sạc), bàn phím, tay cầm...
  * Hiển thị gọn gàng icon + số pin ngay trên cụm Trạng thái của thanh kính mờ (tự đổi màu theo mức pin: xanh ngọc, xanh lam đang sạc, vàng, đỏ).
  * Bấm vào mở panel kính mờ **Pin thiết bị** (vòng pin quanh icon, thanh pin, biểu đồ 24 giờ có mốc 50% / 15%, tốc độ xả & dự báo thời gian còn lại).
  * Bấm vào thẻ thiết bị trong panel để trổ thẳng **BatteryHub Pro Dashboard đầy đủ** (Tổng quan / Lịch sử / Thống kê, biểu đồ 24h / 3 ngày / 7 ngày, Đổi tên, Đặt lại số đo) — tất cả chạy nội bộ từ cùng `superbar.exe`.
* **Tối ưu cho Windows 10 (19041+ / LTSC):**
  * Khôi phục đầy đủ các icon khay hệ thống (Tray icons) đang chạy sẵn từ 3 thanh toolbar cổ điển của Explorer 64-bit.
  * Kính mờ thực (Live Glass) tương thích mượt với ứng dụng nền động (như LiteWall).
  * Trả phím tắt `Win + V` về cho Windows Clipboard mặc định (tránh xung đột).
* **Gọn gàng & cá nhân hóa:**
  * Nút Start dùng logo **SSS Liquid Prism** nổi không khung.
  * Thanh media nhỏ gọn (~226px) giữ nguyên cỡ chữ sắc nét.
  * Nút **Hiện màn hình nền** cố định sát bên phải đồng hồ (có fallback `Win + D`).
  * Tắt kiểm tra cập nhật bản gốc mặc định để không bị ghi đè.

---

## English

**SuperBar** is a standalone native Rust glass shell for **Windows 10 (build 19041+)** and **Windows 11**, combining a floating glass bar, Start menu, Quick Settings, and a built-in wireless peripheral battery monitor (**BatteryHub**) in a single ~5.5 MB executable.

### Key Changes over Upstream
* **Embedded BatteryHub Engine (`crates/batteryhub`):** Reads 2.4 GHz HID mice, Bluetooth speakers, headsets, TWS earbuds (L/R/Case), keyboards, and controllers directly inside `superbar.exe`, with a native glass panel, 24h sparkline + ETA, and one-click launch of the full BatteryHub Pro Dashboard (`--dashboard` / `--rename`).
* **Windows 10 64-bit Tray Icon Recovery:** Reads Explorer's classic primary, promoted, and overflow notification toolbars (`crates/platform/src/tray/snapshot.rs`).
* **Custom Polish:** Built-in SSS Liquid Prism Start logo & multi-size `.ico`, compact media pill, inline Show Desktop button next to the clock (with `Win+D` fallback), native `Win+V` preserved for Windows Clipboard by default, and upstream auto-update checks disabled by default.

---

## Build from Source

Requires [Rust](https://rustup.rs) (`>= 1.99`) and Visual Studio C++ Build Tools on Windows:

```powershell
# Fast dev build
cargo build --profile fast --bin superbar

# Thin LTO release build (~5.5 MB)
cargo build --release --bin superbar
```

Run modes:

```powershell
.\target\release\superbar.exe --try        # Run safely beside the Windows taskbar
.\target\release\superbar.exe              # Replace taskbar
.\target\release\superbar.exe --install    # Install to %LOCALAPPDATA%\Programs\SuperBar
.\target\release\superbar.exe --restore    # Restore the Windows taskbar
.\target\release\superbar.exe --quit       # Quit running instance
```

---

## Credits & License (GPL-3.0)

**SuperBar** is free and open-source software licensed under the **GNU General Public License v3.0 (GPL-3.0)** — see [LICENSE](LICENSE).

This project is built upon and gratefully credits:
* **[fursonek/smooth](https://github.com/fursonek/smooth)** (GPL-3.0) — the native Rust Windows shell architecture, DirectComposition glass renderer, and UI framework.
* **BatteryHub / [Wireless-Device-Battery-Monitor](https://github.com/krisgfx9/Wireless-Device-Battery-Monitor)** (GPL-3.0) — wireless HID/Bluetooth battery drivers, 7-day history engine, and Pro Dashboard embedded in `crates/batteryhub`.
