# Sky Crash — Specialized Engineering Specification (v3.0)

**Tailored for LAN AI Host `192.168.4.137` + Local `Qwen4-35B-A3B` on Linux Wayland (Hyprland & KDE Plasma 6)**

This specification eliminates all guesswork and adapts Sky Crash directly to your live local services:

| Role | Service / Model | Host & Base URL | Model ID | VRAM / Footprint | Latency Role |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **System 1 (Reflex Decisions)** | `llama-d1-omni.service` — **Liquid AI `d1-omni-600M`** (Q8_0 CUDA + mmproj CPU) | `http://192.168.4.137:8030` | `d1-omni-600m` | `746 MiB` VRAM / `639 MB` disk | Single-forward-pass (`output_tokens=0`) calibrated probabilities (`noul`, `choice`, `score`) over text, images, or <=30 s audio (~30–80 ms) |
| **Audio In (ASR)** | `cohere-asr.service` — **Cohere Transcribe 2.0** (Q5_K_M, CUDA) | `http://192.168.4.137:8010/v1` | `cohere-transcribe-2.0` | `1,707 MiB` VRAM / `1.6 GB` disk | Fast speech-to-text (`POST /v1/audio/transcriptions` or `POST /transcribe`) |
| **Audio Out (TTS)** | `pokka-tts.service` — **Pokka 1.0** (`pokka-q8`, CUDA) | `http://192.168.4.137:8020/v1` | `pokka` | `658 MiB` VRAM / `~497 MB` disk | Streaming 24 kHz mono speech (`POST /v1/audio/speech`, `"stream": true`), 40 studio voices + zero-shot cloning |
| **System 2 (Slow Smart + Free-Form Gen)** | **Local `Qwen/Qwen4-35B-A3B`** (35B MoE / 3B active, native multimodal) | `http://127.0.0.1:8002/v1` *(configurable)* | `sky-s2` | ~22–28 GB (FP8/IQ4_XS) | Tier 1 fast generation (`reasoning_effort="none"`/`"low"`) & Tier 2 deep planning / visual grounding / recovery (`reasoning_effort="high"`/`"xhigh"`) |

**Total Always-On System 1 + Audio VRAM on `192.168.4.137`:** `1,707 + 658 + 746 = 3,111 MiB` (~3.04 GB VRAM!).

---

## 1. Why `d1-omni-600M` + `Qwen4-35B-A3B` Is Fundamentally Faster Than Two Chat LLMs

`d1-omni-600M` is **not** an autoregressive token generator (`output_tokens == 0`). In a **single forward pass**, it evaluates a `state` (UI text, screenshot, or <=30 s audio clip) against a batch of typed `questions`:
- **`noul`**: Binary probability `0.0..1.0` (e.g., *Is the active subgoal done? Is this click destructive? Did the user say STOP? Is a loading spinner visible?*).
- **`choice`**: Calibrated probability distribution over an explicit option dictionary (e.g., *Which of the top-20 AT-SPI2 candidate elements should be clicked? Or should we `ESCALATE` to Qwen 4?*).
- **`score`**: Calibrated ordinal rating over 2–10 levels (e.g., *Action risk level / visual match quality*).

Because `d1-omni-600M` cannot emit free-form strings, Sky Crash uses a **Three-Tier Execution Ladder**:

