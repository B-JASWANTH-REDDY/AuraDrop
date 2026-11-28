<p align="center">
  <img src="./public/logo.png" alt="AuraDrop Logo" width="180" height="180" style="border-radius: 24px;" />
</p>

<h1 align="center">AuraDrop</h1>

<p align="center">
  <strong>Ultra-Fast Cross-Platform Peer-to-Peer File Sharing &amp; Local Chat</strong><br>
  <em>4-Stream Parallel LAN Engine &bull; Native Dynamic Island &bull; Zero Cloud Relay &bull; Built for Massive Files (100 GB+)</em>
</p>

<p align="center">
  <a href="https://auradropweb.vercel.app"><img src="https://img.shields.io/badge/Live%20Web%20App-auradropweb.vercel.app-000000?style=flat-square&logo=vercel" alt="Live Web App" /></a>
  <a href="https://github.com/B-JASWANTH-REDDY/AuraDrop"><img src="https://img.shields.io/badge/GitHub-B--JASWANTH--REDDY%2FAuraDrop-6366f1?style=flat-square&logo=github" alt="GitHub" /></a>
  <img src="https://img.shields.io/badge/Platforms-Windows%20(Tauri%2FRust)%20%7C%20Android%20(Flutter%2FKotlin)%20%7C%20Web%20(React%2FWebRTC)-111827?style=flat-square" alt="Platforms" />
  <img src="https://img.shields.io/badge/Security-ECDH%20%7C%20AES--256--GCM%20%7C%20SAS-10b981?style=flat-square" alt="Security" />
</p>

---

## What AuraDrop Does

**AuraDrop** is an Apple AirDrop-inspired cross-platform file-sharing and local messaging system connecting **Windows Desktop**, **Android**, and **Web browsers** directly over your local Wi-Fi / LAN (with WebRTC DataChannel support for browser peers).

Files stream directly from device to device—never uploaded to or staged in the cloud—with hardware-accelerated encryption, full-file SHA-256 verification, and floating **Dynamic Island** notifications on both Windows and Android (including lock-screen and over-other-apps alerts).

