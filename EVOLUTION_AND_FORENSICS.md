# mb-bridge — Evolution, Forensics & Chaos Engineering Report

## 1. Version Evolution

| Version | Runtime / Architecture | Binary Size | Live Memory (Idle) | Key Milestone |
|---|---|---|---|---|
| **v1.0** | Node.js (`gateway.mjs`) + `bash` | ~17 KB JS | ~20–25 MB RSS | Initial zero-dep MCP Gateway + Thorium CDP proxy + Cloudflare/DuckDNS/Gist beacon |
| **v2.0** | Native Rust `mb-bridged` (`std` only) | 417 KB | ~3.5 MB RSS | Zero external crates, `opt-level="z"`, LTO, `strip`, `oom_score_adj = -1000` |
| **v3.0** | Rust + Bounded 4×128KB Worker Pool | 417 KB | ~3.5 MB RSS | Lock-free `AtomicU64` telemetry, `TCP_NODELAY`, non-blocking backpressure |
| **v4.0** | Rust + **Root Cgroup (`0::/`)** + ClosePaw/Shelly | 420 KB | ~3.4 MB RSS | Escaped Android app cgroup (`uid_11573`), rustified `ui_tree`, `mobile_action`, `open_app`, `screen_capture`, `device_doctor`, `memory_note` |
| **v5.0** | Rust Single-Thread Apex + 19 Native Tools | 438 KB | **0.76 MB PSS / 0.73 MB USS** | Eliminated 5-thread Android Scudo arena bloat; added `packages`, `notify`, `net_info`, `process_ctl`, `logcat_tail`, `settings_ctl`, `intent_send`, `clipboard` |
| **v5.2–v5.3** | Rust Hybrid Zero-Blocking (`64KB` on-demand) | ~438 KB | **~0.76 MB PSS** | Zero blocking on `/health`, `MAX_JSON_DEPTH=64`, `MAX_BODY_BYTES=512KB`, direct `oom_score_adj` write, 10k fuzz + 32-thread nuclear chaos verified |

---

## 2. Real Bugs Found via Forensics & Fuzzing (and Fixed)

1. **Android `libprocessgroup` / App Freezer Kills (`0::/uid_11573/`)**:
   - *Forensic proof*: `dmesg` showed `libprocessgroup: Successfully killed process cgroup uid ...` wiping out all processes inside `com.termux`'s cgroup even with `setsid` and `oom_score_adj = -1000`.
   - *Fix*: Launched `mb-bridged` and `cloudflared` via Magisk `su -c` directly into the **root cgroup (`0::/`)**, completely outside any app UID freezer.
2. **JSON Stack-Overflow DoS Bomb**:
   - *Finding*: Recursive `JsonParser::parse_arr` / `parse_obj` had no depth cap; 5,000 nested `[` would overflow the stack.
   - *Fix*: Added `MAX_JSON_DEPTH = 64` + strict string-key validation in `parse_obj`. Verified with 5,000-level and 100,000-level bombs (0 crashes).
3. **Nested `su` Startup Hang in `protect_from_oom()`**:
   - *Finding*: Calling `/system/bin/su` from inside a process already running as `uid=0` could block startup.
   - *Fix*: Replaced with direct `fs::write("/proc/self/oom_score_adj", "-1000")` (~1 µs, zero subprocesses).
4. **Single-Thread `/health` Blocking**:
   - *Finding*: Pure single-threaded accept loop dropped PSS to 0.76 MB, but a slow `shell_exec` blocked concurrent `/health` probes.
   - *Fix*: Hybrid on-demand `64 KB`-stack thread offload capped at `ACTIVE_CONNS <= 8` — idle footprint stays 1 thread (~0.76 MB PSS) with zero blocking.
5. **Scudo Slab Retention on 2.5 MB Body Bombs**:
   - *Finding*: Nuclear torture with a 2.5 MB payload expanded `Private_Dirty` from 0.73 MB to 2.71 MB due to `MAX_BODY_BYTES = 2 MB`.
   - *Fix*: Tightened `MAX_BODY_BYTES` to `512 KB` in v5.3.

---

## 3. Verified Test & Chaos Engineering Results

- **10,000-Case Adversarial Fuzz Suite (`cargo test --release`)**: **10,000 / 10,000 PASSED in `0.02s`**, 0 panics.
- **50-Request Live Stress Test**: **50 / 50 OK in `2.08s`**, 0 errors.
- **Nuclear Chaos Test (Live)**:
  - 40× `RST` (`SO_LINGER=0`) + `SHUT_WR` + random binary sockets → **0 crashes**.
  - 2.5 MB body bomb + 100,000-level JSON bomb → **0 crashes**.
  - 32-thread thundering herd (800 ops in `2.20s`, 4× concurrency cap, mixing Magisk root `shell_exec`, `exit 42`, `/health`) → **297 OK, 503 cleanly backpressure-dropped, 0 deadlocks, same PID before & after**.

6. **Android 11+ MediaStore / FUSE Cache Desync**:
   - *Finding*: On Android 11+ (FUSE `/storage/emulated/0`), CLI/root file updates are invisible or stale in "Downloads" / "My Files" because `MEDIA_SCANNER_SCAN_FILE` is deprecated and ignored by `MediaProvider`.
   - *Fix*: `export_prompt()` now invokes `MediaProvider`'s native Binder RPC: `content call --uri content://media --method scan_file --arg /storage/emulated/0/Download/00_MBCONNPROMPT.md` via root, forcing an immediate, authoritative MediaStore re-index.