```text
                    Voice (PipeWire) ──► Cohere ASR (:8010) ──┐
                    (or direct <=30s audio to d1-omni :8030)  │
                                                              ▼
┌──────────────────────────────────────────────────────────────────────────────────┐
│                         Orchestrator (Deterministic FSM)                         │
│                                                                                  │
│  TIER 0 — System 1 Reflex: d1-omni-600M (192.168.4.137:8030/v1/systemone)        │
│    • ~30–80 ms single forward pass, 0 generated tokens                           │
│    • Evaluates in ONE call:                                                      │
│        1. subgoal_done (noul >= 0.85 -> advance subgoal immediately)             │
│        2. next_mode (choice: click_candidate | need_generation | need_vision |   │
│                      escalate_s2 | done)                                         │
│        3. target_element (choice over top-K lexical/role AT-SPI2 candidates)     │
│        4. destructive_risk (noul >= 0.65 -> route to Safety Confirmation)        │
│    • If next_mode == click_candidate AND target_prob >= 0.78 -> CLICK NOW!       │
│                                                                                  │
│  TIER 1 — Fast Generative: Qwen4-35B-A3B (reasoning_effort="low" or "none")      │
│    • Called ONLY when free-form text/hotkeys/scroll args or >20-way selection    │
│      is required (e.g., composing text to type, multi-key shortcuts, URLs)       │
│                                                                                  │
│  TIER 2 — Slow Smart: Qwen4-35B-A3B (reasoning_effort="high" / "xhigh" + Vision) │
│    • Called ONLY for: multi-app upfront planning, visual grounding (click_xy     │
│      via grim/spectacle), or stuck/loop recovery (up to 3x circuit breaker)      │
└───────────────────────────────────────┬──────────────────────────────────────────┘
                                        │
        ┌───────────────────────────────┼───────────────────────────────┐
        ▼                               ▼                               ▼
  Wayland Desktop                 Pokka 1.0 TTS (:8020)           Safety & Telemetry
  • Hyprland / KDE Plasma 6       • POST /v1/audio/speech         • sky-crash stop
  • pyatspi (AT-SPI2 UI-DSL)        ("stream": true, 24kHz PCM)   • SIGUSR1 guard
  • grim / spectacle fallback     • PipeWire pw-play output       • JSONL traces
  • ydotool + wl-copy paste       • Voice confirm / status cues
```

---

## 2. Exact Service Contracts (`192.168.4.137` + Local Qwen 4)

### 2.1 System 1: Liquid AI `d1-omni-600M` (`http://192.168.4.137:8030`)

- **Health:** `GET http://192.168.4.137:8030/health` (200 OK) · `GET /v1/models` (contains `d1-omni-600m`).
- **Decision Endpoint:** `POST http://192.168.4.137:8030/v1/systemone`
- **Request Schema:**
  ```json
  {
    "model": "d1-omni-600m",
    "state": "GOAL: Open Settings and enable Dark Mode\nACTIVE_SUBGOAL: Click Settings tab (done_when: Settings tab is selected)\nHINTS: none\nRECENT: 1|d1|click(id=2,'Menu')|OK|ui=CHANGED\nUI:\n1|btn|\"File\"|@40,20\n5|tab|\"Settings\"|@680,178",
    "questions": {
      "subgoal_done": {
        "type": "noul",
        "instructions": "Is the ACTIVE_SUBGOAL done_when condition already satisfied in UI?",
        "criteria": {
          "true": "The done_when condition is visibly satisfied.",
          "false": "More actions are still needed."
        }
      },
      "next_mode": {
        "type": "choice",
        "instructions": "What is the single best next step?",
        "criteria": {
          "click_candidate": "Click one of the candidate UI elements listed in target_element.",
          "need_generation": "Must type text, press a keyboard shortcut, scroll, or launch/focus an app.",
          "need_vision": "Required target is missing from UI text (canvas/image/custom widget).",
          "escalate_s2": "Ambiguous, stuck, or requires multi-step reasoning from Qwen 4.",
          "done": "The overall GOAL is completely finished."
        }
      },
      "target_element": {
        "type": "choice",
        "instructions": "If clicking, which candidate element should be clicked?",
        "criteria": {
          "id_1": "btn: File",
          "id_5": "tab: Settings",
          "NONE": "None of the listed candidates match"
        }
      },
      "is_destructive": {
        "type": "noul",
        "instructions": "Would executing this step delete data, send a message/payment, or change critical system settings?",
        "criteria": {
          "true": "Potentially destructive, financial, external send, or irreversible.",
          "false": "Safe read-only navigation or reversible UI toggle."
        }
      }
    }
  }
  ```
