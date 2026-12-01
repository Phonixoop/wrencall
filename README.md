# WrenCall

A serverless, peer-to-peer voice chat for two people, written in Rust with
**GPUI** (the UI framework behind Zed), **str0m** (a Sans-I/O WebRTC
implementation) and a **pure-Rust Opus** codec.

```
  your mic ──▶ capture ──▶ Opus (48 kHz / 20 ms / 40 kbit/s) ──▶ SRTP/UDP ──▶ your friend
  speakers ◀── playout ◀── Opus decode + jitter buffer ◀────── SRTP/UDP ◀── your friend
```

## Why there is no server — and no proxy in the middle

| Concern | How it is solved |
|---|---|
| Signaling (who to call) | Copy-paste "call codes". The app compresses the SDP offer/answer into a short base64 string you send to your friend through any chat app. No signaling server exists. |
| NAT traversal | ICE hole-punching with host + server-reflexive candidates. A **STUN binding request** (one UDP packet to a public server) reveals your public address; STUN never carries your audio. |
| Media path | 100 % direct UDP between the two machines, encrypted with DTLS-SRTP inside str0m. There is **no relay, no VPN, no ExitLag-style proxy** — the packets go straight from your NIC to your friend's NIC. |
| NAT fallback | If both sides are behind symmetric NATs, punching cannot work without a TURN relay. The app detects this within 30 s and fails with an explicit message (by design — no relay servers). |

Everything in the media path is verified end-to-end: DTLS for the handshake,
SRTP for the audio, so even your ISP cannot read the conversation.

## Building (Windows)

Requirements:

1. **Rust** (stable, 1.89+): install from <https://rustup.rs>.
2. **MSVC build tools**: the default `x86_64-pc-windows-msvc` toolchain needs
   "Desktop development with C++" from Visual Studio Build Tools (the
   Windows SDK provides the WASAPI/dsound bits cpal and GPUI link against).
   GPUI on Windows additionally needs the **WebView2 runtime** (already part
   of Windows 10/11) and works out of the box — no feature flags needed.

```powershell
cargo run --release
```

First run: Windows Firewall will ask to allow `wrencall.exe` — allow it on
**private and public** networks (this is your own direct UDP socket, not an
inbound server on a fixed port).

## Making a call

1. Caller: click **Create call code**, copy the code, send it to your friend.
2. Callee: paste the code, click **Join call**, copy the **reply code**, send
   it back.
3. Caller: paste the reply code, click **Connect**.
4. ICE punches a direct path; when the dot turns green you are talking.

## In-call controls

* **Mute mic** — stops encoding *and* transmitting; nothing leaves your
  machine while muted.
* **Push-to-talk: ON (hold V)** — transmit only while you hold `V`.
* **Speaker volume** — click the segments (10 steps).
* **Mic / Speaker ◀ ▶** — switch devices live.
* **Hang up**.

## Project layout

```
crates/
  call-net     str0m session, ICE candidate gathering, STUN client (RFC 5389),
               zlib+base64 signaling codes, UDP run loop
  call-audio   cpal capture/playback, Opus encode/decode, linear resampler,
               jitter buffer (3-packet prebuffer, 20 ms pacing), device switching
  call-ui      GPUI app: join screen, code exchange, call screen
```

Data flow per call attempt:

```
UI thread ──commands (mpsc)──▶ session thread ──events (async-channel)──▶ UI
capture cb ──20 ms chunks──▶ encoder thread ──Opus frames (mpsc)──▶ session ──▶ network
network ──▶ session ──Opus packets (mpsc)──▶ playout thread ──▶ ring ──▶ output cb
```

## Notes on quality

* str0m is Sans-I/O: the session thread owns one UDP socket and drives
  `poll_output` / `handle_input` with proper timeouts — no async runtime.
* The audio graph is thread-isolated: the realtime cpal callbacks only
  downmix/resample and push into bounded channels; Opus encode/decode and all
  bookkeeping live on ordinary threads. Muted/PTT-gated audio is dropped
  *before* the encoder, so it never leaves the machine.
* Jitter buffer: 60 ms prebuffer, hard cap ≈240 ms, silence on underrun.
* The resampler is linear-interpolation — fine for speech, not for music.

## Troubleshooting

* Set `RUST_LOG=debug` to see ICE state changes, candidate gathering and
  audio errors.
* *"could not reach the other side within 30 s"* — one side is likely behind
  a symmetric NAT. Try letting one side use a phone hotspot; that almost
  always works.
* Codes failed to paste? They are whitespace-tolerant — chat-app line wrapping
  is handled. Make sure the code starts with `WRENCALL1-`.

## Known limits

* Exactly two participants per call (one audio m-line).
* No TURN relay by design — symmetric NAT on *both* sides means no call.
* Linux/macOS builds are untested; the code is portable (cpal + GPUI support
  all three) but the instructions above are Windows-focused.

## Licenses of the building blocks

* str0m — MIT OR Apache-2.0
* opus-rs — port of libopus (BSD-3-Clause)
* cpal — MIT OR Apache-2.0
* GPUI — Apache-2.0