- **Live Web App & Direct Downloads:** [https://auradropweb.vercel.app](https://auradropweb.vercel.app)
  - Android APK (arm64): `/downloads/AuraDrop-Android.apk`
  - Windows Installer (EXE): `/downloads/AuraDrop-Setup.exe`
  - Windows Installer (MSI): `/downloads/AuraDrop-Windows.msi`

---

## What Makes AuraDrop Special

### 1. 4-Stream Parallel Turbo Transfer Engine
- **Multi-Stream Parallel Uploads (`/api/auradrop/v1/upload-part` + `/finalize-upload`):** Files `>= 8 MiB` automatically split across **4 concurrent TCP/HTTP streams** writing directly to positional file offsets (`FileChannel` / `RandomAccessFile` on Android, `tokio::fs` + `spawn_blocking` on Windows/Rust).
- **Zero-Copy & Tuned Socket Buffers:** `TCP_NODELAY`, `8 MiB` send/receive socket buffers on Desktop, `4 MiB` socket buffers + `ThreadLocal<Cipher>` reuse on Android, and `2 MiB` / `8 MiB` WebRTC DataChannel backpressure thresholds.
- **Concurrent Full-File SHA-256:** Hashing runs concurrently alongside streaming so verification finishes cleanly without duplicating I/O passes unnecessarily.

### 2. Built for Huge Files (Movies, Games, ISOs — 10 GB to 100+ GB)
- **64-Bit Streaming Everywhere:** Uses `u64` (Rust) and `Long` (Kotlin) byte offsets with fixed streaming buffers—RAM usage stays constant whether you send a 500 KB photo or a 100 GB game folder/ISO.
- **Long-Transfer Hardening:** `30-minute` (`1800s`) `finalize-upload` verification timeout and `60-minute` (`3600s`) stream timeout on Android, no fixed overall request timeout on Desktop `upload_client` (guarded by `10s` connect timeout + `15s` TCP keepalive), and explicit `verifying` UI state while large-file SHA-256 checksums complete.
- **Pre-Flight Disk Space Guard:** Checks native free storage (`GetDiskFreeSpaceExW` on Windows, `StatFs` on Android) and rejects oversized transfers upfront (`HTTP 507`) before wasting bandwidth.
- **Checkpoint & Resume:** Interrupted single-stream transfers persist `.resume.json` checkpoints so transfers can resume from verified byte offsets.

### 3. Native Dynamic Island (Windows & Android)
- **Windows Desktop Dynamic Island:** Always-on floating pill & expandable card ([`DesktopIsland.tsx`](apps/desktop/src/components/DesktopIsland.tsx)) showing nearby peers, incoming share approvals with SAS verification, live transfer speed & inline ETA, SHA-256 verification status, incoming chat previews, and session dismiss/restore controls.
- **Android Lock-Screen & Overlay Island:** Native `WindowManager` overlay ([`AuraOverlayManager.kt`](apps/android/android/app/src/main/kotlin/com/auradrop/auradrop/AuraOverlayManager.kt)) that surfaces incoming AirDrop requests and throttled (`150ms`) live transfer progress over other apps and on the lock screen, while staying hidden when the app is already in the foreground.

### 4. End-to-End Cryptography & Safe Key-Rotation Handling
- **ECDH + HKDF-SHA256 + AES-256-GCM AEAD:** Per-chunk authenticated encryption with monotonic sequence counters, 96-bit nonces, and 128-bit tags to reject tampering or replay attacks.
- **Short Authentication String (SAS):** 4-character / deterministic safety fingerprint verification between peers.
- **Smart Key-Rotation Re-Verification:** If a peer reinstalls the app and rotates its identity key, AuraDrop triggers interactive re-verification (`isFirstContact`) instead of permanently locking out the device.
- **Strict Path Sanitization:** Strips directory traversal (`../`, reserved device names) so incoming files always land safely inside `Downloads/AuraDrop`.

### 5. Cross-Platform Discovery, Pairing & Local Chat
- **Zero-Config Discovery:** UDP multicast/broadcast (`53317` / `48290`), mDNS/NSD, Direct IP probing, QR code pairing, and 6-digit PIN pairing.
- **Direct LAN Chat:** Built-in peer-to-peer text and image messaging with real-time notifications in the Dynamic Island.

---

## Monorepo Architecture

```text
airdrop/
├── apps/
│   ├── desktop/          # Tauri v2 + Rust backend (Axum/Tokio) + React/Vite UI
│   │   └── src-tauri/    # Parallel transfer engine, AEAD crypto, trust store, Dynamic Island window
│   ├── android/          # Flutter UI + native Kotlin foreground service, overlay & 4-stream engine
│   ├── web/              # React + Vite + WebRTC DataChannel client & Vercel download portal
│   └── backend/          # Node/Express/WebSocket signaling & presence gateway
├── public/               # Synced production web bundle & staged APK/EXE/MSI installers for Vercel
├── packages/             # Shared TypeScript protocol, crypto, discovery & UI packages
├── scripts/              # Build & asset sync scripts (copy-web-dist.js)
└── tests/                # E2E integration, Dynamic Island, cross-device WebRTC & LAN benchmarks
```

---

## Verified Test Suites & Benchmarks

All suites run against the codebase and verify real cryptographic handshakes, streaming transfers, and UI state machines:

| Suite | Command | Verified Result |
| :--- | :--- | :--- |
| **Rust Unit Tests** | `cargo test --lib` | **12/12 passed** |
| **Rust TCP & Adversarial Benchmarks** | `cargo test --test tcp_transfer_benchmarks` | **3/3 passed** |
| **E2E Integration & Throughput Suite** | `pnpm test:e2e-suite` | **72/72 passed** (up to **128.5 MB/s** single-stream loopback; **26.9×** over 4.7 MB/s baseline) |
| **Dynamic Island Dismiss & Sync** | `npx tsx tests/test-dynamic-island-dismiss.ts` | **50/50 passed** |
| **Cross-Device WebRTC & Protocol E2E** | `pnpm test:cross-device` | **18/18 passed** |

> **Real-World LAN Speed:** Actual device-to-device throughput scales with your network link and storage—typically ~40–90 MB/s on Wi-Fi 5, ~100–150 MB/s on Gigabit Ethernet / Wi-Fi 6, and **250–500+ MB/s** on Wi-Fi 6E/7 or 2.5GbE/10GbE links using the 4-stream parallel engine.

---

## Quick Start (Development & Builds)

```bash
# Install workspace dependencies
pnpm install

# Run Desktop app in dev mode
cd apps/desktop && npm run tauri dev

# Build Desktop installers (.msi + -setup.exe)
cd apps/desktop && npm run tauri build

# Build Android release APKs (split per ABI)
cd apps/android && flutter build apk --release --split-per-abi

# Build Web app & sync installers to public/
cd apps/web && npm run build
node scripts/copy-web-dist.js
```