- **Media attachment (Images or Audio <= 30 s):**
  - Configured via `models.d1_omni.media_field` (`"files"` default for `llama-server` GGUF, auto-fallback to `"images"` if server rejects `"files"` with HTTP 400/422; never send image + audio in the same call).
  - Format: `["data:image/jpeg;base64,..."]` or `["data:audio/wav;base64,..."]`.
- **Candidate Pre-Filter (Deterministic, `< 2 ms`):**
  - If AT-SPI2 returns `<= 20` interactive elements, include all of them in `target_element.criteria`.
  - If AT-SPI2 returns `> 20` elements (up to 180), score every element deterministically by token overlap with `(active_subgoal.description + " " + hints_for_s1 + " " + goal)`, plus bonus for `focused` / `btn` / `tab` / `menuitem` / `link` / `chk`, and pass the top `19` candidates + `"NONE"` to `d1-omni-600M`.
- **Execution Decision Thresholds:**
  - `subgoal_done.noul >= 0.85` -> mark active subgoal complete immediately (0 actuation, 0 Qwen 4 calls!).
  - `next_mode.choice == "done"` and `next_mode.probabilities["done"] >= 0.85` -> finish run (with optional final verification).
  - `next_mode.choice == "click_candidate"` AND `next_mode.probabilities["click_candidate"] >= 0.72` AND `target_element.choice != "NONE"` AND `target_element.probabilities[winner] >= 0.78`:
    - Execute `click(element_id=int(winner.removeprefix("id_")))` immediately!
    - If `is_destructive.noul >= 0.65`, upgrade risk to `HIGH` (triggers verbal/CLI confirmation before clicking).
  - `next_mode.choice == "need_generation"` -> invoke **Tier 1 (`Qwen4-35B-A3B`, `reasoning_effort="low"` or `"none"`)** for 1 fast tool call (`type_text`, `hotkey`, `scroll`, `focus_window`, `launch_app`, or clicking an element outside the top-19).
  - `next_mode.choice in {"need_vision", "escalate_s2"}` OR `target_prob < 0.78` -> escalate to **Tier 2 (`Qwen4-35B-A3B`, `reasoning_effort="high"` + Vision if needed)**.

### 2.2 Speech Recognition (ASR): Cohere Transcribe 2.0 (`http://192.168.4.137:8010/v1`)

- **Health:** `GET http://192.168.4.137:8010/health` · `GET /v1/models`
- **Primary Endpoint:** `POST http://192.168.4.137:8010/v1/audio/transcriptions`
  - Multipart form: `file=("command.wav", wav_bytes, "audio/wav")`, `model="cohere-transcribe-2.0"`, `response_format="json"`.
- **Fallback Endpoint:** `POST http://192.168.4.137:8010/transcribe` with JSON `{"audio_b64": "<base64>"}`.
- **Local Capture (PipeWire / ALSA):**
  - `pw-record --rate 16000 --channels 1 --format s16 -` (fallback `arecord -f S16_LE -r 16000 -c 1 -t raw -`).
  - Built-in RMS energy VAD (zero heavy dependencies): starts recording on push-to-talk or energy > `vad_rms_threshold` (default `450`), stops after `silence_end_ms = 750 ms` of trailing silence or `max_utterance_s = 25.0 s` (always `<= 30 s` so the raw WAV clip is ALSO compatible with `d1-omni-600M` direct audio!).

### 2.3 Text-to-Speech (TTS): Pokka 1.0 (`http://192.168.4.137:8020/v1`)

- **Health:** `GET http://192.168.4.137:8020/health` · `GET /v1/audio/voices`
- **Streaming Speech Endpoint:** `POST http://192.168.4.137:8020/v1/audio/speech`
  ```json
  {
    "model": "pokka",
    "input": "Clicking Settings now.",
    "voice": "alloy",
    "response_format": "pcm",
    "stream": true
  }
  ```
- **Low-Latency Local Playback:** Stream response chunks directly over HTTP (`httpx.stream`) into `pw-play --raw --rate 24000 --channels 1 --format s16 -` (fallback `aplay -f S16_LE -r 24000 -c 1 -t raw -`). First-audio latency `< 150 ms`.
- **Voice Cloning Helper (`sky-crash voice clone <name> <clip.wav>`):**
  - `POST http://192.168.4.137:8020/v1/audio/voices/clone` with multipart `name` + `file` (~5 s clean clip).
- **Voice Confirmation Loop:** When Safety Gate flags a `HIGH` risk action in voice mode:
  1. Pokka speaks: *"Confirm high-risk action: Click Delete Repository. Say yes to proceed or stop to cancel."*
  2. Mic records `<= 4 s` reply WAV.
  3. **`d1-omni-600M` evaluates the WAV audio directly** (`noul` `confirmed` + `noul` `abort_run`, ~50 ms — no ASR round-trip needed!).
  4. Proceed ONLY if `confirmed >= 0.85` and `abort_run < 0.20`; otherwise abort/skip safely!

### 2.4 System 2: Local `Qwen4-35B-A3B` (`http://127.0.0.1:8002/v1`)

- Served via vLLM (`--reasoning-parser qwen4 --tool-call-parser qwen4 --enable-prefix-caching --speculative-config '{"method":"mtp","num_speculative_tokens":3,"index_share_for_mtp_iteration":true}'`) or `llama-server` (with `--mmproj` for vision).
- **Tier 1 (Fast Generative Tool Call):** `reasoning_effort="low"` (or `"none"` for simple typing/hotkeys), `preserve_thinking=false`, `max_tokens=200`, `temperature=0.0`.
- **Tier 2 (Planning / Vision Grounding / Stuck Recovery):** `reasoning_effort="high"` (`"xhigh"` on 2nd consecutive recovery failure), `preserve_thinking=false`, `max_tokens=1024`, `temperature=0.2`, returns strict `RecoveryPlan` JSON.

---

## 3. Wayland Desktop Stack (Hyprland + KDE Plasma 6)

- **Compositor Geometry:**
  - **Hyprland:** `hyprctl -j activewindow`, `hyprctl -j monitors`, `hyprctl dispatch focuswindow`.
  - **KDE Plasma 6:** Zero-polling D-Bus callback KWin script (`org.kde.KWin /Scripting loadScript(filePath, pluginName)` -> `callDBus("org.skycrash.KWinBridge", "/Bridge", ...)`), with `STATE_ACTIVE` / `kdotool` fallback.
- **Coordinate Math:** Automatic detection of Wayland `window_local` vs `desktop_global` AT-SPI2 coordinates + HiDPI scale divisor + `ydotool` flat pointer acceleration (`accel_profile = flat`).
- **AT-SPI2 Perception:** Hard `ROLE_*` allowlist, `MAX_DEPTH=28`, `MAX_VISITED_NODES=4000`, `MAX_INTERACTIVE_ELEMENTS=180`, `150 ms` deadline, deterministic `UI-DSL v1`, `sha256` UI hash & diffing, automatic `ROLE_PASSWORD_TEXT` redaction.
- **Vision Fallback:** Triggered only on `< 3` elements, `need_vision`, `STUCK_STATE_HASH`, or `ACTION_LOOP`. Uses `grim -g ... -` (Hyprland) or `spectacle -b -n -a -o /dev/shm/...` (KDE), Lanczos resize `<= 1024px`, optional Set-of-Mark / 0..1000 grid overlay, JPEG q80.
- **Actuation:** `ydotool` via `${XDG_RUNTIME_DIR}/ydotool.sock`, exact evdev keycodes, hex click bitmasks (`0xC0`/`0xC1`/`0xC2`), ASCII fast-type vs `wl-copy` + `Ctrl+V` / `Ctrl+Shift+V` Unicode paste, modifier release `finally` guard, early-exit settle polling (`60/140/260 ms`).
- **Prefix Caching & History Trimming:** Message 0 (`system` + tools) is 100% immutable; Message 1 holds Goal + Plan + Hints; Message 2 holds at most 15 compact 1-line `RECENT_ACTIONS` + ONLY the single latest `UI-DSL v1` snapshot (old snapshots and screenshots are stripped immediately).

---

## 4. Safety, Kill-Switch & LAN Trust Boundary

- Because `192.168.4.137` is your private RFC1918 LAN host, `security.allowed_model_hosts` defaults to `["127.0.0.1", "localhost", "192.168.4.137"]`. Any external/public IP or domain is rejected unless `security.allow_remote_models = true`.
- **Emergency Kill-Switch:** `sky-crash stop` (creates `${XDG_RUNTIME_DIR}/skycrash.stop`), `SIGINT`/`SIGUSR1`, or spoken `"stop"` detected by `d1-omni-600M` during voice mode.
- **Audit Trace:** Every step writes 1 JSON line to `~/.local/state/sky-crash/runs/<run_id>.jsonl` with tier (`d1_omni` / `qwen4_fast` / `qwen4_smart`), latencies, probabilities, cached tokens, UI hashes, and actions (passwords redacted).

---

## 5. Rust Implementation Layout & Build Commands

Sky Crash is implemented as a pure **Rust** async binary (`tokio`, `reqwest`, `zbus` native D-Bus for AT-SPI2 & KDE Plasma 6 KWin Scripting, `image` for Lanczos vision resize/JPEG, `clap` CLI):

```text
/workspaces/sky-crash/
├── SPEC.md
├── Cargo.toml
├── config.example.toml
└── src/
    ├── lib.rs
    ├── main.rs                       # CLI entrypoint
    ├── config.rs                     # TOML + env config (pre-wired to 192.168.4.137)
    ├── types.rs                      # Shared Serde data contracts
    ├── cli.rs                        # run, voice, doctor, calibrate, dump-ui, voices, stop
    ├── models/
    │   ├── mod.rs
    │   ├── d1_client.rs              # Liquid AI d1-omni-600M (:8030 /v1/systemone)
    │   ├── qwen4_client.rs           # Qwen4-35B-A3B (:8002 /v1/chat/completions)
    │   └── prompts.rs                # Immutable prefix-cached Qwen4 prompts & tool schemas
    ├── audio/
    │   ├── mod.rs
    │   ├── asr.rs                    # Cohere Transcribe 2.0 (:8010) + PipeWire RMS VAD
    │   ├── tts.rs                    # Pokka 1.0 (:8020) streaming 24kHz PCM + voices/clone
    │   └── voice_loop.rs             # Hands-free voice command + d1-omni audio confirm loop
    ├── compositor/
    │   ├── mod.rs
    │   ├── hyprland.rs               # hyprctl -j adapter
    │   └── kde_plasma.rs             # Plasma 6 KWin Scripting via zbus + kdotool fallback
    ├── perception/
    │   ├── mod.rs
    │   ├── atspi.rs                  # Native zbus AT-SPI2 extractor + UI-DSL v1 + coords
    │   ├── diff.rs                   # Snapshot diffing
    │   └── vision.rs                 # grim / spectacle capture + Lanczos + SoM/grid + JPEG
    ├── actuation/
    │   ├── mod.rs
    │   ├── keycodes.rs               # Complete Linux evdev keycode table + mouse hex codes
    │   ├── ydotool.rs                # ydotool + wl-copy Unicode/terminal paste + mod guard
    │   └── settle.rs                 # Early-exit 60/140/260ms settle poller
    ├── safety/
    │   ├── mod.rs
    │   ├── killswitch.rs             # Sentinel file + AtomicBool + SIGINT/SIGUSR1
    │   ├── policy.rs                 # LOW/MEDIUM/HIGH/BLOCKED + password redaction
    │   └── confirm.rs                # CLI / kdialog / zenity / Voice confirmation gate
    ├── orchestrator/
    │   ├── mod.rs
    │   ├── history.rs                # 3-message prefix-cached prompt builder & trimmer
    │   ├── router.rs                 # Candidate ranker (<=19 + NONE) + loop/escalation router
    │   └── fsm.rs                    # 3-tier deterministic async FSM orchestrator
    └── telemetry/
        └── mod.rs                    # JSONL trace logger + run summary
```

### Build & Test
```bash
cargo test
cargo build --release
# Optional HTTPS support for remote endpoints:
cargo build --release --features tls
```
